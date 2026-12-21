//! Tests of the hand-written HTTP/1.1 client (`mydownloader::native`), always run with it,
//! whatever `MYDOWNLOADER_ENGINE` says.
//!
//! Most of them need a server that does odd things on purpose (chunked bodies, redirects,
//! connections that close, TLS). The shared test server writes "raw" responses for that.

mod common;

use common::{make_body, TestServer};
use futures_util::StreamExt;
use mydownloader::http::{Client as AnyClient, Engine};
use mydownloader::native::{Client, Error};
use reqwest::header::{HeaderName, ACCEPT_RANGES, CONTENT_RANGE, ETAG};
use reqwest::StatusCode;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn client() -> Client {
    Client::builder()
        .user_agent("native-tests")
        .build()
        .unwrap()
}

async fn collect(resp: mydownloader::native::Response) -> Result<Vec<u8>, Error> {
    let mut stream = resp.bytes_stream();
    let mut body = Vec::new();
    while let Some(piece) = stream.next().await {
        body.extend_from_slice(&piece?);
    }
    Ok(body)
}

/// `HTTP/1.1 200 OK` with a chunked body cut into pieces of `size` bytes.
fn chunked(body: &[u8], size: usize) -> Vec<u8> {
    let mut out = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    for piece in body.chunks(size) {
        out.extend_from_slice(format!("{:x}\r\n", piece.len()).as_bytes());
        out.extend_from_slice(piece);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

fn with_length(status: &str, extra: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

// ---------------------------------------------------------------------------------------------
// Bodies
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn plain_get_with_content_length() {
    let body = make_body(300_000);
    let server = TestServer::start(body.clone(), "\"v1\"").await;

    let resp = client().get(server.url("/data.bin")).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.content_length(), Some(300_000));
    assert_eq!(resp.headers().get(ETAG).unwrap(), "\"v1\"");
    assert_eq!(collect(resp).await.unwrap(), body);

    // what the server saw
    let seen = server.requests();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        (seen[0].method.as_str(), seen[0].path.as_str()),
        ("GET", "/data.bin")
    );
}

#[tokio::test]
async fn range_request_gets_206_and_the_slice() {
    let body = make_body(10_000);
    let server = TestServer::start(body.clone(), "\"v1\"").await;

    let resp = client()
        .get(server.url("/f"))
        .header(HeaderName::from_static("range"), "bytes=100-199")
        .header(HeaderName::from_static("if-range"), "\"v1\"")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        resp.headers().get(CONTENT_RANGE).unwrap(),
        "bytes 100-199/10000"
    );
    assert_eq!(resp.content_length(), Some(100));
    assert_eq!(collect(resp).await.unwrap(), body[100..200]);

    let seen = server.requests();
    assert_eq!(seen[0].range.as_deref(), Some("bytes=100-199"));
    assert_eq!(seen[0].if_range.as_deref(), Some("\"v1\""));
}

#[tokio::test]
async fn head_reports_the_headers_and_no_body() {
    let server = TestServer::start(make_body(5_000), "\"v1\"").await;
    let c = client();

    let resp = c.head(server.url("/f")).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    // the Content-Length header is there, but there are no body bytes to read
    assert_eq!(resp.headers().get("content-length").unwrap(), "5000");
    assert_eq!(resp.headers().get(ACCEPT_RANGES).unwrap(), "bytes");
    assert!(collect(resp).await.unwrap().is_empty());
}

#[tokio::test]
async fn error_statuses_are_answers_not_errors() {
    let server = TestServer::start(make_body(10), "\"v1\"").await;
    let resp = client().get(server.url("/missing/x")).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert!(collect(resp).await.unwrap().is_empty());
}

#[tokio::test]
async fn chunked_body_is_reassembled() {
    let body = make_body(100_000);
    let server = TestServer::start(vec![], "\"x\"").await;
    server.add_raw("/c", chunked(&body, 7_777));

    let resp = client().get(server.url("/c")).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.content_length(), None); // not announced
    assert_eq!(collect(resp).await.unwrap(), body);
}

#[tokio::test]
async fn chunked_with_extensions_uppercase_hex_and_trailers() {
    let server = TestServer::start(vec![], "\"x\"").await;
    server.add_raw(
        "/c",
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
          5;name=value\r\nhello\r\nA\r\n, world!!!\r\n0\r\nX-Checksum: 1\r\nX-Other: 2\r\n\r\n"
            .to_vec(),
    );
    let resp = client().get(server.url("/c")).send().await.unwrap();
    assert_eq!(collect(resp).await.unwrap(), b"hello, world!!!");
}

