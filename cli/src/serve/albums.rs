//! `serve` routes for the incomplete albums list and album jobs.
//!
//! `GET /api/library/albums`, `GET /api/incomplete`,
//! `POST /api/incomplete/scan` (`{"id"}` for one album, no body for all),
//! `POST /api/incomplete/ignore` (`{"ids", "track"?, "ignored"}`),
//! `POST /api/incomplete/fetch` (`{"ids": [..]}`, `{"all": true}`, or
//! `{"ids": [id], "track": "<recording mbid>"}` for one track),
//! `GET|POST /api/albums` (`{"url", "release"?}`), and
//! `POST /api/albums/{id}/edition|retry|done`. Scans, fetches and job runs
//! go to the background; the page polls the GET routes. Their log lines are
//! tagged with an `album:` source so the Logs tab can filter them.

use super::{ApiError, App};
use crate::albummerge;
use crate::albumjobs::{self, EditionMode, JobState, RecordingScope};
use crate::config::DownloadConfig;
use crate::ignored::{self, Ignored};
use crate::incomplete;
use crate::libscan;
use crate::local_settings;
use crate::log::{album_source, SOURCE};
use crate::navidrome::Navidrome;
use anyhow::{Context, Result};
use axum::extract::{Path as UrlPath, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long a background fetch or album job may download and import.
pub(super) const RUN_TIMEOUT: Duration = Duration::from_secs(3600);

/// Why the last scan failed, until another one starts.
static SCAN_FAILED: Mutex<Option<String>> = Mutex::new(None);

/// Note (or clear) why the last scan failed.
fn note_scan(why: Option<String>) {
    *SCAN_FAILED.lock().unwrap_or_else(|e| e.into_inner()) = why;
}

/// The routes in this module, merged into the main router.
pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/api/incomplete", get(list_incomplete))
        .route("/api/library/albums", get(library_albums))
        .route("/api/incomplete/scan", post(scan))
        .route("/api/incomplete/fetch", post(fetch))
        .route("/api/incomplete/ignore", post(ignore))
        .route("/api/albums", get(list_jobs).post(add_job))
        .route("/api/albums/{id}/edition", post(choose_edition))
        .route("/api/albums/{id}/retry", post(retry_job))
        .route("/api/albums/{id}/done", post(done_job))
}

impl App {
    /// The incomplete albums cache, beside the sync state.
    pub(super) fn incomplete_file(&self) -> PathBuf {
        incomplete::path_for(&self.runner.state_file)
    }

    /// The album jobs store, beside the sync state.
    pub(super) fn album_jobs_file(&self) -> PathBuf {
        albumjobs::path_for(&self.runner.state_file)
    }

    /// The ignored albums and songs, beside the sync state.
    pub(super) fn ignored_file(&self) -> PathBuf {
        ignored::path_for(&self.runner.state_file)
    }

    /// slskd and beets settings, or why they aren't usable yet.
    pub(super) async fn download_config(&self) -> Result<DownloadConfig> {
        let config = self.load_config().await?;
        DownloadConfig::from_lookup(
            |k| local_settings::env_fallback(&config, k),
            &self.settings_dir(),
        )
    }
}

/// Start a Navidrome scan (when connected) so new tracks show up.
pub(super) async fn rescan_navidrome(app: &App) {
    if let Some(nav) = app.connection() {
        if let Err(e) = Navidrome::new(nav)
            .scan_and_wait(Duration::from_secs(600))
            .await
        {
            logw!("Navidrome scan failed: {e:#}");
        }
    }
}

/// `GET /api/incomplete`: the cached scan, what's running, and any
/// unfinished merge.
async fn list_incomplete(State(app): State<Arc<App>>) -> Result<Json<Value>, ApiError> {
    let cache = incomplete::load(&app.incomplete_file())?;
    let merge = albummerge::load(&albummerge::path_for(&app.runner.state_file))?
        .map(|j| json!({ "label": j.label, "error": j.error, "files_done": j.files_done }));
    Ok(Json(
        json!({
            "cache": cache,
            "busy": incomplete::busy(),
            "merge": merge,
            "ignored": Ignored::load(&app.ignored_file())?,
            "scan_failed": SCAN_FAILED.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        }),
    ))
}

