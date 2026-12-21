//! Rewrites the links in downloaded HTML pages and CSS files so the copy can be browsed offline.
//!
//! A link that points to a file we downloaded is replaced by the relative path of that file
//! (`https://example.com/a/b.html#top` becomes `../a/b.html#top`, whatever the page's own
//! folder is). Links to anything we did not download stay as they were: they keep working
//! when you are online.
//!
//! In HTML the values of `href`, `src` and `poster`, the URLs in `srcset`, the target of a
//! `<meta http-equiv="refresh">`, and `url(...)` / `@import` in `<style>` blocks and `style`
//! attributes are rewritten; in a CSS file, `url(...)` and `@import`.
//!
//! A page with a `<base href>` is a special case: relative paths we write would be read
//! against that base. So the tag is removed, and every link that is not a local file is
//! written out as the absolute URL it meant.

use crate::extract::{base_url, css_url_ranges, refresh_url_range, srcset_ranges};
use crate::manifest::{sha256_hex, Manifest};
use regex::{Captures, Regex};
use scraper::Html;
use std::collections::HashMap;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use url::Url;

/// `name="value"` or `name='value'` for the given attribute names: the name and `=` are
/// group 1, the value is group 2 (double quotes) or 3 (single quotes).
fn attribute_regex(names: &str) -> Regex {
    Regex::new(&format!(
        r#"(?is)(\b(?:{names})\s*=\s*)(?:"([^"]*)"|'([^']*)')"#
    ))
    .expect("valid regex")
}

struct Regexes {
    links: Regex,
    srcset: Regex,
    style_attr: Regex,
    content_attr: Regex,
    meta_tag: Regex,
    refresh: Regex,
    style_block: Regex,
    base_tag: Regex,
}

fn regexes() -> &'static Regexes {
    static RE: OnceLock<Regexes> = OnceLock::new();
    RE.get_or_init(|| Regexes {
        links: attribute_regex("href|src|poster"),
        srcset: attribute_regex("srcset"),
        style_attr: attribute_regex("style"),
        content_attr: attribute_regex("content"),
        meta_tag: Regex::new(r"(?is)<meta\b[^>]*>").expect("valid regex"),
        refresh: Regex::new(r#"(?is)http-equiv\s*=\s*["']?refresh"#).expect("valid regex"),
        style_block: Regex::new(r"(?is)(<style\b[^>]*>)(.*?)(</style\s*>)").expect("valid regex"),
        base_tag: Regex::new(r"(?is)<base\b[^>]*>").expect("valid regex"),
    })
}

/// A relative path written so it is read back as the same path inside a link: everything but
/// letters, digits and `-._~` (and the `/` between names) becomes `%XX`, so a file called
/// `Report 2024 #1.pdf` is linked as `Report%202024%20%231.pdf`.
pub fn encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The path that leads from the folder `from_dir` to the file `to`, with `/` as separator.
/// Both paths must be written the same way (both relative to the same root, or both absolute).
pub fn relative_path(from_dir: &Path, to: &Path) -> String {
    let from: Vec<_> = from_dir.components().collect();
    let to: Vec<_> = to.components().collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> = Vec::new();
    for _ in common..from.len() {
        parts.push("..".to_string());
    }
    for component in &to[common..] {
        parts.push(component.as_os_str().to_string_lossy().into_owned());
    }
    parts.join("/")
}

/// Decides what each link becomes, and counts the ones that now point at a local file.
struct Resolver<'a> {
    base: &'a Url,
    page_dir: &'a Path,
    known: &'a HashMap<Url, PathBuf>,
    /// Write links that are not local files as absolute URLs (the page had a `<base>`).
    absolutize: bool,
    /// The text is HTML: `&amp;` in a value means `&`, and `&` we write must be `&amp;`.
    html: bool,
    local: usize,
}

