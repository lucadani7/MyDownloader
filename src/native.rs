//! An HTTP/1.1 client written from scratch on top of `TcpStream` and `tokio-rustls`.
//!
//! This is the "how does it really work" half of the project: no `reqwest`, no `hyper`.
//! It does what MyDownloader needs and nothing more:
//!
//!   * `GET` and `HEAD`, `http://` and `https://` (TLS 1.2/1.3 with the Mozilla root set)
//!   * the request is written by hand: request line, `Host`, `User-Agent`, extra headers
//!   * the response is parsed by hand: status line, headers, then the body framing of
//!     RFC 9112 section 6.3 -- no body (HEAD, 1xx, 204, 304), `Transfer-Encoding: chunked`,
//!     `Content-Length`, or "until the server closes the connection"
//!   * a body that ends before the framing says it should is an **error**, never a short
//!     success (resuming a download depends on this)
//!   * redirects (301, 302, 303, 307, 308), at most 10 hops
//!   * persistent connections: a connection whose body was read to the end goes back into
//!     a small per-host pool; a pooled connection the server closed in the meantime is
//!     detected and the request is repeated on a fresh one
//!   * timeouts for connecting and for every read
//!   * plain `http://` proxies (see [`crate::proxy`]): `https://` URLs through a `CONNECT`
//!     tunnel, `http://` ones as absolute-form requests, `Proxy-Authorization: Basic`
//!
//! Not supported (on purpose): HTTP/2, `https://` and SOCKS proxies, compression (we never send
//! `Accept-Encoding`, so servers send the bytes as they are), cookies, authentication.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::proxy::{Proxy, ProxyConfig};
use bytes::Bytes;
use futures_util::stream::BoxStream;
use futures_util::StreamExt;
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, ACCEPT, CONNECTION, CONTENT_LENGTH, LOCATION,
    TRANSFER_ENCODING, USER_AGENT,
};
use reqwest::{Method, StatusCode};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;
use url::{Host, Url};

/// Longest status line, header line or chunk-size line we accept.
const MAX_LINE: u64 = 16 * 1024;
/// Most header lines we accept in one response.
const MAX_HEADERS: usize = 128;
/// How much we read from the socket at a time.
const READ_CHUNK: usize = 64 * 1024;
/// Idle connections kept per (scheme, host, port).
const MAX_IDLE_PER_HOST: usize = 8;
/// An idle connection older than this is not reused (servers close idle ones anyway).
const MAX_IDLE_AGE: Duration = Duration::from_secs(20);
/// A redirect response with a body bigger than this is not read to the end (the connection is
/// closed instead of reused).
const MAX_REDIRECT_BODY: u64 = 64 * 1024;

// ---------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
pub enum Error {
    /// The request itself is wrong (bad URL scheme, invalid header).
    Builder(String),
    /// The network failed.
    Io(io::Error),
    /// The server sent something that is not valid HTTP/1.x.
    Protocol(String),
    /// The TLS handshake failed (untrusted certificate, no common protocol version, ...).
    Tls(io::Error),
    /// Nothing happened for too long ("connect", "read", "write").
    Timeout(&'static str),
    /// The connection was closed before the server sent a single byte of response.
    Closed,
    TooManyRedirects,
}

impl Error {
    pub fn is_builder(&self) -> bool {
        matches!(self, Error::Builder(_))
    }

    /// Errors where another HTTP client might still succeed: the server answers in a way
    /// this small client does not accept (or does not understand), but that is not
    /// necessarily wrong. Network failures and timeouts are not in this group.
    pub fn fallback_worthy(&self) -> bool {
        matches!(self, Error::Protocol(_) | Error::Tls(_))
    }

