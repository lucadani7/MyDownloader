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

use std::fmt;
use std::str::FromStr;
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

#[derive(Clone)]
pub enum Client {
    Reqwest(reqwest::Client),
    Native(native::Client),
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
        Ok(match engine {
            Engine::Reqwest => Client::Reqwest(
                reqwest::Client::builder()
                    .user_agent(user_agent)
                    .connect_timeout(connect_timeout)
                    .build()?,
            ),
            Engine::Native => Client::Native(
                native::Client::builder()
                    .user_agent(user_agent)
                    .connect_timeout(connect_timeout)
                    .build()?,
            ),
        })
    }

    pub fn engine(&self) -> Engine {
        match self {
            Client::Reqwest(_) => Engine::Reqwest,
            Client::Native(_) => Engine::Native,
        }
    }

    pub fn get(&self, url: Url) -> RequestBuilder {
        match self {
            Client::Reqwest(c) => RequestBuilder::Reqwest(c.get(url)),
            Client::Native(c) => RequestBuilder::Native(c.get(url)),
        }
    }

    pub fn head(&self, url: Url) -> RequestBuilder {
        match self {
            Client::Reqwest(c) => RequestBuilder::Reqwest(c.head(url)),
            Client::Native(c) => RequestBuilder::Native(c.head(url)),
        }
    }
}

pub enum RequestBuilder {
    Reqwest(reqwest::RequestBuilder),
    Native(native::RequestBuilder),
}

impl RequestBuilder {
    pub fn header(self, name: HeaderName, value: impl ToString) -> Self {
        match self {
            RequestBuilder::Reqwest(b) => {
                RequestBuilder::Reqwest(b.header(name, value.to_string()))
            }
            RequestBuilder::Native(b) => RequestBuilder::Native(b.header(name, value)),
        }
    }

    pub async fn send(self) -> Result<Response, Error> {
        Ok(match self {
            RequestBuilder::Reqwest(b) => Response::Reqwest(b.send().await?),
            RequestBuilder::Native(b) => Response::Native(Box::new(b.send().await?)),
        })
    }
}

pub enum Response {
    Reqwest(reqwest::Response),
    Native(Box<native::Response>),
}

impl Response {
    pub fn status(&self) -> StatusCode {
        match self {
            Response::Reqwest(r) => r.status(),
            Response::Native(r) => r.status(),
        }
    }

    pub fn url(&self) -> &Url {
        match self {
            Response::Reqwest(r) => r.url(),
            Response::Native(r) => r.url(),
        }
    }

    pub fn headers(&self) -> &HeaderMap {
        match self {
            Response::Reqwest(r) => r.headers(),
            Response::Native(r) => r.headers(),
        }
    }

    pub fn content_length(&self) -> Option<u64> {
        match self {
            Response::Reqwest(r) => r.content_length(),
            Response::Native(r) => r.content_length(),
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
            Response::Native(r) => r.bytes_stream().map(|c| c.map_err(Error::from)).boxed(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_names_round_trip() {
        assert_eq!("native".parse::<Engine>().unwrap(), Engine::Native);
        assert_eq!("Reqwest".parse::<Engine>().unwrap(), Engine::Reqwest);
        assert!("hyper".parse::<Engine>().is_err());
        assert_eq!(Engine::Native.to_string(), "native");
    }
}