impl Resolver<'_> {
    /// The new form of one link value, or `None` to leave it as it is.
    fn map(&mut self, value: &str) -> Option<String> {
        let value = if self.html {
            value.replace("&amp;", "&")
        } else {
            value.to_string()
        };
        let value = value.trim();
        if value.is_empty() || value.starts_with('#') {
            return None;
        }
        let mut url = self.base.join(value).ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let fragment = url.fragment().map(str::to_string);
        url.set_fragment(None);

        let mut link = match self.known.get(&url) {
            Some(target) => {
                self.local += 1;
                encode_path(&relative_path(self.page_dir, target))
            }
            None if self.absolutize => url.to_string(),
            None => return None,
        };
        if let Some(f) = fragment {
            link.push('#');
            link.push_str(&f);
        }
        Some(if self.html && link.contains('&') {
            link.replace('&', "&amp;")
        } else {
            link
        })
    }

    /// `text` with the URLs at `ranges` (ascending, not overlapping) replaced where `map` says so.
    fn replace_ranges(&mut self, text: &str, ranges: Vec<Range<usize>>) -> String {
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for range in ranges {
            out.push_str(&text[last..range.start]);
            match self.map(&text[range.clone()]) {
                Some(new) => out.push_str(&new),
                None => out.push_str(&text[range.clone()]),
            }
            last = range.end;
        }
        out.push_str(&text[last..]);
        out
    }

    fn css(&mut self, css: &str) -> String {
        self.replace_ranges(css, css_url_ranges(css))
    }
}

/// Applies `f` to the value of every attribute `re` finds, keeping the quotes.
fn map_attribute(text: &str, re: &Regex, mut f: impl FnMut(&str) -> String) -> String {
    re.replace_all(text, |caps: &Captures| {
        let (value, quote) = match (caps.get(2), caps.get(3)) {
            (Some(v), _) => (v.as_str(), '"'),
            (None, Some(v)) => (v.as_str(), '\''),
            (None, None) => return caps[0].to_string(),
        };
        format!("{}{quote}{}{quote}", &caps[1], f(value))
    })
    .into_owned()
}

/// Rewrites one page. `base` is the URL the page came from, `page_file` where it is saved,
/// and `known` maps every downloaded URL (without fragment) to its file.
/// Returns the new text and the number of links that now point at a local file.
pub fn rewrite_html(
    html: &str,
    base: &Url,
    page_file: &Path,
    known: &HashMap<Url, PathBuf>,
) -> (String, usize) {
    let re = regexes();
    let page_dir = page_file.parent().unwrap_or(Path::new(""));
    let page_base = base_url(base, &Html::parse_document(html));
    let mut resolver = Resolver {
        base: page_base.as_ref().unwrap_or(base),
        page_dir,
        known,
        absolutize: page_base.is_some(),
        html: true,
        local: 0,
    };

    // the base tag goes first: it must not be taken for a link, and without it the paths
    // written below mean what they say
    let mut text = if page_base.is_some() {
        re.base_tag.replace_all(html, "").into_owned()
    } else {
        html.to_string()
    };

    text = map_attribute(&text, &re.links, |v| {
        resolver.map(v).unwrap_or_else(|| v.to_string())
    });
    text = map_attribute(&text, &re.srcset, |v| {
        resolver.replace_ranges(v, srcset_ranges(v))
    });
    text = map_attribute(&text, &re.style_attr, |v| resolver.css(v));
    text = re
        .meta_tag
        .replace_all(&text, |caps: &Captures| {
            let tag = &caps[0];
            if !re.refresh.is_match(tag) {
                return tag.to_string();
            }
            map_attribute(tag, &re.content_attr, |v| match refresh_url_range(v) {
                Some(range) => resolver.replace_ranges(v, vec![range]),
                None => v.to_string(),
            })
        })
        .into_owned();
    text = re
        .style_block
        .replace_all(&text, |caps: &Captures| {
            // a style block is CSS: no HTML entities inside
            resolver.html = false;
            let css = resolver.css(&caps[2]);
            resolver.html = true;
            format!("{}{css}{}", &caps[1], &caps[3])
        })
        .into_owned();
    (text, resolver.local)
}

/// Rewrites a CSS file the same way. `base` is the URL the file came from.
pub fn rewrite_css(
    css: &str,
    base: &Url,
    css_file: &Path,
    known: &HashMap<Url, PathBuf>,
) -> (String, usize) {
    let mut resolver = Resolver {
        base,
        page_dir: css_file.parent().unwrap_or(Path::new("")),
        known,
        absolutize: false,
        html: false,
        local: 0,
    };
    let text = resolver.css(css);
    (text, resolver.local)
}

