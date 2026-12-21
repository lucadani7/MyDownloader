//! Which proxy a request goes through, from the usual environment variables.
//!
//! `HTTPS_PROXY` is used for `https://` URLs and `HTTP_PROXY` for `http://` ones; `ALL_PROXY`
//! is the fallback for both (each name also in lowercase). `NO_PROXY` lists hosts that are
//! reached directly: `*` for everything, `example.com` (which also covers `www.example.com`),
//! `.example.com`, an address, or a network such as `10.0.0.0/8`.
//!
//! Only plain `http://` proxies are supported (that is what `CONNECT` tunnels and absolute-form
//! requests need). `https://` and `socks5://` proxies are reported as unsupported, so the
//! caller can leave the work to another HTTP client.

use crate::checksums::percent_decode;
use std::net::IpAddr;
use url::{Host, Url};

/// One proxy server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proxy {
    pub host: String,
    pub port: u16,
    /// The value of `Proxy-Authorization`, when the proxy URL carries `user:password@`.
    pub authorization: Option<String>,
}

/// The proxies for the two schemes, and the hosts that skip them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyConfig {
    http: Option<Proxy>,
    https: Option<Proxy>,
    no_proxy: Vec<String>,
}

const HTTP_VARS: [&str; 2] = ["HTTP_PROXY", "http_proxy"];
const HTTPS_VARS: [&str; 2] = ["HTTPS_PROXY", "https_proxy"];
const ALL_VARS: [&str; 2] = ["ALL_PROXY", "all_proxy"];
const NO_PROXY_VARS: [&str; 2] = ["NO_PROXY", "no_proxy"];

