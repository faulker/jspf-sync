//! MusicBrainz lookups for album jobs: reading ListenBrainz / MusicBrainz
//! links, building API URLs, and parsing the JSON that comes back. No I/O.
//!
//! API shapes per https://musicbrainz.org/doc/MusicBrainz_API (JSON, `fmt=json`):
//! a release lookup with `inc=recordings+artist-credits+release-groups` has
//! `media[].tracks[]` with a `recording`; a release browse by release group
//! with `inc=media` lists each edition with `media[].track-count`; a
//! recording lookup with `inc=releases+release-groups` lists the releases it
//! is on, each with its `release-group`.

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Official MusicBrainz web service root.
pub const API_BASE: &str = "https://musicbrainz.org/ws/2";

/// What a pasted link points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entity {
    Release(String),
    ReleaseGroup(String),
    Recording(String),
}

/// Whether `s` looks like a MusicBrainz id (8-4-4-4-12 hex).
pub fn is_mbid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 5
        && parts
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(p, n)| p.len() == n && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Read a ListenBrainz or MusicBrainz link: `listenbrainz.org/album/<id>`
/// (a release group), `listenbrainz.org/release/<id>`,
/// `listenbrainz.org/track/<id>` or `/recording/<id>` (a recording), and
/// `musicbrainz.org/release/<id>`, `/release-group/<id>`, `/recording/<id>`.
pub fn parse_link(link: &str) -> Result<Entity> {
    let url = link.trim();
    let rest = url
        .split_once("://")
        .map_or(url, |(_, r)| r)
        .split(['?', '#'])
        .next()
        .unwrap_or("");
    let mut segs = rest.split('/').filter(|s| !s.is_empty());
    let host = segs.next().unwrap_or("").to_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    let lb = host == "listenbrainz.org" || host.ends_with(".listenbrainz.org");
    let mb = host == "musicbrainz.org" || host.ends_with(".musicbrainz.org");
    if !lb && !mb {
        bail!("not a ListenBrainz or MusicBrainz link: {url}");
    }
    let segs: Vec<&str> = segs.collect();
    for w in segs.windows(2) {
        let id = w[1].to_lowercase();
        if !is_mbid(&id) {
            continue;
        }
        let entity = match (w[0], lb) {
            ("album", true) | ("release-group", _) => Entity::ReleaseGroup(id),
            ("release", _) => Entity::Release(id),
            ("track", true) | ("recording", _) => Entity::Recording(id),
            _ => continue,
        };
        return Ok(entity);
    }
    bail!("the link doesn't point at an album, release or recording: {url}")
}

/// One track of a release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseTrack {
    pub disc: u32,
    pub position: u32,
    pub title: String,
    pub artist: String,
    pub recording_mbid: String,
    /// This track's own id on this release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_mbid: Option<String>,
    /// Seconds.
    pub length_secs: Option<u32>,
}

/// A release with its full tracklist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub mbid: String,
    pub title: String,
    pub artist: String,
    pub date: Option<String>,
    pub country: Option<String>,
    pub release_group_mbid: Option<String>,
    pub tracks: Vec<ReleaseTrack>,
}

/// One edition (release) of a release group, for choosing between them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edition {
    pub mbid: String,
    pub title: String,
    pub date: Option<String>,
    pub country: Option<String>,
    pub status: Option<String>,
    /// Media formats joined, e.g. "CD" or "2×Vinyl".
    pub format: String,
    pub track_count: u32,
}

/// `GET release/<id>` with the tracklist, artist credits and release group.
pub fn release_url(base: &str, mbid: &str) -> String {
    format!("{base}/release/{mbid}?inc=recordings+artist-credits+release-groups&fmt=json")
}

/// Browse every release in a release group, with media (track counts).
pub fn editions_url(base: &str, release_group: &str) -> String {
    format!("{base}/release?release-group={release_group}&inc=media&limit=100&fmt=json")
}

/// `GET recording/<id>` with the releases (and their groups) it's on.
pub fn recording_url(base: &str, mbid: &str) -> String {
    format!("{base}/recording/{mbid}?inc=releases+release-groups&fmt=json")
}

/// `GET release-group/<id>`, just to learn whether the id is one.
pub fn release_group_url(base: &str, mbid: &str) -> String {
    format!("{base}/release-group/{mbid}?fmt=json")
}

/// Browse the releases a recording is on, with media and release groups. A
/// recording lookup lists only 25 of them; this lists 100.
pub fn recording_releases_url(base: &str, recording: &str) -> String {
    format!("{base}/release?recording={recording}&inc=media+release-groups&limit=100&fmt=json")
}

/// The editions of release group `group` in a [`recording_releases_url`]
/// answer, i.e. the ones that have the recording.
pub fn editions_in_group(v: &Value, group: &str) -> Vec<Edition> {
    let releases: Vec<&Value> = v["releases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| {
            r["release-group"]["id"]
                .as_str()
                .is_some_and(|g| g.eq_ignore_ascii_case(group))
        })
        .collect();
    parse_editions(&serde_json::json!({ "releases": releases }))
}

