//! Tracks a sync is fetching right now, saved in `.jspf-sync-pending.json`
//! next to the sync state.
//!
//! A sync records each track as soon as it starts searching slskd for it, and
//! drops the entry once the fetch and beets import end. If another sync (a
//! one-shot CLI run next to a running `serve`) reaches the same track
//! meanwhile, it leaves it alone instead of downloading it twice. An entry
//! left behind by a crashed run stops blocking after [`RETRY_AFTER_SECS`].
//!
//! Each write re-reads the file first, so a CLI run and a running `serve`
//! don't drop each other's entries.

use crate::jspf::WantedTrack;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Default file name, next to `.jspf-sync-state.json`.
pub const FILE_NAME: &str = ".jspf-sync-pending.json";

/// How long a request is trusted to still be in progress. Past this, the
/// run that made it is assumed dead and the track is fetched again.
pub const RETRY_AFTER_SECS: u64 = 6 * 3600;

/// One track a sync started fetching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// Which sync run made the request (process id and start time).
    #[serde(alias = "batch_id")]
    pub run_id: String,
    /// Unix seconds when the fetch started.
    pub requested_at: u64,
    /// "Artist - Title", for people reading the file.
    pub label: String,
}

/// Open requests keyed by [`track_key`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Pending {
    requests: BTreeMap<String, Request>,
}

/// Where the pending file lives for a given sync state file.
pub fn path_for(state_path: &Path) -> PathBuf {
    state_path.with_file_name(FILE_NAME)
}

/// Stable key for a wanted track: its MusicBrainz id, else artist and title
/// (lowercased, look-alike dashes and quotes folded).
pub fn track_key(t: &WantedTrack) -> String {
    let fold = |s: &str| crate::matcher::fold_lookalikes(s).trim().to_lowercase();
    match t.mbid.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
        Some(m) => format!("mbid:{}", m.to_lowercase()),
        None => format!("name:{}\u{1f}{}", fold(&t.artist), fold(&t.title)),
    }
}

impl Pending {
    /// Read the file. A missing file is empty; a corrupt one is an error,
    /// since ignoring it would re-request everything in it.
    pub fn load(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        serde_json::from_str(&text).with_context(|| {
            format!(
                "{} is not valid. Fix it, or delete it to forget open requests.",
                path.display()
            )
        })
    }

    /// Re-read the file, apply `f`, and write it back in one step.
    pub fn update(path: &Path, f: impl FnOnce(&mut Self)) -> Result<()> {
        let mut p = Self::load(path)?;
        f(&mut p);
        let text = serde_json::to_string_pretty(&p)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
    }

    /// The open request for a track, if it's recent enough to still trust.
    pub fn active(&self, key: &str, now: u64) -> Option<&Request> {
        self.requests
            .get(key)
            .filter(|r| now.saturating_sub(r.requested_at) < RETRY_AFTER_SECS)
    }

    /// The saved request for a track, however old.
    pub fn get(&self, key: &str) -> Option<&Request> {
        self.requests.get(key)
    }

    /// Remember a fetch that just started.
    pub fn insert(&mut self, key: String, req: Request) {
        self.requests.insert(key, req);
    }

    /// Forget a track's request (its fetch ended, or it's in the library).
    pub fn remove(&mut self, key: &str) {
        self.requests.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn want(artist: &str, title: &str, mbid: Option<&str>) -> WantedTrack {
        WantedTrack {
            title: title.into(),
            artist: artist.into(),
            album: None,
            duration_secs: None,
            mbid: mbid.map(str::to_string),
        }
    }

    fn req(at: u64) -> Request {
        Request {
            run_id: "r1".into(),
            requested_at: at,
            label: "A - T".into(),
        }
    }

    #[test]
    fn keys_prefer_mbid_and_ignore_case() {
        assert_eq!(
            track_key(&want("M83", "Midnight City", None)),
            track_key(&want(" m83", "midnight city ", None))
        );
        assert_eq!(track_key(&want("x", "y", Some("ABC"))), "mbid:abc");
        assert_ne!(track_key(&want("x", "y", Some(""))), "mbid:");
        assert_eq!(
            track_key(&want("alt-J", "Hunger of the Pine", None)),
            track_key(&want("alt\u{2010}J", "Hunger of the Pine", None))
        );
    }

    #[test]
    fn requests_expire_after_the_retry_window() {
        let mut p = Pending::default();
        p.insert("k".into(), req(1000));
        assert!(p.active("k", 1000 + RETRY_AFTER_SECS - 1).is_some());
        assert!(p.active("k", 1000 + RETRY_AFTER_SECS).is_none());
        assert!(p.active("other", 1000).is_none());
    }

    #[test]
    fn update_round_trips_and_keeps_other_entries() {
        let path =
            std::env::temp_dir().join(format!("jspf-sync-pending-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        Pending::update(&path, |p| p.insert("a".into(), req(1))).unwrap();
        Pending::update(&path, |p| p.insert("b".into(), req(2))).unwrap();
        Pending::update(&path, |p| p.remove("a")).unwrap();
        let back = Pending::load(&path).unwrap();
        assert!(back.active("a", 3).is_none());
        assert_eq!(back.active("b", 3).unwrap().requested_at, 2);
        std::fs::write(&path, "{ nope").unwrap();
        assert!(format!("{:#}", Pending::load(&path).unwrap_err()).contains("delete it"));
        std::fs::remove_file(&path).unwrap();
    }
}
