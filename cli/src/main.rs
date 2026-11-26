//! CLI entry point for jspf-sync.

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use jspf_sync::beets::{self, BeetMissing, ImportResult};
use jspf_sync::config::{BeetsConfig, Config, ServerConfig};
use jspf_sync::download::{self, FetchOpts, FetchResult};
use jspf_sync::ignored::Ignored;
use jspf_sync::lbpush::ListenBrainz;
use jspf_sync::navidrome::Navidrome;
use jspf_sync::prompt::{self, Flags};
use jspf_sync::runner::{Runner, RUNS_FILE};
use jspf_sync::slskd::Slskd;
use jspf_sync::state::FILE_NAME;
use jspf_sync::{
    albumfill, albumjobs, daemon, ignored, incomplete, jspf, libscan, local_settings, missing, serve, source, sync,
};
use jspf_sync_core::listenbrainz;
use jspf_sync_core::playlist_sync::SyncMode;
use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Download tracks missing from a JSPF playlist through slskd, import them
/// with beets, then create the playlist in Navidrome. Settings come from
/// NAVIDROME_*, SLSKD_*, FORMATS, MIN_BITRATE, MAX_PARALLEL, BEET_BIN,
/// BEETS_CONFIG and REVIEW_DIR environment variables (or a .env file); slskd,
/// beets and ListenBrainz settings saved by `serve` in jspf-sync.json are used
/// as a fallback.
#[derive(Parser)]
#[command(
    version,
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// Path to a .jspf file, or a playlist URL (a JSPF URL or a ListenBrainz
    /// playlist link).
    #[arg(required = true, value_name = "FILE_OR_URL")]
    file: Option<String>,
    /// Playlist name in Navidrome (defaults to the JSPF title, then the file name).
    #[arg(long)]
    name: Option<String>,
    /// Only report which tracks are found or missing; change nothing.
    #[arg(long)]
    dry_run: bool,
    /// Minutes to wait for all slskd downloads and beets imports.
    #[arg(long, default_value_t = 30)]
    timeout: u64,
    /// Minutes to wait for the Navidrome library scan.
    #[arg(long, default_value_t = 10)]
    scan_timeout: u64,
    /// Download missing tracks as whole albums (grouped by artist and album)
    /// and import them with beets in album mode. Tracks without an album are
    /// still fetched one by one.
    #[arg(long)]
    album: bool,
    /// Sync mode for an existing playlist: one-way, add-only, remove-only or
    /// two-way (two-way needs a ListenBrainz playlist and LISTENBRAINZ_TOKEN).
    #[arg(long, value_parser = parse_mode)]
    mode: Option<SyncMode>,
    /// Update this Navidrome playlist (by id) instead of looking one up by name.
    #[arg(long, conflicts_with = "new")]
    playlist_id: Option<String>,
    /// Always create a new playlist, even if one with the name exists.
    #[arg(long)]
    new: bool,
}

/// Parse a `--mode` value.
fn parse_mode(s: &str) -> Result<SyncMode, String> {
    SyncMode::parse(s)
        .ok_or_else(|| "expected one-way, add-only, remove-only or two-way".to_string())
}

