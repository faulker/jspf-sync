//! Runs a local `beet` (beets) to tag, rename and move downloaded files into
//! the music library, and manages the review folder for files beets could not
//! match.
//!
//! Beets log format relied on, taken from beets' importer source
//! (`beets/importer/session.py`, `log_choice` / `tag_log`) and the `-l` option
//! in https://beets.readthedocs.io/en/stable/reference/cli.html#import: one
//! line per task, `"<verb> <paths>"`, where several paths are joined by `"; "`.
//! Verbs are `skip` (no match under `quiet_fallback: skip`), `asis`,
//! `duplicate-skip` (already in the library), `duplicate-keep` and
//! `duplicate-replace` (imported), plus an `import started ...` header that is
//! ignored. Only lines naming one of our target paths count. `skip` gives
//! `NoMatch`; `duplicate-skip` gives `Duplicate` and leaves the source files
//! in place, so the caller decides what to do with them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use jspf_sync_core::beets_config::{self, Transfer};
use jspf_sync_core::jspf::WantedTrack;
use rand::distributions::{Alphanumeric, DistString};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

/// Held around every beets import (sync and review routes alike), since
/// beets' library database doesn't like concurrent writers.
pub static IMPORT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Handle on a `beet` binary plus the config file jspf-sync owns.
#[derive(Debug, Clone)]
pub struct Beets {
    bin: PathBuf,
    config_path: PathBuf,
    timeout: Duration,
}

/// Whether to import files one by one or as a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImportMode {
    Singleton,
    Album,
}

/// Outcome of one beets import run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportResult {
    Imported,
    NoMatch,
    /// Beets skipped it because the library already has it. Source files stay put.
    Duplicate,
    Failed(String),
}

/// A song already in the beets library, as `beet ls` reports it. Its tags
/// are what Navidrome indexed, so they find the song there when the
/// playlist's own names don't.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryItem {
    pub artist: String,
    pub title: String,
    pub album: Option<String>,
    pub mb_trackid: Option<String>,
    /// Seconds.
    pub length_secs: Option<u32>,
    /// beets' item id, for `beet remove`.
    pub id: Option<u64>,
    /// Where beets' database says the file is.
    pub path: Option<PathBuf>,
}

impl LibraryItem {
    /// The item as a wanted track, for searching Navidrome by its tags.
    pub fn as_wanted(&self) -> WantedTrack {
        WantedTrack {
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            duration_secs: self.length_secs,
            mbid: self.mb_trackid.clone(),
        }
    }

    /// Whether beets' database points at a file that is gone from disk, so
    /// the entry is stale. A relative or missing path can't be checked and
    /// counts as present.
    pub fn file_missing(&self) -> bool {
        self.path
            .as_deref()
            .is_some_and(|p| p.is_absolute() && !p.exists())
    }
}

/// The beets query for items by `artist`. A plain `artist:x` is a case-blind
/// substring match, so "guns n' roses" misses "Guns N’ Roses" and the track
/// gets downloaded again. When the name has a dash or quote, this builds a
/// case-blind regex (`artist::(?i)...`) where each one also matches its
/// look-alikes. `artist` is expected already folded, as from
/// [`crate::matcher::primary_artist_raw`].
pub fn artist_query(artist: &str) -> String {
    if !artist.contains(['-', '\'', '"']) {
        return format!("artist:{artist}");
    }
    let mut re = String::from("artist::(?i)");
    for c in artist.chars() {
        match c {
            '-' => re.push_str("[-\u{2010}-\u{2015}\u{2212}\u{FE58}\u{FE63}\u{FF0D}]"),
            '\'' => re.push_str("['\u{2018}-\u{201B}\u{2032}\u{FF07}]"),
            '"' => re.push_str("[\"\u{201C}-\u{201F}\u{2033}\u{FF02}]"),
            '\\' | '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' => {
                re.push('\\');
                re.push(c);
            }
            _ => re.push(c),
        }
    }
    re
}

/// `beet ls` format: tab-separated fields read back by [`parse_ls`].
const LS_FORMAT: &str = "$artist\t$title\t$album\t$mb_trackid\t$length\t$id\t$path";

/// Parse `beet ls -f LS_FORMAT` output. Rows without an artist and title are
/// dropped; a length beets prints as `3:21`, `1:02:03` or `201.5` is read.
pub fn parse_ls(stdout: &str) -> Vec<LibraryItem> {
    let opt = |s: &str| Some(s.trim().to_string()).filter(|s| !s.is_empty());
    stdout
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split('\t').collect();
            let (artist, title) = (opt(f.first()?)?, opt(f.get(1)?)?);
            Some(LibraryItem {
                artist,
                title,
                album: f.get(2).and_then(|a| opt(a)),
                mb_trackid: f.get(3).and_then(|m| opt(m)),
                length_secs: f.get(4).and_then(|l| parse_length(l)),
                id: f.get(5).and_then(|i| i.trim().parse().ok()),
                path: f.get(6).and_then(|p| opt(p)).map(PathBuf::from),
            })
        })
        .collect()
}

/// Read `3:21`, `1:02:03` or `201.5` as whole seconds.
pub(crate) fn parse_length(s: &str) -> Option<u32> {
    let s = s.trim();
    if s.contains(':') {
        s.split(':')
            .try_fold(0u32, |acc, part| Some(acc * 60 + part.parse::<u32>().ok()?))
    } else {
        s.parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| v.round() as u32)
    }
}

/// `beet missing -f` format: tab-separated fields read back by [`parse_missing`].
const MISSING_FORMAT: &str = "$album_id\t$mb_albumid\t$mb_releasegroupid\t$albumartist\t$album\t$year\t$disc\t$track\t$mb_trackid\t$artist\t$title\t$length";

/// One track the `missing` plugin says an album in the library lacks,
/// with its MusicBrainz identity from the album's release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingRow {
    /// beets' album id.
    pub album_id: u64,
    pub release_mbid: String,
    pub release_group_mbid: Option<String>,
    pub albumartist: String,
    pub album: String,
    pub year: Option<u32>,
    pub disc: u32,
    pub track: u32,
    pub recording_mbid: String,
    pub artist: String,
    pub title: String,
    /// Seconds.
    pub length_secs: Option<u32>,
}

