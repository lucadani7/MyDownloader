//! Streaming download with resume support (HTTP Range + If-Range).
//!
//! The file is written to `<name>.part`; the validator (ETag or Last-Modified)
//! is stored in `<name>.part.meta`. On resume, we send
//! `Range: bytes=N-` + `If-Range: <validator>`:
//!   - 206 Partial Content -> continue (append)
//!   - 200 OK              -> file changed / server ignores Range -> start over
//!   - 416                 -> .part is already complete -> finalize
//!
//! With `FetchOptions::connections` above 1 a big file is fetched in parallel segments
//! (see `segmented`). Temporary failures (5xx, 429, dropped connections) are retried with exponential backoff,
//! honoring `Retry-After`; a retry after a dropped connection resumes from the bytes received.

use crate::checksums::percent_decode;
use crate::events::{NoReporter, Reporter, Update};
use crate::http::Client;
use crate::polite::{
    describe, is_retryable_status, random_unit, retry_after, Pacer, RateLimiter, RetryPolicy,
    Transient,
};
use crate::segmented;
use anyhow::{bail, Result};
use futures_util::StreamExt;
use reqwest::header::{self, HeaderMap};
use reqwest::StatusCode;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;
use url::Url;

/// Minimum time between two progress updates of the same download.
const REPORT_EVERY: Duration = Duration::from_millis(100);

/// Result of a completed download.
#[derive(Debug, Clone)]
pub struct Fetched {
    /// Where the file was saved.
    pub path: PathBuf,
    /// URL after redirects (the base for resolving relative links).
    pub final_url: Url,
    /// Value of the Content-Type header, if the server sent one.
    pub content_type: Option<String>,
    /// The `ETag` of the file, if the server sent one.
    pub etag: Option<String>,
    /// The `Last-Modified` date of the file, if the server sent one.
    pub last_modified: Option<String>,
    /// The server answered `304 Not Modified` to a conditional request: the file that was
    /// already on disk is still current and was not touched.
    pub not_modified: bool,
}

/// What we know about a copy of the file that is already on disk. Sent as
/// `If-None-Match` and `If-Modified-Since`; the server may answer `304 Not Modified`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Validators {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

