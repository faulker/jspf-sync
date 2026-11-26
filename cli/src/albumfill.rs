//! Fill in the tracks of one MusicBrainz release: shared by the incomplete
//! albums list and album jobs.
//!
//! For the tracks beets doesn't have yet, it downloads the album folder
//! through slskd (only the missing files when beets already has part of the
//! album), imports it pinned to the release (`Beets::import_release`, which
//! merges into the existing album), then tries each track still missing on
//! its own the same way. What beets has afterwards is the result.
//!
//! Before each import the downloaded files are moved into a fresh staging
//! folder (album mode imports whole folders, and the download folder can
//! hold leftovers from earlier attempts) and each file known to be a wanted
//! track gets that track's MusicBrainz recording and release ids written
//! into it (`mbtags`), so beets files it as exactly that track.

use crate::active::{self, About, AlbumRef, Entry, Outcome};
use crate::beets::{self, Beets, ImportMode, ImportResult, IMPORT_LOCK};
use crate::download::{self, FetchOpts, FetchResult};
use crate::mbtags;
use crate::slskd::Slskd;
use jspf_sync_core::jspf::WantedTrack;
use jspf_sync_core::musicbrainz::Release;
use jspf_sync_core::slskd_api::{self as api, File};
use rand::distributions::{Alphanumeric, DistString};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// A release to fill: its id, names, and the tracks wanted from it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Target {
    pub release_mbid: String,
    pub albumartist: String,
    pub album: String,
    /// Each track with its recording id in `mbid`.
    pub tracks: Vec<WantedTrack>,
}

/// Where one track of a fill stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "detail", rename_all = "snake_case")]
pub enum TrackState {
    /// Not looked at yet.
    Waiting,
    /// A download or import for it is running.
    Fetching,
    InLibrary,
    /// Still not in the library; the text says why.
    Missing(String),
    /// Downloaded, but beets found no close match; the review item id.
    NeedsReview(String),
}

impl TrackState {
    /// Short tag for lists.
    pub fn tag(&self) -> &'static str {
        match self {
            TrackState::Waiting => "waiting",
            TrackState::Fetching => "fetching",
            TrackState::InLibrary => "in library",
            TrackState::Missing(_) => "missing",
            TrackState::NeedsReview(_) => "needs review",
        }
    }
}

/// What a fill needs: slskd, beets and the review folder.
pub struct Ctx<'a> {
    pub slskd: &'a Slskd,
    pub beets: &'a Beets,
    pub fetch: &'a FetchOpts,
    pub review_dir: &'a Path,
}

/// Files the user picked from a Soulseek search, all from one peer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pick {
    pub username: String,
    pub files: Vec<PickedFile>,
}

/// One picked file and the recording the user says it is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PickedFile {
    pub file: File,
    pub recording: String,
}

/// Where a fill gets its files.
#[derive(Debug, Clone, Copy)]
pub enum How<'a> {
    /// Search for the album folder, then for each track still missing.
    Search,
    /// Search for each track on its own, never for whole folders.
    Song,
    /// Take only the files the user picked, as tracks of this release.
    Picked(&'a Pick, &'a Release),
}

/// Reason when an import went through but the track still isn't there.
const NOT_AS_TRACK: &str = "beets imported the file but not as this track";

/// Reason stored with review items beets couldn't match.
const NO_MATCH: &str = "no close beets match for the release";

/// The recording ids (lowercased) beets has on `release`.
async fn have(beets: &Beets, release: &str) -> anyhow::Result<HashSet<String>> {
    Ok(beets
        .release_recordings(release)
        .await?
        .into_iter()
        .map(|m| m.to_lowercase())
        .collect())
}

/// List a fetch of some of `target`'s tracks.
fn start(target: &Target, label: &str, tracks: &[WantedTrack]) -> std::sync::Arc<Entry> {
    let about = About {
        album: Some(AlbumRef {
            artist: target.albumartist.clone(),
            title: target.album.clone(),
        }),
        item: None,
    };
    active::start_about(label, Some(&target.release_mbid), tracks, about)
}

/// Lowercased recording id of a target track.
fn rec(t: &WantedTrack) -> String {
    t.mbid.as_deref().unwrap_or_default().trim().to_lowercase()
}