    /// A connection that sat in the pool can be closed by the server at any moment; these
    /// errors on a *reused* connection mean "try again on a new one".
    fn looks_stale(&self) -> bool {
        match self {
            Error::Closed => true,
            Error::Io(e) => matches!(
                e.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::UnexpectedEof
            ),
            _ => false,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Builder(m) => write!(f, "invalid request: {m}"),
            Error::Io(e) => write!(f, "network error: {e}"),
            Error::Protocol(m) => write!(f, "invalid HTTP response: {m}"),
            Error::Tls(e) => write!(f, "TLS error: {e}"),
            Error::Timeout(what) => write!(f, "timed out ({what})"),
            Error::Closed => write!(f, "connection closed before a response was received"),
            Error::TooManyRedirects => write!(f, "too many redirects"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) | Error::Tls(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

// ---------------------------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------------------------

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// One open connection (plain or TLS) with a read buffer.
struct Conn {
    io: BufReader<Box<dyn Io>>,
    idle_since: Instant,
}

/// What identifies a connection that may be reused.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    tls: bool,
    host: String,
    port: u16,
}

struct Inner {
    user_agent: Option<String>,
    connect_timeout: Duration,
    read_timeout: Duration,
    max_redirects: usize,
    tls: TlsConnector,
    proxies: ProxyConfig,
    idle: Mutex<HashMap<Key, Vec<Conn>>>,
}

#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

pub struct ClientBuilder {
    user_agent: Option<String>,
    connect_timeout: Duration,
    read_timeout: Duration,
    max_redirects: usize,
    extra_roots: Vec<CertificateDer<'static>>,
    proxies: ProxyConfig,
}

impl Default for ClientBuilder {
    fn default() -> Self {
        ClientBuilder {
            user_agent: None,
            connect_timeout: Duration::from_secs(30),
            read_timeout: Duration::from_secs(60),
            max_redirects: 10,
            extra_roots: Vec::new(),
            proxies: ProxyConfig::default(),
        }
    }
}

impl ClientBuilder {
    pub fn user_agent(mut self, ua: &str) -> Self {
        self.user_agent = Some(ua.to_string());
        self
    }

    pub fn connect_timeout(mut self, t: Duration) -> Self {
        self.connect_timeout = t;
        self
    }

    /// How long a single read (the response head, or the next piece of the body) may take.
    pub fn read_timeout(mut self, t: Duration) -> Self {
        self.read_timeout = t;
        self
    }

    pub fn max_redirects(mut self, n: usize) -> Self {
        self.max_redirects = n;
        self
    }

    /// Sends requests through HTTP proxies: plain `http://` URLs as absolute-form requests,
    /// `https://` ones through a `CONNECT` tunnel. Without this every connection is direct.
    pub fn proxies(mut self, proxies: ProxyConfig) -> Self {
        self.proxies = proxies;
        self
    }

    /// Trusts one more certificate (DER), for example a self-signed one used in tests.
    pub fn add_root_certificate(mut self, der: CertificateDer<'static>) -> Self {
        self.extra_roots.push(der);
        self
    }

    pub fn build(self) -> Result<Client, Error> {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        for der in self.extra_roots {
            roots
                .add(der)
                .map_err(|e| Error::Builder(format!("bad root certificate: {e}")))?;
        }
        // `ring` is the only provider that builds everywhere without a C compiler or NASM;
        // the deprecation note is about post-quantum key exchange, which we do not need
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| Error::Builder(format!("TLS setup failed: {e}")))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        // We only speak HTTP/1.1
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Client {
            inner: Arc::new(Inner {
                user_agent: self.user_agent,
                connect_timeout: self.connect_timeout,
                read_timeout: self.read_timeout,
                max_redirects: self.max_redirects,
                tls: TlsConnector::from(Arc::new(config)),
                proxies: self.proxies,
                idle: Mutex::new(HashMap::new()),
            }),
        })
    }
}

impl Client {
    pub fn builder() -> ClientBuilder {
        ClientBuilder::default()
    }

    pub fn new() -> Result<Client, Error> {
        Client::builder().build()
    }

    pub fn get(&self, url: Url) -> RequestBuilder {
        self.request(Method::GET, url)
    }

    pub fn head(&self, url: Url) -> RequestBuilder {
        self.request(Method::HEAD, url)
    }

    fn request(&self, method: Method, url: Url) -> RequestBuilder {
        RequestBuilder {
            client: self.clone(),
            method,
            url,
            headers: HeaderMap::new(),
            error: None,
        }
    }

    /// How many idle connections are being kept right now (used by tests).
    pub fn idle_connections(&self) -> usize {
        self.inner.idle.lock().unwrap().values().map(Vec::len).sum()
    }
}

pub struct RequestBuilder {
    client: Client,
    method: Method,
    url: Url,
    headers: HeaderMap,
    error: Option<String>,
}

impl RequestBuilder {
    pub fn header(mut self, name: HeaderName, value: impl ToString) -> Self {
        match HeaderValue::from_str(&value.to_string()) {
            Ok(v) => {
                self.headers.insert(name, v);
            }
            Err(_) => self.error = Some(format!("invalid value for header {name}")),
        }
        self
    }

