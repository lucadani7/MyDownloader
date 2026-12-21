//! Being polite to servers: retrying temporary failures with exponential backoff, honoring
//! `Retry-After`, spacing out requests to the same host, and limiting download speed.

use reqwest::header::{self, HeaderMap};
use reqwest::StatusCode;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::time::Instant;

/// How many times, and how patiently, a failed request is repeated.
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    /// Total number of tries, the first one included (`1` = never retry).
    pub max_attempts: u32,
    /// Pause before the first retry; it doubles before every further retry.
    pub base_delay: Duration,
    /// Upper limit for any single pause, including a pause the server asked for.
    pub max_delay: Duration,
    /// Random spread of the pauses we choose ourselves, as a fraction: with `0.2` a pause of
    /// one second becomes anything from 0.8 to 1.2 seconds. Without it, downloads that failed
    /// together (a server that went down) all come back together. A pause the server asked for
    /// with `Retry-After` is never changed. `0.0` turns the spread off.
    pub jitter: f64,
}

impl Default for RetryPolicy {
    /// Four tries, pausing 0.5 s, 1 s and 2 s between them.
    fn default() -> Self {
        RetryPolicy {
            max_attempts: 4,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(30),
            jitter: 0.2,
        }
    }
}

impl RetryPolicy {
    /// A policy that never retries.
    pub fn none() -> Self {
        RetryPolicy {
            max_attempts: 1,
            ..RetryPolicy::default()
        }
    }

    /// Pause before retry number `retry` (1 = the first retry): `base * 2^(retry - 1)`, capped.
    pub fn backoff(&self, retry: u32) -> Duration {
        let factor = 1u32
            .checked_shl(retry.saturating_sub(1))
            .unwrap_or(u32::MAX);
        self.base_delay.saturating_mul(factor).min(self.max_delay)
    }

    /// [`backoff`](Self::backoff) spread out by `jitter`. `unit` is a number in `0..1`
    /// (`0.5` leaves the pause as it is); use [`random_unit`] for a random one.
    /// The result still never exceeds `max_delay`.
    pub fn backoff_with_jitter(&self, retry: u32, unit: f64) -> Duration {
        let spread = self.jitter.clamp(0.0, 1.0);
        let factor = 1.0 - spread + 2.0 * spread * unit.clamp(0.0, 1.0);
        self.backoff(retry).mul_f64(factor).min(self.max_delay)
    }
}

/// A different number in `0..1` on every call. Fast and good enough for spreading out
/// retries; not for anything that needs real randomness.
pub fn random_unit() -> f64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::OnceLock;
    // SplitMix64: a counter stepped by an odd constant, then scrambled
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    static SEED: OnceLock<u64> = OnceLock::new();
    let seed = *SEED.get_or_init(|| {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x1234_5678_9ABC_DEF1)
    });
    let step = COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    let mut z = seed.wrapping_add(step).wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    (z >> 11) as f64 / (1u64 << 53) as f64
}

/// Statuses that usually go away by themselves: timeouts, "too many requests",
/// and the server-side failures that do not mean "not implemented".
pub fn is_retryable_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 425 | 429 | 500 | 502 | 503 | 504)
}

/// Reads a `Retry-After` value: a number of seconds or an HTTP date.
pub fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let date = httpdate::parse_http_date(value).ok()?;
    Some(date.duration_since(now).unwrap_or_default())
}

/// The pause requested by the server's `Retry-After` header, if there is one.
pub fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    headers
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| parse_retry_after(v, SystemTime::now()))
}

/// Marks an error as temporary, so the request may be tried again.
/// Errors without this marker (404, disk errors, ...) are final.
#[derive(Debug)]
pub struct Transient {
    pub message: String,
    /// The pause the server asked for with `Retry-After`.
    pub retry_after: Option<Duration>,
}

impl Transient {
    pub fn error(message: impl Into<String>, retry_after: Option<Duration>) -> anyhow::Error {
        anyhow::Error::new(Transient {
            message: message.into(),
            retry_after,
        })
    }
}

impl fmt::Display for Transient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Transient {}

/// An error together with the errors that caused it, on one line.
pub fn describe(err: &dyn std::error::Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(inner) = source {
        text.push_str(": ");
        text.push_str(&inner.to_string());
        source = inner.source();
    }
    text
}

