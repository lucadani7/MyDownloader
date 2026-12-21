//! Link extraction from HTML and CSS.
//!
//! Looked at, in HTML: `href` and `src` attributes, `poster`, `srcset`, `<meta http-equiv=
//! "refresh">`, `url(...)` and `@import` in `<style>` blocks and `style` attributes, and a
//! `<base href>` that changes what relative links mean. In a CSS file: `url(...)` and
//! `@import`. Links made by JavaScript are not seen.

use regex::Regex;
use scraper::{ElementRef, Html};
use std::collections::HashSet;
use std::ops::Range;
use std::sync::OnceLock;
use url::Url;

/// Elements whose `src` is a file to fetch (together with `href` on `a`, `area` and `link`).
const SRC_ELEMENTS: [&str; 9] = [
    "img", "script", "source", "video", "audio", "iframe", "embed", "track", "input",
];

/// `url(x)`, `url("x")`, `url('x')` (groups 1 to 3) and `@import "x"` (groups 4 and 5).
fn css_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?is)url\(\s*(?:"([^"]*)"|'([^']*)'|([^)\s"']+))\s*\)|@import\s*(?:"([^"]*)"|'([^']*)')"#,
        )
        .expect("valid regex")
    })
}

/// The part of a `<meta http-equiv="refresh" content="5; url=next.html">` value after `url=`.
fn refresh_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?is)\burl\s*=\s*["']?([^"']*)"#).expect("valid regex"))
}

/// Where the URLs are in a CSS text: the byte ranges of the values inside `url(...)` and
/// `@import "..."`, in order.
pub fn css_url_ranges(css: &str) -> Vec<Range<usize>> {
    css_regex()
        .captures_iter(css)
        .filter_map(|caps| (1..=5).find_map(|i| caps.get(i)).map(|m| m.range()))
        .collect()
}

/// Where the URLs are in the value of a `srcset` attribute (`"a.png 1x, b.png 2x"`).
/// A comma at the end of a URL separates candidates; a comma inside one (a `data:` URL) stays.
pub fn srcset_ranges(value: &str) -> Vec<Range<usize>> {
    let bytes = value.as_bytes();
    let (mut i, mut found) = (0, Vec::new());
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut end = i;
        while end > start && bytes[end - 1] == b',' {
            end -= 1;
        }
        let candidate_ended = end < i;
        if end > start {
            found.push(start..end);
        }
        if !candidate_ended {
            // the descriptor (`2x`, `300w`) runs up to the next comma
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
        }
    }
    found
}

/// Where the URL is in the `content` of a refresh `<meta>` tag, if there is one.
pub fn refresh_url_range(content: &str) -> Option<Range<usize>> {
    refresh_regex()
        .captures(content)
        .and_then(|caps| caps.get(1))
        .map(|m| m.range())
        .filter(|r| !r.is_empty())
}

/// What a `<base href>` in the page makes of `page_url`: the URL relative links are
/// resolved against. `None` if the page has no usable `<base>`.
pub fn base_url(page_url: &Url, document: &Html) -> Option<Url> {
    document
        .root_element()
        .descendants()
        .filter_map(ElementRef::wrap)
        .find(|e| e.value().name() == "base" && e.value().attr("href").is_some())
        .and_then(|e| page_url.join(e.value().attr("href")?.trim()).ok())
        .filter(|u| matches!(u.scheme(), "http" | "https"))
}

/// Collects absolute http(s) URLs, once each, without fragments.
struct Collector<'a> {
    base: &'a Url,
    seen: HashSet<Url>,
    links: Vec<Url>,
}

impl Collector<'_> {
    fn add(&mut self, raw: &str) {
        let raw = raw.trim();
        if raw.is_empty() {
            return;
        }
        let Ok(mut url) = self.base.join(raw) else {
            return;
        };
        if !matches!(url.scheme(), "http" | "https") {
            return; // mailto:, javascript:, data:, tel: ...
        }
        url.set_fragment(None);
        if self.seen.insert(url.clone()) {
            self.links.push(url);
        }
    }

    fn add_css(&mut self, css: &str) {
        for range in css_url_ranges(css) {
            self.add(&css[range]);
        }
    }
}