#[tokio::test]
async fn chunked_body_cut_short_is_an_error() {
    let server = TestServer::start(vec![], "\"x\"").await;
    // promises a 0x20-byte chunk, delivers 4 and closes
    server.add_raw(
        "/c",
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n20\r\nabcd".to_vec(),
    );
    let resp = client().get(server.url("/c")).send().await.unwrap();
    let err = collect(resp).await.unwrap_err();
    assert!(matches!(err, Error::Io(_)), "{err}");

    // ... and a body that stops before the final 0-chunk
    server.add_raw(
        "/d",
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nabcd\r\n".to_vec(),
    );
    let resp = client().get(server.url("/d")).send().await.unwrap();
    assert!(collect(resp).await.is_err());
}

#[tokio::test]
async fn garbage_chunk_size_is_a_protocol_error() {
    let server = TestServer::start(vec![], "\"x\"").await;
    server.add_raw(
        "/c",
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\nabcd\r\n0\r\n\r\n".to_vec(),
    );
    let resp = client().get(server.url("/c")).send().await.unwrap();
    assert!(matches!(collect(resp).await, Err(Error::Protocol(_))));
}

#[tokio::test]
async fn truncated_content_length_body_is_an_error() {
    let body = make_body(100_000);
    let server = TestServer::start(body, "\"v1\"").await;
    server.interrupt_first_response_at(30_000);

    let resp = client().get(server.url("/f")).send().await.unwrap();
    assert_eq!(resp.content_length(), Some(100_000));
    let mut stream = resp.bytes_stream();
    let mut got = 0;
    let mut error = None;
    while let Some(piece) = stream.next().await {
        match piece {
            Ok(p) => got += p.len(),
            Err(e) => {
                error = Some(e);
                break;
            }
        }
    }
    assert_eq!(got, 30_000, "everything that arrived is delivered first");
    let error = error.expect("a short body must not look like a complete one");
    assert!(error.to_string().contains("body ended early"), "{error}");
    // and the stream is over after the error
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn body_without_length_ends_when_the_server_closes() {
    let server = TestServer::start(vec![], "\"x\"").await;
    server.add_raw(
        "/old",
        b"HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\n\r\nuntil the end".to_vec(),
    );
    let resp = client().get(server.url("/old")).send().await.unwrap();
    assert_eq!(resp.content_length(), None);
    assert_eq!(collect(resp).await.unwrap(), b"until the end");
}

#[tokio::test]
async fn no_content_and_not_modified_have_no_body() {
    let server = TestServer::start(vec![], "\"x\"").await;
    // these answers may carry a Content-Length that does not describe a body
    server.add_raw(
        "/204",
        b"HTTP/1.1 204 No Content\r\nContent-Length: 10\r\n\r\n".to_vec(),
    );
    server.add_raw(
        "/304",
        b"HTTP/1.1 304 Not Modified\r\nContent-Length: 10\r\n\r\n".to_vec(),
    );
    for (path, status) in [("/204", 204), ("/304", 304)] {
        let resp = client().get(server.url(path)).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), status);
        assert!(collect(resp).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn interim_100_continue_is_skipped() {
    let server = TestServer::start(vec![], "\"x\"").await;
    let mut raw = b"HTTP/1.1 100 Continue\r\n\r\n".to_vec();
    raw.extend(with_length("200 OK", "", b"final"));
    server.add_raw("/i", raw);
    let resp = client().get(server.url("/i")).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(collect(resp).await.unwrap(), b"final");
}

#[tokio::test]
async fn header_names_are_case_insensitive_and_values_are_trimmed() {
    let server = TestServer::start(vec![], "\"x\"").await;
    server.add_raw(
        "/h",
        b"HTTP/1.1 200 OK\r\nCONTENT-length:   3  \r\nx-Custom:\t spaced out \r\n\r\nabc".to_vec(),
    );
    let resp = client().get(server.url("/h")).send().await.unwrap();
    assert_eq!(resp.headers().get("X-CUSTOM").unwrap(), "spaced out");
    assert_eq!(resp.content_length(), Some(3));
    assert_eq!(collect(resp).await.unwrap(), b"abc");
}

#[tokio::test]
async fn invalid_responses_are_rejected() {
    let server = TestServer::start(vec![], "\"x\"").await;
    let cases: [(&str, &[u8]); 5] = [
        ("/junk", b"this is not HTTP\r\n\r\n"),
        ("/ver", b"HTTP/2.0 200 OK\r\nContent-Length: 0\r\n\r\n"),
        ("/code", b"HTTP/1.1 abc OK\r\nContent-Length: 0\r\n\r\n"),
        (
            "/twice",
            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nContent-Length: 4\r\n\r\nabc",
        ),
        (
            "/gzip",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n",
        ),
    ];
    for (path, raw) in cases {
        server.add_raw(path, raw.to_vec());
        let outcome = client().get(server.url(path)).send().await;
        assert!(
            matches!(outcome, Err(Error::Protocol(_))),
            "{path}: {:?}",
            outcome.map(|r| r.status())
        );
    }
}

#[tokio::test]
async fn closed_without_an_answer_is_reported() {
    let server = TestServer::start(vec![], "\"x\"").await;
    server.add_raw("/nothing", Vec::new());
    let outcome = client().get(server.url("/nothing")).send().await;
    assert!(
        matches!(outcome, Err(Error::Closed)),
        "{:?}",
        outcome.map(|r| r.status())
    );
}

// ---------------------------------------------------------------------------------------------
// Redirects
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn redirects_are_followed_and_the_final_url_is_reported() {
    let body = make_body(2_000);
    let server = TestServer::start(body.clone(), "\"v1\"").await;
    server.add_redirect("/a", "301 Moved Permanently", "/b");
    server.add_redirect("/b", "302 Found", server.url("/c").as_ref());
    server.add_redirect("/c", "307 Temporary Redirect", "d.bin?x=1"); // relative to /c
    server.add_redirect("/d", "308 Permanent Redirect", "/final.bin");

    let resp = client().get(server.url("/a")).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.url().path(), "/d.bin");
    assert_eq!(resp.url().query(), Some("x=1"));
    assert_eq!(collect(resp).await.unwrap(), body);

    let paths: Vec<String> = server.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(paths, ["/a", "/b", "/c", "/d.bin?x=1"]);
}

#[tokio::test]
async fn redirect_keeps_the_range_header() {
    let body = make_body(5_000);
    let server = TestServer::start(body.clone(), "\"v1\"").await;
    server.add_redirect("/old", "302 Found", "/new");

    let resp = client()
        .get(server.url("/old"))
        .header(HeaderName::from_static("range"), "bytes=1000-")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(resp.url().path(), "/new");
    assert_eq!(collect(resp).await.unwrap(), body[1000..]);
    assert_eq!(server.requests()[1].range.as_deref(), Some("bytes=1000-"));
}

#[tokio::test]
async fn redirect_loop_gives_up() {
    let server = TestServer::start(vec![], "\"x\"").await;
    server.add_redirect("/loop", "302 Found", "/loop");
    let outcome = client().get(server.url("/loop")).send().await;
    assert!(matches!(outcome, Err(Error::TooManyRedirects)));
    assert_eq!(server.requests().len(), 11); // the first request plus 10 redirects
}

#[tokio::test]
async fn redirect_without_location_is_just_an_answer() {
    let server = TestServer::start(vec![], "\"x\"").await;
    server.add_raw("/r", with_length("302 Found", "", b""));
    let resp = client().get(server.url("/r")).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::FOUND);
}

