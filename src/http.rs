//! One HTTP client type, two engines.
//!
//! The rest of the program (`download`, `segmented`, `robots`, `crawler`) talks only to the
//! types in this module. Underneath, a [`Client`] is either
//!
//!   * [`Engine::Reqwest`] -- the `reqwest` library (hyper), or
//!   * [`Engine::Native`]  -- our own HTTP/1.1 implementation in [`native`].
//!
//! Both must behave the same for everything the downloader relies on; the integration tests
//! run against either one (`MYDOWNLOADER_ENGINE=native cargo test`).

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures_util::stream::BoxStream;
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderName};
use reqwest::StatusCode;
use url::Url;

use crate::native;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Engine {
    #[default]
    Reqwest,
    Native,
}

impl FromStr for Engine {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "reqwest" => Ok(Engine::Reqwest),
            "native" => Ok(Engine::Native),
            other => Err(format!("unknown engine {other:?} (use reqwest or native)")),
        }
    }
}

impl fmt::Display for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Engine::Reqwest => "reqwest",
            Engine::Native => "native",
        })
    }
}

/// Anything that went wrong while sending a request or reading a body.
#[derive(Debug)]
pub struct Error {
    builder: bool,
    inner: Box<dyn std::error::Error + Send + Sync>,
}

impl Error {
    /// The request itself was invalid (nothing was sent).
    pub fn is_builder(&self) -> bool {
        self.builder
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.inner, f)
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        // `inner` is shown by Display already; continue with *its* causes
        self.inner.source()
    }
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        Error {
            builder: e.is_builder(),
            inner: Box::new(e),
        }
    }
}

impl From<native::Error> for Error {
    fn from(e: native::Error) -> Self {
        Error {
            builder: e.is_builder(),
            inner: Box::new(e),
        }
    }
}

/// What the native engine and its `reqwest` safety net share.
#[derive(Default)]
pub struct Shared {
    /// Sites (host:port) the native client could not handle: `reqwest` serves them from now on.
    fallback_hosts: Mutex<HashSet<String>>,
    /// Messages for the user, not yet shown.
    notes: Mutex<Vec<String>>,
    /// The environment variable that configures a proxy, if one is set. The native client
    /// cannot talk to a proxy, so `reqwest` (which can, and honors `NO_PROXY`) serves everything.
    proxy_var: Option<String>,
}

impl Shared {
    fn uses_fallback(&self, site: &str) -> bool {
        self.proxy_var.is_some() || self.fallback_hosts.lock().unwrap().contains(site)
    }

    /// Remembers that `site` goes to `reqwest` from now on. The user is told once per site.
    fn fall_back(&self, site: &str, reason: &str) {
        if self.fallback_hosts.lock().unwrap().insert(site.to_string()) {
            self.notes.lock().unwrap().push(format!(
                "the built-in HTTP client could not handle {site} ({reason}); \
                 using reqwest for this site from now on"
            ));
        }
    }
}

/// The proxy variables `reqwest` honors, in the order we look at them.
const PROXY_VARS: [&str; 6] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
];

/// The first proxy variable that is set to something, in the real environment.
fn proxy_var_in_use() -> Option<String> {
    first_proxy_var(|name| std::env::var(name).ok())
}

fn first_proxy_var(get: impl Fn(&str) -> Option<String>) -> Option<String> {
    PROXY_VARS
        .into_iter()
        .find(|name| get(name).is_some_and(|value| !value.trim().is_empty()))
        .map(str::to_string)
}

/// `host:port` of a URL, the unit the fallback works on.
fn site_of(url: &Url) -> String {
    format!(
        "{}:{}",
        url.host_str().unwrap_or_default(),
        url.port_or_known_default().unwrap_or(0)
    )
}

/// The native client, with `reqwest` behind it for what it cannot do.
#[derive(Clone)]
pub struct NativeWithFallback {
    native: native::Client,
    fallback: reqwest::Client,
    shared: Arc<Shared>,
}

#[derive(Clone)]
pub enum Client {
    Reqwest(reqwest::Client),
    /// Our own client. If a server answers in a way it rejects (a protocol error or a TLS
    /// failure, not a network failure), the request is repeated with `reqwest`, the site is
    /// remembered, and the user gets a notice (see [`Client::take_notices`]).
    Native(NativeWithFallback),
}