/// Join an `artist-credit` array into one name, with its join phrases.
fn credit(v: &Value) -> String {
    v.as_array()
        .map(|a| {
            a.iter()
                .map(|c| {
                    format!(
                        "{}{}",
                        c["name"].as_str().unwrap_or_default(),
                        c["joinphrase"].as_str().unwrap_or_default()
                    )
                })
                .collect::<String>()
        })
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// A JSON string field, `None` when absent or blank.
fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Parse a release lookup (see [`release_url`]). Tracks without a recording
/// id are skipped. A track's artist falls back to the release's.
pub fn parse_release(v: &Value) -> Result<Release> {
    let mbid = text(&v["id"]).ok_or_else(|| anyhow!("release has no id"))?;
    let artist = credit(&v["artist-credit"]);
    let mut tracks = Vec::new();
    for (mi, medium) in v["media"].as_array().into_iter().flatten().enumerate() {
        let disc = medium["position"].as_u64().unwrap_or(mi as u64 + 1) as u32;
        for (ti, t) in medium["tracks"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let Some(rec) = text(&t["recording"]["id"]) else {
                continue;
            };
            let title = text(&t["title"])
                .or_else(|| text(&t["recording"]["title"]))
                .unwrap_or_default();
            let track_artist = Some(credit(&t["artist-credit"]))
                .filter(|a| !a.is_empty())
                .unwrap_or_else(|| artist.clone());
            let ms = t["length"]
                .as_u64()
                .or_else(|| t["recording"]["length"].as_u64());
            tracks.push(ReleaseTrack {
                disc,
                position: t["position"].as_u64().unwrap_or(ti as u64 + 1) as u32,
                title,
                artist: track_artist,
                recording_mbid: rec,
                track_mbid: text(&t["id"]),
                length_secs: ms.map(|ms| ((ms + 500) / 1000) as u32),
            });
        }
    }
    Ok(Release {
        mbid,
        title: text(&v["title"]).unwrap_or_default(),
        artist,
        date: text(&v["date"]),
        country: text(&v["country"]),
        release_group_mbid: text(&v["release-group"]["id"]),
        tracks,
    })
}

/// Parse a release browse (see [`editions_url`]) into editions.
pub fn parse_editions(v: &Value) -> Vec<Edition> {
    v["releases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let media: Vec<&Value> = r["media"].as_array().into_iter().flatten().collect();
            let mut formats: Vec<(String, u32)> = Vec::new();
            for m in &media {
                let f = text(&m["format"]).unwrap_or_else(|| "Unknown".into());
                match formats.iter_mut().find(|(x, _)| *x == f) {
                    Some((_, n)) => *n += 1,
                    None => formats.push((f, 1)),
                }
            }
            let format = formats
                .into_iter()
                .map(|(f, n)| if n > 1 { format!("{n}×{f}") } else { f })
                .collect::<Vec<_>>()
                .join(" + ");
            Some(Edition {
                mbid: text(&r["id"])?,
                title: text(&r["title"]).unwrap_or_default(),
                date: text(&r["date"]),
                country: text(&r["country"]),
                status: text(&r["status"]),
                format,
                track_count: media
                    .iter()
                    .map(|m| m["track-count"].as_u64().unwrap_or(0) as u32)
                    .sum(),
            })
        })
        .collect()
}

/// The edition auto-pick uses: official releases first, then the earliest
/// date (undated last), then list order.
pub fn pick_edition(editions: &[Edition]) -> Option<&Edition> {
    editions
        .iter()
        .enumerate()
        .min_by_key(|(i, e)| {
            (
                e.status.as_deref() != Some("Official"),
                e.date.is_none(),
                e.date.clone().unwrap_or_default(),
                *i,
            )
        })
        .map(|(_, e)| e)
}