    pub async fn send(self) -> Result<Response, Error> {
        if let Some(e) = self.error {
            return Err(Error::Builder(e));
        }
        self.client
            .execute(self.method, self.url, self.headers)
            .await
    }
}

// ---------------------------------------------------------------------------------------------
// Sending a request and following redirects
// ---------------------------------------------------------------------------------------------

/// The status line and headers of a response.
struct Head {
    version_11: bool,
    status: StatusCode,
    headers: HeaderMap,
}

fn is_redirect(status: StatusCode) -> bool {
    matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308)
}

impl Client {
    async fn execute(
        &self,
        mut method: Method,
        mut url: Url,
        headers: HeaderMap,
    ) -> Result<Response, Error> {
        let mut hops = 0;
        loop {
            let (head, conn, key) = self.round_trip(&method, &url, &headers).await?;
            let framing = framing_for(&method, &head)?;
            let reusable = head.version_11_keep_alive() && !matches!(framing, Framing::UntilClose);
            let content_length = match framing {
                Framing::Length { total, .. } => Some(total),
                _ => None,
            };
            let body = Body {
                conn: Some(conn),
                framing,
                reusable,
                home: Some((self.inner.clone(), key)),
            };

            if is_redirect(head.status) {
                if let Some(location) = head.headers.get(LOCATION).and_then(|v| v.to_str().ok()) {
                    let next = url
                        .join(location)
                        .map_err(|_| Error::Protocol(format!("bad Location: {location}")))?;
                    hops += 1;
                    if hops > self.inner.max_redirects {
                        return Err(Error::TooManyRedirects);
                    }
                    // read the (usually tiny) body so the connection can be reused
                    body.discard(MAX_REDIRECT_BODY, self.inner.read_timeout)
                        .await;
                    if head.status == StatusCode::SEE_OTHER && method != Method::HEAD {
                        method = Method::GET;
                    }
                    url = next;
                    continue;
                }
            }

            return Ok(Response {
                status: head.status,
                url,
                headers: head.headers,
                content_length,
                body,
                read_timeout: self.inner.read_timeout,
            });
        }
    }

    /// Sends one request and reads the response head. Returns the connection, positioned at
    /// the start of the body.
    async fn round_trip(
        &self,
        method: &Method,
        url: &Url,
        extra: &HeaderMap,
    ) -> Result<(Head, Conn, Key), Error> {
        let key = key_for(url)?;
        let proxy = self.inner.proxies.for_url(url);
        let request = self.build_request(method, url, extra, proxy);

        if let Some(conn) = self.take_idle(&key) {
            match self.exchange(conn, &request).await {
                Ok((head, conn)) => return Ok((head, conn, key)),
                Err(e) if e.looks_stale() => {} // the server closed it while it was idle
                Err(e) => return Err(e),
            }
        }
        let conn = self.connect(url, &key, proxy).await?;
        let (head, conn) = self.exchange(conn, &request).await?;
        Ok((head, conn, key))
    }

    /// The request, exactly as it goes over the wire. `via` is the proxy the request goes
    /// through, if any: a plain `http://` request then names the whole URL (RFC 9112
    /// "absolute-form") and carries the proxy's credentials; an `https://` one is inside a
    /// `CONNECT` tunnel and looks like any other.
    fn build_request(
        &self,
        method: &Method,
        url: &Url,
        extra: &HeaderMap,
        via: Option<&Proxy>,
    ) -> Vec<u8> {
        let through_proxy = via.filter(|_| url.scheme() == "http");
        // `Host` carries the port only when it is not the default of the scheme
        let host_header = host_with_port(url);
        let mut target = String::new();
        if through_proxy.is_some() {
            target.push_str(&format!("http://{host_header}"));
        }
        target.push_str(if url.path().is_empty() {
            "/"
        } else {
            url.path()
        });
        if let Some(q) = url.query() {
            target.push('?');
            target.push_str(q);
        }

        let mut out = format!("{method} {target} HTTP/1.1\r\nHost: {host_header}\r\n");
        if let Some(ua) = &self.inner.user_agent {
            if !extra.contains_key(USER_AGENT) {
                out.push_str(&format!("User-Agent: {ua}\r\n"));
            }
        }
        if !extra.contains_key(ACCEPT) {
            out.push_str("Accept: */*\r\n");
        }
        if let Some(auth) = through_proxy.and_then(|p| p.authorization.as_deref()) {
            out.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
        }
        let mut bytes = out.into_bytes();
        for (name, value) in extra {
            bytes.extend_from_slice(name.as_str().as_bytes());
            bytes.extend_from_slice(b": ");
            bytes.extend_from_slice(value.as_bytes());
            bytes.extend_from_slice(b"\r\n");
        }
        bytes.extend_from_slice(b"\r\n");
        bytes
    }

    async fn exchange(&self, mut conn: Conn, request: &[u8]) -> Result<(Head, Conn), Error> {
        let t = self.inner.read_timeout;
        with_timeout(t, "write", async {
            conn.io.get_mut().write_all(request).await?;
            conn.io.get_mut().flush().await
        })
        .await?;
        let head = read_head(&mut conn, t).await?;
        Ok((head, conn))
    }