/// Which wanted track each downloaded file is (by index into `wanted`),
/// from the remote file names. One file fetched for one track is that
/// track; otherwise titles are matched like `files_for_tracks` does.
fn pair_downloads(remote_files: &[String], wanted: &[WantedTrack]) -> Vec<Option<usize>> {
    if wanted.len() == 1 && remote_files.len() == 1 {
        return vec![Some(0)];
    }
    let files: Vec<File> = remote_files
        .iter()
        .map(|f| File {
            filename: f.clone(),
            ..File::default()
        })
        .collect();
    let mut out = vec![None; files.len()];
    for (f, w) in api::pair_files_with_tracks(&files, wanted) {
        out[f] = Some(w);
    }
    out
}

/// Move `paths` into a new, empty folder under `downloads_dir`, so beets'
/// album import (which takes whole folders) sees only these files. Returns
/// the folder and the staged paths, in order.
pub(crate) fn stage(
    paths: &[PathBuf],
    downloads_dir: &Path,
) -> anyhow::Result<(PathBuf, Vec<PathBuf>)> {
    use anyhow::Context;
    // Remote names come from Soulseek peers, so never move (or tag) a file
    // that resolves outside the downloads folder.
    let root = downloads_dir
        .canonicalize()
        .with_context(|| format!("resolving {}", downloads_dir.display()))?;
    for p in paths {
        let real = p
            .canonicalize()
            .with_context(|| format!("resolving {}", p.display()))?;
        if !real.starts_with(&root) || real == root {
            anyhow::bail!(
                "{} is outside {}; not staging it",
                p.display(),
                root.display()
            );
        }
    }
    let dir = downloads_dir.join(format!(
        "jspf-fill-{}-{}",
        std::process::id(),
        Alphanumeric.sample_string(&mut rand::thread_rng(), 8)
    ));
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut staged = Vec::new();
    for (i, p) in paths.iter().enumerate() {
        let name = p
            .file_name()
            .with_context(|| format!("{} has no file name", p.display()))?;
        let mut to = dir.join(name);
        if to.exists() {
            to = dir.join(format!("{i}-{}", name.to_string_lossy()));
        }
        if let Err(e) = std::fs::rename(p, &to) {
            unstage(&dir, &staged, paths);
            return Err(e).with_context(|| format!("moving {} to {}", p.display(), to.display()));
        }
        staged.push(to);
    }
    Ok((dir, staged))
}

/// Move staged files beets left behind back to where they were downloaded,
/// then remove the staging folder, and the download folders of files beets
/// took, when they're empty (beets would have pruned those itself).
pub(crate) fn unstage(dir: &Path, staged: &[PathBuf], original: &[PathBuf]) {
    for (from, to) in staged.iter().zip(original) {
        if from.exists() {
            if let Err(e) = std::fs::rename(from, to) {
                logw!(
                    "  could not move {} back to {}: {e}",
                    from.display(),
                    to.display()
                );
            }
        } else if let Some(parent) = to.parent().filter(|p| Some(*p) != dir.parent()) {
            let _ = std::fs::remove_dir(parent);
        }
    }
    let _ = std::fs::remove_dir(dir);
}