/// `GET /api/library/albums`: every album beets has.
async fn library_albums(State(app): State<Arc<App>>) -> Result<Json<Value>, ApiError> {
    let albums = app.beets_config().await?.beets().albums().await?;
    Ok(Json(json!({ "albums": albums })))
}

/// Body of `POST /api/incomplete/ignore`.
#[derive(Deserialize)]
struct IgnoreReq {
    ids: Vec<u64>,
    /// Recording id of one song of the single album in `ids`.
    #[serde(default)]
    track: Option<String>,
    ignored: bool,
}

/// `POST /api/incomplete/ignore`: (un)ignore the missing songs of albums, or
/// one song. Albums are named by beets id but remembered by release.
async fn ignore(
    State(app): State<Arc<App>>,
    Json(req): Json<IgnoreReq>,
) -> Result<Json<Value>, ApiError> {
    if req.ids.is_empty() {
        return Err(anyhow::anyhow!("pick at least one album").into());
    }
    if req.track.is_some() && req.ids.len() != 1 {
        return Err(anyhow::anyhow!("ignoring a song takes exactly one album id").into());
    }
    let cache = incomplete::load(&app.incomplete_file())?;
    let beets = app.beets_config().await?.beets();
    let mut found = Vec::new();
    for id in &req.ids {
        // An album page can list missing songs no scan has seen yet.
        found.push(match cache.albums.iter().find(|a| a.album_id == *id) {
            Some(a) => (
                a.release_mbid.clone(),
                format!("{} - {}", a.albumartist, a.album),
            ),
            None => {
                let rows = beets
                    .rows(true, &["mb_albumid"], &format!("id:{id}"))
                    .await?;
                let release = rows
                    .first()
                    .and_then(|r| albummerge::opt(r, "mb_albumid"))
                    .with_context(|| format!("album {id} has no MusicBrainz release"))?;
                (release, beets.album_name(*id).await?.unwrap_or_default())
            }
        });
    }
    Ignored::update(&app.ignored_file(), |i| {
        for (release, label) in &found {
            i.set(release, label, req.track.as_deref(), req.ignored);
        }
    })?;
    Ok(Json(json!({ "saved": found.len() })))
}

/// `POST /api/incomplete/scan`: update beets and rescan the library, or the
/// one album named by `{"id"}`, in the background.
async fn scan(
    State(app): State<Arc<App>>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let id = if body.is_empty() {
        None
    } else {
        let v: Value = serde_json::from_slice(&body).context("parsing the scan request")?;
        Some(v["id"].as_u64().context("id must be a beets album id")?)
    };
    if let Some(b) = incomplete::busy() {
        return Err(anyhow::anyhow!("already busy: {b}").into());
    }
    incomplete::no_unfinished_merge(&app.runner.state_file)?;
    let cfg = app.beets_config().await?;
    let dl = app.download_config().await.ok();
    let beets = cfg.beets();
    note_scan(None);
    if let Some(id) = id {
        let name = beets
            .album_name(id)
            .await?
            .with_context(|| format!("beets has no album {id}"))?;
        tokio::spawn(SOURCE.scope(album_source(&name), async move {
            let skip = libscan::protected(dl.as_ref(), &cfg).await;
            let path = app.incomplete_file();
            if let Err(e) =
                incomplete::scan_one(&beets, &path, id, &name, skip.as_deref()).await
            {
                logw!("Scanning {name} failed: {e:#}");
                note_scan(Some(format!("Scanning {name} failed: {e:#}")));
            }
            rescan_navidrome(&app).await;
        }));
        return Ok(Json(json!({ "started": true })));
    }
    tokio::spawn(
        SOURCE.scope(album_source("Incomplete albums scan"), async move {
            let skip = libscan::protected(dl.as_ref(), &cfg).await;
            let path = app.incomplete_file();
            if let Err(e) = incomplete::scan(&beets, &path, skip.as_deref()).await {
                logw!("Incomplete album scan failed: {e:#}");
                note_scan(Some(format!("The scan failed: {e:#}")));
            }
            rescan_navidrome(&app).await;
        }),
    );
    Ok(Json(json!({ "started": true })))
}