/// The release group a recording belongs to, for fetching "its album":
/// groups whose primary type is Album with no secondary types (so not live
/// or compilations) first, then official releases, then the earliest date.
pub fn album_for_recording(v: &Value) -> Option<String> {
    v["releases"]
        .as_array()?
        .iter()
        .filter_map(|r| {
            let rg = &r["release-group"];
            let id = text(&rg["id"])?;
            let album = rg["primary-type"].as_str() == Some("Album");
            let plain = rg["secondary-types"]
                .as_array()
                .is_none_or(|a| a.is_empty());
            let date = text(&r["date"]);
            Some((
                (
                    !(album && plain),
                    !album,
                    r["status"].as_str() != Some("Official"),
                    date.is_none(),
                    date.unwrap_or_default(),
                ),
                id,
            ))
        })
        .min_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, id)| id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const RG: &str = "11111111-2222-3333-4444-555555555555";
    const REL: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

    #[test]
    fn parses_listenbrainz_and_musicbrainz_links() {
        assert_eq!(
            parse_link(&format!("https://listenbrainz.org/album/{RG}/")).unwrap(),
            Entity::ReleaseGroup(RG.into())
        );
        assert_eq!(
            parse_link(&format!("https://listenbrainz.org/release/{REL}")).unwrap(),
            Entity::Release(REL.into())
        );
        assert_eq!(
            parse_link(&format!("listenbrainz.org/track/{REL}?x=1")).unwrap(),
            Entity::Recording(REL.into())
        );
        assert_eq!(
            parse_link(&format!("https://musicbrainz.org/release-group/{RG}")).unwrap(),
            Entity::ReleaseGroup(RG.into())
        );
        assert_eq!(
            parse_link(&format!(
                "https://beta.musicbrainz.org/recording/{}",
                RG.to_uppercase()
            ))
            .unwrap(),
            Entity::Recording(RG.into())
        );
        assert!(parse_link(&format!("https://example.com/album/{RG}")).is_err());
        assert!(parse_link("https://listenbrainz.org/user/x").is_err());
        assert!(parse_link(&format!("https://musicbrainz.org/track/{RG}")).is_err());
    }

    #[test]
    fn parses_a_release_tracklist() {
        let v = json!({
            "id": REL, "title": "Album", "date": "2001-02-03", "country": "GB",
            "artist-credit": [{"name": "A", "joinphrase": " & "}, {"name": "B"}],
            "release-group": {"id": RG},
            "media": [
                {"position": 1, "tracks": [
                    {"position": 1, "title": "One", "length": 61500, "recording": {"id": "r1"}},
                    {"position": 2, "title": "Two", "artist-credit": [{"name": "C"}], "recording": {"id": "r2", "length": 2000}},
                    {"position": 3, "title": "No recording"}
                ]},
                {"position": 2, "tracks": [{"position": 1, "recording": {"id": "r3", "title": "Three"}}]}
            ]
        });
        let r = parse_release(&v).unwrap();
        assert_eq!(r.artist, "A & B");
        assert_eq!(r.release_group_mbid.as_deref(), Some(RG));
        assert_eq!(r.tracks.len(), 3);
        assert_eq!(r.tracks[0].length_secs, Some(62));
        assert_eq!(r.tracks[0].artist, "A & B");
        assert_eq!(r.tracks[1].artist, "C");
        assert_eq!(r.tracks[1].length_secs, Some(2));
        assert_eq!((r.tracks[2].disc, r.tracks[2].position), (2, 1));
        assert_eq!(r.tracks[2].title, "Three");
    }

    #[test]
    fn picks_the_earliest_official_edition() {
        let v = json!({"releases": [
            {"id": "e1", "title": "X", "status": "Bootleg", "date": "1990",
             "media": [{"format": "CD", "track-count": 10}]},
            {"id": "e2", "title": "X", "status": "Official", "date": "2005",
             "media": [{"format": "Vinyl", "track-count": 5}, {"format": "Vinyl", "track-count": 6}]},
            {"id": "e3", "title": "X", "status": "Official", "date": "1999-04",
             "media": [{"format": "CD", "track-count": 10}]},
            {"id": "e4", "title": "X", "status": "Official"}
        ]});
        let eds = parse_editions(&v);
        assert_eq!(eds.len(), 4);
        assert_eq!(eds[1].format, "2×Vinyl");
        assert_eq!(eds[1].track_count, 11);
        assert_eq!(pick_edition(&eds).unwrap().mbid, "e3");
        assert!(pick_edition(&[]).is_none());
    }

    #[test]
    fn song_editions_are_the_groups_releases_with_the_recording() {
        let v = json!({"releases": [
            {"id": "a", "title": "Album", "release-group": {"id": RG}, "media": [{"format": "CD", "track-count": 9}]},
            {"id": "b", "title": "Hits", "release-group": {"id": "other"}}
        ]});
        let eds = editions_in_group(&v, &RG.to_uppercase());
        assert_eq!(eds.len(), 1);
        assert_eq!((eds[0].mbid.as_str(), eds[0].track_count), ("a", 9));
    }

    #[test]
    fn recording_resolves_to_a_studio_album() {
        let v = json!({"releases": [
            {"id": "a", "status": "Official", "date": "1995",
             "release-group": {"id": "comp", "primary-type": "Album", "secondary-types": ["Compilation"]}},
            {"id": "b", "status": "Official", "date": "1993",
             "release-group": {"id": "single", "primary-type": "Single", "secondary-types": []}},
            {"id": "c", "status": "Official", "date": "1994",
             "release-group": {"id": "album", "primary-type": "Album", "secondary-types": []}}
        ]});
        assert_eq!(album_for_recording(&v).as_deref(), Some("album"));
        assert_eq!(album_for_recording(&json!({"releases": []})), None);
    }
}
