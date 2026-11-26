//! Albums in the beets library that are missing tracks, as beets' `missing`
//! plugin reports them against each album's MusicBrainz release.
//!
//! A scan asks MusicBrainz about every short album, so it is slow; the result
//! is cached in `.jspf-sync-incomplete.json` and only redone on request
//! (`jspf-sync incomplete --rescan`, or Rescan on the page). Filling an album
//! re-checks just that album and updates its cache entry.

use crate::albumfill::{self, Target, TrackState};
use crate::albummerge;
use crate::beets::{Beets, MissingRow};
use crate::config::DownloadConfig;
use crate::ignored::{self, Ignored};
use crate::libscan;
use anyhow::{bail, ensure, Context, Result};
use futures_util::stream::{self, StreamExt};
use jspf_sync_core::jspf::WantedTrack;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// Cache file name, next to the other state files.
pub const FILE_NAME: &str = ".jspf-sync-incomplete.json";

/// How long one album's scan may take, at most (beets asks MusicBrainz about
/// every short album, a second or more each).
const SCAN_TIMEOUT: Duration = Duration::from_secs(6 * 3600);

/// One track an album lacks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MissingTrack {
    pub disc: u32,
    pub track: u32,
    pub title: String,
    pub artist: String,
    pub recording_mbid: String,
    pub length_secs: Option<u32>,
    /// Why the last fetch didn't get it, if one was tried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// An album in the library with tracks missing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IncompleteAlbum {
    /// beets' album id; what the CLI and page use to pick albums.
    pub album_id: u64,
    pub release_mbid: String,
    pub release_group_mbid: Option<String>,
    pub albumartist: String,
    pub album: String,
    pub year: Option<u32>,
    pub missing: Vec<MissingTrack>,
    /// When a fetch last ran for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tried_at: Option<u64>,
    /// How many fetches were tried (0 in caches from before this was counted).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub attempts: u32,
    /// Why the last fetch stopped before it could try the songs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Whether a count is left out of the file.
fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl IncompleteAlbum {
    /// The album as a fill target: just its missing tracks.
    pub fn target(&self) -> Target {
        Target {
            release_mbid: self.release_mbid.clone(),
            albumartist: self.albumartist.clone(),
            album: self.album.clone(),
            tracks: self
                .missing
                .iter()
                .map(|t| WantedTrack {
                    title: t.title.clone(),
                    artist: t.artist.clone(),
                    album: Some(self.album.clone()),
                    duration_secs: t.length_secs,
                    mbid: Some(t.recording_mbid.clone()),
                })
                .collect(),
        }
    }
}

/// The cache file's contents.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Cache {
    /// When the last full scan finished; `None` before the first one.
    pub scanned_at: Option<u64>,
    pub albums: Vec<IncompleteAlbum>,
    /// Albums beets had at the last scan, and how many had a MusicBrainz
    /// album id. Explains an empty list (nothing indexed, or no ids).
    #[serde(default)]
    pub library_albums: Option<usize>,
    #[serde(default)]
    pub with_mbid: Option<usize>,
}

/// Why the last scan listed nothing: beets has no albums, none with a
/// MusicBrainz id, or every checkable album is complete.
pub fn empty_reason(cache: &Cache) -> String {
    match (cache.library_albums, cache.with_mbid) {
        (Some(0), _) => "Beets has no albums. Only music imported with `beet import` can be checked; see the README to index an existing folder.".into(),
        (Some(n), Some(0)) => format!("None of beets' {n} album(s) has a MusicBrainz id, so none can be checked."),
        (Some(n), Some(m)) if m < n => format!("Every album with a MusicBrainz id is complete ({m} of beets' {n} albums have one; the rest can't be checked)."),
        _ => "Every album with a MusicBrainz id is complete.".into(),
    }
}

/// Serializes this process's read-modify-write cycles on the cache file.
static FILE_LOCK: Mutex<()> = Mutex::new(());

/// What's running in this process (a scan or a fetch), for the page and to
/// refuse a second one at the same time.
static BUSY: Mutex<Option<(Area, String)>> = Mutex::new(None);

/// Which page of the menu running work belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Area {
    Albums,
    Incomplete,
}

/// Text describing the scan or fetch running now, if any.
pub fn busy() -> Option<String> {
    busy_in().map(|(_, what)| what)
}