/// Returns the absolute http(s) URLs referenced by `html`, in document order,
/// without fragments and without duplicates. Relative links are resolved against `base`
/// (or against the page's `<base href>`).
pub fn extract_links(base: &Url, html: &str) -> Vec<Url> {
    let document = Html::parse_document(html);
    let base = base_url(base, &document).unwrap_or_else(|| base.clone());
    let mut out = Collector {
        base: &base,
        seen: HashSet::new(),
        links: Vec::new(),
    };
    for element in document
        .root_element()
        .descendants()
        .filter_map(ElementRef::wrap)
    {
        let tag = element.value();
        let name = tag.name();
        if matches!(name, "a" | "area" | "link") {
            if let Some(href) = tag.attr("href") {
                out.add(href);
            }
        }
        if SRC_ELEMENTS.contains(&name) {
            // an `<input>` only counts as an image button
            let is_input = name == "input";
            if !is_input
                || tag
                    .attr("type")
                    .is_some_and(|t| t.eq_ignore_ascii_case("image"))
            {
                if let Some(src) = tag.attr("src") {
                    out.add(src);
                }
            }
        }
        if name == "video" {
            if let Some(poster) = tag.attr("poster") {
                out.add(poster);
            }
        }
        if matches!(name, "img" | "source") {
            if let Some(srcset) = tag.attr("srcset") {
                for range in srcset_ranges(srcset) {
                    out.add(&srcset[range]);
                }
            }
        }
        if name == "meta"
            && tag
                .attr("http-equiv")
                .is_some_and(|h| h.eq_ignore_ascii_case("refresh"))
        {
            if let Some(content) = tag.attr("content") {
                if let Some(range) = refresh_url_range(content) {
                    out.add(&content[range]);
                }
            }
        }
        if let Some(style) = tag.attr("style") {
            out.add_css(style);
        }
        if name == "style" {
            let text: String = element.text().collect();
            out.add_css(&text);
        }
    }
    out.links
}

/// The absolute http(s) URLs a CSS file refers to (`url(...)` and `@import`), in order,
/// resolved against the URL of the file, once each.
pub fn extract_css_links(base: &Url, css: &str) -> Vec<Url> {
    let mut out = Collector {
        base,
        seen: HashSet::new(),
        links: Vec::new(),
    };
    out.add_css(css);
    out.links
}

#[cfg(test)]
mod tests {
    use super::*;

    fn as_strings(links: &[Url]) -> Vec<&str> {
        links.iter().map(Url::as_str).collect()
    }

    #[test]
    fn resolves_relative_links_and_strips_fragments() {
        let base = Url::parse("http://example.com/dir/page.html").unwrap();
        let html = r##"<a href="a.zip#part">a</a><img src="/img/b.png"><a href="../c.pdf">c</a>"##;
        assert_eq!(
            as_strings(&extract_links(&base, html)),
            [
                "http://example.com/dir/a.zip",
                "http://example.com/img/b.png",
                "http://example.com/c.pdf"
            ]
        );
    }

    #[test]
    fn skips_non_http_schemes_and_empty_links() {
        let base = Url::parse("http://example.com/").unwrap();
        let html = r#"<a href="mailto:x@y.z">m</a><a href="javascript:void(0)">j</a>
                      <a href="data:text/plain,hi">d</a><a href="">e</a><a href="ok.txt">ok</a>"#;
        assert_eq!(
            as_strings(&extract_links(&base, html)),
            ["http://example.com/ok.txt"]
        );
    }

    #[test]
    fn removes_duplicates() {
        let base = Url::parse("http://example.com/").unwrap();
        let html = r##"<a href="a.txt">1</a><a href="/a.txt#x">2</a><img src="a.txt">"##;
        assert_eq!(
            as_strings(&extract_links(&base, html)),
            ["http://example.com/a.txt"]
        );
    }

    #[test]
    fn srcset_candidates_with_descriptors_and_odd_spacing() {
        let value = "a.png 1x,b.png 2x ,  c.png , d.png 300w";
        let urls: Vec<&str> = srcset_ranges(value)
            .into_iter()
            .map(|r| &value[r])
            .collect();
        assert_eq!(urls, ["a.png", "b.png", "c.png", "d.png"]);
        // a comma inside a URL is part of it
        let value = "data:image/png;base64,AAAA 1x, big.png 2x";
        let urls: Vec<&str> = srcset_ranges(value)
            .into_iter()
            .map(|r| &value[r])
            .collect();
        assert_eq!(urls, ["data:image/png;base64,AAAA", "big.png"]);
        assert!(srcset_ranges("").is_empty());
        assert!(srcset_ranges(" , ,").is_empty());
    }

