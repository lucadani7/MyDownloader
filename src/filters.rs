//! Which URLs and which files are accepted: `--include`, `--exclude` and `--max-size`.

use anyhow::{Context, Result};
use regex::Regex;
use url::Url;

/// Patterns are regular expressions tested against the whole URL (`https://host/path?query`).
#[derive(Debug, Clone, Default)]
pub struct Filters {
    /// If not empty, a URL must match at least one of these.
    pub include: Vec<Regex>,
    /// A URL matching any of these is skipped.
    pub exclude: Vec<Regex>,
    /// Files larger than this many bytes are skipped (needs a `Content-Length` from the server).
    pub max_size: Option<u64>,
}

impl Filters {
    pub fn new(include: &[String], exclude: &[String], max_size: Option<u64>) -> Result<Self> {
        let compile = |patterns: &[String]| -> Result<Vec<Regex>> {
            patterns
                .iter()
                .map(|p| Regex::new(p).with_context(|| format!("invalid pattern {p:?}")))
                .collect()
        };
        Ok(Filters {
            include: compile(include)?,
            exclude: compile(exclude)?,
            max_size,
        })
    }

    /// `Ok(())` if the URL may be downloaded, otherwise the reason it is skipped.
    pub fn check(&self, url: &Url) -> Result<(), String> {
        let text = url.as_str();
        if let Some(pattern) = self.exclude.iter().find(|r| r.is_match(text)) {
            return Err(format!("excluded by pattern {}", pattern.as_str()));
        }
        if !self.include.is_empty() && !self.include.iter().any(|r| r.is_match(text)) {
            return Err("matches none of the include patterns".to_string());
        }
        Ok(())
    }
}

/// Reads a size such as `500`, `64K`, `20M`, `1.5G`, `20MB` or `20MiB` (powers of 1024).
pub fn parse_size(text: &str) -> Result<u64, String> {
    let lower = text.trim().to_ascii_lowercase();
    let number = lower
        .strip_suffix("ib")
        .or_else(|| lower.strip_suffix('b'))
        .unwrap_or(&lower);
    let (number, multiplier) = match number.chars().last() {
        Some('k') => (&number[..number.len() - 1], 1u64 << 10),
        Some('m') => (&number[..number.len() - 1], 1u64 << 20),
        Some('g') => (&number[..number.len() - 1], 1u64 << 30),
        _ => (number, 1),
    };
    let value: f64 = number
        .trim()
        .parse()
        .map_err(|_| format!("not a size: {text:?} (examples: 500K, 20M, 1G)"))?;
    if !value.is_finite() || value < 0.0 {
        return Err(format!("not a size: {text:?}"));
    }
    Ok((value * multiplier as f64) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    #[test]
    fn no_filters_accept_everything() {
        assert!(Filters::default()
            .check(&url("http://a.test/x.png"))
            .is_ok());
    }

    #[test]
    fn exclude_wins_over_include() {
        let filters = Filters::new(
            &[r"\.(png|pdf)$".to_string()],
            &["/thumbs/".to_string()],
            None,
        )
        .unwrap();
        assert!(filters.check(&url("http://a.test/img/a.png")).is_ok());
        assert!(filters.check(&url("http://a.test/doc.pdf")).is_ok());
        assert!(filters.check(&url("http://a.test/page.html")).is_err());
        assert!(filters.check(&url("http://a.test/thumbs/a.png")).is_err());
    }

    #[test]
    fn invalid_pattern_is_reported() {
        let err = Filters::new(&["(".to_string()], &[], None).unwrap_err();
        assert!(format!("{err:#}").contains("invalid pattern"));
    }

    #[test]
    fn sizes_are_parsed() {
        assert_eq!(parse_size("500"), Ok(500));
        assert_eq!(parse_size("500B"), Ok(500));
        assert_eq!(parse_size("64k"), Ok(64 * 1024));
        assert_eq!(parse_size("20M"), Ok(20 * 1024 * 1024));
        assert_eq!(parse_size("20MB"), Ok(20 * 1024 * 1024));
        assert_eq!(parse_size("20MiB"), Ok(20 * 1024 * 1024));
        assert_eq!(parse_size("1.5G"), Ok(3 * 1024 * 1024 * 1024 / 2));
        assert!(parse_size("big").is_err());
        assert!(parse_size("").is_err());
        assert!(parse_size("-5M").is_err());
    }
}
