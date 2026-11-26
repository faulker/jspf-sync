//! Minimal Subsonic API client for Navidrome: search, scan, and playlists.
//! API reference: https://www.navidrome.org/docs/developers/subsonic-api/

use crate::config::ServerConfig;
use crate::jspf::WantedTrack;
use crate::matcher;
use anyhow::{anyhow, bail, Context, Result};
use jspf_sync_core::subsonic::{self, Entry};
use rand::distributions::{Alphanumeric, DistString};
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;

const API_VERSION: &str = "1.16.1";
const CLIENT_NAME: &str = "jspf-sync";

/// A song as returned by `search3`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Song {
    pub id: String,
    pub title: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    /// Seconds.
    pub duration: Option<u32>,
    pub music_brainz_id: Option<String>,
    pub track: Option<u32>,
    pub disc_number: Option<u32>,
}

/// A playlist summary from `getPlaylists`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub song_count: Option<u32>,
    /// OpenSubsonic: true for playlists that can't be written (smart playlists).
    #[serde(default)]
    pub readonly: bool,
    /// Who owns it; public playlists of other users are listed too.
    #[serde(default)]
    pub owner: Option<String>,
}

/// Navidrome client using Subsonic token auth.
pub struct Navidrome {
    http: reqwest::Client,
    cfg: ServerConfig,
}

/// Build the Subsonic token: md5(password + salt) as lowercase hex.
pub fn auth_token(password: &str, salt: &str) -> String {
    format!("{:x}", md5::compute(format!("{password}{salt}")))
}

impl Navidrome {
    /// Create a client. No request is made until the first call.
    pub fn new(cfg: ServerConfig) -> Self {
        Self {
            http: reqwest::Client::new(),
            cfg,
        }
    }

    /// Call `/rest/<endpoint>` and return the inner `subsonic-response` object,
    /// failing if the server reports an error status.
    async fn call(&self, endpoint: &str, params: &[(&str, String)]) -> Result<Value> {
        let salt = Alphanumeric.sample_string(&mut rand::thread_rng(), 12);
        let mut query: Vec<(&str, String)> = vec![
            ("u", self.cfg.user.clone()),
            ("t", auth_token(&self.cfg.pass, &salt)),
            ("s", salt),
            ("v", API_VERSION.into()),
            ("c", CLIENT_NAME.into()),
            ("f", "json".into()),
        ];
        query.extend(params.iter().cloned());

        let url = format!("{}/rest/{endpoint}", self.cfg.url);
        let resp = self
            .http
            .get(&url)
            .query(&query)
            .send()
            .await
            .with_context(|| format!("Navidrome {endpoint}: request failed"))?;
        let status = resp.status();
        let body: Value = resp
            .json()
            .await
            .with_context(|| format!("Navidrome {endpoint}: HTTP {status}, body was not JSON"))?;
        let inner = body
            .get("subsonic-response")
            .cloned()
            .ok_or_else(|| anyhow!("Navidrome {endpoint}: missing subsonic-response"))?;
        if inner.get("status").and_then(Value::as_str) != Some("ok") {
            let msg = inner
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            bail!("Navidrome {endpoint}: {msg}");
        }
        Ok(inner)
    }

    /// Check the credentials work.
    pub async fn ping(&self) -> Result<()> {
        self.call("ping", &[]).await.map(|_| ())
    }

    /// Full-text song search.
    pub async fn search_songs(&self, query: &str) -> Result<Vec<Song>> {
        let v = self
            .call(
                "search3",
                &[
                    ("query", query.to_string()),
                    ("songCount", "25".into()),
                    ("artistCount", "0".into()),
                    ("albumCount", "0".into()),
                ],
            )
            .await?;
        match v.pointer("/searchResult3/song") {
            Some(songs) => {
                Ok(serde_json::from_value(songs.clone()).context("parsing search3 songs")?)
            }
            None => Ok(vec![]),
        }
    }

