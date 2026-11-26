//! Find and download a track (or a whole album folder) through slskd:
//! search, rank the results, enqueue the best one, wait for the transfer, and
//! fall back to a different peer when a transfer fails.

use crate::active::{self, Entry};
use crate::slskd::Slskd;
use jspf_sync_core::jspf::WantedTrack;
use jspf_sync_core::slskd_api::{self as api, File, FormatPrefs, Response, TransferOutcome};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What happened when fetching a track or album.
#[derive(Debug, Clone, PartialEq)]
pub enum FetchResult {
    /// Every file finished and exists on local disk.
    Downloaded {
        local_paths: Vec<PathBuf>,
        username: String,
        /// The remote file names that were downloaded, in the same order as `local_paths`.
        remote_files: Vec<String>,
    },
    /// No search returned a usable file.
    NoResults,
    /// Searching or every download attempt failed; the text says why.
    Failed(String),
}

/// Settings for a fetch.
#[derive(Debug, Clone)]
pub struct FetchOpts {
    pub prefs: FormatPrefs,
    /// slskd's downloads folder as seen from this machine.
    pub downloads_dir: PathBuf,
    /// How long to wait for one search's responses.
    pub search_timeout: Duration,
    /// How long to wait for one attempt's transfers to finish.
    pub download_timeout: Duration,
    /// Peers to try before giving up, each a different user.
    pub max_attempts: usize,
    /// How often to poll a running search.
    pub search_poll: Duration,
    /// How often to poll transfer progress.
    pub transfer_poll: Duration,
    /// Overall cutoff for the whole fetch. Searches and downloads stop at it
    /// and cancel whatever they started in slskd, so nothing keeps running
    /// (or lands in the downloads folder) after the caller gives up.
    pub deadline: Option<Instant>,
    /// Where to report what's happening, for the Downloads page.
    pub progress: Option<Arc<Entry>>,
}

impl FetchOpts {
    /// Defaults: FLAC then 320 kbps MP3, 20s searches, 10 minute downloads,
    /// 3 attempts, polling searches every 1s and transfers every 2s.
    pub fn new(downloads_dir: PathBuf) -> Self {
        Self {
            prefs: FormatPrefs::default(),
            downloads_dir,
            search_timeout: Duration::from_secs(20),
            download_timeout: Duration::from_secs(600),
            max_attempts: 3,
            search_poll: Duration::from_secs(1),
            transfer_poll: Duration::from_secs(2),
            deadline: None,
            progress: None,
        }
    }
}

impl FetchOpts {
    /// These settings, reporting to `entry`.
    pub fn tracked(&self, entry: &Arc<Entry>) -> Self {
        Self {
            progress: Some(entry.clone()),
            ..self.clone()
        }
    }

    /// `at`, or the overall deadline if that comes first.
    fn cap_to_deadline(&self, at: Instant) -> Instant {
        self.deadline.map_or(at, |d| d.min(at))
    }

    /// True once the overall deadline has passed.
    fn expired(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d)
    }
}

/// Run one search to completion (or timeout), return its responses and
/// delete the search from slskd.
async fn run_search(slskd: &Slskd, query: &str, opts: &FetchOpts) -> anyhow::Result<Vec<Response>> {
    if let Some(p) = &opts.progress {
        p.searching();
    }
    let id = slskd.search(query).await?;
    let result = async {
        let until = opts.cap_to_deadline(Instant::now() + opts.search_timeout);
        slskd.wait_search(&id, until, opts.search_poll).await?;
        slskd.responses(&id).await
    }
    .await;
    slskd.delete_search(&id).await;
    result
}

/// Enqueue `files` from one peer and wait until all of them succeed, one
/// fails, or the download timeout passes. Returns the local paths on
/// success, or the reason the attempt failed. On failure every transfer this
/// attempt started is cancelled and removed in slskd, so a late completion
/// can't land in the downloads folder unnoticed.
///
/// slskd keeps old transfer records, so a previous failed attempt at the same
/// file must not be mistaken for this one. Records present before enqueueing
/// are snapshotted (id and state). Afterwards a record counts as this
/// attempt's when its id is new, or, in case slskd reuses the old record's
/// id, once its state differs from the snapshot or it is seen in a
/// non-Completed state. A reused record that jumps straight back to the same
/// completed state between two polls is not noticed and the attempt times out.
async fn download_from(
    slskd: &Slskd,
    username: &str,
    files: &[File],
    opts: &FetchOpts,
) -> Result<Vec<PathBuf>, String> {
    let wanted: HashSet<&str> = files.iter().map(|f| f.filename.as_str()).collect();
    let before: HashMap<String, String> = slskd
        .transfers(username)
        .await
        .map_err(|e| format!("{e:#}"))?
        .into_iter()
        .filter(|t| wanted.contains(t.filename.as_str()))
        .map(|t| (t.id, t.state))
        .collect();
    slskd
        .enqueue(username, files)
        .await
        .map_err(|e| format!("{e:#}"))?;

    let mut fresh: HashSet<String> = HashSet::new();
    let result = wait_transfers(slskd, username, files, &before, &mut fresh, opts).await;
    if result.is_err() {
        for id in &fresh {
            slskd.cancel_transfer(username, id, true).await;
        }
    }
    result.map(|()| {
        files
            .iter()
            .map(|f| api::remote_to_local(&f.filename, &opts.downloads_dir))
            .collect()
    })
}

