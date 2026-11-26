//! Answers to "is this library song the playlist track?", saved in
//! `.jspf-sync-decisions.json` next to the sync state.
//!
//! When Navidrome has a song that looks like a playlist track but isn't a
//! sure match (see [`crate::matcher::is_maybe`]), the sync asks instead of
//! downloading. The CLI asks in the terminal; `serve` saves an open question
//! here and holds the track until it's answered on the playlist page.
//! Entries are keyed by [`crate::pending::track_key`], so one answer covers
//! every playlist with that track. Delete the file to forget every answer.
//!
//! The same entries also hold tracks the user marked ignored: ones slskd
//! keeps failing to find, so scheduled syncs stop searching for them.
//!
//! Each write re-reads the file first, so a CLI run and a running `serve`
//! don't drop each other's entries.

use crate::navidrome::Song;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Default file name, next to `.jspf-sync-state.json`.
pub const FILE_NAME: &str = ".jspf-sync-decisions.json";

/// Most candidates kept in one question.
pub const MAX_CANDIDATES: usize = 3;

/// A library song offered as a possible match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub id: String,
    pub artist: Option<String>,
    pub title: String,
    pub album: Option<String>,
    /// Seconds.
    pub duration: Option<u32>,
}

impl From<&Song> for Candidate {
    fn from(s: &Song) -> Self {
        Candidate {
            id: s.id.clone(),
            artist: s.artist.clone(),
            title: s.title.clone(),
            album: s.album.clone(),
            duration: s.duration,
        }
    }
}

impl Candidate {
    /// "Artist - Title (Album, 3:21)" for prompts and logs.
    pub fn label(&self) -> String {
        let mut extra = Vec::new();
        if let Some(a) = self.album.as_deref().filter(|a| !a.is_empty()) {
            extra.push(a.to_string());
        }
        if let Some(d) = self.duration {
            extra.push(format!("{}:{:02}", d / 60, d % 60));
        }
        let head = format!("{} - {}", self.artist.as_deref().unwrap_or("?"), self.title);
        if extra.is_empty() {
            head
        } else {
            format!("{head} ({})", extra.join(", "))
        }
    }
}

/// A question waiting for an answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    /// "Artist - Title" of the playlist track, for people reading the file.
    pub label: String,
    pub candidates: Vec<Candidate>,
    /// Unix seconds when it was first asked.
    pub asked_at: u64,
}

/// Everything known about one playlist track.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The library song the user confirmed is this track.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same: Option<String>,
    /// Library songs the user said are not this track.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub different: Vec<String>,
    /// An open question, if one is waiting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked: Option<Question>,
    /// Unix seconds when the user marked this track ignored. Scheduled syncs
    /// still look for it in the library but don't search slskd for it; a
    /// manual retry of just this track still does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignored: Option<u64>,
    /// "Artist - Title" of the ignored track, for people reading the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignored_label: Option<String>,
}

/// All entries keyed by track key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Decisions {
    entries: BTreeMap<String, Entry>,
}

/// Where the decisions file lives for a given sync state file.
pub fn path_for(state_path: &Path) -> PathBuf {
    state_path.with_file_name(FILE_NAME)
}

impl Decisions {
    /// Read the file. A missing file is empty; a corrupt one is an error,
    /// since ignoring it would ask every question again.
    pub fn load(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        serde_json::from_str(&text).with_context(|| {
            format!(
                "{} is not valid. Fix it, or delete it to forget your match answers.",
                path.display()
            )
        })
    }

    /// Re-read the file, apply `f`, and write it back in one step.
    pub fn update(path: &Path, f: impl FnOnce(&mut Self)) -> Result<()> {
        let mut d = Self::load(path)?;
        f(&mut d);
        let text = serde_json::to_string_pretty(&d)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
    }

    /// The entry for a track, if there is one.
    pub fn get(&self, key: &str) -> Option<&Entry> {
        self.entries.get(key)
    }

    /// Save an open question. Keeps the first `asked_at` if the same
    /// question is already waiting.
    pub fn ask(&mut self, key: &str, label: String, candidates: Vec<Candidate>, now: u64) {
        let entry = self.entries.entry(key.to_string()).or_default();
        let asked_at = entry.asked.as_ref().map_or(now, |q| q.asked_at);
        entry.asked = Some(Question {
            label,
            candidates,
            asked_at,
        });
    }

    /// The user confirmed `song_id` is this track.
    pub fn answer_same(&mut self, key: &str, song_id: &str) {
        let entry = self.entries.entry(key.to_string()).or_default();
        entry.same = Some(song_id.to_string());
        entry.different.retain(|d| d != song_id);
        entry.asked = None;
    }

    /// The user said none of `rejected` is this track; download it instead.
    pub fn answer_download(&mut self, key: &str, rejected: &[String]) {
        let entry = self.entries.entry(key.to_string()).or_default();
        for id in rejected {
            if !entry.different.contains(id) {
                entry.different.push(id.clone());
            }
        }
        if entry.same.as_ref().is_some_and(|s| rejected.contains(s)) {
            entry.same = None;
        }
        entry.asked = None;
    }

    /// Forget a confirmed song (it's gone from the library).
    pub fn forget_same(&mut self, key: &str) {
        if let Some(e) = self.entries.get_mut(key) {
            e.same = None;
        }
    }

    /// Whether the user marked this track ignored.
    pub fn is_ignored(&self, key: &str) -> bool {
        self.get(key).is_some_and(|e| e.ignored.is_some())
    }

