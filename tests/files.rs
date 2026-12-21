//! Stage 4: the manifest and integrity checks, `--sync` (conditional requests) and
//! rewriting links for offline browsing.

mod common;

use common::{make_body, saved, TestServer};
use mydownloader::checksums::Checksums;
use mydownloader::crawler::{crawl_with_cancel, Config, Summary};
use mydownloader::events::{Reporter, Update};
use mydownloader::filters::Filters;
use mydownloader::manifest::{self, sha256_hex, Manifest, MANIFEST_FILE};
use mydownloader::polite::RetryPolicy;
use std::path::Path;
use std::sync::Mutex;
use url::Url;

const HTML: &str = "text/html; charset=utf-8";
const BIN: &str = "application/octet-stream";
const DATE: &str = "Wed, 21 Oct 2026 07:28:00 GMT";

/// Remembers the updates that matter to these tests.
#[derive(Default)]
struct Recorder(Mutex<Vec<String>>);

impl Recorder {
    fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

impl Reporter for Recorder {
    fn report(&self, update: Update) {
        let line = match update {
            Update::Saved { url, .. } => format!("saved {}", url.path()),
            Update::Unchanged { url } => format!("unchanged {}", url.path()),
            Update::Notice { text } => format!("notice {text}"),
            _ => return,
        };
        self.0.lock().unwrap().push(line);
    }
}

async fn run_with(
    start: Url,
    out: &Path,
    depth: u32,
    tweak: impl FnOnce(&mut Config),
) -> (Summary, Vec<String>) {
    let mut cfg = Config {
        max_depth: depth,
        out: out.to_path_buf(),
        respect_robots: false,
        retry: RetryPolicy::none(), // a refused connection must not slow the tests down
        ..Config::default()
    };
    tweak(&mut cfg);
    let recorder = Recorder::default();
    let summary = crawl_with_cancel(
        &common::client(),
        start,
        &cfg,
        &recorder,
        std::future::pending::<()>(),
    )
    .await
    .unwrap();
    (summary, recorder.lines())
}

/// A site whose files carry validators:
///   /index.html  (ETag)          -> page2.html, file.bin
///   /page2.html  (ETag)          -> /deep.html
///   /deep.html   (Last-Modified) -> /deeper.bin
///   /file.bin, /deeper.bin       (ETag)
async fn validated_site() -> TestServer {
    let server = TestServer::start(make_body(10), "\"main\"").await;
    server.add_route_with_validators(
        "/index.html",
        HTML,
        br#"<a href="page2.html">2</a> <a href="file.bin">f</a>"#.to_vec(),
        Some("\"i1\""),
        None,
    );
    server.add_route_with_validators(
        "/page2.html",
        HTML,
        br#"<a href="/deep.html">deep</a>"#.to_vec(),
        Some("\"p1\""),
        None,
    );
    server.add_route_with_validators(
        "/deep.html",
        HTML,
        br#"<a href="/deeper.bin">bin</a>"#.to_vec(),
        None,
        Some(DATE),
    );
    server.add_route_with_validators("/file.bin", BIN, make_body(2_000), Some("\"f1\""), None);
    server.add_route_with_validators("/deeper.bin", BIN, make_body(4_000), Some("\"d1\""), None);
    server
}

fn manifest_of(out: &Path) -> Manifest {
    Manifest::open(out).unwrap()
}

fn gets(server: &TestServer) -> Vec<common::RecordedRequest> {
    server
        .requests()
        .into_iter()
        .filter(|r| r.method == "GET")
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Manifest and integrity
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn every_saved_file_is_recorded_with_hash_size_validators_and_links() {
    let server = validated_site().await;
    let dir = tempfile::tempdir().unwrap();
    let (s, _) = run_with(server.url("/index.html"), dir.path(), 1, |_| {}).await;
    assert_eq!((s.downloaded, s.failed), (3, 0));

    let m = manifest_of(dir.path());
    assert_eq!(m.len(), 3);

    let file = m.get(&server.url("/file.bin")).unwrap();
    assert_eq!(file.path, "127.0.0.1/file.bin");
    assert_eq!(file.size, 2_000);
    assert_eq!(file.sha256, sha256_hex(&make_body(2_000)));
    assert_eq!(file.etag.as_deref(), Some("\"f1\""));
    assert_eq!(file.content_type.as_deref(), Some(BIN));
    assert!(file.links.is_empty());
    assert!(file.fetched_at > 1_700_000_000);

    let index = m.get(&server.url("/index.html")).unwrap();
    assert_eq!(index.etag.as_deref(), Some("\"i1\""));
    let links: Vec<&str> = index.links.iter().map(Url::path).collect();
    assert_eq!(links, ["/page2.html", "/file.bin"]);

    // a page at the depth limit is not followed, but its links are still recorded
    let page2 = m.get(&server.url("/page2.html")).unwrap();
    assert_eq!(page2.links.len(), 1);
    assert!(!saved(dir.path(), "deep.html"));

    // only one line per URL after the crawl
    let text = std::fs::read_to_string(dir.path().join(MANIFEST_FILE)).unwrap();
    assert_eq!(text.lines().count(), 3);
}

#[tokio::test]
async fn the_expected_sha256_of_the_start_file_is_checked() {
    let body = make_body(50_000);
    let server = TestServer::start(vec![], "\"x\"").await;
    server.add_route("/data.bin", BIN, body.clone());
    let dir = tempfile::tempdir().unwrap();

    // right hash (and upper case is fine)
    let expected = sha256_hex(&body).to_uppercase();
    let (s, _) = run_with(server.url("/data.bin"), dir.path(), 0, |c| {
        c.expect_sha256 = Some(expected.clone());
    })
    .await;
    assert_eq!((s.downloaded, s.failed), (1, 0));
    assert!(saved(dir.path(), "data.bin"));
}

#[tokio::test]
async fn a_wrong_sha256_deletes_the_file_and_counts_as_failed() {
    let server = TestServer::start(vec![], "\"x\"").await;
    server.add_route("/data.bin", BIN, make_body(50_000));
    let dir = tempfile::tempdir().unwrap();

    let (s, _) = run_with(server.url("/data.bin"), dir.path(), 0, |c| {
        c.expect_sha256 = Some(sha256_hex(b"something else"));
    })
    .await;
    assert_eq!((s.downloaded, s.failed), (0, 1));
    assert!(
        !saved(dir.path(), "data.bin"),
        "a corrupt file must not stay"
    );
    assert!(manifest_of(dir.path()).is_empty());
}

fn sums_for(entries: &[(&str, &[u8])]) -> Checksums {
    let text: String = entries
        .iter()
        .map(|(name, body)| format!("{}  {name}\n", sha256_hex(body)))
        .collect();
    Checksums::parse(&text).unwrap()
}

#[tokio::test]
async fn files_named_in_a_checksums_list_are_checked_at_any_depth() {
    let server = validated_site().await;
    let dir = tempfile::tempdir().unwrap();
    // file.bin is one level down, deeper.bin three; index.html and the others are not listed
    let sums = sums_for(&[
        ("file.bin", &make_body(2_000)),
        ("deeper.bin", &make_body(4_000)),
    ]);
    let (s, lines) = run_with(server.url("/index.html"), dir.path(), 3, |c| {
        c.checksums = sums.clone();
    })
    .await;
    assert_eq!((s.downloaded, s.failed), (5, 0), "{lines:?}");
}

#[tokio::test]
async fn a_file_that_does_not_match_the_list_is_deleted_and_the_rest_goes_on() {
    let server = validated_site().await;
    let dir = tempfile::tempdir().unwrap();
    let sums = sums_for(&[
        ("file.bin", &make_body(2_000)),
        ("deeper.bin", b"not what the server has"),
    ]);
    let (s, _) = run_with(server.url("/index.html"), dir.path(), 3, |c| {
        c.checksums = sums.clone();
    })
    .await;
    assert_eq!((s.downloaded, s.failed), (4, 1));
    assert!(
        !saved(dir.path(), "deeper.bin"),
        "a corrupt file must not stay"
    );
    assert!(saved(dir.path(), "file.bin"));
    assert!(saved(dir.path(), "deep.html"));
    assert!(manifest_of(dir.path())
        .get(&server.url("/deeper.bin"))
        .is_none());
}

#[tokio::test]
async fn a_checksums_list_and_a_single_sha256_must_both_hold() {
    let body = make_body(50_000);
    let server = TestServer::start(vec![], "\"x\"").await;
    server.add_route("/data.bin", BIN, body.clone());
    let dir = tempfile::tempdir().unwrap();
    let sums = sums_for(&[("data.bin", &body)]);

    let (s, _) = run_with(server.url("/data.bin"), dir.path(), 0, |c| {
        c.checksums = sums.clone();
        c.expect_sha256 = Some(sha256_hex(b"other"));
    })
    .await;
    assert_eq!((s.downloaded, s.failed), (0, 1));
    assert!(!saved(dir.path(), "data.bin"));
}

#[tokio::test]
async fn a_checksums_list_can_be_loaded_from_a_file_or_a_url() {
    let body = make_body(1_000);
    let list = format!("# release\n{}  *data.bin\n", sha256_hex(&body));
    let server = TestServer::start(vec![], "\"x\"").await;
    server.add_route("/SHA256SUMS", "text/plain", list.clone().into_bytes());
    server.add_route("/empty.txt", "text/plain", b"# nothing\n".to_vec());
    let dir = tempfile::tempdir().unwrap();
    let client = common::client();

    let from_url = mydownloader::checksums::load(server.url("/SHA256SUMS").as_str(), &client)
        .await
        .unwrap();
    assert_eq!(
        from_url.lookup(&server.url("/pub/data.bin")),
        Some(sha256_hex(&body).as_str())
    );

    let path = dir.path().join("SHA256SUMS");
    std::fs::write(&path, list).unwrap();
    let from_file = mydownloader::checksums::load(path.to_str().unwrap(), &client)
        .await
        .unwrap();
    assert_eq!(from_file, from_url);

    // the problems are named
    let err = |r: anyhow::Result<Checksums>| r.unwrap_err().to_string();
    let missing = mydownloader::checksums::load("/no/such/file", &client).await;
    assert!(err(missing).contains("cannot read the checksums file"));
    let gone = mydownloader::checksums::load(server.url("/missing/SUMS").as_str(), &client).await;
    assert!(err(gone).contains("404"));
    let empty = mydownloader::checksums::load(server.url("/empty.txt").as_str(), &client).await;
    assert!(err(empty).contains("no checksums found"));
}

#[tokio::test]
async fn verify_reports_changed_and_missing_files() {
    let server = validated_site().await;
    let dir = tempfile::tempdir().unwrap();
    run_with(server.url("/index.html"), dir.path(), 1, |_| {}).await;
    assert!(manifest::verify(dir.path()).unwrap().is_clean());

    std::fs::write(dir.path().join("127.0.0.1/file.bin"), b"damaged").unwrap();
    std::fs::remove_file(dir.path().join("127.0.0.1/page2.html")).unwrap();
    let report = manifest::verify(dir.path()).unwrap();
    assert_eq!(report.checked, 3);
    assert_eq!(report.changed, ["127.0.0.1/file.bin"]);
    assert_eq!(report.missing, ["127.0.0.1/page2.html"]);
}

// ---------------------------------------------------------------------------------------------
// Sync
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_sync_run_over_an_unchanged_site_downloads_nothing() {
    let server = validated_site().await;
    let dir = tempfile::tempdir().unwrap();
    let (first, _) = run_with(server.url("/index.html"), dir.path(), 3, |_| {}).await;
    assert_eq!((first.downloaded, first.failed), (5, 0));
    let before = server.requests().len();

    let (second, lines) =
        run_with(server.url("/index.html"), dir.path(), 3, |c| c.sync = true).await;
    assert_eq!(
        (second.downloaded, second.unchanged, second.failed),
        (0, 5, 0),
        "{lines:?}"
    );

    // every file was asked about, with the validator the server gave
    let asked: Vec<_> = gets(&server).split_off(before);
    assert_eq!(asked.len(), 5);
    for request in &asked {
        let by_etag = request.if_none_match.is_some();
        let by_date = request.if_modified_since.as_deref() == Some(DATE);
        assert!(by_etag || by_date, "{request:?}");
    }
    let deep = asked.iter().find(|r| r.path == "/deep.html").unwrap();
    assert_eq!(deep.if_none_match, None, "no ETag was known: asked by date");
    // the pages that answered 304 were still followed, all the way down
    assert!(asked.iter().any(|r| r.path == "/deeper.bin"));
    assert_eq!(
        lines.iter().filter(|l| l.starts_with("unchanged")).count(),
        5
    );
    assert!(lines.iter().all(|l| !l.starts_with("saved")));
    assert!(manifest::verify(dir.path()).unwrap().is_clean());
}

#[tokio::test]
async fn a_sync_run_fetches_only_what_changed() {
    let server = validated_site().await;
    let dir = tempfile::tempdir().unwrap();
    run_with(server.url("/index.html"), dir.path(), 3, |_| {}).await;

    let new_body = make_body(3_333);
    server.add_route_with_validators("/file.bin", BIN, new_body.clone(), Some("\"f2\""), None);

    let (s, lines) = run_with(server.url("/index.html"), dir.path(), 3, |c| c.sync = true).await;
    assert_eq!((s.downloaded, s.unchanged), (1, 4), "{lines:?}");
    assert!(lines.contains(&"saved /file.bin".to_string()));

    assert_eq!(
        std::fs::read(dir.path().join("127.0.0.1/file.bin")).unwrap(),
        new_body
    );
    let m = manifest_of(dir.path());
    let entry = m.get(&server.url("/file.bin")).unwrap();
    assert_eq!(entry.etag.as_deref(), Some("\"f2\""));
    assert_eq!(entry.sha256, sha256_hex(&new_body));
    assert!(manifest::verify(dir.path()).unwrap().is_clean());
}

const BIG: usize = 3 * 1024 * 1024; // enough for three segments at the default minimum

#[tokio::test]
async fn sync_with_several_connections_asks_with_one_head_when_nothing_changed() {
    let body = make_body(BIG);
    let server = TestServer::start(body.clone(), "\"v1\"").await;
    let dir = tempfile::tempdir().unwrap();
    let url = server.url("/big.bin");
    let (first, _) = run_with(url.clone(), dir.path(), 0, |c| c.connections = 4).await;
    assert_eq!((first.downloaded, first.failed), (1, 0));
    let before = server.requests().len();

    let (second, lines) = run_with(url, dir.path(), 0, |c| {
        c.connections = 4;
        c.sync = true;
    })
    .await;
    assert_eq!((second.downloaded, second.unchanged), (0, 1), "{lines:?}");

    // a conditional HEAD answered 304; no body was requested at all
    let asked: Vec<_> = server.requests().split_off(before);
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(asked[0].method, "HEAD");
    assert_eq!(asked[0].if_none_match.as_deref(), Some("\"v1\""));
    assert_eq!(
        std::fs::read(dir.path().join("127.0.0.1").join("big.bin")).unwrap(),
        body
    );
}

#[tokio::test]
async fn sync_with_several_connections_downloads_a_changed_file_in_segments() {
    let server = TestServer::start(make_body(BIG), "\"v1\"").await;
    let dir = tempfile::tempdir().unwrap();
    let url = server.url("/big.bin");
    run_with(url.clone(), dir.path(), 0, |c| c.connections = 4).await;

    let newer: Vec<u8> = make_body(BIG).iter().map(|b| b.wrapping_add(1)).collect();
    server.set_body(newer.clone(), "\"v2\"");
    let before = server.requests().len();
    let (second, lines) = run_with(url, dir.path(), 0, |c| {
        c.connections = 4;
        c.sync = true;
    })
    .await;
    assert_eq!((second.downloaded, second.unchanged), (1, 0), "{lines:?}");
    assert_eq!(
        std::fs::read(dir.path().join("127.0.0.1").join("big.bin")).unwrap(),
        newer
    );

    let asked: Vec<_> = server.requests().split_off(before);
    let segments = asked
        .iter()
        .filter(|r| r.method == "GET" && r.range.is_some())
        .count();
    // 3 MiB at the default minimum of 1 MiB per segment: three ranged requests
    assert_eq!(segments, 3, "{asked:?}");
    assert_eq!(
        manifest_of(dir.path())
            .get(&server.url("/big.bin"))
            .unwrap()
            .size,
        BIG as u64
    );
}

#[tokio::test]
async fn sync_with_several_connections_still_works_when_head_is_refused() {
    let server = TestServer::start(make_body(BIG), "\"v1\"").await;
    server.set_reject_head(true);
    let dir = tempfile::tempdir().unwrap();
    let url = server.url("/big.bin");
    run_with(url.clone(), dir.path(), 0, |c| c.connections = 4).await;
    let before = server.requests().len();

    let (second, lines) = run_with(url, dir.path(), 0, |c| {
        c.connections = 4;
        c.sync = true;
    })
    .await;
    assert_eq!((second.downloaded, second.unchanged), (0, 1), "{lines:?}");
    // HEAD refused, so the probe was a ranged GET, and it carried the validator
    let asked: Vec<_> = server.requests().split_off(before);
    let probe = asked
        .iter()
        .find(|r| r.range.as_deref() == Some("bytes=0-0"));
    assert_eq!(
        probe.and_then(|r| r.if_none_match.as_deref()),
        Some("\"v1\""),
        "{asked:?}"
    );
}

#[tokio::test]
async fn a_changed_page_brings_its_new_links() {
    let server = validated_site().await;
    let dir = tempfile::tempdir().unwrap();
    run_with(server.url("/index.html"), dir.path(), 1, |_| {}).await;

    server.add_route_with_validators("/new.bin", BIN, make_body(500), Some("\"n1\""), None);
    server.add_route_with_validators(
        "/index.html",
        HTML,
        br#"<a href="page2.html">2</a> <a href="file.bin">f</a> <a href="new.bin">new</a>"#
            .to_vec(),
        Some("\"i2\""),
        None,
    );

    let (s, _) = run_with(server.url("/index.html"), dir.path(), 1, |c| c.sync = true).await;
    // the page itself and the new file are downloaded, the other two are unchanged
    assert_eq!((s.downloaded, s.unchanged, s.failed), (2, 2, 0));
    assert!(saved(dir.path(), "new.bin"));
}

#[tokio::test]
async fn a_file_deleted_from_disk_is_fetched_again_without_asking() {
    let server = validated_site().await;
    let dir = tempfile::tempdir().unwrap();
    run_with(server.url("/index.html"), dir.path(), 1, |_| {}).await;
    std::fs::remove_file(dir.path().join("127.0.0.1/file.bin")).unwrap();
    let before = server.requests().len();

    let (s, _) = run_with(server.url("/index.html"), dir.path(), 1, |c| c.sync = true).await;
    assert_eq!((s.downloaded, s.unchanged), (1, 2));
    assert!(saved(dir.path(), "file.bin"));

    let file_request = gets(&server)
        .split_off(before)
        .into_iter()
        .find(|r| r.path == "/file.bin")
        .unwrap();
    assert_eq!(file_request.if_none_match, None);
}

#[tokio::test]
async fn without_validators_an_identical_file_still_counts_as_unchanged() {
    // a server that sends neither ETag nor Last-Modified cannot answer 304
    let server = TestServer::start(vec![], "\"x\"").await;
    server.add_route("/plain.bin", BIN, make_body(1_000));
    let dir = tempfile::tempdir().unwrap();
    run_with(server.url("/plain.bin"), dir.path(), 0, |_| {}).await;
    let before = server.requests().len();

    let (s, lines) = run_with(server.url("/plain.bin"), dir.path(), 0, |c| c.sync = true).await;
    assert_eq!((s.downloaded, s.unchanged), (0, 1), "{lines:?}");
    let request = &gets(&server).split_off(before)[0];
    assert_eq!(
        (&request.if_none_match, &request.if_modified_since),
        (&None, &None)
    );

    // and when it did change, it is downloaded
    server.add_route("/plain.bin", BIN, make_body(1_001));
    let (s, _) = run_with(server.url("/plain.bin"), dir.path(), 0, |c| c.sync = true).await;
    assert_eq!((s.downloaded, s.unchanged), (1, 0));
}

#[tokio::test]
async fn sync_with_no_earlier_download_just_downloads() {
    let server = validated_site().await;
    let dir = tempfile::tempdir().unwrap();
    let (s, _) = run_with(server.url("/index.html"), dir.path(), 1, |c| c.sync = true).await;
    assert_eq!((s.downloaded, s.unchanged), (3, 0));
    assert!(gets(&server).iter().all(|r| r.if_none_match.is_none()));
}

#[tokio::test]
async fn without_sync_nothing_is_asked_conditionally() {
    let server = validated_site().await;
    let dir = tempfile::tempdir().unwrap();
    run_with(server.url("/index.html"), dir.path(), 1, |_| {}).await;
    let (s, _) = run_with(server.url("/index.html"), dir.path(), 1, |_| {}).await;
    // a plain second run is a new crawl: everything is downloaded again, unconditionally
    assert_eq!((s.downloaded, s.unchanged), (3, 0));
    assert!(gets(&server)
        .iter()
        .all(|r| r.if_none_match.is_none() && r.if_modified_since.is_none()));
}

// ---------------------------------------------------------------------------------------------
// Offline links
// ---------------------------------------------------------------------------------------------

/// index.html (absolute and relative links, a fragment, an outside link)
///   -> sub/p.html (links back up to /index.html and across to /img/a.png)
///   -> img/a.png
async fn offline_site() -> TestServer {
    let server = TestServer::start(vec![], "\"x\"").await;
    let absolute = server.url("/sub/p.html");
    server.add_route_with_validators(
        "/index.html",
        HTML,
        format!(
            r##"<html><body>
            <a href="{absolute}#part">absolute</a>
            <img src="img/a.png"> <a href="/img/a.png">again</a>
            <a href="http://127.0.0.1:9/outside.html">outside</a>
            <a href="/missing/never.zip">z</a> <a href="#top">top</a>
            </body></html>"##
        )
        .into_bytes(),
        Some("\"i1\""),
        None,
    );
    server.add_route_with_validators(
        "/sub/p.html",
        HTML,
        br#"<a href="/index.html">home</a> <img src="../img/a.png">"#.to_vec(),
        Some("\"p1\""),
        None,
    );
    server.add_route_with_validators(
        "/img/a.png",
        "image/png",
        make_body(300),
        Some("\"a1\""),
        None,
    );
    server
}

fn read(out: &Path, rel: &str) -> String {
    std::fs::read_to_string(out.join("127.0.0.1").join(rel)).unwrap()
}

#[tokio::test]
async fn links_to_downloaded_files_become_relative_paths() {
    let server = offline_site().await;
    let dir = tempfile::tempdir().unwrap();
    let (s, lines) = run_with(server.url("/index.html"), dir.path(), 2, |c| {
        c.rewrite_links = true;
        // a link we deliberately do not download must stay as it is
        c.filters = Filters::new(&[], &["outside".to_string()], None).unwrap();
    })
    .await;
    assert_eq!((s.downloaded, s.failed, s.excluded), (3, 1, 1), "{lines:?}"); // /missing/... is a 404

    let index = read(dir.path(), "index.html");
    assert!(index.contains(r##"href="sub/p.html#part""##), "{index}");
    assert!(index.contains(r#"src="img/a.png""#));
    assert!(index.contains(r#"href="img/a.png""#));
    // not downloaded: untouched
    assert!(index.contains("http://127.0.0.1:9/outside.html"));
    assert!(index.contains(r#"href="/missing/never.zip""#));
    assert!(index.contains(r##"href="#top""##));

    // from a sub folder, the way back goes up
    let page = read(dir.path(), "sub/p.html");
    assert!(page.contains(r#"href="../index.html""#), "{page}");
    assert!(page.contains(r#"src="../img/a.png""#), "{page}");

    // the user is told, and the manifest knows the pages were changed
    assert!(
        lines.iter().any(|l| l.starts_with("notice made")),
        "{lines:?}"
    );
    let m = manifest_of(dir.path());
    let entry = m.get(&server.url("/index.html")).unwrap();
    assert_eq!(entry.sha256, sha256_hex(&original_index(&server)));
    assert_eq!(
        entry.rewritten_sha256.as_deref(),
        Some(sha256_hex(index.as_bytes()).as_str())
    );
    // and verify accepts the rewritten pages
    assert!(manifest::verify(dir.path()).unwrap().is_clean());
}

fn original_index(server: &TestServer) -> Vec<u8> {
    let absolute = server.url("/sub/p.html");
    format!(
        r##"<html><body>
            <a href="{absolute}#part">absolute</a>
            <img src="img/a.png"> <a href="/img/a.png">again</a>
            <a href="http://127.0.0.1:9/outside.html">outside</a>
            <a href="/missing/never.zip">z</a> <a href="#top">top</a>
            </body></html>"##
    )
    .into_bytes()
}

#[tokio::test]
async fn without_the_option_the_pages_stay_as_downloaded() {
    let server = offline_site().await;
    let dir = tempfile::tempdir().unwrap();
    run_with(server.url("/index.html"), dir.path(), 2, |_| {}).await;
    assert_eq!(
        read(dir.path(), "index.html").into_bytes(),
        original_index(&server)
    );
    let m = manifest_of(dir.path());
    assert_eq!(
        m.get(&server.url("/index.html")).unwrap().rewritten_sha256,
        None
    );
}

#[tokio::test]
async fn a_sync_run_keeps_the_rewritten_pages_and_follows_their_saved_links() {
    let server = offline_site().await;
    let dir = tempfile::tempdir().unwrap();
    run_with(server.url("/index.html"), dir.path(), 2, |c| {
        c.rewrite_links = true
    })
    .await;
    let rewritten = read(dir.path(), "index.html");
    let before = server.requests().len();

    let (s, _) = run_with(server.url("/index.html"), dir.path(), 2, |c| {
        c.sync = true;
        c.rewrite_links = true;
    })
    .await;
    // the page answered 304, so it was not touched, and its links (kept in the manifest,
    // since the file itself no longer holds the original URLs) were still followed
    assert_eq!((s.downloaded, s.unchanged), (0, 3));
    assert_eq!(read(dir.path(), "index.html"), rewritten);
    assert!(gets(&server)
        .split_off(before)
        .iter()
        .any(|r| r.path == "/sub/p.html"));
    assert!(manifest::verify(dir.path()).unwrap().is_clean());
}

#[tokio::test]
async fn a_changed_page_is_rewritten_again_after_a_sync() {
    let server = offline_site().await;
    let dir = tempfile::tempdir().unwrap();
    run_with(server.url("/index.html"), dir.path(), 2, |c| {
        c.rewrite_links = true
    })
    .await;

    server.add_route_with_validators(
        "/sub/p.html",
        HTML,
        br#"<a href="/index.html">home v2</a>"#.to_vec(),
        Some("\"p2\""),
        None,
    );
    let (s, _) = run_with(server.url("/index.html"), dir.path(), 2, |c| {
        c.sync = true;
        c.rewrite_links = true;
    })
    .await;
    assert_eq!((s.downloaded, s.unchanged), (1, 2));
    let page = read(dir.path(), "sub/p.html");
    assert!(
        page.contains("home v2") && page.contains(r#"href="../index.html""#),
        "{page}"
    );
    assert!(manifest::verify(dir.path()).unwrap().is_clean());
}

const CSS: &str = "text/css";

/// A page that uses a style sheet, which in turn uses an image, a font and another sheet.
async fn styled_site() -> TestServer {
    let server = TestServer::start(make_body(10), "\"main\"").await;
    server.add_route(
        "/index.html",
        HTML,
        br#"<html><head><link rel="stylesheet" href="css/site.css">
            <style>.hero { background: url(img/hero.png) }</style></head>
            <body><img src="img/a.png" srcset="img/a.png 1x, img/a2.png 2x">
            <a href="/missing/gone.html">gone</a></body></html>"#
            .to_vec(),
    );
    server.add_route(
        "/css/site.css",
        CSS,
        b"@import 'theme.css';\nbody { background: url(../img/bg.png) }\n\
          @font-face { src: url(fonts/f.woff2) }"
            .to_vec(),
    );
    server.add_route("/css/theme.css", CSS, b"a { color: red }".to_vec());
    for path in [
        "/img/hero.png",
        "/img/a.png",
        "/img/a2.png",
        "/img/bg.png",
        "/css/fonts/f.woff2",
    ] {
        server.add_route(path, BIN, make_body(500));
    }
    server
}

#[tokio::test]
async fn style_sheets_are_followed_and_their_urls_are_downloaded() {
    let server = styled_site().await;
    let dir = tempfile::tempdir().unwrap();
    let (s, lines) = run_with(server.url("/index.html"), dir.path(), 2, |c| {
        c.filters = Filters::new(&[], &["gone".to_string()], None).unwrap();
    })
    .await;
    assert_eq!(s.failed, 0, "{lines:?}");
    for file in [
        "index.html",
        "css/site.css",
        "css/theme.css", // an @import inside a style sheet, two levels down
        "img/hero.png",  // url() in a <style> block
        "img/a.png",
        "img/a2.png", // srcset
        "img/bg.png",
        "css/fonts/f.woff2",
    ] {
        assert!(saved(dir.path(), file), "{file} was not downloaded");
    }
}

#[tokio::test]
async fn style_sheets_and_their_neighbours_are_rewritten_for_offline_use() {
    let server = styled_site().await;
    let dir = tempfile::tempdir().unwrap();
    let (s, lines) = run_with(server.url("/index.html"), dir.path(), 2, |c| {
        c.rewrite_links = true;
        c.filters = Filters::new(&[], &["gone".to_string()], None).unwrap();
    })
    .await;
    assert_eq!(s.failed, 0, "{lines:?}");

    let page = read(dir.path(), "index.html");
    assert!(page.contains(r#"href="css/site.css""#), "{page}");
    assert!(page.contains("url(img/hero.png)"), "{page}");
    assert!(
        page.contains(r#"srcset="img/a.png 1x, img/a2.png 2x""#),
        "{page}"
    );
    // the excluded link still points at the server
    assert!(page.contains("/missing/gone.html"));

    let css = read(dir.path(), "css/site.css");
    assert!(css.contains("@import 'theme.css'"), "{css}");
    assert!(css.contains("url(../img/bg.png)"), "{css}");
    assert!(css.contains("url(fonts/f.woff2)"), "{css}");
    assert!(manifest::verify(dir.path()).unwrap().is_clean());
}

#[tokio::test]
async fn two_different_urls_with_the_same_file_name_both_get_saved() {
    let server = TestServer::start(make_body(10), "\"main\"").await;
    // `:` and `*` are replaced by `_` in file names, so all three would be `a_b.txt`
    server.add_route(
        "/index.html",
        HTML,
        br#"<a href="a_b.txt">1</a> <a href="a%3Ab.txt">2</a> <a href="a%2Ab.txt">3</a>
            <a href="/">root</a> <a href="/index.html">same as root</a> <a href="/index.html#x">x</a>"#
            .to_vec(),
    );
    server.add_route("/a_b.txt", BIN, b"first".to_vec());
    server.add_route("/a%3Ab.txt", BIN, b"second".to_vec());
    server.add_route("/a%2Ab.txt", BIN, b"third".to_vec());
    let dir = tempfile::tempdir().unwrap();

    let (s, lines) = run_with(server.url("/index.html"), dir.path(), 1, |_| {}).await;
    // the page and the three files; `/`, `/index.html` and `/index.html#x` are one and the same
    assert_eq!((s.downloaded, s.failed), (4, 0), "{lines:?}");

    // the first one found keeps the plain name, the others get a tag, and nothing is lost
    let host = dir.path().join("127.0.0.1");
    let mut contents: Vec<String> = std::fs::read_dir(&host)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("a_b"))
        .map(|n| std::fs::read_to_string(host.join(n)).unwrap())
        .collect();
    contents.sort();
    assert_eq!(contents, ["first", "second", "third"]);
    assert!(std::fs::read_to_string(host.join("a_b.txt")).is_ok());
    assert_eq!(
        lines.iter().filter(|l| l.starts_with("notice")).count(),
        2,
        "{lines:?}"
    );
    // each URL is recorded with the file it really went to, and the copy verifies
    let manifest = manifest_of(dir.path());
    let second = manifest.get(&server.url("/a%3Ab.txt")).unwrap();
    assert_ne!(second.path, "127.0.0.1/a_b.txt");
    assert!(manifest::verify(dir.path()).unwrap().is_clean());
}

#[tokio::test]
async fn a_renamed_file_keeps_its_name_when_the_crawl_is_synced() {
    let server = TestServer::start(make_body(10), "\"main\"").await;
    server.add_route_with_validators(
        "/index.html",
        HTML,
        br#"<a href="a_b.txt">1</a> <a href="a%3Ab.txt">2</a>"#.to_vec(),
        Some("\"i\""),
        None,
    );
    server.add_route_with_validators("/a_b.txt", BIN, b"first".to_vec(), Some("\"1\""), None);
    server.add_route_with_validators("/a%3Ab.txt", BIN, b"second".to_vec(), Some("\"2\""), None);
    let dir = tempfile::tempdir().unwrap();
    run_with(server.url("/index.html"), dir.path(), 1, |_| {}).await;
    let before = manifest_of(dir.path())
        .get(&server.url("/a%3Ab.txt"))
        .unwrap()
        .path
        .clone();

    let (s, lines) = run_with(server.url("/index.html"), dir.path(), 1, |c| c.sync = true).await;
    assert_eq!(
        (s.downloaded, s.unchanged, s.failed),
        (0, 3, 0),
        "{lines:?}"
    );
    let after = manifest_of(dir.path())
        .get(&server.url("/a%3Ab.txt"))
        .unwrap()
        .path
        .clone();
    assert_eq!(before, after);
}

#[tokio::test]
async fn unusual_names_are_kept_readable_and_linked_correctly() {
    let server = TestServer::start(make_body(10), "\"main\"").await;
    server.add_route(
        "/index.html",
        HTML,
        r#"<a href="Raport%20final%20%231.pdf">r</a> <a href="%C8%9Bar%C4%83.txt">t</a>
           <a href="Case.txt">c1</a> <a href="case.txt">c2</a> <a href="/nul">n</a>"#
            .as_bytes()
            .to_vec(),
    );
    server.add_route("/Raport%20final%20%231.pdf", BIN, b"pdf".to_vec());
    server.add_route("/%C8%9Bar%C4%83.txt", BIN, "ț".as_bytes().to_vec());
    server.add_route("/Case.txt", BIN, b"upper".to_vec());
    server.add_route("/case.txt", BIN, b"lower".to_vec());
    server.add_route("/nul", BIN, b"reserved".to_vec());
    let dir = tempfile::tempdir().unwrap();

    let (s, lines) = run_with(server.url("/index.html"), dir.path(), 1, |c| {
        c.rewrite_links = true;
    })
    .await;
    assert_eq!((s.downloaded, s.failed), (6, 0), "{lines:?}");

    let host = dir.path().join("127.0.0.1");
    // a name a person can read, not `Raport_20final_20_231.pdf`
    assert_eq!(
        std::fs::read(host.join("Raport final #1.pdf")).unwrap(),
        b"pdf"
    );
    assert!(host.join("țară.txt").is_file());
    // a name Windows would refuse
    assert_eq!(std::fs::read(host.join("_nul")).unwrap(), b"reserved");
    // `Case.txt` and `case.txt` are one file on a Mac, so they must not share a name
    let names: Vec<String> = std::fs::read_dir(&host)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_lowercase())
        .filter(|n| n.starts_with("case"))
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
    assert_ne!(names[0], names[1]);

    // the rewritten page links to them in a form a browser reads back correctly
    let page = read(dir.path(), "index.html");
    assert!(
        page.contains(r#"href="Raport%20final%20%231.pdf""#),
        "{page}"
    );
    assert!(page.contains(r#"href="%C8%9Bar%C4%83.txt""#), "{page}");
    assert!(manifest::verify(dir.path()).unwrap().is_clean());
}

#[tokio::test]
async fn pages_that_are_not_utf8_are_left_alone() {
    let server = TestServer::start(vec![], "\"x\"").await;
    let mut latin1 = br#"<a href="file.bin">f</a> caf"#.to_vec();
    latin1.push(0xE9); // "é" in Latin-1: not valid UTF-8
    server.add_route("/index.html", HTML, latin1.clone());
    server.add_route("/file.bin", BIN, make_body(10));
    let dir = tempfile::tempdir().unwrap();

    let (_, lines) = run_with(server.url("/index.html"), dir.path(), 1, |c| {
        c.rewrite_links = true
    })
    .await;
    assert_eq!(
        std::fs::read(dir.path().join("127.0.0.1/index.html")).unwrap(),
        latin1
    );
    assert!(lines.iter().any(|l| l.contains("not UTF-8")), "{lines:?}");
}
