//! Syncing for `jspf-sync serve`. On a schedule, or when the page asks, it fetches every picked
//! playlist URL plus the watched ListenBrainz playlists, and runs the same
//! sync as the one-shot CLI for each: match, download through slskd, import
//! with beets, rescan, write the Navidrome playlist.
//!
//! What it remembers per playlist (content hash, last result, the Navidrome
//! playlist it wrote) is kept in `.jspf-sync-runs.json`, so an unchanged,
//! finished playlist isn't synced again, and a playlist it created is
//! updated instead of created twice. Sync baselines are shared with the CLI
//! in `.jspf-sync-state.json`.

use crate::config::{Config, DownloadConfig};
use crate::navidrome::{Navidrome, PlaylistInfo};
use crate::prompt::{self, Decision, Destination};
use crate::serve::App;
use crate::settings::{self, bool_setting, int_setting, text_setting};
use crate::sync::{self, RetryMode};
use crate::{jspf, local_settings, missing, picker};
use anyhow::{bail, Context, Result};
use jspf_sync_core::listenbrainz::{self as lb, ListKind, Listed};
use jspf_sync_core::playlist_sync::{PlaylistOption, SyncMode, Target};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;

/// Default file for per-playlist run results, next to `.jspf-sync-state.json`.
pub const RUNS_FILE: &str = ".jspf-sync-runs.json";
/// How long one playlist waits for slskd downloads and beets imports.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How long one playlist waits for the Navidrome scan.
const SCAN_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// The last sync of one playlist, keyed by its (API) URL.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PlaylistRun {
    pub title: String,
    /// Unix seconds when the last attempt ended.
    pub finished_at: u64,
    /// Hash of the playlist text last synced.
    pub hash: u64,
    /// Unix seconds when the playlist text last changed; the give-up window
    /// for missing tracks counts from here.
    pub changed_at: u64,
    /// The sync option in effect when `playlist_id` was written.
    pub option: PlaylistOption,
    /// The Navidrome playlist this source writes to.
    pub playlist_id: Option<String>,
    pub in_library: usize,
    pub total: usize,
    pub complete: bool,
    /// One line for the page, e.g. "14 of 15 in library · updated 'Mix'".
    pub summary: String,
    /// Why the last attempt failed, if it did.
    pub error: Option<String>,
    /// Recent attempts, oldest first, at most `HISTORY_CAP`.
    #[serde(default)]
    pub history: Vec<Attempt>,
}

/// How many attempts each playlist remembers.
pub const HISTORY_CAP: usize = 20;

/// One sync attempt, for the playlist page.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Attempt {
    pub finished_at: u64,
    pub in_library: usize,
    pub total: usize,
    pub summary: String,
    pub error: Option<String>,
    /// Asked for from the page rather than run on the schedule.
    #[serde(default)]
    pub forced: bool,
    /// Positions of the tracks a single-track retry was for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracks: Vec<usize>,
}

/// What the page shows about the runner.
#[derive(Debug, Default, Serialize)]
pub struct Status {
    pub running: bool,
    /// Title of the playlist being synced right now.
    pub current: Option<String>,
    /// Why the last round stopped early (e.g. setup isn't finished).
    pub last_error: Option<String>,
    /// Problems that didn't stop the round (e.g. a ListenBrainz listing failed).
    pub warnings: Vec<String>,
    pub last_finished_at: Option<u64>,
    pub next_run_at: Option<u64>,
    /// Whether rounds run on a schedule; off, only buttons start one.
    pub scheduled: bool,
    pub playlists: BTreeMap<String, PlaylistRun>,
}

/// Shared between the sync loop and the web page.
pub struct Runner {
    pub status: Mutex<Status>,
    /// Wakes the loop early ("Sync now", or after settings change).
    pub wake: Notify,
    /// Where `PlaylistRun`s are saved; `None` keeps them in memory (tests).
    pub runs_file: Option<PathBuf>,
    /// Sync baselines, shared with the CLI.
    pub state_file: PathBuf,
    /// The missing-tracks report, shared with the CLI; `None` skips it (tests).
    pub missing_file: Option<PathBuf>,
    /// Playlists the next round retries even past the give-up window.
    forced: Mutex<Forced>,
}

/// Playlists a manual sync asked for. A manual sync retries unfinished
/// playlists even after the give-up window, e.g. once a track slskd
/// couldn't find has been added to the library by hand.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Forced {
    /// Every playlist ("Sync now").
    pub all: bool,
    /// Just these playlists, by source URL (a playlist's Sync button).
    pub urls: BTreeSet<String>,
    /// Just these tracks (1-based positions) of a playlist, by source URL.
    pub tracks: BTreeMap<String, BTreeSet<usize>>,
    /// How each of those tracks is retried, when not the normal way.
    pub modes: BTreeMap<String, BTreeMap<usize, RetryMode>>,
}

impl Forced {
    /// Whether the playlist at `url` ignores the give-up window this round.
    pub fn covers(&self, url: &str) -> bool {
        self.all || self.urls.contains(url) || self.tracks.contains_key(url)
    }

