//! The manifest: what is in the output directory, and how it got there.
//!
//! For every file the crawler saves, one line of JSON (`MANIFEST_FILE`, JSON Lines) records
//!
//!   * where it came from (`url`, and `final_url` after redirects) and where it is (`path`,
//!     relative to the output directory),
//!   * its size and SHA-256, so the files can be checked later (`verify`),
//!   * the validators the server sent (`etag`, `last_modified`), so a later `--sync` run can
//!     ask "has this changed?" and get a short `304 Not Modified` instead of the whole file,
//!   * for HTML pages, the links found in them, so a `304` page can still be followed.
//!
//! The file is only ever appended to (a crash can at worst cut the last line, which is
//! ignored), and the last line for a URL wins. It is rewritten compactly at the end of a crawl.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use url::Url;

/// Name of the manifest, created inside the output directory.
pub const MANIFEST_FILE: &str = ".mydownloader-files.jsonl";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The URL that was requested.
    pub url: Url,
    /// The URL that answered (after redirects); links in the page are relative to it.
    pub final_url: Url,
    /// The saved file, relative to the output directory, with `/` as separator.
    pub path: String,
    pub size: u64,
    /// SHA-256 of the file as downloaded, in lowercase hex.
    pub sha256: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
    /// Seconds since the Unix epoch.
    pub fetched_at: u64,
    /// For HTML pages: every link found in the page.
    #[serde(default)]
    pub links: Vec<Url>,
    /// SHA-256 of the file after its links were rewritten for offline browsing. The file is
    /// then expected to match this instead of `sha256`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewritten_sha256: Option<String>,
}

impl Entry {
    /// The hash the file on disk should have right now.
    pub fn expected_sha256(&self) -> &str {
        self.rewritten_sha256.as_deref().unwrap_or(&self.sha256)
    }

    /// Where the file is, given the output directory.
    pub fn file_in(&self, out: &Path) -> PathBuf {
        let mut path = out.to_path_buf();
        path.extend(self.path.split('/'));
        path
    }

    /// A style sheet: its `url(...)` and `@import` links can be followed and rewritten too.
    pub fn is_css(&self) -> bool {
        match &self.content_type {
            Some(ct) => ct.to_ascii_lowercase().contains("text/css"),
            None => self.path.ends_with(".css"),
        }
    }

    pub fn is_html(&self) -> bool {
        match &self.content_type {
            Some(ct) => {
                let ct = ct.to_ascii_lowercase();
                ct.contains("text/html") || ct.contains("application/xhtml")
            }
            None => self.path.ends_with(".html") || self.path.ends_with(".htm"),
        }
    }
}

pub struct Manifest {
    path: PathBuf,
    entries: HashMap<Url, Entry>,
    file: File,
}

impl Manifest {
    /// Opens (or creates) the manifest of an output directory and reads what is in it.
    pub fn open(out: &Path) -> io::Result<Self> {
        let path = out.join(MANIFEST_FILE);
        let entries = read_entries(&path)?;
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Manifest {
            path,
            entries,
            file,
        })
    }

    pub fn get(&self, url: &Url) -> Option<&Entry> {
        self.entries.get(url)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// All entries, sorted by URL.
    pub fn entries(&self) -> Vec<&Entry> {
        let mut all: Vec<&Entry> = self.entries.values().collect();
        all.sort_by(|a, b| a.url.as_str().cmp(b.url.as_str()));
        all
    }

    /// Remembers an entry (replacing an older one for the same URL) and appends it to the file.
    pub fn record(&mut self, entry: Entry) -> io::Result<()> {
        let mut line = serde_json::to_string(&entry)?;
        line.push('\n');
        self.file.write_all(line.as_bytes())?;
        self.entries.insert(entry.url.clone(), entry);
        Ok(())
    }

    /// Rewrites the file with one line per URL (the appended history is no longer needed).
    pub fn compact(&mut self) -> io::Result<()> {
        let tmp = self.path.with_extension("jsonl.tmp");
        {
            let mut out = io::BufWriter::new(File::create(&tmp)?);
            for entry in self.entries() {
                let mut line = serde_json::to_string(entry)?;
                line.push('\n');
                out.write_all(line.as_bytes())?;
            }
            out.flush()?;
        }
        fs::rename(&tmp, &self.path)?;
        self.file = OpenOptions::new().append(true).open(&self.path)?;
        Ok(())
    }
}

/// Reads a manifest file; a missing file is an empty manifest, unreadable lines are skipped.
fn read_entries(path: &Path) -> io::Result<HashMap<Url, Entry>> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(e) => return Err(e),
    };
    let mut entries = HashMap::new();
    for line in text.lines() {
        if let Ok(entry) = serde_json::from_str::<Entry>(line) {
            entries.insert(entry.url.clone(), entry);
        }
    }
    Ok(entries)
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// SHA-256 of some bytes, as lowercase hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// SHA-256 of a file, as lowercase hex. Reads it in pieces, so any size is fine.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

/// Is this a SHA-256 written as 64 hex digits (any case)?
pub fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Seconds since the Unix epoch.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The result of checking an output directory against its manifest.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct VerifyReport {
    /// Files listed in the manifest.
    pub checked: usize,
    /// Files whose content matches.
    pub ok: usize,
    /// Files that exist but whose content differs from what was recorded.
    pub changed: Vec<String>,
    /// Files that are in the manifest but no longer on disk.
    pub missing: Vec<String>,
}

impl VerifyReport {
    pub fn is_clean(&self) -> bool {
        self.changed.is_empty() && self.missing.is_empty()
    }
}