    /// Opens a connection to the server, or to the proxy when there is one. For an `https://`
    /// URL through a proxy the proxy is first asked to open a tunnel (`CONNECT`), and the TLS
    /// handshake then happens through it, with the real server.
    async fn connect(&self, url: &Url, key: &Key, via: Option<&Proxy>) -> Result<Conn, Error> {
        let t = self.inner.connect_timeout;
        let (host, port) = match via {
            Some(p) => (p.host.as_str(), p.port),
            None => (key.host.as_str(), key.port),
        };
        let tcp = with_timeout(t, "connect", TcpStream::connect((host, port))).await?;
        let _ = tcp.set_nodelay(true);
        let mut io: Box<dyn Io> = Box::new(tcp);
        if let (Some(proxy), true) = (via, key.tls) {
            io = self.open_tunnel(io, key, proxy).await?;
        }
        let io: Box<dyn Io> = if key.tls {
            let name = match url.host() {
                Some(Host::Domain(d)) => ServerName::try_from(d.to_string())
                    .map_err(|_| Error::Builder(format!("not a valid server name: {d}")))?,
                Some(Host::Ipv4(a)) => ServerName::IpAddress(IpAddr::V4(a).into()),
                Some(Host::Ipv6(a)) => ServerName::IpAddress(IpAddr::V6(a).into()),
                None => return Err(Error::Builder("URL has no host".into())),
            };
            let tls = with_timeout(t, "TLS handshake", async {
                self.inner.tls.connect(name, io).await.map_err(Error::Tls)
            })
            .await?;
            Box::new(tls)
        } else {
            io
        };
        Ok(Conn {
            io: BufReader::with_capacity(32 * 1024, io),
            idle_since: Instant::now(),
        })
    }

    /// `CONNECT host:port`: asks the proxy for a raw tunnel to the server. After a `2xx` the
    /// connection carries whatever we send, untouched, to the server.
    async fn open_tunnel(
        &self,
        io: Box<dyn Io>,
        key: &Key,
        proxy: &Proxy,
    ) -> Result<Box<dyn Io>, Error> {
        let authority = if key.host.contains(':') {
            format!("[{}]:{}", key.host, key.port) // an IPv6 address
        } else {
            format!("{}:{}", key.host, key.port)
        };
        let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
        if let Some(ua) = &self.inner.user_agent {
            request.push_str(&format!("User-Agent: {ua}\r\n"));
        }
        if let Some(auth) = &proxy.authorization {
            request.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
        }
        request.push_str("\r\n");

        let mut conn = Conn {
            io: BufReader::with_capacity(4 * 1024, io),
            idle_since: Instant::now(),
        };
        let t = self.inner.connect_timeout;
        with_timeout(t, "proxy tunnel", async {
            conn.io.get_mut().write_all(request.as_bytes()).await?;
            conn.io.get_mut().flush().await
        })
        .await?;
        let head = read_head(&mut conn, t).await?;
        if !head.status.is_success() {
            let hint = if head.status == StatusCode::PROXY_AUTHENTICATION_REQUIRED {
                " (the proxy wants credentials: use http://user:password@host:port)"
            } else {
                ""
            };
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                format!(
                    "the proxy {}:{} refused the tunnel to {authority}: {}{hint}",
                    proxy.host, proxy.port, head.status
                ),
            )));
        }
        // nothing may follow the 2xx before the TLS handshake starts; bytes that did would
        // be lost when the buffer is dropped
        if !conn.io.buffer().is_empty() {
            return Err(Error::Protocol(
                "the proxy sent data after the tunnel was opened".into(),
            ));
        }
        Ok(conn.io.into_inner())
    }

    fn take_idle(&self, key: &Key) -> Option<Conn> {
        let mut idle = self.inner.idle.lock().unwrap();
        let list = idle.get_mut(key)?;
        while let Some(conn) = list.pop() {
            if conn.idle_since.elapsed() < MAX_IDLE_AGE {
                return Some(conn);
            }
        }
        None
    }
}

/// `host` or `host:port`, the port only when the URL names one (the `Host` header form).
fn host_with_port(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_string(),
    }
}

fn key_for(url: &Url) -> Result<Key, Error> {
    let tls = match url.scheme() {
        "http" => false,
        "https" => true,
        other => return Err(Error::Builder(format!("unsupported scheme: {other}"))),
    };
    let host = match url.host() {
        Some(Host::Domain(d)) => d.to_string(),
        Some(Host::Ipv4(a)) => a.to_string(),
        Some(Host::Ipv6(a)) => a.to_string(), // without the brackets
        None => return Err(Error::Builder("URL has no host".into())),
    };
    let port = url
        .port_or_known_default()
        .ok_or_else(|| Error::Builder("URL has no port".into()))?;
    Ok(Key { tls, host, port })
}