impl ProxyConfig {
    /// Reads the configuration through `get` (the real environment, or a fake one in tests).
    /// An error names the variable and the kind of proxy that cannot be used (never the
    /// password).
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Result<ProxyConfig, String> {
        let first = |names: [&str; 2]| -> Option<(String, String)> {
            names.iter().find_map(|name| {
                get(name)
                    .filter(|v| !v.trim().is_empty())
                    .map(|v| (name.to_string(), v))
            })
        };
        let parse = |found: Option<(String, String)>| match found {
            None => Ok(None),
            Some((name, value)) => Proxy::parse(&value)
                .map(Some)
                .map_err(|why| format!("{name}: {why}")),
        };
        let all = first(ALL_VARS);
        let http = parse(first(HTTP_VARS).or_else(|| all.clone()))?;
        let https = parse(first(HTTPS_VARS).or(all))?;
        let no_proxy = first(NO_PROXY_VARS)
            .map(|(_, v)| {
                v.split(',')
                    .map(|e| e.trim().to_ascii_lowercase())
                    .filter(|e| !e.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        Ok(ProxyConfig {
            http,
            https,
            no_proxy,
        })
    }

    /// Both schemes use this proxy; nothing is exempt. Handy in tests.
    pub fn all_through(proxy: Proxy) -> ProxyConfig {
        ProxyConfig {
            http: Some(proxy.clone()),
            https: Some(proxy),
            no_proxy: Vec::new(),
        }
    }

    /// Is no proxy configured at all?
    pub fn is_empty(&self) -> bool {
        self.http.is_none() && self.https.is_none()
    }

    /// The proxy `url` must go through, or `None` for a direct connection.
    pub fn for_url(&self, url: &Url) -> Option<&Proxy> {
        let proxy = match url.scheme() {
            "http" => self.http.as_ref(),
            "https" => self.https.as_ref(),
            _ => None,
        }?;
        if self.is_exempt(url) {
            None
        } else {
            Some(proxy)
        }
    }

    fn is_exempt(&self, url: &Url) -> bool {
        let Some(host) = url.host() else {
            return false;
        };
        self.no_proxy
            .iter()
            .any(|entry| matches_no_proxy(entry, &host))
    }
}

impl Proxy {
    /// `http://user:pass@host:3128`, or just `host:3128`.
    pub fn parse(value: &str) -> Result<Proxy, String> {
        let value = value.trim();
        let with_scheme = if value.contains("://") {
            value.to_string()
        } else {
            format!("http://{value}")
        };
        let url = Url::parse(&with_scheme).map_err(|_| "not a valid proxy address".to_string())?;
        if url.scheme() != "http" {
            return Err(format!(
                "a {} proxy is not supported (only http://)",
                url.scheme()
            ));
        }
        let host = match url.host() {
            Some(Host::Domain(d)) => d.to_string(),
            Some(Host::Ipv4(a)) => a.to_string(),
            Some(Host::Ipv6(a)) => a.to_string(),
            None => return Err("the proxy address has no host".to_string()),
        };
        let authorization = (!url.username().is_empty()).then(|| {
            let user = percent_decode(url.username());
            let password = percent_decode(url.password().unwrap_or(""));
            format!("Basic {}", base64(format!("{user}:{password}").as_bytes()))
        });
        Ok(Proxy {
            host,
            port: url.port_or_known_default().unwrap_or(80),
            authorization,
        })
    }
}

fn matches_no_proxy(entry: &str, host: &Host<&str>) -> bool {
    if entry == "*" {
        return true;
    }
    // a network: 10.0.0.0/8, fd00::/8
    if let Some((net, bits)) = entry.split_once('/') {
        let (Ok(net), Ok(bits)) = (net.parse::<IpAddr>(), bits.parse::<u32>()) else {
            return false;
        };
        let ip = match host {
            Host::Ipv4(a) => IpAddr::V4(*a),
            Host::Ipv6(a) => IpAddr::V6(*a),
            Host::Domain(_) => return false,
        };
        return in_network(ip, net, bits);
    }
    match host {
        Host::Ipv4(a) => entry == a.to_string(),
        Host::Ipv6(a) => entry.trim_matches(|c| c == '[' || c == ']') == a.to_string(),
        Host::Domain(d) => {
            let d = d.to_ascii_lowercase();
            // a port in the entry (`example.com:8080`) is not told apart: the host decides
            let entry = match entry.rsplit_once(':') {
                Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
                _ => entry,
            };
            let entry = entry.trim_start_matches("*.").trim_start_matches('.');
            d == entry || d.ends_with(&format!(".{entry}"))
        }
    }
}

fn in_network(ip: IpAddr, net: IpAddr, bits: u32) -> bool {
    match (ip, net) {
        (IpAddr::V4(ip), IpAddr::V4(net)) if bits <= 32 => {
            let mask = u32::MAX.checked_shl(32 - bits).unwrap_or(0);
            u32::from(ip) & mask == u32::from(net) & mask
        }
        (IpAddr::V6(ip), IpAddr::V6(net)) if bits <= 128 => {
            let mask = u128::MAX.checked_shl(128 - bits).unwrap_or(0);
            u128::from(ip) & mask == u128::from(net) & mask
        }
        _ => false,
    }
}

/// Standard base64 with padding (for `Proxy-Authorization: Basic ...`).
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        }
    }

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    #[test]
    fn base64_matches_the_rfc_4648_examples() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
            ("Aladdin:open sesame", "QWxhZGRpbjpvcGVuIHNlc2FtZQ=="), // RFC 7617
        ] {
            assert_eq!(base64(plain.as_bytes()), encoded, "{plain}");
        }
    }

    #[test]
    fn a_proxy_address_with_or_without_scheme_and_credentials() {
        let p = Proxy::parse("http://proxy.example:3128").unwrap();
        assert_eq!(
            (p.host.as_str(), p.port, p.authorization),
            ("proxy.example", 3128, None)
        );
        assert_eq!(Proxy::parse("10.0.0.5:8080").unwrap().port, 8080);
        assert_eq!(Proxy::parse("http://proxy").unwrap().port, 80);
        let p = Proxy::parse("http://Aladdin:open%20sesame@proxy:1").unwrap();
        assert_eq!(
            p.authorization.as_deref(),
            Some("Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==")
        );
        // other kinds are named, without echoing the address
        let err = Proxy::parse("socks5://user:secret@proxy:1080").unwrap_err();
        assert!(err.contains("socks5") && !err.contains("secret"), "{err}");
        assert!(Proxy::parse("https://proxy:443").is_err());
        assert!(Proxy::parse("http://").is_err());
    }

    #[test]
    fn schemes_pick_their_own_variable_and_all_proxy_fills_the_gaps() {
        let cfg = ProxyConfig::from_env(env(&[
            ("HTTPS_PROXY", "http://secure:1"),
            ("http_proxy", "http://plain:2"),
        ]))
        .unwrap();
        assert_eq!(cfg.for_url(&url("https://x.org/")).unwrap().host, "secure");
        assert_eq!(cfg.for_url(&url("http://x.org/")).unwrap().host, "plain");

        let cfg = ProxyConfig::from_env(env(&[
            ("ALL_PROXY", "http://any:3"),
            ("HTTPS_PROXY", "http://secure:1"),
        ]))
        .unwrap();
        assert_eq!(cfg.for_url(&url("https://x.org/")).unwrap().host, "secure");
        assert_eq!(cfg.for_url(&url("http://x.org/")).unwrap().host, "any");

        let none = ProxyConfig::from_env(env(&[("HTTPS_PROXY", "  "), ("NO_PROXY", "x")])).unwrap();
        assert!(none.is_empty());
        assert!(none.for_url(&url("https://x.org/")).is_none());
        // other schemes never use a proxy
        assert!(cfg.for_url(&url("ftp://x.org/")).is_none());
    }

    #[test]
    fn an_unusable_proxy_is_an_error_naming_the_variable() {
        let err = ProxyConfig::from_env(env(&[("https_proxy", "socks5h://p:1080")])).unwrap_err();
        assert!(
            err.starts_with("https_proxy:") && err.contains("socks5h"),
            "{err}"
        );
    }

    #[test]
    fn no_proxy_entries_cover_names_addresses_and_networks() {
        let cfg = ProxyConfig::from_env(env(&[
            ("HTTP_PROXY", "http://p:1"),
            (
                "NO_PROXY",
                "localhost, .internal.corp,example.org:8080,10.0.0.0/8,192.168.1.7,fd00::/8,*.cdn.net",
            ),
        ]))
        .unwrap();
        let direct = |u: &str| cfg.for_url(&url(u)).is_none();
        assert!(direct("http://localhost/"));
        assert!(direct("http://LOCALHOST:9000/"));
        assert!(direct("http://git.internal.corp/"));
        assert!(direct("http://internal.corp/"));
        assert!(direct("http://example.org/"));
        assert!(direct("http://www.example.org/"));
        assert!(direct("http://10.200.3.4/"));
        assert!(direct("http://192.168.1.7/"));
        assert!(direct("http://[fd12::1]/"));
        assert!(direct("http://a.cdn.net/"));
        // not exempt: lookalikes, other addresses
        assert!(!direct("http://notlocalhost/"));
        assert!(!direct("http://myexample.org/"));
        assert!(!direct("http://11.0.0.1/"));
        assert!(!direct("http://192.168.1.8/"));
        assert!(!direct("http://[fe80::1]/"));
        assert!(!direct("http://cdn.net.evil.com/"));
        // `*` exempts everything
        let all =
            ProxyConfig::from_env(env(&[("HTTP_PROXY", "http://p:1"), ("no_proxy", "*")])).unwrap();
        assert!(all.for_url(&url("http://anything.com/")).is_none());
    }

    #[test]
    fn network_masks_handle_the_edges() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(in_network(ip("1.2.3.4"), ip("0.0.0.0"), 0));
        assert!(in_network(ip("1.2.3.4"), ip("1.2.3.4"), 32));
        assert!(!in_network(ip("1.2.3.5"), ip("1.2.3.4"), 32));
        assert!(!in_network(ip("1.2.3.4"), ip("::"), 0)); // families differ
        assert!(!in_network(ip("1.2.3.4"), ip("1.2.3.0"), 33)); // nonsense width
    }
}