/// Download with `fetched`, import pinned to the release, and handle the
/// outcome like a playlist sync does. `wanted` are the tracks the download
/// was for: files paired with one get its MusicBrainz ids written first.
/// Returns why it failed, or the review id when beets couldn't match it;
/// `Ok(())` once beets took the files (or already had them).
async fn import_fetched(
    ctx: &Ctx<'_>,
    target: &Target,
    label: &str,
    entry: &Entry,
    fetched: FetchResult,
    review_wanted: &WantedTrack,
    wanted: &[WantedTrack],
) -> Result<(), TrackState> {
    let (paths, remote_files) = downloaded(label, entry, fetched)?;
    entry.importing();
    let imported = {
        let _one_at_a_time = IMPORT_LOCK.lock().await;
        let staging = stage(&paths, &ctx.fetch.downloads_dir)
            .map_err(|e| logw!("  [{label}] could not stage the download, importing it in place without writing MusicBrainz ids: {e:#}"))
            .ok();
        let files = staging.as_ref().map_or(&paths, |(_, staged)| staged);
        let tag_files: &[PathBuf] = staging.as_ref().map_or(&[], |(_, staged)| staged);
        for (file, w) in tag_files.iter().zip(pair_downloads(&remote_files, wanted)) {
            let Some(t) = w.map(|i| &wanted[i]) else {
                continue;
            };
            let ids = mbtags::Ids {
                release_mbid: &target.release_mbid,
                album: &target.album,
                albumartist: &target.albumartist,
                track: t,
            };
            match mbtags::write(file, &ids) {
                Ok(()) => logi!(
                    "  [{label}] tagged {} as “{}” (recording {})",
                    file.file_name().unwrap_or_default().to_string_lossy(),
                    t.title,
                    t.mbid.as_deref().unwrap_or("?")
                ),
                Err(e) => logw!("  [{label}] could not write MusicBrainz ids, beets will match on its own: {e:#}"),
            }
        }
        let result = ctx.beets.import_release(files, &target.release_mbid).await;
        if let Some((dir, staged)) = &staging {
            unstage(dir, staged, &paths);
        }
        result
    };
    settle(ctx, target, label, entry, imported, &paths, review_wanted)
}

/// The local paths and remote names of a finished download, or why there are
/// none.
fn downloaded(
    label: &str,
    entry: &Entry,
    fetched: FetchResult,
) -> Result<(Vec<PathBuf>, Vec<String>), TrackState> {
    let result = match fetched {
        FetchResult::Downloaded {
            local_paths,
            username,
            remote_files,
        } => {
            logi!(
                "  [{label}] downloaded {} file(s) from {username}",
                local_paths.len()
            );
            Ok((local_paths, remote_files))
        }
        FetchResult::NoResults => {
            logw!("  [{label}] not found on Soulseek");
            Err(TrackState::Missing(active::NOT_FOUND.into()))
        }
        FetchResult::Failed(why) => {
            logw!("  [{label}] download failed: {why}");
            Err(TrackState::Missing(format!("download failed: {why}")))
        }
    };
    if let Err(state) = &result {
        note_end(entry, state);
    }
    result
}

/// Note a track's final state as how its download ended.
fn note_end(entry: &Entry, state: &TrackState) {
    match state {
        TrackState::Missing(why) => entry.finish(Outcome::Failed, Some(why)),
        TrackState::NeedsReview(id) => entry.finish(Outcome::Review, Some(id)),
        // `settle` already told an import from a duplicate.
        TrackState::InLibrary | TrackState::Waiting | TrackState::Fetching => {}
    }
}

/// Handle what beets made of a download: duplicates are deleted, and files
/// it couldn't match go to the review folder.
fn settle(
    ctx: &Ctx<'_>,
    target: &Target,
    label: &str,
    entry: &Entry,
    imported: anyhow::Result<ImportResult>,
    paths: &[PathBuf],
    review_wanted: &WantedTrack,
) -> Result<(), TrackState> {
    let outcome = match &imported {
        Ok(ImportResult::Duplicate) => Outcome::Duplicate,
        _ => Outcome::Imported,
    };
    let result = match imported {
        Ok(ImportResult::Imported) => {
            logi!("  [{label}] imported by beets");
            Ok(())
        }
        Ok(ImportResult::Duplicate) => {
            if let Err(e) = download::remove_download(paths, &ctx.fetch.downloads_dir) {
                logw!("  [{label}] beets already has it; could not delete the download: {e:#}");
            } else {
                logi!("  [{label}] beets already has it; deleted the duplicate download");
            }
            Ok(())
        }
        Ok(ImportResult::NoMatch) => match beets::move_to_review(
            ctx.review_dir,
            review_wanted,
            ImportMode::Album,
            Some(&target.release_mbid),
            paths,
            NO_MATCH,
            beets::ReviewFor {
                playlist: None,
                album: Some(&format!("{} - {}", target.albumartist, target.album)),
            },
        ) {
            Ok(item) => {
                logi!(
                    "  [{label}] {NO_MATCH}; moved to the review folder (id {})",
                    item.id
                );
                Err(TrackState::NeedsReview(item.id))
            }
            Err(e) => Err(TrackState::Missing(format!(
                "{NO_MATCH}, and moving it to the review folder failed: {e:#}"
            ))),
        },
        Ok(ImportResult::Failed(msg)) => {
            logw!("  [{label}] beets import failed, files left in place: {msg}");
            Err(TrackState::Missing(format!("beets import failed: {msg}")))
        }
        Err(e) => {
            logw!("  [{label}] beets import failed, files left in place: {e:#}");
            Err(TrackState::Missing(format!("{e:#}")))
        }
    };
    match &result {
        Ok(()) => entry.finish(outcome, None),
        Err(state) => note_end(entry, state),
    }
    result
}

