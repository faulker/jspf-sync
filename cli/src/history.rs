//! Past downloads, for the Downloads page. `serve` keeps them in
//! `.jspf-sync-downloads.jsonl`: a line when a download starts and another
//! when it ends (the last line of an id wins), so one cut short by a crash is
//! still known about.

use crate::active::{Active, Outcome};
use crate::log::Kind;
use anyhow::{Context, Result};
use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

/// File name, next to the other `.jspf-sync-*` files.
pub const FILE_NAME: &str = ".jspf-sync-downloads.jsonl";
/// Finished downloads kept.
pub const CAP: usize = 2000;

/// Which downloads to list.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub outcome: Option<Outcome>,
    pub kind: Option<Kind>,
    /// Unix seconds; ones that ended earlier are left out.
    pub since: Option<u64>,
    /// Words to find in the label, peer, reason, source or file names, ignoring case.
    pub text: Option<String>,
    /// Playlist titles by source URL, searched by `text` too.
    pub titles: BTreeMap<String, String>,
}

/// Finished downloads, oldest first, and their file.
#[derive(Debug, Default)]
pub struct History {
    done: VecDeque<Active>,
    file: Option<PathBuf>,
    /// Lines appended since the file was last rewritten.
    appended: usize,
}

impl History {
    /// Load `file` (missing is empty) and keep the history there. Downloads
    /// that never ended are recorded as failed at `now`.
    pub fn with_file(file: &Path, now: u64) -> Result<Self> {
        let text = match std::fs::read_to_string(file) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", file.display())),
        };
        let mut by_id: BTreeMap<u64, Active> = BTreeMap::new();
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            // A torn last line from a crash is skipped, not fatal.
            if let Ok(a) = serde_json::from_str::<Active>(line) {
                by_id.insert(a.id, a);
            }
        }
        for a in by_id.values_mut().filter(|a| a.outcome.is_none()) {
            a.outcome = Some(Outcome::Failed);
            a.detail = Some(crate::active::SERVER_STOPPED.into());
            a.finished_at = Some(now);
        }
        let mut done: Vec<Active> = by_id.into_values().collect();
        done.sort_by_key(|a| (a.finished_at, a.id));
        let mut history = Self {
            done: done.into(),
            file: Some(file.to_path_buf()),
            appended: 0,
        };
        history.trim();
        if !text.is_empty() {
            history.rewrite(&[])?;
        }
        Ok(history)
    }

    /// The highest id used.
    fn last_id(&self) -> u64 {
        self.done.iter().map(|a| a.id).max().unwrap_or(0)
    }

    /// Drop the oldest past `CAP`.
    fn trim(&mut self) {
        while self.done.len() > CAP {
            self.done.pop_front();
        }
    }

    /// Append one line to the file, if there is one.
    fn append(&mut self, a: &Active) {
        let Some(path) = &self.file else { return };
        let wrote = serde_json::to_string(a)
            .map_err(anyhow::Error::from)
            .and_then(|line| {
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)?;
                writeln!(f, "{line}").map_err(Into::into)
            });
        if let Err(e) = wrote {
            eprintln!("warning: could not write {}: {e:#}", path.display());
        }
        self.appended += 1;
    }

    /// Write the file from memory, plus the still `running` downloads.
    fn rewrite(&mut self, running: &[Active]) -> Result<()> {
        self.appended = 0;
        let Some(path) = &self.file else {
            return Ok(());
        };
        let mut text = String::new();
        for a in self.done.iter().chain(running) {
            text.push_str(&serde_json::to_string(a)?);
            text.push('\n');
        }
        std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
    }

    /// Note a finished download. `running` are the ones still going, kept
    /// when the file is compacted.
    fn add(&mut self, a: Active, running: impl FnOnce() -> Vec<Active>) {
        self.append(&a);
        self.done.push_back(a);
        self.trim();
        if self.appended >= CAP * 2 {
            if let Err(e) = self.rewrite(&running()) {
                eprintln!("warning: {e:#}");
            }
        }
    }

    /// Forget the finished downloads with `outcome`, or all of them, keeping
    /// the still `running` ones in the file. Nothing is forgotten when the
    /// file can't be written. Returns how many went.
    fn clear(&mut self, outcome: Option<Outcome>, running: &[Active]) -> Result<usize> {
        let before = self.done.clone();
        self.done
            .retain(|a| outcome.is_some_and(|o| a.outcome != Some(o)));
        if let Err(e) = self.rewrite(running) {
            self.done = before;
            return Err(e);
        }
        Ok(before.len() - self.done.len())
    }

    /// How many finished downloads there are per outcome.
    fn kept(&self) -> BTreeMap<Outcome, usize> {
        let mut counts = BTreeMap::new();
        for o in self.done.iter().filter_map(|a| a.outcome) {
            *counts.entry(o).or_insert(0) += 1;
        }
        counts
    }

    /// Downloads matching `f`, newest first, and how many match per outcome
    /// when its `outcome` is ignored.
    pub fn query(&self, f: &Filter) -> (Vec<Active>, BTreeMap<Outcome, usize>) {
        let mut counts = BTreeMap::new();
        let mut out = Vec::new();
        for a in self.done.iter().rev().filter(|a| f.matches(a)) {
            let Some(o) = a.outcome else { continue };
            *counts.entry(o).or_insert(0) += 1;
            if f.outcome.is_none_or(|want| want == o) {
                out.push(a.clone());
            }
        }
        (out, counts)
    }
}

