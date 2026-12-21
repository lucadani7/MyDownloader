//! Breadth-first, depth-limited crawler.
//!
//! Depth semantics: the start URL is level 0. With `max_depth = 0` only the start URL is
//! downloaded; with `max_depth = 1` also everything it links to; with 2, the links found
//! in the HTML pages downloaded at level 1; and so on.
//!
//! Unless `any_host` is set, links are only *expanded* (parsed for further links) on the
//! start host. Files linked from there are still downloaded, wherever they live.
//!
//! Speed: `connections` above 1 fetches big files in parallel segments, and `rate_limit`
//! caps the total download speed.
//!
//! Politeness: robots.txt is honored (unless `respect_robots` is off), requests to one host
//! can be spaced out (`delay`), temporary failures are retried (`retry`), and `filters`
//! skip URLs by pattern or files by size. Skipped URLs are counted in `Summary::excluded`.
//!
//! Files: every saved file is recorded in a manifest (`manifest.rs`) with its SHA-256 and
//! the validators the server sent. With `sync`, a later run asks the server about each file
//! (`If-None-Match`, `If-Modified-Since`) and downloads only what changed. With
//! `rewrite_links`, the links in the saved pages are pointed at the saved files, so the copy
//! can be browsed offline.
//!
//! Resuming: progress is recorded in a journal (`JOURNAL_FILE` inside the output directory).
//! Running the same crawl again continues from it: finished URLs are skipped, unfinished and
//! failed ones are fetched again (each file itself resumes via HTTP Range). The journal is
//! deleted once a crawl finishes without failures.

use crate::checksums::Checksums;
use crate::download::{
    fetch_with, file_name_from_url, sanitize_component, unique_file_name_from_url, FetchOptions,
    Fetched, Refused, Validators,
};
use crate::events::{Reporter, Update};
use crate::extract::{extract_css_links, extract_links};
use crate::filters::Filters;
use crate::http::Client;
use crate::journal::{self, Event, Journal};
use crate::manifest::{now_secs, sha256_file, Entry, Manifest};
use crate::polite::{Pacer, RateLimiter, RetryPolicy};
use crate::rewrite;
use crate::robots::RobotsCache;
use anyhow::{bail, Result};
use futures_util::stream::{self, StreamExt};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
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
    /// How temporary failures (5xx, 429, dropped connections) are retried.
    pub retry: RetryPolicy,
    /// Minimum time between two requests to the same host.
    pub delay: Duration,
    /// Read each site's robots.txt and skip what it forbids.
    pub respect_robots: bool,
    /// Which URLs and which file sizes are accepted.
    pub filters: Filters,
    /// Connections used for one big file (1 = a single connection).
    pub connections: usize,
    /// Limit for the total download speed, in bytes per second.
    pub rate_limit: Option<u64>,
    /// Update an earlier download: ask the server about every file we already have and
    /// fetch only what changed. Ignores a saved (interrupted) journal.
    pub sync: bool,
    /// The SHA-256 the start URL's file must have (hex, any case). A file that does not
    /// match is deleted and counts as failed.
    pub expect_sha256: Option<String>,
    /// Expected SHA-256 sums for any file, matched by name (see [`crate::checksums`]). A file
    /// with an entry that does not match is deleted and counts as failed; files without an
    /// entry are not checked.
    pub checksums: Checksums,
    /// When the crawl is done, point the links in the saved pages at the saved files.
    pub rewrite_links: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_depth: 1,
            out: PathBuf::from("downloads"),
            jobs: 4,
            any_host: false,
            fresh: false,
            retry: RetryPolicy::default(),
            delay: Duration::ZERO,
            respect_robots: true,
            filters: Filters::default(),
            connections: 1,
            rate_limit: None,
            sync: false,
            expect_sha256: None,
            checksums: Checksums::default(),
            rewrite_links: false,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    /// URLs downloaded during this run.
    pub downloaded: usize,
    /// URLs that failed during this run (they are retried on the next run).
    pub failed: usize,
    /// URLs skipped because an earlier run had already finished them.
    pub skipped: usize,
    /// URLs left out on purpose: filters, robots.txt or the size limit.
    pub excluded: usize,
    /// `sync` only: files the server confirmed are still current.
    pub unchanged: usize,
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