/// Download the picked files of the `missing` tracks, retag them as those
/// tracks of `release`, and import them accepting any match score, since the
/// user said what they are. Returns why it failed, if it did.
async fn fill_picked(
    ctx: &Ctx<'_>,
    target: &Target,
    pick: &Pick,
    release: &Release,
    missing: &[usize],
) -> Option<TrackState> {
    let mut files: Vec<File> = Vec::new();
    let mut recordings: Vec<String> = Vec::new();
    let mut wanted: Vec<WantedTrack> = Vec::new();
    for p in &pick.files {
        let Some(i) = missing
            .iter()
            .find(|i| rec(&target.tracks[**i]).eq_ignore_ascii_case(&p.recording))
        else {
            continue;
        };
        files.push(p.file.clone());
        recordings.push(p.recording.clone());
        wanted.push(target.tracks[*i].clone());
    }
    let first = wanted.first()?.clone();
    let label = match &wanted[..] {
        [t] => format!("{} - {}", t.artist, t.title),
        _ => format!("{} - {} (picked files)", target.albumartist, target.album),
    };
    if let Err(e) = ctx.beets.no_other_edition(release).await {
        logw!("  [{label}] {e:#}");
        return Some(TrackState::Missing(format!("{e:#}")));
    }
    let entry = start(target, &label, &wanted);
    let opts = ctx.fetch.tracked(&entry);
    let fetched =
        download::fetch_picked(ctx.slskd, &pick.username, &files, &recordings, &opts).await;
    let (paths, _) = match downloaded(&label, &entry, fetched) {
        Ok(x) => x,
        Err(e) => return Some(e),
    };
    entry.importing();
    let imported = async {
        let _one_at_a_time = IMPORT_LOCK.lock().await;
        let (dir, staged) = stage(&paths, &ctx.fetch.downloads_dir)?;
        let tagged = staged.iter().zip(&recordings).try_for_each(|(file, r)| {
            let track = release
                .tracks
                .iter()
                .find(|t| t.recording_mbid.eq_ignore_ascii_case(r))
                .ok_or_else(|| anyhow::anyhow!("recording {r} isn't on the release"))?;
            mbtags::force(file, release, track)
        });
        let result = match tagged {
            Ok(()) => {
                ctx.beets
                    .import_trusted(&staged, ImportMode::Album, &release.mbid)
                    .await
            }
            Err(e) => Err(e),
        };
        unstage(&dir, &staged, &paths);
        result
    }
    .await;
    let review_wanted = match &wanted[..] {
        [_] => first,
        _ => album_wanted(target, &first),
    };
    let err = settle(
        ctx,
        target,
        &label,
        &entry,
        imported,
        &paths,
        &review_wanted,
    )
    .err();
    if let Ok(lib) = have(ctx.beets, &target.release_mbid).await {
        entry.landed(&lib);
        if err.is_none() && !recordings.iter().any(|r| lib.contains(&r.to_lowercase())) {
            entry.finish(Outcome::Failed, Some(NOT_AS_TRACK));
        }
    }
    err
}

/// What an album's folder is searched and reviewed as.
fn album_wanted(target: &Target, first: &WantedTrack) -> WantedTrack {
    WantedTrack {
        title: first.title.clone(),
        artist: target.albumartist.clone(),
        album: Some(target.album.clone()),
        duration_secs: None,
        mbid: Some(target.release_mbid.clone()),
    }
}