/// Parse `beet missing -f MISSING_FORMAT` output. Rows without an album id,
/// release id, recording id or title are dropped; a `0` year means unknown.
pub fn parse_missing(stdout: &str) -> Vec<MissingRow> {
    let opt = |s: &str| Some(s.trim().to_string()).filter(|s| !s.is_empty());
    stdout
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() < 12 {
                return None;
            }
            let num = |s: &str| s.trim().parse::<u32>().ok();
            Some(MissingRow {
                album_id: f[0].trim().parse().ok()?,
                release_mbid: opt(f[1])?,
                release_group_mbid: opt(f[2]),
                albumartist: opt(f[3]).unwrap_or_default(),
                album: opt(f[4]).unwrap_or_default(),
                year: num(f[5]).filter(|y| *y > 0),
                disc: num(f[6]).unwrap_or(1),
                track: num(f[7]).unwrap_or(0),
                recording_mbid: opt(f[8])?,
                artist: opt(f[9]).unwrap_or_default(),
                title: opt(f[10])?,
                length_secs: parse_length(f[11]),
            })
        })
        .collect()
}

/// One album in the beets library, for the Albums tab's list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryAlbum {
    pub album_id: u64,
    pub albumartist: String,
    pub album: String,
    pub year: Option<u32>,
    /// Absent when the album was imported without a MusicBrainz match.
    pub release_mbid: Option<String>,
    /// How many tracks beets has for it.
    pub tracks: usize,
}

/// `beet ls -a` format read back by [`parse_albums`].
const ALBUM_FORMAT: &str = "$id\t$mb_albumid\t$year\t$albumartist\t$album";

/// Parse `beet ls -a -f ALBUM_FORMAT` rows; `item_albums` holds the album id
/// of every item, to count each album's tracks.
pub fn parse_albums(rows: &[String], item_albums: &[String]) -> Vec<LibraryAlbum> {
    let mut counts = std::collections::HashMap::<u64, usize>::new();
    for id in item_albums.iter().filter_map(|l| l.parse().ok()) {
        *counts.entry(id).or_default() += 1;
    }
    rows.iter()
        .filter_map(|line| {
            let f: Vec<&str> = line.split('\t').collect();
            let album_id = f.first()?.trim().parse().ok()?;
            let text = |i: usize| f.get(i).map_or("", |s| s.trim()).to_string();
            Some(LibraryAlbum {
                album_id,
                release_mbid: Some(text(1)).filter(|m| !m.is_empty()),
                year: text(2).parse().ok().filter(|y| *y > 0),
                albumartist: text(3),
                album: text(4),
                tracks: counts.get(&album_id).copied().unwrap_or(0),
            })
        })
        .collect()
}

/// One unmatched download parked in the review folder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewItem {
    pub id: String,
    pub created_at: u64,
    pub wanted: WantedTrack,
    pub mode: ImportMode,
    pub mbid: Option<String>,
    pub files: Vec<PathBuf>,
    pub reason: String,
    /// Playlist the track was fetched for, when it came from one. Items
    /// parked before this was recorded have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playlist: Option<String>,
    /// "Album artist - Album" when an album fill (an incomplete album or an
    /// album job) fetched it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
}

/// What a download was fetched for, recorded on its review item.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReviewFor<'a> {
    /// Playlist name, for playlist syncs.
    pub playlist: Option<&'a str>,
    /// "Album artist - Album", for album fills.
    pub album: Option<&'a str>,
}

/// Error for a `beet` binary that isn't installed (or not where `BEET_BIN`
/// points). Callers can `downcast_ref` to tell it apart from beets failing.
#[derive(Debug)]
pub struct BeetMissing(pub PathBuf);

impl std::fmt::Display for BeetMissing {
    /// Explain how to install beets or point at it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "beets binary `{}` not found. Install beets (`pipx install beets`) or set BEET_BIN to the beet path",
            self.0.display()
        )
    }
}

impl std::error::Error for BeetMissing {}

/// Replace the beets config at `config` with `yaml` after checking it: our
/// rules, then `beet config` on a temp copy when `bin` is installed. The old
/// file is kept as `<name>.yaml.bak` when the text changes. The outer error is
/// an I/O failure; the inner `Err` is a message about the YAML for the user
/// to fix (nothing was written).
pub async fn save_config(
    bin: &Path,
    config: &Path,
    yaml: &str,
) -> Result<std::result::Result<Saved, String>> {
    if let Err(e) = beets_config::validate_yaml(yaml) {
        return Ok(Err(format!("{e:#}")));
    }
    let tmp = config.with_extension("yaml.tmp");
    std::fs::write(&tmp, yaml).with_context(|| format!("writing {}", tmp.display()))?;
    let mut warning = None;
    if let Err(e) = Beets::with_bin(bin, &tmp).validate().await {
        if e.downcast_ref::<BeetMissing>().is_some() {
            warning = Some(format!("Saved, but beets couldn't check it: {e:#}"));
        } else {
            let _ = std::fs::remove_file(&tmp);
            return Ok(Err(format!("{e:#}")));
        }
    }
    let backup = config.with_extension("yaml.bak");
    let backed_up = std::fs::read_to_string(config).is_ok_and(|old| old != yaml);
    if backed_up {
        std::fs::copy(config, &backup)
            .with_context(|| format!("backing up to {}", backup.display()))?;
    }
    std::fs::rename(&tmp, config).with_context(|| format!("replacing {}", config.display()))?;
    Ok(Ok(Saved {
        warning,
        backup: backed_up.then_some(backup),
    }))
}

/// What `save_config` did besides writing the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    /// Set when beets isn't installed, so only our own checks ran.
    pub warning: Option<String>,
    /// Where the previous file was copied, when there was one that differed.
    pub backup: Option<PathBuf>,
}

/// Largest config file accepted, to keep a wrong path from reading a huge file.
const MAX_IMPORT_BYTES: u64 = 1024 * 1024;

/// Read an existing beets config from `path` (`~/` expanded): it must be a
/// `.yaml`/`.yml` file under `MAX_IMPORT_BYTES`. Returns the text and the
/// resolved file path.
pub fn read_existing_config(path: &str) -> Result<(String, PathBuf)> {
    let file = match path.strip_prefix("~/") {
        Some(rest) => {
            PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(rest)
        }
        None => PathBuf::from(path),
    };
    if !file.is_absolute() {
        bail!("use a full path, e.g. ~/.config/beets/config.yaml");
    }
    let ext = file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    if !matches!(ext, "yaml" | "yml") {
        bail!("{} isn't a .yaml or .yml file", file.display());
    }
    let meta =
        std::fs::metadata(&file).with_context(|| format!("can't read {}", file.display()))?;
    if !meta.is_file() || meta.len() > MAX_IMPORT_BYTES {
        bail!(
            "{} isn't a beets config file (not a file, or larger than 1 MB)",
            file.display()
        );
    }
    let yaml =
        std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
    Ok((yaml, file))
}

/// Write the default beets config at `path` unless a file is already there.
pub fn ensure_config(path: &Path) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(path, beets_config::DEFAULT_CONFIG)
        .with_context(|| format!("writing {}", path.display()))
}