#[derive(Subcommand)]
enum Command {
    /// Run a local web page with a setup wizard, settings editor and playlist
    /// picker, and sync the picked playlists from here on a schedule. Uses
    /// NAVIDROME_* if set; otherwise the page asks for them.
    Serve {
        /// IP address or network interface name (e.g. `en0`) to listen on.
        /// Use 0.0.0.0 for every interface. The page has no login unless you turn one
        /// on, so keep it local until then.
        #[arg(long, env = "JSPF_SYNC_HOST", default_value = "127.0.0.1")]
        host: String,
        /// Port to listen on.
        #[arg(long, env = "JSPF_SYNC_PORT", default_value_t = 8765)]
        port: u16,
        /// Full address to listen on (e.g. `192.168.1.5:9000`); overrides --host and --port.
        #[arg(long, conflicts_with_all = ["host", "port"])]
        bind: Option<SocketAddr>,
        /// Settings file the page saves to.
        #[arg(long, default_value = local_settings::FILE_NAME)]
        settings: PathBuf,
        /// Extra host name the page may be opened under (e.g. `nas.local`),
        /// besides this machine's addresses. Repeat for more; or set
        /// JSPF_SYNC_ALLOWED_HOSTS, comma-separated.
        #[arg(
            long = "allowed-host",
            env = "JSPF_SYNC_ALLOWED_HOSTS",
            value_delimiter = ','
        )]
        allowed_hosts: Vec<String>,
    },
    /// Install `serve` as a systemd service on Linux (or remove it, or show
    /// its status). A system service needs sudo and runs as the user who ran
    /// sudo; `--user` installs a service for your own systemd instance.
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// List the tracks that couldn't be downloaded or matched, per playlist,
    /// as of each playlist's last sync (CLI or `serve`).
    Missing {
        /// Only show playlists whose title or source contains this.
        filter: Option<String>,
        /// Also list playlists with nothing missing.
        #[arg(long)]
        all: bool,
        /// Show what slskd, beets or the matcher said for each track.
        #[arg(short, long)]
        details: bool,
        /// Print the raw report as JSON.
        #[arg(long, conflicts_with_all = ["all", "details"])]
        json: bool,
    },
    /// Show, check or edit the beets config jspf-sync imports with.
    Beets {
        #[command(subcommand)]
        action: BeetsAction,
    },
    /// Handle downloads beets couldn't match, parked in the review folder.
    Review {
        #[command(subcommand)]
        action: ReviewAction,
    },
    /// Albums in the beets library that are missing tracks, from the last
    /// scan (cached in .jspf-sync-incomplete.json). Needs beets' MusicBrainz
    /// ids on the albums. `incomplete fetch` downloads the missing tracks.
    Incomplete {
        #[command(subcommand)]
        action: Option<IncompleteAction>,
        /// Update beets for deleted, changed and new files and scan the
        /// library again, instead of showing the last scan.
        #[arg(long)]
        rescan: bool,
        /// Print the list as JSON.
        #[arg(long)]
        json: bool,
    },
    /// One-off album jobs: download every track of an album from a
    /// ListenBrainz or MusicBrainz link, pinned to its MusicBrainz release.
    Album {
        #[command(subcommand)]
        action: AlbumAction,
    },
    /// The web page's optional login. Changes apply to a running `serve` at once.
    Login {
        #[command(subcommand)]
        action: LoginAction,
        /// Settings file the login is saved in.
        #[arg(long, global = true, default_value = local_settings::FILE_NAME)]
        settings: PathBuf,
    },
    /// Development helper: search slskd for one track and download the best
    /// match. Reads SLSKD_URL, SLSKD_API_KEY and SLSKD_DOWNLOADS_DIR.
    Fetch {
        artist: String,
        title: String,
        /// Album name, used to rank results (and as the folder with --whole-album).
        #[arg(long)]
        album: Option<String>,
        /// Download the whole album folder instead of one track (needs --album).
        #[arg(long, requires = "album")]
        whole_album: bool,
    },
}

#[derive(Subcommand)]
enum LoginAction {
    /// Turn login on, or reset its username and password (asks for the password).
    Set { user: String },
    /// Turn login off.
    Disable,
    /// Show whether login is on.
    Status,
}

#[derive(Subcommand)]
enum IncompleteAction {
    /// Check one album again, updating beets for deleted, changed and new files.
    Scan {
        /// beets album id.
        id: u64,
    },
    /// Download the missing tracks of these albums (ids from the list).
    Fetch {
        /// beets album ids, as `jspf-sync incomplete` lists them.
        #[arg(required_unless_present = "all")]
        ids: Vec<u64>,
        /// Every album in the list.
        #[arg(long, conflicts_with = "ids")]
        all: bool,
        /// Minutes to wait for all downloads and imports.
        #[arg(long, default_value_t = 60)]
        timeout: u64,
    },
}

#[derive(Subcommand)]
enum AlbumAction {
    /// Add a job from a link and run it (listenbrainz.org/album/<id>,
    /// musicbrainz.org/release/<id>, a recording link for its album, ...).
    Add {
        url: String,
        /// Use this MusicBrainz release (edition) of the album.
        #[arg(long)]
        release: Option<String>,
        /// Minutes to wait for all downloads and imports.
        #[arg(long, default_value_t = 60)]
        timeout: u64,
    },
    /// List the jobs and each track's state.
    List,
    /// Pick the edition for a job that is waiting on one, then run it.
    /// Without RELEASE, asks in the terminal.
    Edition {
        id: String,
        release: Option<String>,
        #[arg(long, default_value_t = 60)]
        timeout: u64,
    },
    /// Try the tracks that are still missing again.
    Retry {
        id: String,
        #[arg(long, default_value_t = 60)]
        timeout: u64,
    },
    /// Mark a job complete: it's removed from the list (the music stays).
    Done { id: String },
}

#[derive(Subcommand)]
enum BeetsAction {
    /// Print where the beets config is (BEETS_CONFIG, default beets.yaml).
    Path,
    /// Print the beets config.
    Show,
    /// Run `beet version` and have beets load the config.
    Check,
    /// Open the config in $VISUAL or $EDITOR, then validate it.
    Edit,
    /// Check an existing beets config and copy it over jspf-sync's own
    /// (the old one is kept as .bak). Lists recommended changes first.
    Import {
        /// Path to the existing config, e.g. ~/.config/beets/config.yaml.
        path: String,
        /// Apply the changes jspf-sync can make for you before copying.
        #[arg(long)]
        fix: bool,
        /// Only check and print the issues; don't copy anything.
        #[arg(long, conflicts_with = "fix")]
        check: bool,
    },
}

