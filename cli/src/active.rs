//! What this process is downloading right now, for the Downloads page and the
//! album pages. Ended ones go to [`crate::history`].
//!
//! Whoever fetches something calls [`start`] and holds the [`Entry`] until the
//! import is over; `download` fills it in through `FetchOpts::progress`.
//! They say how it ended with [`Entry::finish`]. Dropping the last handle removes it, so a cancelled fetch can't linger.

use jspf_sync_core::jspf::WantedTrack;
use jspf_sync_core::slskd_api::{self as api, File, Transfer, TransferOutcome};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};

/// What a download is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Searching,
    /// Asked the peer for the files; none has started.
    Queued,
    Downloading,
    /// Being imported by beets, or waiting for its turn.
    Importing,
}

/// How a download ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Imported,
    /// beets already had it, so the download was deleted.
    Duplicate,
    /// Waiting in the review folder.
    Review,
    Failed,
}

impl Outcome {
    /// Parse the name used in JSON.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "imported" => Some(Self::Imported),
            "duplicate" => Some(Self::Duplicate),
            "review" => Some(Self::Review),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// Failure text when no search found a usable file.
pub const NOT_FOUND: &str = "not found on Soulseek";
/// Failure text of a download the server's end cut short.
pub const SERVER_STOPPED: &str = "the server stopped during it";
/// Failure text of a download dropped before it ended.
const STOPPED: &str = "stopped before it finished";
/// How an attempt that ran out of time is described (see `download`).
pub const TIMED_OUT: &str = "timed out after";
/// How an attempt stopped by the overall cutoff is described.
pub const DEADLINE: &str = "overall deadline reached";

/// What kind of failure a failed download was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    NotFound,
    /// The search itself failed, or slskd couldn't be reached.
    Search,
    TimedOut,
    Download,
    Import,
    Interrupted,
}

/// The album a download is for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumRef {
    pub artist: String,
    pub title: String,
}

/// More about a download than its tracks say.
#[derive(Debug, Clone, Default)]
pub struct About {
    /// The album, instead of the first track's.
    pub album: Option<AlbumRef>,
    /// The beets item whose file it replaces.
    pub item: Option<u64>,
}

/// One file being downloaded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileProgress {
    #[serde(skip)]
    remote: String,
    /// File name without its folder.
    pub name: String,
    /// MusicBrainz recording it's meant to be, when known.
    pub recording: Option<String>,
    /// slskd's transfer state, empty until it has one.
    pub state: String,
    pub done: bool,
    pub bytes: u64,
    pub size: u64,
    pub percent: f64,
    /// Bytes per second.
    pub speed: f64,
    /// Whether its recording is on the release afterwards, when that's known.
    #[serde(default)]
    pub imported: Option<bool>,
}

/// One fetch, running or ended: a song, or several files of one album.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Active {
    pub id: u64,
    pub label: String,
    /// The log `SOURCE` it runs under: a playlist URL or `album:<name>`.
    pub source: Option<String>,
    /// MusicBrainz release it's for, when known.
    pub release: Option<String>,
    /// Recordings wanted, when known.
    pub recordings: Vec<String>,
    /// Unix seconds.
    pub started_at: u64,
    pub phase: Phase,
    pub peer: Option<String>,
    pub files: Vec<FileProgress>,
    /// Unix seconds.
    #[serde(default)]
    pub finished_at: Option<u64>,
    #[serde(default)]
    pub outcome: Option<Outcome>,
    /// Why it failed, or the review item's id.
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub album: Option<AlbumRef>,
    /// The beets item whose file it replaces, for a re-download.
    #[serde(default)]
    pub item: Option<u64>,
    #[serde(skip)]
    pub(crate) tracks: Vec<WantedTrack>,
}

/// The running fetches by id, and the next id.
static REGISTRY: Mutex<(u64, BTreeMap<u64, Active>)> = Mutex::new((0, BTreeMap::new()));

/// Lock the registry, ignoring poisoning.
fn registry() -> MutexGuard<'static, (u64, BTreeMap<u64, Active>)> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

