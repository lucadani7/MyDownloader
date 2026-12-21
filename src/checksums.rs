//! Lists of expected SHA-256 sums, in the format of the `sha256sum` tool (`SHA256SUMS` files):
//!
//! ```text
//! # comments and blank lines are ignored
//! 3a7bd3e2360a3d29eea436fcfb7e44c735d117c42d1c1835420b6b9942dd4f1b  ubuntu.iso
//! 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08 *tool/app.tar.gz
//! SHA256 (notes.txt) = 2c26b46b68ffc68ff99b453c1d30413413422d706483bfa0f98a5e886266e7ae
//! ```
//!
//! A downloaded URL is matched with an entry by the end of its path: the entry `app.tar.gz`
//! fits `/any/dir/app.tar.gz`, and `tool/app.tar.gz` only fits a path that ends with those two
//! segments. When several entries fit, the longest one wins. A file with no entry is not
//! checked.

use crate::http::Client;
use crate::manifest::is_sha256_hex;
use anyhow::{bail, Context, Result};
use url::Url;

/// Expected checksums, by file name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Checksums {
    /// (name without leading `./` or `/`, lowercase hex)
    entries: Vec<(String, String)>,
}

impl Checksums {
    /// Reads the text of a checksums file. A line that is neither a comment nor a valid entry
    /// is an error (a typo in a checksums file should not be skipped silently), and so is a
    /// file without any entry.
    pub fn parse(text: &str) -> Result<Checksums, String> {
        let mut entries = Vec::new();
        for (index, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (hash, name) = parse_line(line)
                .ok_or_else(|| format!("line {}: not a SHA-256 entry: {line}", index + 1))?;
            entries.push((normalize(name), hash.to_ascii_lowercase()));
        }
        if entries.is_empty() {
            return Err("no checksums found".to_string());
        }
        Ok(Checksums { entries })
    }

    /// How many entries there are.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The expected SHA-256 (lowercase hex) of the file at `url`, if the list has one.
    pub fn lookup(&self, url: &Url) -> Option<&str> {
        let path = percent_decode(url.path());
        let path = path.trim_start_matches('/');
        self.entries
            .iter()
            .filter(|(name, _)| ends_with_path(path, name))
            .max_by_key(|(name, _)| name.len())
            .map(|(_, hash)| hash.as_str())
    }
}

/// Loads a checksums list from a local file, or from an `http://` or `https://` address.
pub async fn load(source: &str, client: &Client) -> Result<Checksums> {
    let text = if source.starts_with("http://") || source.starts_with("https://") {
        let url = Url::parse(source).with_context(|| format!("not a valid URL: {source}"))?;
        let resp = client
            .get(url)
            .send()
            .await
            .with_context(|| format!("cannot fetch the checksums from {source}"))?;
        if !resp.status().is_success() {
            bail!(
                "cannot fetch the checksums from {source}: {}",
                resp.status()
            );
        }
        resp.text()
            .await
            .with_context(|| format!("cannot read the checksums from {source}"))?
    } else {
        tokio::fs::read_to_string(source)
            .await
            .with_context(|| format!("cannot read the checksums file {source}"))?
    };
    Checksums::parse(&text).map_err(|e| anyhow::anyhow!("{source}: {e}"))
}

/// `HASH  name`, `HASH *name` or `SHA256 (name) = HASH`.
fn parse_line(line: &str) -> Option<(&str, &str)> {
    if let Some(rest) = line.strip_prefix("SHA256 (") {
        let (name, hash) = rest.split_once(") = ")?;
        let hash = hash.trim();
        return (is_sha256_hex(hash) && !name.is_empty()).then_some((hash, name));
    }
    let (hash, rest) = line.split_once(char::is_whitespace)?;
    // the text mode puts a space before the name, the binary mode a `*`
    let name = rest
        .trim_start()
        .strip_prefix('*')
        .unwrap_or(rest.trim_start());
    (is_sha256_hex(hash) && !name.is_empty()).then_some((hash, name))
}

fn normalize(name: &str) -> String {
    let name = name.replace('\\', "/");
    let mut name = name.as_str();
    while let Some(rest) = name.strip_prefix("./").or_else(|| name.strip_prefix('/')) {
        name = rest;
    }
    name.to_string()
}