impl Default for Client {
    /// A reqwest client with default settings (handy in tests).
    fn default() -> Self {
        Client::Reqwest(reqwest::Client::new())
    }
}

impl Client {
    pub fn new(
        engine: Engine,
        user_agent: &str,
        connect_timeout: Duration,
    ) -> anyhow::Result<Self> {
        Self::with_proxy_var(engine, user_agent, connect_timeout, proxy_var_in_use())
    }

    /// Like [`Client::new`], but says which proxy variable is set instead of looking at the
    /// environment (`None`: no proxy). With the native engine, a proxy means that `reqwest`
    /// does all the work and the user gets a notice.
    pub fn with_proxy_var(
        engine: Engine,
        user_agent: &str,
        connect_timeout: Duration,
        proxy_var: Option<String>,
    ) -> anyhow::Result<Self> {
        let reqwest = reqwest::Client::builder()
            .user_agent(user_agent)
            .connect_timeout(connect_timeout)
            .build()?;
        Ok(match engine {
            Engine::Reqwest => Client::Reqwest(reqwest),
            Engine::Native => Client::Native(NativeWithFallback {
                native: native::Client::builder()
                    .user_agent(user_agent)
                    .connect_timeout(connect_timeout)
                    .build()?,
                fallback: reqwest,
                shared: Arc::new(Shared {
                    proxy_var,
                    ..Shared::default()
                }),
            }),
        })
    }

    pub fn engine(&self) -> Engine {
        match self {
            Client::Reqwest(_) => Engine::Reqwest,
            Client::Native(_) => Engine::Native,
        }
    }

    /// Messages the user should see (for example "switched to reqwest for this site"),
    /// oldest first. Each message is returned once.
    pub fn take_notices(&self) -> Vec<String> {
        match self {
            Client::Reqwest(_) => Vec::new(),
            Client::Native(n) => std::mem::take(&mut *n.shared.notes.lock().unwrap()),
        }
    }

    /// A message to show once, right after the client was made, if the native engine was
    /// asked for but a proxy is configured (so `reqwest` does all the work).
    pub fn proxy_notice(&self) -> Option<String> {
        match self {
            Client::Reqwest(_) => None,
            Client::Native(n) => n.shared.proxy_var.as_ref().map(|name| {
                format!(
                    "{name} is set and the built-in HTTP client does not support proxies; \
                     using reqwest for every request"
                )
            }),
        }
    }

    /// Sites (`host:port`) that `reqwest` serves because the native client could not.
    pub fn fallback_sites(&self) -> Vec<String> {
        match self {
            Client::Reqwest(_) => Vec::new(),
            Client::Native(n) => {
                let mut sites: Vec<_> = n
                    .shared
                    .fallback_hosts
                    .lock()
                    .unwrap()
                    .iter()
                    .cloned()
                    .collect();
                sites.sort();
                sites
            }
        }
    }

    pub fn get(&self, url: Url) -> RequestBuilder {
        self.request(url, |c, u| c.get(u), |c, u| c.get(u))
    }

    pub fn head(&self, url: Url) -> RequestBuilder {
        self.request(url, |c, u| c.head(u), |c, u| c.head(u))
    }

    fn request(
        &self,
        url: Url,
        native: impl Fn(&native::Client, Url) -> native::RequestBuilder,
        reqwest: impl Fn(&reqwest::Client, Url) -> reqwest::RequestBuilder,
    ) -> RequestBuilder {
        match self {
            Client::Reqwest(c) => RequestBuilder::Reqwest(Box::new(reqwest(c, url))),
            Client::Native(n) => {
                let site = site_of(&url);
                if n.shared.uses_fallback(&site) {
                    return RequestBuilder::Reqwest(Box::new(reqwest(&n.fallback, url)));
                }
                RequestBuilder::Native(Box::new(NativeRequest {
                    native: native(&n.native, url.clone()),
                    fallback: reqwest(&n.fallback, url),
                    shared: n.shared.clone(),
                    site,
                }))
            }
        }
    }
}

pub struct NativeRequest {
    native: native::RequestBuilder,
    fallback: reqwest::RequestBuilder,
    shared: Arc<Shared>,
    site: String,
}

pub enum RequestBuilder {
    Reqwest(Box<reqwest::RequestBuilder>),
    Native(Box<NativeRequest>),
}