#[derive(Default)]
struct PacerState {
    /// The earliest moment the next request to a host may start.
    next_slot: HashMap<String, Instant>,
    /// Pauses a host asked for (`Crawl-delay` in robots.txt).
    host_delay: HashMap<String, Duration>,
}

#[derive(Default)]
struct PacerInner {
    min_delay: Duration,
    state: Mutex<PacerState>,
}

/// Spaces out requests: two requests to the same host start at least `delay` apart,
/// however many downloads run at once. Cheap to clone; all clones share one schedule.
#[derive(Clone, Default)]
pub struct Pacer {
    inner: Arc<PacerInner>,
}

impl Pacer {
    pub fn new(min_delay: Duration) -> Self {
        Pacer {
            inner: Arc::new(PacerInner {
                min_delay,
                state: Mutex::default(),
            }),
        }
    }

    /// Asks that `host` is contacted no more often than every `delay`
    /// (the longer of this and the general delay applies).
    pub fn set_host_delay(&self, host: &str, delay: Duration) {
        let mut state = self.inner.state.lock().unwrap();
        state.host_delay.insert(host.to_string(), delay);
    }

    /// Waits until a request to `host` may start. Waiting requests are served in turn.
    pub async fn wait(&self, host: &str) {
        let slot = {
            let mut state = self.inner.state.lock().unwrap();
            let delay = state
                .host_delay
                .get(host)
                .copied()
                .unwrap_or_default()
                .max(self.inner.min_delay);
            let now = Instant::now();
            let slot = state
                .next_slot
                .get(host)
                .copied()
                .map_or(now, |next| next.max(now));
            state.next_slot.insert(host.to_string(), slot + delay);
            slot
        };
        if slot > Instant::now() {
            tokio::time::sleep_until(slot).await;
        }
    }
}

struct Bucket {
    /// Bytes that may be sent right now; negative while a debt is being paid off.
    tokens: f64,
    updated: Instant,
}

/// A token bucket that limits how many bytes per second are received, summed over every
/// download that shares it. Cheap to clone; all clones share one bucket.
#[derive(Clone)]
pub struct RateLimiter {
    bucket: Arc<Mutex<Bucket>>,
    bytes_per_second: f64,
    /// The most that may be sent at once after a quiet moment (a tenth of a second's worth).
    burst: f64,
}

impl RateLimiter {
    pub fn new(bytes_per_second: u64) -> Self {
        let rate = bytes_per_second.max(1) as f64;
        let burst = (rate / 10.0).max(1.0);
        RateLimiter {
            bucket: Arc::new(Mutex::new(Bucket {
                tokens: burst,
                updated: Instant::now(),
            })),
            bytes_per_second: rate,
            burst,
        }
    }