/// Options shared by every `daemon` action.
#[derive(clap::Args)]
struct DaemonTarget {
    /// Service name (the unit is `<NAME>.service`).
    #[arg(long, default_value = "jspf-sync")]
    name: String,
    /// Use a `systemctl --user` service instead of a system one.
    #[arg(long)]
    user: bool,
}

#[derive(Subcommand)]
enum DaemonAction {
    /// Write the unit file, then enable and start the service.
    Install {
        #[command(flatten)]
        target: DaemonTarget,
        #[command(flatten)]
        unit: DaemonUnit,
        /// Replace an existing unit file.
        #[arg(long)]
        force: bool,
    },
    /// Print the unit file `install` would write, without changing anything.
    Print {
        #[command(flatten)]
        target: DaemonTarget,
        #[command(flatten)]
        unit: DaemonUnit,
    },
    /// Stop and disable the service and delete its unit file.
    Uninstall {
        #[command(flatten)]
        target: DaemonTarget,
    },
    /// Show `systemctl status` for the service.
    Status {
        #[command(flatten)]
        target: DaemonTarget,
    },
}

/// What the service runs. Unset options are left to `.env` in the directory.
#[derive(clap::Args)]
struct DaemonUnit {
    /// Directory the service runs from, where `.env`, jspf-sync.json and the
    /// state files live (default: the current directory).
    #[arg(long)]
    dir: Option<PathBuf>,
    /// Passed to `serve --host`.
    #[arg(long)]
    host: Option<String>,
    /// Passed to `serve --port`.
    #[arg(long)]
    port: Option<u16>,
    /// Passed to `serve --bind`.
    #[arg(long, conflicts_with_all = ["host", "port"])]
    bind: Option<SocketAddr>,
    /// Passed to `serve --settings`.
    #[arg(long)]
    settings: Option<PathBuf>,
    /// User a system service runs as (default: the user who ran sudo).
    #[arg(long, value_name = "USER", conflicts_with = "user")]
    run_as: Option<String>,
}

impl DaemonUnit {
    /// The `serve` arguments for the options that were given.
    fn serve_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        let mut push = |flag: &str, v: Option<String>| {
            if let Some(v) = v {
                args.extend([flag.to_string(), v]);
            }
        };
        push("--host", self.host.clone());
        push("--port", self.port.map(|p| p.to_string()));
        push("--bind", self.bind.map(|b| b.to_string()));
        push(
            "--settings",
            self.settings
                .as_ref()
                .map(|s| s.to_string_lossy().into_owned()),
        );
        args
    }
}

/// Run a `jspf-sync daemon` action.
fn daemon_command(action: DaemonAction) -> Result<()> {
    let target = |t: DaemonTarget| daemon::Target {
        name: t.name,
        user: t.user,
    };
    match action {
        DaemonAction::Install {
            target: t,
            unit,
            force,
        } => {
            let spec = daemon::spec_for_here(
                unit.dir.as_deref(),
                unit.serve_args(),
                t.user,
                unit.run_as.clone(),
            )?;
            daemon::install(&target(t), &spec, force)
        }
        DaemonAction::Print { target: t, unit } => {
            let spec = daemon::spec_for_here(
                unit.dir.as_deref(),
                unit.serve_args(),
                t.user,
                unit.run_as.clone(),
            )?;
            print!("{}", daemon::render_unit(&spec));
            Ok(())
        }
        DaemonAction::Uninstall { target: t } => daemon::uninstall(&target(t)),
        DaemonAction::Status { target: t } => daemon::status(&target(t)),
    }
}

#[derive(Subcommand)]
enum ReviewAction {
    /// List the parked downloads.
    List,
    /// Import one with the files' own tags (beets `-A`).
    Import { id: String },
    /// Try beets matching again (e.g. after editing the beets config).
    Retry { id: String },
    /// Delete the files and the item.
    Delete { id: String },
}

/// Run `jspf-sync login`.
fn login_command(action: LoginAction, file: &Path) -> Result<()> {
    use jspf_sync::auth;
    let mut config = local_settings::load(file)?;
    match action {
        LoginAction::Set { user } => {
            let ask = |q: &str| rpassword::prompt_password(q).context("reading the password");
            let password = ask("Password: ")?;
            anyhow::ensure!(password == ask("Again: ")?, "the passwords don't match");
            auth::set(&mut config, &user, &password)?;
            local_settings::save(file, &config)?;
            println!("Login is on for {}. Everyone signed in has to sign in again.", user.trim());
        }
        LoginAction::Disable => {
            auth::disable(&mut config);
            local_settings::save(file, &config)?;
            println!("Login is off.");
        }
        LoginAction::Status => match auth::login(&config)? {
            Some(l) => println!("Login is on for {}.", l.user),
            None => println!("Login is off."),
        },
    }
    Ok(())
}

