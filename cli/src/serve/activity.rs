//! `GET /api/activity`: what's running, by the menu item it belongs to.

use super::{ApiError, App};
use crate::active;
use crate::albumjobs::{self, JobState};
use crate::incomplete::{self, Area};
use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};
use std::sync::Arc;

/// The route in this module, merged into the main router.
pub fn routes() -> Router<Arc<App>> {
    Router::new().route("/api/activity", get(activity))
}

/// Text per menu item, `null` when nothing runs there.
async fn activity(State(app): State<Arc<App>>) -> Result<Json<Value>, ApiError> {
    let runs = app.runner.snapshot();
    let playlists = runs["running"].as_bool().unwrap_or(false).then(|| {
        runs["current"]
            .as_str()
            .map_or("Syncing playlists".to_string(), |t| format!("Syncing {t}"))
    });
    let busy = incomplete::busy_in();
    let of = |area| busy.as_ref().filter(|(a, _)| *a == area).map(|(_, w)| w);
    let jobs = albumjobs::load(&app.album_jobs_file())?
        .jobs
        .iter()
        .filter(|j| j.state == JobState::Running)
        .count();
    let add = match jobs {
        0 => None,
        1 => Some("Running an add job".to_string()),
        n => Some(format!("Running {n} add jobs")),
    };
    let downloads = match active::count() {
        0 => None,
        1 => Some("1 download running".to_string()),
        n => Some(format!("{n} downloads running")),
    };
    Ok(Json(json!({
        "playlists": playlists,
        "albums": of(Area::Albums),
        "incomplete": of(Area::Incomplete),
        "add": add,
        "downloads": downloads,
        "download_count": active::count(),
    })))
}
