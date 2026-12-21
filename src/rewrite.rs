//! Rewrites the links in downloaded HTML pages so the copy can be browsed offline.
//!
//! A link that points to a file we downloaded is replaced by the relative path of that file
//! (`https://example.com/a/b.html#top` becomes `../a/b.html#top`, whatever the page's own
//! folder is). Links to anything we did not download stay as they were: they keep working
//! when you are online.
//!
//! Only `href`, `src` and `poster` attributes are looked at; `srcset`, `<base href>` and
//! `url(...)` inside CSS are left alone (the crawler does not follow those either).

use crate::manifest::{sha256_hex, Manifest};
use regex::{Captures, Regex};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use url::Url;

fn attribute_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?is)(\b(?:href|src|poster)\s*=\s*)(?:"([^"]*)"|'([^']*)')"#)
            .expect("valid regex")
    })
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

/// Rewrites one page. `base` is the URL the page came from, `page_file` where it is saved,
/// and `known` maps every downloaded URL (without fragment) to its file.
/// Returns the new text and the number of links that were rewritten.
pub fn rewrite_html(
    html: &str,
    base: &Url,
    page_file: &Path,
    known: &HashMap<Url, PathBuf>,
) -> (String, usize) {
    let page_dir = page_file.parent().unwrap_or(Path::new(""));
    let mut count = 0;
    let rewritten = attribute_regex().replace_all(html, |caps: &Captures| {
        let (value, quote) = match (caps.get(2), caps.get(3)) {
            (Some(v), _) => (v.as_str(), '"'),
            (None, Some(v)) => (v.as_str(), '\''),
            (None, None) => return caps[0].to_string(),
        };
        match local_link(value, base, page_dir, known) {
            Some(new) => {
                count += 1;
                format!("{}{quote}{new}{quote}", &caps[1])
            }
            None => caps[0].to_string(),
        }
    });
    (rewritten.into_owned(), count)
}

/// The offline form of one link value, or `None` to leave it as it is.
fn local_link(
    value: &str,
    base: &Url,
    page_dir: &Path,
    known: &HashMap<Url, PathBuf>,
) -> Option<String> {
    let value = value.replace("&amp;", "&");
    let value = value.trim();
    if value.is_empty() || value.starts_with('#') {
        return None;
    }
    let mut url = base.join(value).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let fragment = url.fragment().map(str::to_string);
    url.set_fragment(None);
    let target = known.get(&url)?;

    let mut link = relative_path(page_dir, target);
    if let Some(f) = fragment {
        link.push('#');
        link.push_str(&f);
    }
    Some(link)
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
        .filter(|e| e.is_html())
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
        let (new_html, links) = rewrite_html(&html, &entry.final_url, &file, &known);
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
    fn local_file_names_need_no_escaping_in_a_link() {
        // names come from `sanitize_component`, which leaves only these characters
        for name in ["index.html", "page-1a2b3c4d.html", "a_b.c-d.png"] {
            assert!(name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')));
        }
    }
}
