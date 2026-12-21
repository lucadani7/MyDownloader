mod common;

use common::{make_body, saved, site, TestServer};
use mydownloader::crawler::{crawl_with_cancel, Config, Summary};
use mydownloader::download::{fetch_with, FetchOptions, Fetched, Refused};
use mydownloader::events::NoReporter;
use mydownloader::filters::Filters;
use mydownloader::polite::RetryPolicy;
use std::path::Path;
use std::time::{Duration, Instant};

fn quick_retries(max_attempts: u32) -> RetryPolicy {
    RetryPolicy {
        max_attempts,
        base_delay: Duration::from_millis(10),
        max_delay: Duration::from_secs(5),
    }
}

async fn fetch_file(
    server: &TestServer,
    path: &str,
    dir: &Path,
    opts: &FetchOptions,
) -> anyhow::Result<Fetched> {
    fetch_with(
        &reqwest::Client::new(),
        &server.url(path),
        dir,
        &NoReporter,
        opts,
    )
    .await
}

fn count(server: &TestServer, path: &str) -> usize {
    server.requests().iter().filter(|r| r.path == path).count()
}

// ---------------------------------------------------------------- retries

#[tokio::test]
async fn retries_a_temporary_error_until_it_works() {
    let server = TestServer::start(make_body(1_000), "\"v1\"").await;
    server.fail_next("/data.bin", 2, "503 Service Unavailable", None);
    let dir = tempfile::tempdir().unwrap();
    let opts = FetchOptions {
        retry: quick_retries(4),
        ..FetchOptions::default()
    };

    let fetched = fetch_file(&server, "/data.bin", dir.path(), &opts)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&fetched.path).unwrap(), make_body(1_000));
    assert_eq!(server.requests().len(), 3); // two failures, then success
}

#[tokio::test]
async fn gives_up_after_the_last_attempt() {
    let server = TestServer::start(make_body(1_000), "\"v1\"").await;
    server.fail_next("/data.bin", 10, "503 Service Unavailable", None);
    let dir = tempfile::tempdir().unwrap();
    let opts = FetchOptions {
        retry: quick_retries(3),
        ..FetchOptions::default()
    };

    let err = fetch_file(&server, "/data.bin", dir.path(), &opts)
        .await
        .unwrap_err();

    let message = format!("{err:#}");
    assert!(message.contains("giving up after 3 attempts"), "{message}");
    assert!(message.contains("503"), "{message}");
    assert_eq!(server.requests().len(), 3);
}

#[tokio::test]
async fn does_not_retry_a_permanent_error() {
    let server = TestServer::start(make_body(1_000), "\"v1\"").await;
    let dir = tempfile::tempdir().unwrap();
    let opts = FetchOptions {
        retry: quick_retries(4),
        ..FetchOptions::default()
    };

    let err = fetch_file(&server, "/missing/x.bin", dir.path(), &opts)
        .await
        .unwrap_err();

    assert!(format!("{err:#}").contains("404"));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn waits_as_long_as_retry_after_says() {
    let server = TestServer::start(make_body(1_000), "\"v1\"").await;
    server.fail_next("/data.bin", 1, "429 Too Many Requests", Some(1));
    let dir = tempfile::tempdir().unwrap();
    let opts = FetchOptions {
        retry: quick_retries(3),
        ..FetchOptions::default()
    };

    let started = Instant::now();
    fetch_file(&server, "/data.bin", dir.path(), &opts)
        .await
        .unwrap();

    // the backoff alone would be 10 ms; the server asked for a second
    assert!(started.elapsed() >= Duration::from_millis(900));
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn a_huge_retry_after_is_capped() {
    let server = TestServer::start(make_body(1_000), "\"v1\"").await;
    server.fail_next("/data.bin", 1, "503 Service Unavailable", Some(3_600));
    let dir = tempfile::tempdir().unwrap();
    let opts = FetchOptions {
        retry: RetryPolicy {
            max_attempts: 3,
            base_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(50),
        },
        ..FetchOptions::default()
    };

    let started = Instant::now();
    fetch_file(&server, "/data.bin", dir.path(), &opts)
        .await
        .unwrap();

    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn a_dropped_connection_is_retried_and_resumes() {
    let body = make_body(1_000_000);
    let server = TestServer::start(body.clone(), "\"v1\"").await;
    server.interrupt_first_response_at(300_000);
    let dir = tempfile::tempdir().unwrap();
    let opts = FetchOptions {
        retry: quick_retries(3),
        ..FetchOptions::default()
    };

    let fetched = fetch_file(&server, "/data.bin", dir.path(), &opts)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&fetched.path).unwrap(), body);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].range.is_some(), "the retry should send Range");
}

// ---------------------------------------------------------------- size limit