impl Beets {
    /// Use `$BEET_BIN` (default `beet`) with the given config file.
    pub fn new(config_path: impl Into<PathBuf>) -> Self {
        let bin = std::env::var_os("BEET_BIN")
            .filter(|b| !b.is_empty())
            .map(PathBuf::from);
        Self::with_bin(bin.unwrap_or_else(|| PathBuf::from("beet")), config_path)
    }

    /// Use an explicit binary path.
    pub fn with_bin(bin: impl Into<PathBuf>, config_path: impl Into<PathBuf>) -> Self {
        Self {
            bin: bin.into(),
            config_path: config_path.into(),
            timeout: Duration::from_secs(600),
        }
    }

    /// Override the per-import timeout (default 10 minutes).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Folder holding the config file, made absolute. Passed to beets as
    /// `BEETSDIR` so relative paths in the config (and beets' own state files)
    /// live next to the config instead of in `~/.config/beets`.
    fn beets_dir(&self) -> Result<PathBuf> {
        let parent = self
            .config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::path::absolute(parent).with_context(|| format!("resolving {}", parent.display()))
    }

    /// Run the binary with `args`, returning the finished output.
    async fn run(&self, args: &[std::ffi::OsString]) -> Result<std::process::Output> {
        let child = Command::new(&self.bin)
            .args(args)
            .env("BEETSDIR", self.beets_dir()?)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    anyhow::Error::new(BeetMissing(self.bin.clone()))
                } else {
                    anyhow!("starting `{}`: {e}", self.bin.display())
                }
            })?;
        match tokio::time::timeout(self.timeout, child.wait_with_output()).await {
            Ok(out) => out.with_context(|| format!("running `{}`", self.bin.display())),
            Err(_) => bail!("beet timed out after {}s", self.timeout.as_secs()),
        }
    }

    /// Create the folder that holds beets' library database. beets otherwise
    /// asks "Create it (Y/n)?" on stdin, which fails because we run it with no
    /// terminal. `~/` is expanded and relative paths sit next to the config file.
    fn ensure_library_dir(&self, yaml: &str) -> Result<()> {
        let library = beets_config::read_form(yaml)?.library;
        if library.is_empty() || library == ":memory:" {
            return Ok(());
        }
        let path = match library.strip_prefix("~/") {
            Some(rest) => {
                PathBuf::from(std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?)
                    .join(rest)
            }
            None => self.beets_dir()?.join(&library),
        };
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("creating the beets library folder {}", parent.display())
            })?;
        }
        Ok(())
    }

    /// First line of `beet version`, e.g. `beets version 2.11.0`.
    pub async fn version(&self) -> Result<String> {
        let out = self.run(&["version".into()]).await?;
        if !out.status.success() {
            bail!("`beet version` failed: {}", tail(&out.stderr));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines()
            .next()
            .map(str::to_string)
            .ok_or_else(|| anyhow!("`beet version` printed nothing"))
    }

    /// Check the config file against our rules, then have beets load it.
    pub async fn validate(&self) -> Result<()> {
        let yaml = std::fs::read_to_string(&self.config_path)
            .with_context(|| format!("reading beets config {}", self.config_path.display()))?;
        beets_config::validate_yaml(&yaml)
            .with_context(|| format!("invalid {}", self.config_path.display()))?;
        self.ensure_library_dir(&yaml)?;
        let out = self
            .run(&[
                "-c".into(),
                self.config_path.clone().into(),
                "config".into(),
            ])
            .await?;
        if !out.status.success() {
            bail!(
                "beets rejected {}: {}",
                self.config_path.display(),
                tail(&out.stderr)
            );
        }
        Ok(())
    }

    /// Have beets load a candidate config before it's copied in, without
    /// touching any library: the YAML goes to a temp file next to our config
    /// (so relative paths resolve where the copy will live) and `-l` points
    /// beets at a throwaway database. Problems come back as issues: beets
    /// rejecting the file is an error, plugins that didn't load are warnings,
    /// and a missing beet binary is a warning that the check was skipped.
    pub async fn check_candidate(&self, yaml: &str) -> Vec<beets_config::Issue> {
        use beets_config::{Issue, Level};
        let suffix = Alphanumeric.sample_string(&mut rand::thread_rng(), 8);
        let tmp = self
            .config_path
            .with_extension(format!("check-{suffix}.yaml"));
        let scratch =
            std::env::temp_dir().join(format!("jspf-beets-check-{}-{suffix}", std::process::id()));
        let run = async {
            std::fs::create_dir_all(&scratch)
                .with_context(|| format!("creating {}", scratch.display()))?;
            std::fs::write(&tmp, yaml).with_context(|| format!("writing {}", tmp.display()))?;
            let probe = Beets {
                bin: self.bin.clone(),
                config_path: tmp.clone(),
                timeout: self.timeout,
            };
            let lib: std::ffi::OsString = scratch.join("check.db").into();
            let args = |cmd: &str| -> Vec<std::ffi::OsString> {
                vec![
                    "-c".into(),
                    tmp.clone().into(),
                    "-l".into(),
                    lib.clone(),
                    cmd.into(),
                ]
            };
            let config = probe.run(&args("config")).await?;
            let version = probe.run(&args("version")).await?;
            anyhow::Ok((config, version))
        };
        let result = run.await;
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_dir_all(&scratch);

        let (config, version) = match result {
            Ok(r) => r,
            Err(e) if e.downcast_ref::<BeetMissing>().is_some() => {
                return vec![Issue::new(
                    Level::Warning,
                    false,
                    format!("Couldn't check the file with beets: {e:#}"),
                )];
            }
            Err(e) => {
                return vec![Issue::new(
                    Level::Error,
                    false,
                    format!("Running beets failed: {e:#}"),
                )]
            }
        };
        if !config.status.success() {
            return vec![Issue::new(
                Level::Error,
                false,
                format!("beets rejected the file: {}", tail(&config.stderr)),
            )];
        }
        let loaded: Vec<String> = String::from_utf8_lossy(&version.stdout)
            .lines()
            .find_map(|l| l.strip_prefix("plugins:"))
            .map(|l| {
                l.split(',')
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let wanted = beets_config::read_form(yaml)
            .map(|f| f.plugins)
            .unwrap_or_default();
        wanted
            .into_iter()
            .filter(|p| !loaded.contains(p))
            .map(|p| Issue::new(Level::Warning, false, format!(
                "The {p} plugin didn't load. Install it for the beets jspf-sync runs (e.g. pipx inject beets <package>) or remove it from plugins.")))
            .collect()
    }

    /// Look for `want` in the beets library: by MusicBrainz recording id
    /// first, then among the primary artist's songs, scored with the same
    /// matcher Navidrome results go through.
    pub async fn lookup(&self, want: &WantedTrack) -> Result<Option<LibraryItem>> {
        self.lookup_in(want, None).await
    }

    /// [`Self::lookup`] among singletons only: the copy album mode replaces.
    pub async fn singleton(&self, want: &WantedTrack) -> Result<Option<LibraryItem>> {
        self.lookup_in(want, Some("singleton:true")).await
    }

    /// [`Self::lookup`] among album tracks only: `Some` once `want` is in
    /// the library as part of an album.
    pub async fn album_copy(&self, want: &WantedTrack) -> Result<Option<LibraryItem>> {
        self.lookup_in(want, Some("singleton:false")).await
    }

    /// Delete one item from the library and from disk (`beet remove -d -f`).
    pub async fn remove_item(&self, id: u64) -> Result<()> {
        let args: Vec<std::ffi::OsString> = remove_args(&self.config_path, id);
        let out = self.run(&args).await?;
        if !out.status.success() {
            bail!("`beet remove id:{id}` failed: {}", tail(&out.stderr));
        }
        Ok(())
    }

    /// Bring one item's database entry in line with its file (`beet update
    /// id:N`). An item whose file is gone is dropped from the library.
    pub async fn update_item(&self, id: u64) -> Result<()> {
        let args: Vec<std::ffi::OsString> = vec![
            "-c".into(),
            self.config_path.clone().into(),
            "update".into(),
            format!("id:{id}").into(),
        ];
        let out = self.run(&args).await?;
        if !out.status.success() {
            bail!("`beet update id:{id}` failed: {}", tail(&out.stderr));
        }
        Ok(())
    }

    /// [`Self::update_item`] for every song of an album.
    pub async fn update_album(&self, album: u64) -> Result<()> {
        let args: Vec<std::ffi::OsString> = vec![
            "-c".into(),
            self.config_path.clone().into(),
            "update".into(),
            format!("album_id:{album}").into(),
        ];
        self.run_ok(&args, &format!("beet update album_id:{album}"))
            .await
    }

    /// `beet update` without moving files, for an album or everything: reads
    /// changed files and forgets songs whose files are gone.
    pub async fn update_files(&self, album: Option<u64>) -> Result<()> {
        let mut args: Vec<std::ffi::OsString> = vec![
            "-c".into(),
            self.config_path.clone().into(),
            "update".into(),
            "-M".into(),
        ];
        args.extend(album.map(|a| format!("album_id:{a}").into()));
        self.run_ok(&args, "beet update").await
    }

    /// The config as beets settings.
    fn form(&self) -> Result<beets_config::BeetsForm> {
        let yaml = std::fs::read_to_string(&self.config_path)
            .with_context(|| format!("reading beets config {}", self.config_path.display()))?;
        beets_config::read_form(&yaml)
    }

    /// The music folder, if the config sets one.
    pub fn music_dir(&self) -> Result<Option<PathBuf>> {
        let dir = self.form()?.directory;
        Ok(match dir.strip_prefix("~/") {
            _ if dir.trim().is_empty() => None,
            Some(rest) => Some(
                PathBuf::from(std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?)
                    .join(rest),
            ),
            None => Some(self.beets_dir()?.join(dir)),
        })
    }

    /// How imports bring files in.
    pub fn transfer(&self) -> Result<Transfer> {
        Ok(self.form()?.transfer)
    }

    /// Import a folder with the user's settings, except that duplicates are
    /// skipped ([`beets_config::scan_config`]). Returns how many items beets
    /// skipped.
    pub async fn import_folder(&self, dir: &Path) -> Result<usize> {
        let (temp, pinned) = self.temp_config(beets_config::scan_config)?;
        let log = temp.with_extension("log");
        let args: Vec<std::ffi::OsString> = vec![
            "-c".into(),
            temp.clone().into(),
            "import".into(),
            "-q".into(),
            "-l".into(),
            log.clone().into(),
            dir.into(),
        ];
        let out = pinned.run_ok(&args, "beet import").await;
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(&log);
        let _ = std::fs::remove_file(&temp);
        out?;
        Ok(logged_verbs(&text, &[dir.to_path_buf()])
            .iter()
            .filter(|v| v.contains("skip"))
            .count())
    }

    /// Write beets' tags for one item into its file (`beet write -f`).
    pub async fn write_item(&self, id: u64) -> Result<()> {
        let args: Vec<std::ffi::OsString> = vec![
            "-c".into(),
            self.config_path.clone().into(),
            "write".into(),
            "-f".into(),
            format!("id:{id}").into(),
        ];
        self.run_ok(&args, &format!("beet write id:{id}")).await
    }

    /// [`Self::lookup`], with an extra query term (`scope`) on every query.
    async fn lookup_in(
        &self,
        want: &WantedTrack,
        scope: Option<&str>,
    ) -> Result<Option<LibraryItem>> {
        let mut queries = Vec::new();
        if let Some(m) = want
            .mbid
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            queries.push(format!("mb_trackid:{m}"));
        }
        let artist = crate::matcher::primary_artist_raw(&want.artist);
        if !artist.is_empty() {
            queries.push(artist_query(&artist));
        }
        for q in queries {
            let items = self.ls(scope, &q).await?;
            let songs: Vec<crate::navidrome::Song> = items
                .iter()
                .enumerate()
                .map(|(i, it)| crate::navidrome::Song {
                    id: i.to_string(),
                    title: it.title.clone(),
                    artist: Some(it.artist.clone()),
                    album: it.album.clone(),
                    duration: it.length_secs,
                    music_brainz_id: it.mb_trackid.clone(),
                    ..Default::default()
                })
                .collect();
            if let Some(s) = crate::matcher::best_match(want, &songs) {
                let i: usize = s.id.parse().expect("ids are indices");
                return Ok(Some(items[i].clone()));
            }
        }
        Ok(None)
    }

    /// Run `beet ls` with one query (after an optional `scope` term) and parse the rows.
    async fn ls(&self, scope: Option<&str>, query: &str) -> Result<Vec<LibraryItem>> {
        let yaml = std::fs::read_to_string(&self.config_path)
            .with_context(|| format!("reading beets config {}", self.config_path.display()))?;
        self.ensure_library_dir(&yaml)?;
        let mut args: Vec<std::ffi::OsString> = vec![
            "-c".into(),
            self.config_path.clone().into(),
            "ls".into(),
            "-f".into(),
            LS_FORMAT.into(),
        ];
        args.extend(scope.map(Into::into));
        args.push(query.into());
        let out = self.run(&args).await?;
        if !out.status.success() {
            bail!("`beet ls {query}` failed: {}", tail(&out.stderr));
        }
        Ok(parse_ls(&String::from_utf8_lossy(&out.stdout)))
    }

    /// Ask beets' `missing` plugin which tracks albums lack, compared with
    /// their MusicBrainz release (only albums with a release id; the plugin
    /// only asks MusicBrainz about albums whose track count looks short).
    /// `query` narrows it, e.g. `mb_albumid:<id>`. Runs with only the
    /// `musicbrainz` and `missing` plugins loaded.
    pub async fn missing_tracks(&self, query: Option<&str>) -> Result<Vec<MissingRow>> {
        let yaml = std::fs::read_to_string(&self.config_path)
            .with_context(|| format!("reading beets config {}", self.config_path.display()))?;
        self.ensure_library_dir(&yaml)?;
        let mut args: Vec<std::ffi::OsString> = vec![
            "-c".into(),
            self.config_path.clone().into(),
            "-p".into(),
            "musicbrainz,missing".into(),
            "missing".into(),
            "-f".into(),
            MISSING_FORMAT.into(),
            "mb_albumid::.+".into(),
        ];
        args.extend(query.map(Into::into));
        let out = self.run(&args).await?;
        if !out.status.success() {
            bail!("`beet missing` failed: {}", tail(&out.stderr));
        }
        Ok(parse_missing(&String::from_utf8_lossy(&out.stdout)))
    }

    /// Recording ids (`mb_trackid`) of the library's tracks on one release.
    pub async fn release_recordings(&self, release_mbid: &str) -> Result<Vec<String>> {
        let rows = self
            .ls_field(false, "$mb_trackid", &format!("mb_albumid:{release_mbid}"))
            .await?;
        Ok(rows)
    }

    /// Release ids (empty for none) of library albums with this album artist
    /// and title other than `release_mbid`, which a merge would pull in.
    pub async fn other_editions(
        &self,
        albumartist: &str,
        album: &str,
        release_mbid: &str,
    ) -> Result<Vec<String>> {
        let rows = self
            .ls_field(true, "$albumartist\t$mb_albumid", &format!("album:=~{album}"))
            .await?;
        Ok(rows
            .iter()
            // An album without an id loses its trailing tab to trimming.
            .map(|r| r.split_once('\t').unwrap_or((r, "")))
            .filter(|(artist, id)| {
                artist.trim().eq_ignore_ascii_case(albumartist)
                    && !id.trim().eq_ignore_ascii_case(release_mbid)
            })
            .map(|(_, id)| id.trim().to_string())
            .collect())
    }

    /// Where the library has recording `recording_mbid`: one line per item,
    /// "Album Artist - Album [release id] #track Title". Used to explain a
    /// fill whose file beets imported somewhere other than the wanted release.
    pub async fn where_is_recording(&self, recording_mbid: &str) -> Result<Vec<String>> {
        self.ls_field(
            false,
            "$albumartist - $album [$mb_albumid] #$track $title",
            &format!("mb_trackid:{recording_mbid}"),
        )
        .await
    }

    /// Fail when the library has this album as another edition, which an
    /// import forced to `release` would be merged into.
    pub async fn no_other_edition(
        &self,
        release: &jspf_sync_core::musicbrainz::Release,
    ) -> Result<()> {
        let others = self
            .other_editions(&release.artist, &release.title, &release.mbid)
            .await?;
        if let Some(id) = others.first() {
            let id = if id.is_empty() { "no release id" } else { id };
            bail!(
                "beets already has {} - {} as another edition ({id}), which this import would merge with; use that edition's id, or fix the album first. Nothing was changed",
                release.artist,
                release.title
            );
        }
        Ok(())
    }

    /// The release ids of the library's albums from this release group.
    pub async fn releases_in_group(&self, release_group_mbid: &str) -> Result<Vec<String>> {
        self.ls_field(
                true,
                "$mb_albumid",
                &format!("mb_releasegroupid:{release_group_mbid}"),
            )
            .await
    }

    /// How many albums the library has, and how many of those have a
    /// MusicBrainz album id (the only ones the incomplete scan can check).
    pub async fn album_counts(&self) -> Result<(usize, usize)> {
        let rows = self.ls_field(true, "x$mb_albumid", "").await?;
        Ok((rows.len(), rows.iter().filter(|r| r.len() > 1).count()))
    }

    /// Every album in the library.
    pub async fn albums(&self) -> Result<Vec<LibraryAlbum>> {
        let rows = self.ls_field(true, ALBUM_FORMAT, "").await?;
        let items = self.ls_field(false, "$album_id", "singleton:false").await?;
        Ok(parse_albums(&rows, &items))
    }

    /// Run `beet ls [-a]` and read `fields` of every match by name. A field
    /// this beets version doesn't know (it prints `$field` back) is left out.
    pub async fn rows(
        &self,
        albums: bool,
        fields: &[&str],
        query: &str,
    ) -> Result<Vec<BTreeMap<String, String>>> {
        // Unit separators, since tags can hold tabs.
        let format: Vec<String> = fields.iter().map(|f| format!("${f}")).collect();
        let lines = self.ls_field(albums, &format.join("\u{1f}"), query).await?;
        Ok(lines
            .iter()
            .map(|line| {
                fields
                    .iter()
                    .zip(line.split('\u{1f}'))
                    .filter(|(f, v)| **v != format!("${f}"))
                    .map(|(f, v)| (f.to_string(), v.trim().to_string()))
                    .collect()
            })
            .collect())
    }

    /// Set fields on one item (`beet modify`), without moving its file.
    /// `write` also writes the tags into the file.
    pub async fn modify_item(
        &self,
        id: u64,
        set: &[(String, String)],
        write: bool,
    ) -> Result<()> {
        self.edit_item(id, set, &[], write).await
    }

    /// [`Self::modify_item`] that can also delete flexible fields.
    pub async fn edit_item(
        &self,
        id: u64,
        set: &[(String, String)],
        delete: &[String],
        write: bool,
    ) -> Result<()> {
        let mode = if write { "-w" } else { "-W" };
        self.modify(&["-y", "-M", mode], id, set, delete).await
    }

    /// Item fields from `beet fields`: built-in ones, then flexible ones any
    /// song has.
    pub async fn item_fields(&self) -> Result<(Vec<String>, Vec<String>)> {
        let yaml = std::fs::read_to_string(&self.config_path)
            .with_context(|| format!("reading beets config {}", self.config_path.display()))?;
        self.ensure_library_dir(&yaml)?;
        let args: Vec<std::ffi::OsString> =
            vec!["-c".into(), self.config_path.clone().into(), "fields".into()];
        let out = self.run(&args).await?;
        if !out.status.success() {
            bail!("`beet fields` failed: {}", tail(&out.stderr));
        }
        Ok(parse_fields(&String::from_utf8_lossy(&out.stdout)))
    }

    /// Read `fields` of one item, values with line breaks included. Fields it
    /// doesn't have are left out; `None` when there's no such item.
    pub async fn item_values(
        &self,
        id: u64,
        fields: &[&str],
    ) -> Result<Option<BTreeMap<String, String>>> {
        let format: Vec<String> = fields.iter().map(|f| format!("${f}\u{1f}")).collect();
        let args: Vec<std::ffi::OsString> = vec![
            "-c".into(),
            self.config_path.clone().into(),
            "ls".into(),
            "-f".into(),
            format.concat().into(),
            format!("id:{id}").into(),
        ];
        let out = self.run(&args).await?;
        if !out.status.success() {
            bail!("`beet ls id:{id}` failed: {}", tail(&out.stderr));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        if text.trim().is_empty() {
            return Ok(None);
        }
        let values: Vec<&str> = text.split('\u{1f}').collect();
        if values.len() != fields.len() + 1 {
            bail!("beets' answer about song {id} could not be read");
        }
        Ok(Some(
            fields
                .iter()
                .zip(values)
                .filter(|(f, v)| *v != format!("${f}"))
                .map(|(f, v)| (f.to_string(), v.to_string()))
                .collect(),
        ))
    }

    /// Set fields on one album's own row, leaving its items alone.
    pub async fn modify_album(&self, id: u64, set: &[(String, String)]) -> Result<()> {
        self.modify(&["-a", "-y", "-M", "-W", "-I"], id, set, &[]).await
    }

    /// Shared `beet modify id:N` runner. Values are escaped, since beets
    /// evaluates them as templates.
    async fn modify(
        &self,
        flags: &[&str],
        id: u64,
        set: &[(String, String)],
        delete: &[String],
    ) -> Result<()> {
        if set.is_empty() && delete.is_empty() {
            return Ok(());
        }
        let mut args: Vec<std::ffi::OsString> =
            vec!["-c".into(), self.config_path.clone().into(), "modify".into()];
        args.extend(flags.iter().map(Into::into));
        args.push(format!("id:{id}").into());
        args.extend(
            set.iter()
                .map(|(k, v)| format!("{k}={}", escape_template(v)).into()),
        );
        args.extend(delete.iter().map(|k| format!("{k}!").into()));
        self.run_ok(&args, &format!("beet modify id:{id}")).await
    }

    /// Move an album's files (and cover) to where the path format puts them.
    pub async fn move_album(&self, id: u64) -> Result<()> {
        let args: Vec<std::ffi::OsString> = vec![
            "-c".into(),
            self.config_path.clone().into(),
            "move".into(),
            "-a".into(),
            format!("id:{id}").into(),
        ];
        self.run_ok(&args, &format!("beet move -a id:{id}")).await
    }

    /// Drop an album's row from the library. No file is deleted; callers
    /// must have checked that it has no items left.
    pub async fn forget_album(&self, id: u64) -> Result<()> {
        let args: Vec<std::ffi::OsString> = vec![
            "-c".into(),
            self.config_path.clone().into(),
            "remove".into(),
            "-a".into(),
            "-f".into(),
            format!("id:{id}").into(),
        ];
        self.run_ok(&args, &format!("beet remove -a id:{id}")).await
    }

    /// Run `beet` and fail with its stderr, calling it `what`, unless it succeeded.
    async fn run_ok(&self, args: &[std::ffi::OsString], what: &str) -> Result<()> {
        let out = self.run(args).await?;
        if !out.status.success() {
            bail!("`{what}` failed: {}", tail(&out.stderr));
        }
        Ok(())
    }

    /// Whether the config numbers tracks per disc instead of per album.
    pub fn per_disc_numbering(&self) -> Result<bool> {
        let yaml = std::fs::read_to_string(&self.config_path)
            .with_context(|| format!("reading beets config {}", self.config_path.display()))?;
        Ok(beets_config::per_disc_numbering(&yaml))
    }

    /// "Artist - Album" of one album, `None` when there's no such album.
    pub async fn album_name(&self, id: u64) -> Result<Option<String>> {
        let rows = self
            .ls_field(true, "$albumartist - $album", &format!("id:{id}"))
            .await?;
        Ok(rows.into_iter().next())
    }

    /// `beet ls [-a] -f <format> [query]`, one non-empty trimmed line per row.
    async fn ls_field(&self, albums: bool, format: &str, query: &str) -> Result<Vec<String>> {
        let yaml = std::fs::read_to_string(&self.config_path)
            .with_context(|| format!("reading beets config {}", self.config_path.display()))?;
        self.ensure_library_dir(&yaml)?;
        let mut args: Vec<std::ffi::OsString> =
            vec!["-c".into(), self.config_path.clone().into(), "ls".into()];
        if albums {
            args.push("-a".into());
        }
        args.extend(["-f".into(), format.into()]);
        if !query.is_empty() {
            args.push(query.into());
        }
        let out = self.run(&args).await?;
        if !out.status.success() {
            bail!("`beet ls {query}` failed: {}", tail(&out.stderr));
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// Import files as part of one MusicBrainz release (`-S <release>`), in
    /// album mode, with [`beets_config::fill_config`]: merged into the album
    /// when beets already has part of it, and accepted even if tracks are
    /// still missing.
    pub async fn import_release(
        &self,
        paths: &[PathBuf],
        release_mbid: &str,
    ) -> Result<ImportResult> {
        self.import_with_temp_config(
            beets_config::fill_config,
            paths,
            ImportMode::Album,
            Some(release_mbid),
        )
        .await
    }

    /// Import pinned to an id the user picked (`-S <mbid>`), with
    /// [`beets_config::trusted_pin_config`] so the match is accepted even when
    /// the files' tags or length differ from it. Albums use
    /// [`beets_config::forced_pin_config`], which also merges into the release.
    pub async fn import_trusted(
        &self,
        paths: &[PathBuf],
        mode: ImportMode,
        mbid: &str,
    ) -> Result<ImportResult> {
        let adjust = match mode {
            ImportMode::Album => beets_config::forced_pin_config,
            ImportMode::Singleton => beets_config::trusted_pin_config,
        };
        self.import_with_temp_config(adjust, paths, mode, Some(mbid))
            .await
    }

    /// [`Self::import`] with [`beets_config::replace_config`]: when beets
    /// already has the song, the new files replace its copy instead of being
    /// skipped as a duplicate. Used when the user asks to download a track
    /// beets has but Navidrome can't find.
    pub async fn import_replacing(
        &self,
        paths: &[PathBuf],
        mode: ImportMode,
        mbid: Option<&str>,
    ) -> Result<ImportResult> {
        self.import_with_temp_config(beets_config::replace_config, paths, mode, mbid)
            .await
    }

    /// Import (pinned when `mbid` is given) with the config rewritten by `adjust`. The config is a
    /// temporary copy next to the real one (so relative paths resolve the
    /// same) and is deleted afterwards.
    async fn import_with_temp_config(
        &self,
        adjust: fn(&str) -> Result<String>,
        paths: &[PathBuf],
        mode: ImportMode,
        mbid: Option<&str>,
    ) -> Result<ImportResult> {
        let (temp, pinned) = self.temp_config(adjust)?;
        let result = pinned.run_import(paths, mode, mbid, false).await;
        let _ = std::fs::remove_file(&temp);
        result
    }

    /// Write a temporary copy of the config, rewritten by `adjust`, and
    /// return its path and a `Beets` using it. The caller deletes it.
    fn temp_config(&self, adjust: fn(&str) -> Result<String>) -> Result<(PathBuf, Beets)> {
        let yaml = std::fs::read_to_string(&self.config_path)
            .with_context(|| format!("reading beets config {}", self.config_path.display()))?;
        let adjusted = adjust(&yaml)?;
        let temp = self.beets_dir()?.join(format!(
            ".jspf-pin-{}-{}.yaml",
            std::process::id(),
            Alphanumeric.sample_string(&mut rand::thread_rng(), 8)
        ));
        std::fs::write(&temp, adjusted).with_context(|| format!("writing {}", temp.display()))?;
        let pinned = Beets {
            config_path: temp.clone(),
            ..self.clone()
        };
        Ok((temp, pinned))
    }

    /// Import with matching: `-s` for singletons, `-S <mbid>` when pinned
    /// (a recording id in singleton mode, a release id in album mode).
    pub async fn import(
        &self,
        paths: &[PathBuf],
        mode: ImportMode,
        mbid: Option<&str>,
    ) -> Result<ImportResult> {
        self.run_import(paths, mode, mbid, false).await
    }

    /// Import without matching (`-A`), keeping whatever tags the files have.
    pub async fn import_as_is(&self, paths: &[PathBuf], mode: ImportMode) -> Result<ImportResult> {
        self.run_import(paths, mode, None, true).await
    }

    /// Shared import runner. Album mode passes the files' containing folders;
    /// success is judged on the files themselves.
    async fn run_import(
        &self,
        files: &[PathBuf],
        mode: ImportMode,
        mbid: Option<&str>,
        as_is: bool,
    ) -> Result<ImportResult> {
        if files.is_empty() {
            bail!("no files to import");
        }
        let yaml = std::fs::read_to_string(&self.config_path)
            .with_context(|| format!("reading beets config {}", self.config_path.display()))?;
        self.ensure_library_dir(&yaml)?;
        let targets = match mode {
            ImportMode::Singleton => files.to_vec(),
            ImportMode::Album => {
                let mut dirs: Vec<PathBuf> = Vec::new();
                for f in files {
                    let dir = f
                        .parent()
                        .ok_or_else(|| anyhow!("{} has no parent folder", f.display()))?
                        .to_path_buf();
                    if !dirs.contains(&dir) {
                        dirs.push(dir);
                    }
                }
                dirs
            }
        };
        let log = std::env::temp_dir().join(format!(
            "jspf-beets-{}-{}.log",
            std::process::id(),
            Alphanumeric.sample_string(&mut rand::thread_rng(), 8)
        ));
        let mut args: Vec<std::ffi::OsString> = vec![
            "-c".into(),
            self.config_path.clone().into(),
            "import".into(),
            "-q".into(),
        ];
        if as_is {
            args.push("-A".into());
        }
        if mode == ImportMode::Singleton {
            args.push("-s".into());
        }
        if let Some(m) = mbid.filter(|m| !m.is_empty() && !as_is) {
            args.push("-S".into());
            args.push(m.into());
        }
        args.push("-l".into());
        args.push(log.clone().into());
        args.extend(targets.iter().map(|t| t.clone().into()));

        let out = self.run(&args).await;
        let log_text = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(&log);
        let out = out?;
        if !out.status.success() {
            return Ok(ImportResult::Failed(format!(
                "beet exited with {}: {}",
                out.status,
                tail(&out.stderr)
            )));
        }
        let verbs = logged_verbs(&log_text, &targets);
        if verbs.contains(&"skip") {
            return Ok(ImportResult::NoMatch);
        }
        if verbs.contains(&"duplicate-skip") {
            return Ok(ImportResult::Duplicate);
        }
        let copying = beets_config::read_form(&yaml).is_ok_and(|f| f.transfer == Transfer::Copy);
        if !copying && files.iter().any(|f| f.exists()) {
            return Ok(ImportResult::Failed(format!(
                "beet exited 0 but the source files are still in place, so nothing was imported. beets said: {}",
                tail(notable_lines(&out.stdout, &out.stderr).join("\n").as_bytes())
            )));
        }
        let lines = notable_lines(&out.stdout, &out.stderr);
        for line in &lines {
            if line.starts_with("error") || line.contains("warning") {
                logw!("  beets: {line}");
            } else {
                logi!("  beets: {line}");
            }
        }
        let needs_convert = files.iter().any(|f| {
            beets_config::should_convert(
                &yaml,
                f.extension().and_then(|e| e.to_str()).unwrap_or_default(),
            )
        });
        if needs_convert && !lines.iter().any(|l| l.contains("convert:")) {
            logw!(
                "  beets: {} turns on convert.auto, but beets printed nothing from the convert plugin, so the file was not converted. Check `beet -c {} version` lists convert.",
                self.config_path.display(),
                self.config_path.display()
            );
        }
        Ok(ImportResult::Imported)
    }
}

/// Verbs of the beets log lines that name one of `targets` (see the module
/// docblock for the line format).
fn logged_verbs<'a>(log: &'a str, targets: &[PathBuf]) -> Vec<&'a str> {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let targets: Vec<PathBuf> = targets.iter().map(|t| canon(t)).collect();
    log.lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(_, rest)| {
            rest.split("; ").any(|p| {
                let p = canon(Path::new(p));
                targets.iter().any(|t| p.starts_with(t))
            })
        })
        .map(|(verb, _)| verb)
        .collect()
}

/// Non-empty beets output lines worth showing after an import, minus the
/// database-backup chatter beets prints after an upgrade.
fn notable_lines(stdout: &[u8], stderr: &[u8]) -> Vec<String> {
    [stdout, stderr]
        .iter()
        .flat_map(|b| {
            String::from_utf8_lossy(b)
                .lines()
                .map(str::trim)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .filter(|l| !l.is_empty() && !l.starts_with("Created database backup"))
        .collect()
}

/// Escape a value for `beet modify`, which evaluates it as a template.
fn escape_template(v: &str) -> String {
    v.replace('$', "$$").replace('%', "$%")
}

/// Read `beet fields` output: built-in item fields, then flexible ones.
fn parse_fields(stdout: &str) -> (Vec<String>, Vec<String>) {
    let (mut built_in, mut flexible) = (Vec::new(), Vec::new());
    let mut section = "";
    for line in stdout.lines() {
        match line.strip_prefix("  ") {
            None => section = line.trim(),
            Some(f) if section == "Item fields:" => built_in.push(f.trim().to_string()),
            Some(f) if section == "Item flexible attributes:" => flexible.push(f.trim().to_string()),
            Some(_) => {}
        }
    }
    (built_in, flexible)
}

/// Arguments for deleting item `id` from the library and disk, without asking.
pub fn remove_args(config_path: &Path, id: u64) -> Vec<std::ffi::OsString> {
    vec![
        "-c".into(),
        config_path.into(),
        "remove".into(),
        "-d".into(),
        "-f".into(),
        format!("id:{id}").into(),
    ]
}

/// Last few lines of captured stderr, for error messages.
fn tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text.lines().rev().take(8).collect();
    let joined = lines.into_iter().rev().collect::<Vec<_>>().join("\n");
    if joined.trim().is_empty() {
        "(no output)".into()
    } else {
        joined
    }
}

/// Reject ids that could escape the review folder.
fn check_id(id: &str) -> Result<()> {
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        bail!("invalid review id {id:?}");
    }
    Ok(())
}

/// The MusicBrainz id to pin a review item's import to, from what the user
/// typed: a bare id, or a MusicBrainz/ListenBrainz link. Singletons need a
/// recording, albums a release; a link of the other kind is refused.
pub fn review_search_id(input: &str, mode: ImportMode) -> Result<String> {
    use jspf_sync_core::musicbrainz::{is_mbid, parse_link, Entity};
    let input = input.trim();
    let bare = input.to_lowercase();
    if is_mbid(&bare) {
        return Ok(bare);
    }
    match (parse_link(input)?, mode) {
        (Entity::Recording(id), ImportMode::Singleton) | (Entity::Release(id), ImportMode::Album) => Ok(id),
        (Entity::ReleaseGroup(_), ImportMode::Album) => {
            bail!("that's a release group; open it and pick the specific release (edition) instead")
        }
        (_, ImportMode::Singleton) => bail!("this is a single track, so it needs a recording id or link (musicbrainz.org/recording/...)"),
        (_, ImportMode::Album) => bail!("this is an album, so it needs a release id or link (musicbrainz.org/release/...)"),
    }
}

/// Folder holding one review item, after validating the id.
pub fn review_item_dir(review_dir: &Path, id: &str) -> Result<PathBuf> {
    check_id(id)?;
    Ok(review_dir.join(id))
}

/// Move a file, falling back to copy + remove across filesystems.
fn move_file(from: &Path, to: &Path) -> Result<()> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    std::fs::copy(from, to)
        .with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
    std::fs::remove_file(from).with_context(|| format!("removing {}", from.display()))
}

