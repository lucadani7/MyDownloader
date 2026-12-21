//! Minimal hand-written HTTP/1.1 test server.
//!
//! Serves one resource at any path (except `/missing*`, which returns 404) and supports:
//!   - `Range: bytes=N-` -> 206 Partial Content (or 416 if N is past the end)
//!   - `If-Range: <etag>` -> if it does not match, ignore Range and send the full body (200)
//!   - simulating a connection that dies mid-body (first response only)
//!   - turning Range support off entirely
//!   - failing the next N requests to a path with a status such as 503 (optionally with
//!     a `Retry-After` header)
//!
//! Every request is recorded so tests can assert on the headers the client sent.
#![allow(dead_code)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use url::Url;

#[derive(Clone, Debug)]
pub struct RecordedRequest {
    pub path: String,
    pub range: Option<String>,
    pub if_range: Option<String>,
    /// When the request arrived.
    pub at: std::time::Instant,
}

/// A path that fails a number of times before it works.
struct Failure {
    remaining: u32,
    status: &'static str,
    retry_after: Option<u32>,
}

struct State {
    body: Vec<u8>,
    etag: String,
    support_range: bool,
    interrupt_first_at: Option<usize>,
    requests: Vec<RecordedRequest>,
    /// Extra resources: path -> (content type, body). Always served with a plain 200.
    routes: HashMap<String, (String, Vec<u8>)>,
    failures: HashMap<String, Failure>,
}

pub struct TestServer {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
}

impl TestServer {
    /// Starts the server on a random local port.
    pub async fn start(body: Vec<u8>, etag: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(State {
            body,
            etag: etag.to_string(),
            support_range: true,
            interrupt_first_at: None,
            requests: Vec::new(),
            routes: HashMap::new(),
            failures: HashMap::new(),
        }));

        let shared = state.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let st = shared.clone();
                tokio::spawn(async move {
                    let _ = handle(stream, st).await;
                });
            }
        });

        TestServer { addr, state }
    }

    pub fn url(&self, path: &str) -> Url {
        Url::parse(&format!("http://{}{}", self.addr, path)).unwrap()
    }

    /// The next response that carries a body is cut after `n` bytes
    /// (the declared Content-Length stays the full size).
    pub fn interrupt_first_response_at(&self, n: usize) {
        self.state.lock().unwrap().interrupt_first_at = Some(n);
    }

    /// Adds a resource served at exactly `path` (query string included).
    pub fn add_route(&self, path: &str, content_type: &str, body: Vec<u8>) {
        self.state
            .lock()
            .unwrap()
            .routes
            .insert(path.to_string(), (content_type.to_string(), body));
    }

    /// The next `times` requests to `path` get `status` (for example `"503 Service Unavailable"`),
    /// with a `Retry-After: <seconds>` header if given. After that the path works normally.
    pub fn fail_next(
        &self,
        path: &str,
        times: u32,
        status: &'static str,
        retry_after: Option<u32>,
    ) {
        self.state.lock().unwrap().failures.insert(
            path.to_string(),
            Failure {
                remaining: times,
                status,
                retry_after,
            },
        );
    }

    pub fn set_support_range(&self, on: bool) {
        self.state.lock().unwrap().support_range = on;
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.state.lock().unwrap().requests.clone()
    }
}

/// Deterministic pseudo-random bytes (LCG), so no extra dependency is needed.
pub fn make_body(len: usize) -> Vec<u8> {
    let mut x: u32 = 0x1234_5678;
    (0..len)
        .map(|_| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (x >> 24) as u8
        })
        .collect()
}

struct Plan {
    status: &'static str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    cut_after: Option<usize>,
}

fn parse_range_start(value: &str) -> Option<usize> {
    value
        .strip_prefix("bytes=")?
        .strip_suffix('-')?
        .parse()
        .ok()
}

