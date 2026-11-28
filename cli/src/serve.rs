//! `jspf-sync serve`: a small local web page with a setup wizard, a settings
//! editor and a picker for which playlists to sync.
//!
//! Settings are saved to a local file (`jspf-sync.json`) and this server syncs
//! the picked playlists itself on a schedule (see `runner.rs`). The Navidrome
//! connection goes into a `.env` file, which the one-shot CLI reads too.
//!
//! Routes: `GET /` (the page), `GET /api/status`, `PUT /api/connection`,
//! `GET|PUT /api/settings`, `POST /api/check/listenbrainz`,
//! `GET /api/playlists`, `POST /api/selection`, `GET /api/runs`,
//! `GET /api/missing`, `POST /api/sync`, `POST /api/match`, `POST /api/check/slskd`,
//! `POST /api/check/beets`, `GET|PUT /api/beets`, `GET /api/review` and
//! `POST /api/review/{id}/as-is|retry|mbid|delete`, `POST /api/ignore`.
//!
//! The login is optional (`auth.rs`), so two guards always stop other websites from driving it:
//! the `Host` header must name the bound address (blocks DNS rebinding), and
//! API calls must carry a random per-run token that only the page knows.

use crate::auth;
use crate::beets::{self, ImportResult, IMPORT_LOCK};
use crate::config::{BeetsConfig, ServerConfig};
use crate::decisions::{self, Decisions};
use crate::lbcache::{self, Cache};
use crate::lbhttp;
use crate::navidrome::Navidrome;
use crate::picker::{self, Choice};
use crate::runner::{self, Runner};
use crate::settings;
use crate::slskd::Slskd;
use crate::sync::RetryMode;
use crate::{local_settings, mbhttp, mbtags, missing, pending};
use anyhow::{bail, Context, Result};
use axum::extract::{Path as UrlPath, Query, Request, State};
use axum::http::{header, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use jspf_sync_core::beets_config::{self, BeetsForm};
use jspf_sync_core::listenbrainz::{self as lb, ListKind, Listed};
use jspf_sync_core::playlist_sync::PlaylistOption;
use rand::distributions::{Alphanumeric, DistString};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

mod activity;
mod album;
mod albums;
mod downloads;
mod login;
mod merge;
mod soulseek;

const PAGE: &str = include_str!("picker.html");
/// Served instead of the page until someone signs in, when login is on.
const LOGIN_PAGE: &str = include_str!("login.html");
/// The app's logo, also its favicon.
const LOGO: &str = include_str!("assets/logo.svg");
/// Placeholder in the page replaced with the per-run token.
const TOKEN_PLACEHOLDER: &str = "__PICKER_TOKEN__";
/// Header API calls must carry the token in.
pub const TOKEN_HEADER: &str = "x-picker-token";
/// How many playlists per ListenBrainz list the picker shows.
const PICKER_COUNT: u32 = 100;

/// A Navidrome playlist the picker can update.
#[derive(Serialize)]
pub struct NavPlaylist {
    pub id: String,
    pub name: String,
    pub song_count: u64,
}

/// What the server needs to reach Navidrome and ListenBrainz.
pub struct App {
    /// Connection to Navidrome; `None` until the setup wizard sets it.
    pub navidrome: RwLock<Option<ServerConfig>>,
    /// Local JSON file the settings are saved to.
    pub settings_file: PathBuf,
    /// Syncs the picked playlists on a schedule.
    pub runner: Arc<Runner>,
    /// ListenBrainz API base; tests point this at a mock server.
    pub lb_base: String,
    /// MusicBrainz API base (album jobs); tests point this at a mock server.
    pub mb_base: String,
    pub http: reqwest::Client,
    /// Recently fetched playlists and listings, to stay under ListenBrainz's
    /// rate limit.
    pub lb_cache: Cache,
    /// Secret the page sends with every API call.
    pub token: String,
    /// Host names (without port) accepted in the `Host` and `Origin` headers.
    pub allowed_hosts: Vec<String>,
    /// `.env` file the Navidrome connection is saved to; `None` keeps it in
    /// memory only (tests).
    pub env_file: Option<PathBuf>,
    /// Signed-in browsers, when login is on.
    pub sessions: auth::Sessions,
}

impl App {
    /// App pointed at the real ListenBrainz API, with a fresh token, the host
    /// names that are valid for `bind`, `.env` in the working directory, and
    /// the ListenBrainz cache next to the settings file.
    pub fn new(
        navidrome: Option<ServerConfig>,
        settings_file: PathBuf,
        runner: Arc<Runner>,
        bind: SocketAddr,
        extra_hosts: &[String],
    ) -> Self {
        let cache_file = settings_file.with_file_name(lbcache::FILE_NAME);
        Self {
            navidrome: RwLock::new(navidrome),
            settings_file,
            runner,
            lb_base: lb::API_BASE.into(),
            mb_base: jspf_sync_core::musicbrainz::API_BASE.into(),
            http: lbhttp::client(),
            lb_cache: Cache::new(Some(cache_file)),
            token: Alphanumeric.sample_string(&mut rand::thread_rng(), 32),
            allowed_hosts: allowed_hosts(bind, extra_hosts),
            env_file: Some(PathBuf::from(".env")),
            sessions: auth::Sessions::default(),
        }
    }

    /// Current Navidrome connection, if one is set.
    pub fn connection(&self) -> Option<ServerConfig> {
        self.navidrome
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Folder relative settings paths (beets config, review folder) resolve
    /// against: the settings file's folder.
    pub fn settings_dir(&self) -> PathBuf {
        self.settings_file
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }

    /// The saved beets settings.
    async fn beets_config(&self) -> Result<BeetsConfig> {
        let config = self.load_config().await?;
        Ok(BeetsConfig::from_lookup(
            |k| local_settings::env_fallback(&config, k),
            &self.settings_dir(),
        ))
    }

    /// The saved settings from the local file.
    pub async fn load_config(&self) -> Result<Map<String, Value>> {
        local_settings::load(&self.settings_file)
    }

    /// Save the settings and wake the runner so changes (new picks, finished
    /// setup) take effect right away.
    async fn save_config(&self, config: &Map<String, Value>) -> Result<()> {
        local_settings::save(&self.settings_file, config)?;
        self.runner.wake.notify_one();
        Ok(())
    }

    /// The connection's user, and their writable playlists.
    async fn target_playlists(&self) -> Result<(Option<String>, Vec<NavPlaylist>)> {
        let cfg = self
            .connection()
            .context("the Navidrome connection isn't set up yet")?;
        let lists = Navidrome::new(cfg.clone()).playlists().await?;
        let mut lists: Vec<NavPlaylist> = lists
            .into_iter()
            .filter(|p| !p.readonly)
            .map(|p| NavPlaylist {
                id: p.id,
                name: p.name,
                song_count: p.song_count.unwrap_or(0).into(),
            })
            .collect();
        lists.sort_by_key(|p: &NavPlaylist| p.name.to_lowercase());
        Ok((Some(cfg.user), lists))
    }

    /// Fetch one ListenBrainz playlist listing, reusing a cached copy at most
    /// `max_age` seconds old.
    pub async fn fetch_listing(
        &self,
        user: &str,
        kind: ListKind,
        token: Option<&str>,
        count: u32,
        max_age: u64,
    ) -> Result<Vec<Listed>> {
        let url = lb::listing_url(user, kind, count);
        let text = match self.lb_cache.get(&url, max_age, runner::now()) {
            Some(t) => t,
            None => {
                let mut req = self.http.get(url.replacen(lb::API_BASE, &self.lb_base, 1));
                if let Some(t) = token {
                    req = req.header("Authorization", format!("Token {t}"));
                }
                let resp = lbhttp::send(req).await.context("request failed")?;
                let status = resp.status();
                if !status.is_success() {
                    bail!("HTTP {status}");
                }
                let text = resp.text().await.context("reading the response")?;
                self.cache_put(&url, &text);
                text
            }
        };
        let v: Value = serde_json::from_str(&text).context("response was not JSON")?;
        lb::parse_listing(&v)
    }

    /// Fetch a playlist's text (see `source::fetch_text`), reusing a cached
    /// copy at most `max_age` seconds old.
    pub async fn fetch_playlist(
        &self,
        url: &str,
        token: Option<&str>,
        max_age: u64,
    ) -> Result<String> {
        if crate::source::is_upload(url) {
            let file = crate::source::upload_path(&self.settings_dir(), url)?;
            return std::fs::read_to_string(&file)
                .with_context(|| format!("reading the uploaded playlist {}", file.display()));
        }
        if let Some(t) = self.lb_cache.get(url, max_age, runner::now()) {
            return Ok(t);
        }
        let text = crate::source::fetch_text(&self.http, url, token, &self.lb_base).await?;
        self.cache_put(url, &text);
        Ok(text)
    }

    /// Cache a fresh response; failing to save only costs a refetch later.
    fn cache_put(&self, url: &str, text: &str) {
        if let Err(e) = self.lb_cache.put(url, text, runner::now()) {
            logw!("could not save the ListenBrainz cache: {e:#}");
        }
    }

    /// How long fetched ListenBrainz responses are reused, in seconds.
    pub fn cache_max_age(config: &Map<String, Value>) -> u64 {
        settings::int_setting(config, "listenbrainz_cache_minutes").max(0) as u64 * 60
    }
}

/// Turn `--host` (an IP like `192.168.1.5` / `::` or an interface name like
/// `en0`) plus `--port` into the address to listen on. An interface resolves to
/// its first IPv4 address, or its first IPv6 address if it has no IPv4.
pub fn resolve_bind(host: &str, port: u16) -> Result<SocketAddr> {
    if let Ok(ip) = host
        .trim_matches(|c| c == '[' || c == ']')
        .parse::<std::net::IpAddr>()
    {
        return Ok(SocketAddr::new(ip, port));
    }
    let addrs: Vec<_> = if_addrs::get_if_addrs()
        .context("listing network interfaces")?
        .into_iter()
        .filter(|i| i.name == host)
        .map(|i| i.ip())
        .collect();
    let ip = addrs
        .iter()
        .find(|ip| ip.is_ipv4())
        .or(addrs.first())
        .copied()
        .ok_or_else(|| {
            anyhow::anyhow!("`{host}` is not an IP address or a network interface with an address")
        })?;
    Ok(SocketAddr::new(ip, port))
}

/// Host names (without port) accepted in the `Host` and `Origin` headers:
/// the bound address, every interface address when bound to all of them
/// (`0.0.0.0` / `::`), the loopback names when reachable on loopback, and
/// `extra` (`--allowed-host`, for names like `nas.local`). Never empty, so a
/// DNS-rebinding page under another name is always refused.
pub fn allowed_hosts(bind: SocketAddr, extra: &[String]) -> Vec<String> {
    let ip = bind.ip();
    let bracket = |ip: std::net::IpAddr| match ip {
        std::net::IpAddr::V6(v6) => format!("[{v6}]"),
        v4 => v4.to_string(),
    };
    let mut hosts = Vec::new();
    if ip.is_unspecified() {
        // Listing interfaces only fails on odd systems; loopback and
        // --allowed-host still work then.
        if let Ok(ifs) = if_addrs::get_if_addrs() {
            hosts.extend(ifs.into_iter().map(|i| bracket(i.ip())));
        }
    } else {
        hosts.push(bracket(ip));
    }
    if ip.is_loopback() || ip.is_unspecified() {
        hosts.extend(["localhost", "127.0.0.1", "[::1]"].map(String::from));
    }
    hosts.extend(
        extra
            .iter()
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty()),
    );
    let mut seen = std::collections::HashSet::new();
    hosts.retain(|h| seen.insert(h.to_ascii_lowercase()));
    hosts
}

/// Strip the port from a `Host` header value (`[::1]:8765` -> `[::1]`).
fn host_name(h: &str) -> &str {
    match h.rsplit_once(':') {
        Some((name, port)) if !port.contains(']') => name,
        _ => h,
    }
}

/// Reject requests with an unexpected `Host`, and API requests without the token.
async fn guard(State(app): State<Arc<App>>, req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(host_name);
    let allowed = |h: &str| app.allowed_hosts.iter().any(|a| a.eq_ignore_ascii_case(h));
    if !host.is_some_and(allowed) {
        let msg = format!(
            "unexpected Host header {:?}; to open the page under that name, start serve with --allowed-host {}",
            host.unwrap_or(""),
            host.unwrap_or("<name>")
        );
        return (StatusCode::FORBIDDEN, msg).into_response();
    }
    // A request another site's page sends carries that site's Origin.
    if let Some(origin) = req.headers().get(header::ORIGIN) {
        let origin_host = origin
            .to_str()
            .ok()
            .and_then(|o| o.split_once("://"))
            .map(|(_, rest)| host_name(rest));
        if !origin_host.is_some_and(allowed) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({"error": "request from another site refused"})),
            )
                .into_response();
        }
    }
    let path = req.uri().path();
    if matches!(path, "/logo.svg" | "/favicon.svg") {
        return next.run(req).await;
    }
    let signing_in = path == "/api/login" && req.method() == Method::POST;
    if !signing_in {
        let login = app.load_config().await.and_then(|c| auth::login(&c));
        let refused = match login {
            Ok(Some(l)) => !login::signed_in(&app, req.headers(), &l),
            Ok(None) => false,
            // Login might be on, so stay shut until the file is fixed.
            Err(e) => {
                let msg = format!("could not read the settings: {e:#}");
                let body = Json(json!({ "error": msg }));
                return (StatusCode::INTERNAL_SERVER_ERROR, body).into_response();
            }
        };
        if refused && path.starts_with("/api/") {
            let body = Json(json!({ "error": "sign in first" }));
            return (StatusCode::UNAUTHORIZED, body).into_response();
        }
        if refused {
            return ([(header::CACHE_CONTROL, "no-store")], Html(LOGIN_PAGE)).into_response();
        }
    }
    if path.starts_with("/api/") && !signing_in {
        let token = req
            .headers()
            .get(TOKEN_HEADER)
            .and_then(|t| t.to_str().ok());
        if token != Some(app.token.as_str()) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({"error": "missing or wrong picker token; reload the page"})),
            )
                .into_response();
        }
    }
    next.run(req).await
}