pub(crate) fn header_text(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// Names Windows will not accept for a file, whatever the extension (`CON.txt` too).
const RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// The longest file name we write, in bytes (most file systems stop at 255).
const MAX_NAME_BYTES: usize = 200;

/// Turns one piece of a URL path into a name every common file system accepts, changing as
/// little as possible: `%20` becomes a space and `%C3%A9` becomes `é`, letters of any language
/// stay as they are, and only what cannot be in a file name is replaced with `_`:
/// `/ \ : * ? " < > |` and control characters. Names Windows reserves (`CON`, `NUL`, `COM1`...)
/// get a `_` in front, trailing dots and spaces (which Windows drops) are removed, and a name
/// over 200 bytes is cut short and tagged with a hash of the whole.
/// The result can still be empty or consist only of dots; callers must check that.
pub fn sanitize_component(raw: &str) -> String {
    let decoded = percent_decode(raw);
    let mut name: String = decoded
        .chars()
        .map(|c| {
            if c.is_control() || c == '\u{FFFD}' || "/\\:*?\"<>|".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    // a name made only of dots is for the caller to deal with ("." and ".." mean something)
    if !name.chars().all(|c| c == '.') {
        name.truncate(name.trim_end_matches(['.', ' ']).len());
    }
    let stem = name.split('.').next().unwrap_or("");
    if RESERVED_NAMES
        .iter()
        .any(|reserved| stem.trim_end().eq_ignore_ascii_case(reserved))
    {
        name.insert(0, '_');
    }
    if name.len() > MAX_NAME_BYTES {
        name = shorten(&name, raw);
    }
    name
}

/// `name` cut to fit, keeping a short extension, with a tag from the original text so that
/// two long names that start alike stay different.
fn shorten(name: &str, original: &str) -> String {
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 && name.len() - dot <= 16 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    };
    let mut keep = MAX_NAME_BYTES - 9 - ext.len();
    while !stem.is_char_boundary(keep) {
        keep -= 1;
    }
    format!("{}-{:08x}{}", &stem[..keep], fnv1a(original), ext)
}

/// 32-bit FNV-1a. Handwritten (instead of `DefaultHasher`) so the result is stable
/// across runs, platforms and Rust versions: it ends up in file names we look up on resume.
fn fnv1a(text: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in text.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// Local file name taken from the last path segment (unsafe characters replaced).
/// A URL ending in `/` maps to `index.html`. If the URL has a query string, a hash of it
/// is inserted before the extension (`page.html?id=2` -> `page-1a2b3c4d.html`), so URLs
/// that differ only in their query do not overwrite each other.
pub fn file_name_from_url(url: &Url) -> String {
    let raw = url
        .path_segments()
        .and_then(|mut s| s.next_back())
        .unwrap_or("");
    let mut name = sanitize_component(raw);
    // avoid ".", ".." and empty names
    if name.is_empty() || name.chars().all(|c| c == '.') {
        name = "index.html".to_string();
    }

    match url.query().filter(|q| !q.is_empty()) {
        None => name,
        Some(query) => with_tag(&name, &format!("-{:08x}", fnv1a(query))),
    }
}

/// `name` with `tag` before the extension: `a.txt` and `-1f` -> `a-1f.txt`.
fn with_tag(name: &str, tag: &str) -> String {
    match name.rfind('.') {
        Some(dot) if dot > 0 => format!("{}{}{}", &name[..dot], tag, &name[dot..]),
        _ => format!("{name}{tag}"),
    }
}

/// Like [`file_name_from_url`], with a tag made from the whole URL added. Used for a URL
/// whose plain name is already taken by a different URL (`/a%3Ab.txt` and `/a_b.txt` are both
/// `a_b.txt`, because `:` is replaced, and `/Report.pdf` and `/report.pdf` are one file on a Mac). The same URL always gets the same name, so a resumed download finds its file.
pub fn unique_file_name_from_url(url: &Url) -> String {
    let mut whole = url.clone();
    whole.set_fragment(None);
    with_tag(
        &file_name_from_url(url),
        &format!("-{:08x}", fnv1a(whole.as_str())),
    )
}

/// ETag takes priority; otherwise fall back to Last-Modified.
pub(crate) fn validator(headers: &HeaderMap) -> Option<String> {
    for name in [header::ETAG, header::LAST_MODIFIED] {
        if let Some(v) = headers.get(name).and_then(|v| v.to_str().ok()) {
            return Some(v.to_string());
        }
    }
    None
}

/// A download that was refused on purpose, for example because the file is larger than the
/// size limit. Not a failure of the network or the server, and never retried.
#[derive(Debug)]
pub struct Refused(pub String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Politeness settings for [`fetch_with`]. The default retries nothing, paces nothing and
/// limits nothing.
#[derive(Clone)]
pub struct FetchOptions {
    /// Retries for temporary failures (5xx, 429, dropped connections).
    pub retry: RetryPolicy,
    /// Spaces out requests to the same host.
    pub pacer: Pacer,
    /// Files announced as larger than this many bytes are refused.
    pub max_size: Option<u64>,
    /// Connections to use for one file. With 2 or more, a file that is big enough and comes
    /// from a server that accepts ranges is fetched in segments, in parallel (see
    /// [`crate::segmented`]).
    pub connections: usize,
    /// Files smaller than this many bytes per segment are not segmented.
    pub min_segment_size: u64,
    /// Limits the total download speed, whatever the number of downloads sharing it.
    pub rate_limit: Option<RateLimiter>,
    /// A copy of the file is already on disk: ask the server whether it changed. If not,
    /// the answer is a short `304` and nothing is downloaded (see [`Fetched::not_modified`]).
    pub validators: Option<Validators>,
    /// Save under [`unique_file_name_from_url`] instead of [`file_name_from_url`].
    pub unique_name: bool,
}

impl Default for FetchOptions {
    fn default() -> Self {
        FetchOptions {
            retry: RetryPolicy::none(),
            pacer: Pacer::default(),
            max_size: None,
            connections: 1,
            min_segment_size: 1 << 20,
            rate_limit: None,
            validators: None,
            unique_name: false,
        }
    }
}

/// Convenience wrapper: downloads `url` into `out_dir` without any progress output.
pub async fn download(client: &Client, url: &Url, out_dir: &Path) -> Result<PathBuf> {
    Ok(fetch(client, url, out_dir, &NoReporter).await?.path)
}

/// Downloads `url` into `out_dir` with the default options (no retries).
pub async fn fetch(
    client: &Client,
    url: &Url,
    out_dir: &Path,
    reporter: &dyn Reporter,
) -> Result<Fetched> {
    fetch_with(client, url, out_dir, reporter, &FetchOptions::default()).await
}

/// Downloads `url` into `out_dir`, resuming a previous partial download if possible.
///
/// Temporary failures (see [`is_retryable_status`], dropped connections) are retried as
/// `opts.retry` says. A retry after an interrupted body continues from the bytes already
/// received. A file refused by the size limit fails with [`Refused`].
pub async fn fetch_with(
    client: &Client,
    url: &Url,
    out_dir: &Path,
    reporter: &dyn Reporter,
    opts: &FetchOptions,
) -> Result<Fetched> {
    reporter.report(Update::Started { url: url.clone() });
    fs::create_dir_all(out_dir).await?;

    let mut attempt = 1;
    loop {
        let result = fetch_once(client, url, out_dir, reporter, opts).await;
        let switched = announce_notices(client, reporter);
        let err = match result {
            Ok(fetched) => return Ok(fetched),
            Err(err) => err,
        };
        // The built-in client just gave up on this site and reqwest has taken over: try
        // again right away; this does not use up one of the attempts
        if switched {
            continue;
        }
        let hint = err
            .downcast_ref::<Transient>()
            .map(|t| (t.retry_after, t.message.clone()));
        let Some((server_delay, reason)) = hint else {
            return Err(err);
        };

        if attempt >= opts.retry.max_attempts {
            return Err(if attempt > 1 {
                err.context(format!("giving up after {attempt} attempts"))
            } else {
                err
            });
        }
        let delay = server_delay
            .unwrap_or_else(|| opts.retry.backoff_with_jitter(attempt, random_unit()))
            .min(opts.retry.max_delay);
        reporter.report(Update::Retrying {
            url: url.clone(),
            attempt: attempt + 1,
            max_attempts: opts.retry.max_attempts,
            delay,
            reason,
        });
        tokio::time::sleep(delay).await;
        attempt += 1;
    }
}

/// Passes the client's notices on to the user. True if there was one.
fn announce_notices(client: &Client, reporter: &dyn Reporter) -> bool {
    let notices = client.take_notices();
    let any = !notices.is_empty();
    for text in notices {
        reporter.report(Update::Notice { text });
    }
    any
}

/// One try. Errors that may go away on their own are marked with [`Transient`].
async fn fetch_once(
    client: &Client,
    url: &Url,
    out_dir: &Path,
    reporter: &dyn Reporter,
    opts: &FetchOptions,
) -> Result<Fetched> {
    let name = if opts.unique_name {
        unique_file_name_from_url(url)
    } else {
        file_name_from_url(url)
    };
    // Several connections, if asked for and possible; otherwise (or to continue a download
    // started over one connection) the plain way below
    let final_path = out_dir.join(&name);
    let part_path = out_dir.join(format!("{name}.part"));
    let meta_path = out_dir.join(format!("{name}.part.meta"));

    // With several connections the probe of `segmented` also asks "has it changed?" (a
    // conditional HEAD); when it cannot split the file, the plain GET below asks again.
    if let Some(fetched) = segmented::try_fetch(client, url, out_dir, &name, reporter, opts).await?
    {
        return Ok(fetched);
    }

    // How many bytes we already have, and the validator saved earlier
    // (read again on every attempt, so a retry continues where the last one stopped)
    let mut offset = fs::metadata(&part_path).await.map(|m| m.len()).unwrap_or(0);
    let saved_validator = fs::read_to_string(&meta_path).await.ok();

    let mut req = client.get(url.clone());
    if offset > 0 {
        req = req.header(header::RANGE, format!("bytes={offset}-"));
        if let Some(v) = &saved_validator {
            req = req.header(header::IF_RANGE, v.trim());
        }
    }
    // Conditional request: only when we have no partial file (that case resumes instead)
    // and the old copy is still there to fall back on
    let conditional = match &opts.validators {
        Some(v)
            if offset == 0
                && (v.etag.is_some() || v.last_modified.is_some())
                && fs::metadata(&final_path).await.is_ok() =>
        {
            Some(v)
        }
        _ => None,
    };
    if let Some(v) = conditional {
        if let Some(etag) = &v.etag {
            req = req.header(header::IF_NONE_MATCH, etag);
        }
        if let Some(date) = &v.last_modified {
            req = req.header(header::IF_MODIFIED_SINCE, date);
        }
    }

    opts.pacer.wait(url.host_str().unwrap_or_default()).await;
    let resp = match req.send().await {
        Ok(resp) => resp,
        Err(e) if e.is_builder() => {
            return Err(anyhow::Error::new(e).context("invalid HTTP request"));
        }
        Err(e) => {
            return Err(Transient::error(
                format!("HTTP request failed: {}", describe(&e)),
                None,
            ));
        }
    };
    let status = resp.status();
    let final_url = resp.url().clone();
    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let etag = header_text(resp.headers(), header::ETAG);
    let last_modified = header_text(resp.headers(), header::LAST_MODIFIED);

    // The copy on disk is current. (A 304 to a request that was not conditional is nonsense.)
    if status == StatusCode::NOT_MODIFIED {
        let Some(sent) = conditional else {
            bail!("server responded with 304 to an unconditional request");
        };
        return Ok(Fetched {
            path: final_path,
            final_url,
            content_type,
            etag: etag.or_else(|| sent.etag.clone()),
            last_modified: last_modified.or_else(|| sent.last_modified.clone()),
            not_modified: true,
        });
    }

    // .part was already complete: the server says the offset is past the end
    if status == StatusCode::RANGE_NOT_SATISFIABLE {
        fs::rename(&part_path, &final_path).await?;
        let _ = fs::remove_file(&meta_path).await;
        return Ok(Fetched {
            path: final_path,
            final_url,
            content_type,
            etag,
            last_modified,
            not_modified: false,
        });
    }
    if !status.is_success() {
        if is_retryable_status(status) {
            return Err(Transient::error(
                format!("server responded with {status}"),
                retry_after(resp.headers()),
            ));
        }
        bail!("server responded with {status}");
    }

    let resuming = status == StatusCode::PARTIAL_CONTENT;
    if !resuming {
        // 200: start from scratch (no .part, server ignores Range, or the file changed)
        offset = 0;
    }

    // Total size = offset + remaining bytes (Content-Length covers only the rest on a 206)
    let total = resp.content_length().map(|n| n + offset);
    if let (Some(limit), Some(size)) = (opts.max_size, total) {
        if size > limit {
            return Err(anyhow::Error::new(Refused(format!(
                "file is {size} bytes, over the limit of {limit}"
            ))));
        }
    }

    // Save the validator for a possible later resume
    if let Some(v) = validator(resp.headers()) {
        fs::write(&meta_path, v).await?;
    } else {
        let _ = fs::remove_file(&meta_path).await;
    }

    let mut file = if resuming {
        OpenOptions::new().append(true).open(&part_path).await?
    } else {
        fs::File::create(&part_path).await?
    };

    let mut downloaded = offset;
    reporter.report(Update::Progress {
        url: url.clone(),
        downloaded,
        total,
    });
    let mut last_report = Instant::now();

    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(c) => c,
            Err(e) => {
                // Persist what we already received so the next attempt can resume from here
                file.flush().await?;
                return Err(Transient::error(
                    format!("connection interrupted during download: {}", describe(&e)),
                    None,
                ));
            }
        };
        if let Some(limiter) = &opts.rate_limit {
            limiter.acquire(chunk.len() as u64).await;
        }
        file.write_all(&chunk).await?;
        downloaded += chunk.len() as u64;
        if last_report.elapsed() >= REPORT_EVERY {
            reporter.report(Update::Progress {
                url: url.clone(),
                downloaded,
                total,
            });
            last_report = Instant::now();
        }
    }
    file.flush().await?;
    drop(file);

    fs::rename(&part_path, &final_path).await?;
    let _ = fs::remove_file(&meta_path).await;
    Ok(Fetched {
        path: final_path,
        final_url,
        content_type,
        etag,
        last_modified,
        not_modified: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_name_from_url_works() {
        let u = Url::parse("https://example.com/a/b/file.zip").unwrap();
        assert_eq!(file_name_from_url(&u), "file.zip");
        let u = Url::parse("https://example.com/").unwrap();
        assert_eq!(file_name_from_url(&u), "index.html");
        let u = Url::parse("https://example.com/a/b/").unwrap();
        assert_eq!(file_name_from_url(&u), "index.html");
        let u = Url::parse("https://example.com/a/%2e%2e").unwrap();
        assert_ne!(file_name_from_url(&u), "..");
    }

    #[test]
    fn a_unique_name_is_stable_and_differs_for_different_urls() {
        let u = |s: &str| Url::parse(s).unwrap();
        let a = unique_file_name_from_url(&u("http://h/a%3Ab.txt"));
        let b = unique_file_name_from_url(&u("http://h/a_b.txt"));
        assert_eq!(file_name_from_url(&u("http://h/a%3Ab.txt")), "a_b.txt");
        assert_eq!(file_name_from_url(&u("http://h/a_b.txt")), "a_b.txt");
        assert!(a.starts_with("a_b-") && a.ends_with(".txt"), "{a}");
        assert_ne!(a, b);
        // stable, and the fragment is no part of it
        assert_eq!(a, unique_file_name_from_url(&u("http://h/a%3Ab.txt#x")));
        // no extension: the tag goes last
        let c = unique_file_name_from_url(&u("http://h/README"));
        assert!(
            c.starts_with("README-") && c.len() == "README-".len() + 8,
            "{c}"
        );
    }

    #[test]
    fn query_string_is_hashed_into_the_file_name() {
        let a = file_name_from_url(&Url::parse("https://example.com/p/page.html?id=1").unwrap());
        let a_again =
            file_name_from_url(&Url::parse("https://example.com/p/page.html?id=1").unwrap());
        let b = file_name_from_url(&Url::parse("https://example.com/p/page.html?id=2").unwrap());
        assert_eq!(a, a_again); // stable
        assert_ne!(a, b); // different query, different file
        assert!(a.starts_with("page-") && a.ends_with(".html"), "{a}");
        assert_eq!(a.len(), "page-".len() + 8 + ".html".len());

        // no extension: the hash is appended; empty query and fragment change nothing
        let c = file_name_from_url(&Url::parse("https://example.com/download?id=1").unwrap());
        assert!(
            c.starts_with("download-") && c.len() == "download-".len() + 8,
            "{c}"
        );
        let d = file_name_from_url(&Url::parse("https://example.com/p/page.html?#top").unwrap());
        assert_eq!(d, "page.html");

        // known FNV-1a test vector
        assert_eq!(fnv1a("a"), 0xe40c_292c);
    }

    #[test]
    fn sanitize_replaces_only_what_a_file_system_refuses() {
        assert_eq!(sanitize_component("a%2Fb%3Ac%2Ad%3Fe"), "a_b_c_d_e");
        assert_eq!(sanitize_component("q\"<>|\\x"), "q_____x");
        assert_eq!(sanitize_component("a\u{1}b\u{7f}c"), "a_b_c");
        assert_eq!(sanitize_component("ok-file_1.txt"), "ok-file_1.txt");
        // what is fine stays, in any language
        assert_eq!(
            sanitize_component("a~b$c&d+e,f;g=h@i!j'k(l).txt"),
            "a~b$c&d+e,f;g=h@i!j'k(l).txt"
        );
        assert_eq!(sanitize_component("Raport%20final.pdf"), "Raport final.pdf");
        assert_eq!(sanitize_component("%C8%9Bar%C4%83.txt"), "țară.txt");
        assert_eq!(sanitize_component("日本語.html"), "日本語.html");
        // bytes that are not UTF-8 cannot be a name; a bad escape stays as written
        assert_eq!(sanitize_component("a%FFb"), "a_b");
        assert_eq!(sanitize_component("100%"), "100%");
    }

    #[test]
    fn sanitize_deals_with_windows_and_long_names() {
        // trailing dots and spaces are dropped by Windows; all-dots is left to the caller
        assert_eq!(sanitize_component("name. . "), "name");
        assert_eq!(sanitize_component(".."), "..");
        assert_eq!(sanitize_component(".hidden"), ".hidden");
        // reserved names, with or without extension, in any case
        assert_eq!(sanitize_component("con"), "_con");
        assert_eq!(sanitize_component("NUL.txt"), "_NUL.txt");
        assert_eq!(sanitize_component("Com1.tar.gz"), "_Com1.tar.gz");
        assert_eq!(sanitize_component("console.log"), "console.log");
        assert_eq!(sanitize_component("lpt10"), "lpt10");
        // long names are cut at a character boundary, keep the extension and differ by tag
        let long_a = format!("{}.html", "é".repeat(300));
        let long_b = format!("{}x.html", "é".repeat(300));
        let (a, b) = (sanitize_component(&long_a), sanitize_component(&long_b));
        assert!(
            a.len() <= MAX_NAME_BYTES && a.ends_with(".html"),
            "{}",
            a.len()
        );
        assert!(a.is_char_boundary(a.len()) && a.starts_with("éé"));
        assert_ne!(a, b);
        assert_eq!(a, sanitize_component(&long_a)); // stable
                                                    // a short name is never touched
        assert_eq!(sanitize_component(&"a".repeat(200)), "a".repeat(200));
    }
}
