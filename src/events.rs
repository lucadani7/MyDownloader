//! Progress events: the engine reports what it is doing through a [`Reporter`], so each
//! front end (terminal, GUI, tests) decides how to show it.

use std::path::PathBuf;
use std::time::Duration;
use url::Url;

#[derive(Debug, Clone)]
pub enum Update {
    /// A saved crawl is being continued.
    Resuming { done: usize, pending: usize },
    /// A download is starting.
    Started { url: Url },
    /// Bytes received so far (including bytes kept from an earlier run) and the total, if known.
    /// Sent at most a few times per second per download.
    Progress {
        url: Url,
        downloaded: u64,
        total: Option<u64>,
    },
    /// The file is complete and saved at `path`.
    Saved { url: Url, path: PathBuf },
    /// The URL could not be downloaded.
    Failed { url: Url, error: String },
    /// A temporary failure: the download is tried again after `delay`.
    Retrying {
        url: Url,
        /// Number of the coming attempt (2 = the first retry).
        attempt: u32,
        max_attempts: u32,
        delay: Duration,
        reason: String,
    },
    /// `--sync`: the file on disk is still current (the server said `304 Not Modified`, or
    /// the download turned out identical). Nothing was changed.
    Unchanged { url: Url },
    /// The URL was left out on purpose (filter, robots.txt, size limit). Not an error.
    Excluded { url: Url, reason: String },
    /// Something the user should know that does not belong to one URL (for example: the
    /// built-in HTTP client gave up on a server and `reqwest` took over).
    Notice { text: String },
}

/// Receives updates from the engine. Called from many tasks at once, so it must be thread-safe
/// and should return quickly.
pub trait Reporter: Send + Sync {
    fn report(&self, update: Update);
}

/// A reporter that ignores everything.
pub struct NoReporter;

impl Reporter for NoReporter {
    fn report(&self, _update: Update) {}
}