/// Response of `GET /api/playlists`.
#[derive(Serialize)]
struct PlaylistsResponse {
    lb_user: Option<String>,
    /// Whether a ListenBrainz token is saved (two-way sync needs one).
    lb_token_set: bool,
    /// The user whose playlists can be updated: the connection's user.
    owner: Option<String>,
    /// Whether "Watch playlists made for me" is on; the page only shows the
    /// Made for you group then (or while one of its playlists is picked).
    watch_created_for: bool,
    /// The owner's Navidrome playlists, for matching names and picking one.
    navidrome_playlists: Vec<NavPlaylist>,
    choices: Vec<Choice>,
    /// Non-fatal problems, e.g. one ListenBrainz list failing to load.
    warnings: Vec<String>,
}

/// Body of `POST /api/selection`: every URL that should be synced, and each
/// one's sync option. Without `options`, the saved options are kept.
#[derive(Deserialize)]
struct Selection {
    urls: Vec<String>,
    #[serde(default)]
    options: Option<HashMap<String, PlaylistOption>>,
}

/// Any handler error, returned to the page as `{"error": "..."}`.
struct ApiError(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        Self(e.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": format!("{:#}", self.0)})),
        )
            .into_response()
    }
}

/// Build the router (separate from `run` so tests can serve it on any port).
pub fn router(app: impl Into<Arc<App>>) -> Router {
    let app: Arc<App> = app.into();
    let page = PAGE.replace(TOKEN_PLACEHOLDER, &app.token);
    Router::new()
        .route(
            "/",
            get(move || async move { ([(header::CACHE_CONTROL, "no-store")], Html(page)) }),
        )
        .route("/logo.svg", get(logo))
        .route("/favicon.svg", get(logo))
        .route("/api/status", get(status))
        .route("/api/connection", put(save_connection))
        .route("/api/settings", get(get_settings).put(save_settings))
        .route("/api/check/slskd", post(check_slskd))
        .route("/api/check/beets", post(check_beets))
        .route("/api/check/listenbrainz", post(check_listenbrainz))
        .route("/api/beets", get(get_beets).put(save_beets))
        .route("/api/beets/check-import", post(check_beets_import))
        .route("/api/beets/check", post(check_beets_yaml))
        .route("/api/review", get(review_list))
        .route("/api/review/{id}/as-is", post(review_as_is))
        .route("/api/review/{id}/retry", post(review_retry))
        .route("/api/review/{id}/mbid", post(review_mbid))
        .route("/api/review/{id}/delete", post(review_delete))
        .route("/api/playlists", get(playlists))
        .route("/api/selection", post(save_selection))
        .route("/api/upload", post(upload_playlist))
        .route("/api/runs", get(runs))
        .route("/api/runs/dismiss", post(dismiss_runs))
        .route("/api/playlist", get(playlist_detail))
        .route("/api/logs", get(logs))
        .route("/api/missing", get(missing_tracks))
        .route("/api/sync", post(sync_now))
        .route("/api/check", post(check_changes))
        .route("/api/match", post(answer_match))
        .route("/api/ignore", post(set_ignored))
        .route("/api/songs/search", get(search_songs))
        .route("/api/link", post(link_track))
        .route("/api/unlink", post(unlink_track))
        .merge(activity::routes())
        .merge(album::routes())
        .merge(login::routes())
        .merge(albums::routes())
        .merge(downloads::routes())
        .merge(soulseek::routes())
        .merge(merge::routes())
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app)
}

/// The logo.
async fn logo() -> Response {
    ([(header::CONTENT_TYPE, "image/svg+xml")], LOGO).into_response()
}