/// Download exactly `files` from `username`, with no other peers to fall back
/// on: the user picked them. `recordings` says which recording each file is.
pub async fn fetch_picked(
    slskd: &Slskd,
    username: &str,
    files: &[File],
    recordings: &[String],
    opts: &FetchOpts,
) -> FetchResult {
    if let Some(f) = files.iter().find(|f| !api::safe_remote(&f.filename)) {
        return FetchResult::Failed(format!("unsafe file name {:?}", f.filename));
    }
    if let Some(p) = &opts.progress {
        p.queued_as(username, files, recordings);
    }
    match download_from(slskd, username, files, opts).await {
        Ok(paths) => verify_local(paths, username, files, opts),
        Err(e) => FetchResult::Failed(format!("{username}: {e}")),
    }
}

/// Poll a peer's transfers until every file has a fresh succeeded record,
/// one fails, or the timeout passes. Ids judged fresh (see `download_from`)
/// are added to `fresh` so the caller can cancel them.
async fn wait_transfers(
    slskd: &Slskd,
    username: &str,
    files: &[File],
    before: &HashMap<String, String>,
    fresh: &mut HashSet<String>,
    opts: &FetchOpts,
) -> Result<(), String> {
    let deadline = opts.cap_to_deadline(Instant::now() + opts.download_timeout);
    loop {
        let transfers = slskd
            .transfers(username)
            .await
            .map_err(|e| format!("{e:#}"))?;
        for t in &transfers {
            let changed = match before.get(&t.id) {
                None => true,
                Some(old) => *old != t.state || !t.state.starts_with("Completed"),
            };
            if changed && files.iter().any(|f| f.filename == t.filename) {
                fresh.insert(t.id.clone());
            }
        }
        if let Some(p) = &opts.progress {
            p.progress(transfers.iter().filter(|t| fresh.contains(&t.id)));
        }
        let mut done = 0;
        for f in files {
            // The peer may not have registered the transfer yet; that counts as pending.
            let Some(t) = transfers
                .iter()
                .find(|t| t.filename == f.filename && fresh.contains(&t.id))
            else {
                continue;
            };
            match t.outcome() {
                TransferOutcome::Succeeded => done += 1,
                TransferOutcome::Failed(state) => return Err(format!("{}: {state}", f.filename)),
                TransferOutcome::Pending => {}
            }
        }
        if done == files.len() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            let why = if opts.expired() {
                active::DEADLINE.to_string()
            } else {
                format!(
                    "{} {}s",
                    active::TIMED_OUT,
                    opts.download_timeout.as_secs()
                )
            };
            return Err(format!("{why} ({done}/{} files done)", files.len()));
        }
        tokio::time::sleep(opts.transfer_poll).await;
    }
}

/// Check every downloaded file is where slskd should have saved it.
fn verify_local(
    paths: Vec<PathBuf>,
    username: &str,
    files: &[File],
    opts: &FetchOpts,
) -> FetchResult {
    if let Some(missing) = paths.iter().find(|p| !p.exists()) {
        return FetchResult::Failed(format!(
            "slskd reports the download finished but {} doesn't exist; check SLSKD_DOWNLOADS_DIR points at slskd's downloads folder ({} now)",
            missing.display(),
            opts.downloads_dir.display()
        ));
    }
    FetchResult::Downloaded {
        local_paths: paths,
        username: username.to_string(),
        remote_files: files.iter().map(|f| f.filename.clone()).collect(),
    }
}

/// Try ranked options (username plus the files to take from them) in order,
/// at most one per user and `opts.max_attempts` in total.
async fn try_options(
    slskd: &Slskd,
    options: Vec<(String, Vec<File>)>,
    opts: &FetchOpts,
) -> FetchResult {
    let mut tried: HashSet<String> = HashSet::new();
    let mut errors: Vec<String> = Vec::new();
    for (username, files) in options {
        if tried.len() >= opts.max_attempts || opts.expired() {
            break;
        }
        if !tried.insert(username.clone()) {
            continue;
        }
        if let Some(p) = &opts.progress {
            p.queued(&username, &files);
        }
        match download_from(slskd, &username, &files, opts).await {
            Ok(paths) => return verify_local(paths, &username, &files, opts),
            Err(e) => errors.push(format!("{username}: {e}")),
        }
    }
    FetchResult::Failed(format!(
        "all {} download attempts failed: {}",
        tried.len(),
        errors.join("; ")
    ))
}