/// A handle on one running fetch, which is listed until this is dropped.
#[derive(Debug)]
pub struct Entry {
    id: u64,
}

/// List a fetch of `tracks` (with recording ids in `mbid`, or empty when
/// unknown) as `label`.
pub fn start(label: &str, release: Option<&str>, tracks: &[WantedTrack]) -> Arc<Entry> {
    start_about(label, release, tracks, About::default())
}

/// The album a track is on, when it says.
pub fn album_of(t: &WantedTrack) -> Option<AlbumRef> {
    let title = t.album.as_deref()?.trim();
    (!title.is_empty()).then(|| AlbumRef {
        artist: t.artist.clone(),
        title: title.to_string(),
    })
}

/// [`start`], saying more about the download.
pub fn start_about(
    label: &str,
    release: Option<&str>,
    tracks: &[WantedTrack],
    about: About,
) -> Arc<Entry> {
    let mut reg = registry();
    reg.0 += 1;
    let id = reg.0;
    let a = Active {
        id,
        label: label.to_string(),
        source: crate::log::SOURCE.try_with(|s| s.clone()).ok(),
        release: release.map(str::to_lowercase),
        recordings: tracks.iter().filter_map(recording).collect(),
        started_at: crate::runner::now(),
        phase: Phase::Searching,
        peer: None,
        files: Vec::new(),
        finished_at: None,
        outcome: None,
        detail: None,
        album: about.album.or_else(|| tracks.first().and_then(album_of)),
        item: about.item,
        tracks: tracks.to_vec(),
    };
    reg.1.insert(id, a.clone());
    drop(reg);
    crate::history::started(&a);
    Arc::new(Entry { id })
}

/// Every running fetch, oldest first.
pub fn list() -> Vec<Active> {
    registry().1.values().cloned().collect()
}

/// Number new fetches from past `id`, which the history already used.
pub fn ids_after(id: u64) {
    let mut reg = registry();
    reg.0 = reg.0.max(id);
}

/// How many fetches are running.
pub fn count() -> usize {
    registry().1.len()
}

/// A track's recording id, lowercased.
fn recording(t: &WantedTrack) -> Option<String> {
    let id = t.mbid.as_deref()?.trim().to_lowercase();
    (!id.is_empty()).then_some(id)
}

impl Entry {
    /// Change the listed fetch.
    fn with(&self, f: impl FnOnce(&mut Active)) {
        if let Some(a) = registry().1.get_mut(&self.id) {
            f(a);
        }
    }

    /// A search is running; forget any earlier peer.
    pub fn searching(&self) {
        self.with(|a| {
            a.phase = Phase::Searching;
            a.peer = None;
            a.files.clear();
        });
    }

    /// `files` were asked of `peer`. Each is paired with the track it looks
    /// like; one file for one track is that track.
    pub fn queued(&self, peer: &str, files: &[File]) {
        self.with(|a| {
            let mut recs: Vec<Option<String>> = vec![None; files.len()];
            if let ([_], [t]) = (files, &a.tracks[..]) {
                recs[0] = recording(t);
            } else {
                for (f, t) in api::pair_files_with_tracks(files, &a.tracks) {
                    recs[f] = recording(&a.tracks[t]);
                }
            }
            a.set_files(peer, files, recs);
        });
    }

    /// Like [`Self::queued`], for files whose recordings the user chose.
    pub fn queued_as(&self, peer: &str, files: &[File], recordings: &[String]) {
        self.with(|a| {
            let recs = recordings.iter().map(|r| Some(r.to_lowercase())).collect();
            a.set_files(peer, files, recs);
        });
    }