/// Serve the page until the process is stopped. Standalone, this also runs
/// the sync loop in the background.
pub async fn run(app: App, bind: SocketAddr) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding {bind}"))?;
    let app = Arc::new(app);
    if let Some(runs) = &app.runner.runs_file {
        let file = runs.with_file_name(crate::log::FILE_NAME);
        crate::log::init(&file).with_context(|| format!("loading the log {}", file.display()))?;
        let file = runs.with_file_name(crate::history::FILE_NAME);
        crate::history::init(&file)
            .with_context(|| format!("loading the download history {}", file.display()))?;
    }
    println!("jspf-sync running at http://{bind}  (Ctrl+C to stop)");
    println!(
        "Settings: {}. Picked playlists sync from this server, on a schedule unless that's turned off.",
        app.settings_file.display()
    );
    if let Err(e) = crate::albumjobs::reset_running(&app.album_jobs_file()) {
        logw!("Resetting album jobs left running failed: {e:#}");
    }
    tokio::spawn(runner::run_loop(app.clone()));
    if !bind.ip().is_loopback() {
        match app.load_config().await.and_then(|c| auth::login(&c)) {
            Ok(Some(_)) => println!("Login is on. Plain HTTP isn't encrypted, so use an HTTPS proxy outside a network you trust."),
            Ok(None) => println!("Warning: anyone who can reach {bind} can change what gets synced. Turn on a login under Settings, Security, or with `jspf-sync login set`."),
            Err(e) => println!("Warning: the page stays closed until the settings can be read: {e:#}"),
        }
        println!(
            "The page answers to: {}. Add other names with --allowed-host.",
            app.allowed_hosts.join(", ")
        );
    }
    axum::serve(listener, router(app))
        .await
        .context("serving the page")
}

/// Read a trimmed, non-empty string setting.
fn setting(config: &Map<String, Value>, key: &str) -> Option<String> {
    settings::text_setting(config, key)
}