    /// Fetch one song by id. `None` when Navidrome says it doesn't exist.
    pub async fn get_song(&self, id: &str) -> Result<Option<Song>> {
        match self.call("getSong", &[("id", id.to_string())]).await {
            Ok(v) => match v.get("song") {
                Some(s) => Ok(Some(
                    serde_json::from_value(s.clone()).context("parsing getSong")?,
                )),
                None => Ok(None),
            },
            Err(e) if format!("{e:#}").to_lowercase().contains("not found") => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Find the library song for a wanted track: search "artist title" first,
    /// then the title alone, since Navidrome's search needs every word to hit.
    pub async fn find(&self, want: &WantedTrack) -> Result<Option<Song>> {
        let title = matcher::normalize_title(&want.title);
        let artist = matcher::primary_artist(&want.artist);
        for q in [format!("{artist} {title}"), title.clone()] {
            if q.trim().is_empty() {
                continue;
            }
            let songs = self.search_songs(&q).await?;
            if let Some(s) = matcher::best_match(want, &songs) {
                return Ok(Some(s.clone()));
            }
        }
        Ok(None)
    }

    /// Start a library scan and wait (up to `timeout`) for it to finish.
    pub async fn scan_and_wait(&self, timeout: Duration) -> Result<()> {
        self.call("startScan", &[]).await?;
        logi!("Navidrome scan started");
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let v = self.call("getScanStatus", &[]).await?;
            let scanning = v
                .pointer("/scanStatus/scanning")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !scanning {
                let count = v.pointer("/scanStatus/count").and_then(Value::as_u64);
                let folders = v.pointer("/scanStatus/folderCount").and_then(Value::as_u64);
                logi!(
                    "Navidrome scan finished ({} files, {} folders)",
                    count.map_or("?".into(), |c| c.to_string()),
                    folders.map_or("?".into(), |c| c.to_string())
                );
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("Navidrome scan still running after {}s", timeout.as_secs());
            }
        }
    }

    /// List the user's playlists.
    pub async fn playlists(&self) -> Result<Vec<PlaylistInfo>> {
        let v = self.call("getPlaylists", &[]).await?;
        match v.pointer("/playlists/playlist") {
            Some(p) => Ok(serde_json::from_value(p.clone()).context("parsing playlists")?),
            None => Ok(vec![]),
        }
    }

    /// The songs of a playlist in order, with their MusicBrainz ids.
    pub async fn playlist_entries(&self, id: &str) -> Result<Vec<Entry>> {
        let v = self.call("getPlaylist", &[("id", id.to_string())]).await?;
        Ok(subsonic::playlist_entries(&v))
    }

    /// The songs of a playlist in order, with their tags.
    pub async fn playlist_songs(&self, id: &str) -> Result<Vec<Song>> {
        let v = self.call("getPlaylist", &[("id", id.to_string())]).await?;
        match v.pointer("/playlist/entry") {
            Some(e) => Ok(serde_json::from_value(e.clone()).context("parsing playlist songs")?),
            None => Ok(vec![]),
        }
    }

    /// Whether this client may rewrite `p`: the user's own, not a smart playlist.
    pub fn can_write(&self, p: &PlaylistInfo) -> bool {
        !p.readonly
            && p.owner
                .as_deref()
                .is_none_or(|o| o.eq_ignore_ascii_case(&self.cfg.user))
    }

    /// Create a new playlist holding `song_ids` and return its id.
    pub async fn create_playlist(&self, name: &str, song_ids: &[String]) -> Result<String> {
        let mut params: Vec<(&str, String)> = vec![("name", name.to_string())];
        params.extend(song_ids.iter().map(|id| ("songId", id.clone())));
        let v = self.call("createPlaylist", &params).await?;
        subsonic::created_playlist_id(&v)
            .ok_or_else(|| anyhow!("createPlaylist did not return a playlist id"))
    }

    /// Replace the songs of an existing playlist with `song_ids`.
    pub async fn replace_playlist(&self, id: &str, song_ids: &[String]) -> Result<()> {
        let mut params: Vec<(&str, String)> = vec![("playlistId", id.to_string())];
        params.extend(song_ids.iter().map(|id| ("songId", id.clone())));
        self.call("createPlaylist", &params).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_matches_subsonic_spec_example() {
        // Example from the Subsonic API docs: password "sesame", salt "c19b2d".
        assert_eq!(
            auth_token("sesame", "c19b2d"),
            "26719a1196d2a940705a59634eb18eab"
        );
    }
}
