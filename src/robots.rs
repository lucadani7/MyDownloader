//! `robots.txt`: parsing, matching, and a per-site cache.
//!
//! Rules follow the common reading of the standard (RFC 9309): the group for our own name wins
//! over the `*` group, the longest matching pattern decides, `Allow` wins a tie, `*` matches any
//! text and a trailing `$` anchors the end. A missing file (4xx) allows everything; a file that
//! cannot be read (5xx, network error) forbids everything for the duration of the crawl.

use crate::http::Client;
use crate::polite::Pacer;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::OnceCell;
use url::Url;

/// The name we look for in `User-agent` lines (our HTTP user agent is `MyDownloader/<version>`).
pub const AGENT_TOKEN: &str = "mydownloader";

/// The longest `Crawl-delay` we are willing to honor; a site asking for more is capped.
const MAX_CRAWL_DELAY: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rules {
    allow: Vec<String>,
    disallow: Vec<String>,
    deny_all: bool,
    /// Seconds the site asks us to wait between requests.
    pub crawl_delay: Option<Duration>,
}

impl Rules {
    pub fn allow_all() -> Self {
        Rules::default()
    }

    pub fn deny_all() -> Self {
        Rules {
            deny_all: true,
            ..Rules::default()
        }
    }

    /// Is `url` allowed? Only the path and query are looked at.
    pub fn allows(&self, url: &Url) -> bool {
        if self.deny_all {
            return false;
        }
        let mut target = url.path().to_string();
        if let Some(query) = url.query() {
            target.push('?');
            target.push_str(query);
        }
        // The longest matching pattern wins; on equal length `Allow` wins.
        let best = |patterns: &[String]| {
            patterns
                .iter()
                .filter(|p| pattern_matches(p, &target))
                .map(String::len)
                .max()
        };
        match (best(&self.allow), best(&self.disallow)) {
            (_, None) => true,
            (None, Some(_)) => false,
            (Some(a), Some(d)) => a >= d,
        }
    }
}

/// Does `pattern` (`*` = any text, trailing `$` = end of the path) match the start of `text`?
fn pattern_matches(pattern: &str, text: &str) -> bool {
    let (pattern, anchored) = match pattern.strip_suffix('$') {
        Some(p) => (p, true),
        None => (pattern, false),
    };
    let mut pieces = pattern.split('*');
    let first = pieces.next().unwrap_or("");
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let pieces: Vec<&str> = pieces.collect();
    for (i, &piece) in pieces.iter().enumerate() {
        if anchored && i == pieces.len() - 1 {
            // the last piece has to sit at the very end
            return rest.ends_with(piece);
        }
        match rest.find(piece) {
            Some(pos) => rest = &rest[pos + piece.len()..],
            None => return false,
        }
    }
    !anchored || rest.is_empty()
}

/// Reads a `robots.txt` and returns the rules that apply to `agent`.
pub fn parse(text: &str, agent: &str) -> Rules {
    let agent = agent.to_ascii_lowercase();
    // Each group: the user agents it names, and the rules that follow them.
    let mut groups: Vec<(Vec<String>, Rules)> = Vec::new();
    let mut after_agent_line = false;

    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        let Some((field, value)) = line.split_once(':') else {
            continue;
        };
        let field = field.trim().to_ascii_lowercase();
        let value = value.trim();

        if field == "user-agent" {
            if !after_agent_line || groups.is_empty() {
                groups.push((Vec::new(), Rules::default()));
            }
            if let Some((agents, _)) = groups.last_mut() {
                agents.push(value.to_ascii_lowercase());
            }
            after_agent_line = true;
            continue;
        }

        let Some((_, rules)) = groups.last_mut() else {
            continue;
        };
        match field.as_str() {
            "allow" if !value.is_empty() => rules.allow.push(value.to_string()),
            "disallow" if !value.is_empty() => rules.disallow.push(value.to_string()),
            "crawl-delay" => {
                if let Ok(seconds) = value.parse::<f64>() {
                    if seconds.is_finite() && seconds > 0.0 && seconds < 86_400.0 {
                        rules.crawl_delay = Some(Duration::from_secs_f64(seconds));
                    }
                }
            }
            _ => continue, // unknown lines (Sitemap, ...) do not end a group
        }
        after_agent_line = false;
    }

    // Groups naming us win; otherwise the `*` groups apply.
    let named = |g: &&(Vec<String>, Rules)| {
        g.0.iter()
            .any(|a| a != "*" && !a.is_empty() && agent.contains(a.as_str()))
    };
    let mut chosen: Vec<&(Vec<String>, Rules)> = groups.iter().filter(named).collect();
    if chosen.is_empty() {
        chosen = groups
            .iter()
            .filter(|g| g.0.iter().any(|a| a == "*"))
            .collect();
    }

    let mut merged = Rules::default();
    for (_, rules) in chosen {
        merged.allow.extend(rules.allow.iter().cloned());
        merged.disallow.extend(rules.disallow.iter().cloned());
        merged.crawl_delay = merged.crawl_delay.or(rules.crawl_delay);
    }
    merged
}