/// List ListenBrainz playlists and configured URLs, marking which are selected.
/// `?fresh=1` skips the ListenBrainz cache (the page's Retry after an error).
async fn playlists(
    State(app): State<Arc<App>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<PlaylistsResponse>, ApiError> {
    let config = app.load_config().await?;
    let max_age = if q.contains_key("fresh") {
        0
    } else {
        App::cache_max_age(&config)
    };
    let lb_user = setting(&config, "listenbrainz_user");
    let token = setting(&config, "listenbrainz_token");

    let mut warnings = Vec::new();
    let (mut made_for_you, mut mine) = (Vec::new(), Vec::new());
    match &lb_user {
        Some(user) => {
            for (kind, out) in [
                (ListKind::CreatedFor, &mut made_for_you),
                (ListKind::Mine, &mut mine),
            ] {
                match app
                    .fetch_listing(user, kind, token.as_deref(), PICKER_COUNT, max_age)
                    .await
                {
                    Ok(l) => *out = l,
                    Err(e) => warnings.push(format!(
                        "Could not load ListenBrainz {} playlists: {e:#}",
                        kind.tag()
                    )),
                }
            }
        }
        None => warnings.push(
            "No ListenBrainz username in the settings, so only already-configured URLs are listed."
                .into(),
        ),
    }

    let (owner, navidrome_playlists) = match app.target_playlists().await {
        Ok(found) => found,
        Err(e) => {
            warnings.push(format!("Could not list Navidrome playlists: {e:#}"));
            (None, Vec::new())
        }
    };

    let choices = picker::build_choices(
        &made_for_you,
        &mine,
        &picker::configured_urls(&config),
        &picker::configured_options(&config),
    );
    Ok(Json(PlaylistsResponse {
        lb_user,
        lb_token_set: token.is_some(),
        owner,
        watch_created_for: settings::bool_setting(&config, "listenbrainz_watch_created_for"),
        navidrome_playlists,
        choices,
        warnings,
    }))
}

/// Save the selected URLs into the settings. Re-reads them first so settings
/// changed elsewhere in the meantime aren't overwritten.
async fn save_selection(
    State(app): State<Arc<App>>,
    Json(sel): Json<Selection>,
) -> Result<Json<Value>, ApiError> {
    let mut config = app.load_config().await?;
    let before = runner::picked_sources(&config);
    let options = match sel.options {
        Some(o) => o,
        None => picker::configured_options(&config),
    };
    let saved = picker::set_selection(&mut config, &sel.urls, &options)?;
    // Saved without a blanket wake: only new or changed picks sync now.
    local_settings::save(&app.settings_file, &config)?;
    let queued = runner::changed_picks(&before, &runner::picked_sources(&config));
    // Manual only: a pick waits for someone to press Sync.
    let queued = if settings::bool_setting(&config, "schedule_enabled") {
        queued
    } else {
        Vec::new()
    };
    for url in &queued {
        app.runner.force(Some(url.clone()));
    }
    Ok(Json(json!({ "saved": saved, "queued": queued.len() })))
}

/// Body of `POST /api/upload`.
#[derive(Deserialize)]
struct Upload {
    /// The file's name on the uploader's system.
    name: String,
    /// The file's contents (JSPF).
    text: String,
}

/// `POST /api/upload`: store an uploaded JSPF file as `upload:<name>` so it
/// can be picked like a URL. The page then adds it to the selection.
/// Uploading a picked file again replaces it and syncs it now.
async fn upload_playlist(
    State(app): State<Arc<App>>,
    Json(up): Json<Upload>,
) -> Result<Json<Value>, ApiError> {
    let playlist = crate::jspf::parse(&up.text)
        .with_context(|| format!("{} is not a JSPF playlist", up.name))?;
    let url = format!(
        "{}{}",
        crate::source::UPLOAD_PREFIX,
        crate::source::upload_name(&up.name)
    );
    let file = crate::source::upload_path(&app.settings_dir(), &url)?;
    let dir = file.parent().context("uploads folder")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let replaced = file.exists();
    std::fs::write(&file, &up.text).with_context(|| format!("saving {}", file.display()))?;
    let config = app.load_config().await?;
    let scheduled = settings::bool_setting(&config, "schedule_enabled");
    if scheduled && runner::picked_sources(&config).iter().any(|s| s.url == url) {
        app.runner.force(Some(url.clone()));
    }
    Ok(Json(json!({
        "url": url,
        "title": playlist.title.filter(|t| !t.trim().is_empty()),
        "tracks": playlist.tracks.len(),
        "replaced": replaced,
    })))
}

/// `POST /api/check`: fetch fresh copies of every picked and watched
/// playlist and report which are new or changed, without syncing.
async fn check_changes(State(app): State<Arc<App>>) -> Result<Json<Value>, ApiError> {
    Ok(Json(serde_json::to_value(runner::check(&app).await?)?))
}

/// `GET /api/runs`: what the runner is doing and each playlist's
/// last result, keyed by URL (ListenBrainz playlists by API URL).
async fn runs(State(app): State<Arc<App>>) -> Result<Json<Value>, ApiError> {
    Ok(Json(app.runner.snapshot()))
}

/// `GET /api/missing`: the missing-tracks report, keyed by playlist source.
/// It's the runner's file, if it has one.
async fn missing_tracks(State(app): State<Arc<App>>) -> Result<Json<Value>, ApiError> {
    let store = match &app.runner.missing_file {
        Some(p) => missing::Store::load(p)?,
        None => missing::Store::default(),
    };
    Ok(Json(
        json!({ "now": runner::now(), "playlists": store.playlists }),
    ))
}

/// `POST /api/sync`: start a sync round now (or right after the current one).
/// A manual sync retries unfinished playlists even past the give-up window.
/// An optional `{"url": "..."}` body syncs just that playlist, and
/// `{"url": "...", "position": n}` retries just its track at 1-based `n`.
/// An extra `"mode": "locate"` only looks for it again in beets and
/// Navidrome; `"mode": "download"` downloads it even if beets has it.
async fn sync_now(
    State(app): State<Arc<App>>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    if body.is_empty() {
        app.runner.force(None);
        return Ok(Json(json!({ "queued": true })));
    }
    let v: Value = serde_json::from_slice(&body).context("parsing the sync request")?;
    let Some(url) = v.get("url").and_then(Value::as_str).map(str::to_string) else {
        app.runner.force(None);
        return Ok(Json(json!({ "queued": true })));
    };
    let url = lb::to_api_url(&url);
    if !known_source(&app, &url).await? {
        return Err(anyhow::anyhow!("{url} isn't a picked or synced playlist").into());
    }
    match v.get("position") {
        None | Some(Value::Null) => app.runner.force(Some(url)),
        Some(p) => {
            let n = p
                .as_u64()
                .filter(|&n| n > 0)
                .context("position must be a track number from 1")?;
            let mode = match v.get("mode").and_then(Value::as_str) {
                None => RetryMode::Normal,
                Some("locate") => RetryMode::Locate,
                Some("download") => RetryMode::Download,
                Some(other) => {
                    return Err(anyhow::anyhow!(
                        "mode must be \"locate\" or \"download\", not {other:?}"
                    )
                    .into())
                }
            };
            app.runner.force_track(url, n as usize, mode);
        }
    }
    Ok(Json(json!({ "queued": true })))
}

/// The open "is this the same song?" question for a track the last sync held
/// as a possible match, for the playlist page's Yes/No buttons.
fn unsure_question(
    answers: &Decisions,
    t: &crate::jspf::WantedTrack,
    miss: Option<&missing::MissingTrack>,
) -> Value {
    if miss.map(|m| m.reason) != Some(missing::Reason::Unsure) {
        return Value::Null;
    }
    let key = pending::track_key(t);
    match answers.get(&key).and_then(|e| e.asked.as_ref()) {
        Some(q) => json!({ "key": key, "candidates": q.candidates }),
        None => Value::Null,
    }
}

/// Body of `POST /api/match`.
#[derive(Deserialize)]
struct MatchAnswer {
    /// The playlist the question came from, synced again after answering.
    url: String,
    /// 1-based track position, so only that track is synced again.
    position: usize,
    /// The track key from the playlist page's `match.key`.
    key: String,
    /// `same` or `download`.
    answer: String,
    /// The candidate picked, for `same`.
    song_id: Option<String>,
}

/// `POST /api/match`: answer a possible-match question. `same` saves the
/// library song as this track; `download` rejects every candidate shown.
/// Then that track is synced again so the answer takes effect.
async fn answer_match(
    State(app): State<Arc<App>>,
    Json(a): Json<MatchAnswer>,
) -> Result<Json<Value>, ApiError> {
    let url = lb::to_api_url(&a.url);
    if !known_source(&app, &url).await? {
        return Err(anyhow::anyhow!("{url} isn't a picked or synced playlist").into());
    }
    if a.position == 0 {
        return Err(anyhow::anyhow!("position must be a track number from 1").into());
    }
    let path = decisions::path_for(&app.runner.state_file);
    let question = Decisions::load(&path)?
        .get(&a.key)
        .and_then(|e| e.asked.clone())
        .context("that question was already answered or no longer applies; reload the page")?;
    let ids: Vec<String> = question.candidates.iter().map(|c| c.id.clone()).collect();
    match a.answer.as_str() {
        "same" => {
            let id = a
                .song_id
                .filter(|id| ids.contains(id))
                .context("song_id must be one of the offered songs")?;
            Decisions::update(&path, |d| d.answer_same(&a.key, &id))?;
        }
        "download" => Decisions::update(&path, |d| d.answer_download(&a.key, &ids))?,
        other => {
            return Err(
                anyhow::anyhow!("answer must be \"same\" or \"download\", not {other:?}").into(),
            )
        }
    }
    app.runner.force_track(url, a.position, RetryMode::Normal);
    Ok(Json(json!({ "queued": true })))
}

/// Body of `POST /api/ignore`.
#[derive(Deserialize)]
struct IgnoreRequest {
    /// The track key from the playlist page's `key`.
    key: String,
    /// "Artist - Title", saved for people reading the file.
    label: String,
    /// True to ignore the track, false to search for it again.
    ignored: bool,
}

/// `POST /api/ignore`: mark a track ignored (scheduled syncs stop searching
/// slskd for it) or clear the mark. It takes effect on the next sync.
async fn set_ignored(
    State(app): State<Arc<App>>,
    Json(r): Json<IgnoreRequest>,
) -> Result<Json<Value>, ApiError> {
    if r.key.trim().is_empty() {
        return Err(anyhow::anyhow!("key is required").into());
    }
    let path = decisions::path_for(&app.runner.state_file);
    Decisions::update(&path, |d| {
        d.set_ignored(&r.key, r.label, r.ignored, runner::now())
    })?;
    Ok(Json(json!({ "ignored": r.ignored })))
}

/// The Navidrome song id in `input`: a bare id, a web UI link with a
/// `/song/<id>` segment, or any link with an `id=<id>` query parameter.
fn song_id_from(input: &str) -> Result<String> {
    let s = input.trim();
    let valid = |id: &str| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    let found = if let Some((_, rest)) = s.split_once("/song/") {
        rest.split(['/', '?', '#']).next().unwrap_or("")
    } else if let Some((_, rest)) = s.split_once("id=") {
        rest.split(['&', '#']).next().unwrap_or("")
    } else {
        s
    };
    if valid(found) {
        Ok(found.to_string())
    } else {
        bail!("that isn't a Navidrome song id or link: {s:?}")
    }
}

/// `GET /api/songs/search?q=`: Navidrome songs matching `q`, for linking a
/// playlist track to a library song by hand.
async fn search_songs(
    State(app): State<Arc<App>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let query = q.get("q").map(|s| s.trim()).unwrap_or("");
    if query.is_empty() {
        return Err(anyhow::anyhow!("type something to search for").into());
    }
    let conn = app.connection().context("connect to Navidrome first")?;
    let songs = Navidrome::new(conn).search_songs(query).await?;
    let found: Vec<decisions::Candidate> = songs.iter().map(decisions::Candidate::from).collect();
    Ok(Json(json!({ "songs": found })))
}

/// Body of `POST /api/link` and `POST /api/unlink`.
#[derive(Deserialize)]
struct LinkRequest {
    /// The playlist the track is on, synced again afterwards.
    url: String,
    /// 1-based track position, so only that track is synced again.
    position: usize,
    /// The track key from the playlist page's `key`.
    key: String,
    /// A Navidrome song id or link (`/api/link` only).
    song: Option<String>,
}

/// Check a link request's playlist, position and key; returns the API url.
async fn check_link(app: &App, r: &LinkRequest) -> Result<String> {
    let url = lb::to_api_url(&r.url);
    if !known_source(app, &url).await? {
        bail!("{url} isn't a picked or synced playlist");
    }
    if r.position == 0 {
        bail!("position must be a track number from 1");
    }
    if r.key.trim().is_empty() {
        bail!("key is required");
    }
    Ok(url)
}

/// `POST /api/link`: say a playlist track is this Navidrome song, whatever
/// its tags. Syncs use it from then on instead of searching or downloading
/// (it also clears an ignore mark). Then that track is synced again.
async fn link_track(
    State(app): State<Arc<App>>,
    Json(r): Json<LinkRequest>,
) -> Result<Json<Value>, ApiError> {
    let url = check_link(&app, &r).await?;
    let id = song_id_from(r.song.as_deref().unwrap_or(""))?;
    let conn = app.connection().context("connect to Navidrome first")?;
    let song = Navidrome::new(conn)
        .get_song(&id)
        .await?
        .with_context(|| format!("Navidrome has no song with id {id}"))?;
    let path = decisions::path_for(&app.runner.state_file);
    Decisions::update(&path, |d| {
        d.answer_same(&r.key, &song.id);
        d.set_ignored(&r.key, String::new(), false, 0);
    })?;
    app.runner.force_track(url, r.position, RetryMode::Normal);
    Ok(Json(
        json!({ "linked": decisions::Candidate::from(&song), "queued": true }),
    ))
}

/// `POST /api/unlink`: forget a hand-made link, then sync that track again.
async fn unlink_track(
    State(app): State<Arc<App>>,
    Json(r): Json<LinkRequest>,
) -> Result<Json<Value>, ApiError> {
    let url = check_link(&app, &r).await?;
    let path = decisions::path_for(&app.runner.state_file);
    Decisions::update(&path, |d| d.forget_same(&r.key))?;
    app.runner.force_track(url, r.position, RetryMode::Normal);
    Ok(Json(json!({ "unlinked": true, "queued": true })))
}

/// Whether `url` is picked in the settings, was synced here before
/// (watched), or is a URL the CLI synced (it's in the missing-tracks report).
async fn known_source(app: &App, url: &str) -> Result<bool> {
    let config = app.load_config().await?;
    if runner::picked_sources(&config).iter().any(|s| s.url == url)
        || app.runner.playlist(url).is_some()
    {
        return Ok(true);
    }
    let in_report = match &app.runner.missing_file {
        Some(p) => missing::Store::load(p)?.playlists.contains_key(url),
        None => false,
    };
    Ok(in_report && crate::source::is_url(url))
}

/// `POST /api/runs/dismiss`: clear the round's error and warnings.
async fn dismiss_runs(State(app): State<Arc<App>>) -> Json<Value> {
    app.runner.dismiss();
    Json(json!({ "dismissed": true }))
}

/// `GET /api/playlist?url=`: everything the playlist page shows: the last
/// run and its history, the tracks with their status, links, and its logs.
async fn playlist_detail(
    State(app): State<Arc<App>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let url = lb::to_api_url(q.get("url").map(String::as_str).unwrap_or("").trim());
    if url.is_empty() {
        return Err(anyhow::anyhow!("missing ?url=").into());
    }
    let config = app.load_config().await?;
    let run = app.runner.playlist(&url);
    let picked = runner::picked_sources(&config)
        .into_iter()
        .find(|s| s.url == url);
    if run.is_none() && picked.is_none() {
        return Err(anyhow::anyhow!("{url} isn't a picked or synced playlist").into());
    }
    let missing = match &app.runner.missing_file {
        Some(p) => missing::Store::load(p)?.playlists.remove(&url),
        None => None,
    };

    // Any cached copy will do for showing the track list.
    let token = setting(&config, "listenbrainz_token");
    let answers = Decisions::load(&decisions::path_for(&app.runner.state_file))?;
    let (mut tracks, mut title, mut tracks_error) = (Vec::new(), None, None);
    match app
        .fetch_playlist(&url, token.as_deref(), u64::MAX)
        .await
        .and_then(|t| crate::jspf::parse(&t))
    {
        Ok(p) => {
            title = p.title.clone().filter(|t| !t.trim().is_empty());
            for (i, t) in p.tracks.iter().enumerate() {
                let miss = missing.as_ref().and_then(|m| {
                    m.tracks
                        .iter()
                        .find(|x| x.position == i + 1 && x.title == t.title)
                });
                let key = pending::track_key(t);
                let ignored = answers.is_ignored(&key);
                // Without a missing-tracks report the playlist hasn't been synced yet.
                // A track ignored since the last sync shows as ignored right away.
                let status = match miss {
                    Some(_) if ignored => json!("ignored"),
                    Some(m) => serde_json::to_value(m.reason).unwrap_or(Value::Null),
                    None if missing.is_some() => json!("in_library"),
                    None => json!("unknown"),
                };
                tracks.push(json!({
                    "position": i + 1,
                    "artist": t.artist,
                    "title": t.title,
                    "album": t.album,
                    "mbid": t.mbid,
                    "status": status,
                    "detail": miss.map(|m| m.detail.clone()),
                    "beets": miss.and_then(|m| m.beets.clone()),
                    "match": unsure_question(&answers, t, miss),
                    "key": key,
                    "ignored": ignored,
                    "linked": answers.get(&key).is_some_and(|e| e.same.is_some()),
                }));
            }
        }
        Err(e) => tracks_error = Some(format!("{e:#}")),
    }

    let navidrome_url = match (
        app.connection(),
        run.as_ref().and_then(|r| r.playlist_id.as_ref()),
    ) {
        (Some(c), Some(id)) => Some(format!(
            "{}/app/#/playlist/{id}/show",
            c.url.trim_end_matches('/')
        )),
        _ => None,
    };
    let logs = crate::log::with(|l| {
        l.query(&crate::log::Filter {
            source: Some(url.clone()),
            limit: 300,
            ..Default::default()
        })
    });
    let title = title
        .or_else(|| {
            run.as_ref()
                .map(|r| r.title.clone())
                .filter(|t| !t.is_empty())
        })
        .or_else(|| picked.as_ref().map(|p| p.title.clone()))
        .unwrap_or_else(|| url.clone());
    Ok(Json(json!({
        "now": runner::now(),
        "url": url,
        "title": title,
        "picked": picked.is_some(),
        "option": picked.map(|p| p.option),
        "run": run,
        "listenbrainz_url": lb::playlist_mbid(&url).map(|m| lb::web_url(&m)),
        "navidrome_url": navidrome_url,
        "tracks": tracks,
        "tracks_error": tracks_error,
        "attempts_shown": settings::int_setting(&config, "sync_attempts_shown"),
        "running": app.runner.snapshot().get("current").cloned(),
        "logs": logs,
    })))
}

/// `GET /api/logs?since=&source=&kind=&level=&q=&limit=`: log lines, oldest first.
async fn logs(Query(q): Query<HashMap<String, String>>) -> Result<Json<Value>, ApiError> {
    let nonempty = |k: &str| {
        q.get(k)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let level = match nonempty("level") {
        Some(l) => {
            Some(crate::log::Level::parse(&l).with_context(|| format!("unknown level {l:?}"))?)
        }
        None => None,
    };
    let since = match nonempty("since") {
        Some(s) => Some(s.parse::<u64>().context("since must be a number")?),
        None => None,
    };
    let limit = nonempty("limit")
        .and_then(|l| l.parse().ok())
        .unwrap_or(1000)
        .min(crate::log::CAP);
    let filter = crate::log::Filter {
        since,
        source: nonempty("source").map(|s| lb::to_api_url(&s)),
        kind: match nonempty("kind") {
            Some(k) => {
                Some(crate::log::Kind::parse(&k).with_context(|| format!("unknown kind {k:?}"))?)
            }
            None => None,
        },
        level,
        text: nonempty("q"),
        limit,
    };
    let (entries, last_id) = crate::log::with(|l| (l.query(&filter), l.last_id()));
    Ok(Json(json!({ "entries": entries, "last_id": last_id })))
}

/// `GET /api/status`: whether Navidrome is reachable and setup is finished.
/// Never fails; problems are reported in `error`.
async fn status(State(app): State<Arc<App>>) -> Json<Value> {
    let conn = app.connection();
    let mut out = json!({
        "settings_file": app.settings_file.display().to_string(),
        "connection": conn.as_ref().map(|c| json!({"url": c.url, "user": c.user})),
        "env_file": app.env_file.as_ref().map(|p| p.display().to_string()),
        "connected": false,
        "error": null,
        "missing": [],
    });
    if let Some(c) = conn {
        let checked = async {
            Navidrome::new(c.clone()).ping().await?;
            app.load_config().await
        };
        match checked.await {
            Ok(config) => {
                out["connected"] = json!(true);
                out["missing"] = json!(settings::missing_required(&config));
            }
            Err(e) => out["error"] = json!(format!("{e:#}")),
        }
    }
    Json(out)
}

/// Body of `PUT /api/connection`. An empty `pass` keeps the current password.
#[derive(Deserialize)]
struct Connection {
    url: String,
    user: String,
    #[serde(default)]
    pass: String,
}

/// `PUT /api/connection`: test a Navidrome login, then use it from now on and save it to `.env`.
async fn save_connection(
    State(app): State<Arc<App>>,
    Json(c): Json<Connection>,
) -> Result<Json<Value>, ApiError> {
    let url = c.url.trim().trim_end_matches('/').to_string();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(
            anyhow::anyhow!("the Navidrome URL must start with http:// or https://").into(),
        );
    }
    let user = c.user.trim().to_string();
    // Only reuse the saved password for the same server and user, so the page
    // can't send it somewhere else.
    let pass = match (c.pass.is_empty(), app.connection()) {
        (false, _) => c.pass,
        (true, Some(old)) if old.url == url && old.user == user => old.pass,
        (true, _) => return Err(anyhow::anyhow!("enter the Navidrome password").into()),
    };
    let cfg = ServerConfig { url, user, pass };
    Navidrome::new(cfg.clone()).ping().await?;
    if let Some(path) = &app.env_file {
        crate::config::write_env_file(
            path,
            &[
                ("NAVIDROME_URL", &cfg.url),
                ("NAVIDROME_USER", &cfg.user),
                ("NAVIDROME_PASS", &cfg.pass),
            ],
        )?;
    }
    *app.navidrome.write().unwrap_or_else(|e| e.into_inner()) = Some(cfg);
    app.runner.wake.notify_one();
    Ok(Json(
        json!({ "saved_to": app.env_file.as_ref().map(|p| p.display().to_string()) }),
    ))
}

/// `GET /api/settings`: the saved settings, with secrets reduced to "set or not".
async fn get_settings(State(app): State<Arc<App>>) -> Result<Json<Value>, ApiError> {
    let config = app.load_config().await?;
    Ok(Json(settings::public_view(&config)))
}

/// `PUT /api/settings`: merge an edit into the saved settings. Re-reads them
/// first so the playlist picks aren't overwritten.
async fn save_settings(
    State(app): State<Arc<App>>,
    Json(update): Json<Map<String, Value>>,
) -> Result<Json<Value>, ApiError> {
    let mut config = app.load_config().await?;
    settings::apply_update(&mut config, &update)?;
    app.save_config(&config).await?;
    Ok(Json(settings::public_view(&config)))
}

/// Body of the check routes. An empty secret means "use the saved one".
#[derive(Deserialize)]
struct Check {
    #[serde(default)]
    url: String,
    #[serde(default)]
    user: String,
    #[serde(default)]
    secret: String,
}

/// Use `given` if non-empty, otherwise the saved value for `key`.
/// The saved value is only used if every `(setting, value)` in `must_match`
/// equals what's saved, so a saved password never goes to a different server.
async fn secret_or_saved(
    app: &App,
    given: String,
    key: &str,
    must_match: &[(&str, &str)],
) -> Result<Option<String>> {
    if !given.is_empty() {
        return Ok(Some(given));
    }
    let config = app.load_config().await?;
    let saved = |k: &str| {
        config
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    if must_match.iter().any(|(k, v)| saved(k) != *v) {
        return Ok(None);
    }
    Ok(config
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from))
}

/// `POST /api/check/slskd`: reach slskd with the given URL and API key (or
/// the saved key, for the saved URL only) and check it's logged in to Soulseek.
async fn check_slskd(
    State(app): State<Arc<App>>,
    Json(c): Json<Check>,
) -> Result<Json<Value>, ApiError> {
    let url = c.url.trim().trim_end_matches('/').to_string();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(anyhow::anyhow!("the slskd URL must start with http:// or https://").into());
    }
    let key = secret_or_saved(&app, c.secret, "slskd_api_key", &[("slskd_url", &url)])
        .await?
        .context("enter the slskd API key (the saved one is only reused for the saved URL)")?;
    let client = Slskd::new(&url, &key)?;
    client.check().await?;
    // A key that can't read options still passes the check; the picker then
    // just offers the local default folder.
    let reported = client.downloads_dir().await.ok().flatten();
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let folders = crate::slskd::folder_candidates(reported.as_deref(), home.as_deref());
    Ok(Json(
        json!({ "ok": true, "message": "slskd is reachable and logged in to Soulseek.", "folders": folders }),
    ))
}

