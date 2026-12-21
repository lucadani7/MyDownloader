mod common;

use common::{make_body, TestServer};
use mydownloader::download::{fetch_with, FetchOptions, Fetched, Refused};
use mydownloader::events::NoReporter;
use mydownloader::polite::{RateLimiter, RetryPolicy};
use std::path::Path;
use std::time::{Duration, Instant};

const BODY_LEN: usize = 1_000_000;

/// Four connections, and segments small enough for the test files to be cut up.
fn four_connections() -> FetchOptions {
    FetchOptions {
        connections: 4,
        min_segment_size: 64 * 1024,
        ..FetchOptions::default()
    }
}

fn quick_retries() -> RetryPolicy {
    RetryPolicy {
        max_attempts: 3,
        base_delay: Duration::from_millis(10),
        max_delay: Duration::from_secs(1),
        jitter: 0.0,
    }
}

async fn fetch_file(
    server: &TestServer,
    dir: &Path,
    opts: &FetchOptions,
) -> anyhow::Result<Fetched> {
    fetch_with(
        &common::client(),
        &server.url("/data.bin"),
        dir,
        &NoReporter,
        opts,
    )
    .await
}

fn requests_with(server: &TestServer, method: &str) -> Vec<common::RecordedRequest> {
    server
        .requests()
        .into_iter()
        .filter(|r| r.method == method)
        .collect()
}

fn files_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// "bytes=250000-499999" -> (250000, 499999)
fn range_of(request: &common::RecordedRequest) -> (u64, u64) {
    let value = request.range.as_ref().expect("a Range header");
    let (start, end) = value
        .strip_prefix("bytes=")
        .and_then(|v| v.split_once('-'))
        .expect("bytes=START-END");
    (start.parse().unwrap(), end.parse().unwrap())
}

#[tokio::test]
async fn a_big_file_is_fetched_in_parallel_segments() {
    let body = make_body(BODY_LEN);
    let server = TestServer::start(body.clone(), "\"v1\"").await;
    let dir = tempfile::tempdir().unwrap();

    let fetched = fetch_file(&server, dir.path(), &four_connections())
        .await
        .unwrap();

    assert_eq!(std::fs::read(&fetched.path).unwrap(), body);
    assert_eq!(files_in(dir.path()), ["data.bin"]); // no .part or .segs left behind

    assert_eq!(requests_with(&server, "HEAD").len(), 1);
    let gets = requests_with(&server, "GET");
    let mut ranges: Vec<String> = gets.iter().map(|r| r.range.clone().unwrap()).collect();
    ranges.sort();
    assert_eq!(
        ranges,
        [
            "bytes=0-249999",
            "bytes=250000-499999",
            "bytes=500000-749999",
            "bytes=750000-999999"
        ]
    );
    // the validator travels with every segment request
    assert!(gets.iter().all(|r| r.if_range.as_deref() == Some("\"v1\"")));
}

#[tokio::test]
async fn a_server_that_refuses_head_is_probed_with_a_one_byte_range() {
    let body = make_body(BODY_LEN);
    let server = TestServer::start(body.clone(), "\"v1\"").await;
    server.set_reject_head(true);
    let dir = tempfile::tempdir().unwrap();

    let fetched = fetch_file(&server, dir.path(), &four_connections())
        .await
        .unwrap();

    assert_eq!(std::fs::read(&fetched.path).unwrap(), body);
    assert_eq!(files_in(dir.path()), ["data.bin"]);
    // HEAD was tried once and refused, then bytes=0-0 gave the size
    assert_eq!(requests_with(&server, "HEAD").len(), 1);
    let gets = requests_with(&server, "GET");
    let ranges: Vec<String> = gets.iter().map(|r| r.range.clone().unwrap()).collect();
    assert_eq!(ranges[0], "bytes=0-0");
    assert_eq!(ranges.len(), 5, "{ranges:?}"); // the probe and four segments
}

#[tokio::test]
async fn a_server_that_refuses_head_and_ranges_gets_one_connection() {
    let body = make_body(BODY_LEN);
    let server = TestServer::start(body.clone(), "\"v1\"").await;
    server.set_reject_head(true);
    server.set_support_range(false);
    let dir = tempfile::tempdir().unwrap();

    let fetched = fetch_file(&server, dir.path(), &four_connections())
        .await
        .unwrap();

    assert_eq!(std::fs::read(&fetched.path).unwrap(), body);
    assert_eq!(files_in(dir.path()), ["data.bin"]);
}

#[tokio::test]
async fn a_small_file_uses_one_connection() {
    let body = make_body(10_000);
    let server = TestServer::start(body.clone(), "\"v1\"").await;
    let dir = tempfile::tempdir().unwrap();

    let fetched = fetch_file(&server, dir.path(), &four_connections())
        .await
        .unwrap();

    assert_eq!(std::fs::read(&fetched.path).unwrap(), body);
    let gets = requests_with(&server, "GET");
    assert_eq!(gets.len(), 1);
    assert_eq!(gets[0].range, None);
}

