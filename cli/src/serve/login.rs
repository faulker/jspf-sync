//! `serve` routes for the optional login (see [`crate::auth`]).
//!
//! `POST /api/login` (`{"user", "password"}`) signs in, `POST /api/logout`
//! signs out, and `GET|PUT /api/login/settings` show and change the login.
//! The gate itself is in `guard` (serve.rs).

use super::{ApiError, App};
use crate::auth::{self, Login};
use crate::{local_settings, runner};
use anyhow::{anyhow, Context};
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

/// The routes in this module, merged into the main router.
pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/api/login", post(sign_in))
        .route("/api/logout", post(sign_out))
        .route("/api/login/settings", get(show).put(save))
}

/// Whether the request's session is a live one of `login`.
pub(super) fn signed_in(app: &App, headers: &HeaderMap, login: &Login) -> bool {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|c| c.to_str().ok())
        .filter_map(auth::session_cookie)
        .any(|t| app.sessions.valid(t, login, runner::now()))
}

/// A `Set-Cookie` value; an empty token removes the cookie.
fn cookie(token: &str) -> String {
    let age = if token.is_empty() { 0 } else { auth::SESSION_SECS };
    format!(
        "{}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={age}",
        auth::COOKIE
    )
}

/// Body of `POST /api/login`.
#[derive(Deserialize)]
struct Credentials {
    user: String,
    password: String,
}

/// `POST /api/login`: check the password and start a session.
async fn sign_in(
    State(app): State<Arc<App>>,
    Json(c): Json<Credentials>,
) -> Result<Response, ApiError> {
    let Some(login) = auth::login(&app.load_config().await?)? else {
        return Ok(Json(json!({ "signed_in": true })).into_response());
    };
    if !app.sessions.attempt(&login, &c.user, &c.password).await? {
        logw!("A sign-in to the web page failed");
        let body = Json(json!({ "error": "wrong username or password" }));
        return Ok((StatusCode::UNAUTHORIZED, body).into_response());
    }
    let token = app.sessions.start(&login, runner::now());
    let set = [(header::SET_COOKIE, cookie(&token))];
    Ok((set, Json(json!({ "signed_in": true }))).into_response())
}

/// `POST /api/logout`: end this browser's session.
async fn sign_out(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    for c in headers.get_all(header::COOKIE) {
        if let Some(t) = c.to_str().ok().and_then(auth::session_cookie) {
            app.sessions.end(t);
        }
    }
    let set = [(header::SET_COOKIE, cookie(""))];
    (set, Json(json!({ "signed_in": false }))).into_response()
}

/// `GET /api/login/settings`: whether login is on, and its username.
async fn show(State(app): State<Arc<App>>) -> Result<Json<Value>, ApiError> {
    let login = auth::login(&app.load_config().await?)?;
    Ok(Json(
        json!({ "enabled": login.is_some(), "user": login.map(|l| l.user) }),
    ))
}

/// Body of `PUT /api/login/settings`.
#[derive(Deserialize)]
struct Change {
    enabled: bool,
    #[serde(default)]
    user: String,
    /// The new password; empty keeps the one already set.
    #[serde(default)]
    password: String,
    /// The current password, needed once login is on.
    #[serde(default)]
    current: String,
}

/// `PUT /api/login/settings`: turn login on or off or change it. Every other
/// session ends; this browser gets a new one.
async fn save(
    State(app): State<Arc<App>>,
    Json(c): Json<Change>,
) -> Result<Response, ApiError> {
    if let Some(old) = auth::login(&app.load_config().await?)? {
        if !app.sessions.attempt(&old, &old.user, &c.current).await? {
            return Err(anyhow!("the current password is wrong").into());
        }
    }
    let password = match (c.password.is_empty(), c.current.is_empty()) {
        (true, false) => c.current,
        _ => c.password,
    };
    // Hashing is slow, so it's done before re-reading the settings to save.
    let hashed = tokio::task::spawn_blocking(move || {
        let mut part = serde_json::Map::new();
        if c.enabled {
            auth::set(&mut part, &c.user, &password)?;
        }
        anyhow::Ok(part)
    })
    .await
    .context("hashing the password")??;
    let mut config = app.load_config().await?;
    auth::disable(&mut config);
    config.extend(hashed);
    local_settings::save(&app.settings_file, &config)?;
    let token = match auth::login(&config)? {
        Some(login) => app.sessions.start(&login, runner::now()),
        None => String::new(),
    };
    let set = [(header::SET_COOKIE, cookie(&token))];
    Ok((set, Json(json!({ "enabled": !token.is_empty() }))).into_response())
}