    /// Take over the peer's current `transfers` of the files.
    pub fn progress<'a>(&self, transfers: impl Iterator<Item = &'a Transfer>) {
        let transfers: Vec<&Transfer> = transfers.collect();
        self.with(|a| {
            for f in &mut a.files {
                let Some(t) = transfers.iter().find(|t| t.filename == f.remote) else {
                    continue;
                };
                f.done = t.outcome() == TransferOutcome::Succeeded;
                f.state = t.state.clone();
                f.bytes = t.bytes_transferred;
                f.percent = if f.done { 100.0 } else { t.percent_complete };
                f.speed = t.average_speed;
            }
            if a.files
                .iter()
                .any(|f| f.done || f.state.starts_with("InProgress"))
            {
                a.phase = Phase::Downloading;
            }
        });
    }

    /// How it ended, kept once this is dropped; a later call replaces it.
    pub fn finish(&self, outcome: Outcome, detail: Option<&str>) {
        self.with(|a| {
            a.outcome = Some(outcome);
            a.detail = detail.map(str::to_string);
        });
    }

    /// Note which files' recordings are in `library` (lowercased ids).
    pub fn landed(&self, library: &HashSet<String>) {
        self.with(|a| {
            for f in &mut a.files {
                f.imported = f.recording.as_ref().map(|r| library.contains(r));
            }
        });
    }

    /// The files are here and beets is next.
    pub fn importing(&self) {
        self.with(|a| a.phase = Phase::Importing);
    }
}

impl Active {
    /// What kind of failure it was, if it failed. Told from the saved phase
    /// and reason, so entries saved by older versions have one too.
    pub fn failure(&self) -> Option<Failure> {
        if self.outcome != Some(Outcome::Failed) {
            return None;
        }
        let why = self.detail.as_deref().unwrap_or("");
        Some(match self.phase {
            _ if [SERVER_STOPPED, STOPPED].contains(&why) => Failure::Interrupted,
            _ if why == NOT_FOUND => Failure::NotFound,
            Phase::Importing => Failure::Import,
            _ if why.contains(TIMED_OUT) || why.contains(DEADLINE) => Failure::TimedOut,
            Phase::Searching => Failure::Search,
            Phase::Queued | Phase::Downloading => Failure::Download,
        })
    }

    /// Whether [`crate::serve`] knows how to try it again.
    pub fn retryable(&self) -> bool {
        self.outcome == Some(Outcome::Failed)
            && self.source.as_deref().is_some_and(|s| {
                !s.starts_with(crate::log::ALBUM_PREFIX)
                    || self.release.is_some()
                    || self.item.is_some()
            })
    }

    /// Start over with `files` from `peer`.
    fn set_files(&mut self, peer: &str, files: &[File], recordings: Vec<Option<String>>) {
        self.phase = Phase::Queued;
        self.peer = Some(peer.to_string());
        self.files = files
            .iter()
            .zip(recordings)
            .map(|(f, recording)| FileProgress {
                name: f
                    .filename
                    .rsplit(['\\', '/'])
                    .next()
                    .unwrap_or("")
                    .to_string(),
                remote: f.filename.clone(),
                recording,
                state: String::new(),
                done: false,
                bytes: 0,
                size: f.size,
                percent: 0.0,
                speed: 0.0,
                imported: None,
            })
            .collect();
    }
}