/// Downloads and parses the `robots.txt` of the site `any_url` belongs to.
async fn load(client: &Client, any_url: &Url, pacer: &Pacer) -> Rules {
    let Ok(robots_url) = any_url.join("/robots.txt") else {
        return Rules::allow_all();
    };
    let host = any_url.host_str().unwrap_or_default();
    pacer.wait(host).await;

    let response = match client.get(robots_url).send().await {
        Ok(r) => r,
        Err(_) => return Rules::deny_all(),
    };
    let status = response.status();
    if status.is_client_error() {
        return Rules::allow_all(); // no robots.txt (or none we may read): no restrictions
    }
    if !status.is_success() {
        return Rules::deny_all();
    }
    let Ok(text) = response.text().await else {
        return Rules::deny_all();
    };

    let mut rules = parse(&text, AGENT_TOKEN);
    if let Some(delay) = rules.crawl_delay {
        let delay = delay.min(MAX_CRAWL_DELAY);
        rules.crawl_delay = Some(delay);
        pacer.set_host_delay(host, delay);
    }
    rules
}

/// One `robots.txt` per site (scheme, host and port), fetched at most once.
#[derive(Default)]
pub struct RobotsCache {
    sites: Mutex<HashMap<String, Arc<OnceCell<Arc<Rules>>>>>,
}

impl RobotsCache {
    /// The rules of the site `url` belongs to; fetches them on first use.
    pub async fn rules_for(&self, client: &Client, url: &Url, pacer: &Pacer) -> Arc<Rules> {
        let key = url.origin().ascii_serialization();
        let cell = {
            let mut sites = self.sites.lock().unwrap();
            sites.entry(key).or_default().clone()
        };
        cell.get_or_init(|| async { Arc::new(load(client, url, pacer).await) })
            .await
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed(rules: &Rules, path: &str) -> bool {
        rules.allows(&Url::parse(&format!("http://example.com{path}")).unwrap())
    }

    #[test]
    fn no_rules_allow_everything() {
        let rules = parse("", AGENT_TOKEN);
        assert!(allowed(&rules, "/anything"));
        assert!(!Rules::deny_all().allows(&Url::parse("http://example.com/").unwrap()));
    }

    #[test]
    fn disallow_blocks_a_prefix() {
        let rules = parse(
            "User-agent: *\nDisallow: /private/\nDisallow: /tmp\n",
            AGENT_TOKEN,
        );
        assert!(!allowed(&rules, "/private/a.html"));
        assert!(!allowed(&rules, "/tmp"));
        assert!(!allowed(&rules, "/tmpfile"));
        assert!(allowed(&rules, "/public/a.html"));
        assert!(allowed(&rules, "/private")); // no trailing slash: not under /private/
    }

    #[test]
    fn empty_disallow_allows_everything() {
        let rules = parse("User-agent: *\nDisallow:\n", AGENT_TOKEN);
        assert!(allowed(&rules, "/x"));
    }

    #[test]
    fn longest_match_wins_and_allow_wins_ties() {
        let rules = parse(
            "User-agent: *\nDisallow: /docs/\nAllow: /docs/public/\nDisallow: /a\nAllow: /a\n",
            AGENT_TOKEN,
        );
        assert!(!allowed(&rules, "/docs/secret.html"));
        assert!(allowed(&rules, "/docs/public/x.html"));
        assert!(allowed(&rules, "/a/b")); // same length: Allow wins
    }

    #[test]
    fn wildcards_and_end_anchor() {
        let rules = parse(
            "User-agent: *\nDisallow: /*.pdf$\nDisallow: /search?*sort=\n",
            AGENT_TOKEN,
        );
        assert!(!allowed(&rules, "/files/report.pdf"));
        assert!(allowed(&rules, "/files/report.pdf.html"));
        assert!(!allowed(&rules, "/search?q=1&sort=asc"));
        assert!(allowed(&rules, "/search?q=1"));
    }

    #[test]
    fn our_own_group_beats_the_star_group() {
        let text = "User-agent: *\nDisallow: /\n\nUser-agent: MyDownloader\nDisallow: /secret/\n";
        let rules = parse(text, AGENT_TOKEN);
        assert!(allowed(&rules, "/index.html"));
        assert!(!allowed(&rules, "/secret/x"));

        // another bot's group does not apply to us; the star group does
        let text = "User-agent: *\nDisallow: /\n\nUser-agent: OtherBot\nDisallow:\n";
        let rules = parse(text, AGENT_TOKEN);
        assert!(!allowed(&rules, "/index.html"));
    }

    #[test]
    fn several_user_agent_lines_share_one_group() {
        let text = "User-agent: OtherBot\nUser-agent: MyDownloader\nDisallow: /x\n";
        let rules = parse(text, AGENT_TOKEN);
        assert!(!allowed(&rules, "/x"));
    }

    #[test]
    fn comments_case_and_crawl_delay() {
        let text = "# hello\nUSER-AGENT: * # everyone\nDISALLOW: /a # nope\nCrawl-delay: 2.5\nSitemap: http://example.com/s.xml\n";
        let rules = parse(text, AGENT_TOKEN);
        assert!(!allowed(&rules, "/a"));
        assert_eq!(rules.crawl_delay, Some(Duration::from_millis(2500)));
    }
}