async fn with_timeout<T, E: Into<Error>>(
    limit: Duration,
    what: &'static str,
    fut: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, Error> {
    match tokio::time::timeout(limit, fut).await {
        Ok(r) => r.map_err(Into::into),
        Err(_) => Err(Error::Timeout(what)),
    }
}

// ---------------------------------------------------------------------------------------------
// Parsing the response head
// ---------------------------------------------------------------------------------------------

/// Reads one line (up to and including `\n`) into `buf`. Returns the line without the
/// line ending, or `None` if the connection was closed before any byte arrived.
async fn read_line(conn: &mut Conn, limit: Duration, buf: &mut Vec<u8>) -> Result<bool, Error> {
    buf.clear();
    let n = with_timeout(
        limit,
        "read",
        (&mut conn.io).take(MAX_LINE).read_until(b'\n', buf),
    )
    .await?;
    if n == 0 {
        return Ok(false);
    }
    if buf.last() != Some(&b'\n') {
        return Err(if n as u64 >= MAX_LINE {
            Error::Protocol("line too long".into())
        } else {
            Error::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed in the middle of a line",
            ))
        });
    }
    buf.pop();
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    Ok(true)
}

async fn read_head(conn: &mut Conn, limit: Duration) -> Result<Head, Error> {
    let mut line = Vec::new();
    loop {
        // status line
        if !read_line(conn, limit, &mut line).await? {
            return Err(Error::Closed);
        }
        let text = std::str::from_utf8(&line)
            .map_err(|_| Error::Protocol("status line is not text".into()))?;
        let mut parts = text.splitn(3, ' ');
        let version = parts.next().unwrap_or_default();
        let version_11 = match version {
            "HTTP/1.1" => true,
            "HTTP/1.0" => false,
            _ => return Err(Error::Protocol(format!("unexpected status line: {text:?}"))),
        };
        let code = parts
            .next()
            .and_then(|c| c.parse::<u16>().ok())
            .and_then(|c| StatusCode::from_u16(c).ok())
            .ok_or_else(|| Error::Protocol(format!("bad status code in {text:?}")))?;

        // header lines, up to the empty line
        let mut headers = HeaderMap::new();
        for count in 0.. {
            if !read_line(conn, limit, &mut line).await? {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed inside the response headers",
                )));
            }
            if line.is_empty() {
                break;
            }
            if count >= MAX_HEADERS {
                return Err(Error::Protocol("too many headers".into()));
            }
            let colon = line
                .iter()
                .position(|&b| b == b':')
                .ok_or_else(|| Error::Protocol("header line without a colon".into()))?;
            let name = HeaderName::from_bytes(&line[..colon])
                .map_err(|_| Error::Protocol("bad header name".into()))?;
            let value = HeaderValue::from_bytes(line[colon + 1..].trim_ascii())
                .map_err(|_| Error::Protocol("bad header value".into()))?;
            headers.append(name, value);
        }

        // "100 Continue" and friends are not the answer yet; the next head is
        if code.is_informational() && code != StatusCode::SWITCHING_PROTOCOLS {
            continue;
        }
        return Ok(Head {
            version_11,
            status: code,
            headers,
        });
    }
}