    /// Waits until `bytes` more bytes may be written. A chunk bigger than the burst is not
    /// refused: it goes through and the following ones wait for it.
    pub async fn acquire(&self, bytes: u64) {
        let wait = {
            let mut bucket = self.bucket.lock().unwrap();
            let now = Instant::now();
            let earned = now.duration_since(bucket.updated).as_secs_f64() * self.bytes_per_second;
            bucket.tokens = (bucket.tokens + earned).min(self.burst) - bytes as f64;
            bucket.updated = now;
            if bucket.tokens < 0.0 {
                Duration::from_secs_f64(-bucket.tokens / self.bytes_per_second)
            } else {
                Duration::ZERO
            }
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_is_capped() {
        let policy = RetryPolicy {
            max_attempts: 10,
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_millis(700),
            jitter: 0.0,
        };
        assert_eq!(policy.backoff(1), Duration::from_millis(100));
        assert_eq!(policy.backoff(2), Duration::from_millis(200));
        assert_eq!(policy.backoff(3), Duration::from_millis(400));
        assert_eq!(policy.backoff(4), Duration::from_millis(700)); // 800 capped
        assert_eq!(policy.backoff(99), Duration::from_millis(700)); // no overflow
    }

    #[test]
    fn jitter_spreads_the_pause_around_the_plain_backoff() {
        let policy = RetryPolicy {
            max_attempts: 10,
            base_delay: Duration::from_millis(1000),
            max_delay: Duration::from_secs(60),
            jitter: 0.2,
        };
        let ms = |unit| policy.backoff_with_jitter(1, unit).as_millis();
        assert_eq!(ms(0.0), 800);
        assert_eq!(ms(0.5), 1000); // the middle leaves it alone
        assert_eq!(ms(0.999999), 1199);
        // it scales with the backoff
        assert_eq!(policy.backoff_with_jitter(3, 0.0).as_millis(), 3200);
        // never above max_delay, even at the top of the spread
        let capped = RetryPolicy {
            max_delay: Duration::from_millis(1100),
            ..policy.clone()
        };
        assert!(capped.backoff_with_jitter(1, 1.0) <= Duration::from_millis(1100));
        // jitter 0 is the plain backoff, and nonsense values are clamped
        let off = RetryPolicy {
            jitter: 0.0,
            ..policy.clone()
        };
        assert_eq!(off.backoff_with_jitter(2, 0.0), off.backoff(2));
        let wild = RetryPolicy {
            jitter: 7.0,
            ..policy
        };
        assert_eq!(wild.backoff_with_jitter(1, 0.0), Duration::ZERO);
    }

    #[test]
    fn random_unit_stays_in_range_and_varies() {
        let values: Vec<f64> = (0..1000).map(|_| random_unit()).collect();
        assert!(values.iter().all(|v| (0.0..1.0).contains(v)));
        let distinct: std::collections::HashSet<u64> = values.iter().map(|v| v.to_bits()).collect();
        assert!(distinct.len() > 990, "{}", distinct.len());
        let mean = values.iter().sum::<f64>() / values.len() as f64;
        assert!((0.4..0.6).contains(&mean), "{mean}");
    }

    #[test]
    fn retry_after_accepts_seconds_and_dates() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(784_111_777);
        assert_eq!(
            parse_retry_after("120", now),
            Some(Duration::from_secs(120))
        );
        assert_eq!(parse_retry_after(" 0 ", now), Some(Duration::ZERO));
        // 784111777 = Sun, 06 Nov 1994 08:49:37 GMT
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:49:47 GMT", now),
            Some(Duration::from_secs(10))
        );
        // a date in the past means "now"
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:00:00 GMT", now),
            Some(Duration::ZERO)
        );
        assert_eq!(parse_retry_after("soon", now), None);
    }

    #[test]
    fn only_temporary_statuses_are_retried() {
        for code in [408u16, 425, 429, 500, 502, 503, 504] {
            assert!(is_retryable_status(StatusCode::from_u16(code).unwrap()));
        }
        for code in [400u16, 401, 403, 404, 410, 501] {
            assert!(!is_retryable_status(StatusCode::from_u16(code).unwrap()));
        }
    }

    #[tokio::test]
    async fn pacer_spaces_requests_to_the_same_host() {
        let pacer = Pacer::new(Duration::from_millis(60));
        let start = Instant::now();
        pacer.wait("a.test").await;
        pacer.wait("a.test").await;
        pacer.wait("a.test").await;
        assert!(start.elapsed() >= Duration::from_millis(120));

        // another host has its own schedule
        let other = Instant::now();
        pacer.wait("b.test").await;
        assert!(other.elapsed() < Duration::from_millis(50));
    }

    #[tokio::test]
    async fn rate_limiter_lets_a_burst_through_then_paces() {
        // 100 000 bytes/s: a burst of 10 000 bytes is free, every further 10 000 costs 0.1 s
        let limiter = RateLimiter::new(100_000);
        let start = Instant::now();
        limiter.acquire(10_000).await;
        assert!(start.elapsed() < Duration::from_millis(50));
        limiter.acquire(10_000).await;
        limiter.acquire(10_000).await;
        assert!(start.elapsed() >= Duration::from_millis(190));
    }

    #[tokio::test]
    async fn rate_limiter_is_shared_between_clones() {
        let limiter = RateLimiter::new(100_000);
        let other = limiter.clone();
        let start = Instant::now();
        limiter.acquire(10_000).await;
        other.acquire(10_000).await; // draws on the same bucket, so it has to wait
        assert!(start.elapsed() >= Duration::from_millis(90));
    }

    #[tokio::test]
    async fn a_host_can_ask_for_a_longer_delay() {
        let pacer = Pacer::new(Duration::ZERO);
        pacer.set_host_delay("slow.test", Duration::from_millis(80));
        let start = Instant::now();
        pacer.wait("slow.test").await;
        pacer.wait("slow.test").await;
        assert!(start.elapsed() >= Duration::from_millis(80));
    }
}
