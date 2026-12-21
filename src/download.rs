//! Streaming download with resume support (HTTP Range + If-Range).
//!
//! The file is written to `<name>.part`; the validator (ETag or Last-Modified)
//! is stored in `<name>.part.meta`. On resume, we send
//! `Range: bytes=N-` + `If-Range: <validator>`:
//!   - 206 Partial Content -> continue (append)
//!   - 200 OK              -> file changed / server ignores Range -> start over
//!   - 416                 -> .part is already complete -> finalize

use crate::events::{NoReporter, Reporter, Update};
use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use reqwest::header::{self, HeaderMap};
use reqwest::{Client, StatusCode};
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
}

/// Replaces everything except letters, digits, `.`, `-` and `_` with `_`.
/// The result can still be empty or consist only of dots; callers must check that.
pub fn sanitize_component(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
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
        Some(query) => {
            let tag = format!("-{:08x}", fnv1a(query));
            match name.rfind('.') {
                Some(dot) if dot > 0 => format!("{}{}{}", &name[..dot], tag, &name[dot..]),
                _ => format!("{name}{tag}"),
            }
        }
    }
}

/// ETag takes priority; otherwise fall back to Last-Modified.
fn validator(headers: &HeaderMap) -> Option<String> {
    for name in [header::ETAG, header::LAST_MODIFIED] {
        if let Some(v) = headers.get(name).and_then(|v| v.to_str().ok()) {
            return Some(v.to_string());
        }
    }
    None
}

/// Convenience wrapper: downloads `url` into `out_dir` without any progress output.
pub async fn download(client: &Client, url: &Url, out_dir: &Path) -> Result<PathBuf> {
    Ok(fetch(client, url, out_dir, &NoReporter).await?.path)
}

/// Downloads `url` into `out_dir`, resuming a previous partial download if possible.
pub async fn fetch(
    client: &Client,
    url: &Url,
    out_dir: &Path,
    reporter: &dyn Reporter,
) -> Result<Fetched> {
    reporter.report(Update::Started { url: url.clone() });
    fs::create_dir_all(out_dir).await?;

    let name = file_name_from_url(url);
    let final_path = out_dir.join(&name);
    let part_path = out_dir.join(format!("{name}.part"));
    let meta_path = out_dir.join(format!("{name}.part.meta"));

    // How many bytes we already have, and the validator saved earlier
    let mut offset = fs::metadata(&part_path).await.map(|m| m.len()).unwrap_or(0);
    let saved_validator = fs::read_to_string(&meta_path).await.ok();

    let mut req = client.get(url.clone());
    if offset > 0 {
        req = req.header(header::RANGE, format!("bytes={offset}-"));
        if let Some(v) = &saved_validator {
            req = req.header(header::IF_RANGE, v.trim());
        }
    }

    let resp = req.send().await.context("HTTP request failed")?;
    let status = resp.status();
    let final_url = resp.url().clone();
    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    // .part was already complete: the server says the offset is past the end
    if status == StatusCode::RANGE_NOT_SATISFIABLE {
        fs::rename(&part_path, &final_path).await?;
        let _ = fs::remove_file(&meta_path).await;
        return Ok(Fetched {
            path: final_path,
            final_url,
            content_type,
        });
    }
    if !status.is_success() {
        bail!("server responded with {status}");
    }

    let resuming = status == StatusCode::PARTIAL_CONTENT;
    if !resuming {
        // 200: start from scratch (no .part, server ignores Range, or the file changed)
        offset = 0;
    }

    // Save the validator for a possible later resume
    if let Some(v) = validator(resp.headers()) {
        fs::write(&meta_path, v).await?;
    } else {
        let _ = fs::remove_file(&meta_path).await;
    }

    // Total size = offset + remaining bytes (Content-Length covers only the rest on a 206)
    let total = resp.content_length().map(|n| n + offset);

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
                // Persist what we already received so the next run can resume from here
                file.flush().await?;
                return Err(anyhow::Error::new(e).context("connection interrupted during download"));
            }
        };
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
    fn sanitize_replaces_unsafe_characters() {
        assert_eq!(sanitize_component("a b/c:d"), "a_b_c_d");
        assert_eq!(sanitize_component("ok-file_1.txt"), "ok-file_1.txt");
    }
}
