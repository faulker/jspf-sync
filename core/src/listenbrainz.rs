//! ListenBrainz playlist helpers: URL building and listing parsing. No I/O.
//!
//! API docs: https://listenbrainz.readthedocs.io/en/latest/users/api/playlist.html

use anyhow::{Context, Result};
use serde_json::Value;

pub const API_BASE: &str = "https://api.listenbrainz.org";
const WEB_PLAYLIST_PREFIX: &str = "https://listenbrainz.org/playlist/";
/// How many of the newest playlists are looked at per poll.
pub const LISTING_COUNT: u32 = 25;

/// Which of a user's playlist lists to watch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListKind {
    /// Playlists the user created (or copied).
    Mine,
    /// Playlists generated for the user (Weekly Jams, Weekly Exploration, Daily Jams).
    CreatedFor,
}

impl ListKind {
    /// Short tag used in KV keys and logs.
    pub fn tag(self) -> &'static str {
        match self {
            ListKind::Mine => "mine",
            ListKind::CreatedFor => "createdfor",
        }
    }
}

/// API URL listing a user's `count` newest playlists of one kind.
pub fn listing_url(user: &str, kind: ListKind, count: u32) -> String {
    let path = match kind {
        ListKind::Mine => "playlists",
        ListKind::CreatedFor => "playlists/createdfor",
    };
    format!(
        "{API_BASE}/1/user/{}/{path}?count={count}",
        encode_segment(user)
    )
}

/// Web link for a playlist, as shown in the browser's address bar.
pub fn web_url(mbid: &str) -> String {
    format!("{WEB_PLAYLIST_PREFIX}{mbid}")
}

/// API URL returning one playlist (with tracks) as JSPF.
pub fn playlist_url(mbid: &str) -> String {
    format!("{API_BASE}/1/playlist/{mbid}")
}

/// Turn a ListenBrainz web playlist link into its API URL, so users can paste
/// what's in the browser's address bar. Other URLs are returned unchanged.
pub fn to_api_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix(WEB_PLAYLIST_PREFIX)
        .or_else(|| trimmed.strip_prefix("https://www.listenbrainz.org/playlist/"));
    match rest {
        Some(id) if !id.is_empty() && !id.contains('/') => playlist_url(id),
        _ => url.trim().to_string(),
    }
}

/// The playlist MBID in a ListenBrainz playlist web link or API URL.
pub fn playlist_mbid(url: &str) -> Option<String> {
    let api = to_api_url(url);
    let id = api.strip_prefix(&format!("{API_BASE}/1/playlist/"))?;
    (!id.is_empty() && !id.contains(['/', '?', '#'])).then(|| id.to_string())
}

/// API URL that appends recordings to a playlist (POST, token required).
pub fn item_add_url(playlist_mbid: &str) -> String {
    format!("{API_BASE}/1/playlist/{playlist_mbid}/item/add")
}

/// API URL that deletes playlist items by position (POST, token required).
pub fn item_delete_url(playlist_mbid: &str) -> String {
    format!("{API_BASE}/1/playlist/{playlist_mbid}/item/delete")
}

/// Body for `item/add`: a JSPF playlist holding the recordings to append.
pub fn item_add_body(recording_mbids: &[String]) -> Value {
    let tracks: Vec<Value> = recording_mbids
        .iter()
        .map(|m| serde_json::json!({ "identifier": format!("https://musicbrainz.org/recording/{m}") }))
        .collect();
    serde_json::json!({ "playlist": { "track": tracks } })
}

/// Body for `item/delete`: remove `count` items starting at `index`.
pub fn item_delete_body(index: usize, count: usize) -> Value {
    serde_json::json!({ "index": index, "count": count })
}

/// Positions to delete so that every recording in `remove` disappears from a
/// playlist whose tracks have the given recording ids. Highest first, so
/// deleting one at a time doesn't shift the ones still to go.
pub fn delete_positions(track_mbids: &[Option<String>], remove: &[String]) -> Vec<usize> {
    let mut out: Vec<usize> = track_mbids
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            m.as_ref()
                .is_some_and(|m| remove.iter().any(|r| r.eq_ignore_ascii_case(m)))
        })
        .map(|(i, _)| i)
        .collect();
    out.reverse();
    out
}

/// True for URLs on the ListenBrainz API host, which may need the user token.
pub fn is_api_url(url: &str) -> bool {
    url.starts_with(&format!("{API_BASE}/"))
}