impl Filter {
    /// Whether `a` passes everything but the outcome.
    pub fn matches(&self, a: &Active) -> bool {
        let text = self.text.as_deref().unwrap_or("").to_lowercase();
        let hay = || {
            let title = a.source.as_ref().and_then(|s| self.titles.get(s));
            [&a.source, &a.peer, &a.detail]
                .into_iter()
                .flatten()
                .chain(title)
                .chain(std::iter::once(&a.label))
                .chain(a.files.iter().map(|f| &f.name))
                .map(|s| s.to_lowercase())
                .collect::<Vec<_>>()
                .join("\n")
        };
        self.kind.is_none_or(|k| k.matches(a.source.as_deref()))
            && self
                .since
                .is_none_or(|s| a.finished_at.is_none_or(|t| t >= s))
            && (text.trim().is_empty() || {
                let hay = hay();
                text.split_whitespace().all(|w| hay.contains(w))
            })
    }
}

/// This process's history.
static HISTORY: Mutex<Option<History>> = Mutex::new(None);

/// Lock the history, ignoring poisoning.
fn lock() -> MutexGuard<'static, Option<History>> {
    HISTORY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Keep the history in `file` from now on (called by `serve`).
pub fn init(file: &Path) -> Result<()> {
    let h = History::with_file(file, crate::runner::now())?;
    crate::active::ids_after(h.last_id());
    *lock() = Some(h);
    Ok(())
}

/// Note a download starting. Nothing is kept until [`init`] (so not by the CLI).
pub fn started(a: &Active) {
    if let Some(h) = lock().as_mut() {
        h.append(a);
    }
}

/// Note a download ending.
pub fn finished(a: Active) {
    if let Some(h) = lock().as_mut() {
        h.add(a, crate::active::list);
    }
}

/// [`History::query`] on this process's history.
pub fn query(f: &Filter) -> (Vec<Active>, BTreeMap<Outcome, usize>) {
    lock().as_ref().map(|h| h.query(f)).unwrap_or_default()
}

/// The finished download `id`.
pub fn get(id: u64) -> Option<Active> {
    lock()
        .as_ref()
        .and_then(|h| h.done.iter().find(|a| a.id == id).cloned())
}

/// Forget this process's finished downloads with `outcome`, or all of them.
/// Returns how many went.
pub fn clear(outcome: Option<Outcome>) -> Result<usize> {
    match lock().as_mut() {
        Some(h) => h.clear(outcome, &crate::active::list()),
        None => Ok(0),
    }
}

