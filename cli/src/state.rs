//! Remembers, per Navidrome playlist, what both sides looked like after the
//! last sync (a `Baseline`), so just-remove and two-way tell edits apart from
//! tracks that were always there.

use anyhow::{Context, Result};
use jspf_sync_core::playlist_sync::Baseline;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Default state file name, in the directory jspf-sync runs from.
pub const FILE_NAME: &str = ".jspf-sync-state.json";

/// Baselines keyed by Navidrome playlist id.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct State {
    baselines: BTreeMap<String, Baseline>,
}

impl State {
    /// Read the state file. A missing file is an empty state; an unreadable or
    /// corrupt one is an error, since ignoring it would lose the baselines.
    pub fn load(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        serde_json::from_str(&text).with_context(|| {
            format!("{} is not valid sync state. Fix it, or delete the file to start without baselines.", path.display())
        })
    }

    /// Write the state file, replacing it in one step.
    pub fn save(&self, path: &Path) -> Result<()> {
        let text = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
    }

    /// The baseline of a playlist, if it has been synced before.
    pub fn get(&self, playlist_id: &str) -> Option<&Baseline> {
        self.baselines.get(playlist_id)
    }

    /// Every Navidrome song id in the baselines.
    pub fn song_ids(&self) -> BTreeSet<String> {
        self.baselines
            .values()
            .flat_map(|b| b.playlist.iter().chain(&b.source))
            .cloned()
            .collect()
    }

    /// Follow songs to their new ids (`None`: the song is gone), so the next
    /// sync doesn't take a changed id for a track removed by hand.
    pub fn remap(&mut self, ids: &BTreeMap<String, Option<String>>) {
        let list = |l: &mut Vec<String>| {
            let mut out: Vec<String> = Vec::new();
            for id in l.iter() {
                match ids.get(id) {
                    None => out.push(id.clone()),
                    Some(Some(new)) if !out.contains(new) => out.push(new.clone()),
                    Some(_) => {}
                }
            }
            *l = out;
        };
        for b in self.baselines.values_mut() {
            list(&mut b.playlist);
            list(&mut b.source);
        }
    }

    /// Record the baseline of a playlist.
    pub fn set(&mut self, playlist_id: &str, baseline: Baseline) {
        self.baselines.insert(playlist_id.to_string(), baseline);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "jspf-sync-state-{}-{name}.json",
            std::process::id()
        ))
    }

    #[test]
    fn missing_file_is_empty_and_save_round_trips() {
        let path = temp("roundtrip");
        let _ = std::fs::remove_file(&path);
        let mut s = State::load(&path).unwrap();
        assert_eq!(s, State::default());
        s.set(
            "p1",
            Baseline {
                playlist: vec!["a".into(), "b".into()],
                source: vec!["a".into()],
            },
        );
        s.save(&path).unwrap();
        let back = State::load(&path).unwrap();
        assert_eq!(back.get("p1").unwrap().playlist, ["a", "b"]);
        assert!(back.get("p2").is_none());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn corrupt_file_is_an_error_with_a_hint() {
        let path = temp("corrupt");
        std::fs::write(&path, "{ not json").unwrap();
        let err = format!("{:#}", State::load(&path).unwrap_err());
        assert!(err.contains("delete the file"), "{err}");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn remap_follows_songs_to_new_ids() {
        let mut s = State::default();
        let ids = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        s.set(
            "p",
            Baseline {
                playlist: ids(&["a", "old", "x", "dup"]),
                source: ids(&["old"]),
            },
        );
        s.remap(&BTreeMap::from([
            ("old".to_string(), Some("new".to_string())),
            ("dup".to_string(), Some("new".to_string())),
            ("x".to_string(), None),
        ]));
        let b = s.get("p").unwrap();
        assert_eq!((&b.playlist, &b.source), (&ids(&["a", "new"]), &ids(&["new"])));
    }
}