    /// Mark a track ignored, or clear the mark. Keeps the first ignore time.
    pub fn set_ignored(&mut self, key: &str, label: String, ignored: bool, now: u64) {
        if ignored {
            let entry = self.entries.entry(key.to_string()).or_default();
            entry.ignored = Some(entry.ignored.unwrap_or(now));
            entry.ignored_label = Some(label);
        } else if let Some(e) = self.entries.get_mut(key) {
            e.ignored = None;
            e.ignored_label = None;
        }
    }

    /// Every Navidrome song id the answers mention.
    pub fn song_ids(&self) -> BTreeSet<String> {
        self.entries
            .values()
            .flat_map(|e| {
                let asked = e.asked.iter().flat_map(|q| q.candidates.iter().map(|c| &c.id));
                e.same.iter().chain(&e.different).chain(asked)
            })
            .cloned()
            .collect()
    }

    /// Follow songs to their new ids (`None`: the song is gone).
    pub fn remap(&mut self, ids: &BTreeMap<String, Option<String>>) {
        let new = |id: &String| ids.get(id).cloned().unwrap_or_else(|| Some(id.clone()));
        for e in self.entries.values_mut() {
            e.same = e.same.as_ref().and_then(new);
            e.different = e.different.iter().filter_map(new).collect();
            e.different.dedup();
            if let Some(q) = &mut e.asked {
                q.candidates.retain_mut(|c| match new(&c.id) {
                    Some(id) => {
                        c.id = id;
                        true
                    }
                    None => false,
                });
            }
            if e.asked.as_ref().is_some_and(|q| q.candidates.is_empty()) {
                e.asked = None;
            }
        }
    }

    /// Drop an open question (the track turned up as a sure match).
    pub fn clear_question(&mut self, key: &str) {
        if let Some(e) = self.entries.get_mut(key) {
            e.asked = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(id: &str) -> Candidate {
        Candidate {
            id: id.into(),
            artist: Some("A".into()),
            title: "T".into(),
            album: Some("LP".into()),
            duration: Some(201),
        }
    }

    #[test]
    fn label_shows_album_and_length() {
        assert_eq!(cand("1").label(), "A - T (LP, 3:21)");
        let bare = Candidate {
            album: None,
            duration: None,
            ..cand("1")
        };
        assert_eq!(bare.label(), "A - T");
    }

    #[test]
    fn remap_follows_songs_to_new_ids() {
        let mut d = Decisions::default();
        d.ask("q", "A - T".into(), vec![cand("gone"), cand("old")], 1);
        d.answer_same("s", "old");
        d.answer_download("d", &["old".into(), "keep".into()]);
        assert_eq!(d.song_ids().len(), 3);
        d.remap(&BTreeMap::from([
            ("old".to_string(), Some("new".to_string())),
            ("gone".to_string(), None),
        ]));
        assert_eq!(d.get("s").unwrap().same.as_deref(), Some("new"));
        assert_eq!(d.get("d").unwrap().different, ["new", "keep"]);
        let q = d.get("q").unwrap().asked.as_ref().unwrap();
        assert_eq!(q.candidates.iter().map(|c| &c.id).collect::<Vec<_>>(), ["new"]);
    }

    #[test]
    fn answers_replace_the_question() {
        let mut d = Decisions::default();
        d.ask("k", "A - T".into(), vec![cand("1"), cand("2")], 10);
        d.ask("k", "A - T".into(), vec![cand("1")], 20);
        assert_eq!(
            d.get("k").unwrap().asked.as_ref().unwrap().asked_at,
            10,
            "first ask time is kept"
        );

        d.answer_same("k", "2");
        let e = d.get("k").unwrap();
        assert_eq!(e.same.as_deref(), Some("2"));
        assert!(e.asked.is_none());

        d.answer_download("k", &["1".into(), "2".into()]);
        let e = d.get("k").unwrap();
        assert!(e.same.is_none(), "rejecting the confirmed song forgets it");
        assert_eq!(e.different, vec!["1".to_string(), "2".to_string()]);
    }

    #[test]
    fn ignore_marks_and_clears() {
        let mut d = Decisions::default();
        assert!(!d.is_ignored("k"));
        d.set_ignored("k", "A - T".into(), true, 10);
        d.set_ignored("k", "A - T".into(), true, 20);
        assert!(d.is_ignored("k"));
        assert_eq!(
            d.get("k").unwrap().ignored,
            Some(10),
            "first ignore time is kept"
        );
        d.answer_same("k", "1");
        assert!(d.is_ignored("k"), "answering a question keeps the ignore");
        d.set_ignored("k", "A - T".into(), false, 30);
        assert!(!d.is_ignored("k"));
        assert!(d.get("k").unwrap().ignored_label.is_none());
        d.set_ignored("other", "X".into(), false, 30);
        assert!(
            d.get("other").is_none(),
            "clearing an unknown track adds nothing"
        );
    }

    #[test]
    fn update_round_trips_and_keeps_other_entries() {
        let path =
            std::env::temp_dir().join(format!("jspf-sync-decisions-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        Decisions::update(&path, |d| d.answer_same("a", "1")).unwrap();
        Decisions::update(&path, |d| d.ask("b", "B".into(), vec![cand("9")], 5)).unwrap();
        let back = Decisions::load(&path).unwrap();
        assert_eq!(back.get("a").unwrap().same.as_deref(), Some("1"));
        assert_eq!(
            back.get("b").unwrap().asked.as_ref().unwrap().candidates[0].id,
            "9"
        );
        std::fs::write(&path, "{ nope").unwrap();
        assert!(format!("{:#}", Decisions::load(&path).unwrap_err()).contains("delete it"));
        std::fs::remove_file(&path).unwrap();
    }
}