    /// Whether nothing was asked for.
    pub fn is_empty(&self) -> bool {
        !self.all && self.urls.is_empty() && self.tracks.is_empty()
    }

    /// Source URLs asked for one by one, in order.
    pub fn named_urls(&self) -> BTreeSet<String> {
        self.urls
            .iter()
            .chain(self.tracks.keys())
            .cloned()
            .collect()
    }

    /// The tracks to retry for `url`, or `None` to sync the whole playlist.
    /// A whole-playlist request wins over a track request for the same URL.
    pub fn only_tracks(&self, url: &str) -> Option<BTreeSet<usize>> {
        if self.all || self.urls.contains(url) {
            return None;
        }
        self.tracks.get(url).cloned()
    }

    /// The retry modes for [`Self::only_tracks`] of `url`; empty for a
    /// whole-playlist sync.
    pub fn retry_modes(&self, url: &str) -> BTreeMap<usize, RetryMode> {
        if self.only_tracks(url).is_none() {
            return BTreeMap::new();
        }
        self.modes.get(url).cloned().unwrap_or_default()
    }
}

/// A playlist to sync this round.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    /// API URL for ListenBrainz playlists, otherwise the URL as given.
    pub url: String,
    pub option: PlaylistOption,
    /// Title to fall back on when the playlist has none.
    pub title: String,
}

