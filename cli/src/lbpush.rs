//! Writes Navidrome-side edits back to a ListenBrainz playlist (two-way sync).

use crate::lbhttp;
use anyhow::{bail, Context, Result};
use jspf_sync_core::{jspf, listenbrainz as lb};
use serde_json::Value;
use std::collections::HashSet;

/// What `remove_recordings` achieved.
#[derive(Debug, Default)]
pub struct RemoveOutcome {
    /// Recording ids (lowercase) that are now gone from the playlist, either
    /// deleted or already absent.
    pub gone: HashSet<String>,
    /// The first deletion error, if any. Recordings whose deletion failed are
    /// not in `gone`.
    pub error: Option<String>,
}

/// ListenBrainz playlist client authenticated with a user token.
pub struct ListenBrainz {
    http: reqwest::Client,
    base: String,
    token: String,
}

impl ListenBrainz {
    /// Create a client. `base` replaces the official API base (for tests).
    pub fn new(base: &str, token: &str) -> Self {
        Self {
            http: lbhttp::client(),
            base: base.trim_end_matches('/').to_string(),
            token: token.to_string(),
        }
    }

    /// Point an official API URL at this client's base.
    fn url(&self, official: String) -> String {
        official.replacen(lb::API_BASE, &self.base, 1)
    }

    /// POST a JSON body with the token, failing on any non-success status.
    async fn post(&self, url: String, body: &Value, what: &str) -> Result<()> {
        let req = self
            .http
            .post(url)
            .header("Authorization", format!("Token {}", self.token))
            .json(body);
        let resp = lbhttp::send(req)
            .await
            .with_context(|| format!("ListenBrainz {what}: request failed"))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!(
                "ListenBrainz {what}: HTTP {status} {}",
                text.chars().take(200).collect::<String>()
            );
        }
        Ok(())
    }

    /// Append recordings to the playlist in one request.
    pub async fn add_recordings(&self, playlist_mbid: &str, recordings: &[String]) -> Result<()> {
        self.post(
            self.url(lb::item_add_url(playlist_mbid)),
            &lb::item_add_body(recordings),
            "add items",
        )
        .await
    }

    /// Fetch the playlist's current JSPF text (with the token, so private
    /// playlists work).
    pub async fn fetch_playlist(&self, playlist_mbid: &str) -> Result<String> {
        let req = self
            .http
            .get(self.url(lb::playlist_url(playlist_mbid)))
            .header("Authorization", format!("Token {}", self.token));
        let resp = lbhttp::send(req)
            .await
            .context("ListenBrainz get playlist: request failed")?;
        let status = resp.status();
        if !status.is_success() {
            bail!("ListenBrainz get playlist: HTTP {status}");
        }
        resp.text()
            .await
            .context("ListenBrainz get playlist: reading body")
    }

    /// Delete every occurrence of the given recordings from the playlist.
    /// Failing to read the playlist is an error; failed deletions are reported
    /// in the outcome so the rest still go through.
    pub async fn remove_recordings(
        &self,
        playlist_mbid: &str,
        recordings: &[String],
    ) -> Result<RemoveOutcome> {
        let text = self.fetch_playlist(playlist_mbid).await?;
        let present = jspf::track_recording_mbids(&text)?;

        let mut outcome = RemoveOutcome {
            gone: recordings.iter().map(|m| m.to_lowercase()).collect(),
            error: None,
        };
        for pos in lb::delete_positions(&present, recordings) {
            let url = self.url(lb::item_delete_url(playlist_mbid));
            if let Err(e) = self
                .post(url, &lb::item_delete_body(pos, 1), "delete item")
                .await
            {
                if let Some(m) = &present[pos] {
                    outcome.gone.remove(&m.to_lowercase());
                }
                outcome.error.get_or_insert(e.to_string());
            }
        }
        Ok(outcome)
    }
}