/// Parse args and run either the picker server or a one-shot sync.
#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();
    let cli = Cli::parse();
    if let Some(Command::Daemon { action }) = cli.command {
        return daemon_command(action);
    }
    if let Some(Command::Login { action, settings }) = cli.command {
        return login_command(action, &settings);
    }
    if let Some(Command::Missing {
        filter,
        all,
        details,
        json,
    }) = cli.command
    {
        return show_missing(filter.as_deref(), all, details, json);
    }
    if let Some(Command::Beets { action }) = cli.command {
        return beets_command(action).await;
    }
    if let Some(Command::Review { action }) = cli.command {
        return review_command(action).await;
    }
    if let Some(Command::Incomplete {
        action,
        rescan,
        json,
    }) = cli.command
    {
        return incomplete_command(action, rescan, json).await;
    }
    if let Some(Command::Album { action }) = cli.command {
        return album_command(action).await;
    }
    if let Some(Command::Fetch {
        artist,
        title,
        album,
        whole_album,
    }) = cli.command
    {
        return fetch(artist, title, album, whole_album).await;
    }
    if let Some(Command::Serve {
        host,
        port,
        bind,
        settings,
        allowed_hosts,
    }) = cli.command
    {
        let bind = match bind {
            Some(addr) => addr,
            None => serve::resolve_bind(&host, port)?,
        };
        let navidrome = ServerConfig::navidrome_from_lookup(|k| std::env::var(k).ok());
        if navidrome.is_none() {
            println!("NAVIDROME_URL/USER/PASS aren't all set; the page will ask for them and save them to .env.");
        }
        let runner = Runner::new(Some(PathBuf::from(RUNS_FILE)), PathBuf::from(FILE_NAME))?;
        return serve::run(
            serve::App::new(navidrome, settings, Arc::new(runner), bind, &allowed_hosts),
            bind,
        )
        .await;
    }
    run_sync(cli).await
}

/// Environment (and .env) first, then what `serve` saved in jspf-sync.json.
fn settings_lookup() -> Result<impl Fn(&str) -> Option<String>> {
    let saved = local_settings::load(Path::new(local_settings::FILE_NAME))?;
    Ok(move |k: &str| {
        std::env::var(k)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| local_settings::env_fallback(&saved, k))
    })
}

/// The beets settings for the CLI; relative paths are relative to the
/// working directory, where jspf-sync.json lives.
fn cli_beets() -> Result<BeetsConfig> {
    Ok(BeetsConfig::from_lookup(settings_lookup()?, Path::new("")))
}

/// Run `jspf-sync beets import`: review the file, print every issue, then
/// copy it (or the fixed version with `--fix`) unless `--check` was given.
async fn import_beets_config(cfg: &BeetsConfig, path: &str, fix: bool, check: bool) -> Result<()> {
    use jspf_sync_core::beets_config::{review_existing, Level};
    let (yaml, file) = beets::read_existing_config(path)?;
    let mut review = review_existing(&yaml, file.parent());
    if !review
        .issues
        .iter()
        .any(|i| i.level == Level::Error && !i.fixable)
    {
        let candidate = review.fixed.clone().unwrap_or_else(|| yaml.clone());
        review
            .issues
            .extend(cfg.beets().check_candidate(&candidate).await);
    }
    if review.issues.is_empty() {
        println!("{}: looks good, nothing needs changing.", file.display());
    }
    for i in &review.issues {
        let tag = if i.level == Level::Error {
            "must change"
        } else {
            "recommended"
        };
        let fixed = if i.fixable { " [--fix does this]" } else { "" };
        println!("- {tag}: {}{fixed}", i.message);
    }
    let errors = review
        .issues
        .iter()
        .filter(|i| i.level == Level::Error)
        .count();
    let blocking = review
        .issues
        .iter()
        .filter(|i| i.level == Level::Error && !i.fixable)
        .count();
    if check {
        return Ok(());
    }
    if blocking > 0 {
        anyhow::bail!(
            "{} can't be used until the problems above are fixed in the file itself",
            file.display()
        );
    }
    let chosen = match (&review.fixed, fix) {
        (Some(fixed), true) => fixed.clone(),
        (_, false) if errors > 0 => anyhow::bail!(
            "rerun with --fix to apply the required changes, or fix the file and try again"
        ),
        _ => yaml,
    };
    match beets::save_config(&cfg.bin, &cfg.config, &chosen).await? {
        Ok(saved) => {
            println!("Copied into {}.", cfg.config.display());
            if let Some(b) = saved.backup {
                println!("The previous config is kept as {}.", b.display());
            }
            if let Some(w) = saved.warning {
                println!("{w}");
            }
            if review.fixed.is_some() && !fix {
                println!("Rerun with --fix to apply the recommended changes too.");
            }
            Ok(())
        }
        Err(msg) => anyhow::bail!("not copied: {msg}"),
    }
}