/// Current time in Unix seconds.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Runner {
    /// A runner that remembers earlier results from `runs_file`, if given.
    pub fn new(runs_file: Option<PathBuf>, state_file: PathBuf) -> Result<Self> {
        let playlists = match &runs_file {
            Some(path) => match std::fs::read_to_string(path) {
                Ok(t) => serde_json::from_str(&t)
                    .with_context(|| format!("parsing {}", path.display()))?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
                Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
            },
            None => BTreeMap::new(),
        };
        Ok(Self {
            status: Mutex::new(Status {
                playlists,
                ..Status::default()
            }),
            wake: Notify::new(),
            missing_file: runs_file
                .as_ref()
                .map(|p| p.with_file_name(missing::FILE_NAME)),
            runs_file,
            state_file,
            forced: Mutex::new(Forced::default()),
        })
    }

    /// Queue a manual sync of one playlist (`Some(url)`) or all of them, and
    /// wake the loop. It runs now, or right after the current round.
    pub fn force(&self, url: Option<String>) {
        let mut f = self.forced.lock().unwrap_or_else(|e| e.into_inner());
        match url {
            Some(u) => {
                f.urls.insert(u);
            }
            None => f.all = true,
        }
        drop(f);
        self.wake.notify_one();
    }

    /// Queue a retry of one track (1-based `position`) of the playlist at `url`.
    pub fn force_track(&self, url: String, position: usize, mode: RetryMode) {
        let mut f = self.forced.lock().unwrap_or_else(|e| e.into_inner());
        f.tracks.entry(url.clone()).or_default().insert(position);
        let modes = f.modes.entry(url).or_default();
        // The latest request for a track decides how it's retried.
        if mode == RetryMode::Normal {
            modes.remove(&position);
        } else {
            modes.insert(position, mode);
        }
        drop(f);
        self.wake.notify_one();
    }

    /// Clear the round's error and warnings once someone has read them.
    pub fn dismiss(&self) {
        self.with(|s| {
            s.last_error = None;
            s.warnings.clear();
        });
    }

    /// The last run of one playlist, for the page.
    pub fn playlist(&self, url: &str) -> Option<PlaylistRun> {
        self.get(url)
    }

    /// Whether no manual sync is waiting.
    pub fn forced_is_empty(&self) -> bool {
        self.forced
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    /// Take what manual syncs asked for, leaving nothing forced.
    pub fn take_forced(&self) -> Forced {
        std::mem::take(&mut *self.forced.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Run `f` with the status locked.
    fn with<T>(&self, f: impl FnOnce(&mut Status) -> T) -> T {
        f(&mut self.status.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// The status as JSON, for the page.
    pub fn snapshot(&self) -> Value {
        self.with(|s| serde_json::to_value(&*s).unwrap_or(Value::Null))
    }

    /// The last run of one playlist.
    fn get(&self, url: &str) -> Option<PlaylistRun> {
        self.with(|s| s.playlists.get(url).cloned())
    }

    /// Remember a playlist's run (adding it to the history) and save all runs to disk.
    fn record(&self, url: &str, mut run: PlaylistRun, attempt: Attempt) {
        push_history(&mut run.history, attempt);
        let text = self.with(|s| {
            s.playlists.insert(url.to_string(), run);
            serde_json::to_string_pretty(&s.playlists)
        });
        if let (Some(path), Ok(text)) = (&self.runs_file, text) {
            if let Err(e) = std::fs::write(path, text) {
                logw!("could not save {}: {e}", path.display());
            }
        }
    }
}

/// Append `a`, dropping the oldest past `HISTORY_CAP`.
pub fn push_history(history: &mut Vec<Attempt>, a: Attempt) {
    history.push(a);
    if history.len() > HISTORY_CAP {
        history.drain(..history.len() - HISTORY_CAP);
    }
}

/// The sources a manual one-playlist round syncs: the named ones, with the
/// option they were picked with (watched playlists use the default).
pub fn named_sources(
    all_picked: &[Source],
    urls: &BTreeSet<String>,
    runs: &BTreeMap<String, PlaylistRun>,
) -> Vec<Source> {
    urls.iter()
        .map(|u| {
            all_picked
                .iter()
                .find(|s| &s.url == u)
                .cloned()
                .unwrap_or_else(|| Source {
                    url: u.clone(),
                    option: PlaylistOption::default(),
                    title: runs.get(u).map_or_else(|| u.clone(), |r| r.title.clone()),
                })
        })
        .collect()
}

/// The picked URLs and their sync options, in the order they were saved.
pub fn picked_sources(config: &Map<String, Value>) -> Vec<Source> {
    let options = picker::configured_options(config);
    picker::configured_urls(config)
        .into_iter()
        .map(|u| {
            let url = lb::to_api_url(&u);
            Source {
                option: options.get(&url).cloned().unwrap_or_default(),
                title: u,
                url,
            }
        })
        .collect()
}

/// Picks a selection save should sync right away: ones that weren't picked
/// before, or whose option changed. Unpicked ones start nothing.
pub fn changed_picks(old: &[Source], new: &[Source]) -> Vec<String> {
    new.iter()
        .filter(|n| !old.iter().any(|o| o.url == n.url && o.option == n.option))
        .map(|n| n.url.clone())
        .collect()
}

/// Add watched ListenBrainz playlists that aren't picked already. They use
/// the default option: the playlist with the same name, one-way.
pub fn add_watched(sources: &mut Vec<Source>, listed: &[Listed]) {
    for l in listed {
        let url = lb::playlist_url(&l.mbid);
        if !sources.iter().any(|s| s.url == url) {
            let title = if l.title.is_empty() {
                l.mbid.clone()
            } else {
                l.title.clone()
            };
            sources.push(Source {
                url,
                option: PlaylistOption::default(),
                title,
            });
        }
    }
}

/// Whether a playlist needs syncing this round. It does when it's new, its
/// text or option changed, the last attempt failed, or it's two-way (edits in
/// Navidrome need sending back). Otherwise an unfinished playlist is retried
/// until `give_up_secs` after its text last changed.
pub fn should_sync(
    prev: Option<&PlaylistRun>,
    hash: u64,
    option: &PlaylistOption,
    now: u64,
    give_up_secs: u64,
) -> bool {
    match prev {
        None => true,
        Some(p) if p.hash != hash || p.option != *option || p.error.is_some() => true,
        Some(_) if option.mode == SyncMode::TwoWay => true,
        Some(p) => !p.complete && now.saturating_sub(p.changed_at) < give_up_secs,
    }
}

/// Which Navidrome playlist to write and how, without asking anyone. A
/// playlist this source wrote before (under the same option) is reused, so
/// "create a new playlist" creates it once and renames are followed.
pub fn decide(
    opt: &PlaylistOption,
    title: &str,
    existing: &[PlaylistInfo],
    prev: Option<&PlaylistRun>,
) -> Result<Decision> {
    let remembered = prev
        // Album mode only changes how tracks are downloaded, not where they go.
        .filter(|p| p.option.target == opt.target && p.option.mode == opt.mode)
        .and_then(|p| p.playlist_id.as_deref())
        .and_then(|id| existing.iter().find(|p| p.id == id));
    let update = |p: &PlaylistInfo, mode| Decision {
        dest: Destination::Existing {
            id: p.id.clone(),
            name: p.name.clone(),
        },
        mode,
    };
    let create = |name: &str| Decision {
        dest: Destination::New {
            name: name.to_string(),
        },
        mode: SyncMode::OneWay,
    };
    Ok(match &opt.target {
        Target::Existing { id } => {
            let p = existing.iter().find(|p| &p.id == id).with_context(|| {
                format!("the Navidrome playlist picked for this one (id {id}) no longer exists; pick another on the Playlists page")
            })?;
            update(p, opt.mode)
        }
        Target::New { name } => match remembered {
            Some(p) => update(p, SyncMode::OneWay),
            None => create(name),
        },
        Target::ByName => match remembered.or_else(|| prompt::find_by_name(existing, title)) {
            Some(p) => update(p, opt.mode),
            None => create(title),
        },
    })
}

/// One line describing a finished sync.
pub fn summarize(report: &sync::Report) -> String {
    let have = report.tracks.iter().filter(|t| t.song_id.is_some()).count();
    let mut out = format!("{have} of {} in library", report.tracks.len());
    match &report.write {
        Some(w) if w.created => out.push_str(&format!(" · created “{}”", w.playlist_name)),
        Some(w) => out.push_str(&format!(
            " · updated “{}” (+{}, −{})",
            w.playlist_name, w.added, w.removed
        )),
        None => out.push_str(" · nothing to write yet"),
    }
    out
}

/// Settings and connection needed for a round, or why it can't run.
fn round_config(app: &App, config: &Map<String, Value>) -> Result<Config> {
    let navidrome = app
        .connection()
        .context("the Navidrome connection isn't set up yet; finish the setup page")?;
    let missing = settings::missing_required(config);
    if !missing.is_empty() {
        bail!("setup isn't finished; missing: {}", missing.join(", "));
    }
    let download = DownloadConfig::from_lookup(
        |k| local_settings::env_fallback(config, k),
        &app.settings_dir(),
    )?;
    Ok(Config {
        navidrome,
        download: Some(download),
        listenbrainz_token: text_setting(config, "listenbrainz_token"),
    })
}

/// Every playlist a full round looks at: the picked ones, then the watched
/// ListenBrainz listings (fetched with copies at most `listing_age` seconds
/// old). Returns the sources and a warning per listing that failed.
pub async fn round_sources(
    app: &App,
    config: &Map<String, Value>,
    token: Option<&str>,
    listing_age: u64,
) -> (Vec<Source>, Vec<String>) {
    let mut sources = picked_sources(config);
    let mut warnings = Vec::new();
    let Some(user) = text_setting(config, "listenbrainz_user") else {
        return (sources, warnings);
    };
    for (kind, key) in [
        (ListKind::Mine, "listenbrainz_watch_mine"),
        (ListKind::CreatedFor, "listenbrainz_watch_created_for"),
    ] {
        if !bool_setting(config, key) {
            continue;
        }
        match app
            .fetch_listing(&user, kind, token, lb::LISTING_COUNT, listing_age)
            .await
        {
            Ok(listed) => add_watched(&mut sources, &listed),
            Err(e) => {
                let msg = format!(
                    "Could not list ListenBrainz {} playlists: {e:#}",
                    kind.tag()
                );
                logw!("{msg}");
                warnings.push(msg);
            }
        }
    }
    (sources, warnings)
}

/// One playlist named in a [`CheckReport`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Checked {
    pub url: String,
    pub title: String,
}

/// What "Check for changes" found, without syncing anything.
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct CheckReport {
    /// Synced before, but the text differs now.
    pub changed: Vec<Checked>,
    /// Never synced (new picks, or newly watched playlists).
    pub new: Vec<Checked>,
    pub unchanged: usize,
    /// Listings or playlists that couldn't be fetched.
    pub errors: Vec<String>,
}

/// Sort fetched playlists (source, hash of its text) into new, changed and
/// unchanged against the last runs.
pub fn classify(runs: &BTreeMap<String, PlaylistRun>, fetched: &[(Source, u64)]) -> CheckReport {
    let mut report = CheckReport::default();
    for (src, hash) in fetched {
        let item = || Checked {
            url: src.url.clone(),
            title: runs
                .get(&src.url)
                .map_or_else(|| src.title.clone(), |r| r.title.clone()),
        };
        match runs.get(&src.url) {
            None => report.new.push(item()),
            Some(r) if r.hash != *hash => report.changed.push(item()),
            Some(_) => report.unchanged += 1,
        }
    }
    report
}

/// Fetch fresh copies of every picked and watched playlist and report which
/// are new or changed since their last sync. Downloads nothing and leaves the
/// runs untouched; the fresh copies are cached, so the next round reuses them.
pub async fn check(app: &App) -> Result<CheckReport> {
    let config = app.load_config().await?;
    let token = text_setting(&config, "listenbrainz_token");
    let (sources, mut errors) = round_sources(app, &config, token.as_deref(), 0).await;
    let mut fetched = Vec::new();
    for src in sources {
        match app.fetch_playlist(&src.url, token.as_deref(), 0).await {
            Ok(text) => {
                let hash = fnv1a(text.as_bytes());
                fetched.push((src, hash));
            }
            Err(e) => errors.push(format!("{}: {e:#}", src.title)),
        }
    }
    let runs = app.runner.with(|s| s.playlists.clone());
    let mut report = classify(&runs, &fetched);
    report.errors = errors;
    logi!(
        "Checked {} playlist(s): {} changed, {} new, {} unchanged",
        fetched.len(),
        report.changed.len(),
        report.new.len(),
        report.unchanged
    );
    Ok(report)
}

/// Sync playlists once. A full round syncs every picked and watched
/// playlist; otherwise only the ones `forced` names. Fails only when the
/// round can't start; per-playlist problems are recorded on that playlist.
pub async fn run_once(app: &App, forced: &Forced, full: bool) -> Result<()> {
    // An album merge rewrites playlists and song ids; never sync during one.
    let _library = crate::albummerge::LIBRARY_LOCK.lock().await;
    let runner = &app.runner;
    let config = app.load_config().await?;
    let cfg = round_config(app, &config)?;
    let token = cfg.listenbrainz_token.as_deref();

    // A manual sync fetches fresh copies; otherwise recent ones are reused.
    let cache_age = App::cache_max_age(&config);
    let sources = if full {
        let listing_age = if forced.all { 0 } else { cache_age };
        let (sources, warnings) = round_sources(app, &config, token, listing_age).await;
        runner.with(|s| s.warnings = warnings);
        sources
    } else {
        let runs = runner.with(|s| s.playlists.clone());
        named_sources(&picked_sources(&config), &forced.named_urls(), &runs)
    };

    let give_up_hours = int_setting(&config, "give_up_hours").max(1) as u64 * 3600;
    for src in &sources {
        runner.with(|s| s.current = Some(src.title.clone()));
        let prev = runner.get(&src.url);
        let manual = forced.covers(&src.url);
        let only = if manual {
            forced.only_tracks(&src.url)
        } else {
            None
        };
        let job = Job {
            src,
            prev: prev.as_ref(),
            give_up_secs: if manual { u64::MAX } else { give_up_hours },
            max_age: if manual { 0 } else { cache_age },
            forced: manual,
            only: only.clone(),
            retry: forced.retry_modes(&src.url),
        };
        let attempt = |run: &PlaylistRun| Attempt {
            finished_at: run.finished_at,
            in_library: run.in_library,
            total: run.total,
            summary: run.summary.clone(),
            error: run.error.clone(),
            forced: manual,
            tracks: only.iter().flatten().copied().collect(),
        };
        let result = crate::log::SOURCE
            .scope(src.url.clone(), sync_with_fresh_settings(app, runner, &job))
            .await;
        match result {
            Ok(Some(run)) => {
                let a = attempt(&run);
                runner.record(&src.url, run, a);
            }
            Ok(None) => {}
            Err(e) => {
                crate::log::SOURCE
                    .scope(src.url.clone(), async { loge!("{}: {e:#}", src.title) })
                    .await;
                let failed = PlaylistRun {
                    title: prev.as_ref().map_or(src.title.clone(), |p| p.title.clone()),
                    finished_at: now(),
                    error: Some(format!("{e:#}")),
                    ..prev.unwrap_or_default()
                };
                let a = attempt(&failed);
                runner.record(&src.url, failed, a);
            }
        }
    }
    Ok(())
}

/// One playlist to sync this round and how.
pub struct Job<'a> {
    pub src: &'a Source,
    pub prev: Option<&'a PlaylistRun>,
    /// Retry missing tracks until this long after the text last changed.
    pub give_up_secs: u64,
    /// Reuse a fetched copy at most this old.
    pub max_age: u64,
    /// Asked for from the page: sync even if unchanged and finished.
    pub forced: bool,
    /// Only fetch these missing tracks (1-based positions).
    pub only: Option<BTreeSet<usize>>,
    /// How some of those tracks are retried (see [`sync::RetryMode`]).
    pub retry: BTreeMap<usize, RetryMode>,
}

/// Re-read the saved settings, then sync one playlist. A round can take a
/// long time, so this makes a credential fix on the page apply to the very
/// next playlist instead of only to the next round.
async fn sync_with_fresh_settings(
    app: &App,
    runner: &Runner,
    job: &Job<'_>,
) -> Result<Option<PlaylistRun>> {
    let config = app.load_config().await?;
    let cfg = round_config(app, &config)?;
    let nav = Navidrome::new(cfg.navidrome.clone());
    sync_one(app, runner, &cfg, &nav, job).await
}

/// Fetch (or reuse a copy at most `job.max_age` seconds old) and, if needed,
/// sync one playlist. `None` means it was skipped.
async fn sync_one(
    app: &App,
    runner: &Runner,
    cfg: &Config,
    nav: &Navidrome,
    job: &Job<'_>,
) -> Result<Option<PlaylistRun>> {
    let (src, prev) = (job.src, job.prev);
    let text = app
        .fetch_playlist(&src.url, cfg.listenbrainz_token.as_deref(), job.max_age)
        .await?;
    let hash = fnv1a(text.as_bytes());
    let started = now();
    if !job.forced && !should_sync(prev, hash, &src.option, started, job.give_up_secs) {
        return Ok(None);
    }
    let playlist = jspf::parse(&text).context("parsing the playlist")?;
    let title = playlist
        .title
        .clone()
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| src.title.clone());
    runner.with(|s| s.current = Some(title.clone()));
    logi!("Syncing '{title}' ({})", src.url);
    if src.option.mode == SyncMode::TwoWay {
        if let Some(why) = sync::two_way_blocked(cfg, &playlist) {
            bail!("{why}");
        }
    }
    let existing: Vec<PlaylistInfo> = nav
        .playlists()
        .await?
        .into_iter()
        .filter(|p| !p.readonly)
        .collect();
    let decision = decide(&src.option, &title, &existing, prev)?;
    let opts = sync::Options {
        decision,
        state_path: runner.state_file.clone(),
        lb_base: app.lb_base.clone(),
        dry_run: false,
        download_timeout: DOWNLOAD_TIMEOUT,
        scan_timeout: SCAN_TIMEOUT,
        album: src.option.album,
        only: job.only.clone(),
        retry: job.retry.clone(),
        interactive: false,
    };
    let report = sync::run(cfg, &playlist, &opts).await?;
    for line in report.render().lines() {
        logi!("{line}");
    }
    if let Some(path) = &runner.missing_file {
        let mut entry = missing::from_report(&report, &title, now());
        // Tracks a single-track retry left alone keep their last reason.
        if let Some(only) = &job.only {
            if let Ok(store) = missing::Store::load(path) {
                if let Some(old) = store.playlists.get(&src.url) {
                    missing::keep_untouched(&mut entry, old, only);
                }
            }
        }
        if let Err(e) = missing::Store::record(path, &src.url, entry) {
            logw!("could not save the missing-tracks report: {e:#}");
        }
    }
    let changed_at = match prev {
        Some(p) if p.hash == hash => p.changed_at,
        _ => started,
    };
    Ok(Some(PlaylistRun {
        title,
        finished_at: now(),
        hash,
        changed_at,
        option: src.option.clone(),
        playlist_id: report
            .playlist_id
            .clone()
            .or_else(|| prev.and_then(|p| p.playlist_id.clone())),
        in_library: report.tracks.iter().filter(|t| t.song_id.is_some()).count(),
        total: report.tracks.len(),
        complete: report.complete(),
        summary: summarize(&report),
        error: None,
        history: prev.map(|p| p.history.clone()).unwrap_or_default(),
    }))
}

/// FNV-1a 64-bit hash; small and stable across platforms and builds.
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// What the loop does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    /// Wait for a button.
    Idle,
    /// Sync only what was asked for.
    Named,
    /// Sync every picked and watched playlist.
    Full,
}

