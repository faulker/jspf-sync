//! Albums and songs the user doesn't want, so they don't count as missing.
//!
//! Kept in `.jspf-sync-ignored.json` by MusicBrainz release id (and recording
//! id for single songs), since beets gives an album a new id after a fill.
//! The scan cache still holds these songs; they are left out when it's read,
//! so un-ignoring needs no rescan.

use crate::incomplete::IncompleteAlbum;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Store file name, next to the other state files.
pub const FILE_NAME: &str = ".jspf-sync-ignored.json";

/// What is ignored of one release.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Release {
    /// Name for people reading the file.
    #[serde(default)]
    pub label: String,
    /// Every missing song, also ones found missing later.
    #[serde(default)]
    pub album: bool,
    /// Recording ids of single songs.
    #[serde(default)]
    pub songs: BTreeSet<String>,
}

/// The store file's contents, by release id.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Ignored {
    releases: BTreeMap<String, Release>,
}

/// Serializes this process's read-modify-write cycles on the file.
static FILE_LOCK: Mutex<()> = Mutex::new(());

/// Where the file lives, beside any other state file.
pub fn path_for(state_path: &Path) -> PathBuf {
    state_path.with_file_name(FILE_NAME)
}

impl Ignored {
    /// Read the file; a missing one is empty, a corrupt one is an error.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(t) => serde_json::from_str(&t).with_context(|| {
                format!(
                    "{} is not valid. Fix it, or delete it to un-ignore everything.",
                    path.display()
                )
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Re-read the file, apply `f`, and write it back in one step.
    pub fn update(path: &Path, f: impl FnOnce(&mut Self)) -> Result<()> {
        let _one = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut i = Self::load(path)?;
        f(&mut i);
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(&i)?)
            .with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
    }

    /// Whether a missing song of a release is ignored.
    pub fn song(&self, release: &str, recording: &str) -> bool {
        self.releases
            .get(release)
            .is_some_and(|r| r.album || r.songs.contains(recording))
    }

    /// Ignore an album, or just its song `recording`; or stop ignoring it.
    /// Un-ignoring an album also un-ignores its single songs.
    pub fn set(&mut self, release: &str, label: &str, recording: Option<&str>, ignored: bool) {
        let r = self.releases.entry(release.to_string()).or_default();
        r.label = label.to_string();
        match (recording, ignored) {
            (None, true) => r.album = true,
            (None, false) => *r = Release::default(),
            (Some(s), true) => {
                r.songs.insert(s.to_string());
            }
            (Some(s), false) => {
                r.songs.remove(s);
            }
        }
        self.releases.retain(|_, r| r.album || !r.songs.is_empty());
    }

    /// Forget a release.
    pub fn forget(&mut self, release: &str) {
        self.releases.remove(release);
    }

    /// The album without its ignored songs; `None` when nothing else is missing.
    pub fn wanted(&self, album: &IncompleteAlbum) -> Option<IncompleteAlbum> {
        let mut a = album.clone();
        a.missing
            .retain(|t| !self.song(&album.release_mbid, &t.recording_mbid));
        (!a.missing.is_empty()).then_some(a)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn albums_and_songs_are_ignored_and_back() {
        let mut i = Ignored::default();
        i.set("rel", "A - B", Some("r1"), true);
        assert!(i.song("rel", "r1") && !i.song("rel", "r2"));
        i.set("rel", "A - B", None, true);
        assert!(i.song("rel", "found-later") && !i.song("other", "r1"));
        i.set("rel", "A - B", None, false);
        assert_eq!(i, Ignored::default());
        i.set("rel", "A - B", Some("r1"), true);
        i.set("rel", "A - B", Some("r1"), false);
        assert_eq!(i, Ignored::default());
    }

    #[test]
    fn the_file_round_trips_and_a_broken_one_is_an_error() {
        let dir = std::env::temp_dir().join(format!("jspf-ignored-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        assert_eq!(Ignored::load(&path).unwrap(), Ignored::default());
        Ignored::update(&path, |i| i.set("rel", "A", None, true)).unwrap();
        assert!(Ignored::load(&path).unwrap().song("rel", "x"));
        std::fs::write(&path, "{").unwrap();
        assert!(Ignored::load(&path).is_err());
        assert!(Ignored::update(&path, |_| {}).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
