//! Segmented download: one file fetched over several connections at once.
//!
//! A `HEAD` request tells us the size and whether the server accepts ranges. The file is
//! then cut into equal segments, and each segment is fetched with its own
//! `Range: bytes=START-END` request and written at its place in `<name>.part`, which is
//! created at full size up front.
//!
//! Resuming works per segment: how many bytes of each segment are safely on disk is kept in
//! `<name>.part.segs` (JSON, rewritten twice a second). A later run asks only for what is
//! missing from each segment. The saved state is used only if the file still has the same
//! size and validator (ETag or Last-Modified); otherwise the download starts over.
//!
//! If anything makes segmenting impossible (no `HEAD`, no ranges, a small file, a server that
//! answers a range with the whole file), [`try_fetch`] returns `None` and the caller
//! downloads the file over one connection as usual.

use crate::download::{header_text, FetchOptions, Fetched, Refused, Validators};
use crate::events::{Reporter, Update};
use crate::http::Client;
use crate::polite::{describe, is_retryable_status, retry_after, Transient};
use anyhow::{bail, Result};
use futures_util::future::join_all;
use futures_util::StreamExt;
use reqwest::header::{self, HeaderMap};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use url::Url;

/// One piece of the file: bytes `start..=end`, of which the first `done` are on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Segment {
    start: u64,
    end: u64,
    done: u64,
}

impl Segment {
    fn len(&self) -> u64 {
        self.end - self.start + 1
    }
}

/// What `<name>.part.segs` holds.
#[derive(Debug, Serialize, Deserialize)]
struct State {
    size: u64,
    validator: Option<String>,
    segments: Vec<Segment>,
}

/// The server answered a range request with the whole file (it ignores `Range`, or the file
/// changed since we looked), so segmenting cannot work.
#[derive(Debug)]
struct RangeIgnored;

impl fmt::Display for RangeIgnored {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the server did not honor a Range request")
    }
}

impl std::error::Error for RangeIgnored {}

/// What a `HEAD` request told us about the file.
struct Probe {
    size: u64,
    validator: Option<String>,
    final_url: Url,
    content_type: Option<String>,
    etag: Option<String>,
    last_modified: Option<String>,
}

/// Splits `size` bytes into `parts` segments of (almost) equal length. `size >= parts`.
fn split(size: u64, parts: u64) -> Vec<Segment> {
    let edge = |i: u64| (u128::from(size) * u128::from(i) / u128::from(parts)) as u64;
    (0..parts)
        .map(|i| Segment {
            start: edge(i),
            end: edge(i + 1) - 1,
            done: 0,
        })
        .collect()
}

/// Do the saved segments cover exactly `0..size`, without gaps or overlaps?
fn consistent(state: &State, size: u64) -> bool {
    if state.size != size || state.segments.is_empty() {
        return false;
    }
    let mut next = 0u64;
    for seg in &state.segments {
        if seg.start != next || seg.end < seg.start || seg.done > seg.len() {
            return false;
        }
        let Some(after) = seg.end.checked_add(1) else {
            return false;
        };
        next = after;
    }
    next == size
}

/// A validator that works with `If-Range`: a strong ETag, else Last-Modified.
/// (A weak ETag, `W/"..."`, is never matched by `If-Range`.)
fn range_validator(headers: &HeaderMap) -> Option<String> {
    let text = |name| headers.get(name).and_then(|v| v.to_str().ok());
    match text(header::ETAG) {
        Some(etag) if !etag.starts_with("W/") => Some(etag.to_string()),
        _ => text(header::LAST_MODIFIED).map(str::to_string),
    }
}