/// Run `jspf-sync beets <action>`.
async fn beets_command(action: BeetsAction) -> Result<()> {
    let cfg = cli_beets()?;
    if matches!(action, BeetsAction::Path) {
        println!("{}", cfg.config.display());
        return Ok(());
    }
    if let BeetsAction::Import { path, fix, check } = &action {
        return import_beets_config(&cfg, path, *fix, *check).await;
    }
    beets::ensure_config(&cfg.config)?;
    let b = cfg.beets();
    match action {
        BeetsAction::Path | BeetsAction::Import { .. } => {}
        BeetsAction::Show => {
            print!(
                "{}",
                std::fs::read_to_string(&cfg.config)
                    .with_context(|| format!("reading {}", cfg.config.display()))?
            );
        }
        BeetsAction::Check => {
            println!("{}", b.version().await?);
            b.validate().await?;
            println!("{} is valid.", cfg.config.display());
        }
        BeetsAction::Edit => {
            let editor = ["VISUAL", "EDITOR"]
                .iter()
                .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
                .unwrap_or_else(|| "vi".into());
            // Through sh so an editor with arguments (e.g. "code --wait") works.
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("{editor} \"$1\""))
                .arg("sh")
                .arg(&cfg.config)
                .status()
                .with_context(|| format!("starting {editor}"))?;
            if !status.success() {
                anyhow::bail!("{editor} exited with {status}; the config was not checked");
            }
            match b.validate().await {
                Ok(()) => println!("{} is valid.", cfg.config.display()),
                Err(e) if e.downcast_ref::<BeetMissing>().is_some() => {
                    let yaml = std::fs::read_to_string(&cfg.config)?;
                    jspf_sync_core::beets_config::validate_yaml(&yaml)
                        .with_context(|| format!("invalid {}", cfg.config.display()))?;
                    println!(
                        "{} passed jspf-sync's checks, but beets couldn't load it: {e:#}",
                        cfg.config.display()
                    );
                }
                Err(e) => return Err(e.context("fix it with `jspf-sync beets edit`")),
            }
        }
    }
    Ok(())
}

/// Run `jspf-sync review <action>`.
async fn review_command(action: ReviewAction) -> Result<()> {
    let cfg = cli_beets()?;
    let (id, as_is) = match action {
        ReviewAction::List => {
            let items = beets::list_review(&cfg.review_dir)?;
            if items.is_empty() {
                println!("Nothing waiting in {}.", cfg.review_dir.display());
            }
            for item in items {
                let album = item
                    .wanted
                    .album
                    .as_deref()
                    .map(|a| format!(" ({a})"))
                    .unwrap_or_default();
                println!(
                    "{}  {} - {}{}  [{:?}, {} file(s)]  {}",
                    item.id,
                    item.wanted.artist,
                    item.wanted.title,
                    album,
                    item.mode,
                    item.files.len(),
                    item.reason
                );
            }
            return Ok(());
        }
        ReviewAction::Delete { id } => {
            beets::delete_review(&cfg.review_dir, &id)?;
            println!("Deleted {id}.");
            return Ok(());
        }
        ReviewAction::Import { id } => (id, true),
        ReviewAction::Retry { id } => (id, false),
    };
    let item = beets::load_review(&cfg.review_dir, &id)?;
    let b = cfg.beets();
    let result = if as_is {
        b.import_as_is(&item.files, item.mode).await?
    } else {
        beets::retry_review(&b, &item).await?
    };
    match result {
        ImportResult::Imported => {
            beets::delete_review(&cfg.review_dir, &id)?;
            println!("Imported {} - {}.", item.wanted.artist, item.wanted.title);
            match Config::from_lookup(settings_lookup()?, false, Path::new("")) {
                Ok(c) => {
                    println!("Scanning Navidrome library...");
                    if let Err(e) = Navidrome::new(c.navidrome).scan_and_wait(Duration::from_secs(600)).await {
                        eprintln!("warning: Navidrome scan failed: {e:#}");
                    }
                }
                Err(_) => println!("NAVIDROME_* isn't set, so start a Navidrome scan yourself."),
            }
            Ok(())
        }
        ImportResult::Duplicate => anyhow::bail!("beets says it's already in the library; the files stayed in review (delete with `jspf-sync review delete {id}`)"),
        ImportResult::NoMatch => anyhow::bail!("beets still found no close match; try `jspf-sync review import {id}` to import as-is"),
        ImportResult::Failed(msg) => anyhow::bail!("beets import failed: {msg}"),
    }
}

/// Start a Navidrome scan when NAVIDROME_* is set, so new tracks show up.
async fn scan_navidrome() {
    match ServerConfig::navidrome_from_lookup(|k| std::env::var(k).ok()) {
        Some(nav) => {
            println!("Scanning Navidrome library...");
            if let Err(e) = Navidrome::new(nav)
                .scan_and_wait(Duration::from_secs(600))
                .await
            {
                eprintln!("warning: Navidrome scan failed: {e:#}");
            }
        }
        None => println!("NAVIDROME_* isn't set, so start a Navidrome scan yourself."),
    }
}

