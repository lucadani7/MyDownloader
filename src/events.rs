//! Progress events: the engine reports what it is doing through a [`Reporter`], so each
//! front end (terminal, GUI, tests) decides how to show it.

use std::path::PathBuf;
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