impl RequestBuilder {
    pub fn header(self, name: HeaderName, value: impl ToString) -> Self {
        let value = value.to_string();
        match self {
            RequestBuilder::Reqwest(b) => RequestBuilder::Reqwest(Box::new(b.header(name, value))),
            RequestBuilder::Native(r) => {
                let NativeRequest {
                    native,
                    fallback,
                    shared,
                    site,
                } = *r;
                RequestBuilder::Native(Box::new(NativeRequest {
                    native: native.header(name.clone(), &value),
                    fallback: fallback.header(name, value),
                    shared,
                    site,
                }))
            }
        }
    }

    pub async fn send(self) -> Result<Response, Error> {
        match self {
            RequestBuilder::Reqwest(b) => Ok(Response::Reqwest(b.send().await?)),
            RequestBuilder::Native(r) => match r.native.send().await {
                Ok(resp) => Ok(Response::Native(Box::new(resp), r.shared)),
                Err(e) if e.fallback_worthy() => {
                    // not a network problem: another client may still understand this server
                    r.shared.fall_back(&r.site, &e.to_string());
                    Ok(Response::Reqwest(r.fallback.send().await?))
                }
                Err(e) => Err(e.into()),
            },
        }
    }
}

pub enum Response {
    Reqwest(reqwest::Response),
    Native(Box<native::Response>, Arc<Shared>),
}

impl Response {
    pub fn status(&self) -> StatusCode {
        match self {
            Response::Reqwest(r) => r.status(),
            Response::Native(r, _) => r.status(),
        }
    }

    pub fn url(&self) -> &Url {
        match self {
            Response::Reqwest(r) => r.url(),
            Response::Native(r, _) => r.url(),
        }
    }

    pub fn headers(&self) -> &HeaderMap {
        match self {
            Response::Reqwest(r) => r.headers(),
            Response::Native(r, _) => r.headers(),
        }
    }

    pub fn content_length(&self) -> Option<u64> {
        match self {
            Response::Reqwest(r) => r.content_length(),
            Response::Native(r, _) => r.content_length(),
        }
    }

    /// The whole body as text (invalid UTF-8 is replaced); for small things such as
    /// `robots.txt`. Reads at most 4 MiB.
    pub async fn text(self) -> Result<String, Error> {
        const LIMIT: usize = 4 << 20;
        let mut stream = self.bytes_stream();
        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            body.extend_from_slice(&chunk?);
            if body.len() >= LIMIT {
                body.truncate(LIMIT);
                break;
            }
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    }

    pub fn bytes_stream(self) -> BoxStream<'static, Result<Bytes, Error>> {
        match self {
            Response::Reqwest(r) => r.bytes_stream().map(|c| c.map_err(Error::from)).boxed(),
            Response::Native(r, shared) => {
                let site = site_of(r.url());
                r.bytes_stream()
                    .map(move |chunk| {
                        chunk.map_err(|e| {
                            // The server sent a body this client rejects. This download is
                            // lost (it is retried), but the next request to the site goes to
                            // reqwest.
                            if e.fallback_worthy() {
                                shared.fall_back(&site, &e.to_string());
                            }
                            Error::from(e)
                        })
                    })
                    .boxed()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_proxy_variable_with_a_value_is_found() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert_eq!(first_proxy_var(env(&[])), None);
        assert_eq!(first_proxy_var(env(&[("HTTPS_PROXY", "")])), None); // set but empty
        assert_eq!(first_proxy_var(env(&[("HTTPS_PROXY", "  ")])), None);
        assert_eq!(
            first_proxy_var(env(&[("http_proxy", "http://p:3128")])).as_deref(),
            Some("http_proxy")
        );
        assert_eq!(
            first_proxy_var(env(&[
                ("ALL_PROXY", "socks5://p"),
                ("HTTPS_PROXY", "http://p")
            ]))
            .as_deref(),
            Some("HTTPS_PROXY")
        );
        // NO_PROXY alone is not a proxy
        assert_eq!(first_proxy_var(env(&[("NO_PROXY", "localhost")])), None);
    }

    #[test]
    fn engine_names_round_trip() {
        assert_eq!("native".parse::<Engine>().unwrap(), Engine::Native);
        assert_eq!("Reqwest".parse::<Engine>().unwrap(), Engine::Reqwest);
        assert!("hyper".parse::<Engine>().is_err());
        assert_eq!(Engine::Native.to_string(), "native");
    }
}