fn build_response(st: &mut State, path: &str, range: Option<&str>, if_range: Option<&str>) -> Plan {
    if let Some(failure) = st.failures.get_mut(path) {
        if failure.remaining > 0 {
            failure.remaining -= 1;
            let mut headers = Vec::new();
            if let Some(seconds) = failure.retry_after {
                headers.push(("Retry-After".to_string(), seconds.to_string()));
            }
            return Plan {
                status: failure.status,
                headers,
                body: vec![],
                cut_after: None,
            };
        }
    }

    if let Some((content_type, body)) = st.routes.get(path).cloned() {
        return Plan {
            status: "200 OK",
            headers: vec![("Content-Type".to_string(), content_type)],
            body,
            cut_after: None,
        };
    }

    if path.starts_with("/missing") {
        return Plan {
            status: "404 Not Found",
            headers: vec![],
            body: vec![],
            cut_after: None,
        };
    }

    let total = st.body.len();
    let mut headers = vec![
        ("ETag".to_string(), st.etag.clone()),
        (
            "Accept-Ranges".to_string(),
            if st.support_range { "bytes" } else { "none" }.to_string(),
        ),
    ];

    // Which start offset (if any) do we honor?
    let mut start = if st.support_range {
        range.and_then(parse_range_start)
    } else {
        None
    };
    if let Some(v) = if_range {
        if v != st.etag {
            start = None; // validator mismatch: send the whole (new) file
        }
    }

    match start {
        Some(s) if s >= total => {
            headers.push(("Content-Range".to_string(), format!("bytes */{total}")));
            Plan {
                status: "416 Range Not Satisfiable",
                headers,
                body: vec![],
                cut_after: None,
            }
        }
        Some(s) => {
            headers.push((
                "Content-Range".to_string(),
                format!("bytes {}-{}/{}", s, total - 1, total),
            ));
            let body = st.body[s..].to_vec();
            let cut_after = st.interrupt_first_at.take().filter(|&n| n < body.len());
            Plan {
                status: "206 Partial Content",
                headers,
                body,
                cut_after,
            }
        }
        None => {
            let body = st.body.clone();
            let cut_after = st.interrupt_first_at.take().filter(|&n| n < body.len());
            Plan {
                status: "200 OK",
                headers,
                body,
                cut_after,
            }
        }
    }
}

async fn handle(mut stream: TcpStream, state: Arc<Mutex<State>>) -> std::io::Result<()> {
    // Read the request head (up to the blank line)
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 || buf.len() > 16 * 1024 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }

    let head = String::from_utf8_lossy(&buf).to_string();
    let mut lines = head.split("\r\n");
    let path = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string();

    let (mut range, mut if_range) = (None, None);
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            match k.trim().to_ascii_lowercase().as_str() {
                "range" => range = Some(v.trim().to_string()),
                "if-range" => if_range = Some(v.trim().to_string()),
                _ => {}
            }
        }
    }

    // Decide the response while holding the lock, then release it before any await
    let plan = {
        let mut st = state.lock().unwrap();
        st.requests.push(RecordedRequest {
            path: path.clone(),
            range: range.clone(),
            if_range: if_range.clone(),
            at: std::time::Instant::now(),
        });
        build_response(&mut st, &path, range.as_deref(), if_range.as_deref())
    };

    let mut out = format!("HTTP/1.1 {}\r\n", plan.status);
    for (k, v) in &plan.headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        plan.body.len()
    ));
    stream.write_all(out.as_bytes()).await?;

    let to_send = plan.cut_after.unwrap_or(plan.body.len());
    stream.write_all(&plan.body[..to_send]).await?;
    stream.flush().await?;
    stream.shutdown().await?; // with cut_after this closes early: the client sees a truncated body
    Ok(())
}

use std::path::Path;

/// A tiny site:
///   index.html -> page2.html, file.bin, img/a.png, (mailto/javascript links), /missing/gone.bin
///   page2.html -> deep.html, index.html (a cycle)
///   deep.html  -> deeper.bin
pub async fn site() -> TestServer {
    let server = TestServer::start(make_body(10), "\"v1\"").await;
    let html = "text/html; charset=utf-8";
    server.add_route(
        "/index.html",
        html,
        br##"<html><body>
            <a href="page2.html">page 2</a>
            <a href="file.bin#frag">file</a>
            <img src="img/a.png">
            <a href="mailto:someone@example.com">mail</a>
            <a href="javascript:void(0)">js</a>
            <a href="/missing/gone.bin">broken</a>
        </body></html>"##
            .to_vec(),
    );
    server.add_route(
        "/page2.html",
        html,
        br#"<a href="/deep.html">deep</a> <a href="/index.html">back</a>"#.to_vec(),
    );
    server.add_route(
        "/deep.html",
        html,
        br#"<a href="/deeper.bin">bin</a>"#.to_vec(),
    );
    server.add_route("/file.bin", "application/octet-stream", make_body(2_000));
    server.add_route("/img/a.png", "image/png", make_body(3_000));
    server.add_route("/deeper.bin", "application/octet-stream", make_body(4_000));
    server
}

/// Files are saved under `<out>/<host>/<path>`; the test server listens on 127.0.0.1.
pub fn saved(out: &Path, rel: &str) -> bool {
    out.join("127.0.0.1").join(rel).exists()
}
