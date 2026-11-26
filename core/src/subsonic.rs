//! Helpers for building Subsonic API URIs and reading their JSON responses,
//! used by the Navidrome client.

use anyhow::{anyhow, bail, Result};
use serde_json::Value;

/// Percent-encode a query component (RFC 3986 unreserved characters pass through).
pub fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Build `endpoint?k=v&k=v` with every value encoded. Keys may repeat.
pub fn uri(endpoint: &str, params: &[(&str, &str)]) -> String {
    let q: Vec<String> = params
        .iter()
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect();
    if q.is_empty() {
        endpoint.to_string()
    } else {
        format!("{endpoint}?{}", q.join("&"))
    }
}

/// Parse a Subsonic JSON response and return the inner `subsonic-response`
/// object, or the server's error message.
pub fn parse_response(body: &str) -> Result<Value> {
    let v: Value =
        serde_json::from_str(body).map_err(|e| anyhow!("Subsonic response was not JSON: {e}"))?;
    let inner = v
        .get("subsonic-response")
        .cloned()
        .ok_or_else(|| anyhow!("missing subsonic-response"))?;
    if inner.get("status").and_then(Value::as_str) != Some("ok") {
        let msg = inner
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        bail!("{msg}");
    }
    Ok(inner)
}

/// Find a playlist id by name (ignoring case and surrounding spaces) in a
/// `getPlaylists` response. An exact-case match wins over a case-insensitive one.
/// Read-only (smart) playlists are skipped, since they can't be written.
pub fn find_playlist_id(get_playlists: &Value, name: &str) -> Option<String> {
    let all = get_playlists.pointer("/playlists/playlist")?.as_array()?;
    let lists: Vec<&Value> = all
        .iter()
        .filter(|p| p.get("readonly").and_then(Value::as_bool) != Some(true))
        .collect();
    let name_of = |p: &Value| {
        p.get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    let want = name.trim();
    lists
        .iter()
        .find(|p| name_of(p) == want)
        .or_else(|| {
            lists
                .iter()
                .find(|p| name_of(p).to_lowercase() == want.to_lowercase())
        })
        .and_then(|p| p.get("id").and_then(Value::as_str))
        .map(str::to_string)
}

/// One song in a `getPlaylist` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    /// MusicBrainz recording id (OpenSubsonic `musicBrainzId`), if known.
    pub mbid: Option<String>,
    /// "Artist - Title" for log messages (the id when the server sent neither).
    pub label: String,
}

/// The songs of a `getPlaylist` response, in order.
pub fn playlist_entries(get_playlist: &Value) -> Vec<Entry> {
    let Some(entries) = get_playlist
        .pointer("/playlist/entry")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|e| {
            let id = e.get("id")?.as_str()?.to_string();
            let field = |k: &str| e.get(k).and_then(Value::as_str).unwrap_or("");
            let label = match (field("artist"), field("title")) {
                ("", "") => id.clone(),
                (a, t) => format!("{a} - {t}"),
            };
            Some(Entry {
                id,
                label,
                mbid: e
                    .get("musicBrainzId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from),
            })
        })
        .collect()
}

/// The id of the playlist in a `createPlaylist` response.
pub fn created_playlist_id(create_playlist: &Value) -> Option<String> {
    create_playlist
        .pointer("/playlist/id")
        .and_then(Value::as_str)
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn builds_encoded_uri_with_repeated_keys() {
        assert_eq!(
            uri(
                "createPlaylist",
                &[
                    ("u", "al ice"),
                    ("name", "Mix & Match"),
                    ("songId", "a"),
                    ("songId", "b")
                ]
            ),
            "createPlaylist?u=al%20ice&name=Mix%20%26%20Match&songId=a&songId=b"
        );
        assert_eq!(uri("startScan", &[]), "startScan");
        assert_eq!(encode("é"), "%C3%A9");
    }

    #[test]
    fn parses_ok_and_error_responses() {
        let ok = r#"{"subsonic-response":{"status":"ok","playlists":{"playlist":[{"id":"p1","name":"Mix"}]}}}"#;
        let v = parse_response(ok).unwrap();
        assert_eq!(find_playlist_id(&v, "Mix").as_deref(), Some("p1"));
        assert_eq!(find_playlist_id(&v, "Nope"), None);
        let err = r#"{"subsonic-response":{"status":"failed","error":{"code":50,"message":"not admin"}}}"#;
        assert_eq!(parse_response(err).unwrap_err().to_string(), "not admin");
        assert!(find_playlist_id(&json!({}), "x").is_none());
    }

    #[test]
    fn finds_playlists_and_reads_entries() {
        let lists = serde_json::json!({"playlists": {"playlist": [
            {"id": "0", "name": "Road Trip", "readonly": true},
            {"id": "1", "name": "road trip"}, {"id": "2", "name": "Road Trip"}
        ]}});
        assert_eq!(find_playlist_id(&lists, "Road Trip").as_deref(), Some("2"));
        assert_eq!(
            find_playlist_id(&lists, " ROAD TRIP ").as_deref(),
            Some("1")
        );
        assert_eq!(find_playlist_id(&lists, "nope"), None);
        let pl = serde_json::json!({"playlist": {"id": "9", "entry": [
            {"id": "s1", "musicBrainzId": "r1", "artist": "M83", "title": "Wait"}, {"id": "s2", "musicBrainzId": ""}, {"id": "s3"}
        ]}});
        let e = playlist_entries(&pl);
        assert_eq!(
            e.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            ["s1", "s2", "s3"]
        );
        assert_eq!(
            (e[0].mbid.as_deref(), e[1].mbid.as_deref()),
            (Some("r1"), None)
        );
        assert_eq!(
            (e[0].label.as_str(), e[2].label.as_str()),
            ("M83 - Wait", "s3")
        );
        assert!(playlist_entries(&serde_json::json!({"playlist": {"id": "9"}})).is_empty());
        assert_eq!(created_playlist_id(&pl).as_deref(), Some("9"));
    }
}