#[tokio::test]
async fn refuses_a_file_over_the_size_limit() {
    let server = TestServer::start(make_body(5_000), "\"v1\"").await;
    let dir = tempfile::tempdir().unwrap();
    let opts = FetchOptions {
        max_size: Some(1_000),
        ..FetchOptions::default()
    };

    let err = fetch_file(&server, "/big.bin", dir.path(), &opts)
        .await
        .unwrap_err();

    assert!(err.is::<Refused>(), "{err:#}");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn accepts_a_file_exactly_at_the_limit() {
    let server = TestServer::start(make_body(5_000), "\"v1\"").await;
    let dir = tempfile::tempdir().unwrap();
    let opts = FetchOptions {
        max_size: Some(5_000),
        ..FetchOptions::default()
    };

    let fetched = fetch_file(&server, "/ok.bin", dir.path(), &opts)
        .await
        .unwrap();

    assert_eq!(std::fs::metadata(&fetched.path).unwrap().len(), 5_000);
}

// ---------------------------------------------------------------- crawling

/// Crawls the test site from `/index.html`. By default robots.txt is ignored and nothing is
/// retried; `tweak` changes that.
async fn run(
    server: &TestServer,
    depth: u32,
    out: &Path,
    tweak: impl FnOnce(&mut Config),
) -> Summary {
    let mut cfg = Config {
        max_depth: depth,
        out: out.to_path_buf(),
        respect_robots: false,
        retry: RetryPolicy::none(),
        ..Config::default()
    };
    tweak(&mut cfg);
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
async fn robots_txt_is_honored() {
    let server = site().await;
    server.add_route(
        "/robots.txt",
        "text/plain",
        b"User-agent: *\nDisallow: /page2.html\n".to_vec(),
    );
    let dir = tempfile::tempdir().unwrap();

    let s = run(&server, 3, dir.path(), |c| c.respect_robots = true).await;

    // index, file.bin and a.png; the broken link fails; page2 is forbidden
    assert_eq!((s.downloaded, s.failed, s.excluded), (3, 1, 1));
    assert!(saved(dir.path(), "index.html"));
    assert!(!saved(dir.path(), "page2.html"));
    assert_eq!(count(&server, "/page2.html"), 0);
    assert_eq!(count(&server, "/robots.txt"), 1); // fetched once, however many URLs
}

#[tokio::test]
async fn robots_txt_can_be_ignored() {
    let server = site().await;
    server.add_route(
        "/robots.txt",
        "text/plain",
        b"User-agent: *\nDisallow: /\n".to_vec(),
    );
    let dir = tempfile::tempdir().unwrap();

    let s = run(&server, 1, dir.path(), |_| {}).await;

    assert_eq!(s.excluded, 0);
    assert!(saved(dir.path(), "page2.html"));
    assert_eq!(count(&server, "/robots.txt"), 0);
}

#[tokio::test]
async fn an_unreadable_robots_txt_forbids_everything() {
    let server = site().await;
    server.fail_next("/robots.txt", 5, "500 Internal Server Error", None);
    let dir = tempfile::tempdir().unwrap();

    let s = run(&server, 1, dir.path(), |c| c.respect_robots = true).await;

    assert_eq!((s.downloaded, s.excluded), (0, 1));
    let paths: Vec<String> = server.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(paths, ["/robots.txt"]);
}

#[tokio::test]
async fn exclude_pattern_skips_matching_urls() {
    let server = site().await;
    let dir = tempfile::tempdir().unwrap();

    let s = run(&server, 1, dir.path(), |c| {
        c.filters = Filters::new(&[], &[r"\.png$".to_string()], None).unwrap();
    })
    .await;

    // index, page2 and file.bin; the broken link fails; a.png is skipped
    assert_eq!((s.downloaded, s.failed, s.excluded), (3, 1, 1));
    assert!(!saved(dir.path(), "img/a.png"));
    assert_eq!(count(&server, "/img/a.png"), 0);
}

#[tokio::test]
async fn include_pattern_keeps_only_matching_urls() {
    let server = site().await;
    let dir = tempfile::tempdir().unwrap();

    let s = run(&server, 1, dir.path(), |c| {
        c.filters = Filters::new(&[r"\.bin$".to_string()], &[], None).unwrap();
    })
    .await;

    // the start URL is always fetched; of its links only file.bin and gone.bin match
    assert_eq!((s.downloaded, s.failed, s.excluded), (2, 1, 2));
    assert!(saved(dir.path(), "file.bin"));
    assert!(!saved(dir.path(), "page2.html"));
}

#[tokio::test]
async fn size_limit_skips_big_files_without_failing() {
    let server = site().await;
    let dir = tempfile::tempdir().unwrap();

    let s = run(&server, 1, dir.path(), |c| {
        c.filters = Filters::new(&[], &[], Some(2_500)).unwrap();
    })
    .await;

    // file.bin (2000 bytes) fits, a.png (3000) does not
    assert_eq!((s.downloaded, s.failed, s.excluded), (3, 1, 1));
    assert!(saved(dir.path(), "file.bin"));
    assert!(!saved(dir.path(), "img/a.png"));
}

#[tokio::test]
async fn requests_to_one_host_are_spaced_out() {
    let server = site().await;
    let dir = tempfile::tempdir().unwrap();

    let started = Instant::now();
    run(&server, 1, dir.path(), |c| {
        c.delay = Duration::from_millis(100)
    })
    .await;
    let total = started.elapsed();

    let times: Vec<Instant> = server.requests().iter().map(|r| r.at).collect();
    assert_eq!(times.len(), 5); // index, page2, file.bin, a.png, gone.bin
    for pair in times.windows(2) {
        assert!(pair[1].duration_since(pair[0]) >= Duration::from_millis(60));
    }
    assert!(total >= Duration::from_millis(350), "{total:?}");
}

#[tokio::test]
async fn a_crawl_retries_a_flaky_file() {
    let server = site().await;
    server.fail_next("/file.bin", 1, "503 Service Unavailable", None);
    let dir = tempfile::tempdir().unwrap();

    let s = run(&server, 1, dir.path(), |c| c.retry = quick_retries(3)).await;

    assert_eq!((s.downloaded, s.failed), (4, 1)); // only the broken link still fails
    assert!(saved(dir.path(), "file.bin"));
    assert_eq!(count(&server, "/file.bin"), 2);
}
