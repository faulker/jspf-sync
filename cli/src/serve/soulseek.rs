//! `serve` routes for searching Soulseek by hand and downloading what the
//! user picks as a MusicBrainz album or song.
//!
//! `POST /api/soulseek/search` (`{"text"}`), `GET|DELETE
//! /api/soulseek/search/{id}`, `POST /api/soulseek/link` (which release and
//! tracks a link means, and which file looks like which track) and
//! `POST /api/soulseek/add` (make the job and start it). slskd keeps the
//! search results, so nothing is stored here.

use super::albums::spawn_run;
use super::{ApiError, App};
use crate::albumfill::{Pick, PickedFile};
use crate::albumjobs::{self, RecordingScope};
use crate::mbhttp;
use crate::slskd::Slskd;
use anyhow::{ensure, Context, Result};
use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use jspf_sync_core::jspf::WantedTrack;
use jspf_sync_core::musicbrainz::is_mbid;
use jspf_sync_core::slskd_api::{self as api, File};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

/// Most folders listed for one search.
const MAX_FOLDERS: usize = 200;

/// The routes in this module, merged into the main router.
pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/api/soulseek/search", post(search))
        .route("/api/soulseek/search/{id}", get(results).delete(forget))
        .route("/api/soulseek/link", post(link))
        .route("/api/soulseek/add", post(add))
}

/// Body of `POST /api/soulseek/search`.
#[derive(Deserialize)]
struct SearchReq {
    text: String,
}

/// Start a search; the page polls its results.
async fn search(
    State(app): State<Arc<App>>,
    Json(req): Json<SearchReq>,
) -> Result<Json<Value>, ApiError> {
    let text = req.text.trim();
    if text.is_empty() {
        return Err(anyhow::anyhow!("type something to search for").into());
    }
    let dl = app.download_config().await?;
    let slskd = Slskd::new(&dl.slskd_url, &dl.slskd_api_key)?;
    slskd.check().await.context("checking slskd")?;
    Ok(Json(json!({ "id": slskd.search(text).await? })))
}

/// slskd's search ids are UUIDs; anything else would reach another endpoint.
fn search_id(id: &str) -> Result<&str> {
    ensure!(is_mbid(id), "bad search id");
    Ok(id)
}

/// How a search is going and what it found so far.
async fn results(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let id = search_id(&id)?;
    let dl = app.download_config().await?;
    let slskd = Slskd::new(&dl.slskd_url, &dl.slskd_api_key)?;
    let state = slskd.search_state(id).await?;
    let responses = slskd.responses(id).await?;
    let folders = api::group_results(&responses, &dl.prefs, MAX_FOLDERS);
    Ok(Json(json!({
        "complete": state.is_complete,
        "responses": state.response_count,
        "files": state.file_count,
        "folders": folders,
    })))
}

/// Delete a search the page is done with.
async fn forget(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let id = search_id(&id)?;
    let dl = app.download_config().await?;
    Slskd::new(&dl.slskd_url, &dl.slskd_api_key)?
        .delete_search(id)
        .await;
    Ok(Json(json!({ "deleted": true })))
}

/// Body of `POST /api/soulseek/link`.
#[derive(Deserialize)]
struct LinkReq {
    /// MusicBrainz or ListenBrainz link, or a bare MusicBrainz id.
    mb: String,
    #[serde(default)]
    release: Option<String>,
    files: Vec<File>,
}

/// What the link is: its release (one track for a song), other editions to
/// choose from, and the recording each file looks like (`null` for none).
async fn link(
    State(app): State<Arc<App>>,
    Json(req): Json<LinkReq>,
) -> Result<Json<Value>, ApiError> {
    let beets = app.beets_config().await?.beets();
    let lk = albumjobs::Lookup {
        http: &app.http,
        mb_base: &app.mb_base,
        beets: &beets,
    };
    let found = albumjobs::find(&lk, &req.mb, RecordingScope::Song, req.release.as_deref()).await?;
    let id = found.default_release().context("no release to use")?;
    let mut release = mbhttp::release(&app.http, &app.mb_base, &id).await?;
    if let Some(song) = &found.song {
        release
            .tracks
            .retain(|t| t.recording_mbid.eq_ignore_ascii_case(song));
        release.tracks.truncate(1);
    }
    let wanted: Vec<WantedTrack> = release
        .tracks
        .iter()
        .map(|t| WantedTrack {
            title: t.title.clone(),
            artist: t.artist.clone(),
            album: Some(release.title.clone()),
            duration_secs: t.length_secs,
            mbid: None,
        })
        .collect();
    let mut pairs: Vec<Option<&str>> = vec![None; req.files.len()];
    if let ([_], [t]) = (&req.files[..], &release.tracks[..]) {
        pairs[0] = Some(&t.recording_mbid);
    } else {
        for (f, t) in api::pair_files_with_tracks(&req.files, &wanted) {
            pairs[f] = Some(&release.tracks[t].recording_mbid);
        }
    }
    Ok(Json(json!({
        "song": found.song.is_some(),
        "editions": found.editions,
        "pairs": pairs,
        "release": release,
    })))
}

/// Body of `POST /api/soulseek/add`.
#[derive(Deserialize)]
struct AddReq {
    mb: String,
    release: String,
    username: String,
    files: Vec<PickedFile>,
}

/// Make a job of the picked files and start it.
async fn add(
    State(app): State<Arc<App>>,
    Json(req): Json<AddReq>,
) -> Result<Json<Value>, ApiError> {
    let dl = app.download_config().await?;
    let beets = app.beets_config().await?.beets();
    let lk = albumjobs::Lookup {
        http: &app.http,
        mb_base: &app.mb_base,
        beets: &beets,
    };
    let pick = Pick {
        username: req.username,
        files: req.files,
    };
    let path = app.album_jobs_file();
    let job = albumjobs::create_picked(&lk, &path, &req.mb, &req.release, pick).await?;
    spawn_run(app.clone(), dl, job.id.clone());
    Ok(Json(json!(job)))
}