/// What a rewrite pass did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Rewritten {
    /// Pages that were changed.
    pub pages: usize,
    /// Links that were rewritten, in all pages.
    pub links: usize,
    /// Pages left alone because they are not valid UTF-8.
    pub skipped: usize,
}

/// Rewrites every HTML page of the manifest in place and records the new hash of each.
pub fn rewrite_site(out: &Path, manifest: &mut Manifest) -> io::Result<Rewritten> {
    // every downloaded URL (as requested and as answered) -> its file
    let mut known: HashMap<Url, PathBuf> = HashMap::new();
    for entry in manifest.entries() {
        let file = entry.file_in(out);
        known.insert(entry.url.clone(), file.clone());
        known.entry(entry.final_url.clone()).or_insert(file);
    }

    let pages: Vec<_> = manifest
        .entries()
        .into_iter()
        .filter(|e| e.is_html() || e.is_css())
        .cloned()
        .collect();

    let mut done = Rewritten::default();
    for mut entry in pages {
        let file = entry.file_in(out);
        let Ok(bytes) = std::fs::read(&file) else {
            continue; // deleted since the download: nothing to rewrite
        };
        let Ok(html) = String::from_utf8(bytes) else {
            done.skipped += 1;
            continue;
        };
        let (new_html, links) = if entry.is_html() {
            rewrite_html(&html, &entry.final_url, &file, &known)
        } else {
            rewrite_css(&html, &entry.final_url, &file, &known)
        };
        if new_html == html {
            continue;
        }

        // write next to the page, then move over it: a crash never leaves half a page
        let tmp = file.with_extension("rewrite.tmp");
        std::fs::write(&tmp, new_html.as_bytes())?;
        std::fs::rename(&tmp, &file)?;

        entry.rewritten_sha256 = Some(sha256_hex(new_html.as_bytes()));
        manifest.record(entry)?;
        done.pages += 1;
        done.links += links;
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(pairs: &[(&str, &str)]) -> HashMap<Url, PathBuf> {
        pairs
            .iter()
            .map(|(u, p)| (Url::parse(u).unwrap(), PathBuf::from(p)))
            .collect()
    }

    #[test]
    fn relative_paths_go_up_and_down() {
        let r = |from: &str, to: &str| relative_path(Path::new(from), Path::new(to));
        assert_eq!(r("out/h", "out/h/a.html"), "a.html");
        assert_eq!(r("out/h/dir", "out/h/a.html"), "../a.html");
        assert_eq!(r("out/h/x/y", "out/h/img/p.png"), "../../img/p.png");
        assert_eq!(r("out/h", "out/other/q.html"), "../other/q.html");
        assert_eq!(r("out/h", "out/h"), "");
    }

    #[test]
    fn rewrites_only_what_was_downloaded() {
        let known = known(&[
            ("http://h/dir/page2.html", "out/h/dir/page2.html"),
            ("http://h/img/a.png", "out/h/img/a.png"),
        ]);
        let base = Url::parse("http://h/dir/index.html").unwrap();
        let html = r##"<a href="page2.html">2</a> <img src='/img/a.png'>
            <a href="http://h/dir/page2.html#sec">frag</a>
            <a href="http://elsewhere/x.html">out</a> <a href="/not-downloaded.zip">z</a>
            <a href="#top">top</a> <a href="mailto:a@b.c">m</a>"##;
        let (new, n) = rewrite_html(html, &base, Path::new("out/h/dir/index.html"), &known);
        assert_eq!(n, 3);
        assert!(new.contains(r#"<a href="page2.html">"#), "{new}");
        assert!(new.contains("<img src='../img/a.png'>"), "{new}");
        assert!(new.contains(r#"href="page2.html#sec""#), "{new}");
        // untouched
        assert!(new.contains("http://elsewhere/x.html"));
        assert!(new.contains(r#"href="/not-downloaded.zip""#));
        assert!(new.contains(r##"href="#top""##));
        assert!(new.contains("mailto:a@b.c"));
    }

    #[test]
    fn entities_in_urls_and_attribute_case_are_handled() {
        let known = known(&[("http://h/q?a=1&b=2", "out/h/q-1234abcd")]);
        let base = Url::parse("http://h/index.html").unwrap();
        let html = r#"<A HREF="q?a=1&amp;b=2">q</A>"#;
        let (new, n) = rewrite_html(html, &base, Path::new("out/h/index.html"), &known);
        assert_eq!(n, 1);
        assert_eq!(new, r#"<A HREF="q-1234abcd">q</A>"#);
    }

    #[test]
    fn a_page_without_known_links_is_returned_unchanged() {
        let base = Url::parse("http://h/index.html").unwrap();
        let html = "<p>no links <a href=\"x.html\">x</a></p>";
        let (new, n) = rewrite_html(html, &base, Path::new("out/h/index.html"), &HashMap::new());
        assert_eq!((new.as_str(), n), (html, 0));
    }

    #[test]
    fn names_with_spaces_and_symbols_are_escaped_in_a_link() {
        assert_eq!(
            encode_path("a/b-c_d.e~f/index.html"),
            "a/b-c_d.e~f/index.html"
        );
        assert_eq!(
            encode_path("Report 2024 #1.pdf"),
            "Report%202024%20%231.pdf"
        );
        assert_eq!(encode_path("a?b&c%d.html"), "a%3Fb%26c%25d.html");
        assert_eq!(
            encode_path("țară/日本.html"),
            "%C8%9Bar%C4%83/%E6%97%A5%E6%9C%AC.html"
        );

        // and a rewritten page uses it, with `&` doubled for HTML
        let known = known(&[("http://h/a%20b&c.html", "out/h/a b&c.html")]);
        let base = Url::parse("http://h/index.html").unwrap();
        let (new, n) = rewrite_html(
            r#"<a href="a%20b&amp;c.html#top">x</a>"#,
            &base,
            Path::new("out/h/index.html"),
            &known,
        );
        assert_eq!(n, 1);
        assert_eq!(new, r#"<a href="a%20b%26c.html#top">x</a>"#);
    }

    #[test]
    fn srcset_meta_refresh_and_css_are_rewritten() {
        let known = known(&[
            ("http://h/dir/a.png", "out/h/dir/a.png"),
            ("http://h/dir/a@2x.png", "out/h/dir/a@2x.png"),
            ("http://h/dir/next.html", "out/h/dir/next.html"),
            ("http://h/img/bg.png", "out/h/img/bg.png"),
            ("http://h/dir/hero.jpg", "out/h/dir/hero.jpg"),
        ]);
        let base = Url::parse("http://h/dir/index.html").unwrap();
        let html = r#"<meta http-equiv="refresh" content="3; url=next.html">
            <meta name="x" content="url=next.html">
            <style>body { background: url("/img/bg.png") } @import "missing.css";</style>
            <div style="background:url(hero.jpg)"></div>
            <img src="a.png" srcset="a.png 1x, a@2x.png 2x, other.png 3x">"#;
        let (new, n) = rewrite_html(html, &base, Path::new("out/h/dir/index.html"), &known);
        assert_eq!(n, 6, "{new}");
        assert!(new.contains(r#"content="3; url=next.html""#), "{new}");
        // an unrelated meta tag is not a link
        assert!(new.contains(r#"<meta name="x" content="url=next.html">"#));
        assert!(new.contains(r#"url("../img/bg.png")"#), "{new}");
        assert!(new.contains(r#"@import "missing.css""#), "{new}");
        assert!(new.contains("url(hero.jpg)"), "{new}");
        assert!(
            new.contains(r#"srcset="a.png 1x, a%402x.png 2x, other.png 3x""#),
            "{new}"
        );
    }

    #[test]
    fn links_in_other_folders_get_relative_paths_in_every_construct() {
        let known = known(&[
            ("http://h/img/a.png", "out/h/img/a.png"),
            ("http://h/img/b.png", "out/h/img/b.png"),
            ("http://h/css/main.css", "out/h/css/main.css"),
        ]);
        let base = Url::parse("http://h/pages/p.html").unwrap();
        let html = r#"<img srcset="/img/a.png 1x, /img/b.png 2x">
            <div style='background: url(/img/a.png)'></div>
            <style>@import url(/css/main.css);</style>
            <meta content="0;URL='/css/main.css'" http-equiv="REFRESH">"#;
        let (new, n) = rewrite_html(html, &base, Path::new("out/h/pages/p.html"), &known);
        assert_eq!(n, 5, "{new}");
        assert!(
            new.contains(r#"srcset="../img/a.png 1x, ../img/b.png 2x""#),
            "{new}"
        );
        assert!(new.contains("url(../img/a.png)"), "{new}");
        assert!(new.contains("@import url(../css/main.css)"), "{new}");
        assert!(
            new.contains(r#"content="0;URL='../css/main.css'""#),
            "{new}"
        );
    }

    #[test]
    fn a_css_file_is_rewritten_against_its_own_folder() {
        let known = known(&[
            ("http://h/css/fonts/f.woff2", "out/h/css/fonts/f.woff2"),
            ("http://h/img/bg.png", "out/h/img/bg.png"),
        ]);
        let base = Url::parse("http://h/css/site.css").unwrap();
        let css = "@font-face { src: url(fonts/f.woff2) } a { background: url('../img/bg.png') }\n\
                   b { background: url(http://other/x.png) } c { background: url(data:image/gif;base64,AA) }";
        let (new, n) = rewrite_css(css, &base, Path::new("out/h/css/site.css"), &known);
        assert_eq!(n, 2);
        assert!(new.contains("url(fonts/f.woff2)"), "{new}");
        assert!(new.contains("url('../img/bg.png')"), "{new}");
        assert!(new.contains("url(http://other/x.png)"));
        // no HTML entity handling in a CSS file
        let known = known_one("http://h/q?a=1&b=2", "out/h/q-1");
        let (new, n) = rewrite_css(
            "a{background:url('q?a=1&b=2')}",
            &Url::parse("http://h/s.css").unwrap(),
            Path::new("out/h/s.css"),
            &known,
        );
        assert_eq!((new.as_str(), n), ("a{background:url('q-1')}", 1));
    }

    fn known_one(url: &str, path: &str) -> HashMap<Url, PathBuf> {
        known(&[(url, path)])
    }

    #[test]
    fn a_base_tag_is_removed_and_the_other_links_become_absolute() {
        let known = known(&[("http://cdn/assets/logo.png", "out/cdn/assets/logo.png")]);
        let base = Url::parse("http://h/dir/index.html").unwrap();
        let html = r##"<head><base href="http://cdn/assets/"></head>
            <img src="logo.png"> <a href="doc.pdf?a=1&amp;b=2#p2">d</a>
            <a href="http://h/abs.html">a</a> <a href="mailto:x@y.z">m</a> <a href="#top">t</a>"##;
        let (new, n) = rewrite_html(html, &base, Path::new("out/h/dir/index.html"), &known);
        assert_eq!(n, 1);
        assert!(!new.contains("<base"), "{new}");
        assert!(new.contains(r#"src="../../cdn/assets/logo.png""#), "{new}");
        // what was not downloaded is spelled out, so it still points where it did
        assert!(
            new.contains(r#"href="http://cdn/assets/doc.pdf?a=1&amp;b=2#p2""#),
            "{new}"
        );
        assert!(new.contains(r#"href="http://h/abs.html""#));
        assert!(new.contains("mailto:x@y.z") && new.contains(r##"href="#top""##));
    }

    #[test]
    fn a_page_without_base_keeps_relative_links_it_cannot_resolve() {
        let base = Url::parse("http://h/dir/index.html").unwrap();
        let html = r#"<a href="other.html">o</a> <style>a{b:url(x.png)}</style>"#;
        let (new, n) = rewrite_html(
            html,
            &base,
            Path::new("out/h/dir/index.html"),
            &HashMap::new(),
        );
        assert_eq!((new.as_str(), n), (html, 0));
    }
}