impl Head {
    /// Can the connection carry another request after this response?
    fn version_11_keep_alive(&self) -> bool {
        let mut close = false;
        let mut keep_alive = false;
        for v in self.headers.get_all(CONNECTION) {
            for token in v.to_str().unwrap_or_default().split(',') {
                match token.trim().to_ascii_lowercase().as_str() {
                    "close" => close = true,
                    "keep-alive" => keep_alive = true,
                    _ => {}
                }
            }
        }
        if self.version_11 {
            !close
        } else {
            keep_alive && !close
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The body
// ---------------------------------------------------------------------------------------------

/// How the end of the body is found (RFC 9112 section 6.3).
enum Framing {
    /// HEAD, 1xx, 204 and 304 responses have no body.
    Empty,
    Length {
        left: u64,
        total: u64,
    },
    Chunked(ChunkState),
    /// No length and not chunked: the body ends when the server closes the connection.
    UntilClose,
}

enum ChunkState {
    /// Next comes a chunk-size line.
    Size,
    /// This many bytes of the current chunk are still to come.
    Data(u64),
    /// The CRLF that follows the chunk data.
    DataEnd,
}

fn framing_for(method: &Method, head: &Head) -> Result<Framing, Error> {
    let status = head.status;
    if *method == Method::HEAD
        || status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
    {
        return Ok(Framing::Empty);
    }

    // Transfer-Encoding wins over Content-Length
    let codings: Vec<String> = head
        .headers
        .get_all(TRANSFER_ENCODING)
        .iter()
        .flat_map(|v| v.to_str().unwrap_or_default().split(','))
        .map(|c| c.trim().to_ascii_lowercase())
        .filter(|c| !c.is_empty() && c != "identity")
        .collect();
    if !codings.is_empty() {
        return if codings.last().map(String::as_str) == Some("chunked") && codings.len() == 1 {
            Ok(Framing::Chunked(ChunkState::Size))
        } else {
            Err(Error::Protocol(format!(
                "unsupported Transfer-Encoding: {}",
                codings.join(", ")
            )))
        };
    }

    let mut length: Option<u64> = None;
    for v in head.headers.get_all(CONTENT_LENGTH) {
        for part in v.to_str().unwrap_or_default().split(',') {
            let part = part.trim();
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(Error::Protocol(format!("bad Content-Length: {part:?}")));
            }
            let n: u64 = part
                .parse()
                .map_err(|_| Error::Protocol(format!("bad Content-Length: {part:?}")))?;
            if length.is_some_and(|old| old != n) {
                return Err(Error::Protocol("conflicting Content-Length values".into()));
            }
            length = Some(n);
        }
    }
    Ok(match length {
        Some(total) => Framing::Length { left: total, total },
        None => Framing::UntilClose,
    })
}

/// The body of a response. Reading it to the end hands the connection back to the pool.
pub struct Body {
    conn: Option<Conn>,
    framing: Framing,
    reusable: bool,
    home: Option<(Arc<Inner>, Key)>,
}

impl Body {
    /// The next piece of the body; `None` at the end. After an error, always `None`.
    pub async fn next(&mut self, limit: Duration) -> Option<Result<Bytes, Error>> {
        match self.next_inner(limit).await {
            Ok(piece) => piece.map(Ok),
            Err(e) => {
                // the connection is in an unknown state: never reuse it
                self.conn = None;
                self.framing = Framing::Empty;
                Some(Err(e))
            }
        }
    }

    async fn next_inner(&mut self, limit: Duration) -> Result<Option<Bytes>, Error> {
        loop {
            match &mut self.framing {
                Framing::Empty => {
                    self.finish();
                    return Ok(None);
                }
                Framing::Length { left, total } => {
                    if *left == 0 {
                        self.finish();
                        return Ok(None);
                    }
                    let want = (*left).min(READ_CHUNK as u64) as usize;
                    let (left, total) = (*left, *total);
                    let conn = self.conn.as_mut().expect("open connection");
                    let piece = read_piece(conn, want, limit).await?.ok_or_else(|| {
                        Error::Io(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            format!("body ended early: got {} of {total} bytes", total - left),
                        ))
                    })?;
                    let now_left = left - piece.len() as u64;
                    self.framing = Framing::Length {
                        left: now_left,
                        total,
                    };
                    if now_left == 0 {
                        // the connection can be reused right away
                        self.finish();
                    }
                    return Ok(Some(piece));
                }
                Framing::UntilClose => {
                    let conn = self.conn.as_mut().expect("open connection");
                    return match read_piece(conn, READ_CHUNK, limit).await? {
                        Some(piece) => Ok(Some(piece)),
                        None => {
                            self.conn = None;
                            self.framing = Framing::Empty;
                            Ok(None)
                        }
                    };
                }
                Framing::Chunked(state) => {
                    let conn = self.conn.as_mut().expect("open connection");
                    match state {
                        ChunkState::Size => {
                            let size = read_chunk_size(conn, limit).await?;
                            if size == 0 {
                                read_trailers(conn, limit).await?;
                                self.framing = Framing::Empty;
                                self.finish();
                                return Ok(None);
                            }
                            *state = ChunkState::Data(size);
                        }
                        ChunkState::Data(left) => {
                            let want = (*left).min(READ_CHUNK as u64) as usize;
                            let piece = read_piece(conn, want, limit).await?.ok_or_else(|| {
                                Error::Io(io::Error::new(
                                    io::ErrorKind::UnexpectedEof,
                                    "chunked body ended early",
                                ))
                            })?;
                            *left -= piece.len() as u64;
                            if *left == 0 {
                                *state = ChunkState::DataEnd;
                            }
                            return Ok(Some(piece));
                        }
                        ChunkState::DataEnd => {
                            let mut line = Vec::new();
                            if !read_line(conn, limit, &mut line).await? || !line.is_empty() {
                                return Err(Error::Protocol(
                                    "chunk data not followed by a line break".into(),
                                ));
                            }
                            *state = ChunkState::Size;
                        }
                    }
                }
            }
        }
    }

    /// The body is complete: if the server allows it, the connection goes back to the pool.
    fn finish(&mut self) {
        let Some(mut conn) = self.conn.take() else {
            return;
        };
        if !self.reusable {
            return;
        }
        if let Some((inner, key)) = self.home.take() {
            conn.idle_since = Instant::now();
            let mut idle = inner.idle.lock().unwrap();
            let list = idle.entry(key).or_default();
            if list.len() < MAX_IDLE_PER_HOST {
                list.push(conn);
            }
        }
    }

    /// Reads and throws away the rest of the body (up to `max` bytes) so the connection
    /// can be reused; gives up quietly otherwise.
    async fn discard(mut self, max: u64, limit: Duration) {
        let mut seen = 0u64;
        while let Some(piece) = self.next(limit).await {
            match piece {
                Ok(p) => {
                    seen += p.len() as u64;
                    if seen > max {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    }
}

/// Reads up to `want` bytes. `None` means the connection was closed.
async fn read_piece(conn: &mut Conn, want: usize, limit: Duration) -> Result<Option<Bytes>, Error> {
    let mut buf = vec![0u8; want];
    let n = with_timeout(limit, "read", conn.io.read(&mut buf)).await?;
    if n == 0 {
        return Ok(None);
    }
    buf.truncate(n);
    Ok(Some(Bytes::from(buf)))
}

async fn read_chunk_size(conn: &mut Conn, limit: Duration) -> Result<u64, Error> {
    let mut line = Vec::new();
    if !read_line(conn, limit, &mut line).await? {
        return Err(Error::Io(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "chunked body ended early",
        )));
    }
    // "1a2b" or "1a2b;name=value" (extensions are ignored)
    let text =
        std::str::from_utf8(&line).map_err(|_| Error::Protocol("chunk size is not text".into()))?;
    let digits = text.split(';').next().unwrap_or_default().trim();
    if digits.is_empty() || digits.len() > 16 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Protocol(format!("bad chunk size: {text:?}")));
    }
    u64::from_str_radix(digits, 16)
        .map_err(|_| Error::Protocol(format!("bad chunk size: {text:?}")))
}

/// After the last chunk: optional trailer headers, then an empty line.
async fn read_trailers(conn: &mut Conn, limit: Duration) -> Result<(), Error> {
    let mut line = Vec::new();
    for _ in 0..=MAX_HEADERS {
        if !read_line(conn, limit, &mut line).await? {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "chunked body ended early",
            )));
        }
        if line.is_empty() {
            return Ok(());
        }
    }
    Err(Error::Protocol("too many trailer lines".into()))
}