/// Fill `target`: every track beets doesn't have is downloaded and imported
/// (album folder first, then track by track). `progress` gets the states
/// after each step, aligned with `target.tracks`. Returns the final states.
/// `how` can narrow that to single tracks or to files the user picked.
pub async fn fill_release(
    ctx: &Ctx<'_>,
    target: &Target,
    how: How<'_>,
    progress: &(dyn Fn(&[TrackState]) + Sync),
) -> Vec<TrackState> {
    let n = target.tracks.len();
    let mut states = vec![TrackState::Waiting; n];
    let set_from = |states: &mut Vec<TrackState>, lib: &HashSet<String>| {
        for (s, t) in states.iter_mut().zip(&target.tracks) {
            if lib.contains(&rec(t)) {
                *s = TrackState::InLibrary;
            }
        }
    };
    let lib = match have(ctx.beets, &target.release_mbid).await {
        Ok(l) => l,
        Err(e) => {
            let why = format!("checking beets failed: {e:#}");
            logw!("  [{} - {}] {why}", target.albumartist, target.album);
            return vec![TrackState::Missing(why); n];
        }
    };
    set_from(&mut states, &lib);
    let missing: Vec<usize> = (0..n)
        .filter(|i| states[*i] != TrackState::InLibrary)
        .collect();
    if missing.is_empty() {
        progress(&states);
        return states;
    }
    for i in &missing {
        states[*i] = TrackState::Fetching;
    }
    progress(&states);

    if let How::Picked(pick, release) = how {
        let err = fill_picked(ctx, target, pick, release, &missing).await;
        let lib = have(ctx.beets, &target.release_mbid).await.unwrap_or(lib);
        set_from(&mut states, &lib);
        for i in missing {
            if states[i] == TrackState::InLibrary {
                continue;
            }
            let picked = pick
                .files
                .iter()
                .any(|f| f.recording.eq_ignore_ascii_case(&rec(&target.tracks[i])));
            states[i] = match &err {
                _ if !picked => TrackState::Missing("no file was picked for it".into()),
                Some(e) => e.clone(),
                None => TrackState::Missing(NOT_AS_TRACK.into()),
            };
        }
        progress(&states);
        return states;
    }

    if !matches!(how, How::Song) {
        // The album folder: only the missing files when beets has some already.
        let album_label = format!("{} - {} (album)", target.albumartist, target.album);
        let first = &target.tracks[missing[0]];
        let album_wanted = album_wanted(target, first);
        let only: Vec<WantedTrack> = if lib.is_empty() {
            Vec::new()
        } else {
            missing.iter().map(|i| target.tracks[*i].clone()).collect()
        };
        let wanted: Vec<WantedTrack> = missing.iter().map(|i| target.tracks[*i].clone()).collect();
        let entry = start(target, &album_label, &wanted);
        let fetched = download::fetch_album_tracks(
            ctx.slskd,
            &album_wanted,
            &only,
            &ctx.fetch.tracked(&entry),
        )
        .await;
        let album_err = import_fetched(
            ctx,
            target,
            &album_label,
            &entry,
            fetched,
            &album_wanted,
            &only,
        )
        .await
        .err();
        let lib = have(ctx.beets, &target.release_mbid).await.unwrap_or(lib);
        entry.landed(&lib);
        drop(entry);
        set_from(&mut states, &lib);
        if let Some(TrackState::NeedsReview(id)) = &album_err {
            // The folder is waiting for review; fetching the same tracks one by
            // one would most likely land there too.
            for s in states.iter_mut().filter(|s| **s == TrackState::Fetching) {
                *s = TrackState::NeedsReview(id.clone());
            }
            progress(&states);
            return states;
        }
        progress(&states);
    }

    // Whatever the folder didn't bring, one track at a time.
    for i in 0..n {
        if states[i] != TrackState::Fetching {
            continue;
        }
        let t = &target.tracks[i];
        let label = format!("{} - {}", t.artist, t.title);
        let entry = start(target, &label, std::slice::from_ref(t));
        let fetched = download::fetch_track(ctx.slskd, t, &ctx.fetch.tracked(&entry)).await;
        let err = import_fetched(
            ctx,
            target,
            &label,
            &entry,
            fetched,
            t,
            std::slice::from_ref(t),
        )
        .await
        .err();
        let lib = have(ctx.beets, &target.release_mbid)
            .await
            .unwrap_or_default();
        states[i] = if lib.contains(&rec(t)) {
            TrackState::InLibrary
        } else if let Some(e) = err {
            e
        } else {
            let elsewhere = ctx
                .beets
                .where_is_recording(&rec(t))
                .await
                .unwrap_or_default();
            let why = match elsewhere.first() {
                Some(place) => format!("beets filed the recording under another album: {place}"),
                None => "beets imported the file but not as this track (it matched another track of the release, or skipped it)".into(),
            };
            logw!("  [{label}] {why}");
            TrackState::Missing(why)
        };
        entry.landed(&lib);
        note_end(&entry, &states[i]);
        // Another track's file may have been matched to this release too.
        set_from(&mut states, &lib);
        progress(&states);
    }
    states
}

