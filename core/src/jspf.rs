//! JSPF (JSON XSPF) playlist parsing. Only the fields this tool uses are read.
//! Spec: https://www.xspf.org/jspf

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// A playlist track as described by the JSPF file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WantedTrack {
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    /// Duration in seconds.
    pub duration_secs: Option<u32>,
    /// MusicBrainz recording id, if an identifier URL carried one.
    pub mbid: Option<String>,
}

/// A parsed playlist.
#[derive(Debug, Clone)]
pub struct Playlist {
    pub title: Option<String>,
    /// The playlist's own identifier URI, e.g. its ListenBrainz page.
    pub identifier: Option<String>,
    pub tracks: Vec<WantedTrack>,
}

#[derive(Deserialize)]
struct Root {
    playlist: RawPlaylist,
}

#[derive(Deserialize)]
struct RawPlaylist {
    title: Option<String>,
    identifier: Option<String>,
    #[serde(default)]
    track: Vec<RawTrack>,
}

#[derive(Deserialize)]
struct RawTrack {
    title: Option<String>,
    creator: Option<String>,
    album: Option<String>,
    /// Milliseconds per the spec.
    duration: Option<u64>,
    /// A single URI or a list of URIs (ListenBrainz uses both forms).
    identifier: Option<OneOrMany>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

/// Read and parse a JSPF file from disk.
pub fn load(path: &Path) -> Result<Playlist> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    parse(&text).with_context(|| format!("parsing {} as JSPF", path.display()))
}

/// Parse JSPF text. Tracks without both a title and a creator are skipped
/// (there is nothing to search for), with a warning on stderr.
pub fn parse(text: &str) -> Result<Playlist> {
    let root: Root = serde_json::from_str(text)?;
    let mut tracks = Vec::new();
    for (i, t) in root.playlist.track.into_iter().enumerate() {
        let (Some(title), Some(artist)) = (non_empty(t.title), non_empty(t.creator)) else {
            eprintln!(
                "warning: skipping track #{} (missing title or creator)",
                i + 1
            );
            continue;
        };
        let ids = match t.identifier {
            Some(OneOrMany::One(s)) => vec![s],
            Some(OneOrMany::Many(v)) => v,
            None => vec![],
        };
        tracks.push(WantedTrack {
            title,
            artist,
            album: non_empty(t.album),
            duration_secs: t.duration.map(|ms| ((ms + 500) / 1000) as u32),
            mbid: ids.iter().find_map(|s| recording_mbid(s)),
        });
    }
    Ok(Playlist {
        title: non_empty(root.playlist.title),
        identifier: non_empty(root.playlist.identifier),
        tracks,
    })
}