/// Are these two URLs one resource that merely maps to the same file name? `/` and
/// `/index.html` are (and `http` and `https`), `/a%3Ab.txt` and `/a_b.txt` are not.
fn same_resource(a: &Url, b: &Url) -> bool {
    let parts = |u: &Url| {
        let mut segments: Vec<String> = u
            .path_segments()
            .map(|s| s.map(str::to_string).collect())
            .unwrap_or_default();
        let last = segments.pop().unwrap_or_default();
        // an empty name and a name of only dots are saved as `index.html`
        let last = if last.is_empty() || last.chars().all(|c| c == '.') {
            "index.html".to_string()
        } else {
            last
        };
        (
            u.host_str().map(str::to_string),
            u.port(),
            segments,
            last,
            u.query().map(str::to_string),
        )
    };
    parts(a) == parts(b)
}

/// How a URL fits among the files this crawl has already put on its list.
enum Claim {
    /// A file name nobody else uses.
    Free,
    /// The same resource is already on the list: skip this one.
    Duplicate,
    /// A different URL has the name already (`:` and `_` both end up as `_`, `A.txt` and `a.txt` are one file on a Mac); this one is
    /// saved under another name.
    Renamed { clashes_with: Url, saved_as: String },
}

/// The key under which a file is claimed. Lowercase, because macOS and Windows do not tell
/// `Report.pdf` from `report.pdf`: two such files would overwrite each other there.
fn claim_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

/// Reserves the file `url` will be saved to. `claimed` maps files to the URL that has them;
/// a URL that had to be renamed is added to `renamed`.
fn claim(
    claimed: &mut HashMap<String, Url>,
    renamed: &Mutex<HashSet<Url>>,
    url: &Url,
    root: &Path,
) -> Claim {
    let plain = local_path_for(url, root);
    match claimed.get(&claim_key(&plain)) {
        None => {
            claimed.insert(claim_key(&plain), url.clone());
            Claim::Free
        }
        Some(owner) if same_resource(owner, url) => Claim::Duplicate,
        Some(owner) => {
            let name = unique_file_name_from_url(url);
            let unique = local_dir_for(url, root).join(&name);
            if claimed.contains_key(&claim_key(&unique)) {
                return Claim::Duplicate; // the same URL again (or a 1 in 4 billion clash)
            }
            let clashes_with = owner.clone();
            claimed.insert(claim_key(&unique), url.clone());
            renamed.lock().unwrap().insert(url.clone());
            Claim::Renamed {
                clashes_with,
                saved_as: name,
            }
        }
    }
}

fn announce_rename(reporter: &dyn Reporter, url: &Url, claim: &Claim) {
    if let Claim::Renamed {
        clashes_with,
        saved_as,
    } = claim
    {
        reporter.report(Update::Notice {
            text: format!("{url} has the same file name as {clashes_with}; saved as {saved_as}"),
        });
    }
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

fn looks_like_css(fetched: &Fetched) -> bool {
    match &fetched.content_type {
        Some(ct) => ct.to_ascii_lowercase().contains("text/css"),
        None => fetched.path.extension().and_then(|e| e.to_str()) == Some("css"),
    }
}

/// Everything a download task needs, bundled so it can be passed around by value.
#[derive(Clone, Copy)]
struct Ctx<'a> {
    client: &'a Client,
    cfg: &'a Config,
    start_host: Option<&'a str>,
    opts: &'a FetchOptions,
    robots: &'a RobotsCache,
    reporter: &'a dyn Reporter,
    manifest: &'a Mutex<Manifest>,
    /// URLs saved under a unique name because their plain name belongs to another URL.
    renamed: &'a Mutex<HashSet<Url>>,
}

/// What became of one URL.
enum Outcome {
    /// Done; the links found in it (empty unless it was an HTML page we expand).
    /// `unchanged`: nothing new was downloaded, the copy on disk is current.
    Links { links: Vec<Url>, unchanged: bool },
    /// Left out on purpose, for this reason.
    Excluded(String),
}

