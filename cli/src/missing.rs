//! The missing-tracks report: after every real sync (one-shot CLI or the
//! `serve` runner), the tracks that still aren't in the library are saved
//! per playlist in `.jspf-sync-missing.json`, with why each one is missing.
//! `jspf-sync missing` prints it and the web page shows it on each playlist's page.
//!
//! Each write re-reads the file first, so a CLI run and a running `serve`
//! don't drop each other's playlists.

use crate::beets::LibraryItem;
use crate::sync::{Report, Status};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Default file name, in the directory jspf-sync runs from.
pub const FILE_NAME: &str = ".jspf-sync-missing.json";

/// Why a track isn't in the library after a sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// slskd couldn't find or download it (or the import failed).
    NotFound,
    /// Downloaded, but beets found no close match; it waits in the review folder.
    NeedsManual,
    /// beets imported it, but Navidrome's search doesn't match it.
    Unmatched,
    /// Still downloading or importing when the sync stopped waiting.
    TimedOut,
    /// A library song looks like it; held until the user says whether it's
    /// the same song (see [`crate::decisions`]).
    Unsure,
    /// The user marked it ignored, so syncs don't search for it.
    Ignored,
}

impl Reason {
    /// Short tag for lists, e.g. in the CLI's left column.
    pub fn tag(self) -> &'static str {
        match self {
            Reason::NotFound => "not found",
            Reason::NeedsManual => "needs review",
            Reason::Unmatched => "unmatched",
            Reason::TimedOut => "timed out",
            Reason::Unsure => "maybe match",
            Reason::Ignored => "ignored",
        }
    }
}

/// One track that's still missing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingTrack {
    /// 1-based position in the playlist.
    pub position: usize,
    pub artist: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    /// MusicBrainz recording id, when the playlist had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mbid: Option<String>,
    pub reason: Reason,
    /// What slskd, beets or the matcher said.
    pub detail: String,
    /// beets' copy of an unmatched track: where it is and how it's tagged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub beets: Option<BeetsCopy>,
}

/// How beets has an unmatched track, so the user can see why Navidrome
/// doesn't match it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeetsCopy {
    pub artist: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    /// The MusicBrainz recording id beets tagged it with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mb_trackid: Option<String>,
    /// Where beets' database says the file is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl BeetsCopy {
    /// Build from a beets library item.
    pub fn from_item(item: &LibraryItem) -> Self {
        Self {
            artist: item.artist.clone(),
            title: item.title.clone(),
            album: item.album.clone(),
            mb_trackid: item.mb_trackid.clone(),
            path: item.path.as_ref().map(|p| p.display().to_string()),
        }
    }

    /// The file name part of [`Self::path`].
    pub fn file_name(&self) -> Option<&str> {
        let p = self.path.as_deref()?;
        Path::new(p).file_name()?.to_str()
    }

    /// MusicBrainz page of the recording beets tagged it with.
    pub fn musicbrainz_url(&self) -> Option<String> {
        self.mb_trackid
            .as_deref()
            .map(|id| format!("https://musicbrainz.org/recording/{id}"))
    }
}

/// The last sync result of one playlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistMissing {
    pub title: String,
    /// Unix seconds when the sync finished.
    pub checked_at: u64,
    /// Tracks in the playlist.
    pub total: usize,
    pub tracks: Vec<MissingTrack>,
}

/// Every playlist's report, keyed by its source (URL, or file path).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Store {
    pub playlists: BTreeMap<String, PlaylistMissing>,
}