/// Percent-encode a path segment (usernames may contain spaces etc.).
fn encode_segment(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A playlist from a listing (listings carry no tracks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub mbid: String,
    pub title: String,
    /// `last_modified_at` from the playlist extension, falling back to `date`.
    pub modified: String,
}

/// Parse a `/1/user/<user>/playlists[/createdfor]` response.
pub fn parse_listing(v: &Value) -> Result<Vec<Listed>> {
    let items = v
        .get("playlists")
        .and_then(Value::as_array)
        .context("ListenBrainz listing has no 'playlists' array")?;
    let mut out = Vec::new();
    for item in items {
        let p = item.get("playlist").unwrap_or(item);
        let Some(id) = p.get("identifier").and_then(Value::as_str) else {
            continue;
        };
        let mbid = id
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_string();
        if mbid.is_empty() {
            continue;
        }
        let modified = p
            .pointer("/extension/https:~1~1musicbrainz.org~1doc~1jspf#playlist/last_modified_at")
            .or_else(|| p.get("date"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let title = p
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        out.push(Listed {
            mbid,
            title,
            modified,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn urls() {
        assert_eq!(
            listing_url("rob", ListKind::Mine, LISTING_COUNT),
            "https://api.listenbrainz.org/1/user/rob/playlists?count=25"
        );
        assert_eq!(
            listing_url("a b", ListKind::CreatedFor, 100),
            "https://api.listenbrainz.org/1/user/a%20b/playlists/createdfor?count=100"
        );
        assert_eq!(web_url("abc"), "https://listenbrainz.org/playlist/abc");
        assert_eq!(to_api_url(&web_url("abc")), playlist_url("abc"));
        assert_eq!(
            playlist_url("abc"),
            "https://api.listenbrainz.org/1/playlist/abc"
        );
    }

    #[test]
    fn web_links_become_api_urls() {
        assert_eq!(
            to_api_url(" https://listenbrainz.org/playlist/66732a87-43a0/ "),
            "https://api.listenbrainz.org/1/playlist/66732a87-43a0"
        );
        assert_eq!(
            to_api_url("https://example.com/x.jspf"),
            "https://example.com/x.jspf"
        );
        assert_eq!(
            to_api_url("https://api.listenbrainz.org/1/playlist/abc"),
            "https://api.listenbrainz.org/1/playlist/abc"
        );
        assert!(is_api_url("https://api.listenbrainz.org/1/playlist/abc"));
        assert!(!is_api_url("https://api.listenbrainz.org.evil.com/x"));
    }

    #[test]
    fn parses_listing_shape() {
        let v = json!({"count": 2, "playlists": [
            {"playlist": {
                "identifier": "https://listenbrainz.org/playlist/aaa",
                "title": "Daily Jams",
                "date": "2026-11-15T00:00:00+00:00",
                "extension": {"https://musicbrainz.org/doc/jspf#playlist": {
                    "last_modified_at": "2026-11-15T01:00:00+00:00"
                }},
                "track": []
            }},
            {"playlist": {"identifier": "https://listenbrainz.org/playlist/bbb", "date": "2026-01-01"}},
            {"playlist": {"title": "no identifier"}}
        ]});
        let l = parse_listing(&v).unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(
            l[0],
            Listed {
                mbid: "aaa".into(),
                title: "Daily Jams".into(),
                modified: "2026-11-15T01:00:00+00:00".into()
            }
        );
        assert_eq!(l[1].modified, "2026-01-01");
        assert!(parse_listing(&json!({"error": "nope"})).is_err());
    }

    #[test]
    fn write_back_helpers() {
        assert_eq!(
            playlist_mbid("https://listenbrainz.org/playlist/p1/").as_deref(),
            Some("p1")
        );
        assert_eq!(
            playlist_mbid("https://api.listenbrainz.org/1/playlist/p1").as_deref(),
            Some("p1")
        );
        assert_eq!(playlist_mbid("https://example.com/x.jspf"), None);
        assert_eq!(
            item_add_url("p1"),
            "https://api.listenbrainz.org/1/playlist/p1/item/add"
        );
        assert_eq!(
            item_add_body(&["r1".into()]),
            serde_json::json!({"playlist": {"track": [{"identifier": "https://musicbrainz.org/recording/r1"}]}})
        );
        assert_eq!(
            item_delete_body(3, 1),
            serde_json::json!({"index": 3, "count": 1})
        );
        let tracks = vec![
            Some("r1".to_string()),
            None,
            Some("R2".to_string()),
            Some("r1".to_string()),
        ];
        assert_eq!(
            delete_positions(&tracks, &["r1".into(), "r2".into()]),
            vec![3, 2, 0]
        );
    }
}