/// Does `path` equal `name`, or end with `/name`?
fn ends_with_path(path: &str, name: &str) -> bool {
    path == name
        || path
            .strip_suffix(name)
            .is_some_and(|before| before.ends_with('/'))
}

/// `%20` -> ` `. Anything that is not valid UTF-8 afterwards is replaced, not rejected.
pub(crate) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let pair = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(pair, 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "3a7bd3e2360a3d29eea436fcfb7e44c735d117c42d1c1835420b6b9942dd4f1b";
    const B: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
    const C: &str = "2c26b46b68ffc68ff99b453c1d30413413422d706483bfa0f98a5e886266e7ae";

    fn url(path: &str) -> Url {
        Url::parse(&format!("http://example.com{path}")).unwrap()
    }

    #[test]
    fn reads_all_three_line_styles_and_skips_comments() {
        let text = format!(
            "# release 1.0\n\n{A}  ubuntu.iso\n{}  *tool/app.tar.gz\nSHA256 (notes.txt) = {C}\n",
            B.to_ascii_uppercase()
        );
        let sums = Checksums::parse(&text).unwrap();
        assert_eq!(sums.len(), 3);
        assert_eq!(sums.lookup(&url("/ubuntu.iso")), Some(A));
        assert_eq!(sums.lookup(&url("/x/tool/app.tar.gz")), Some(B)); // stored in lowercase
        assert_eq!(sums.lookup(&url("/notes.txt")), Some(C));
    }

    #[test]
    fn a_name_matches_whole_path_segments_only() {
        let sums = Checksums::parse(&format!("{A}  app.tar.gz\n{B}  tool/app.tar.gz")).unwrap();
        // the more specific entry wins
        assert_eq!(sums.lookup(&url("/pub/tool/app.tar.gz")), Some(B));
        assert_eq!(sums.lookup(&url("/pub/other/app.tar.gz")), Some(A));
        assert_eq!(sums.lookup(&url("/app.tar.gz")), Some(A));
        // a longer file name that merely ends the same way is another file
        assert_eq!(sums.lookup(&url("/myapp.tar.gz")), None);
        assert_eq!(sums.lookup(&url("/app.tar.gz.sig")), None);
        // query and fragment do not matter, a directory URL has no entry
        assert_eq!(sums.lookup(&url("/app.tar.gz?mirror=2#x")), Some(A));
        assert_eq!(sums.lookup(&url("/")), None);
    }

    #[test]
    fn names_with_dots_slashes_and_encoded_characters() {
        let sums = Checksums::parse(&format!("{A}  ./my file.zip\n{B}  /abs/b.bin")).unwrap();
        assert_eq!(sums.lookup(&url("/dl/my%20file.zip")), Some(A));
        assert_eq!(sums.lookup(&url("/abs/b.bin")), Some(B));
        assert_eq!(sums.lookup(&url("/x/abs/b.bin")), Some(B));
    }

    #[test]
    fn crlf_line_endings_are_fine() {
        let sums = Checksums::parse(&format!("{A}  a.bin\r\n{B}  b.bin\r\n")).unwrap();
        assert_eq!(sums.len(), 2);
        assert_eq!(sums.lookup(&url("/b.bin")), Some(B));
    }

    #[test]
    fn a_bad_line_is_an_error_with_its_number() {
        let err =
            Checksums::parse(&format!("{A}  ok.bin\nnot a checksum  file.bin\n")).unwrap_err();
        assert!(err.starts_with("line 2:"), "{err}");
        // a hash that is too short, a missing name, an MD5 instead of a SHA-256
        assert!(Checksums::parse("abc  file.bin").is_err());
        assert!(Checksums::parse(A).is_err());
        assert!(Checksums::parse("d41d8cd98f00b204e9800998ecf8427e  file.bin").is_err());
    }

    #[test]
    fn a_file_without_entries_is_an_error() {
        assert!(Checksums::parse("").is_err());
        assert!(Checksums::parse("# nothing here\n\n").is_err());
        assert!(Checksums::default().is_empty());
    }

    #[test]
    fn percent_decoding_leaves_bad_escapes_alone() {
        assert_eq!(percent_decode("/a%20b"), "/a b");
        assert_eq!(percent_decode("/100%"), "/100%");
        assert_eq!(percent_decode("/%zz%4"), "/%zz%4");
        assert_eq!(percent_decode("/%C3%A9"), "/é");
    }
}
