mod common;

use common::{saved, site, TestServer};
use mydownloader::crawler::{crawl_with_cancel, Config, Summary, JOURNAL_FILE};
use mydownloader::events::NoReporter;
use mydownloader::journal::{Event, Journal};
use std::future::Future;
use std::path::Path;

async fn run_with<F: Future<Output = ()>>(
    server: &TestServer,
    depth: u32,
    out: &Path,
    cancel: F,
) -> Summary {
    let cfg = Config {
        max_depth: depth,
        out: out.to_path_buf(),
        jobs: 4,
        any_host: false,
        fresh: false,
        respect_robots: false,
        ..Config::default()
    };
    crawl_with_cancel(
        &reqwest::Client::new(),
        server.url("/index.html"),
        &cfg,
        &NoReporter,
        cancel,
    )
    .await
    .unwrap()
}

async fn run(server: &TestServer, depth: u32, out: &Path) -> Summary {
    run_with(server, depth, out, std::future::pending::<()>()).await
}

fn count(server: &TestServer, path: &str) -> usize {
    server.requests().iter().filter(|r| r.path == path).count()
}

#[tokio::test]
async fn cancelled_crawl_can_be_resumed_to_completion() {
    let server = site().await;
    let dir = tempfile::tempdir().unwrap();

    // Cancelled before anything is downloaded (the cancel future is already complete)
    let first = run_with(&server, 2, dir.path(), std::future::ready(())).await;
    assert!(first.interrupted);
    assert_eq!(first.downloaded, 0);
    assert!(server.requests().is_empty());
    assert!(dir.path().join(JOURNAL_FILE).exists());

    // Same command again: the whole crawl completes
    let second = run(&server, 2, dir.path()).await;
    assert!(!second.interrupted);
    // index, page2, file.bin, img/a.png, deep.html; /missing/gone.bin fails
    assert_eq!(
        (second.downloaded, second.failed, second.skipped),
        (5, 1, 0)
    );
    assert!(saved(dir.path(), "deep.html"));
}

#[tokio::test]
async fn resumes_from_a_journal_left_by_a_crash() {
    let server = site().await;
    let dir = tempfile::tempdir().unwrap();
    let u = |p: &str| server.url(p);

    // State after a crash: index.html was finished and its links queued, nothing else done
    let mut j = Journal::create(&dir.path().join(JOURNAL_FILE)).unwrap();
    j.append(&Event::Start {
        url: u("/index.html"),
        max_depth: 1,
        any_host: false,
    })
    .unwrap();
    j.append(&Event::Queued {
        url: u("/index.html"),
        level: 0,
    })
    .unwrap();
    j.append(&Event::Queued {
        url: u("/page2.html"),
        level: 1,
    })
    .unwrap();
    j.append(&Event::Queued {
        url: u("/file.bin"),
        level: 1,
    })
    .unwrap();
    j.append(&Event::Queued {
        url: u("/img/a.png"),
        level: 1,
    })
    .unwrap();
    j.append(&Event::Done {
        url: u("/index.html"),
    })
    .unwrap();
    drop(j);

    let s = run(&server, 1, dir.path()).await;

    assert_eq!((s.downloaded, s.failed, s.skipped), (3, 0, 1));
    assert_eq!(count(&server, "/index.html"), 0); // not fetched again
    assert!(saved(dir.path(), "page2.html"));
    assert!(saved(dir.path(), "file.bin"));
    assert!(saved(dir.path(), "img/a.png"));
    assert!(!saved(dir.path(), "index.html")); // proves it was skipped, not re-downloaded
    assert!(!dir.path().join(JOURNAL_FILE).exists()); // clean finish removes the journal
}

#[tokio::test]
async fn rerun_retries_only_the_failed_urls() {
    let server = site().await;
    let dir = tempfile::tempdir().unwrap();

    let first = run(&server, 1, dir.path()).await;
    assert_eq!((first.downloaded, first.failed), (4, 1));
    assert!(dir.path().join(JOURNAL_FILE).exists()); // kept because something failed
    let before = server.requests().len();

    let second = run(&server, 1, dir.path()).await;

    assert_eq!(
        (second.downloaded, second.failed, second.skipped),
        (0, 1, 4)
    );
    let requests = server.requests();
    assert_eq!(requests.len(), before + 1);
    assert_eq!(requests.last().unwrap().path, "/missing/gone.bin");
}

#[tokio::test]
async fn journal_is_removed_after_a_clean_crawl() {
    let server = site().await;
    let dir = tempfile::tempdir().unwrap();

    run(&server, 0, dir.path()).await;

    assert!(!dir.path().join(JOURNAL_FILE).exists());
}

#[tokio::test]
async fn different_parameters_start_a_fresh_crawl() {
    let server = site().await;
    let dir = tempfile::tempdir().unwrap();

    run(&server, 1, dir.path()).await; // leaves a journal (one URL failed)
    let s = run(&server, 0, dir.path()).await; // other depth: the journal does not apply

    assert_eq!((s.downloaded, s.skipped), (1, 0));
    assert_eq!(count(&server, "/index.html"), 2);
}
