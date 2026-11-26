//! Log lines for the web page. Every line still goes to stderr (CLI output,
//! systemd journal); `serve` also keeps the last `CAP` lines in memory and
//! in `.jspf-sync-log.jsonl` so the Logs tab and playlist pages can show them.
//!
//! The runner tags lines with the playlist being synced through the
//! `SOURCE` task-local, so code deep in the sync doesn't need to know it.
//! Album work (album jobs, filling incomplete albums) tags its lines with
//! `album:<name>` (see `album_source`) so the Logs tab can tell them apart.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Log file name, next to the other `.jspf-sync-*` files.
pub const FILE_NAME: &str = ".jspf-sync-log.jsonl";
/// Lines kept in memory and in the file.
pub const CAP: usize = 5000;

tokio::task_local! {
    /// Source URL of the playlist being synced in this task, or an
    /// `album:` source for album work.
    pub static SOURCE: String;
}

/// Prefix of `SOURCE` values for album work rather than a playlist.
pub const ALBUM_PREFIX: &str = "album:";

/// `SOURCE` value for album work, shown on the Logs tab as `name`.
pub fn album_source(name: &str) -> String {
    format!("{ALBUM_PREFIX}{name}")
}

/// What kind of work a line came from, for the Logs tab's filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A playlist's sync (source is a playlist URL).
    Playlist,
    /// Album jobs and incomplete-album fills (source starts with `album:`).
    Album,
}

impl Kind {
    /// Parse "playlist" / "album".
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "playlist" => Some(Self::Playlist),
            "album" => Some(Self::Album),
            _ => None,
        }
    }

    /// Whether a line with `source` is this kind. Untagged lines are neither.
    pub(crate) fn matches(self, source: Option<&str>) -> bool {
        match (self, source) {
            (_, None) => false,
            (Self::Album, Some(s)) => s.starts_with(ALBUM_PREFIX),
            (Self::Playlist, Some(s)) => !s.starts_with(ALBUM_PREFIX),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Info,
    Warn,
    Error,
}

impl Level {
    /// Parse "info" / "warn" / "error".
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "info" => Some(Self::Info),
            "warn" => Some(Self::Warn),
            "error" => Some(Self::Error),
            _ => None,
        }
    }
}

/// One log line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Increases by one per line; the page tails with `since`.
    pub id: u64,
    /// Unix seconds.
    pub at: u64,
    pub level: Level,
    /// Playlist source URL, when the line came from a playlist's sync.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub msg: String,
}

/// What `query` should return.
#[derive(Debug, Default, Clone)]
pub struct Filter {
    /// Only lines with an id above this.
    pub since: Option<u64>,
    pub source: Option<String>,
    /// Only lines from playlist syncs, or only from album work.
    pub kind: Option<Kind>,
    /// Only lines at this level or worse.
    pub level: Option<Level>,
    /// Case-insensitive substring of the message.
    pub text: Option<String>,
    /// Keep at most this many (the newest).
    pub limit: usize,
}

/// The in-memory ring plus the optional file.
#[derive(Debug, Default)]
pub struct Log {
    entries: VecDeque<Entry>,
    next_id: u64,
    file: Option<PathBuf>,
    /// Lines appended to the file since it was last trimmed.
    appended: usize,
}

impl Log {
    /// A log that keeps lines in `file`, loading what's already there.
    pub fn with_file(file: &Path) -> Result<Self> {
        let mut log = Log {
            file: Some(file.to_path_buf()),
            ..Log::default()
        };
        match std::fs::read_to_string(file) {
            Ok(text) => {
                for line in text.lines().filter(|l| !l.trim().is_empty()) {
                    // A torn last line from a crash is skipped, not fatal.
                    if let Ok(e) = serde_json::from_str::<Entry>(line) {
                        log.next_id = log.next_id.max(e.id + 1);
                        log.entries.push_back(e);
                    }
                }
                while log.entries.len() > CAP {
                    log.entries.pop_front();
                }
                log.rewrite()?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("reading {}", file.display())),
        }
        Ok(log)
    }

    /// Add a line, dropping the oldest past `CAP`.
    pub fn push(&mut self, at: u64, level: Level, source: Option<String>, msg: String) -> &Entry {
        let entry = Entry {
            id: self.next_id,
            at,
            level,
            source,
            msg,
        };
        self.next_id += 1;
        if let Some(path) = &self.file {
            let appended = serde_json::to_string(&entry).ok().and_then(|line| {
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .ok()?;
                writeln!(f, "{line}").ok()
            });
            if appended.is_none() {
                eprintln!("warning: could not write {}", path.display());
            }
            self.appended += 1;
        }
        self.entries.push_back(entry);
        while self.entries.len() > CAP {
            self.entries.pop_front();
        }
        // Keep the file from growing without bound.
        if self.appended >= CAP {
            if let Err(e) = self.rewrite() {
                eprintln!("warning: {e:#}");
            }
        }
        self.entries.back().expect("just pushed")
    }

    /// Write the file from memory (drops lines past `CAP`).
    fn rewrite(&mut self) -> Result<()> {
        self.appended = 0;
        let Some(path) = &self.file else {
            return Ok(());
        };
        let mut text = String::new();
        for e in &self.entries {
            text.push_str(&serde_json::to_string(e)?);
            text.push('\n');
        }
        std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
    }