// ---------------------------------------------------------------------------------------------
// Connections
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn one_connection_serves_many_requests() {
    let body = make_body(50_000);
    let server = TestServer::start(body.clone(), "\"v1\"").await;
    server.set_keep_alive(true);
    let c = client();

    for _ in 0..5 {
        let resp = c.get(server.url("/f")).send().await.unwrap();
        assert_eq!(collect(resp).await.unwrap(), body);
    }
    assert_eq!(server.requests().len(), 5);
    assert_eq!(server.connections(), 1, "the connection must be reused");
    assert_eq!(c.idle_connections(), 1);
}

#[tokio::test]
async fn connection_close_is_respected() {
    let server = TestServer::start(make_body(1_000), "\"v1\"").await;
    // keep-alive stays off: the server answers `Connection: close`
    let c = client();
    for _ in 0..3 {
        let resp = c.get(server.url("/f")).send().await.unwrap();
        collect(resp).await.unwrap();
    }
    assert_eq!(server.connections(), 3);
    assert_eq!(c.idle_connections(), 0);
}

#[tokio::test]
async fn a_body_that_was_not_read_to_the_end_poisons_the_connection() {
    let server = TestServer::start(make_body(500_000), "\"v1\"").await;
    server.set_keep_alive(true);
    let c = client();

    // read a little and walk away: the rest of the body is still on the wire
    let resp = c.get(server.url("/f")).send().await.unwrap();
    let mut stream = resp.bytes_stream();
    stream.next().await.unwrap().unwrap();
    drop(stream);
    assert_eq!(c.idle_connections(), 0);

    // so the next request must use a new connection and still get a correct answer
    let resp = c.get(server.url("/f")).send().await.unwrap();
    assert_eq!(collect(resp).await.unwrap().len(), 500_000);
    assert_eq!(server.connections(), 2);
}