/// Body of `POST /api/incomplete/fetch`.
#[derive(Deserialize)]
pub(super) struct FetchReq {
    #[serde(default)]
    pub(super) ids: Vec<u64>,
    #[serde(default)]
    pub(super) all: bool,
    /// Recording id of the one track to fetch from the single album in `ids`.
    #[serde(default)]
    pub(super) track: Option<String>,
}

/// `POST /api/incomplete/fetch`: fetch the missing tracks of some (or all)
/// listed albums in the background.
async fn fetch(
    State(app): State<Arc<App>>,
    Json(req): Json<FetchReq>,
) -> Result<Json<Value>, ApiError> {
    start_fetch(app, req).await
}

/// Check a fetch request and start it in the background.
pub(super) async fn start_fetch(
    app: Arc<App>,
    req: FetchReq,
) -> Result<Json<Value>, ApiError> {
    if let Some(b) = incomplete::busy() {
        return Err(anyhow::anyhow!("already busy: {b}").into());
    }
    let path = app.incomplete_file();
    let cache = incomplete::load(&path)?;
    let ignored = Ignored::load(&app.ignored_file())?;
    let wanted = |a: &&incomplete::IncompleteAlbum| ignored.wanted(a).is_some();
    let ids: Vec<u64> = if req.all {
        cache.albums.iter().filter(wanted).map(|a| a.album_id).collect()
    } else {
        req.ids
    };
    if ids.is_empty() {
        return Err(anyhow::anyhow!("pick at least one album").into());
    }
    if let Some(id) = ids
        .iter()
        .find(|id| !cache.albums.iter().any(|a| a.album_id == **id))
    {
        return Err(anyhow::anyhow!("album {id} isn't in the last scan").into());
    }
    let mut left = cache.albums.iter().filter(wanted);
    if req.track.is_none() && !left.any(|a| ids.contains(&a.album_id)) {
        return Err(anyhow::anyhow!("every missing song there is ignored").into());
    }
    // One album is named in the log; a batch shares one label.
    let source = match &ids[..] {
        [id] => cache
            .albums
            .iter()
            .find(|a| a.album_id == *id)
            .map(|a| album_source(&format!("{} - {}", a.albumartist, a.album)))
            .unwrap_or_else(|| album_source("Incomplete albums")),
        _ => album_source("Incomplete albums"),
    };
    if let Some(track) = req.track {
        let [id] = ids[..] else {
            return Err(anyhow::anyhow!("a track fetch takes exactly one album id").into());
        };
        incomplete::only_track(&cache, id, &track)?;
        let dl = app.download_config().await?;
        tokio::spawn(SOURCE.scope(source, async move {
            match incomplete::fetch_track(&dl, &path, id, &track, RUN_TIMEOUT).await {
                Ok(()) => rescan_navidrome(&app).await,
                Err(e) => logw!("Fetching a missing album track failed: {e:#}"),
            }
        }));
        return Ok(Json(json!({ "started": 1 })));
    }
    let dl = app.download_config().await?;
    let count = ids.len();
    tokio::spawn(SOURCE.scope(source, async move {
        match incomplete::fetch(&dl, &path, &ids, RUN_TIMEOUT).await {
            Ok(()) => rescan_navidrome(&app).await,
            Err(e) => logw!("Fetching missing album tracks failed: {e:#}"),
        }
    }));
    Ok(Json(json!({ "started": count })))
}

/// `GET /api/albums`: every album job.
async fn list_jobs(State(app): State<Arc<App>>) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!(albumjobs::load(&app.album_jobs_file())?)))
}

/// Run job `id` in the background, then rescan Navidrome.
pub(super) fn spawn_run(app: Arc<App>, dl: DownloadConfig, id: String) {
    spawn_run_of(app, dl, id, Vec::new());
}