/// Downloads one URL and, if it is an HTML page we should expand, returns its links.
async fn process(ctx: Ctx<'_>, url: &Url, level: u32) -> Result<Outcome> {
    if ctx.cfg.respect_robots {
        let rules = ctx.robots.rules_for(ctx.client, url, &ctx.opts.pacer).await;
        if !rules.allows(url) {
            return Ok(Outcome::Excluded("disallowed by robots.txt".to_string()));
        }
    }

    let dir = local_dir_for(url, &ctx.cfg.out);

    // sync: what do we know about the copy on disk?
    let known: Option<Entry> = if ctx.cfg.sync {
        ctx.manifest.lock().unwrap().get(url).cloned()
    } else {
        None
    };
    let had_copy = known
        .as_ref()
        .is_some_and(|e| e.file_in(&ctx.cfg.out).is_file());
    let validators = known.as_ref().filter(|_| had_copy).map(|e| Validators {
        etag: e.etag.clone(),
        last_modified: e.last_modified.clone(),
    });
    let unique_name = ctx.renamed.lock().unwrap().contains(url);
    let conditional_opts;
    let opts = if validators.is_some() || unique_name {
        conditional_opts = FetchOptions {
            validators,
            unique_name,
            ..ctx.opts.clone()
        };
        &conditional_opts
    } else {
        ctx.opts
    };

    let fetched = match fetch_with(ctx.client, url, &dir, ctx.reporter, opts).await {
        Ok(fetched) => fetched,
        Err(err) => {
            if let Some(refused) = err.downcast_ref::<Refused>() {
                return Ok(Outcome::Excluded(refused.0.clone()));
            }
            return Err(err);
        }
    };

    let expand = level < ctx.cfg.max_depth
        && (ctx.cfg.any_host || url.host_str() == ctx.start_host)
        && (looks_like_html(&fetched) || looks_like_css(&fetched));

    // The server says our copy is current: no download, and the links we saved still count
    if fetched.not_modified {
        ctx.reporter.report(Update::Unchanged { url: url.clone() });
        let links = match (&known, expand) {
            (Some(entry), true) => entry.links.clone(),
            _ => Vec::new(),
        };
        return Ok(Outcome::Links {
            links,
            unchanged: true,
        });
    }

    // A new or changed file: fingerprint it
    let path = fetched.path.clone();
    let (sha256, size) = tokio::task::spawn_blocking(move || -> std::io::Result<(String, u64)> {
        Ok((sha256_file(&path)?, std::fs::metadata(&path)?.len()))
    })
    .await??;

    let expected = [
        ctx.cfg.expect_sha256.as_deref().filter(|_| level == 0),
        // the name may be on the final URL after a redirect (`get.php?f=1` -> `/app.tar.gz`)
        ctx.cfg
            .checksums
            .lookup(url)
            .or_else(|| ctx.cfg.checksums.lookup(&fetched.final_url)),
    ];
    for expected in expected.into_iter().flatten() {
        if !expected.eq_ignore_ascii_case(&sha256) {
            let _ = tokio::fs::remove_file(&fetched.path).await;
            bail!(
                "checksum mismatch: expected SHA-256 {}, got {sha256}; the file was removed",
                expected.to_ascii_lowercase()
            );
        }
    }

    // Every link of an HTML page is saved with it (so a later sync run can follow the page
    // without downloading it again); only some of them are followed now
    let all_links = if looks_like_html(&fetched) {
        let bytes = tokio::fs::read(&fetched.path).await?;
        extract_links(&fetched.final_url, &String::from_utf8_lossy(&bytes))
    } else if looks_like_css(&fetched) {
        let bytes = tokio::fs::read(&fetched.path).await?;
        extract_css_links(&fetched.final_url, &String::from_utf8_lossy(&bytes))
    } else {
        Vec::new()
    };

    let relative = fetched
        .path
        .strip_prefix(&ctx.cfg.out)
        .unwrap_or(&fetched.path)
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");
    // the same bytes as the copy we had (a server without validators cannot say so itself)
    let unchanged = had_copy && known.as_ref().is_some_and(|e| e.sha256 == sha256);
    ctx.manifest.lock().unwrap().record(Entry {
        url: url.clone(),
        final_url: fetched.final_url.clone(),
        path: relative,
        size,
        sha256,
        etag: fetched.etag.clone(),
        last_modified: fetched.last_modified.clone(),
        content_type: fetched.content_type.clone(),
        fetched_at: now_secs(),
        links: all_links.clone(),
        rewritten_sha256: None,
    })?;

    if unchanged {
        ctx.reporter.report(Update::Unchanged { url: url.clone() });
    } else {
        ctx.reporter.report(Update::Saved {
            url: url.clone(),
            path: fetched.path.clone(),
        });
    }
    Ok(Outcome::Links {
        links: if expand { all_links } else { Vec::new() },
        unchanged,
    })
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
    let previous = if cfg.fresh || cfg.sync {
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
    // A different URL with the same file name (`/a b.txt`, `/a_b.txt`) is saved under another.
    let mut claimed: HashMap<String, Url> = HashMap::new();
    let renamed: Mutex<HashSet<Url>> = Mutex::new(HashSet::new());
    let mut by_level: BTreeMap<u32, Vec<Url>> = BTreeMap::new();

    let mut journal = match previous {
        Some(prev) => {
            for (url, level) in prev.queued {
                let claim = claim(&mut claimed, &renamed, &url, &cfg.out);
                if matches!(claim, Claim::Duplicate) {
                    continue;
                }
                announce_rename(reporter, &url, &claim);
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
            claim(&mut claimed, &renamed, &start, &cfg.out);
            by_level.entry(0).or_default().push(start);
            j
        }
    };

    tokio::pin!(cancel);
    let manifest = Mutex::new(Manifest::open(&cfg.out)?);

    let opts = FetchOptions {
        retry: cfg.retry.clone(),
        pacer: Pacer::new(cfg.delay),
        max_size: cfg.filters.max_size,
        connections: cfg.connections,
        rate_limit: cfg.rate_limit.map(RateLimiter::new),
        ..FetchOptions::default()
    };
    let robots = RobotsCache::default();
    let ctx = Ctx {
        client,
        cfg,
        start_host: start_host.as_deref(),
        opts: &opts,
        robots: &robots,
        reporter,
        manifest: &manifest,
        renamed: &renamed,
    };

    'levels: for level in 0..=cfg.max_depth {
        let current = by_level.remove(&level).unwrap_or_default();
        if current.is_empty() {
            continue; // (not `break`: a resumed crawl can have work at deeper levels)
        }

        // The URLs of one level run concurrently (at most `jobs` at a time);
        // each result is journaled the moment it arrives.
        let mut results = Box::pin(
            stream::iter(current)
                .map(|url| async move {
                    let res = process(ctx, &url, level).await;
                    (url, res)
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
                Ok(Outcome::Links { links, unchanged }) => {
                    // Journal the discovered links first, then mark this URL as done
                    for link in links {
                        let link = normalize(link);
                        let claim = claim(&mut claimed, &renamed, &link, &cfg.out);
                        if matches!(claim, Claim::Duplicate) {
                            continue;
                        }
                        if let Err(reason) = cfg.filters.check(&link) {
                            summary.excluded += 1;
                            reporter.report(Update::Excluded { url: link, reason });
                            continue;
                        }
                        announce_rename(reporter, &link, &claim);
                        journal.append(&Event::Queued {
                            url: link.clone(),
                            level: level + 1,
                        })?;
                        by_level.entry(level + 1).or_default().push(link);
                    }
                    journal.append(&Event::Done { url })?;
                    if unchanged {
                        summary.unchanged += 1;
                    } else {
                        summary.downloaded += 1;
                    }
                }
                Ok(Outcome::Excluded(reason)) => {
                    // Decided on purpose, so it is not retried when the crawl is resumed
                    journal.append(&Event::Done { url: url.clone() })?;
                    summary.excluded += 1;
                    reporter.report(Update::Excluded { url, reason });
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

    let mut manifest = manifest.into_inner().unwrap();
    if !summary.interrupted && cfg.rewrite_links {
        let text = match rewrite::rewrite_site(&cfg.out, &mut manifest) {
            Ok(done) => format!(
                "made {} links work offline in {} pages{}",
                done.links,
                done.pages,
                if done.skipped > 0 {
                    format!(
                        " ({} pages are not UTF-8 and were left alone)",
                        done.skipped
                    )
                } else {
                    String::new()
                }
            ),
            Err(e) => format!("could not rewrite the links for offline browsing: {e}"),
        };
        reporter.report(Update::Notice { text });
    }
    let _ = manifest.compact();
    drop(manifest);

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
