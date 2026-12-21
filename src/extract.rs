//! Link extraction from HTML.

use scraper::{Html, Selector};
use std::collections::HashSet;
use url::Url;

/// Every element that can reference another file: `href` or `src` attributes.
const LINK_SELECTOR: &str = "a[href], area[href], link[href], img[src], script[src], \
                             source[src], video[src], audio[src], iframe[src], embed[src]";

/// Returns the absolute http(s) URLs referenced by `html`, in document order,
/// without fragments and without duplicates. Relative links are resolved against `base`.
pub fn extract_links(base: &Url, html: &str) -> Vec<Url> {
    let document = Html::parse_document(html);
    let selector = Selector::parse(LINK_SELECTOR).expect("valid selector");

    let mut seen = HashSet::new();
    let mut links = Vec::new();
    for element in document.select(&selector) {
        let raw = match element
            .value()
            .attr("href")
            .or_else(|| element.value().attr("src"))
        {
            Some(r) => r.trim(),
            None => continue,
        };
        if raw.is_empty() {
            continue;
        }
        let Ok(mut url) = base.join(raw) else {
            continue;
        };
        if !matches!(url.scheme(), "http" | "https") {
            continue; // mailto:, javascript:, data:, tel: ...
        }
        url.set_fragment(None);
        if seen.insert(url.clone()) {
            links.push(url);
        }
    }
    links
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
}