/// Slskd and beets settings for the download commands (Navidrome not needed).
fn cli_download() -> Result<jspf_sync::config::DownloadConfig> {
    jspf_sync::config::DownloadConfig::from_lookup(settings_lookup()?, Path::new(""))
}

/// Run `jspf-sync incomplete`: list the cached scan (or rescan), or fetch.
async fn incomplete_command(
    action: Option<IncompleteAction>,
    rescan: bool,
    json: bool,
) -> Result<()> {
    let path = incomplete::path_for(Path::new(FILE_NAME));
    if let Some(IncompleteAction::Scan { id }) = action {
        let cfg = cli_beets()?;
        let beets = cfg.beets();
        let name = beets
            .album_name(id)
            .await?
            .with_context(|| format!("beets has no album {id}"))?;
        let skip = libscan::protected(cli_download().ok().as_ref(), &cfg).await;
        incomplete::scan_one(&beets, &path, id, &name, skip.as_deref()).await?;
        return print_incomplete(&incomplete::load(&path)?, json);
    }
    if let Some(IncompleteAction::Fetch { ids, all, timeout }) = action {
        let ids = if all {
            let ignored = Ignored::load(&ignored::path_for(&path))?;
            incomplete::load(&path)?
                .albums
                .iter()
                .filter(|a| ignored.wanted(a).is_some())
                .map(|a| a.album_id)
                .collect()
        } else {
            ids
        };
        if ids.is_empty() {
            println!("Nothing to fetch; run `jspf-sync incomplete --rescan` first.");
            return Ok(());
        }
        incomplete::fetch(
            &cli_download()?,
            &path,
            &ids,
            Duration::from_secs(timeout * 60),
        )
        .await?;
        scan_navidrome().await;
        return print_incomplete(&incomplete::load(&path)?, false);
    }
    let cache = if rescan {
        let cfg = cli_beets()?;
        let skip = libscan::protected(cli_download().ok().as_ref(), &cfg).await;
        incomplete::scan(&cfg.beets(), &path, skip.as_deref()).await?
    } else {
        incomplete::load(&path)?
    };
    if cache.scanned_at.is_none() && !json {
        println!("The library hasn't been scanned yet; run `jspf-sync incomplete --rescan`.");
        return Ok(());
    }
    print_incomplete(&cache, json)
}