/// Asks the server about the file without downloading it. `None` if segmenting is not possible.
///
/// With `conditional` (the validators of a copy we already have) the question is also "has it
/// changed?": the server may answer `304`, and then there is nothing to download.
async fn probe(
    client: &Client,
    url: &Url,
    opts: &FetchOptions,
    conditional: Option<&Validators>,
) -> Option<Probed> {
    opts.pacer.wait(url.host_str().unwrap_or_default()).await;
    let head = with_validators(client.head(url.clone()), conditional);
    match head.send().await {
        Ok(resp) if resp.status() == StatusCode::NOT_MODIFIED => Some(Probed::NotModified(
            resp.url().clone(),
            resp.headers().clone(),
        )),
        Ok(resp) if resp.status().is_success() => probe_from_head(&resp).map(Probed::Ready),
        // Some servers refuse HEAD (405, 501, 403, ...) or even drop the connection;
        // a one-byte ranged GET asks the same question
        _ => {
            opts.pacer.wait(url.host_str().unwrap_or_default()).await;
            probe_with_range(client, url, conditional).await
        }
    }
}

/// What a probe found out.
enum Probed {
    /// The file can be fetched in segments.
    Ready(Probe),
    /// The copy we have is current (final URL and headers of the `304`).
    NotModified(Url, HeaderMap),
}

/// Adds `If-None-Match` / `If-Modified-Since` for a copy we already have.
fn with_validators(
    mut req: crate::http::RequestBuilder,
    conditional: Option<&Validators>,
) -> crate::http::RequestBuilder {
    if let Some(v) = conditional {
        if let Some(etag) = &v.etag {
            req = req.header(header::IF_NONE_MATCH, etag);
        }
        if let Some(date) = &v.last_modified {
            req = req.header(header::IF_MODIFIED_SINCE, date);
        }
    }
    req
}

/// The fallback probe: `GET` with `Range: bytes=0-0`. A server that supports ranges answers
/// `206` with `Content-Range: bytes 0-0/TOTAL`, which gives the size. The one byte of body is
/// left unread and the connection is dropped.
async fn probe_with_range(
    client: &Client,
    url: &Url,
    conditional: Option<&Validators>,
) -> Option<Probed> {
    let req = client.get(url.clone()).header(header::RANGE, "bytes=0-0");
    let resp = with_validators(req, conditional).send().await.ok()?;
    if resp.status() == StatusCode::NOT_MODIFIED {
        return Some(Probed::NotModified(
            resp.url().clone(),
            resp.headers().clone(),
        ));
    }
    if resp.status() != StatusCode::PARTIAL_CONTENT {
        return None;
    }
    let headers = resp.headers();
    let size = total_from_content_range(headers.get(header::CONTENT_RANGE)?.to_str().ok()?)?;
    Some(Probed::Ready(Probe {
        size,
        validator: range_validator(headers),
        final_url: resp.url().clone(),
        content_type: header_text(headers, header::CONTENT_TYPE),
        etag: header_text(headers, header::ETAG),
        last_modified: header_text(headers, header::LAST_MODIFIED),
    }))
}

/// The total size in `bytes 0-0/1234`. `None` for `bytes 0-0/*` (size unknown) or nonsense.
fn total_from_content_range(value: &str) -> Option<u64> {
    let (range, total) = value.trim().strip_prefix("bytes")?.trim().split_once('/')?;
    // the answer must be the byte we asked for
    if range.trim() != "0-0" {
        return None;
    }
    total.trim().parse().ok()
}

fn probe_from_head(resp: &crate::http::Response) -> Option<Probe> {
    let headers = resp.headers();
    let accepts_ranges = headers
        .get(header::ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("bytes"));
    // read the header itself: for a HEAD response `Response::content_length` is not reliable
    let size = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())?;
    if !accepts_ranges {
        return None;
    }
    Some(Probe {
        size,
        validator: range_validator(headers),
        final_url: resp.url().clone(),
        content_type: headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        etag: header_text(headers, header::ETAG),
        last_modified: header_text(headers, header::LAST_MODIFIED),
    })
}

/// Where the progress of a segmented download is kept.
struct StateFile {
    path: PathBuf,
    tmp: PathBuf,
}

