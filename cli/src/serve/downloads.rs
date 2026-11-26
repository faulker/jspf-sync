//! `GET /api/downloads`: what this server is downloading right now, and
//! `GET /api/downloads/history`: what it downloaded before
//! (`?outcome=&kind=&days=&text=&limit=`).
//! `POST /api/downloads/history/clear` (`{"outcome"}` or `{"all": true}`)
//! forgets past ones, and `POST /api/downloads/{id}/retry` tries a failed one
//! again the way it was started.

use super::albums::spawn_run_of;
use super::{album, known_source, setting, ApiError, App};
use crate::active::{self, Active, Outcome};
use crate::albumjobs::{self, JobState};
use crate::history::{self, Filter};
use crate::sync::{album_key, RetryMode};
use crate::log::{Kind, ALBUM_PREFIX};
use anyhow::{bail, ensure, Context, Result};
use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use jspf_sync_core::jspf::WantedTrack;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

/// Entries in a history answer unless `limit` says otherwise.
const LIMIT: usize = 100;

/// The routes in this module, merged into the main router.
pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/api/downloads", get(downloads))
        .route("/api/downloads/history", get(past))
        .route("/api/downloads/history/clear", post(clear))
        .route("/api/downloads/{id}/retry", post(retry))
}

/// Downloads as JSON, with `for` saying which playlist or album each is for,
/// what kind of `failure` it was, and whether it can be retried.
fn describe(app: &App, list: &[Active]) -> anyhow::Result<Vec<Value>> {
    let runs = app.runner.snapshot();
    list.iter()
        .map(|a| {
            let what = a
                .source
                .as_deref()
                .map(|s| match s.strip_prefix(ALBUM_PREFIX) {
                    Some(name) => json!({ "kind": "album", "title": name }),
                    None => {
                        let title = runs["playlists"][s]["title"].as_str().unwrap_or(s);
                        json!({ "kind": "playlist", "title": title, "url": s })
                    }
                });
            let mut v = serde_json::to_value(a)?;
            v["for"] = json!(what);
            v["failure"] = json!(a.failure());
            v["retryable"] = json!(a.retryable());
            Ok(v)
        })
        .collect()
}

/// Every running fetch.
async fn downloads(State(app): State<Arc<App>>) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!({ "active": describe(&app, &active::list())? })))
}

/// Ended downloads matching the filters, newest first, with how many there
/// are per outcome.
async fn past(
    State(app): State<Arc<App>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let get = |k: &str| q.get(k).map(|s| s.trim()).filter(|s| !s.is_empty());
    let days = get("days")
        .map(|d| d.parse::<u64>().context("days must be a number"))
        .transpose()?;
    let limit = get("limit")
        .map(|d| d.parse::<usize>().context("limit must be a number"))
        .transpose()?;
    let filter = Filter {
        outcome: get("outcome")
            .map(|o| Outcome::parse(o).context("unknown outcome"))
            .transpose()?,
        kind: get("kind")
            .map(|k| Kind::parse(k).context("unknown kind"))
            .transpose()?,
        since: days.map(|d| crate::runner::now().saturating_sub(d.saturating_mul(86400))),
        text: get("text").map(str::to_string),
        titles: app.runner.snapshot()["playlists"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(url, run)| Some((url.clone(), run["title"].as_str()?.to_string())))
            .collect(),
    };
    let (mut list, counts) = history::query(&filter);
    let total = list.len();
    list.truncate(limit.unwrap_or(LIMIT));
    Ok(Json(json!({
        "history": describe(&app, &list)?,
        "total": total,
        "counts": counts,
        "kept": history::kept(),
    })))
}

/// Body of `POST /api/downloads/history/clear`.
#[derive(Deserialize)]
struct Clear {
    #[serde(default)]
    outcome: Option<String>,
    #[serde(default)]
    all: bool,
}

/// `POST /api/downloads/history/clear`: forget past downloads with one
/// outcome, or all of them.
async fn clear(Json(req): Json<Clear>) -> Result<Json<Value>, ApiError> {
    let outcome = match (req.outcome.as_deref(), req.all) {
        (Some(o), false) => Some(Outcome::parse(o).context("unknown outcome")?),
        (None, true) => None,
        _ => return Err(anyhow::anyhow!("say which outcome to clear, or all").into()),
    };
    Ok(Json(json!({ "cleared": history::clear(outcome)? })))
}

