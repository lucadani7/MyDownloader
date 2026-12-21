//! Append-only crawl journal (JSON Lines) used to resume an interrupted crawl.
//!
//! Each line is one event. The crawler writes `Queued` for every newly discovered URL
//! *before* it writes `Done` for the page it was found on, so after a crash every URL
//! that is not `Done` can safely be fetched again (and every discovered link is known).
//! A truncated last line (crash in the middle of a write) is ignored when replaying.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// First line: the parameters of the crawl. A journal is only reused for the same ones.
    Start {
        url: Url,
        max_depth: u32,
        any_host: bool,
    },
    /// A URL was discovered at the given level.
    Queued { url: Url, level: u32 },
    /// The URL was downloaded and its links (if any) were queued.
    Done { url: Url },
}

pub struct Journal {
    file: File,
}

impl Journal {
    /// Creates the journal, discarding any previous content.
    pub fn create(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        Ok(Journal { file })
    }

    /// Opens an existing journal to keep appending to it.
    pub fn open_append(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Journal { file })
    }

    /// Writes one event as a single line, in one `write` call.
    pub fn append(&mut self, event: &Event) -> io::Result<()> {
        let mut line = serde_json::to_string(event)?;
        line.push('\n');
        self.file.write_all(line.as_bytes())
    }
}

/// What a journal says about an earlier run.
#[derive(Debug, Default)]
pub struct Replayed {
    pub start: Option<(Url, u32, bool)>,
    /// Every discovered URL with its level, in discovery order.
    pub queued: Vec<(Url, u32)>,
    pub done: HashSet<Url>,
}

/// Reads the journal; `Ok(None)` if there is none.
pub fn replay(path: &Path) -> io::Result<Option<Replayed>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };

    let mut replayed = Replayed::default();
    for line in text.lines() {
        let Ok(event) = serde_json::from_str::<Event>(line) else {
            continue;
        };
        match event {
            Event::Start {
                url,
                max_depth,
                any_host,
            } => {
                replayed.start = Some((url, max_depth, any_host));
            }
            Event::Queued { url, level } => replayed.queued.push((url, level)),
            Event::Done { url } => {
                replayed.done.insert(url);
            }
        }
    }
    Ok(Some(replayed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_ignores_truncated_last_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j.jsonl");
        let a = Url::parse("http://example.com/a").unwrap();
        let b = Url::parse("http://example.com/b").unwrap();

        let mut j = Journal::create(&path).unwrap();
        j.append(&Event::Start {
            url: a.clone(),
            max_depth: 2,
            any_host: false,
        })
        .unwrap();
        j.append(&Event::Queued {
            url: a.clone(),
            level: 0,
        })
        .unwrap();
        j.append(&Event::Queued {
            url: b.clone(),
            level: 1,
        })
        .unwrap();
        j.append(&Event::Done { url: a.clone() }).unwrap();
        drop(j);
        // simulate a crash in the middle of writing the next line
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"{\"event\":\"done\",\"url\":\"http://exa")
            .unwrap();

        let r = replay(&path).unwrap().unwrap();
        assert_eq!(r.start, Some((a.clone(), 2, false)));
        assert_eq!(r.queued, vec![(a.clone(), 0), (b.clone(), 1)]);
        assert!(r.done.contains(&a) && !r.done.contains(&b));
    }

    #[test]
    fn missing_journal_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(replay(&dir.path().join("nope")).unwrap().is_none());
    }
}