/// The MusicBrainz recording id of every track, by position, including the
/// tracks `parse` skips. ListenBrainz edits playlists by position, so this is
/// how a recording is found in the playlist.
pub fn track_recording_mbids(text: &str) -> Result<Vec<Option<String>>> {
    let root: Root = serde_json::from_str(text)?;
    Ok(root
        .playlist
        .track
        .into_iter()
        .map(|t| match t.identifier {
            Some(OneOrMany::One(s)) => recording_mbid(&s),
            Some(OneOrMany::Many(v)) => v.iter().find_map(|s| recording_mbid(s)),
            None => None,
        })
        .collect())
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Separators between credited artists in a JSPF `creator`, lowercase.
const ARTIST_SEPARATORS: &[&str] = &[
    " featuring ",
    " feat. ",
    " feat ",
    " ft. ",
    " ft ",
    " vs. ",
    " vs ",
    " & ",
    " x ",
    ", ",
];

/// The artist names to match a `creator` against: the full string first (for
/// names like "Mumford & Sons"), then each credited artist on its own (for
/// "Daft Punk feat. Pharrell Williams"). Duplicates and blanks are dropped.
pub fn split_artists(creator: &str) -> Vec<String> {
    let full = creator.trim();
    let mut out = vec![full.to_string()];
    let mut parts = vec![full.to_string()];
    for sep in ARTIST_SEPARATORS {
        parts = parts
            .into_iter()
            .flat_map(|p| {
                // Separators are ASCII and start/end with a space or comma, so
                // every match lands on a char boundary even in non-ASCII names.
                let mut pieces = Vec::new();
                let mut rest = p.as_str();
                while let Some(i) = find_ci(rest, sep) {
                    pieces.push(rest[..i].to_string());
                    rest = &rest[i + sep.len()..];
                }
                pieces.push(rest.to_string());
                pieces
            })
            .collect();
    }
    for part in parts {
        let part = part
            .trim()
            .trim_start_matches('(')
            .trim_end_matches(')')
            .trim();
        if !part.is_empty() && !out.iter().any(|o| o.eq_ignore_ascii_case(part)) {
            out.push(part.to_string());
        }
    }
    out.retain(|a| !a.is_empty());
    out
}

/// Byte index of the first ASCII-case-insensitive match of `needle` (ASCII) in `hay`.
fn find_ci(hay: &str, needle: &str) -> Option<usize> {
    let (h, n) = (hay.as_bytes(), needle.as_bytes());
    if n.len() > h.len() {
        return None;
    }
    (0..=h.len() - n.len()).find(|&i| h[i..i + n.len()].eq_ignore_ascii_case(n))
}

/// Pull the id out of a `https://musicbrainz.org/recording/<mbid>` URL.
fn recording_mbid(uri: &str) -> Option<String> {
    let rest = uri.split("musicbrainz.org/recording/").nth(1)?;
    let id: String = rest
        .chars()
        .take_while(|c| c.is_ascii_hexdigit() || *c == '-')
        .collect();
    (id.len() == 36).then_some(id)
}

#[cfg(test)]
mod tests {
    #[test]
    fn playlist_identifier_and_positional_mbids() {
        let text = r#"{"playlist": {"title": "T", "identifier": "https://listenbrainz.org/playlist/p1",
            "track": [
                {"title": "a", "creator": "x", "identifier": ["https://musicbrainz.org/recording/11111111-1111-1111-1111-111111111111"]},
                {"title": "", "creator": "", "identifier": "https://musicbrainz.org/recording/22222222-2222-2222-2222-222222222222"},
                {"title": "c", "creator": "z"}
            ]}}"#;
        let p = super::parse(text).unwrap();
        assert_eq!(
            p.identifier.as_deref(),
            Some("https://listenbrainz.org/playlist/p1")
        );
        assert_eq!(p.tracks.len(), 2);
        assert_eq!(
            super::track_recording_mbids(text).unwrap(),
            vec![
                Some("11111111-1111-1111-1111-111111111111".to_string()),
                Some("22222222-2222-2222-2222-222222222222".to_string()),
                None
            ]
        );
    }

    use super::*;

    #[test]
    fn parses_listenbrainz_export() {
        let text = include_str!("../tests/fixtures/listenbrainz.jspf");
        let p = parse(text).unwrap();
        assert_eq!(p.title.as_deref(), Some("Weekly Jams"));
        assert_eq!(p.tracks.len(), 3);
        let first = &p.tracks[0];
        assert_eq!(first.artist, "Radiohead");
        assert_eq!(first.title, "Weird Fishes / Arpeggi");
        assert_eq!(first.duration_secs, Some(318));
        assert_eq!(
            first.mbid.as_deref(),
            Some("b7ffd2af-418f-4be2-bdd1-22f8b48613da")
        );
        // single-string identifier form
        assert!(p.tracks[1].mbid.is_some());
        // no optional fields at all
        assert_eq!(p.tracks[2].album, None);
        assert_eq!(p.tracks[2].mbid, None);
    }

    #[test]
    fn skips_tracks_without_title_or_creator() {
        let p =
            parse(r#"{"playlist":{"track":[{"title":"x"},{"title":"y","creator":"z"}]}}"#).unwrap();
        assert_eq!(p.tracks.len(), 1);
        assert_eq!(p.title, None);
    }

    #[test]
    fn splits_credited_artists_keeping_the_full_name() {
        assert_eq!(
            split_artists("Daft Punk feat. Pharrell Williams"),
            vec![
                "Daft Punk feat. Pharrell Williams",
                "Daft Punk",
                "Pharrell Williams"
            ]
        );
        assert_eq!(
            split_artists("Mumford & Sons"),
            vec!["Mumford & Sons", "Mumford", "Sons"]
        );
        assert_eq!(
            split_artists("A, B & C FT. D"),
            vec!["A, B & C FT. D", "A", "B", "C", "D"]
        );
        assert_eq!(split_artists("Radiohead"), vec!["Radiohead"]);
        assert_eq!(
            split_artists("Björk x Rosalía"),
            vec!["Björk x Rosalía", "Björk", "Rosalía"]
        );
        // separators need surrounding spaces
        assert_eq!(split_artists("Lil Nas X"), vec!["Lil Nas X"]);
        assert_eq!(split_artists("  "), Vec::<String>::new());
    }

    #[test]
    fn rejects_non_jspf() {
        assert!(parse(r#"{"tracks":[]}"#).is_err());
    }
}