/// Park unmatched files under `<review_dir>/<id>/` with an `item.json`.
/// `origin` names the playlist or album they were fetched for, if any.
pub fn move_to_review(
    review_dir: &Path,
    wanted: &WantedTrack,
    mode: ImportMode,
    mbid: Option<&str>,
    paths: &[PathBuf],
    reason: &str,
    origin: ReviewFor<'_>,
) -> Result<ReviewItem> {
    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let suffix = Alphanumeric.sample_string(&mut rand::thread_rng(), 6);
    let id = format!("{created_at}-{suffix}");
    let dir = review_item_dir(review_dir, &id)?;
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut files = Vec::new();
    for (i, p) in paths.iter().enumerate() {
        let name = p
            .file_name()
            .ok_or_else(|| anyhow!("{} has no file name", p.display()))?;
        let mut dest = dir.join(name);
        if dest.exists() {
            dest = dir.join(format!("{i}-{}", name.to_string_lossy()));
        }
        move_file(p, &dest)?;
        files.push(dest);
    }
    let item = ReviewItem {
        id,
        created_at,
        wanted: wanted.clone(),
        mode,
        mbid: mbid.map(str::to_string),
        files,
        reason: reason.to_string(),
        playlist: origin.playlist.map(str::to_string),
        album: origin.album.map(str::to_string),
    };
    let json = serde_json::to_string_pretty(&item)?;
    std::fs::write(dir.join("item.json"), json)
        .with_context(|| format!("writing item.json in {}", dir.display()))?;
    Ok(item)
}