// ---------------------------------------------------------------------------------------------
// Response
// ---------------------------------------------------------------------------------------------

pub struct Response {
    status: StatusCode,
    url: Url,
    headers: HeaderMap,
    content_length: Option<u64>,
    body: Body,
    read_timeout: Duration,
}

impl Response {
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// The URL that finally answered (after redirects).
    pub fn url(&self) -> &Url {
        &self.url
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// The number of body bytes announced by `Content-Length`; `None` for chunked bodies,
    /// for bodies that end with the connection, and for responses without a body.
    pub fn content_length(&self) -> Option<u64> {
        self.content_length
    }

    pub fn bytes_stream(self) -> BoxStream<'static, Result<Bytes, Error>> {
        let limit = self.read_timeout;
        futures_util::stream::unfold(self.body, move |mut body| async move {
            body.next(limit).await.map(|piece| (piece, body))
        })
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(version_11: bool, connection: Option<&str>) -> Head {
        let mut headers = HeaderMap::new();
        if let Some(c) = connection {
            headers.insert(CONNECTION, HeaderValue::from_str(c).unwrap());
        }
        Head {
            version_11,
            status: StatusCode::OK,
            headers,
        }
    }

    fn with(name: HeaderName, value: &str, status: u16) -> Head {
        let mut headers = HeaderMap::new();
        headers.insert(name, HeaderValue::from_str(value).unwrap());
        Head {
            version_11: true,
            status: StatusCode::from_u16(status).unwrap(),
            headers,
        }
    }

    #[test]
    fn keep_alive_rules() {
        assert!(head(true, None).version_11_keep_alive());
        assert!(!head(true, Some("close")).version_11_keep_alive());
        assert!(!head(true, Some("Keep-Alive, Close")).version_11_keep_alive());
        // HTTP/1.0 closes unless it says otherwise
        assert!(!head(false, None).version_11_keep_alive());
        assert!(head(false, Some("keep-alive")).version_11_keep_alive());
    }

    #[test]
    fn framing_follows_rfc_9112() {
        let get = Method::GET;
        // no body at all
        assert!(matches!(
            framing_for(&Method::HEAD, &with(CONTENT_LENGTH, "10", 200)),
            Ok(Framing::Empty)
        ));
        assert!(matches!(
            framing_for(&get, &with(CONTENT_LENGTH, "10", 304)),
            Ok(Framing::Empty)
        ));
        assert!(matches!(
            framing_for(&get, &with(CONTENT_LENGTH, "10", 204)),
            Ok(Framing::Empty)
        ));
        // length
        assert!(matches!(
            framing_for(&get, &with(CONTENT_LENGTH, "10", 200)),
            Ok(Framing::Length {
                left: 10,
                total: 10
            })
        ));
        assert!(matches!(
            framing_for(&get, &with(CONTENT_LENGTH, "7, 7", 200)),
            Ok(Framing::Length { left: 7, .. })
        ));
        assert!(framing_for(&get, &with(CONTENT_LENGTH, "7, 8", 200)).is_err());
        assert!(framing_for(&get, &with(CONTENT_LENGTH, "-1", 200)).is_err());
        assert!(framing_for(&get, &with(CONTENT_LENGTH, "+5", 200)).is_err());
        // chunked wins over Content-Length
        let mut h = with(TRANSFER_ENCODING, "chunked", 200);
        h.headers
            .insert(CONTENT_LENGTH, HeaderValue::from_static("5"));
        assert!(matches!(
            framing_for(&get, &h),
            Ok(Framing::Chunked(ChunkState::Size))
        ));
        // compression is not something we undo
        assert!(framing_for(&get, &with(TRANSFER_ENCODING, "gzip, chunked", 200)).is_err());
        // nothing says where the body ends
        assert!(matches!(
            framing_for(&get, &head(true, None)),
            Ok(Framing::UntilClose)
        ));
    }

    #[test]
    fn request_is_written_by_hand() {
        let client = Client::builder().user_agent("test/1").build().unwrap();
        let url = Url::parse("http://example.com:8080/a/b?x=1&y=2").unwrap();
        let mut extra = HeaderMap::new();
        extra.insert(
            HeaderName::from_static("range"),
            HeaderValue::from_static("bytes=5-"),
        );
        let text =
            String::from_utf8(client.build_request(&Method::GET, &url, &extra, None)).unwrap();
        assert_eq!(
            text,
            "GET /a/b?x=1&y=2 HTTP/1.1\r\nHost: example.com:8080\r\nUser-Agent: test/1\r\nAccept: */*\r\nrange: bytes=5-\r\n\r\n"
        );

        // default port: no port in Host; empty path becomes "/"
        let url = Url::parse("https://example.com").unwrap();
        let text =
            String::from_utf8(client.build_request(&Method::HEAD, &url, &HeaderMap::new(), None))
                .unwrap();
        assert!(
            text.starts_with("HEAD / HTTP/1.1\r\nHost: example.com\r\n"),
            "{text}"
        );
    }

    #[test]
    fn a_request_through_a_proxy_names_the_whole_url_and_carries_the_login() {
        let client = Client::builder().user_agent("test/1").build().unwrap();
        let proxy = Proxy::parse("http://Aladdin:open%20sesame@proxy:3128").unwrap();
        let url = Url::parse("http://example.com:8080/a/b?x=1#frag").unwrap();
        let text = String::from_utf8(client.build_request(
            &Method::GET,
            &url,
            &HeaderMap::new(),
            Some(&proxy),
        ))
        .unwrap();
        assert_eq!(
            text,
            "GET http://example.com:8080/a/b?x=1 HTTP/1.1\r\nHost: example.com:8080\r\nUser-Agent: test/1\r\nAccept: */*\r\nProxy-Authorization: Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==\r\n\r\n"
        );
        // an empty path still has a target, and an https request inside a tunnel is ordinary
        let root = Url::parse("http://example.com").unwrap();
        let text = String::from_utf8(client.build_request(
            &Method::GET,
            &root,
            &HeaderMap::new(),
            Some(&proxy),
        ))
        .unwrap();
        assert!(
            text.starts_with("GET http://example.com/ HTTP/1.1\r\n"),
            "{text}"
        );
        let secure = Url::parse("https://example.com/p").unwrap();
        let text = String::from_utf8(client.build_request(
            &Method::GET,
            &secure,
            &HeaderMap::new(),
            Some(&proxy),
        ))
        .unwrap();
        assert!(text.starts_with("GET /p HTTP/1.1\r\n"), "{text}");
        assert!(!text.contains("Proxy-Authorization"), "{text}");
    }

    #[test]
    fn pool_key_uses_the_scheme_default_port() {
        let k = key_for(&Url::parse("https://example.com/x").unwrap()).unwrap();
        assert!(k.tls && k.port == 443 && k.host == "example.com");
        let k = key_for(&Url::parse("http://[::1]:8080/").unwrap()).unwrap();
        assert!(!k.tls && k.port == 8080 && k.host == "::1");
        assert!(key_for(&Url::parse("ftp://example.com/").unwrap()).is_err());
    }
}