/// Unsaved beets values from the page (wizard or settings); empty fields
/// mean "use the saved setting". Body of `POST /api/check/beets` and query of
/// `GET /api/beets`.
#[derive(Deserialize, Default)]
struct BeetsPaths {
    #[serde(default)]
    beet_bin: String,
    #[serde(default)]
    beets_config: String,
}

/// The saved beets settings with the page's unsaved values on top. The
/// unsaved values get the same checks as saving them would (only `beet`, and
/// only a config inside the settings folder), since they come from the page.
async fn beets_with(app: &App, paths: &BeetsPaths) -> Result<BeetsConfig> {
    let mut cfg = app.beets_config().await?;
    let bin = paths.beet_bin.trim();
    if !bin.is_empty() {
        settings::check_beet_bin(bin)?;
        cfg.bin = PathBuf::from(bin);
    }
    let config = paths.beets_config.trim();
    if !config.is_empty() {
        settings::check_beets_config(config)?;
        cfg.config = app.settings_dir().join(config);
    }
    Ok(cfg)
}

/// `POST /api/check/beets`: run `beet version`, then have beets load the
/// config (written with defaults first if it doesn't exist yet).
async fn check_beets(
    State(app): State<Arc<App>>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let paths: BeetsPaths = if body.is_empty() {
        BeetsPaths::default()
    } else {
        serde_json::from_slice(&body).context("parsing the request")?
    };
    let cfg = beets_with(&app, &paths).await?;
    beets::ensure_config(&cfg.config)?;
    let b = cfg.beets();
    let version = b.version().await?;
    b.validate().await?;
    Ok(Json(
        json!({ "version": version, "path": cfg.config.display().to_string() }),
    ))
}

