mod common;

use common::{saved, site, TestServer};
use mydownloader::crawler::{crawl_with_cancel, Config, Summary};
use mydownloader::events::{NoReporter, Reporter, Update};
use std::path::Path;

async fn run(server: &TestServer, depth: u32, out: &Path) -> Summary {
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
        std::future::pending::<()>(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn depth_0_downloads_only_the_start_url() {
    let server = site().await;
    let dir = tempfile::tempdir().unwrap();

    let s = run(&server, 0, dir.path()).await;

    assert_eq!((s.downloaded, s.failed), (1, 0));
    assert!(saved(dir.path(), "index.html"));
    assert!(!saved(dir.path(), "page2.html"));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn depth_1_downloads_everything_the_page_links_to() {
    let server = site().await;
    let dir = tempfile::tempdir().unwrap();

    let s = run(&server, 1, dir.path()).await;

    // index + page2 + file.bin + img/a.png succeed; /missing/gone.bin fails but doesn't stop the crawl
    assert_eq!((s.downloaded, s.failed), (4, 1));
    for f in ["index.html", "page2.html", "file.bin", "img/a.png"] {
        assert!(saved(dir.path(), f), "missing {f}");
    }
    assert!(!saved(dir.path(), "deep.html")); // one level too deep
}

#[tokio::test]
async fn depth_2_follows_links_of_linked_pages() {
    let server = site().await;
    let dir = tempfile::tempdir().unwrap();

    run(&server, 2, dir.path()).await;

    assert!(saved(dir.path(), "deep.html"));
    assert!(!saved(dir.path(), "deeper.bin"));
}

#[tokio::test]
async fn depth_3_reaches_deeper_files_and_never_fetches_a_page_twice() {
    let server = site().await;
    let dir = tempfile::tempdir().unwrap();

    run(&server, 3, dir.path()).await;

    assert!(saved(dir.path(), "deeper.bin"));
    let index_requests = server
        .requests()
        .iter()
        .filter(|r| r.path == "/index.html")
        .count();
    assert_eq!(index_requests, 1); // page2 links back to index, but it is already visited
}

#[tokio::test]
async fn urls_with_different_queries_get_different_files_but_aliases_are_fetched_once() {
    let server = TestServer::start(common::make_body(10), "\"v1\"").await;
    server.add_route(
        "/index.html",
        "text/html",
        br#"<a href="/index.html?v=2">other query</a> <a href="/index.html?v=3">another</a>
            <a href="/">root</a> <a href="/index.html#top">top</a>"#
            .to_vec(),
    );
    let dir = tempfile::tempdir().unwrap();

    let s = run(&server, 1, dir.path()).await;

    // `/` and `#top` are the same file as /index.html (skipped); the two queries are new files
    assert_eq!((s.downloaded, s.failed), (3, 0));
    let mut paths: Vec<String> = server.requests().into_iter().map(|r| r.path).collect();
    paths.sort();
    assert_eq!(paths, ["/index.html", "/index.html?v=2", "/index.html?v=3"]);

    let host_dir = dir.path().join("127.0.0.1");
    let names: Vec<String> = std::fs::read_dir(host_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 3);
    assert!(names.contains(&"index.html".to_string()));
}

/// Collects every update so a test can inspect them.
struct Collect(std::sync::Mutex<Vec<Update>>);

impl Reporter for Collect {
    fn report(&self, update: Update) {
        self.0.lock().unwrap().push(update);
    }
}

#[tokio::test]
async fn reports_started_progress_saved_and_failed_updates() {
    let server = site().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config {
        max_depth: 1,
        out: dir.path().to_path_buf(),
        jobs: 4,
        any_host: false,
        fresh: false,
        respect_robots: false,
        ..Config::default()
    };
    let collect = Collect(Default::default());

    crawl_with_cancel(
        &reqwest::Client::new(),
        server.url("/index.html"),
        &cfg,
        &collect,
        std::future::pending::<()>(),
    )
    .await
    .unwrap();

    let updates = collect.0.lock().unwrap();
    let count = |f: fn(&Update) -> bool| updates.iter().filter(|u| f(u)).count();
    assert_eq!(count(|u| matches!(u, Update::Started { .. })), 5); // 4 files + the broken link
    assert_eq!(count(|u| matches!(u, Update::Saved { .. })), 4);
    assert_eq!(count(|u| matches!(u, Update::Failed { .. })), 1);
    assert!(count(|u| matches!(u, Update::Progress { .. })) >= 4); // at least one per saved file
}