/// Print the incomplete albums, one block per album. Ignored songs are left
/// out; JSON has them, marked `ignored`.
fn print_incomplete(cache: &incomplete::Cache, json: bool) -> Result<()> {
    let ignored = Ignored::load(&ignored::path_for(Path::new(FILE_NAME)))?;
    if json {
        let mut v = serde_json::to_value(cache)?;
        for a in v["albums"].as_array_mut().into_iter().flatten() {
            let release = a["release_mbid"].as_str().unwrap_or_default().to_string();
            for t in a["missing"].as_array_mut().into_iter().flatten() {
                let rec = t["recording_mbid"].as_str().unwrap_or_default();
                t["ignored"] = ignored.song(&release, rec).into();
            }
        }
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    if let Some(at) = cache.scanned_at {
        println!("Last scan {}.", missing::ago(jspf_sync::runner::now(), at));
    }
    if cache.albums.is_empty() && cache.scanned_at.is_some() {
        println!("{}", incomplete::empty_reason(cache));
    }
    for a in cache.albums.iter().filter_map(|a| ignored.wanted(a)) {
        let year = a.year.map(|y| format!(" ({y})")).unwrap_or_default();
        println!(
            "{:>6}  {} - {}{}  [{} missing]",
            a.album_id,
            a.albumartist,
            a.album,
            year,
            a.missing.len()
        );
        for t in &a.missing {
            let note = t
                .note
                .as_deref()
                .map(|n| format!("  ({n})"))
                .unwrap_or_default();
            println!("          {}-{:02} {}{}", t.disc, t.track, t.title, note);
        }
    }
    Ok(())
}

/// Print one album job and its tracks.
fn print_job(job: &albumjobs::Job) {
    let (done, all) = job.progress();
    println!(
        "{}  {}  [{done}/{all} in library, {:?}]",
        job.id,
        job.label(),
        job.state
    );
    if let Some(e) = &job.error {
        println!("    error: {e}");
    }
    if job.state == albumjobs::JobState::ChooseEdition {
        for e in &job.editions {
            println!("    edition {}  {}", e.mbid, edition_text(e));
        }
        println!(
            "    pick one with `jspf-sync album edition {} <release id>`",
            job.id
        );
    }
    if let Some(r) = &job.release {
        for (t, s) in r.tracks.iter().zip(&job.tracks) {
            let detail = match s {
                albumfill::TrackState::Missing(why) => format!(": {why}"),
                albumfill::TrackState::NeedsReview(id) => format!(" (review id {id})"),
                _ => String::new(),
            };
            println!(
                "    {}-{:02} {}  {}{detail}",
                t.disc,
                t.position,
                t.title,
                s.tag()
            );
        }
    }
}

/// One line describing an edition: date, country, format, track count.
fn edition_text(e: &jspf_sync_core::musicbrainz::Edition) -> String {
    let parts: Vec<String> = [
        e.date.clone(),
        e.country.clone(),
        Some(e.format.clone()).filter(|f| !f.is_empty()),
        Some(format!("{} tracks", e.track_count)),
        e.status.clone(),
    ]
    .into_iter()
    .flatten()
    .collect();
    format!("{}  {}", e.title, parts.join(", "))
}

/// Ask in the terminal which edition a waiting job should use.
fn ask_edition(job: &albumjobs::Job) -> Result<String> {
    let options: Vec<String> = job.editions.iter().map(edition_text).collect();
    let default = jspf_sync_core::musicbrainz::pick_edition(&job.editions)
        .and_then(|p| job.editions.iter().position(|e| e.mbid == p.mbid))
        .unwrap_or(0);
    let i = prompt::ask_choice(
        &mut std::io::stdin().lock(),
        &mut std::io::stdout(),
        "Which edition of this album?",
        &options,
        default,
    )?;
    Ok(job.editions[i].mbid.clone())
}

/// Run `jspf-sync album ...`.
async fn album_command(action: AlbumAction) -> Result<()> {
    let path = albumjobs::path_for(Path::new(FILE_NAME));
    let http = jspf_sync::lbhttp::client();
    let beets = cli_beets()?.beets();
    let lk = albumjobs::Lookup {
        http: &http,
        mb_base: jspf_sync_core::musicbrainz::API_BASE,
        beets: &beets,
    };
    let (id, timeout) = match action {
        AlbumAction::List => {
            let store = albumjobs::load(&path)?;
            if store.jobs.is_empty() {
                println!("No album jobs.");
            }
            store.jobs.iter().for_each(print_job);
            return Ok(());
        }
        AlbumAction::Done { id } => {
            let job = albumjobs::complete(&path, &id)?;
            println!("Removed album job {} ({}).", job.id, job.label());
            return Ok(());
        }
        AlbumAction::Add {
            url,
            release,
            timeout,
        } => {
            let mode = albumjobs::EditionMode::from_setting(
                settings_lookup()?("ALBUM_EDITION").as_deref(),
            );
            let mut job = albumjobs::create(
                &lk,
                &path,
                &url,
                albumjobs::RecordingScope::Album,
                mode,
                release.as_deref(),
            )
            .await?;
            if job.state == albumjobs::JobState::ChooseEdition {
                if !std::io::stdin().is_terminal() {
                    print_job(&job);
                    return Ok(());
                }
                let r = ask_edition(&job)?;
                job = albumjobs::choose_edition(&lk, &path, &job.id, &r).await?;
            }
            (job.id, timeout)
        }
        AlbumAction::Edition {
            id,
            release,
            timeout,
        } => {
            let job = albumjobs::get(&path, &id)?;
            let r = match release {
                Some(r) => r,
                None => ask_edition(&job)?,
            };
            albumjobs::choose_edition(&lk, &path, &id, &r).await?;
            (id, timeout)
        }
        AlbumAction::Retry { id, timeout } => (id, timeout),
    };
    let job = albumjobs::run(
        &cli_download()?,
        &path,
        &id,
        Duration::from_secs(timeout * 60),
        &[],
    )
    .await?;
    scan_navidrome().await;
    print_job(&job);
    let (done, all) = job.progress();
    if done == all {
        println!(
            "Every track is in the library. Mark it complete with `jspf-sync album done {}`.",
            job.id
        );
    }
    Ok(())
}

/// Run the `fetch` dev subcommand: download one track (or its album folder)
/// through slskd and print what was picked and where it landed.
async fn fetch(
    artist: String,
    title: String,
    album: Option<String>,
    whole_album: bool,
) -> Result<()> {
    let env = |k: &str| {
        std::env::var(k)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .with_context(|| format!("{k} is not set; add it to the environment or .env"))
    };
    let client = Slskd::new(&env("SLSKD_URL")?, &env("SLSKD_API_KEY")?)?;
    client.check().await?;
    let downloads_dir = match std::env::var("SLSKD_DOWNLOADS_DIR")
        .ok()
        .filter(|v| !v.trim().is_empty())
    {
        Some(d) => PathBuf::from(d),
        None => jspf_sync::slskd::default_downloads_dir(&client).await?,
    };
    let opts = FetchOpts::new(downloads_dir);
    let wanted = jspf::WantedTrack {
        title,
        artist,
        album,
        duration_secs: None,
        mbid: None,
    };
    let result = if whole_album {
        download::fetch_album(&client, &wanted, &opts).await
    } else {
        download::fetch_track(&client, &wanted, &opts).await
    };
    match result {
        FetchResult::Downloaded {
            local_paths,
            username,
            remote_files,
        } => {
            println!("Downloaded from {username}:");
            for (remote, local) in remote_files.iter().zip(&local_paths) {
                println!("  {remote}\n    -> {}", local.display());
            }
            Ok(())
        }
        FetchResult::NoResults => anyhow::bail!("no usable search results"),
        FetchResult::Failed(reason) => anyhow::bail!("download failed: {reason}"),
    }
}

/// Print the missing-tracks report saved by earlier syncs.
fn show_missing(filter: Option<&str>, all: bool, details: bool, json: bool) -> Result<()> {
    let store = missing::Store::load(Path::new(missing::FILE_NAME))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&store)?);
        return Ok(());
    }
    let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    print!(
        "{}",
        missing::render(
            &store,
            missing::View {
                filter,
                all,
                details,
                color,
                now
            }
        )
    );
    Ok(())
}