impl Store {
    /// Read the store. A missing file is an empty store.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(t) => {
                serde_json::from_str(&t).with_context(|| format!("parsing {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Write the store through a temporary file so a crash never leaves half a file.
    pub fn save(&self, path: &Path) -> Result<()> {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)
            .with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
    }

    /// Title of the playlist whose report has a track waiting under review
    /// folder id `id` (its detail reads "... review folder (id <id>)").
    pub fn playlist_for_review(&self, id: &str) -> Option<&str> {
        let needle = format!("review folder (id {id})");
        self.playlists
            .values()
            .find(|p| p.tracks.iter().any(|t| t.detail.contains(&needle)))
            .map(|p| p.title.as_str())
    }

    /// Re-read the file, set one playlist's report, and save.
    pub fn record(path: &Path, source: &str, entry: PlaylistMissing) -> Result<()> {
        let mut store = Self::load(path)?;
        store.playlists.insert(source.to_string(), entry);
        store.save(path)
    }
}

/// The reason a track result counts as missing, or `None` when it's in the library.
fn reason(status: &Status) -> Option<(Reason, String)> {
    match status {
        Status::Found | Status::Downloaded => None,
        Status::Missing(why) | Status::Failed(why) => Some((Reason::NotFound, why.clone())),
        Status::NeedsManual(why) => Some((Reason::NeedsManual, why.clone())),
        Status::Unmatched(why) => Some((Reason::Unmatched, why.clone())),
        Status::TimedOut => Some((
            Reason::TimedOut,
            "still downloading or importing at timeout".into(),
        )),
        Status::Unsure(why) => Some((Reason::Unsure, why.clone())),
        Status::Ignored => Some((
            Reason::Ignored,
            "you marked it ignored; retry it to search again".into(),
        )),
        Status::InBeets => Some((
            Reason::Unmatched,
            "in the beets library, not found in Navidrome".into(),
        )),
    }
}

/// Build a playlist's report from a finished sync.
pub fn from_report(report: &Report, title: &str, checked_at: u64) -> PlaylistMissing {
    let tracks = report
        .tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| t.song_id.is_none())
        .filter_map(|(i, t)| {
            let (reason, detail) = reason(&t.status)?;
            Some(MissingTrack {
                position: i + 1,
                artist: t.track.artist.clone(),
                title: t.track.title.clone(),
                album: t.track.album.clone().filter(|a| !a.trim().is_empty()),
                mbid: t.track.mbid.clone(),
                beets: (reason == Reason::Unmatched)
                    .then(|| t.beets.as_ref().map(BeetsCopy::from_item))
                    .flatten(),
                reason,
                detail,
            })
        })
        .collect();
    PlaylistMissing {
        title: title.to_string(),
        checked_at,
        total: report.tracks.len(),
        tracks,
    }
}

/// After a retry of just the `only` positions, keep the last reason for
/// every other track that's still missing (matched by position and title).
pub fn keep_untouched(entry: &mut PlaylistMissing, old: &PlaylistMissing, only: &BTreeSet<usize>) {
    for t in entry
        .tracks
        .iter_mut()
        .filter(|t| !only.contains(&t.position))
    {
        if let Some(o) = old
            .tracks
            .iter()
            .find(|o| o.position == t.position && o.title == t.title)
        {
            *t = o.clone();
        }
    }
}

/// What `render` prints.
#[derive(Debug, Clone, Copy, Default)]
pub struct View<'a> {
    /// Only playlists whose title or source contains this (any case).
    pub filter: Option<&'a str>,
    /// Also list playlists with nothing missing.
    pub all: bool,
    /// Add each track's detail line.
    pub details: bool,
    /// Use ANSI colors.
    pub color: bool,
    /// Unix seconds now, for "2h ago".
    pub now: u64,
}

/// "5m ago", "3h ago", "2d ago".
pub fn ago(now: u64, then: u64) -> String {
    let s = now.saturating_sub(then);
    match s {
        0..=59 => "just now".into(),
        60..=3599 => format!("{}m ago", s / 60),
        3600..=86_399 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86_400),
    }
}