/// `GET /api/beets`: the beets config as form fields and as raw YAML. The
/// default config is written first if there's none. `form` is null (with
/// `form_error`) when the YAML can't be read as a form.
async fn get_beets(
    State(app): State<Arc<App>>,
    Query(paths): Query<BeetsPaths>,
) -> Result<Json<Value>, ApiError> {
    let cfg = beets_with(&app, &paths).await?;
    beets::ensure_config(&cfg.config)?;
    let yaml = std::fs::read_to_string(&cfg.config)
        .with_context(|| format!("reading {}", cfg.config.display()))?;
    let (form, form_error) = match beets_config::read_form(&yaml) {
        Ok(f) => (Some(f), None),
        Err(e) => (None, Some(format!("{e:#}"))),
    };
    Ok(Json(
        json!({ "form": form, "form_error": form_error, "yaml": yaml, "path": cfg.config.display().to_string() }),
    ))
}

/// Body of `PUT /api/beets`: either form fields to apply onto the current
/// YAML, or a whole new YAML text, plus optional unsaved paths (the wizard
/// edits the config before the settings are saved).
#[derive(Deserialize)]
struct BeetsUpdate {
    #[serde(default)]
    form: Option<BeetsForm>,
    #[serde(default)]
    yaml: Option<String>,
    #[serde(flatten)]
    paths: BeetsPaths,
}

/// Body of `POST /api/beets/check-import`: an existing beets config, either
/// uploaded as text or as a path on this machine to read it from.
#[derive(Deserialize)]
struct BeetsImport {
    #[serde(default)]
    yaml: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(flatten)]
    paths: BeetsPaths,
}

/// `POST /api/beets/check-import`: check an existing beets config before
/// copying it over jspf-sync's own. Nothing is saved here; the page saves
/// the original or the fixed text with `PUT /api/beets`.
async fn check_beets_import(
    State(app): State<Arc<App>>,
    Json(b): Json<BeetsImport>,
) -> Result<Response, ApiError> {
    let (yaml, origin_dir, source) = match (b.yaml, b.path.as_deref().map(str::trim).filter(|p| !p.is_empty())) {
        (Some(yaml), None) => (yaml, None, "uploaded file".to_string()),
        (None, Some(path)) if !beets_config_name(path) => {
            return Ok(invalid(format!(
                "{path}: only files named config.yaml or beets.yaml (.yml too) can be read by path from the page; upload other files instead"
            )))
        }
        (None, Some(path)) => match beets::read_existing_config(path) {
            Ok((yaml, file)) => (yaml, file.parent().map(Path::to_path_buf), file.display().to_string()),
            Err(e) => return Ok(invalid(format!("{e:#}"))),
        },
        _ => return Ok(invalid("send either `yaml` or `path`".into())),
    };
    let mut review = beets_config::review_existing(&yaml, origin_dir.as_deref());
    // Only ask beets when the file parsed; it would just repeat the YAML error.
    if !review
        .issues
        .iter()
        .any(|i| i.level == beets_config::Level::Error && !i.fixable)
    {
        let cfg = beets_with(&app, &b.paths).await?;
        let candidate = review.fixed.clone().unwrap_or_else(|| yaml.clone());
        review
            .issues
            .extend(cfg.beets().check_candidate(&candidate).await);
    }
    Ok(Json(
        json!({ "source": source, "yaml": yaml, "issues": review.issues, "fixed": review.fixed }),
    )
    .into_response())
}

/// Body of `POST /api/beets/check`: the YAML editor's text, unsaved.
#[derive(Deserialize)]
struct BeetsCheck {
    yaml: String,
    #[serde(flatten)]
    paths: BeetsPaths,
}

/// `POST /api/beets/check`: run every check on the YAML editor's text as
/// jspf-sync's own config (relative paths allowed), then have beets load it
/// (or the fixed version) to catch plugin and value errors. Nothing is saved;
/// the page puts `fixed` in the editor and the user saves it.
async fn check_beets_yaml(
    State(app): State<Arc<App>>,
    Json(b): Json<BeetsCheck>,
) -> Result<Response, ApiError> {
    let mut review = beets_config::review_in_place(&b.yaml);
    // Only ask beets when the file parsed; it would just repeat the YAML error.
    if !review
        .issues
        .iter()
        .any(|i| i.level == beets_config::Level::Error && !i.fixable)
    {
        let cfg = beets_with(&app, &b.paths).await?;
        let candidate = review.fixed.clone().unwrap_or_else(|| b.yaml.clone());
        review
            .issues
            .extend(cfg.beets().check_candidate(&candidate).await);
    }
    Ok(Json(json!({
        "source": "This config",
        "yaml": b.yaml,
        "issues": review.issues,
        "fixed": review.fixed,
    }))
    .into_response())
}

/// Whether `path` is named like a beets config (`config.yaml`, `beets.yml`,
/// ...). The page has no login, so reading by path is limited to those names
/// instead of returning any YAML file on the machine.
fn beets_config_name(path: &str) -> bool {
    let name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(
        name.as_str(),
        "config.yaml" | "config.yml" | "beets.yaml" | "beets.yml"
    )
}

/// A 422 response with `{"error": ...}`, for input the page should fix.
fn invalid(msg: String) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({ "error": msg })),
    )
        .into_response()
}

/// `PUT /api/beets`: validate the new config (our rules, then `beet config`
/// when beets is installed) and replace the file atomically. Without a beet
/// binary it's saved after our checks, with a warning.
async fn save_beets(
    State(app): State<Arc<App>>,
    Json(u): Json<BeetsUpdate>,
) -> Result<Response, ApiError> {
    let cfg = beets_with(&app, &u.paths).await?;
    beets::ensure_config(&cfg.config)?;
    let yaml = match (u.form, u.yaml) {
        (Some(form), None) => {
            let current = std::fs::read_to_string(&cfg.config)
                .with_context(|| format!("reading {}", cfg.config.display()))?;
            match beets_config::apply_form(&current, &form) {
                Ok(y) => y,
                Err(e) => return Ok(invalid(format!("{e:#}"))),
            }
        }
        (None, Some(yaml)) => yaml,
        _ => return Ok(invalid("send either `form` or `yaml`".into())),
    };
    let saved = match beets::save_config(&cfg.bin, &cfg.config, &yaml).await? {
        Ok(s) => s,
        Err(msg) => return Ok(invalid(msg)),
    };
    let form = beets_config::read_form(&yaml).ok();
    let backup = saved.backup.map(|b| b.display().to_string());
    Ok(Json(json!({ "saved": true, "warning": saved.warning, "backup": backup, "form": form, "yaml": yaml, "path": cfg.config.display().to_string() }))
        .into_response())
}

/// `GET /api/review`: downloads beets couldn't match, oldest first. Items
/// parked before their playlist was recorded get it from the missing-tracks
/// report that names their id.
async fn review_list(State(app): State<Arc<App>>) -> Result<Json<Value>, ApiError> {
    let cfg = app.beets_config().await?;
    let mut items = beets::list_review(&cfg.review_dir)?;
    if items.iter().any(|i| i.playlist.is_none()) {
        if let Some(p) = &app.runner.missing_file {
            let store = missing::Store::load(p)?;
            for item in items.iter_mut().filter(|i| i.playlist.is_none()) {
                item.playlist = store.playlist_for_review(&item.id).map(str::to_string);
            }
        }
    }
    Ok(Json(
        json!({ "items": items, "dir": cfg.review_dir.display().to_string() }),
    ))
}