/// `POST /api/downloads/{id}/retry`: try a failed download again.
async fn retry(
    State(app): State<Arc<App>>,
    Path(id): Path<u64>,
) -> Result<Json<Value>, ApiError> {
    let a = history::get(id).with_context(|| format!("no past download {id}"))?;
    if !a.retryable() {
        return Err(anyhow::anyhow!("this download can't be retried").into());
    }
    let source = a.source.clone().unwrap_or_default();
    if !source.starts_with(ALBUM_PREFIX) {
        retry_playlist(&app, &source, &a).await?;
        return Ok(Json(json!({ "started": true })));
    }
    if let Some(item) = a.item {
        let beets = app.beets_config().await?.beets();
        // The album's id can have changed since.
        let album = beets
            .rows(false, &["album_id"], &format!("id:{item}"))
            .await?
            .first()
            .and_then(|r| r.get("album_id")?.parse::<u64>().ok())
            .context("the song this was replacing is no longer in an album in beets")?;
        return album::redownload(State(app), Path((album, item))).await;
    }
    let release = a.release.clone().unwrap_or_default();
    if let Some(job) = job_for(&app, &release, &a)? {
        let dl = app.download_config().await?;
        spawn_run_of(app, dl, job, a.recordings);
        return Ok(Json(json!({ "started": true })));
    }
    let beets = app.beets_config().await?.beets();
    let album = beets
        .rows(true, &["id"], &format!("mb_albumid:{release}"))
        .await?
        .first()
        .and_then(|r| r.get("id")?.parse::<u64>().ok())
        .context("its album isn't in beets and its job is gone; add it again on the Add page")?;
    let track = match &a.recordings[..] {
        [one] => Some(one.clone()),
        _ => None,
    };
    album::fetch(State(app), Path(album), Json(album::Fetch { track })).await
}

/// The album job that has the download's recordings of `release`, if there's
/// one. Fails when it's running.
fn job_for(app: &App, release: &str, a: &Active) -> Result<Option<String>> {
    let has = |j: &&albumjobs::Job| {
        j.release.as_ref().is_some_and(|r| {
            r.mbid.eq_ignore_ascii_case(release)
                && a.recordings.iter().all(|want| {
                    r.tracks
                        .iter()
                        .any(|t| t.recording_mbid.eq_ignore_ascii_case(want))
                })
        })
    };
    let store = albumjobs::load(&app.album_jobs_file())?;
    let Some(job) = store.jobs.iter().find(has) else {
        return Ok(None);
    };
    if job.state == JobState::Running {
        bail!("its album job is already running");
    }
    Ok(Some(job.id.clone()))
}

/// Queue the download's songs of the playlist at `url` again.
async fn retry_playlist(app: &App, url: &str, a: &Active) -> Result<()> {
    ensure!(
        known_source(app, url).await?,
        "{url} isn't a picked or synced playlist any more"
    );
    let token = setting(&app.load_config().await?, "listenbrainz_token");
    let text = app
        .fetch_playlist(url, token.as_deref(), u64::MAX)
        .await?;
    let tracks = crate::jspf::parse(&text)?.tracks;
    let found = positions(&tracks, a);
    ensure!(!found.is_empty(), "the playlist no longer has this song");
    for p in found {
        app.runner
            .force_track(url.to_string(), p, RetryMode::Normal);
    }
    Ok(())
}

/// The 1-based positions of the download's songs among a playlist's `tracks`:
/// by recording, else by name, else (album mode) the album's songs.
fn positions(tracks: &[WantedTrack], a: &Active) -> Vec<usize> {
    let all = |hit: &dyn Fn(&WantedTrack) -> bool| -> Vec<usize> {
        (1..=tracks.len()).filter(|p| hit(&tracks[p - 1])).collect()
    };
    let by_id = all(&|t| {
        t.mbid
            .as_deref()
            .is_some_and(|m| a.recordings.iter().any(|r| r.eq_ignore_ascii_case(m.trim())))
    });
    if !by_id.is_empty() {
        return by_id;
    }
    let by_name = all(&|t| format!("{} - {}", t.artist, t.title) == a.label);
    if !by_name.is_empty() {
        return by_name;
    }
    let key = tracks
        .iter()
        .find(|t| {
            let album = t.album.as_deref().unwrap_or_default();
            format!("{} - {album} (album)", t.artist) == a.label
        })
        .and_then(album_key);
    match key {
        Some(k) => all(&|t| album_key(t).as_ref() == Some(&k)),
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_retry_finds_its_songs_in_the_playlist() {
        let track = |artist: &str, title: &str, album: &str, mbid: Option<&str>| WantedTrack {
            title: title.into(),
            artist: artist.into(),
            album: Some(album.into()),
            duration_secs: None,
            mbid: mbid.map(str::to_string),
        };
        let tracks = [
            track("A", "One", "X", Some("R1")),
            track("A", "Two", "X", None),
            track("B", "Two", "Y", None),
        ];
        let entry = |label: &str, recordings: &[&str]| -> Active {
            serde_json::from_value(json!({
                "id": 1, "label": label, "source": "https://p", "release": null,
                "recordings": recordings, "started_at": 1, "phase": "searching",
                "peer": null, "files": [],
            }))
            .unwrap()
        };
        assert_eq!(positions(&tracks, &entry("renamed", &["r1"])), [1]);
        assert_eq!(positions(&tracks, &entry("A - Two", &[])), [2]);
        assert_eq!(positions(&tracks, &entry("A - X (album)", &[])), [1, 2]);
        assert!(positions(&tracks, &entry("C - Gone", &["r9"])).is_empty());
    }
}