impl StateFile {
    async fn load(&self) -> Option<State> {
        let bytes = fs::read(&self.path).await.ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Best effort: if this fails, a later run just resumes from an older point.
    async fn save(&self, state: &State, done: &[AtomicU64]) {
        let snapshot = State {
            size: state.size,
            validator: state.validator.clone(),
            segments: state
                .segments
                .iter()
                .zip(done)
                .map(|(seg, d)| Segment {
                    done: d.load(Ordering::Relaxed),
                    ..seg.clone()
                })
                .collect(),
        };
        if let Ok(bytes) = serde_json::to_vec(&snapshot) {
            // write beside it and rename, so a crash cannot leave half a file
            if fs::write(&self.tmp, bytes).await.is_ok() {
                let _ = fs::rename(&self.tmp, &self.path).await;
            }
        }
    }
}

/// What every segment task needs.
struct SegmentJob<'a> {
    client: &'a Client,
    url: &'a Url,
    part_path: &'a Path,
    validator: Option<&'a str>,
    opts: &'a FetchOptions,
    /// Bytes on disk per segment, updated by the tasks.
    done: &'a [AtomicU64],
}

/// Fetches the missing part of one segment.
async fn run_segment(job: &SegmentJob<'_>, index: usize, seg: &Segment) -> Result<()> {
    let mut pos = seg.start + seg.done;
    if pos > seg.end {
        return Ok(());
    }

    let mut file = OpenOptions::new().write(true).open(job.part_path).await?;
    file.seek(SeekFrom::Start(pos)).await?;

    let mut req = job
        .client
        .get(job.url.clone())
        .header(header::RANGE, format!("bytes={}-{}", pos, seg.end));
    if let Some(v) = job.validator {
        req = req.header(header::IF_RANGE, v);
    }
    job.opts
        .pacer
        .wait(job.url.host_str().unwrap_or_default())
        .await;
    let resp = match req.send().await {
        Ok(resp) => resp,
        Err(e) => {
            return Err(Transient::error(
                format!("HTTP request failed: {}", describe(&e)),
                None,
            ));
        }
    };

    let status = resp.status();
    if status == StatusCode::OK {
        return Err(anyhow::Error::new(RangeIgnored));
    }
    if status != StatusCode::PARTIAL_CONTENT {
        if is_retryable_status(status) {
            return Err(Transient::error(
                format!("server responded with {status}"),
                retry_after(resp.headers()),
            ));
        }
        bail!("server responded with {status}");
    }

    let mut stream = resp.bytes_stream();
    while pos <= seg.end {
        let Some(chunk) = stream.next().await else {
            break;
        };
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(e) => {
                return Err(Transient::error(
                    format!("connection interrupted during download: {}", describe(&e)),
                    None,
                ));
            }
        };
        // never write past the end of this segment, whatever the server sends
        let take = (chunk.len() as u64).min(seg.end + 1 - pos);
        if let Some(limiter) = &job.opts.rate_limit {
            limiter.acquire(take).await;
        }
        file.write_all(&chunk[..take as usize]).await?;
        file.flush().await?; // only then does it count as safely on disk
        pos += take;
        job.done[index].store(pos - seg.start, Ordering::Relaxed);
    }

    if pos <= seg.end {
        return Err(Transient::error(
            "connection closed before the segment was complete",
            None,
        ));
    }
    Ok(())
}

/// Removes everything a segmented download leaves behind.
async fn clean_up(part: &Path, state: &StateFile, meta: &Path) {
    let _ = fs::remove_file(part).await;
    let _ = fs::remove_file(&state.path).await;
    let _ = fs::remove_file(&state.tmp).await;
    let _ = fs::remove_file(meta).await;
}

fn report_progress(reporter: &dyn Reporter, url: &Url, done: &[AtomicU64], total: u64) {
    let downloaded = done.iter().map(|d| d.load(Ordering::Relaxed)).sum();
    reporter.report(Update::Progress {
        url: url.clone(),
        downloaded,
        total: Some(total),
    });
}