/// Import a review item (as-is or matched again). On success the item is
/// How to import a review item.
enum ReviewHow {
    /// With the files' own tags.
    AsIs,
    /// Matched again, pinned to the item's own id if it has one.
    Retry,
    /// Retagged to the id the user picked, then imported pinned to it,
    /// accepted whatever the match score.
    Pin(String),
}

/// Import a review item. On success the item is deleted and Navidrome is
/// asked to rescan.
async fn review_import(app: &App, id: &str, how: ReviewHow) -> Result<Json<Value>> {
    let cfg = app.beets_config().await?;
    let mut item = beets::load_review(&cfg.review_dir, id)?;
    let b = cfg.beets();
    let pinned = matches!(how, ReviewHow::Pin(_));
    let result = {
        let _one_at_a_time = IMPORT_LOCK.lock().await;
        match &how {
            ReviewHow::AsIs => b.import_as_is(&item.files, item.mode).await?,
            ReviewHow::Retry => beets::retry_review(&b, &item).await?,
            ReviewHow::Pin(mbid) => {
                if retag_review(app, &b, &item, mbid).await? {
                    item.mbid = Some(mbid.clone());
                    beets::save_review(&cfg.review_dir, &item)?;
                    b.import_trusted(&item.files, item.mode, mbid).await?
                } else {
                    ImportResult::Duplicate
                }
            }
        }
    };
    if pinned && result == ImportResult::NoMatch {
        bail!(
            "beets found nothing on MusicBrainz for that id; check it's the right {}",
            if item.mode == beets::ImportMode::Album {
                "release"
            } else {
                "recording"
            }
        );
    }
    let message = match result {
        ImportResult::Imported => {
            beets::delete_review(&cfg.review_dir, id)?;
            if let Some(conn) = app.connection() {
                tokio::spawn(async move {
                    if let Err(e) = Navidrome::new(conn).scan_and_wait(Duration::from_secs(600)).await {
                        logw!("Navidrome scan after a review import failed: {e:#}");
                    }
                });
            }
            "Imported. Navidrome is rescanning; the next sync adds it to the playlist."
        }
        ImportResult::Duplicate => "beets says it's already in the library, so the files stayed in review. Delete them if you don't need them.",
        ImportResult::NoMatch => bail!("beets still found no close match; try importing it as-is"),
        ImportResult::Failed(msg) => bail!("beets import failed: {msg}"),
    };
    Ok(Json(
        json!({ "result": if result == ImportResult::Imported { "imported" } else { "duplicate" }, "message": message }),
    ))
}

/// Retag a review item's files to the release (album) or recording (single
/// track) `mbid`. Every file is matched to a track before any is changed.
/// Returns false, changing nothing, when beets already has one of those
/// tracks on the release: merging a second copy would mix up the album.
async fn retag_review(
    app: &App,
    b: &beets::Beets,
    item: &beets::ReviewItem,
    mbid: &str,
) -> Result<bool> {
    if item.mode == beets::ImportMode::Singleton {
        for file in &item.files {
            mbtags::force_recording(file, mbid)?;
        }
        return Ok(true);
    }
    let release = mbhttp::release(&app.http, &app.mb_base, mbid).await?;
    let tracks = mbtags::place(&item.files, &item.wanted, &release)?;
    let have = b.release_recordings(&release.mbid).await?;
    if tracks
        .iter()
        .any(|t| have.iter().any(|h| h.eq_ignore_ascii_case(&t.recording_mbid)))
    {
        return Ok(false);
    }
    b.no_other_edition(&release).await?;
    for (file, track) in item.files.iter().zip(tracks) {
        mbtags::force(file, &release, track)?;
    }
    Ok(true)
}

/// `POST /api/review/{id}/as-is`: import with the files' own tags.
async fn review_as_is(
    State(app): State<Arc<App>>,
    UrlPath(id): UrlPath<String>,
) -> Result<Json<Value>, ApiError> {
    Ok(review_import(&app, &id, ReviewHow::AsIs).await?)
}

/// `POST /api/review/{id}/retry`: try beets matching again (e.g. after
/// editing the beets config).
async fn review_retry(
    State(app): State<Arc<App>>,
    UrlPath(id): UrlPath<String>,
) -> Result<Json<Value>, ApiError> {
    Ok(review_import(&app, &id, ReviewHow::Retry).await?)
}

#[derive(Deserialize)]
struct PinBody {
    /// A MusicBrainz id, or a MusicBrainz/ListenBrainz link to one.
    mbid: String,
}

/// `POST /api/review/{id}/mbid`: import pinned to a MusicBrainz recording
/// (single track) or release (album) the user picked.
async fn review_mbid(
    State(app): State<Arc<App>>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<PinBody>,
) -> Result<Json<Value>, ApiError> {
    let cfg = app.beets_config().await?;
    let item = beets::load_review(&cfg.review_dir, &id)?;
    let mbid = beets::review_search_id(&body.mbid, item.mode)?;
    Ok(review_import(&app, &id, ReviewHow::Pin(mbid)).await?)
}

/// `POST /api/review/{id}/delete`: delete the files and the item.
async fn review_delete(
    State(app): State<Arc<App>>,
    UrlPath(id): UrlPath<String>,
) -> Result<Json<Value>, ApiError> {
    let cfg = app.beets_config().await?;
    beets::delete_review(&cfg.review_dir, &id)?;
    Ok(Json(json!({ "deleted": id })))
}

/// `POST /api/check/listenbrainz`: check the token (if any) and that the user
/// exists. Returns a short message for the page.
async fn check_listenbrainz(
    State(app): State<Arc<App>>,
    Json(c): Json<Check>,
) -> Result<Json<Value>, ApiError> {
    let user = c.user.trim().to_string();
    // The token only ever goes to ListenBrainz, so no URL check is needed.
    let token = secret_or_saved(&app, c.secret, "listenbrainz_token", &[]).await?;
    let mut notes = Vec::new();
    if let Some(t) = &token {
        let req = app
            .http
            .get(format!("{}/1/validate-token", app.lb_base))
            .header("Authorization", format!("Token {t}"));
        let resp = lbhttp::send(req)
            .await
            .context("ListenBrainz token check: request failed")?;
        let v: Value = resp
            .json()
            .await
            .context("ListenBrainz token check: response was not JSON")?;
        if v.get("valid").and_then(Value::as_bool) != Some(true) {
            return Err(anyhow::anyhow!("ListenBrainz says the token isn't valid").into());
        }
        let owner = v
            .get("user_name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !user.is_empty() && !owner.eq_ignore_ascii_case(&user) {
            notes.push(format!("The token belongs to {owner}, not {user}, so {user}'s private playlists won't load."));
        } else {
            notes.push(format!("Token is valid for {owner}."));
        }
    }
    if !user.is_empty() {
        match app
            .fetch_listing(&user, ListKind::Mine, token.as_deref(), PICKER_COUNT, 0)
            .await
        {
            Ok(_) => notes.insert(0, format!("Found ListenBrainz user {user}.")),
            Err(e) if format!("{e:#}").contains("404") => {
                return Err(anyhow::anyhow!("ListenBrainz has no user named {user}").into())
            }
            Err(e) => return Err(e.context("checking the ListenBrainz user").into()),
        }
    }
    if notes.is_empty() {
        return Err(anyhow::anyhow!("enter a ListenBrainz username or token to check").into());
    }
    Ok(Json(json!({ "message": notes.join(" ") })))
}

#[cfg(test)]
mod tests {
    use super::{song_id_from, PAGE};

    /// Album and playlist lists share one header, one row, and one Shift-click range.
    /// The header checkbox reads "Select every album matching the filter" (built from
    /// `noun`), keeps bulk actions visible, and a checkbox has no hover tip.
    /// Download every album sends that filter's ids.
    #[test]
    fn page_selects_filtered_albums() {
        for needle in [
            "function listHead",
            "function listRow",
            "function selectRange",
            "function pickAlbum",
            "Select every ${noun} matching the filter",
            "Clear every ${noun} matching the filter",
            "noun: \"album\"",
            "filterOn ? { ids: downloadIds } : { all: true }",
            "e.shiftKey",
            "class=\"inc-group filters\"",
            "class=\"inc-group actions\"",
        ] {
            assert!(PAGE.contains(needle), "missing {needle}");
        }
        assert!(!PAGE.contains("id=\"incSelBar\""), "selection bar still replaces the list header");
        assert!(
            !PAGE.contains("Clear selection"),
            "clear selection button is redundant with the header checkbox"
        );
        assert!(
            !PAGE.contains("Select to merge or download"),
            "album checkboxes still have a hover tip"
        );
        assert!(!PAGE.contains("inc-head"), "album list still has its own header class");
        assert!(!PAGE.contains("inc-row"), "album list still has its own row class");
    }