    /// Lines matching `f`, oldest first.
    pub fn query(&self, f: &Filter) -> Vec<Entry> {
        let needle = f.text.as_ref().map(|t| t.to_lowercase());
        let mut out: Vec<Entry> = self
            .entries
            .iter()
            .filter(|e| f.since.is_none_or(|s| e.id > s))
            .filter(|e| {
                f.source
                    .as_ref()
                    .is_none_or(|s| e.source.as_ref() == Some(s))
            })
            .filter(|e| f.kind.is_none_or(|k| k.matches(e.source.as_deref())))
            .filter(|e| f.level.is_none_or(|l| e.level >= l))
            .filter(|e| {
                needle
                    .as_ref()
                    .is_none_or(|n| e.msg.to_lowercase().contains(n))
            })
            .cloned()
            .collect();
        if f.limit > 0 && out.len() > f.limit {
            out.drain(..out.len() - f.limit);
        }
        out
    }

    /// Id of the newest line, if any.
    pub fn last_id(&self) -> Option<u64> {
        self.entries.back().map(|e| e.id)
    }
}

fn global() -> &'static Mutex<Log> {
    static LOG: OnceLock<Mutex<Log>> = OnceLock::new();
    LOG.get_or_init(|| Mutex::new(Log::default()))
}

/// Keep lines in `file` from now on (called by `serve`).
pub fn init(file: &Path) -> Result<()> {
    let log = Log::with_file(file)?;
    *global().lock().unwrap_or_else(|e| e.into_inner()) = log;
    Ok(())
}

/// Run `f` with the global log locked.
pub fn with<T>(f: impl FnOnce(&mut Log) -> T) -> T {
    f(&mut global().lock().unwrap_or_else(|e| e.into_inner()))
}

/// Print a line to stderr and record it, tagged with the current `SOURCE`.
pub fn write(level: Level, msg: String) {
    eprintln!("{msg}");
    let source = SOURCE.try_with(|s| s.clone()).ok();
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    with(|l| {
        l.push(at, level, source, msg);
    });
}

/// Log an info line (`format!` syntax).
#[macro_export]
macro_rules! logi { ($($t:tt)*) => { $crate::log::write($crate::log::Level::Info, format!($($t)*)) } }
/// Log a warning (`format!` syntax).
#[macro_export]
macro_rules! logw { ($($t:tt)*) => { $crate::log::write($crate::log::Level::Warn, format!($($t)*)) } }
/// Log an error (`format!` syntax).
#[macro_export]
macro_rules! loge { ($($t:tt)*) => { $crate::log::write($crate::log::Level::Error, format!($($t)*)) } }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_drops_the_oldest_past_the_cap() {
        let mut log = Log::default();
        for i in 0..CAP + 10 {
            log.push(1, Level::Info, None, format!("line {i}"));
        }
        let all = log.query(&Filter::default());
        assert_eq!(all.len(), CAP);
        assert_eq!(all[0].msg, "line 10");
        assert_eq!(log.last_id(), Some((CAP + 9) as u64));
    }

    #[test]
    fn query_filters_by_since_source_level_text_and_limit() {
        let mut log = Log::default();
        log.push(1, Level::Info, Some("a".into()), "Syncing A".into());
        log.push(1, Level::Warn, Some("b".into()), "slskd slow".into());
        log.push(1, Level::Error, Some("a".into()), "beets failed".into());
        log.push(1, Level::Info, None, "round done".into());

        let ids = |f: Filter| log.query(&f).iter().map(|e| e.id).collect::<Vec<_>>();
        assert_eq!(
            ids(Filter {
                since: Some(1),
                ..Filter::default()
            }),
            vec![2, 3]
        );
        assert_eq!(
            ids(Filter {
                source: Some("a".into()),
                ..Filter::default()
            }),
            vec![0, 2]
        );
        assert_eq!(
            ids(Filter {
                level: Some(Level::Warn),
                ..Filter::default()
            }),
            vec![1, 2]
        );
        assert_eq!(
            ids(Filter {
                text: Some("BEETS".into()),
                ..Filter::default()
            }),
            vec![2]
        );
        assert_eq!(
            ids(Filter {
                limit: 2,
                ..Filter::default()
            }),
            vec![2, 3]
        );
    }

    #[test]
    fn query_filters_by_kind() {
        let mut log = Log::default();
        log.push(
            1,
            Level::Info,
            Some("https://x/a.jspf".into()),
            "playlist".into(),
        );
        log.push(
            1,
            Level::Info,
            Some(album_source("Some Album")),
            "album job".into(),
        );
        log.push(1, Level::Info, None, "round done".into());
        let ids = |k| {
            log.query(&Filter {
                kind: Some(k),
                ..Filter::default()
            })
            .iter()
            .map(|e| e.id)
            .collect::<Vec<_>>()
        };
        assert_eq!(ids(Kind::Playlist), vec![0]);
        assert_eq!(ids(Kind::Album), vec![1]);
        assert_eq!(Kind::parse("album"), Some(Kind::Album));
        assert_eq!(Kind::parse("nope"), None);
    }

    #[test]
    fn file_is_reloaded_and_ids_continue() {
        let dir = std::env::temp_dir().join(format!("jspf-log-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        let _ = std::fs::remove_file(&path);
        {
            let mut log = Log::with_file(&path).unwrap();
            log.push(5, Level::Info, Some("x".into()), "one".into());
            log.push(6, Level::Warn, None, "two".into());
        }
        // A torn line is ignored.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"id\":")
            .unwrap();
        let mut log = Log::with_file(&path).unwrap();
        assert_eq!(log.query(&Filter::default()).len(), 2);
        assert_eq!(log.push(7, Level::Info, None, "three".into()).id, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn lines_are_tagged_with_the_task_source() {
        SOURCE
            .scope("https://x/tagged.jspf".into(), async {
                write(Level::Info, "tagged line".into())
            })
            .await;
        write(Level::Info, "untagged line".into());
        let tagged = with(|l| {
            l.query(&Filter {
                source: Some("https://x/tagged.jspf".into()),
                ..Filter::default()
            })
        });
        assert_eq!(tagged.len(), 1);
        assert_eq!(tagged[0].msg, "tagged line");
    }
}