/// The report as terminal text: one block per playlist, most missing first.
pub fn render(store: &Store, v: View) -> String {
    let paint = |code: &str, s: &str| {
        if v.color {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    };
    let needle = v.filter.map(str::to_lowercase);
    let matches = |(src, p): &(&String, &PlaylistMissing)| {
        needle
            .as_ref()
            .is_none_or(|n| p.title.to_lowercase().contains(n) || src.to_lowercase().contains(n))
    };
    let mut shown: Vec<(&String, &PlaylistMissing)> =
        store.playlists.iter().filter(matches).collect();
    let complete = shown.iter().filter(|(_, p)| p.tracks.is_empty()).count();
    if !v.all {
        shown.retain(|(_, p)| !p.tracks.is_empty());
    }
    shown.sort_by(|a, b| {
        b.1.tracks
            .len()
            .cmp(&a.1.tracks.len())
            .then_with(|| a.1.title.cmp(&b.1.title))
    });

    if store.playlists.is_empty() {
        return "No syncs recorded yet. Missing tracks show up here after a sync (not a --dry-run).\n".into();
    }
    let missing: usize = shown.iter().map(|(_, p)| p.tracks.len()).sum();
    let mut out = String::new();
    for (_, p) in &shown {
        let count = if p.tracks.is_empty() {
            paint("32", &format!("all {} in library", p.total))
        } else {
            paint("33", &format!("{} of {} missing", p.tracks.len(), p.total))
        };
        out.push_str(&format!(
            "{}  {count}  {}\n",
            paint("1", &p.title),
            paint("2", &format!("· synced {}", ago(v.now, p.checked_at)))
        ));
        for t in &p.tracks {
            let color = match t.reason {
                Reason::NotFound => "31",
                Reason::NeedsManual => "35",
                Reason::Unmatched | Reason::TimedOut => "33",
                Reason::Unsure => "36",
                Reason::Ignored => "2",
            };
            let tag = paint(color, &format!("{:<11}", t.reason.tag()));
            let album = t
                .album
                .as_deref()
                .map(|a| paint("2", &format!("  ({a})")))
                .unwrap_or_default();
            out.push_str(&format!("  {tag} {} - {}{album}\n", t.artist, t.title));
            if v.details && !t.detail.is_empty() {
                out.push_str(&format!("  {:<11} {}\n", "", paint("2", &t.detail)));
            }
            if let Some(b) = t.beets.as_ref().filter(|_| v.details) {
                let album = b
                    .album
                    .as_deref()
                    .map(|a| format!(" ({a})"))
                    .unwrap_or_default();
                let line = format!("beets has it as {} - {}{album}", b.artist, b.title);
                out.push_str(&format!("  {:<11} {}\n", "", paint("2", &line)));
                if let Some(p) = &b.path {
                    out.push_str(&format!(
                        "  {:<11} {}\n",
                        "",
                        paint("2", &format!("file: {p}"))
                    ));
                }
                if let Some(u) = b.musicbrainz_url() {
                    out.push_str(&format!(
                        "  {:<11} {}\n",
                        "",
                        paint("2", &format!("beets' MusicBrainz match: {u}"))
                    ));
                }
            }
        }
        out.push('\n');
    }
    let mut footer = match (shown.len(), missing) {
        (0, _) if needle.is_some() => "No playlist matches that filter.".to_string(),
        (0, _) => "Nothing missing. Every synced playlist is fully in the library.".to_string(),
        (n, m) => format!(
            "{m} missing across {n} playlist{}",
            if n == 1 { "" } else { "s" }
        ),
    };
    if !v.all && complete > 0 && !shown.is_empty() {
        footer.push_str(&format!(
            " · {complete} complete playlist{} hidden (--all shows them)",
            if complete == 1 { "" } else { "s" }
        ));
    }
    out.push_str(&paint("2", &footer));
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlist_for_review_finds_the_report_naming_the_id() {
        let mut store = Store::default();
        let report = Report {
            tracks: vec![result(
                "Cy",
                "Gamma",
                Status::NeedsManual(
                    "no close match; waiting in the review folder (id 17-ab)".into(),
                ),
                None,
            )],
            playlist_id: None,
            write: None,
        };
        store
            .playlists
            .insert("url".into(), from_report(&report, "Weekly Jams", 0));
        assert_eq!(store.playlist_for_review("17-ab"), Some("Weekly Jams"));
        assert_eq!(store.playlist_for_review("17-a"), None, "ids match whole");
        assert_eq!(store.playlist_for_review("99-zz"), None);
    }
    use crate::jspf::WantedTrack;
    use crate::sync::TrackResult;

    fn result(artist: &str, title: &str, status: Status, song: Option<&str>) -> TrackResult {
        TrackResult {
            track: WantedTrack {
                title: title.into(),
                artist: artist.into(),
                album: Some("LP".into()),
                duration_secs: None,
                mbid: None,
            },
            status,
            song_id: song.map(Into::into),
            beets: None,
        }
    }

    fn report() -> Report {
        Report {
            tracks: vec![
                result("Ann", "Alpha", Status::Found, Some("s1")),
                result("Bob", "Beta", Status::Failed("no results".into()), None),
                result("Cy", "Gamma", Status::NeedsManual("low score".into()), None),
                result("Di", "Delta", Status::TimedOut, None),
                result("Ed", "Eps", Status::Unmatched("tags differ".into()), None),
                result("Fi", "Phi", Status::Downloaded, Some("s2")),
            ],
            playlist_id: None,
            write: None,
        }
    }

    #[test]
    fn report_keeps_only_missing_tracks_with_reasons() {
        let p = from_report(&report(), "Mix", 100);
        assert_eq!(p.total, 6);
        let got: Vec<(usize, &str, Reason)> = p
            .tracks
            .iter()
            .map(|t| (t.position, t.title.as_str(), t.reason))
            .collect();
        assert_eq!(
            got,
            [
                (2, "Beta", Reason::NotFound),
                (3, "Gamma", Reason::NeedsManual),
                (4, "Delta", Reason::TimedOut),
                (5, "Eps", Reason::Unmatched)
            ]
        );
        assert_eq!(p.tracks[0].detail, "no results");
    }

    #[test]
    fn single_track_retry_keeps_other_tracks_last_reason() {
        let old = from_report(&report(), "Mix", 100);
        // The retry ran: Beta (2) is retried, the others come back as plain "missing".
        let mut new = old.clone();
        for t in &mut new.tracks {
            t.reason = Reason::NotFound;
            t.detail = "not in library".into();
        }
        keep_untouched(&mut new, &old, &BTreeSet::from([2]));
        assert_eq!(
            new.tracks[0].detail, "not in library",
            "the retried track takes the new result"
        );
        assert_eq!(new.tracks[1].reason, Reason::NeedsManual);
        assert_eq!(new.tracks[1].detail, "low score");
    }

    #[test]
    fn record_merges_with_what_is_on_disk() {
        let dir = std::env::temp_dir().join(format!("jspf-missing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        let _ = std::fs::remove_file(&path);
        assert_eq!(Store::load(&path).unwrap(), Store::default());
        Store::record(&path, "a", from_report(&report(), "A", 1)).unwrap();
        Store::record(
            &path,
            "b",
            PlaylistMissing {
                title: "B".into(),
                checked_at: 2,
                total: 3,
                tracks: vec![],
            },
        )
        .unwrap();
        let store = Store::load(&path).unwrap();
        assert_eq!(store.playlists.len(), 2);
        assert_eq!(store.playlists["a"].tracks.len(), 4);
    }

    #[test]
    fn render_lists_missing_first_and_hides_complete_ones() {
        let mut store = Store::default();
        store
            .playlists
            .insert("u1".into(), from_report(&report(), "Mix", 0));
        store.playlists.insert(
            "u2".into(),
            PlaylistMissing {
                title: "Done".into(),
                checked_at: 0,
                total: 3,
                tracks: vec![],
            },
        );
        let v = View {
            now: 7200,
            ..View::default()
        };
        let text = render(&store, v);
        assert!(text.contains("Mix  4 of 6 missing  · synced 2h ago"));
        assert!(text.contains("  not found   Bob - Beta  (LP)\n"));
        assert!(text.contains("needs review Cy - Gamma"), "{text}");
        assert!(!text.contains("Done"));
        assert!(text.contains("4 missing across 1 playlist · 1 complete playlist hidden"));
        assert!(!text.contains("no results"));
        assert!(!text.contains('\x1b'));

        let text = render(
            &store,
            View {
                all: true,
                details: true,
                ..v
            },
        );
        assert!(text.contains("Done  all 3 in library"));
        assert!(text.contains("no results"));

        let text = render(
            &store,
            View {
                filter: Some("zzz"),
                ..v
            },
        );
        assert!(text.contains("No playlist matches that filter."));
        assert!(render(&Store::default(), v).contains("No syncs recorded yet"));
    }

    #[test]
    fn unmatched_tracks_carry_beets_copy_into_report_and_details() {
        let item = LibraryItem {
            artist: "Ed".into(),
            title: "Eps (Remastered)".into(),
            album: Some("LP".into()),
            mb_trackid: Some("rec-1".into()),
            length_secs: None,
            id: Some(4),
            path: Some("/music/Ed/LP/01 Eps.flac".into()),
        };
        let mut r = report();
        r.tracks[4].beets = Some(item.clone());
        // A copy on a non-unmatched track isn't reported.
        r.tracks[1].beets = Some(item);
        let p = from_report(&r, "Mix", 0);
        let ed = p.tracks.iter().find(|t| t.title == "Eps").unwrap();
        let b = ed.beets.as_ref().unwrap();
        assert_eq!(b.file_name(), Some("01 Eps.flac"));
        assert_eq!(
            b.musicbrainz_url().as_deref(),
            Some("https://musicbrainz.org/recording/rec-1")
        );
        assert!(p
            .tracks
            .iter()
            .find(|t| t.title == "Beta")
            .unwrap()
            .beets
            .is_none());

        let json = serde_json::to_string(ed).unwrap();
        let back: MissingTrack = serde_json::from_str(&json).unwrap();
        assert_eq!(&back, ed);

        let mut store = Store::default();
        store.playlists.insert("u".into(), p);
        let v = View::default();
        assert!(!render(&store, v).contains("/music/Ed"));
        let text = render(&store, View { details: true, ..v });
        assert!(
            text.contains("beets has it as Ed - Eps (Remastered) (LP)"),
            "{text}"
        );
        assert!(text.contains("file: /music/Ed/LP/01 Eps.flac"));
        assert!(text.contains("beets' MusicBrainz match: https://musicbrainz.org/recording/rec-1"));
    }

    #[test]
    fn ago_is_short() {
        assert_eq!(ago(100, 90), "just now");
        assert_eq!(ago(4000, 0), "1h ago");
        assert_eq!(ago(200_000, 0), "2d ago");
    }
}
