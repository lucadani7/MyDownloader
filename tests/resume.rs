mod common;

use common::{make_body, TestServer};
use mydownloader::download::download;
use std::fs;

fn client() -> mydownloader::http::Client {
    common::client()
}

#[tokio::test]
async fn downloads_a_full_file() {
    let body = make_body(1_000_000);
    let server = TestServer::start(body.clone(), "\"v1\"").await;
    let dir = tempfile::tempdir().unwrap();

    let path = download(&client(), &server.url("/data.bin"), dir.path())
        .await
        .unwrap();

    assert_eq!(fs::read(&path).unwrap(), body);
    assert!(!dir.path().join("data.bin.part").exists());
    assert!(!dir.path().join("data.bin.part.meta").exists());
    assert_eq!(server.requests().len(), 1);
    assert_eq!(server.requests()[0].range, None);
}

#[tokio::test]
async fn resumes_after_interruption() {
    let body = make_body(1_000_000);
    let server = TestServer::start(body.clone(), "\"v1\"").await;
    server.interrupt_first_response_at(300_000);
    let dir = tempfile::tempdir().unwrap();
    let url = server.url("/data.bin");
    let part = dir.path().join("data.bin.part");

    // First attempt: the connection dies mid-body
    assert!(download(&client(), &url, dir.path()).await.is_err());
    let partial = fs::metadata(&part).unwrap().len();
    assert!(
        partial > 0 && partial < body.len() as u64,
        "partial = {partial}"
    );
    assert!(!dir.path().join("data.bin").exists());

    // Second attempt: resumes from where it stopped
    let path = download(&client(), &url, dir.path()).await.unwrap();
    assert_eq!(fs::read(&path).unwrap(), body);
    assert!(!part.exists());

    let reqs = server.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].range, None);
    assert_eq!(reqs[1].range, Some(format!("bytes={partial}-")));
    assert_eq!(reqs[1].if_range.as_deref(), Some("\"v1\""));
}

#[tokio::test]
async fn restarts_when_server_ignores_range() {
    let body = make_body(100_000);
    let server = TestServer::start(body.clone(), "\"v1\"").await;
    server.set_support_range(false);
    let dir = tempfile::tempdir().unwrap();

    // Leftover state from an earlier, interrupted run
    fs::write(dir.path().join("data.bin.part"), &body[..1000]).unwrap();
    fs::write(dir.path().join("data.bin.part.meta"), "\"v1\"").unwrap();

    let path = download(&client(), &server.url("/data.bin"), dir.path())
        .await
        .unwrap();

    assert_eq!(fs::read(&path).unwrap(), body); // no duplicated prefix
    assert_eq!(server.requests()[0].range.as_deref(), Some("bytes=1000-"));
}

#[tokio::test]
async fn restarts_when_remote_file_changed() {
    let new_body = make_body(100_000);
    let server = TestServer::start(new_body.clone(), "\"v2\"").await;
    let dir = tempfile::tempdir().unwrap();

    // Partial data from the OLD version of the file
    fs::write(dir.path().join("data.bin.part"), vec![0xAB; 5000]).unwrap();
    fs::write(dir.path().join("data.bin.part.meta"), "\"v1\"").unwrap();

    let path = download(&client(), &server.url("/data.bin"), dir.path())
        .await
        .unwrap();

    assert_eq!(fs::read(&path).unwrap(), new_body); // none of the stale bytes survive
    let req = &server.requests()[0];
    assert_eq!(req.range.as_deref(), Some("bytes=5000-"));
    assert_eq!(req.if_range.as_deref(), Some("\"v1\""));
}

#[tokio::test]
async fn finalizes_when_part_is_already_complete() {
    let body = make_body(50_000);
    let server = TestServer::start(body.clone(), "\"v1\"").await;
    let dir = tempfile::tempdir().unwrap();

    // The previous run downloaded everything but crashed before the rename
    fs::write(dir.path().join("data.bin.part"), &body).unwrap();
    fs::write(dir.path().join("data.bin.part.meta"), "\"v1\"").unwrap();

    let path = download(&client(), &server.url("/data.bin"), dir.path())
        .await
        .unwrap();

    assert_eq!(fs::read(&path).unwrap(), body);
    assert!(!dir.path().join("data.bin.part").exists());
    assert_eq!(
        server.requests()[0].range,
        Some(format!("bytes={}-", body.len()))
    );
}

#[tokio::test]
async fn fails_on_404_and_leaves_no_files() {
    let server = TestServer::start(make_body(10), "\"v1\"").await;
    let dir = tempfile::tempdir().unwrap();

    let result = download(&client(), &server.url("/missing/file.bin"), dir.path()).await;

    assert!(result.is_err());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}