impl Drop for Entry {
    /// Stop listing the fetch and move it to the history.
    fn drop(&mut self) {
        // Out of the lock before the history takes its own.
        let gone = registry().1.remove(&self.id);
        if let Some(mut a) = gone {
            a.finished_at = Some(crate::runner::now());
            if a.outcome.is_none() {
                a.outcome = Some(Outcome::Failed);
                a.detail = Some(STOPPED.into());
            }
            crate::history::finished(a);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The listed fetch called `label`.
    fn find(label: &str) -> Option<Active> {
        list().into_iter().find(|a| a.label == label)
    }

    fn track(title: &str, mbid: &str) -> WantedTrack {
        WantedTrack {
            title: title.into(),
            artist: "A".into(),
            album: None,
            duration_secs: None,
            mbid: Some(mbid.into()),
        }
    }

    #[test]
    fn failures_are_told_apart_and_old_entries_load() {
        // As saved before albums and items were kept.
        let old = serde_json::json!({
            "id": 1, "label": "A - T", "source": "https://p", "release": null,
            "recordings": [], "started_at": 1, "phase": "searching", "peer": null,
            "files": [], "finished_at": 2, "outcome": "failed", "detail": NOT_FOUND,
        });
        let mut a: Active = serde_json::from_value(old).unwrap();
        assert_eq!((&a.album, a.item), (&None, None));
        assert_eq!(a.failure(), Some(Failure::NotFound));
        for (phase, why, want) in [
            (Phase::Searching, "search \"x\": refused", Failure::Search),
            (Phase::Queued, "bob: timed out after 600s (0/1 files done)", Failure::TimedOut),
            (Phase::Downloading, "bob: overall deadline reached (0/1 files done)", Failure::TimedOut),
            (Phase::Downloading, "bob: x.mp3: Completed, Errored", Failure::Download),
            (Phase::Importing, "beets import failed: no", Failure::Import),
            (Phase::Importing, SERVER_STOPPED, Failure::Interrupted),
            (Phase::Queued, STOPPED, Failure::Interrupted),
        ] {
            a.phase = phase;
            a.detail = Some(why.into());
            assert_eq!(a.failure(), Some(want), "{why}");
        }
        assert!(a.retryable(), "a playlist's");
        a.source = Some("album:X".into());
        assert!(!a.retryable(), "nothing says what it was for");
        a.item = Some(4);
        assert!(a.retryable());
        a.outcome = Some(Outcome::Imported);
        assert!(!a.retryable());
        assert_eq!(a.failure(), None);
    }

    #[test]
    fn an_entry_knows_its_album() {
        let mut t = track("Alpha", "R1");
        t.album = Some("From track".into());
        let e = start("album-test", None, std::slice::from_ref(&t));
        assert_eq!(find("album-test").unwrap().album.unwrap().title, "From track");
        drop(e);
        let given = AlbumRef {
            artist: "Various".into(),
            title: "Given".into(),
        };
        let about = About {
            album: Some(given.clone()),
            item: Some(3),
        };
        let _e = start_about("album-test", None, &[t], about);
        let a = find("album-test").unwrap();
        assert_eq!((a.album, a.item), (Some(given), Some(3)));
    }

    #[test]
    fn an_entry_follows_its_files_and_goes_when_dropped() {
        let tracks = [track("Alpha", "R1"), track("Beta", "R2")];
        let e = start("active-test", Some("REL"), &tracks);
        let a = find("active-test").unwrap();
        assert_eq!(
            (a.phase, a.recordings),
            (Phase::Searching, vec!["r1".to_string(), "r2".into()])
        );
        assert_eq!(a.release.as_deref(), Some("rel"));
        let file = |n: &str| File {
            filename: format!("x\\y\\{n}"),
            size: 10,
            ..File::default()
        };
        e.queued("peer", &[file("02 Beta.mp3"), file("09 Other.mp3")]);
        let a = find("active-test").unwrap();
        assert_eq!(a.phase, Phase::Queued);
        assert_eq!(a.files[0].name, "02 Beta.mp3");
        assert_eq!(a.files[0].recording.as_deref(), Some("r2"));
        assert_eq!(a.files[1].recording, None);
        let t = Transfer {
            filename: "x\\y\\02 Beta.mp3".into(),
            state: "InProgress".into(),
            percent_complete: 40.0,
            ..Transfer::default()
        };
        e.progress([&t].into_iter());
        let a = find("active-test").unwrap();
        assert_eq!((a.phase, a.files[0].percent), (Phase::Downloading, 40.0));
        e.queued_as("peer", &[file("z.mp3")], &["R9".into()]);
        assert_eq!(
            find("active-test").unwrap().files[0].recording.as_deref(),
            Some("r9")
        );
        e.importing();
        assert_eq!(find("active-test").unwrap().phase, Phase::Importing);
        e.landed(&HashSet::from(["r9".to_string()]));
        e.finish(Outcome::Failed, Some("why"));
        e.finish(Outcome::Imported, None);
        let a = find("active-test").unwrap();
        assert_eq!(
            (a.outcome, a.detail, a.files[0].imported),
            (Some(Outcome::Imported), None, Some(true))
        );
        drop(e);
        assert!(find("active-test").is_none());
    }
}