/// [`spawn_run`] for only these recordings of the job, or all when empty.
pub(super) fn spawn_run_of(app: Arc<App>, dl: DownloadConfig, id: String, only: Vec<String>) {
    let label =
        albumjobs::get(&app.album_jobs_file(), &id).map_or_else(|_| id.clone(), |j| j.label());
    tokio::spawn(SOURCE.scope(album_source(&label), async move {
        match albumjobs::run(&dl, &app.album_jobs_file(), &id, RUN_TIMEOUT, &only).await {
            Ok(_) => rescan_navidrome(&app).await,
            Err(e) => logw!("Album job {id} failed: {e:#}"),
        }
    }));
}

/// Body of `POST /api/albums`.
#[derive(Deserialize)]
struct AddReq {
    url: String,
    #[serde(default)]
    release: Option<String>,
}

/// `POST /api/albums`: make a job from a link. It starts right away unless
/// it waits for an edition to be picked.
async fn add_job(
    State(app): State<Arc<App>>,
    Json(req): Json<AddReq>,
) -> Result<Json<Value>, ApiError> {
    let dl = app.download_config().await?;
    let config = app.load_config().await?;
    let mode = EditionMode::from_setting(
        crate::settings::text_setting(&config, "album_edition").as_deref(),
    );
    let path = app.album_jobs_file();
    let release = req.release.filter(|r| !r.trim().is_empty());
    let beets = app.beets_config().await?.beets();
    let lk = albumjobs::Lookup {
        http: &app.http,
        mb_base: &app.mb_base,
        beets: &beets,
    };
    let job = albumjobs::create(
        &lk,
        &path,
        &req.url,
        RecordingScope::Song,
        mode,
        release.as_deref(),
    )
    .await?;
    if job.state == JobState::Queued {
        spawn_run(app.clone(), dl, job.id.clone());
    }
    Ok(Json(json!(job)))
}

/// Body of `POST /api/albums/{id}/edition`.
#[derive(Deserialize)]
struct EditionReq {
    release: String,
}

/// `POST /api/albums/{id}/edition`: pick the edition, then start the job.
async fn choose_edition(
    State(app): State<Arc<App>>,
    UrlPath(id): UrlPath<String>,
    Json(req): Json<EditionReq>,
) -> Result<Json<Value>, ApiError> {
    let dl = app.download_config().await?;
    let path = app.album_jobs_file();
    let beets = app.beets_config().await?.beets();
    let lk = albumjobs::Lookup {
        http: &app.http,
        mb_base: &app.mb_base,
        beets: &beets,
    };
    let job = albumjobs::choose_edition(&lk, &path, &id, &req.release).await?;
    spawn_run(app.clone(), dl, job.id.clone());
    Ok(Json(json!(job)))
}

/// `POST /api/albums/{id}/retry`: run the job again for its missing tracks.
/// `{"search": true}` drops the files picked for it and searches instead.
async fn retry_job(
    State(app): State<Arc<App>>,
    UrlPath(id): UrlPath<String>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let job = albumjobs::get(&app.album_jobs_file(), &id)?;
    match job.state {
        JobState::Running => return Err(anyhow::anyhow!("this job is already running").into()),
        JobState::ChooseEdition => return Err(anyhow::anyhow!("pick an edition first").into()),
        _ => {}
    }
    let search = !body.is_empty() && {
        let v: Value = serde_json::from_slice(&body).context("parsing the retry request")?;
        v["search"].as_bool().unwrap_or(false)
    };
    let dl = app.download_config().await?;
    if search {
        albumjobs::drop_pick(&app.album_jobs_file(), &id)?;
    }
    spawn_run(app.clone(), dl, id);
    Ok(Json(json!({ "started": true })))
}

/// `POST /api/albums/{id}/done`: mark the job complete (removes it).
async fn done_job(
    State(app): State<Arc<App>>,
    UrlPath(id): UrlPath<String>,
) -> Result<Json<Value>, ApiError> {
    let job =
        albumjobs::complete(&app.album_jobs_file(), &id).context("marking the job complete")?;
    Ok(Json(json!({ "removed": job.id })))
}