/// Downloads `url` as `<out_dir>/<name>` over several connections, or resumes such a download.
///
/// `Ok(None)` means segmenting does not apply and the caller should download the file over a
/// single connection; any leftovers of a segmented attempt have been removed in that case.
pub(crate) async fn try_fetch(
    client: &Client,
    url: &Url,
    out_dir: &Path,
    name: &str,
    reporter: &dyn Reporter,
    opts: &FetchOptions,
) -> Result<Option<Fetched>> {
    let final_path = out_dir.join(name);
    let part_path = out_dir.join(format!("{name}.part"));
    let meta_path = out_dir.join(format!("{name}.part.meta"));
    let state_file = StateFile {
        path: out_dir.join(format!("{name}.part.segs")),
        tmp: out_dir.join(format!("{name}.part.segs.tmp")),
    };

    // A saved segmented download is always continued, whatever `connections` says now
    let has_state = fs::try_exists(&state_file.path).await.unwrap_or(false);
    if !has_state {
        if opts.connections < 2 {
            return Ok(None);
        }
        // a half-finished single-connection download is continued the normal way
        if fs::metadata(&part_path).await.is_ok_and(|m| m.len() > 0) {
            return Ok(None);
        }
    }

    // Ask "has it changed?" only about a finished copy, and not while continuing a download
    let continuing = has_state || fs::try_exists(&part_path).await.unwrap_or(false);
    let conditional = match &opts.validators {
        Some(v)
            if !continuing
                && (v.etag.is_some() || v.last_modified.is_some())
                && fs::try_exists(&final_path).await.unwrap_or(false) =>
        {
            Some(v)
        }
        _ => None,
    };
    let probe = match probe(client, url, opts, conditional).await {
        Some(Probed::Ready(probe)) => probe,
        Some(Probed::NotModified(final_url, headers)) => {
            let Some(sent) = conditional else {
                bail!("server responded with 304 to an unconditional request");
            };
            return Ok(Some(Fetched {
                path: final_path,
                final_url,
                content_type: header_text(&headers, header::CONTENT_TYPE),
                etag: header_text(&headers, header::ETAG).or_else(|| sent.etag.clone()),
                last_modified: header_text(&headers, header::LAST_MODIFIED)
                    .or_else(|| sent.last_modified.clone()),
                not_modified: true,
            }));
        }
        None => {
            clean_up(&part_path, &state_file, &meta_path).await;
            return Ok(None);
        }
    };
    if let Some(limit) = opts.max_size {
        if probe.size > limit {
            return Err(anyhow::Error::new(Refused(format!(
                "file is {} bytes, over the limit of {limit}",
                probe.size
            ))));
        }
    }

    // Continue the saved download if it is still about the same file
    let part_is_whole = fs::metadata(&part_path)
        .await
        .is_ok_and(|m| m.len() == probe.size);
    let saved = state_file
        .load()
        .await
        .filter(|s| part_is_whole && consistent(s, probe.size) && s.validator == probe.validator);
    let state = match saved {
        Some(state) => state,
        None => {
            let count = (opts.connections as u64).min(probe.size / opts.min_segment_size.max(1));
            if count < 2 {
                clean_up(&part_path, &state_file, &meta_path).await;
                return Ok(None);
            }
            let state = State {
                size: probe.size,
                validator: probe.validator.clone(),
                segments: split(probe.size, count),
            };
            let file = fs::File::create(&part_path).await?;
            file.set_len(probe.size).await?;
            drop(file);
            let _ = fs::remove_file(&meta_path).await;
            let zeros: Vec<AtomicU64> = state.segments.iter().map(|_| AtomicU64::new(0)).collect();
            state_file.save(&state, &zeros).await;
            state
        }
    };

    let done: Vec<AtomicU64> = state
        .segments
        .iter()
        .map(|s| AtomicU64::new(s.done))
        .collect();
    let job = SegmentJob {
        client,
        url: &probe.final_url,
        part_path: &part_path,
        validator: state.validator.as_deref(),
        opts,
        done: &done,
    };
    report_progress(reporter, url, &done, state.size);

    let workers = join_all(
        state
            .segments
            .iter()
            .enumerate()
            .map(|(i, seg)| run_segment(&job, i, seg)),
    );
    tokio::pin!(workers);
    let mut ticker = tokio::time::interval(Duration::from_millis(100));
    let mut ticks = 0u32;
    let results = loop {
        tokio::select! {
            results = &mut workers => break results,
            _ = ticker.tick() => {
                ticks += 1;
                report_progress(reporter, url, &done, state.size);
                if ticks == 5 {
                    // every half second
                    ticks = 0;
                    state_file.save(&state, &done).await;
                }
            }
        }
    };
    state_file.save(&state, &done).await;
    report_progress(reporter, url, &done, state.size);

    let (mut ignored, mut transient, mut fatal) = (false, None, None);
    for result in results {
        if let Err(e) = result {
            if e.is::<RangeIgnored>() {
                ignored = true;
            } else if e.downcast_ref::<Transient>().is_some() {
                transient.get_or_insert(e);
            } else {
                fatal.get_or_insert(e);
            }
        }
    }
    if ignored {
        // not a range-capable download after all (or the file changed): do it the plain way
        clean_up(&part_path, &state_file, &meta_path).await;
        return Ok(None);
    }
    if let Some(e) = fatal.or(transient) {
        return Err(e);
    }

    fs::rename(&part_path, &final_path).await?;
    let _ = fs::remove_file(&state_file.path).await;
    let _ = fs::remove_file(&meta_path).await;
    Ok(Some(Fetched {
        path: final_path,
        final_url: probe.final_url.clone(),
        content_type: probe.content_type.clone(),
        etag: probe.etag.clone(),
        last_modified: probe.last_modified.clone(),
        not_modified: false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_covers_the_file_exactly() {
        for (size, parts) in [(10, 3), (1_000_000, 4), (7, 7), (1_000_003, 5)] {
            let segments = split(size, parts);
            assert_eq!(segments.len() as u64, parts);
            assert_eq!(segments[0].start, 0);
            assert_eq!(segments.last().unwrap().end, size - 1);
            for pair in segments.windows(2) {
                assert_eq!(pair[0].end + 1, pair[1].start); // no gap, no overlap
            }
            let lengths: Vec<u64> = segments.iter().map(Segment::len).collect();
            assert!(lengths.iter().max().unwrap() - lengths.iter().min().unwrap() <= 1);
        }
    }

    #[test]
    fn the_total_size_is_read_from_content_range() {
        assert_eq!(total_from_content_range("bytes 0-0/1234"), Some(1234));
        assert_eq!(total_from_content_range(" bytes 0-0 / 99 "), Some(99));
        assert_eq!(total_from_content_range("bytes 0-0/*"), None); // size unknown
        assert_eq!(total_from_content_range("bytes 5-9/20"), None); // not the byte we asked for
        assert_eq!(total_from_content_range("bytes */20"), None);
        assert_eq!(total_from_content_range("items 0-0/20"), None);
        assert_eq!(total_from_content_range("nonsense"), None);
    }

    #[test]
    fn saved_state_is_checked_before_use() {
        let good = State {
            size: 10,
            validator: None,
            segments: vec![
                Segment {
                    start: 0,
                    end: 4,
                    done: 5,
                },
                Segment {
                    start: 5,
                    end: 9,
                    done: 0,
                },
            ],
        };
        assert!(consistent(&good, 10));
        assert!(!consistent(&good, 11)); // the file has another size now

        let mut gap = State {
            segments: good.segments.clone(),
            ..good
        };
        gap.segments[1].start = 6;
        assert!(!consistent(&gap, 10));

        let mut too_much = State {
            segments: gap.segments.clone(),
            ..gap
        };
        too_much.segments[1].start = 5;
        too_much.segments[0].done = 6; // more than the segment holds
        assert!(!consistent(&too_much, 10));
    }

    #[test]
    fn weak_etags_are_not_used_for_if_range() {
        let mut headers = HeaderMap::new();
        headers.insert(header::ETAG, "W/\"abc\"".parse().unwrap());
        assert_eq!(range_validator(&headers), None);
        headers.insert(
            header::LAST_MODIFIED,
            "Sun, 06 Nov 1994 08:49:37 GMT".parse().unwrap(),
        );
        assert_eq!(
            range_validator(&headers).as_deref(),
            Some("Sun, 06 Nov 1994 08:49:37 GMT")
        );
        headers.insert(header::ETAG, "\"strong\"".parse().unwrap());
        assert_eq!(range_validator(&headers).as_deref(), Some("\"strong\""));
    }
}