/// For two-way sync, swap the JSPF file for the ListenBrainz playlist as it is
/// now. The file is a snapshot: after edits are written back to ListenBrainz,
/// an old file would make those edits look like source-side removals.
async fn live_playlist(cfg: &Config, file_playlist: jspf::Playlist) -> Result<jspf::Playlist> {
    let identifier = file_playlist.identifier.clone();
    let mbid = identifier
        .as_deref()
        .and_then(listenbrainz::playlist_mbid)
        .context("two-way sync needs a ListenBrainz playlist")?;
    let token = cfg
        .listenbrainz_token
        .as_deref()
        .context("two-way sync needs LISTENBRAINZ_TOKEN")?;
    let text = ListenBrainz::new(listenbrainz::API_BASE, token)
        .fetch_playlist(&mbid)
        .await?;
    let mut live = jspf::parse(&text).context("parsing the ListenBrainz playlist")?;
    live.identifier = identifier;
    println!(
        "Two-way: syncing against the current ListenBrainz playlist ({} tracks), not the file.",
        live.tracks.len()
    );
    Ok(live)
}

/// Sync one JSPF file or URL and print the report. Exits 2 if tracks are
/// still missing.
async fn run_sync(cli: Cli) -> Result<()> {
    let arg = cli.file.context("missing playlist file or URL")?;
    let cfg = Config::from_lookup(settings_lookup()?, !cli.dry_run, Path::new(""))?;
    let playlist = source::load(&arg, cfg.listenbrainz_token.as_deref()).await?;

    let stem = (!source::is_url(&arg))
        .then(|| {
            Path::new(&arg)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
        })
        .flatten();
    let name = cli
        .name
        .or_else(|| playlist.title.clone())
        .or(stem)
        .unwrap_or_else(|| "Imported playlist".into());

    let nav = Navidrome::new(cfg.navidrome.clone());
    nav.ping().await?;
    // Smart playlists can't be written, so they're never offered or matched.
    let existing: Vec<_> = nav
        .playlists()
        .await?
        .into_iter()
        .filter(|p| !p.readonly)
        .collect();
    let blocked = sync::two_way_blocked(&cfg, &playlist);
    let flags = Flags {
        mode: cli.mode,
        playlist_id: cli.playlist_id,
        new: cli.new,
    };
    let ctx = prompt::Context {
        target_name: &name,
        existing: &existing,
        flags: &flags,
        two_way_blocked: blocked.as_deref(),
        interactive: !cli.dry_run && std::io::stdin().is_terminal(),
    };
    let decision = prompt::decide(&ctx, &mut std::io::stdin().lock(), &mut std::io::stdout())?;
    println!("{}", decision.describe());
    let playlist = if decision.mode == SyncMode::TwoWay {
        live_playlist(&cfg, playlist).await?
    } else {
        playlist
    };

    let opts = sync::Options {
        decision,
        state_path: PathBuf::from(FILE_NAME),
        lb_base: listenbrainz::API_BASE.into(),
        dry_run: cli.dry_run,
        download_timeout: Duration::from_secs(cli.timeout * 60),
        scan_timeout: Duration::from_secs(cli.scan_timeout * 60),
        album: cli.album,
        only: None,
        retry: Default::default(),
        interactive: !cli.dry_run && std::io::stdin().is_terminal(),
    };
    let report = sync::run(&cfg, &playlist, &opts).await?;
    print!("{}", report.render());
    if !cli.dry_run {
        let source = if source::is_url(&arg) {
            listenbrainz::to_api_url(&arg)
        } else {
            std::fs::canonicalize(&arg).map_or(arg.clone(), |p| p.display().to_string())
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let entry = missing::from_report(&report, &name, now);
        match missing::Store::record(Path::new(missing::FILE_NAME), &source, entry) {
            Ok(()) if !report.complete() => {
                println!("Run `jspf-sync missing` to see what's still missing across playlists.")
            }
            Ok(()) => {}
            Err(e) => eprintln!("warning: could not save the missing-tracks report: {e:#}"),
        }
    }
    if !report.complete() {
        std::process::exit(2);
    }
    Ok(())
}