/// [`busy`] with the page it belongs to.
pub fn busy_in() -> Option<(Area, String)> {
    BUSY.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Marks a scan or fetch as running until dropped.
pub struct BusyGuard;

impl BusyGuard {
    /// Claim the busy slot with `what`, or fail naming what's running.
    pub fn claim(area: Area, what: &str) -> Result<Self> {
        let mut b = BUSY.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, now)) = b.as_ref() {
            bail!("already busy: {now}");
        }
        *b = Some((area, what.to_string()));
        Ok(BusyGuard)
    }
}

/// Change the text of the work running now (its guard must be held).
pub fn set_busy(what: &str) {
    if let Some((_, now)) = BUSY.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        *now = what.to_string();
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        *BUSY.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Group `beet missing` rows into albums, keeping beets' order (albums in
/// library order, tracks by disc and number).
pub fn group(rows: Vec<MissingRow>) -> Vec<IncompleteAlbum> {
    let mut albums: Vec<IncompleteAlbum> = Vec::new();
    for r in rows {
        let track = MissingTrack {
            disc: r.disc,
            track: r.track,
            title: r.title,
            artist: r.artist,
            recording_mbid: r.recording_mbid,
            length_secs: r.length_secs,
            note: None,
        };
        match albums.iter_mut().find(|a| a.album_id == r.album_id) {
            Some(a) => a.missing.push(track),
            None => albums.push(IncompleteAlbum {
                album_id: r.album_id,
                release_mbid: r.release_mbid,
                release_group_mbid: r.release_group_mbid,
                albumartist: r.albumartist,
                album: r.album,
                year: r.year,
                missing: vec![track],
                tried_at: None,
            attempts: 0,
            last_error: None,
            }),
        }
    }
    for a in &mut albums {
        a.missing.sort_by_key(|t| (t.disc, t.track));
    }
    albums
}

/// Read the cache; a missing file is an empty, never-scanned cache.
pub fn load(path: &Path) -> Result<Cache> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Cache::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Re-read the cache, change it with `f`, and write it back.
pub fn update(path: &Path, f: impl FnOnce(&mut Cache)) -> Result<()> {
    let _one = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut cache = load(path)?;
    f(&mut cache);
    let json = serde_json::to_string_pretty(&cache)?;
    std::fs::write(path, json).with_context(|| format!("writing {}", path.display()))
}

/// Scan the whole library and replace the cache. Albums keep the notes
/// from earlier fetches for tracks that are still missing.
/// Beets itself is brought up to date first ([`libscan`]; `skip` is its
/// protected folders).
pub async fn scan(beets: &Beets, path: &Path, skip: Option<&[PathBuf]>) -> Result<Cache> {
    no_unfinished_merge(path)?;
    let _busy = BusyGuard::claim(Area::Incomplete, "scanning the library for incomplete albums")?;
    logi!("Updating beets: deleted, changed and new files");
    libscan::refresh(beets, None, skip).await?;
    logi!("Scanning the beets library for albums with missing tracks (asks MusicBrainz about each short album; this can take a while)");
    let rows = beets
        .clone()
        .with_timeout(SCAN_TIMEOUT)
        .missing_tracks(None)
        .await?;
    let (library_albums, with_mbid) = beets.album_counts().await?;
    let mut albums = group(rows);
    let old = load(path).unwrap_or_default();
    for a in &mut albums {
        let before = old
            .albums
            .iter()
            .find(|o| o.album_id == a.album_id && o.release_mbid == a.release_mbid)
            .or_else(|| old.albums.iter().find(|o| o.release_mbid == a.release_mbid));
        keep_notes(a, before);
    }
    let now = crate::runner::now();
    update(path, |c| {
        c.scanned_at = Some(now);
        c.albums = albums;
        c.library_albums = Some(library_albums);
        c.with_mbid = Some(with_mbid);
    })?;
    let cache = load(path)?;
    logi!(
        "Scan done: {} album(s) with {} missing track(s). Beets has {library_albums} album(s), {with_mbid} with a MusicBrainz id (only those can be checked)",
        cache.albums.len(),
        cache.albums.iter().map(|a| a.missing.len()).sum::<usize>()
    );
    Ok(cache)
}

/// Refuse while a merge is waiting to be resumed: it still expects its files
/// where they were. `state` is any state file beside the merge's.
pub fn no_unfinished_merge(state: &Path) -> Result<()> {
    ensure!(
        albummerge::load(&albummerge::path_for(state))?.is_none(),
        "an album merge isn't finished; resume or discard it first"
    );
    Ok(())
}

/// Bring the album with beets id `album_id` up to date in beets, re-check it
/// and update its entry. Returns how many tracks it's missing. The time of the last full scan is
/// left alone.
pub async fn scan_one(
    beets: &Beets,
    path: &Path,
    album_id: u64,
    name: &str,
    skip: Option<&[PathBuf]>,
) -> Result<usize> {
    no_unfinished_merge(path)?;
    let _busy = BusyGuard::claim(Area::Albums, &format!("scanning {name}"))?;
    let release = beets
        .rows(true, &["mb_albumid"], &format!("id:{album_id}"))
        .await?
        .first()
        .and_then(|r| albummerge::opt(r, "mb_albumid"));
    libscan::refresh(beets, Some(album_id), skip).await?;
    let mut id = Some(album_id);
    if beets.album_name(album_id).await?.is_none() {
        // Gone, or under a new id after songs were merged in.
        id = match &release {
            Some(r) => beets
                .rows(true, &["id"], &format!("mb_albumid:{r}"))
                .await?
                .first()
                .and_then(|r| albummerge::get(r, "id").parse().ok()),
            None => None,
        };
        update(path, |c| match id {
            Some(new) => follow(c, album_id, new),
            None => c.albums.retain(|a| a.album_id != album_id),
        })?;
    }
    let Some(id) = id else {
        logi!("Scanned {name}: its files are gone, so beets forgot it");
        return Ok(0);
    };
    let n = rescan_album(beets, path, id).await?;
    match n {
        0 if release.is_none() => {
            logi!("Scanned {name}: it has no MusicBrainz release, so missing songs can't be checked")
        }
        0 => logi!("Scanned {name}: complete"),
        n => logi!("Scanned {name}: {n} missing track(s)"),
    }
    Ok(n)
}

/// Move an entry to the album's new beets id.
fn follow(c: &mut Cache, old: u64, new: u64) {
    if c.albums.iter().any(|a| a.album_id == new) {
        c.albums.retain(|a| a.album_id != old);
    }
    for a in c.albums.iter_mut().filter(|a| a.album_id == old) {
        a.album_id = new;
    }
}

/// [`scan_one`]'s missing check, for callers already holding the busy slot.
pub async fn rescan_album(beets: &Beets, path: &Path, album_id: u64) -> Result<usize> {
    let rows = beets.missing_tracks(Some(&format!("id:{album_id}"))).await?;
    let found = group(rows).into_iter().find(|a| a.album_id == album_id);
    let n = found.as_ref().map_or(0, |a| a.missing.len());
    update(path, |c| store_scanned(c, album_id, found))?;
    Ok(n)
}

/// Put a freshly scanned album in the cache in place of its old entry (kept
/// notes included), add it when it's new, or drop it when it's complete.
pub(crate) fn store_scanned(c: &mut Cache, album_id: u64, found: Option<IncompleteAlbum>) {
    let pos = c.albums.iter().position(|a| a.album_id == album_id);
    match (found, pos) {
        (Some(mut a), Some(p)) => {
            keep_notes(&mut a, Some(&c.albums[p]));
            c.albums[p] = a;
        }
        (Some(a), None) => c.albums.push(a),
        (None, Some(p)) => {
            c.albums.remove(p);
        }
        (None, None) => {}
    }
}

/// Copy the fetch attempts and per-track notes from an earlier entry for the same album.
fn keep_notes(a: &mut IncompleteAlbum, old: Option<&IncompleteAlbum>) {
    let Some(old) = old else { return };
    a.tried_at = old.tried_at;
    a.attempts = old.attempts;
    a.last_error = old.last_error.clone();
    for t in &mut a.missing {
        t.note = old
            .missing
            .iter()
            .find(|o| o.recording_mbid == t.recording_mbid)
            .and_then(|o| o.note.clone());
    }
}

/// Notes for an album re-checked after a fill of `tried` (its tracks lined up
/// with `states`): tried tracks get the fill's reason, or none once it got
/// them; tracks that weren't tried keep their note from `before`.
fn note_fill(
    a: &mut IncompleteAlbum,
    before: Option<&IncompleteAlbum>,
    tried: &IncompleteAlbum,
    states: &[TrackState],
    now: u64,
) {
    keep_notes(a, before);
    a.tried_at = Some(now);
    for t in &mut a.missing {
        let Some(i) = tried
            .missing
            .iter()
            .position(|o| o.recording_mbid == t.recording_mbid)
        else {
            continue;
        };
        t.note = match states.get(i) {
            Some(TrackState::Missing(why)) => Some(why.clone()),
            Some(TrackState::NeedsReview(id)) => {
                Some(format!("waiting in the review folder (id {id})"))
            }
            _ => None,
        };
    }
}

/// What a fetch of `albums` is doing, for the page's status card.
fn fetch_label(albums: &[IncompleteAlbum]) -> String {
    match albums {
        [a] => format!("fetching missing tracks for {} - {}", a.albumartist, a.album),
        _ => format!("fetching missing tracks for {} albums", albums.len()),
    }
}

/// Fill the albums with these beets ids, `max_parallel` at a time, then
/// re-check each with beets and update its cache entry (dropped once
/// complete). Ignored songs are left out. Ids not in the cache are an error.
pub async fn fetch(dl: &DownloadConfig, path: &Path, ids: &[u64], timeout: Duration) -> Result<()> {
    let cache = load(path)?;
    let mut albums = Vec::new();
    for id in ids {
        match cache.albums.iter().find(|a| a.album_id == *id) {
            Some(a) => albums.push(a.clone()),
            None => bail!("no incomplete album with id {id} in the last scan; run `jspf-sync incomplete --rescan`"),
        }
    }
    if albums.is_empty() {
        return Ok(());
    }
    let ignored = Ignored::load(&ignored::path_for(path))?;
    let albums: Vec<_> = albums.iter().filter_map(|a| ignored.wanted(a)).collect();
    ensure!(!albums.is_empty(), "every missing song there is ignored");
    let what = fetch_label(&albums);
    fill(dl, path, albums, &what, timeout).await
}

/// The album with beets id `id`, cut down to just its missing track with
/// MusicBrainz recording id `recording_mbid`, as a one-track fetch target.
pub fn only_track(cache: &Cache, id: u64, recording_mbid: &str) -> Result<IncompleteAlbum> {
    let Some(album) = cache.albums.iter().find(|a| a.album_id == id) else {
        bail!("no incomplete album with id {id} in the last scan; run `jspf-sync incomplete --rescan`");
    };
    let mut one = album.clone();
    one.missing.retain(|t| t.recording_mbid == recording_mbid);
    if one.missing.is_empty() {
        bail!(
            "{} - {} isn't missing a track with recording id {recording_mbid}",
            album.albumartist,
            album.album
        );
    }
    Ok(one)
}

/// Fetch just one missing track of one album, then re-check the album.
/// Notes on its other missing tracks are kept.
pub async fn fetch_track(
    dl: &DownloadConfig,
    path: &Path,
    id: u64,
    recording_mbid: &str,
    timeout: Duration,
) -> Result<()> {
    let album = only_track(&load(path)?, id, recording_mbid)?;
    let t = &album.missing[0];
    let what = format!(
        "fetching “{}” from {} - {}",
        t.title, album.albumartist, album.album
    );
    fill(dl, path, vec![album], &what, timeout).await
}

/// Fill `albums` (each holding just the missing tracks to try),
/// `max_parallel` at a time, then re-check each and update the cache.
async fn fill(
    dl: &DownloadConfig,
    path: &Path,
    albums: Vec<IncompleteAlbum>,
    what: &str,
    timeout: Duration,
) -> Result<()> {
    let _busy = BusyGuard::claim(Area::Incomplete, what)?;
    let ids: Vec<u64> = albums.iter().map(|a| a.album_id).collect();
    note_attempt(path, &ids)?;
    let (slskd, fetch) = match crate::sync::connect_slskd(dl, timeout).await {
        Ok(x) => x,
        Err(e) => {
            note_error(path, &ids, &format!("{e:#}"))?;
            return Err(e);
        }
    };
    let beets = dl.beets.beets();
    let ctx = albumfill::Ctx {
        slskd: &slskd,
        beets: &beets,
        fetch: &fetch,
        review_dir: &dl.beets.review_dir,
    };
    let ctx = &ctx;
    let beets = &beets;
    stream::iter(albums)
        .for_each_concurrent(dl.max_parallel.max(1), |album| async move {
            logi!(
                "Filling {} - {}: {} missing track(s)",
                album.albumartist,
                album.album,
                album.missing.len()
            );
            let states = albumfill::fill_release(ctx, &album.target(), albumfill::How::Search, &|_| {}).await;
            if let Err(e) = refresh(beets, path, &album, &states).await {
                if let Err(e) = note_error(path, &[album.album_id], &format!("{e:#}")) {
                    logw!("  saving why failed: {e:#}");
                }
                logw!(
                    "  [{} - {}] updating the incomplete list failed: {e:#}",
                    album.albumartist,
                    album.album
                );
            }
        })
        .await;
    Ok(())
}

/// Count a fetch attempt for these albums.
fn note_attempt(path: &Path, ids: &[u64]) -> Result<()> {
    let now = crate::runner::now();
    update(path, |c| {
        for a in c.albums.iter_mut().filter(|a| ids.contains(&a.album_id)) {
            // Older caches only know that it was tried.
            let before = a.attempts.max(a.tried_at.is_some().into());
            a.attempts = before + 1;
            a.tried_at = Some(now);
            a.last_error = None;
        }
    })
}

/// Save why a fetch of these albums stopped early.
fn note_error(path: &Path, ids: &[u64], why: &str) -> Result<()> {
    update(path, |c| {
        for a in c.albums.iter_mut().filter(|a| ids.contains(&a.album_id)) {
            a.last_error = Some(why.to_string());
        }
    })
}

/// Re-check one album with beets after a fill and store the result: the
/// still-missing tracks get the fill's reason as a note; a complete album
/// is dropped from the cache.
async fn refresh(
    beets: &Beets,
    path: &Path,
    album: &IncompleteAlbum,
    states: &[TrackState],
) -> Result<()> {
    let rows = beets
        .missing_tracks(Some(&format!("mb_albumid:{}", album.release_mbid)))
        .await?;
    let before = load(path)?
        .albums
        .into_iter()
        .find(|a| a.album_id == album.album_id);
    let mut now = pick_refreshed(group(rows), album);
    if let Some(a) = &mut now {
        note_fill(a, before.as_ref(), album, states, crate::runner::now());
        logi!(
            "  [{} - {}] still missing {} track(s)",
            a.albumartist,
            a.album,
            a.missing.len()
        );
    } else {
        logi!("  [{} - {}] album complete", album.albumartist, album.album);
    }
    update(path, |c| store_refreshed(c, album.album_id, now))
}

/// The re-checked entry for `album` among `albums` (beets' rows for its
/// release). A fill imports with `duplicate_action: merge`, and beets gives
/// the merged album a new id, so after matching the old id this falls back
/// to the same release. `None` means the album is complete.
fn pick_refreshed(
    albums: Vec<IncompleteAlbum>,
    album: &IncompleteAlbum,
) -> Option<IncompleteAlbum> {
    let pos = albums
        .iter()
        .position(|a| a.album_id == album.album_id)
        .or_else(|| {
            albums
                .iter()
                .position(|a| a.release_mbid == album.release_mbid)
        })?;
    albums.into_iter().nth(pos)
}

/// Put the re-checked album `now` in place of the entry with beets id
/// `old_id` (dropping it when complete). Any other entry already holding the
/// new id is removed so a merged album isn't listed twice.
fn store_refreshed(c: &mut Cache, old_id: u64, now: Option<IncompleteAlbum>) {
    if !c.albums.iter().any(|a| a.album_id == old_id) {
        return;
    }
    if let Some(a) = &now {
        c.albums
            .retain(|x| x.album_id == old_id || x.album_id != a.album_id);
    }
    let p = c
        .albums
        .iter()
        .position(|a| a.album_id == old_id)
        .expect("checked above");
    match now {
        Some(a) => c.albums[p] = a,
        None => {
            c.albums.remove(p);
        }
    }
}

/// Cache path beside the sync state file.
pub fn path_for(state_path: &Path) -> PathBuf {
    state_path.with_file_name(FILE_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_reason_says_why_nothing_is_listed() {
        let at = |n, m| Cache {
            library_albums: n,
            with_mbid: m,
            ..Cache::default()
        };
        assert!(empty_reason(&at(Some(0), Some(0))).starts_with("Beets has no albums"));
        assert!(empty_reason(&at(Some(5), Some(0))).contains("None of beets' 5"));
        assert!(empty_reason(&at(Some(5), Some(3))).contains("3 of beets' 5"));
        assert_eq!(
            empty_reason(&at(Some(5), Some(5))),
            "Every album with a MusicBrainz id is complete."
        );
        assert_eq!(
            empty_reason(&at(None, None)),
            "Every album with a MusicBrainz id is complete."
        );
    }

    fn row(album_id: u64, track: u32, title: &str) -> MissingRow {
        MissingRow {
            album_id,
            release_mbid: format!("rel{album_id}"),
            release_group_mbid: None,
            albumartist: "A".into(),
            album: format!("Album {album_id}"),
            year: Some(2000),
            disc: 1,
            track,
            recording_mbid: format!("rec-{album_id}-{track}"),
            artist: "A".into(),
            title: title.into(),
            length_secs: Some(100),
        }
    }

    #[test]
    fn groups_rows_by_album_sorted_by_track() {
        let albums = group(vec![row(2, 5, "e"), row(1, 3, "c"), row(2, 1, "a")]);
        assert_eq!(albums.len(), 2);
        assert_eq!(albums[0].album_id, 2);
        assert_eq!(
            albums[0]
                .missing
                .iter()
                .map(|t| t.track)
                .collect::<Vec<_>>(),
            vec![1, 5]
        );
        let t = albums[0].target();
        assert_eq!(t.release_mbid, "rel2");
        assert_eq!(t.tracks[0].mbid.as_deref(), Some("rec-2-1"));
        assert_eq!(t.tracks[0].album.as_deref(), Some("Album 2"));
    }

    #[test]
    fn cache_round_trips_and_keeps_notes() {
        let dir = std::env::temp_dir().join(format!("jspf-incomplete-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        assert_eq!(load(&path).unwrap(), Cache::default());
        let mut old = group(vec![row(1, 1, "a")]);
        old[0].missing[0].note = Some("not found on Soulseek".into());
        old[0].tried_at = Some(5);
        update(&path, |c| c.albums = old.clone()).unwrap();
        assert_eq!(load(&path).unwrap().albums, old);
        let mut new = group(vec![row(1, 1, "a"), row(1, 2, "b")]);
        keep_notes(&mut new[0], old.first());
        assert_eq!(new[0].tried_at, Some(5));
        assert_eq!(
            new[0].missing[0].note.as_deref(),
            Some("not found on Soulseek")
        );
        assert_eq!(new[0].missing[1].note, None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_track_cuts_an_album_to_one_track() {
        let cache = Cache {
            albums: group(vec![row(1, 1, "a"), row(1, 2, "b")]),
            ..Cache::default()
        };
        let one = only_track(&cache, 1, "rec-1-2").unwrap();
        assert_eq!(one.missing.len(), 1);
        assert_eq!(one.missing[0].title, "b");
        assert_eq!(one.target().tracks.len(), 1);
        assert!(only_track(&cache, 1, "rec-9-9")
            .unwrap_err()
            .to_string()
            .contains("isn't missing"));
        assert!(only_track(&cache, 7, "rec-1-1")
            .unwrap_err()
            .to_string()
            .contains("no incomplete album"));
    }

    #[test]
    fn one_track_fill_keeps_the_other_tracks_notes() {
        let mut before = group(vec![row(1, 1, "a"), row(1, 2, "b")]).remove(0);
        before.missing[0].note = Some("old a".into());
        before.missing[1].note = Some("old b".into());
        let tried = only_track(
            &Cache {
                albums: vec![before.clone()],
                ..Cache::default()
            },
            1,
            "rec-1-2",
        )
        .unwrap();
        let mut now = group(vec![row(1, 1, "a"), row(1, 2, "b")]).remove(0);
        note_fill(
            &mut now,
            Some(&before),
            &tried,
            &[TrackState::Missing("no results".into())],
            42,
        );
        assert_eq!(now.tried_at, Some(42));
        assert_eq!(now.missing[0].note.as_deref(), Some("old a"));
        assert_eq!(now.missing[1].note.as_deref(), Some("no results"));
    }

    #[test]
    fn refresh_follows_an_album_beets_merged_under_a_new_id() {
        let old = group(vec![row(1, 1, "a"), row(1, 2, "b")]).remove(0);
        // After merging one track in, beets lists the same release under id 9.
        let mut merged = group(vec![row(9, 2, "b")]).remove(0);
        merged.release_mbid = old.release_mbid.clone();
        let now = pick_refreshed(vec![merged.clone()], &old).expect("still incomplete");
        assert_eq!(now.album_id, 9);
        let mut cache = Cache {
            albums: vec![group(vec![row(5, 1, "x")]).remove(0), old.clone()],
            ..Cache::default()
        };
        store_refreshed(&mut cache, 1, Some(now));
        assert_eq!(
            cache.albums.iter().map(|a| a.album_id).collect::<Vec<_>>(),
            vec![5, 9]
        );
        assert_eq!(cache.albums[1].missing.len(), 1);
        assert!(pick_refreshed(vec![], &old).is_none());
        store_refreshed(&mut cache, 9, None);
        assert_eq!(cache.albums.len(), 1);
    }

    #[test]
    fn busy_guard_refuses_a_second_job() {
        let g = BusyGuard::claim(Area::Albums, "one").unwrap();
        assert_eq!(busy().as_deref(), Some("one"));
        assert!(BusyGuard::claim(Area::Incomplete, "two").is_err());
        drop(g);
        assert!(busy().is_none());
    }

    /// An album entry with one missing track.
    fn entry(id: u64, name: &str) -> IncompleteAlbum {
        IncompleteAlbum {
            album_id: id,
            release_mbid: "rel".into(),
            release_group_mbid: None,
            albumartist: "Artist".into(),
            album: name.into(),
            year: None,
            missing: vec![MissingTrack {
                disc: 1,
                track: 2,
                title: "Two".into(),
                artist: "Artist".into(),
                recording_mbid: "rec".into(),
                length_secs: None,
                note: None,
            }],
            tried_at: None,
            attempts: 0,
            last_error: None,
        }
    }

    #[test]
    fn scanning_one_album_updates_only_its_entry() {
        let mut old = entry(1, "Old");
        old.missing[0].note = Some("not found".into());
        let mut c = Cache {
            scanned_at: Some(5),
            albums: vec![old, entry(2, "Other")],
            ..Cache::default()
        };
        store_scanned(&mut c, 1, Some(entry(1, "New")));
        assert_eq!(c.albums[0].album, "New");
        assert_eq!(c.albums[0].missing[0].note.as_deref(), Some("not found"));
        store_scanned(&mut c, 3, Some(entry(3, "Added")));
        store_scanned(&mut c, 1, None);
        let ids: Vec<u64> = c.albums.iter().map(|a| a.album_id).collect();
        assert_eq!((ids, c.scanned_at), (vec![2, 3], Some(5)));
    }

    #[test]
    fn attempts_are_counted_and_kept() {
        let dir = std::env::temp_dir().join(format!("jspf-attempts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        // A cache from before attempts were counted.
        let mut old = serde_json::to_value(Cache { albums: vec![entry(1, "A"), entry(2, "B")], ..Cache::default() }).unwrap();
        old["albums"][0]["tried_at"] = 5.into();
        std::fs::write(&path, old.to_string()).unwrap();
        note_attempt(&path, &[1]).unwrap();
        note_error(&path, &[1], "slskd is down").unwrap();
        let c = load(&path).unwrap();
        assert_eq!((c.albums[0].attempts, c.albums[1].attempts), (2, 0));
        assert!(c.albums[0].tried_at > Some(5) && c.albums[1].tried_at.is_none());
        let mut fresh = entry(1, "A");
        note_fill(&mut fresh, Some(&c.albums[0]), &c.albums[0], &[], 9);
        assert_eq!(fresh.attempts, 2, "counted once per fetch");
        assert_eq!(fresh.last_error.as_deref(), Some("slskd is down"));
        note_attempt(&path, &[1]).unwrap();
        assert_eq!(load(&path).unwrap().albums[0].last_error, None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_entry_follows_its_album_to_a_new_id() {
        let mut c = Cache { albums: vec![entry(1, "A"), entry(2, "B")], ..Cache::default() };
        follow(&mut c, 1, 9);
        follow(&mut c, 2, 9);
        assert_eq!(c.albums.iter().map(|a| a.album_id).collect::<Vec<_>>(), [9]);
    }

    #[test]
    fn fetch_label_names_a_single_album() {
        assert_eq!(
            fetch_label(&[entry(1, "LP")]),
            "fetching missing tracks for Artist - LP"
        );
        assert_eq!(
            fetch_label(&[entry(1, "LP"), entry(2, "EP")]),
            "fetching missing tracks for 2 albums"
        );
    }
}