#[tokio::test]
async fn a_server_without_ranges_gets_one_connection() {
    let body = make_body(BODY_LEN);
    let server = TestServer::start(body.clone(), "\"v1\"").await;
    server.set_support_range(false);
    let dir = tempfile::tempdir().unwrap();

    let fetched = fetch_file(&server, dir.path(), &four_connections())
        .await
        .unwrap();

    assert_eq!(std::fs::read(&fetched.path).unwrap(), body);
    let gets = requests_with(&server, "GET");
    assert_eq!(gets.len(), 1);
    assert_eq!(gets[0].range, None);
}

#[tokio::test]
async fn an_interrupted_segment_resumes_where_it_stopped() {
    let body = make_body(BODY_LEN);
    let server = TestServer::start(body.clone(), "\"v1\"").await;
    server.interrupt_first_response_at(50_000);
    let dir = tempfile::tempdir().unwrap();

    // first run: one of the four connections dies 50 000 bytes into its segment
    let err = fetch_file(&server, dir.path(), &four_connections())
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("interrupted"), "{err:#}");
    assert!(dir.path().join("data.bin.part.segs").exists());
    assert!(!dir.path().join("data.bin").exists());

    // second run: only the missing rest of that segment is requested
    let fetched = fetch_file(&server, dir.path(), &four_connections())
        .await
        .unwrap();

    assert_eq!(std::fs::read(&fetched.path).unwrap(), body);
    assert_eq!(files_in(dir.path()), ["data.bin"]);
    let gets = requests_with(&server, "GET");
    assert_eq!(gets.len(), 5); // four segments, then one continuation
    let (start, end) = range_of(&gets[4]);
    let missing = end - start + 1;
    assert!(
        missing > 0 && missing < 250_000,
        "the continuation asked for {missing} bytes"
    );
}

#[tokio::test]
async fn a_dropped_segment_is_retried_automatically() {
    let body = make_body(BODY_LEN);
    let server = TestServer::start(body.clone(), "\"v1\"").await;
    server.interrupt_first_response_at(50_000);
    let dir = tempfile::tempdir().unwrap();
    let opts = FetchOptions {
        retry: quick_retries(),
        ..four_connections()
    };

    let fetched = fetch_file(&server, dir.path(), &opts).await.unwrap();

    assert_eq!(std::fs::read(&fetched.path).unwrap(), body);
    assert_eq!(requests_with(&server, "GET").len(), 5);
}

#[tokio::test]
async fn a_file_that_changed_is_downloaded_again_from_the_start() {
    let body = make_body(BODY_LEN);
    let server = TestServer::start(body, "\"v1\"").await;
    server.interrupt_first_response_at(50_000);
    let dir = tempfile::tempdir().unwrap();
    assert!(fetch_file(&server, dir.path(), &four_connections())
        .await
        .is_err());

    // the file changes on the server before the next run (same size, other content)
    let new_body: Vec<u8> = make_body(BODY_LEN).into_iter().rev().collect();
    server.set_body(new_body.clone(), "\"v2\"");
    let fetched = fetch_file(&server, dir.path(), &four_connections())
        .await
        .unwrap();

    assert_eq!(std::fs::read(&fetched.path).unwrap(), new_body);
    assert_eq!(requests_with(&server, "GET").len(), 4 + 4); // all four segments, again
}

#[tokio::test]
async fn the_size_limit_is_checked_before_any_segment_is_requested() {
    let server = TestServer::start(make_body(BODY_LEN), "\"v1\"").await;
    let dir = tempfile::tempdir().unwrap();
    let opts = FetchOptions {
        max_size: Some(1_000),
        ..four_connections()
    };

    let err = fetch_file(&server, dir.path(), &opts).await.unwrap_err();

    assert!(err.is::<Refused>(), "{err:#}");
    assert!(requests_with(&server, "GET").is_empty());
}

#[tokio::test]
async fn the_speed_limit_is_shared_by_all_connections() {
    let body = make_body(500_000);
    let server = TestServer::start(body.clone(), "\"v1\"").await;
    let dir = tempfile::tempdir().unwrap();
    let opts = FetchOptions {
        rate_limit: Some(RateLimiter::new(500_000)), // bytes per second
        ..four_connections()
    };

    let started = Instant::now();
    let fetched = fetch_file(&server, dir.path(), &opts).await.unwrap();

    // 500 000 bytes at 500 000 B/s, minus the free burst: about 0.9 s, not 0.2 s
    assert!(started.elapsed() >= Duration::from_millis(800));
    assert_eq!(std::fs::read(&fetched.path).unwrap(), body);
    assert_eq!(requests_with(&server, "GET").len(), 4);
}

#[tokio::test]
async fn the_speed_limit_also_applies_to_a_single_connection() {
    let body = make_body(500_000);
    let server = TestServer::start(body.clone(), "\"v1\"").await;
    let dir = tempfile::tempdir().unwrap();
    let opts = FetchOptions {
        rate_limit: Some(RateLimiter::new(500_000)),
        ..FetchOptions::default()
    };

    let started = Instant::now();
    let fetched = fetch_file(&server, dir.path(), &opts).await.unwrap();

    assert!(started.elapsed() >= Duration::from_millis(800));
    assert_eq!(std::fs::read(&fetched.path).unwrap(), body);
    assert!(requests_with(&server, "HEAD").is_empty()); // one connection: no probing
}