    #[test]
    fn finds_srcset_poster_refresh_and_css_urls_in_a_page() {
        let base = Url::parse("http://example.com/dir/page.html").unwrap();
        let html = r#"<html><head>
            <meta http-equiv="Refresh" content="3; URL=next.html">
            <meta name="viewport" content="width=device-width, url=nope">
            <style>
              @import "theme.css";
              body { background: url(img/bg.png) }
              @font-face { src: url('/fonts/f.woff2') format("woff2"); }
              .x { background: url(data:image/gif;base64,R0lGOD) }
            </style></head>
            <body style="background-image: url( 'hero.jpg' )">
            <img src="a.png" srcset="a.png 1x, a@2x.png 2x">
            <picture><source srcset="wide.webp 800w, narrow.webp 400w"></picture>
            <video poster="poster.jpg" src="clip.mp4"></video>
            <input type="image" src="btn.png"><input type="text" src="not-a-file">
            </body></html>"#;
        let links: Vec<String> = extract_links(&base, html)
            .iter()
            .map(|u| u.path().to_string())
            .collect();
        for expected in [
            "/dir/next.html",
            "/dir/theme.css",
            "/dir/img/bg.png",
            "/fonts/f.woff2",
            "/dir/hero.jpg",
            "/dir/a.png",
            "/dir/a@2x.png",
            "/dir/wide.webp",
            "/dir/narrow.webp",
            "/dir/poster.jpg",
            "/dir/clip.mp4",
            "/dir/btn.png",
        ] {
            assert!(
                links.contains(&expected.to_string()),
                "{expected} in {links:?}"
            );
        }
        assert!(!links
            .iter()
            .any(|p| p.contains("nope") || p.contains("not-a-file")));
        // the data: URL is not a link, and nothing is listed twice
        assert_eq!(links.len(), 12, "{links:?}");
    }

    #[test]
    fn a_base_tag_changes_what_relative_links_mean() {
        let base = Url::parse("http://example.com/dir/page.html").unwrap();
        let html = r#"<head><base href="http://cdn.example.net/assets/"></head>
            <a href="doc.pdf">d</a><img src="/root.png"><a href="http://example.com/abs.html">x</a>"#;
        let links: Vec<String> = extract_links(&base, html)
            .iter()
            .map(|u| u.to_string())
            .collect();
        assert_eq!(
            links,
            [
                "http://cdn.example.net/assets/doc.pdf",
                "http://cdn.example.net/root.png",
                "http://example.com/abs.html"
            ]
        );
        // a relative base is relative to the page; a base that is not http is ignored
        let html = r#"<base href="sub/"><a href="x.txt">x</a>"#;
        assert_eq!(
            extract_links(&base, html)[0].as_str(),
            "http://example.com/dir/sub/x.txt"
        );
        let html = r#"<base href="javascript:void(0)"><a href="x.txt">x</a>"#;
        assert_eq!(
            extract_links(&base, html)[0].as_str(),
            "http://example.com/dir/x.txt"
        );
    }

    #[test]
    fn css_files_are_read_for_urls_and_imports() {
        let base = Url::parse("http://example.com/css/site.css").unwrap();
        let css = r#"@import url("reset.css"); @import 'print.css';
            a { background: url(../img/a.png); }
            /* url(commented-but-still-seen.png) */
            b { background: URL( "b.png" ) } c { background: url(#mask) }"#;
        let links: Vec<String> = extract_css_links(&base, css)
            .iter()
            .map(|u| u.path().to_string())
            .collect();
        assert_eq!(
            links[..4],
            [
                "/css/reset.css",
                "/css/print.css",
                "/img/a.png",
                "/css/commented-but-still-seen.png"
            ]
        );
        assert!(links.contains(&"/css/b.png".to_string()));
        assert!(extract_css_links(&base, "no urls here").is_empty());
    }
}