/// Download one track: try each search query in order until one gives usable
/// candidates, then download the best, falling back to other users.
pub async fn fetch_track(slskd: &Slskd, wanted: &WantedTrack, opts: &FetchOpts) -> FetchResult {
    for query in api::search_queries(wanted) {
        let responses = match run_search(slskd, &query, opts).await {
            Ok(r) => r,
            Err(e) => return FetchResult::Failed(format!("search {query:?}: {e:#}")),
        };
        let candidates = api::rank_candidates(wanted, &responses, &opts.prefs);
        if !candidates.is_empty() {
            let options = candidates
                .into_iter()
                .map(|c| (c.username, vec![c.file]))
                .collect();
            return try_options(slskd, options, opts).await;
        }
    }
    FetchResult::NoResults
}

/// Download the whole album folder the wanted track belongs to, falling back
/// to other users' folders when a download fails.
pub async fn fetch_album(slskd: &Slskd, wanted: &WantedTrack, opts: &FetchOpts) -> FetchResult {
    let Some(album) = wanted.album.as_deref().filter(|a| !a.trim().is_empty()) else {
        return FetchResult::Failed("the track has no album to fetch".into());
    };
    let query = api::album_query(&wanted.artist, album);
    let responses = match run_search(slskd, &query, opts).await {
        Ok(r) => r,
        Err(e) => return FetchResult::Failed(format!("search {query:?}: {e:#}")),
    };
    let folders = api::pick_album_folder(album, &wanted.artist, &responses, &opts.prefs);
    if folders.is_empty() {
        return FetchResult::NoResults;
    }
    let options = folders.into_iter().map(|f| (f.username, f.files)).collect();
    try_options(slskd, options, opts).await
}

/// Like [`fetch_album`], but only download the folder files that are the
/// `only` tracks (see [`api::files_for_tracks`]). Folders holding none of
/// them are passed over. An empty `only` downloads whole folders.
pub async fn fetch_album_tracks(
    slskd: &Slskd,
    wanted: &WantedTrack,
    only: &[WantedTrack],
    opts: &FetchOpts,
) -> FetchResult {
    if only.is_empty() {
        return fetch_album(slskd, wanted, opts).await;
    }
    let Some(album) = wanted.album.as_deref().filter(|a| !a.trim().is_empty()) else {
        return FetchResult::Failed("the track has no album to fetch".into());
    };
    let query = api::album_query(&wanted.artist, album);
    let responses = match run_search(slskd, &query, opts).await {
        Ok(r) => r,
        Err(e) => return FetchResult::Failed(format!("search {query:?}: {e:#}")),
    };
    let mut options: Vec<(String, Vec<File>)> =
        api::pick_album_folder(album, &wanted.artist, &responses, &opts.prefs)
            .into_iter()
            .map(|f| (f.username, api::files_for_tracks(&f.files, only)))
            .filter(|(_, files)| !files.is_empty())
            .collect();
    // Folders with more of the wanted tracks first; the sort is stable, so
    // folder ranking breaks ties.
    options.sort_by_key(|(_, files)| std::cmp::Reverse(files.len()));
    if options.is_empty() {
        return FetchResult::NoResults;
    }
    try_options(slskd, options, opts).await
}

/// Delete downloaded files that turned out to be duplicates, then remove the
/// folders they leave empty, walking up to (but never including or leaving)
/// `downloads_dir`. Files outside `downloads_dir` are left alone.
pub fn remove_download(paths: &[PathBuf], downloads_dir: &std::path::Path) -> anyhow::Result<()> {
    use anyhow::Context;
    let root = downloads_dir
        .canonicalize()
        .with_context(|| format!("resolving {}", downloads_dir.display()))?;
    for p in paths {
        let Ok(file) = p.canonicalize() else { continue };
        if !file.starts_with(&root) || file == root {
            anyhow::bail!(
                "{} is outside {}; not deleting it",
                p.display(),
                root.display()
            );
        }
        std::fs::remove_file(&file).with_context(|| format!("deleting {}", file.display()))?;
        let mut dir = file.parent();
        while let Some(d) = dir.filter(|d| *d != root && d.starts_with(&root)) {
            let empty = std::fs::read_dir(d)
                .map(|mut it| it.next().is_none())
                .unwrap_or(false);
            if !empty || std::fs::remove_dir(d).is_err() {
                break;
            }
            dir = d.parent();
        }
    }
    Ok(())
}

#[cfg(test)]
mod remove_tests {
    use super::*;

    #[test]
    fn removes_files_and_empty_folders_inside_downloads_only() {
        let base = std::env::temp_dir().join(format!("jspf-remove-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let downloads = base.join("downloads");
        let nested = downloads.join("user").join("Album");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(downloads.join("keep")).unwrap();
        let a = nested.join("a.mp3");
        std::fs::write(&a, b"x").unwrap();
        let outside = base.join("outside.mp3");
        std::fs::write(&outside, b"x").unwrap();

        remove_download(std::slice::from_ref(&a), &downloads).unwrap();
        assert!(!a.exists());
        assert!(
            !downloads.join("user").exists(),
            "empty folders are removed"
        );
        assert!(
            downloads.exists() && downloads.join("keep").exists(),
            "the downloads folder itself stays"
        );

        assert!(remove_download(std::slice::from_ref(&outside), &downloads).is_err());
        assert!(
            outside.exists(),
            "files outside the downloads folder are never deleted"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }
}