    /// Playlist ticks use the same header. Enable, Disable, and Sync live there,
    /// and the old selection bar and per-group tick buttons are gone.
    #[test]
    fn page_selects_filtered_playlists() {
        for needle in [
            "noun: \"playlist\"",
            "Enable selected",
            "Disable selected",
            "Sync selected",
            "function pickPlaylist",
            "class=\"inc-group filters\"",
        ] {
            assert!(PAGE.contains(needle), "missing {needle}");
        }
        assert!(!PAGE.contains("id=\"bulkBar\""), "playlist selection bar is still separate");
        assert!(
            !PAGE.contains("Tick every playlist shown here"),
            "per-group tick buttons remain"
        );
    }

    /// A click toggles a checkbox after the handler returns, and Safari then
    /// restores a checkbox whose click was cancelled. Either way the tick lags
    /// the highlighted row by one click unless the wanted state is put back.
    #[test]
    fn page_repins_checkbox_after_click() {
        for needle in [
            "function pinChecked",
            "function repinChecks",
            "function scheduleRepin",
            "queueMicrotask(repinChecks)",
            "setTimeout(repinChecks, 0)",
        ] {
            assert!(PAGE.contains(needle), "missing {needle}");
        }
        let row = &PAGE[PAGE.find("function listRow").unwrap()..];
        let row = &row[..row.find("\n  /** Tick or untick `id`.").unwrap()];
        assert!(
            row.contains("scheduleRepin()"),
            "row click never restores the checkbox"
        );
        let head = &PAGE[PAGE.find("function listHead").unwrap()..];
        let head = &head[..head.find("\n  /**\n   * One selectable row:").unwrap()];
        assert!(
            head.contains("scheduleRepin()"),
            "header click never restores the checkbox"
        );
        let refresh = &PAGE[PAGE.find("function refreshPlaylistSelection").unwrap()..];
        let refresh = &refresh[..refresh.find("\n  function render").unwrap()];
        assert!(
            refresh.contains("pinChecked(box, on)"),
            "playlist refresh leaves the checkbox for the browser to toggle"
        );
        assert!(
            !refresh.contains("box.checked ="),
            "playlist refresh sets checked without remembering it"
        );
    }

    /// Playlist rows can link a track to a Navidrome song and undo it.
    #[test]
    fn page_has_link_and_unlink() {
        for needle in ["/api/link", "/api/unlink", "/api/songs/search", "function linkBox", "linkHeld.size"] {
            assert!(PAGE.contains(needle), "missing {needle}");
        }
    }

    /// The track chips and search redraw even while a Link panel or review row
    /// holds background redraws, so "All" isn't stuck on the last filter.
    #[test]
    fn page_track_filters_redraw_while_held() {
        assert!(PAGE.contains("function renderPlaylistTracks(force = false)"));
        assert!(PAGE.contains("if (!force && (reviewHeld.size || linkHeld.size)) return;"));
        assert!(PAGE.contains("onclick: () => { plReason = key; renderPlaylistTracks(true); }"));
        assert!(PAGE.contains(r#"$("plFilter").oninput = () => { if (plData) renderPlaylistTracks(true); };"#));
        // A panel on a row the filter hides is closed, so it can't hold redraws forever.
        assert!(PAGE.contains("if (!shownKeys.has(k)) { linkHeld.delete(k); delete linkOpen[k]; }"));
    }

    /// The playlist page shows that a clicked action is running: busy
    /// buttons get a spinner, an activity line shows while a sync is queued
    /// or running, and the page polls faster meanwhile.
    #[test]
    fn page_shows_busy_actions() {
        for needle in [
            "function markBusy",
            "function clearBusy",
            "function plActivity",
            "function refreshSoon",
            "markBusy(button, \"Starting…\")",
            "plActivity(plData.url)",
            "button.busy",
        ] {
            assert!(PAGE.contains(needle), "missing {needle}");
        }
        // queueSync must not fall back to a bare disable with no feedback.
        let queue = &PAGE[PAGE.find("async function queueSync").unwrap()..];
        let queue = &queue[..queue.find("\n  }\n").unwrap()];
        assert!(!queue.contains("button.disabled = true"), "queueSync shows no spinner");
    }

    /// Raw DOM `replaceChildren`/`append` turn a `null` argument into the
    /// text "null" (only `el()` drops them), so no call may pass a
    /// top-level `cond ? x : null` unless it filters nulls out first.
    #[test]
    fn page_never_appends_null_children() {
        for call in [".replaceChildren(", ".append("] {
            for (start, _) in PAGE.match_indices(call) {
                let args = &PAGE[start + call.len()..];
                let (mut depth, mut end) = (0i32, args.len());
                let mut top = String::new();
                for (i, ch) in args.char_indices() {
                    match ch {
                        '(' | '[' | '{' => depth += 1,
                        ')' | ']' | '}' if depth == 0 => {
                            end = i;
                            break;
                        }
                        ')' | ']' | '}' => depth -= 1,
                        _ => {}
                    }
                    if depth == 0 {
                        top.push(ch);
                    }
                }
                let body = &args[..end];
                assert!(
                    !top.contains(": null") || body.contains(".filter("),
                    "{call} at byte {start} can append a literal null: {}",
                    &body[..body.len().min(120)]
                );
            }
        }
    }

    /// Song ids come bare, in a web UI link, or as an `id=` parameter.
    #[test]
    fn song_ids_from_ids_and_links() {
        assert_eq!(song_id_from(" 3xFkZ9a_b-c ").unwrap(), "3xFkZ9a_b-c");
        assert_eq!(
            song_id_from("http://nas:4533/app/#/song/abc123/show").unwrap(),
            "abc123"
        );
        assert_eq!(
            song_id_from("http://nas:4533/rest/stream?id=abc123&u=me").unwrap(),
            "abc123"
        );
        assert!(song_id_from("").is_err());
        assert!(song_id_from("not an id").is_err());
        assert!(song_id_from("http://nas:4533/app/#/album/x").is_err());
    }

    /// The beets config editor lives in the beets section of Settings, not on its own tab.
    #[test]
    fn page_has_settings_menu_and_no_beets_tab() {
        assert!(!PAGE.contains(r##"href="#beets""##));
        assert!(!PAGE.contains(r#"id="view-beets""#));
        assert!(PAGE.contains("settings-menu"));
        assert!(PAGE.contains("#settings/beets"));
    }

    /// The sidebar has three groups, a link for every page, and its toggle.
    #[test]
    fn page_has_a_grouped_sidebar() {
        for group in ["Playlists", "Albums", "Other"] {
            assert!(PAGE.contains(&format!(r#"<h2 id="side{group}">{group}</h2>"#)), "{group}");
        }
        for href in [
            "#playlists",
            "#albums",
            "#albums/incomplete",
            "#albums/add",
            "#downloads",
            "#logs",
            "#settings",
        ] {
            assert!(PAGE.contains(&format!(r#"<a href="{href}" data-page"#)), "{href}");
        }
        assert!(PAGE.contains(r#"id="sideToggle""#));
        assert!(!PAGE.contains("nav.tabs"));
    }

    /// The sidebar's playlist and album links carry a red missing count and a yellow needs-review count,
    /// and album downloads waiting for review show on the Add page.
    #[test]
    fn page_has_tab_counts_and_album_review() {
        for id in [
            "missingCount",
            "plAttnCount",
            "albumMissingCount",
            "albumAttnCount",
            "albumReview",
        ] {
            assert!(PAGE.contains(&format!(r#"id="{id}""#)), "{id}");
        }
        assert!(PAGE.contains(".tab-count.attn"));
    }

    /// Add and Downloads are separate pages, and the old Downloads link goes to Add.
    #[test]
    fn page_has_add_and_downloads() {
        for id in ["view-add", "view-downloads", "slskText", "slskResults", "dlList", "dlOutcome", "dlFilter", "dlKind", "dlDays", "dlMore", "dlClear", "downloadCount", "abLive"] {
            assert!(PAGE.contains(&format!(r#"id="{id}""#)), "{id}");
        }
        assert!(PAGE.contains("/retry`, \"POST\"") && PAGE.contains("/api/downloads/history/clear"));
        // The menu's red counts are muted like the pills.
        let count = PAGE.split("\n  .tab-count {").nth(1).unwrap().split('}').next().unwrap();
        assert!(count.contains("background: color-mix(in oklch, var(--destructive) 12%, transparent)"), "{count}");
        assert!(PAGE.contains(r#"if (want === "albums/downloads") { want = "albums/add""#));
    }

    /// The Albums tab sorts and filters, and has no Details buttons any more;
    /// both log boxes share the one that only follows at the bottom.
    #[test]
    fn page_has_album_sort_merge_and_log_jump() {
        for id in ["incSort", "mergeDialog", "mergeNotice"] {
            assert!(PAGE.contains(&format!(r#"id="{id}""#)), "{id}");
        }
        assert!(!PAGE.contains(r#"textContent: "Details""#));
        assert!(PAGE.contains("Jump to bottom"));
        assert_eq!(PAGE.matches("= logBox(").count(), 2);
    }

    /// A playlist's Change control is an icon link like Sync, not a small outline button.
    #[test]
    fn playlist_change_is_an_icon_link() {
        assert!(PAGE.contains(r#"btn.append(icon("edit"), "Change")"#));
        assert!(!PAGE.contains(r#"className: "small", textContent: "Change""#));
    }
}