/// Decide the next round. `woken` with nothing asked for means settings
/// changed, which is a full round on a schedule and nothing without one.
pub fn next_round(forced: &Forced, due: bool, scheduled: bool) -> Next {
    if forced.all || (scheduled && (due || forced.is_empty())) {
        Next::Full
    } else if forced.is_empty() {
        Next::Idle
    } else {
        Next::Named
    }
}

/// Sync now, then again every `sync_every_minutes` (or when woken), forever.
/// With `schedule_enabled` off it only syncs what a button asked for.
/// Being woken for one playlist or track syncs just that, and the next full
/// round stays on schedule.
pub async fn run_loop(app: Arc<App>) {
    let runner = &app.runner;
    let mut next_full_at = 0;
    loop {
        let forced = runner.take_forced();
        let scheduled = match app.load_config().await {
            Ok(c) => bool_setting(&c, "schedule_enabled"),
            // Unknown, so don't start anything nobody asked for.
            Err(e) => {
                loge!("reading the settings: {e:#}");
                false
            }
        };
        let next = next_round(&forced, now() >= next_full_at, scheduled);
        if next == Next::Idle {
            runner.with(|s| {
                s.scheduled = false;
                s.next_run_at = None;
            });
            // The timer only matters after a failed read; otherwise it's a no-op.
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(60)) => {}
                _ = runner.wake.notified() => {}
            }
            continue;
        }
        let full = next == Next::Full;
        runner.with(|s| {
            s.running = true;
            s.scheduled = scheduled;
            s.next_run_at = None;
        });
        let result = run_once(&app, &forced, full).await;
        if let Err(e) = &result {
            loge!("sync round skipped: {e:#}");
        }
        let (minutes, scheduled) = app
            .load_config()
            .await
            .map(|c| (int_setting(&c, "sync_every_minutes"), bool_setting(&c, "schedule_enabled")))
            .unwrap_or((60, true));
        let minutes = minutes.max(5) as u64;
        if full {
            next_full_at = now() + minutes * 60;
        }
        runner.with(|s| {
            s.running = false;
            s.current = None;
            if full || result.is_err() {
                s.last_error = result.err().map(|e| format!("{e:#}"));
            }
            s.last_finished_at = Some(now());
            s.scheduled = scheduled;
            s.next_run_at = scheduled.then_some(next_full_at);
        });
        // Something asked for while this round ran goes next.
        if !runner.forced_is_empty() {
            continue;
        }
        if !scheduled {
            runner.wake.notified().await;
            continue;
        }
        let wait = next_full_at.saturating_sub(now());
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
            _ = runner.wake.notified() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pl(id: &str, name: &str) -> PlaylistInfo {
        PlaylistInfo {
            id: id.into(),
            name: name.into(),
            song_count: Some(1),
            readonly: false,
            owner: None,
        }
    }

    fn opt(target: Target, mode: SyncMode) -> PlaylistOption {
        PlaylistOption {
            target,
            mode,
            album: false,
        }
    }

    #[test]
    fn manual_only_runs_just_what_was_asked_for() {
        let none = Forced::default();
        let all = Forced { all: true, ..Forced::default() };
        let one = Forced { urls: BTreeSet::from(["u".to_string()]), ..Forced::default() };
        for due in [false, true] {
            assert_eq!(next_round(&none, due, false), Next::Idle);
            assert_eq!(next_round(&one, due, false), Next::Named);
            assert_eq!(next_round(&all, due, false), Next::Full);
            assert_eq!(next_round(&none, due, true), Next::Full);
        }
        assert_eq!(next_round(&one, false, true), Next::Named);
        assert_eq!(next_round(&one, true, true), Next::Full);
    }

    #[test]
    fn track_and_playlist_requests_combine() {
        let r = Runner::new(None, PathBuf::from("s.json")).unwrap();
        r.force_track("https://x/a.jspf".into(), 3, RetryMode::Locate);
        r.force_track("https://x/a.jspf".into(), 5, RetryMode::Normal);
        r.force_track("https://x/b.jspf".into(), 1, RetryMode::Download);
        r.force(Some("https://x/b.jspf".into()));
        assert!(!r.forced_is_empty());
        let f = r.take_forced();
        assert!(r.forced_is_empty());
        assert_eq!(
            f.only_tracks("https://x/a.jspf"),
            Some(BTreeSet::from([3, 5]))
        );
        assert_eq!(
            f.only_tracks("https://x/b.jspf"),
            None,
            "a whole-playlist sync wins"
        );
        assert!(f.covers("https://x/a.jspf") && !f.covers("https://x/c.jspf"));
        assert_eq!(f.named_urls().len(), 2);
        assert_eq!(
            f.retry_modes("https://x/a.jspf"),
            BTreeMap::from([(3, RetryMode::Locate)])
        );
        assert!(
            f.retry_modes("https://x/b.jspf").is_empty(),
            "a whole-playlist sync drops track modes"
        );
    }

    #[test]
    fn a_later_track_request_replaces_its_mode() {
        let r = Runner::new(None, PathBuf::from("s.json")).unwrap();
        r.force_track("https://x/a.jspf".into(), 2, RetryMode::Download);
        r.force_track("https://x/a.jspf".into(), 2, RetryMode::Normal);
        assert!(r.take_forced().retry_modes("https://x/a.jspf").is_empty());
    }

    #[test]
    fn named_sources_keep_picked_options_and_fall_back_for_watched() {
        let picked = vec![Source {
            url: "https://x/a.jspf".into(),
            option: opt(Target::New { name: "A".into() }, SyncMode::OneWay),
            title: "a".into(),
        }];
        let runs = BTreeMap::from([(
            "https://x/w".to_string(),
            PlaylistRun {
                title: "Watched".into(),
                ..Default::default()
            },
        )]);
        let urls = BTreeSet::from(["https://x/a.jspf".to_string(), "https://x/w".to_string()]);
        let got = named_sources(&picked, &urls, &runs);
        assert_eq!(got[0], picked[0]);
        assert_eq!(
            (got[1].title.as_str(), &got[1].option),
            ("Watched", &PlaylistOption::default())
        );
    }

    #[test]
    fn history_is_capped_and_old_runs_files_still_load() {
        let mut h = Vec::new();
        for i in 0..HISTORY_CAP + 5 {
            push_history(
                &mut h,
                Attempt {
                    finished_at: i as u64,
                    ..Default::default()
                },
            );
        }
        assert_eq!(h.len(), HISTORY_CAP);
        assert_eq!(h[0].finished_at, 5);
        let old: PlaylistRun = serde_json::from_value(json!({
            "title": "T", "finished_at": 1, "hash": 2, "changed_at": 1,
            "option": {"target": {"kind": "by_name"}, "mode": "one_way"},
            "playlist_id": null, "in_library": 1, "total": 1, "complete": true, "summary": "s", "error": null
        }))
        .unwrap();
        assert!(old.history.is_empty());
    }

    #[test]
    fn dismiss_clears_the_round_error_and_warnings() {
        let r = Runner::new(None, PathBuf::from("s.json")).unwrap();
        r.with(|s| {
            s.last_error = Some("ListenBrainz down".into());
            s.warnings = vec!["Could not list".into()];
        });
        r.dismiss();
        let snap = r.snapshot();
        assert!(snap["last_error"].is_null() && snap["warnings"].as_array().unwrap().is_empty());
    }

    #[test]
    fn picked_and_watched_sources_are_merged_without_duplicates() {
        let cfg = json!({
            "playlist_urls": ["https://listenbrainz.org/playlist/m1", "https://x/a.jspf"],
            "playlist_options": {"https://x/a.jspf": {"target": {"kind": "new", "name": "A"}, "mode": "one_way"}}
        });
        let mut s = picked_sources(cfg.as_object().unwrap());
        assert_eq!(s[0].url, lb::playlist_url("m1"));
        assert_eq!(s[1].option.target, Target::New { name: "A".into() });
        let listed = vec![
            Listed {
                mbid: "m1".into(),
                title: "One".into(),
                modified: String::new(),
            },
            Listed {
                mbid: "m2".into(),
                title: String::new(),
                modified: String::new(),
            },
        ];
        add_watched(&mut s, &listed);
        assert_eq!(s.len(), 3);
        assert_eq!(
            (s[2].url.as_str(), s[2].title.as_str()),
            (lb::playlist_url("m2").as_str(), "m2")
        );
    }

    #[test]
    fn skips_finished_unchanged_playlists_and_gives_up_on_stuck_ones() {
        let o = PlaylistOption::default();
        let done = PlaylistRun {
            hash: 7,
            complete: true,
            changed_at: 100,
            ..Default::default()
        };
        assert!(should_sync(None, 7, &o, 200, 3600));
        assert!(!should_sync(Some(&done), 7, &o, 200, 3600));
        assert!(should_sync(Some(&done), 8, &o, 200, 3600));
        assert!(should_sync(
            Some(&done),
            7,
            &opt(Target::ByName, SyncMode::AddOnly),
            200,
            3600
        ));
        let two_way = opt(Target::ByName, SyncMode::TwoWay);
        assert!(should_sync(
            Some(&PlaylistRun {
                option: two_way.clone(),
                ..done.clone()
            }),
            7,
            &two_way,
            200,
            3600
        ));
        let failed = PlaylistRun {
            error: Some("x".into()),
            ..done.clone()
        };
        assert!(should_sync(Some(&failed), 7, &o, 200, 3600));
        let stuck = PlaylistRun {
            complete: false,
            ..done.clone()
        };
        assert!(should_sync(Some(&stuck), 7, &o, 3000, 3600));
        assert!(!should_sync(Some(&stuck), 7, &o, 4000, 3600));
        // A manual sync lifts the give-up window, but still skips finished ones.
        assert!(should_sync(Some(&stuck), 7, &o, 4000, u64::MAX));
        assert!(!should_sync(Some(&done), 7, &o, 4000, u64::MAX));
    }

    #[test]
    fn manual_syncs_force_once() {
        let r = Runner::new(None, PathBuf::from("unused")).unwrap();
        r.force(Some("https://x/a.jspf".into()));
        let f = r.take_forced();
        assert!(f.covers("https://x/a.jspf") && !f.covers("https://x/b.jspf"));
        assert_eq!(r.take_forced(), Forced::default(), "taking clears it");
        r.force(None);
        assert!(r.take_forced().covers("https://x/b.jspf"));
    }

    #[test]
    fn decides_targets_without_asking() {
        let existing = [pl("p1", "Mix"), pl("p2", "Other")];
        let by_name = PlaylistOption::default();
        let d = decide(&by_name, "mix", &existing, None).unwrap();
        assert_eq!(
            d.dest,
            Destination::Existing {
                id: "p1".into(),
                name: "Mix".into()
            }
        );
        let d = decide(
            &opt(Target::ByName, SyncMode::AddOnly),
            "New one",
            &existing,
            None,
        )
        .unwrap();
        assert_eq!(
            (d.dest, d.mode),
            (
                Destination::New {
                    name: "New one".into()
                },
                SyncMode::OneWay
            )
        );

        // A playlist written before is reused, even after a rename...
        let prev = PlaylistRun {
            playlist_id: Some("p2".into()),
            ..Default::default()
        };
        assert_eq!(
            decide(&by_name, "Mix", &existing, Some(&prev))
                .unwrap()
                .dest,
            Destination::Existing {
                id: "p2".into(),
                name: "Other".into()
            }
        );
        // ...but not after the option changed.
        let new = opt(
            Target::New {
                name: "Fresh".into(),
            },
            SyncMode::OneWay,
        );
        assert_eq!(
            decide(&new, "Mix", &existing, Some(&prev)).unwrap().dest,
            Destination::New {
                name: "Fresh".into()
            }
        );
        let prev_new = PlaylistRun {
            option: new.clone(),
            ..prev
        };
        assert_eq!(
            decide(&new, "Mix", &existing, Some(&prev_new))
                .unwrap()
                .dest,
            Destination::Existing {
                id: "p2".into(),
                name: "Other".into()
            }
        );

        let gone = opt(Target::Existing { id: "zz".into() }, SyncMode::OneWay);
        assert!(decide(&gone, "Mix", &existing, None)
            .unwrap_err()
            .to_string()
            .contains("no longer exists"));
        let picked = opt(Target::Existing { id: "p2".into() }, SyncMode::RemoveOnly);
        assert_eq!(
            decide(&picked, "Mix", &existing, None).unwrap().mode,
            SyncMode::RemoveOnly
        );
    }
    #[test]
    fn check_sorts_playlists_into_new_changed_and_unchanged() {
        let src = |u: &str| Source {
            url: u.into(),
            option: PlaylistOption::default(),
            title: format!("t-{u}"),
        };
        let runs = BTreeMap::from([
            (
                "a".to_string(),
                PlaylistRun {
                    title: "A".into(),
                    hash: 1,
                    ..Default::default()
                },
            ),
            (
                "b".to_string(),
                PlaylistRun {
                    title: "B".into(),
                    hash: 2,
                    ..Default::default()
                },
            ),
        ]);
        let got = classify(&runs, &[(src("a"), 1), (src("b"), 9), (src("c"), 3)]);
        assert_eq!(got.unchanged, 1);
        assert_eq!(
            got.changed,
            vec![Checked {
                url: "b".into(),
                title: "B".into()
            }]
        );
        assert_eq!(
            got.new,
            vec![Checked {
                url: "c".into(),
                title: "t-c".into()
            }]
        );
    }

    #[test]
    fn selection_saves_queue_only_new_or_changed_picks() {
        let src = |u: &str, album: bool| Source {
            url: u.into(),
            option: PlaylistOption {
                album,
                ..Default::default()
            },
            title: u.into(),
        };
        let old = vec![src("a", false), src("b", false), src("gone", false)];
        let new = vec![src("a", false), src("b", true), src("c", false)];
        assert_eq!(
            changed_picks(&old, &new),
            vec!["b".to_string(), "c".to_string()]
        );
        assert!(
            changed_picks(&old, &old[..1]).is_empty(),
            "unpicking starts nothing"
        );
    }
}