/// Re-hashes every file listed in the manifest of `out`.
pub fn verify(out: &Path) -> io::Result<VerifyReport> {
    let entries = read_entries(&out.join(MANIFEST_FILE))?;
    let mut sorted: Vec<&Entry> = entries.values().collect();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));

    let mut report = VerifyReport::default();
    for entry in sorted {
        report.checked += 1;
        match sha256_file(&entry.file_in(out)) {
            Ok(hash) if hash == entry.expected_sha256() => report.ok += 1,
            Ok(_) => report.changed.push(entry.path.clone()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                report.missing.push(entry.path.clone())
            }
            Err(e) => return Err(e),
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(url: &str, path: &str, body: &[u8]) -> Entry {
        let url = Url::parse(url).unwrap();
        Entry {
            final_url: url.clone(),
            url,
            path: path.to_string(),
            size: body.len() as u64,
            sha256: sha256_hex(body),
            etag: Some("\"v1\"".to_string()),
            last_modified: None,
            content_type: Some("text/html".to_string()),
            fetched_at: 1,
            links: Vec::new(),
            rewritten_sha256: None,
        }
    }

    #[test]
    fn sha256_matches_the_published_test_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // a file bigger than the read buffer gives the same answer as hashing it in memory
        let dir = tempfile::tempdir().unwrap();
        let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let path = dir.path().join("big.bin");
        fs::write(&path, &big).unwrap();
        assert_eq!(sha256_file(&path).unwrap(), sha256_hex(&big));
    }

    #[test]
    fn sha256_text_check() {
        assert!(is_sha256_hex(&sha256_hex(b"x")));
        assert!(is_sha256_hex(&sha256_hex(b"x").to_uppercase()));
        assert!(!is_sha256_hex("abc"));
        assert!(!is_sha256_hex(&"g".repeat(64)));
    }

    #[test]
    fn entries_survive_a_restart_and_the_last_line_wins() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = Manifest::open(dir.path()).unwrap();
        assert!(m.is_empty());
        m.record(entry("http://h/a.html", "h/a.html", b"one"))
            .unwrap();
        m.record(entry("http://h/b.bin", "h/b.bin", b"bee"))
            .unwrap();
        m.record(entry("http://h/a.html", "h/a.html", b"two"))
            .unwrap();
        drop(m);

        let m = Manifest::open(dir.path()).unwrap();
        assert_eq!(m.len(), 2);
        let a = m.get(&Url::parse("http://h/a.html").unwrap()).unwrap();
        assert_eq!(a.sha256, sha256_hex(b"two"));
        assert_eq!(a.size, 3);
    }

    #[test]
    fn a_cut_last_line_and_garbage_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = Manifest::open(dir.path()).unwrap();
        m.record(entry("http://h/a.html", "h/a.html", b"one"))
            .unwrap();
        drop(m);
        let path = dir.path().join(MANIFEST_FILE);
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str("not json at all\n{\"url\":\"http://h/b\",\"final");
        fs::write(&path, text).unwrap();

        let m = Manifest::open(dir.path()).unwrap();
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn compact_keeps_one_line_per_url() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = Manifest::open(dir.path()).unwrap();
        for i in 0..5 {
            m.record(entry(
                "http://h/a.html",
                "h/a.html",
                format!("v{i}").as_bytes(),
            ))
            .unwrap();
        }
        m.compact().unwrap();
        let lines = fs::read_to_string(dir.path().join(MANIFEST_FILE))
            .unwrap()
            .lines()
            .count();
        assert_eq!(lines, 1);
        // still appendable after compacting
        m.record(entry("http://h/c.bin", "h/c.bin", b"c")).unwrap();
        assert_eq!(Manifest::open(dir.path()).unwrap().len(), 2);
    }

    #[test]
    fn verify_finds_changed_and_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("h")).unwrap();
        let mut m = Manifest::open(dir.path()).unwrap();
        for (name, body) in [("a.bin", &b"aaa"[..]), ("b.bin", b"bbb"), ("c.bin", b"ccc")] {
            fs::write(dir.path().join("h").join(name), body).unwrap();
            m.record(entry(
                &format!("http://h/{name}"),
                &format!("h/{name}"),
                body,
            ))
            .unwrap();
        }
        drop(m);
        assert!(verify(dir.path()).unwrap().is_clean());

        fs::write(dir.path().join("h/b.bin"), b"tampered").unwrap();
        fs::remove_file(dir.path().join("h/c.bin")).unwrap();
        let report = verify(dir.path()).unwrap();
        assert_eq!(report.checked, 3);
        assert_eq!(report.ok, 1);
        assert_eq!(report.changed, ["h/b.bin"]);
        assert_eq!(report.missing, ["h/c.bin"]);
        assert!(!report.is_clean());
    }

    #[test]
    fn a_rewritten_file_is_checked_against_its_rewritten_hash() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("h")).unwrap();
        fs::write(dir.path().join("h/p.html"), b"rewritten").unwrap();
        let mut e = entry("http://h/p.html", "h/p.html", b"original");
        e.rewritten_sha256 = Some(sha256_hex(b"rewritten"));
        let mut m = Manifest::open(dir.path()).unwrap();
        m.record(e).unwrap();
        drop(m);
        assert!(verify(dir.path()).unwrap().is_clean());
    }

    #[test]
    fn file_in_joins_the_relative_path() {
        let e = entry("http://h/x/y.bin", "h/x/y.bin", b"");
        assert_eq!(e.file_in(Path::new("out")), Path::new("out/h/x/y.bin"));
    }
}