/// How many finished downloads this process keeps per outcome.
pub fn kept() -> BTreeMap<Outcome, usize> {
    lock().as_ref().map(History::kept).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::active::Phase;

    /// A download that ended at `at`, or is still running.
    fn dl(id: u64, label: &str, source: &str, end: Option<(u64, Outcome)>) -> Active {
        Active {
            id,
            label: label.into(),
            source: Some(source.into()),
            release: None,
            recordings: vec![],
            started_at: 1,
            phase: Phase::Importing,
            peer: Some("Alice".into()),
            files: vec![],
            finished_at: end.map(|(t, _)| t),
            outcome: end.map(|(_, o)| o),
            detail: None,
            album: None,
            item: None,
            tracks: vec![],
        }
    }

    #[test]
    fn survives_a_restart_and_filters() {
        let file = std::env::temp_dir().join(format!("jspf-history-{}", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let mut h = History::with_file(&file, 5).unwrap();
        h.append(&dl(1, "A - One", "https://p", None));
        h.add(
            dl(1, "A - One", "https://p", Some((10, Outcome::Imported))),
            Vec::new,
        );
        h.append(&dl(2, "B - Two", "album:B", None));
        h.add(
            dl(2, "B - Two", "album:B", Some((20, Outcome::Failed))),
            Vec::new,
        );
        h.append(&dl(3, "C - Three", "album:C", None));
        std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap()
            .write_all(b"{torn")
            .unwrap();

        // The one still running when the process died counts as failed.
        let h = History::with_file(&file, 30).unwrap();
        assert_eq!(h.last_id(), 3);
        let labels = |f: Filter| {
            h.query(&f)
                .0
                .into_iter()
                .map(|a| a.label)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            labels(Filter::default()),
            ["C - Three", "B - Two", "A - One"]
        );
        let failed = Filter {
            outcome: Some(Outcome::Failed),
            ..Filter::default()
        };
        assert_eq!(labels(failed.clone()), ["C - Three", "B - Two"]);
        assert_eq!(
            h.query(&failed).1[&Outcome::Imported],
            1,
            "counts ignore the outcome"
        );
        assert!(h.query(&failed).0[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("stopped"));
        let kind = |k| Filter {
            kind: Some(k),
            ..Filter::default()
        };
        assert_eq!(labels(kind(Kind::Playlist)), ["A - One"]);
        assert_eq!(
            labels(Filter {
                since: Some(20),
                ..Filter::default()
            })
            .len(),
            2
        );
        assert_eq!(
            labels(Filter {
                text: Some("alice TWO".into()),
                ..Filter::default()
            }),
            ["B - Two"]
        );
        std::fs::remove_file(&file).unwrap();
        let titled = Filter {
            text: Some("weekly jams".into()),
            titles: BTreeMap::from([("https://p".into(), "Weekly Jams".into())]),
            ..Filter::default()
        };
        assert_eq!(h.query(&titled).0[0].label, "A - One");
    }

    #[test]
    fn clearing_keeps_the_rest_and_the_running() {
        let file = std::env::temp_dir().join(format!("jspf-clear-{}", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let mut h = History::with_file(&file, 5).unwrap();
        for (id, o) in [
            (1, Outcome::Imported),
            (2, Outcome::Failed),
            (3, Outcome::Failed),
            (4, Outcome::Review),
        ] {
            h.add(dl(id, "x", "album:x", Some((id, o))), Vec::new);
        }
        let running = [dl(5, "running", "album:x", None)];
        assert_eq!(h.clear(Some(Outcome::Failed), &running).unwrap(), 2);
        assert_eq!(
            h.kept(),
            BTreeMap::from([(Outcome::Imported, 1), (Outcome::Review, 1)])
        );
        // 1, 4, and the running one, which a restart counts as failed.
        let mut h = History::with_file(&file, 9).unwrap();
        let ids: Vec<u64> = h.done.iter().map(|a| a.id).collect();
        assert_eq!(ids, [1, 4, 5]);
        assert_eq!(h.clear(None, &[]).unwrap(), 3);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "");

        // An unwritable file leaves everything in place.
        h.add(dl(6, "x", "album:x", Some((6, Outcome::Failed))), Vec::new);
        h.file = Some(file.join("nope"));
        assert!(h.clear(None, &[]).is_err());
        assert_eq!(h.done.len(), 1);
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn the_oldest_go_past_the_cap() {
        let mut h = History::default();
        for i in 0..CAP as u64 + 5 {
            h.add(
                dl(i, "x", "album:x", Some((i, Outcome::Imported))),
                Vec::new,
            );
        }
        let (all, _) = h.query(&Filter::default());
        assert_eq!((all.len(), all[CAP - 1].id), (CAP, 5));
    }
}