/// Write `item` back to its `item.json`.
pub fn save_review(review_dir: &Path, item: &ReviewItem) -> Result<()> {
    let path = review_item_dir(review_dir, &item.id)?.join("item.json");
    std::fs::write(&path, serde_json::to_string_pretty(item)?)
        .with_context(|| format!("writing {}", path.display()))
}

/// Import a review item again, pinned to its own id if it has one. An album
/// with a release id is merged into it, like the original download was,
/// unless beets already has the recording it was fetched for.
pub async fn retry_review(b: &Beets, item: &ReviewItem) -> Result<ImportResult> {
    let Some(release) = item.mbid.as_deref().filter(|_| item.mode == ImportMode::Album) else {
        return b.import(&item.files, item.mode, item.mbid.as_deref()).await;
    };
    let recording = item.wanted.mbid.as_deref().unwrap_or_default();
    let have = b.release_recordings(release).await?;
    if have.iter().any(|h| h.eq_ignore_ascii_case(recording)) {
        return Ok(ImportResult::Duplicate);
    }
    b.import_release(&item.files, release).await
}

/// Load one review item by id.
pub fn load_review(review_dir: &Path, id: &str) -> Result<ReviewItem> {
    let path = review_item_dir(review_dir, id)?.join("item.json");
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// All review items, oldest first. Corrupt entries are skipped with a warning.
pub fn list_review(review_dir: &Path) -> Result<Vec<ReviewItem>> {
    if !review_dir.exists() {
        return Ok(vec![]);
    }
    let mut items = Vec::new();
    for entry in std::fs::read_dir(review_dir)
        .with_context(|| format!("reading {}", review_dir.display()))?
    {
        let entry = entry?;
        if !entry.path().is_dir() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().to_string();
        match load_review(review_dir, &id) {
            Ok(item) => items.push(item),
            Err(e) => logw!("skipping review entry {id}: {e:#}"),
        }
    }
    items.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    Ok(items)
}

/// Remove a review item and its files.
pub fn delete_review(review_dir: &Path, id: &str) -> Result<()> {
    let dir = review_item_dir(review_dir, id)?;
    std::fs::remove_dir_all(&dir).with_context(|| format!("deleting {}", dir.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_are_read_by_section() {
        let out = "Item fields:\n  title\n  year\nAlbum fields:\n  artpath\nItem flexible attributes:\n  mood\nAlbum flexible attributes:\n  x\n";
        let (built_in, flexible) = parse_fields(out);
        assert_eq!(built_in, ["title", "year"]);
        assert_eq!(flexible, ["mood"]);
    }
}