#[tokio::test]
async fn a_pooled_connection_the_server_closed_is_replaced() {
    let server = TestServer::start(vec![], "\"x\"").await;
    // looks reusable (HTTP/1.1, no `Connection: close`), but the server hangs up afterwards
    server.add_raw("/r", with_length("200 OK", "", b"hello"));
    let c = client();

    for _ in 0..3 {
        let resp = c.get(server.url("/r")).send().await.unwrap();
        assert_eq!(collect(resp).await.unwrap(), b"hello");
        // give the FIN time to arrive
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(server.connections(), 3);
}

#[tokio::test]
async fn the_connection_is_reused_across_a_redirect() {
    let server = TestServer::start(make_body(1_000), "\"v1\"").await;
    server.set_keep_alive(true);
    // the raw redirect closes its connection, the final answer keeps its own alive
    server.add_redirect("/go", "302 Found", "/f");
    let c = client();
    for _ in 0..2 {
        let resp = c.get(server.url("/go")).send().await.unwrap();
        assert_eq!(collect(resp).await.unwrap().len(), 1_000);
    }
    assert_eq!(c.idle_connections(), 1);
}

#[tokio::test]
async fn a_silent_server_hits_the_read_timeout() {
    // accepts connections and never says a word
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = listener.accept().await {
            held.push(s);
        }
    });

    let c = Client::builder()
        .read_timeout(Duration::from_millis(200))
        .build()
        .unwrap();
    let started = Instant::now();
    let outcome = c
        .get(format!("http://{addr}/").parse().unwrap())
        .send()
        .await;
    assert!(
        matches!(outcome, Err(Error::Timeout(_))),
        "{:?}",
        outcome.map(|r| r.status())
    );
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn a_server_that_stalls_in_the_middle_of_a_body_times_out() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\nonly this")
                    .await;
                tokio::time::sleep(Duration::from_secs(30)).await; // then nothing
            });
        }
    });
    let c = Client::builder()
        .read_timeout(Duration::from_millis(200))
        .build()
        .unwrap();
    let resp = c
        .get(format!("http://{addr}/").parse().unwrap())
        .send()
        .await
        .unwrap();
    let err = collect(resp).await.unwrap_err();
    assert!(matches!(err, Error::Timeout(_)), "{err}");
}

#[tokio::test]
async fn unreachable_port_is_a_network_error() {
    // bind and drop: nobody listens there any more
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    };
    let outcome = client()
        .get(format!("http://127.0.0.1:{port}/").parse().unwrap())
        .send()
        .await;
    assert!(matches!(outcome, Err(Error::Io(_))));
}

#[tokio::test]
async fn unsupported_scheme_and_bad_header_are_builder_errors() {
    let e = client()
        .get("ftp://example.com/x".parse().unwrap())
        .send()
        .await
        .err()
        .expect("ftp is not HTTP");
    assert!(e.is_builder());

    let e = client()
        .get("http://127.0.0.1:1/".parse().unwrap())
        .header(HeaderName::from_static("x-bad"), "line\r\nbreak")
        .send()
        .await
        .err()
        .expect("a header value may not contain a line break");
    assert!(e.is_builder());
}

// ---------------------------------------------------------------------------------------------
// TLS
// ---------------------------------------------------------------------------------------------

// ---------------------------------------------------------------------------------------------
// A proxy to test against
// ---------------------------------------------------------------------------------------------

/// A small HTTP proxy: `CONNECT host:port` opens a tunnel, and a request in absolute form
/// (`GET http://host:port/path`) is passed on in origin form. With `credentials` it answers
/// `407` to anyone who does not send exactly `Proxy-Authorization: <credentials>`.
struct TestProxy {
    port: u16,
    /// The request line of everything that reached the proxy, in order.
    seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl TestProxy {
    async fn start(credentials: Option<&'static str>) -> TestProxy {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let log = log.clone();
                tokio::spawn(async move {
                    let _ = TestProxy::serve(client, credentials, log).await;
                });
            }
        });
        TestProxy { port, seen }
    }

    fn proxy(&self) -> mydownloader::proxy::Proxy {
        mydownloader::proxy::Proxy::parse(&format!("http://127.0.0.1:{}", self.port)).unwrap()
    }

    fn lines(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }

    async fn serve(
        mut client: tokio::net::TcpStream,
        credentials: Option<&'static str>,
        log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) -> std::io::Result<()> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 2048];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = client.read(&mut chunk).await?;
            if n == 0 {
                return Ok(());
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let head_end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let text = String::from_utf8_lossy(&buf[..head_end]).to_string();
        let first = text.lines().next().unwrap_or("").to_string();
        log.lock().unwrap().push(first.clone());

        let sent = text
            .lines()
            .find_map(|l| l.strip_prefix("Proxy-Authorization: "))
            .map(str::to_string);
        if credentials.is_some() && sent.as_deref() != credentials {
            client
                .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await?;
            return Ok(());
        }

        let mut parts = first.split_whitespace();
        let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        if method == "CONNECT" {
            let mut upstream = tokio::net::TcpStream::connect(target).await?;
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await?;
            // whatever followed the head already belongs to the tunnel
            upstream.write_all(&buf[head_end..]).await?;
            tokio::io::copy_bidirectional(&mut client, &mut upstream).await?;
        } else {
            // absolute form: http://host:port/path -> host:port and /path
            let rest = target.strip_prefix("http://").unwrap_or(target);
            let (authority, path) = rest
                .split_once('/')
                .map_or((rest, "/".to_string()), |(a, p)| (a, format!("/{p}")));
            let mut upstream = tokio::net::TcpStream::connect(authority).await?;
            let origin_head = text
                .replacen(target, &path, 1)
                .lines()
                .filter(|l| !l.starts_with("Proxy-Authorization"))
                .collect::<Vec<_>>()
                .join("\r\n")
                + "\r\n\r\n";
            upstream.write_all(origin_head.as_bytes()).await?;
            upstream.write_all(&buf[head_end..]).await?;
            tokio::io::copy_bidirectional(&mut client, &mut upstream).await?;
        }
        Ok(())
    }
}

