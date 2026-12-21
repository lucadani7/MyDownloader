//! Breadth-first, depth-limited crawler.
//!
//! Depth semantics: the start URL is level 0. With `max_depth = 0` only the start URL is
//! downloaded; with `max_depth = 1` also everything it links to; with 2, the links found
//! in the HTML pages downloaded at level 1; and so on.
//!
//! Unless `any_host` is set, links are only *expanded* (parsed for further links) on the
//! start host. Files linked from there are still downloaded, wherever they live.
//!
//! Resuming: progress is recorded in a journal (`JOURNAL_FILE` inside the output directory).
//! Running the same crawl again continues from it: finished URLs are skipped, unfinished and
//! failed ones are fetched again (each file itself resumes via HTTP Range). The journal is
//! deleted once a crawl finishes without failures.

use crate::download::{fetch, file_name_from_url, sanitize_component, Fetched};
use crate::events::{Reporter, Update};
use crate::extract::extract_links;
use crate::journal::{self, Event, Journal};
use anyhow::Result;
use futures_util::stream::{self, StreamExt};
use reqwest::Client;
use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use url::Url;

/// Name of the journal file, created inside `Config::out`.
pub const JOURNAL_FILE: &str = ".mydownloader-crawl.jsonl";

pub struct Config {
    /// How many link levels to follow from the start URL.
    pub max_depth: u32,
    /// Root directory for downloads (files go to `<out>/<host>/<url path>`).
    pub out: PathBuf,
    /// Maximum number of simultaneous downloads.
    pub jobs: usize,
    /// Also follow links found on pages of other hosts.
    pub any_host: bool,
    /// Ignore a saved journal and start the crawl over.
    pub fresh: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    /// URLs downloaded during this run.
    pub downloaded: usize,
    /// URLs that failed during this run (they are retried on the next run).
    pub failed: usize,
    /// URLs skipped because an earlier run had already finished them.
    pub skipped: usize,
    /// The run was cancelled (Ctrl+C) before the crawl finished.
    pub interrupted: bool,
}

fn normalize(mut url: Url) -> Url {
    url.set_fragment(None);
    url
}

/// `<out>/<host>/<directories of the URL path>`; unsafe path components are dropped.
fn local_dir_for(url: &Url, root: &Path) -> PathBuf {
    let mut dir = root.to_path_buf();
    dir.push(sanitize_component(url.host_str().unwrap_or("unknown-host")));

    let segments: Vec<&str> = url.path_segments().map(|s| s.collect()).unwrap_or_default();
    if segments.len() > 1 {
        for segment in &segments[..segments.len() - 1] {
            let clean = sanitize_component(segment);
            if clean.is_empty() || clean.chars().all(|c| c == '.') {
                continue;
            }
            dir.push(clean);
        }
    }
    dir
}

/// The file a URL is saved to.
fn local_path_for(url: &Url, root: &Path) -> PathBuf {
    local_dir_for(url, root).join(file_name_from_url(url))
}

fn looks_like_html(fetched: &Fetched) -> bool {
    match &fetched.content_type {
        Some(ct) => {
            let ct = ct.to_ascii_lowercase();
            ct.contains("text/html") || ct.contains("application/xhtml")
        }
        None => matches!(
            fetched.path.extension().and_then(|e| e.to_str()),
            Some("html" | "htm")
        ),
    }
}

/// Downloads one URL and, if it is an HTML page we should expand, returns its links.
async fn process(
    client: &Client,
    url: &Url,
    level: u32,
    cfg: &Config,
    start_host: Option<&str>,
    reporter: &dyn Reporter,
) -> Result<Vec<Url>> {
    let dir = local_dir_for(url, &cfg.out);
    let fetched = fetch(client, url, &dir, reporter).await?;
    reporter.report(Update::Saved {
        url: url.clone(),
        path: fetched.path.clone(),
    });

    let expand = level < cfg.max_depth
        && (cfg.any_host || url.host_str() == start_host)
        && looks_like_html(&fetched);
    if !expand {
        return Ok(Vec::new());
    }

    let bytes = tokio::fs::read(&fetched.path).await?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(extract_links(&fetched.final_url, &text))
}

/// Crawls until done or until Ctrl+C is pressed.
pub async fn crawl(
    client: &Client,
    start: Url,
    cfg: &Config,
    reporter: &dyn Reporter,
) -> Result<Summary> {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    crawl_with_cancel(client, start, cfg, reporter, ctrl_c).await
}