#[cfg(test)]
mod tests {
    use super::*;

    fn want(title: &str) -> WantedTrack {
        WantedTrack {
            title: title.into(),
            artist: "A".into(),
            album: Some("B".into()),
            duration_secs: None,
            mbid: Some(format!("rec-{title}")),
        }
    }

    #[test]
    fn downloads_pair_with_their_tracks() {
        // One file fetched for one track is that track, whatever it's called.
        assert_eq!(
            pair_downloads(&["@@u\\x\\track01.mp3".into()], &[want("Song")]),
            vec![Some(0)]
        );
        let files = vec![
            "@@u\\B\\03 - Gamma.flac".to_string(),
            "@@u\\B\\05 - Other.flac".to_string(),
            "@@u\\B\\01 - Alpha.flac".to_string(),
        ];
        assert_eq!(
            pair_downloads(&files, &[want("Alpha"), want("Gamma")]),
            vec![Some(1), None, Some(0)]
        );
        // A whole-album download with nothing wanted tags nothing.
        assert_eq!(pair_downloads(&files, &[]), vec![None, None, None]);
    }

    #[test]
    fn staging_moves_files_into_a_clean_folder_and_back() {
        let root = std::env::temp_dir().join(format!("jspf-stage-{}", std::process::id()));
        let folder = root.join("Album");
        std::fs::create_dir_all(&folder).unwrap();
        let wanted = folder.join("02 - Song.flac");
        std::fs::write(&wanted, b"x").unwrap();
        std::fs::write(folder.join("07 - leftover.flac"), b"y").unwrap();
        let (dir, staged) = stage(std::slice::from_ref(&wanted), &root).unwrap();
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "only the wanted file is staged"
        );
        assert!(!wanted.exists() && staged[0].exists());
        unstage(&dir, &staged, std::slice::from_ref(&wanted));
        assert!(wanted.exists() && !dir.exists());
        // Files beets took are not moved back; the empty folder still goes.
        let (dir, staged) = stage(std::slice::from_ref(&wanted), &root).unwrap();
        std::fs::remove_file(&staged[0]).unwrap();
        std::fs::remove_file(folder.join("07 - leftover.flac")).unwrap();
        unstage(&dir, &staged, std::slice::from_ref(&wanted));
        assert!(!wanted.exists() && !dir.exists());
        assert!(!folder.exists(), "the emptied download folder is pruned");
        assert!(root.exists(), "the downloads folder itself stays");
        let outside =
            std::env::temp_dir().join(format!("jspf-outside-{}.flac", std::process::id()));
        std::fs::write(&outside, b"z").unwrap();
        assert!(stage(std::slice::from_ref(&outside), &root)
            .unwrap_err()
            .to_string()
            .contains("outside"));
        assert!(
            outside.exists(),
            "a file outside the downloads folder is left alone"
        );
        std::fs::remove_file(&outside).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn states_serialize_with_a_tag_and_detail() {
        let v = serde_json::to_value(TrackState::Missing("x".into())).unwrap();
        assert_eq!(v, serde_json::json!({"state": "missing", "detail": "x"}));
        let v = serde_json::to_value(TrackState::InLibrary).unwrap();
        assert_eq!(v, serde_json::json!({"state": "in_library"}));
        assert_eq!(TrackState::NeedsReview("1".into()).tag(), "needs review");
    }
}