mod proxy {
    use super::*;
    use mydownloader::proxy::ProxyConfig;

    fn through(proxy: &TestProxy) -> Client {
        Client::builder()
            .user_agent("proxy-tests")
            .proxies(ProxyConfig::all_through(proxy.proxy()))
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn a_plain_http_request_goes_to_the_proxy_in_absolute_form() {
        let body = make_body(3_000);
        let server = TestServer::start(body.clone(), "\"x\"").await;
        let proxy = TestProxy::start(None).await;
        let url = server.url("/some/file.bin?x=1");

        let resp = through(&proxy).get(url.clone()).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(collect(resp).await.unwrap(), body);

        assert_eq!(
            proxy.lines(),
            [format!("GET {url} HTTP/1.1")],
            "the proxy was asked for the whole URL"
        );
        // and the server behind it saw an ordinary request
        assert_eq!(server.requests()[0].path, "/some/file.bin?x=1");
    }

    #[tokio::test]
    async fn the_proxy_credentials_are_sent_and_a_wrong_login_is_a_407() {
        let server = TestServer::start(make_body(10), "\"x\"").await;
        // Aladdin:open sesame
        let proxy = TestProxy::start(Some("Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==")).await;
        let url = server.url("/f");
        let with = |login: &str| {
            Client::builder()
                .proxies(ProxyConfig::all_through(
                    mydownloader::proxy::Proxy::parse(&format!(
                        "http://{login}127.0.0.1:{}",
                        proxy.port
                    ))
                    .unwrap(),
                ))
                .build()
                .unwrap()
        };

        let ok = with("Aladdin:open%20sesame@")
            .get(url.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);

        // an answer from the proxy, not a failure of the client
        let denied = with("").get(url).send().await.unwrap();
        assert_eq!(denied.status(), StatusCode::PROXY_AUTHENTICATION_REQUIRED);
        // the credentials never reach the server behind the proxy
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn hosts_in_no_proxy_are_reached_directly() {
        let server = TestServer::start(make_body(10), "\"x\"").await;
        let proxy = TestProxy::start(None).await;
        let env = format!("http://127.0.0.1:{}", proxy.port);
        let cfg = ProxyConfig::from_env(|name| match name {
            "HTTP_PROXY" => Some(env.clone()),
            "NO_PROXY" => Some("127.0.0.0/8".to_string()),
            _ => None,
        })
        .unwrap();
        let c = Client::builder().proxies(cfg).build().unwrap();
        let resp = c.get(server.url("/f")).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(proxy.lines().is_empty(), "{:?}", proxy.lines());
    }

    #[tokio::test]
    async fn an_unreachable_proxy_is_a_network_error() {
        let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free); // nobody listens there now
        let c = Client::builder()
            .proxies(ProxyConfig::all_through(
                mydownloader::proxy::Proxy::parse(&format!("127.0.0.1:{port}")).unwrap(),
            ))
            .build()
            .unwrap();
        let err = c
            .get("http://example.invalid/".parse().unwrap())
            .send()
            .await
            .err()
            .unwrap();
        assert!(matches!(err, Error::Io(_)), "{err}");
        assert!(!err.fallback_worthy());
    }

    #[tokio::test]
    async fn through_the_facade_an_http_proxy_is_used_by_the_native_engine() {
        let server = TestServer::start(make_body(500), "\"x\"").await;
        let proxy = TestProxy::start(None).await;
        let value = format!("http://127.0.0.1:{}", proxy.port);
        let client = AnyClient::with_env(
            Engine::Native,
            "facade-tests",
            Duration::from_secs(5),
            |n| (n == "http_proxy").then(|| value.clone()),
        )
        .unwrap();
        assert_eq!(client.proxy_notice(), None);
        let resp = client.get(server.url("/x")).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(proxy.lines().len(), 1);
        assert!(client.fallback_sites().is_empty());
    }

    #[tokio::test]
    async fn a_socks_proxy_leaves_everything_to_reqwest_with_a_notice() {
        let body = make_body(5_000);
        let server = TestServer::start(vec![], "\"x\"").await;
        // the built-in client would refuse this one, so reaching it proves reqwest was used
        server.add_raw("/huge.bin", {
            let big = "a".repeat(20_000);
            let mut out = format!(
                "HTTP/1.1 200 OK\r\nX-Huge: {big}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            out.extend_from_slice(&body);
            out
        });
        let client = AnyClient::with_env(
            Engine::Native,
            "facade-tests",
            Duration::from_secs(5),
            |n| (n == "ALL_PROXY").then(|| "socks5://user:secret@127.0.0.1:1".to_string()),
        )
        .unwrap();
        let note = client.proxy_notice().expect("a notice");
        assert!(note.contains("ALL_PROXY") && note.contains("socks5") && note.contains("reqwest"));
        assert!(!note.contains("secret"), "{note}");
        let resp = client.get(server.url("/huge.bin")).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
}

mod tls {
    use super::*;
    use std::sync::Arc;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use tokio_rustls::rustls::ServerConfig;
    use tokio_rustls::TlsAcceptor;

    /// A server with a self-signed certificate for 127.0.0.1 that answers every request
    /// with `hello over TLS`. Returns its port and the certificate.
    async fn start() -> (u16, CertificateDer<'static>) {
        let certified = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let cert = certified.cert.der().clone();
        let key =
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()));

        #[allow(deprecated)]
        let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return; // the client refused our certificate
                    };
                    let mut buf = [0u8; 4096];
                    let _ = tls.read(&mut buf).await;
                    let _ = tls
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 14\r\nConnection: close\r\n\r\nhello over TLS",
                        )
                        .await;
                    let _ = tls.shutdown().await;
                });
            }
        });
        (port, cert)
    }

    #[tokio::test]
    async fn https_works_with_a_trusted_certificate() {
        let (port, cert) = start().await;
        let c = Client::builder()
            .add_root_certificate(cert)
            .build()
            .unwrap();
        let resp = c
            .get(format!("https://127.0.0.1:{port}/").parse().unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(collect(resp).await.unwrap(), b"hello over TLS");
    }

    #[tokio::test]
    async fn https_goes_through_a_connect_tunnel() {
        let (port, cert) = start().await;
        let proxy = TestProxy::start(None).await;
        let c = Client::builder()
            .add_root_certificate(cert)
            .proxies(mydownloader::proxy::ProxyConfig::all_through(proxy.proxy()))
            .build()
            .unwrap();
        let resp = c
            .get(format!("https://127.0.0.1:{port}/").parse().unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(collect(resp).await.unwrap(), b"hello over TLS");
        // the proxy only saw the tunnel being asked for; the request inside it is TLS
        assert_eq!(
            proxy.lines(),
            [format!("CONNECT 127.0.0.1:{port} HTTP/1.1")]
        );
    }

    #[tokio::test]
    async fn the_certificate_is_still_checked_inside_the_tunnel() {
        let (port, _cert) = start().await;
        let proxy = TestProxy::start(None).await;
        let c = Client::builder()
            .proxies(mydownloader::proxy::ProxyConfig::all_through(proxy.proxy()))
            .build()
            .unwrap();
        let err = c
            .get(format!("https://127.0.0.1:{port}/").parse().unwrap())
            .send()
            .await
            .err()
            .expect("a proxy must not make a bad certificate acceptable");
        assert!(matches!(err, Error::Tls(_)), "{err}");
    }

    #[tokio::test]
    async fn a_proxy_that_refuses_the_tunnel_is_reported_with_its_answer() {
        let (port, cert) = start().await;
        let proxy = TestProxy::start(Some("Basic eDp5")).await; // x:y, which we do not send
        let c = Client::builder()
            .add_root_certificate(cert)
            .proxies(mydownloader::proxy::ProxyConfig::all_through(proxy.proxy()))
            .build()
            .unwrap();
        let err = c
            .get(format!("https://127.0.0.1:{port}/").parse().unwrap())
            .send()
            .await
            .err()
            .unwrap();
        let text = err.to_string();
        assert!(matches!(err, Error::Io(_)), "{text}");
        assert!(
            text.contains("407") && text.contains("user:password@"),
            "{text}"
        );
        assert!(!err.fallback_worthy());
    }

    #[tokio::test]
    async fn an_untrusted_certificate_is_refused() {
        let (port, _cert) = start().await;
        // the default client only trusts the public root certificates
        let outcome = client()
            .get(format!("https://127.0.0.1:{port}/").parse().unwrap())
            .send()
            .await;
        let err = outcome
            .err()
            .expect("a self-signed certificate must not be accepted");
        assert!(matches!(err, Error::Tls(_)), "{err}");
        assert!(
            err.to_string().to_lowercase().contains("certificate"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn plain_http_to_a_tls_port_fails_cleanly() {
        let (port, _cert) = start().await;
        let outcome = client()
            .get(format!("http://127.0.0.1:{port}/").parse().unwrap())
            .send()
            .await;
        assert!(outcome.is_err());
    }
}

// ---------------------------------------------------------------------------------------------
// The two engines side by side
// ---------------------------------------------------------------------------------------------

fn engines() -> [AnyClient; 2] {
    let ua = "parity-tests";
    let t = Duration::from_secs(15);
    [
        AnyClient::with_env(Engine::Reqwest, ua, t, |_| None).unwrap(),
        AnyClient::with_env(Engine::Native, ua, t, |_| None).unwrap(),
    ]
}

/// What a response looks like from the downloader's point of view.
#[derive(Debug, PartialEq)]
struct Seen {
    status: u16,
    url: String,
    content_length: Option<u64>,
    etag: Option<String>,
    accept_ranges: Option<String>,
    content_range: Option<String>,
    body: Vec<u8>,
}

async fn look(client: &AnyClient, url: url::Url, range: Option<&str>) -> Seen {
    let mut req = client.get(url);
    if let Some(r) = range {
        req = req.header(HeaderName::from_static("range"), r);
    }
    let resp = req.send().await.unwrap();
    let text = |h: HeaderName| {
        resp.headers()
            .get(h)
            .map(|v| v.to_str().unwrap().to_string())
    };
    let status = resp.status().as_u16();
    let url = resp.url().to_string();
    let content_length = resp.content_length();
    let (etag, accept_ranges, content_range) =
        (text(ETAG), text(ACCEPT_RANGES), text(CONTENT_RANGE));
    let mut stream = resp.bytes_stream();
    let mut body = Vec::new();
    while let Some(piece) = stream.next().await {
        body.extend_from_slice(&piece.unwrap());
    }
    Seen {
        status,
        url,
        content_length,
        etag,
        accept_ranges,
        content_range,
        body,
    }
}

#[tokio::test]
async fn both_engines_see_the_same_thing() {
    let body = make_body(120_000);
    let server = TestServer::start(body, "\"v1\"").await;
    server.add_raw("/chunked", chunked(&make_body(40_000), 4_096));
    server.add_redirect("/hop", "302 Found", "/f.bin");

    let cases: [(&str, Option<&str>); 7] = [
        ("/f.bin", None),
        ("/f.bin", Some("bytes=1000-")),
        ("/f.bin", Some("bytes=10-19")),
        ("/f.bin", Some("bytes=999999-")), // 416
        ("/missing/nope", None),           // 404
        ("/hop", None),                    // redirect
        ("/chunked", None),
    ];
    let [reqwest, native] = engines();
    for (path, range) in cases {
        let a = look(&reqwest, server.url(path), range).await;
        let b = look(&native, server.url(path), range).await;
        assert_eq!(a, b, "{path} {range:?}");
    }
}

// ---------------------------------------------------------------------------------------------
// Speed (run on purpose: cargo test --release --test native -- --ignored --nocapture)
// ---------------------------------------------------------------------------------------------

#[tokio::test]
#[ignore = "benchmark; run it with --release --ignored --nocapture"]
async fn compare_speed_of_the_two_engines() {
    const BIG: usize = 128 << 20;
    const SMALL_REQUESTS: usize = 400;

    let big = TestServer::start(vec![0x5a; BIG], "\"big\"").await;
    let small = TestServer::start(make_body(2_000), "\"small\"").await;
    small.set_keep_alive(true);
    big.set_keep_alive(true);

    println!(
        "\n{:<10} {:>22} {:>34}",
        "engine", "128 MiB in one go", "400 small requests, one at a time"
    );
    for client in engines() {
        // warm up (connection, TLS config, allocator)
        look(&client, small.url("/a"), None).await;

        let t = Instant::now();
        let seen = look(&client, big.url("/big.bin"), None).await;
        let big_time = t.elapsed();
        assert_eq!(seen.body.len(), BIG);

        let t = Instant::now();
        for i in 0..SMALL_REQUESTS {
            let url = small.url(&format!("/small/{i}"));
            look(&client, url, None).await;
        }
        let small_time = t.elapsed();

        println!(
            "{:<10} {:>10.2?} ({:>7.0} MiB/s) {:>16.2?} ({:>6.0} req/s)",
            client.engine().to_string(),
            big_time,
            (BIG >> 20) as f64 / big_time.as_secs_f64(),
            small_time,
            SMALL_REQUESTS as f64 / small_time.as_secs_f64(),
        );
    }
    println!(
        "connections opened by the small-request server: {}\n",
        small.connections()
    );
}

#[test]
fn the_engine_variable_selects_the_engine_of_the_other_test_suites() {
    let wanted = std::env::var("MYDOWNLOADER_ENGINE")
        .ok()
        .and_then(|v| v.parse::<Engine>().ok())
        .unwrap_or_default();
    assert_eq!(common::client().engine(), wanted);
}

// ---------------------------------------------------------------------------------------------
// The fallback to reqwest
// ---------------------------------------------------------------------------------------------

mod fallback {
    use super::*;
    use mydownloader::download::{fetch_with, FetchOptions};
    use mydownloader::events::{Reporter, Update};
    use mydownloader::polite::RetryPolicy;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Notices(Mutex<Vec<String>>);

    impl Reporter for Notices {
        fn report(&self, update: Update) {
            if let Update::Notice { text } = update {
                self.0.lock().unwrap().push(text);
            }
        }
    }

    fn native_client() -> AnyClient {
        AnyClient::with_env(
            Engine::Native,
            "fallback-tests",
            Duration::from_secs(15),
            |_| None,
        )
        .unwrap()
    }

    /// A header line longer than the 16 KiB the built-in client accepts (think of a huge
    /// cookie). Servers do send these, and reqwest copes with them.
    fn response_with_huge_header(body: &[u8]) -> Vec<u8> {
        let big = "a".repeat(20_000);
        with_length("200 OK", &format!("X-Huge: {big}\r\n"), body)
    }

    /// A chunk size written with 20 hex digits (leading zeros). Legal, but nobody writes it
    /// this way, and the built-in client refuses sizes longer than 16 digits.
    fn response_with_padded_chunk_size(body: &[u8]) -> Vec<u8> {
        let mut out = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        out.extend_from_slice(format!("{:020x}\r\n", body.len()).as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\r\n0\r\n\r\n");
        out
    }

    #[tokio::test]
    async fn a_response_the_native_client_rejects_is_served_by_reqwest_and_announced() {
        let body = make_body(5_000);
        let server = TestServer::start(vec![], "\"x\"").await;
        server.add_raw("/huge.bin", response_with_huge_header(&body));
        server.add_raw("/huge2.bin", response_with_huge_header(&body));
        server.add_raw("/ok.bin", with_length("200 OK", "", &body));
        let client = native_client();
        let notices = Notices::default();
        let dir = tempfile::tempdir().unwrap();
        let opts = FetchOptions::default();

        // the native client alone says no
        let alone = Client::new()
            .unwrap()
            .get(server.url("/huge.bin"))
            .send()
            .await;
        assert!(matches!(alone, Err(Error::Protocol(_))));

        let fetched = fetch_with(
            &client,
            &server.url("/huge.bin"),
            dir.path(),
            &notices,
            &opts,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&fetched.path).unwrap(), body);
        {
            let seen = notices.0.lock().unwrap();
            assert_eq!(seen.len(), 1, "{seen:?}");
            assert!(seen[0].contains("reqwest"), "{}", seen[0]);
            assert!(seen[0].contains(&format!("127.0.0.1:{}", server.url("/").port().unwrap())));
        }
        assert_eq!(client.fallback_sites().len(), 1);

        // the site is remembered: no new notice, and the file arrives the same way
        let again = fetch_with(
            &client,
            &server.url("/huge2.bin"),
            dir.path(),
            &notices,
            &opts,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&again.path).unwrap(), body);
        assert_eq!(notices.0.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_body_the_native_client_rejects_switches_to_reqwest_without_using_an_attempt() {
        let body = make_body(3_000);
        let server = TestServer::start(vec![], "\"x\"").await;
        server.add_raw("/t.bin", response_with_padded_chunk_size(&body));
        let client = native_client();
        let notices = Notices::default();
        let dir = tempfile::tempdir().unwrap();
        // no retries at all: the switch itself must not count as one
        let opts = FetchOptions {
            retry: RetryPolicy::none(),
            ..FetchOptions::default()
        };

        let outcome = fetch_with(&client, &server.url("/t.bin"), dir.path(), &notices, &opts).await;
        // reqwest has to accept this response too, or there is nothing to switch to
        let fetched = outcome.expect("the download must succeed through reqwest");
        assert_eq!(std::fs::read(&fetched.path).unwrap(), body);
        assert_eq!(notices.0.lock().unwrap().len(), 1);
        assert_eq!(client.fallback_sites().len(), 1);
    }

    #[tokio::test]
    async fn ordinary_servers_never_trigger_it() {
        let server = TestServer::start(make_body(10_000), "\"v1\"").await;
        let client = native_client();
        let notices = Notices::default();
        let dir = tempfile::tempdir().unwrap();
        fetch_with(
            &client,
            &server.url("/f.bin"),
            dir.path(),
            &notices,
            &FetchOptions::default(),
        )
        .await
        .unwrap();
        assert!(notices.0.lock().unwrap().is_empty());
        assert!(client.fallback_sites().is_empty());
    }

    #[tokio::test]
    async fn network_failures_do_not_switch_engines() {
        // a closed port is the server's problem, not a reason to try another client
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };
        let client = native_client();
        let url = format!("http://127.0.0.1:{port}/x").parse().unwrap();
        assert!(client.get(url).send().await.is_err());
        assert!(client.fallback_sites().is_empty());
        assert!(client.take_notices().is_empty());
    }

    #[tokio::test]
    async fn the_reqwest_engine_has_nothing_to_announce() {
        let client = AnyClient::new(Engine::Reqwest, "t", Duration::from_secs(5)).unwrap();
        assert!(client.take_notices().is_empty());
        assert!(client.fallback_sites().is_empty());
    }
}