/// Like [`crawl`], but stops (leaving a resumable journal) as soon as `cancel` completes.
pub async fn crawl_with_cancel<C>(
    client: &Client,
    start: Url,
    cfg: &Config,
    reporter: &dyn Reporter,
    cancel: C,
) -> Result<Summary>
where
    C: Future<Output = ()>,
{
    tokio::fs::create_dir_all(&cfg.out).await?;
    let journal_path = cfg.out.join(JOURNAL_FILE);

    let start_host = start.host_str().map(str::to_string);
    let start = normalize(start);

    // A saved journal is reused only if it belongs to exactly this crawl
    let previous = if cfg.fresh {
        None
    } else {
        journal::replay(&journal_path)?
    };
    let previous = previous.filter(|r| {
        matches!(&r.start, Some((u, d, a)) if *u == start && *d == cfg.max_depth && *a == cfg.any_host)
    });

    let mut summary = Summary::default();
    // Keyed by destination file: URLs that map to the same local file (`/` and `/index.html`)
    // are fetched only once, never concurrently. Query strings are part of the file name.
    let mut visited: HashSet<PathBuf> = HashSet::new();
    let mut by_level: BTreeMap<u32, Vec<Url>> = BTreeMap::new();

    let mut journal = match previous {
        Some(prev) => {
            for (url, level) in prev.queued {
                if !visited.insert(local_path_for(&url, &cfg.out)) {
                    continue;
                }
                if prev.done.contains(&url) {
                    summary.skipped += 1;
                } else {
                    by_level.entry(level).or_default().push(url);
                }
            }
            let pending: usize = by_level.values().map(Vec::len).sum();
            reporter.report(Update::Resuming {
                done: summary.skipped,
                pending,
            });
            Journal::open_append(&journal_path)?
        }
        None => {
            let mut j = Journal::create(&journal_path)?;
            j.append(&Event::Start {
                url: start.clone(),
                max_depth: cfg.max_depth,
                any_host: cfg.any_host,
            })?;
            j.append(&Event::Queued {
                url: start.clone(),
                level: 0,
            })?;
            visited.insert(local_path_for(&start, &cfg.out));
            by_level.entry(0).or_default().push(start);
            j
        }
    };

    tokio::pin!(cancel);

    'levels: for level in 0..=cfg.max_depth {
        let current = by_level.remove(&level).unwrap_or_default();
        if current.is_empty() {
            continue; // (not `break`: a resumed crawl can have work at deeper levels)
        }

        // The URLs of one level run concurrently (at most `jobs` at a time);
        // each result is journaled the moment it arrives.
        let mut results = Box::pin(
            stream::iter(current)
                .map(|url| {
                    let start_host = start_host.clone();
                    async move {
                        let res =
                            process(client, &url, level, cfg, start_host.as_deref(), reporter)
                                .await;
                        (url, res)
                    }
                })
                .buffer_unordered(cfg.jobs.max(1)),
        );

        loop {
            let next = tokio::select! {
                biased;
                _ = &mut cancel => None,
                item = results.next() => Some(item),
            };
            let item = match next {
                None => {
                    summary.interrupted = true;
                    break 'levels; // dropping `results` cancels the downloads in flight
                }
                Some(item) => item,
            };
            let Some((url, res)) = item else { break };

            match res {
                Ok(links) => {
                    // Journal the discovered links first, then mark this URL as done
                    for link in links {
                        let link = normalize(link);
                        if visited.insert(local_path_for(&link, &cfg.out)) {
                            journal.append(&Event::Queued {
                                url: link.clone(),
                                level: level + 1,
                            })?;
                            by_level.entry(level + 1).or_default().push(link);
                        }
                    }
                    journal.append(&Event::Done { url })?;
                    summary.downloaded += 1;
                }
                Err(e) => {
                    summary.failed += 1;
                    reporter.report(Update::Failed {
                        url: url.clone(),
                        error: format!("{e:#}"),
                    });
                }
            }
        }
    }

    drop(journal);
    if !summary.interrupted && summary.failed == 0 {
        let _ = std::fs::remove_file(&journal_path); // nothing left to resume
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_dir_mirrors_host_and_path() {
        let root = Path::new("out");
        let u = Url::parse("https://example.com/a/b/file.zip").unwrap();
        assert_eq!(local_dir_for(&u, root), Path::new("out/example.com/a/b"));
        let u = Url::parse("https://example.com/file.zip").unwrap();
        assert_eq!(local_dir_for(&u, root), Path::new("out/example.com"));
        let u = Url::parse("https://example.com/a/b/").unwrap();
        assert_eq!(local_dir_for(&u, root), Path::new("out/example.com/a/b"));
    }
}
