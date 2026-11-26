//! `serve` routes for merging albums (see [`crate::albummerge`]).
//!
//! `POST /api/albums/merge/plan` (`{"ids", "base"?}`) only reads;
//! `POST /api/albums/merge` (the dialog's choices) starts a merge;
//! `POST /api/albums/merge/resume|discard` deal with one that stopped part
//! way. The merge itself runs in the background; `GET /api/incomplete` has
//! what's running and any unfinished merge.

use super::albums::rescan_navidrome;
use super::{ApiError, App};
use crate::albummerge::{self, Choices, Ctx, LIBRARY_LOCK};
use crate::beets::Beets;
use crate::incomplete::{Area, BusyGuard};
use crate::log::{album_source, SOURCE};
use crate::navidrome::Navidrome;
use anyhow::{Context, Result};
use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::MutexGuard;

/// The routes in this module, merged into the main router.
pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/api/albums/merge/plan", post(plan))
        .route("/api/albums/merge", post(start))
        .route("/api/albums/merge/resume", post(resume))
        .route("/api/albums/merge/discard", post(discard))
}

/// What a merge needs from the app.
pub(super) fn ctx<'a>(app: &'a App, beets: &'a Beets, nav: &'a Option<Navidrome>) -> Ctx<'a> {
    Ctx {
        beets,
        http: &app.http,
        mb_base: &app.mb_base,
        nav: nav.as_ref(),
        state_file: &app.runner.state_file,
    }
}

/// Claim the library for a change, or say what's in the way.
pub(super) fn claim(what: &str) -> Result<(BusyGuard, MutexGuard<'static, ()>)> {
    let busy = BusyGuard::claim(Area::Albums, what)?;
    let library = LIBRARY_LOCK
        .try_lock()
        .ok()
        .context("a playlist sync is running; try again when it's done")?;
    Ok((busy, library))
}

/// Body of `POST /api/albums/merge/plan`.
#[derive(Deserialize)]
struct PlanReq {
    ids: Vec<u64>,
    #[serde(default)]
    base: Option<u64>,
}

/// `POST /api/albums/merge/plan`: what the merge dialog shows.
async fn plan(
    State(app): State<Arc<App>>,
    Json(req): Json<PlanReq>,
) -> Result<Json<Value>, ApiError> {
    let beets = app.beets_config().await?.beets();
    let nav = app.connection().map(Navidrome::new);
    let plan = albummerge::plan(&ctx(&app, &beets, &nav), &req.ids, req.base).await?;
    Ok(Json(json!(plan)))
}

/// `POST /api/albums/merge`: check the choices, then merge in the background.
async fn start(
    State(app): State<Arc<App>>,
    Json(choices): Json<Choices>,
) -> Result<Json<Value>, ApiError> {
    let held = claim("merging albums")?;
    let beets = app.beets_config().await?.beets();
    let nav = app.connection().map(Navidrome::new);
    let journal = albummerge::start(&ctx(&app, &beets, &nav), &choices).await?;
    spawn(app.clone(), beets, journal.label, held);
    Ok(Json(json!({ "started": true })))
}

/// `POST /api/albums/merge/resume`: carry on with an unfinished merge.
async fn resume(State(app): State<Arc<App>>) -> Result<Json<Value>, ApiError> {
    let journal = albummerge::load(&albummerge::path_for(&app.runner.state_file))?
        .context("there's no merge to resume")?;
    let held = claim("merging albums")?;
    let beets = app.beets_config().await?.beets();
    spawn(app.clone(), beets, journal.label, held);
    Ok(Json(json!({ "started": true })))
}

/// `POST /api/albums/merge/discard`: forget an unfinished merge, leaving
/// everything as it is now.
async fn discard(State(app): State<Arc<App>>) -> Result<Json<Value>, ApiError> {
    let _held = claim("discarding a merge")?;
    let path = albummerge::path_for(&app.runner.state_file);
    std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    Ok(Json(json!({ "discarded": true })))
}

/// Run the journal in the background, holding the library until it's done.
fn spawn(app: Arc<App>, beets: Beets, label: String, held: (BusyGuard, MutexGuard<'static, ()>)) {
    tokio::spawn(SOURCE.scope(album_source(&label), async move {
        let _held = held;
        let nav = app.connection().map(Navidrome::new);
        if let Err(e) = albummerge::run(&ctx(&app, &beets, &nav)).await {
            logw!("Merging {label} stopped: {e:#}");
            // Files may have moved already; don't leave Navidrome behind.
            rescan_navidrome(&app).await;
        }
    }));
}
