//! Bring beets in line with the music folder: forget songs and albums whose
//! files were deleted, read changed files, and import what's new.
//!
//! The user's import settings apply, except that nothing here may delete
//! music beets already has. With `duplicate_action: remove`, beets deletes
//! every file of an album it finds again, so one stray song could wipe the
//! album. So folders without any of beets' files are imported with
//! [`beets_config::scan_config`] (duplicates are skipped), and a stray song
//! in an album's folder is only imported when it is one of the songs that
//! album is missing, merged in like a download would be. Anything else is
//! left where it is.

use crate::albumfill;
use crate::albummerge::LIBRARY_LOCK;
use crate::beets::{Beets, ImportResult, MissingRow, IMPORT_LOCK};
use crate::config::{BeetsConfig, DownloadConfig};
use crate::matcher::normalize_title;
use crate::mbtags;
use anyhow::{bail, ensure, Context, Result};
use jspf_sync_core::beets_config::Transfer;
use jspf_sync_core::jspf::WantedTrack;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::tag::{Accessor, ItemKey};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// How long one beets update or import may take.
const TIMEOUT: Duration = Duration::from_secs(6 * 3600);

/// Folders changed more recently than this may still be being copied.
const SETTLE: Duration = Duration::from_secs(300);

/// Files treated as music.
const AUDIO: &[&str] = &[
    "aac", "aif", "aiff", "alac", "ape", "dsf", "flac", "m4a", "mp3", "mpc", "ogg", "opus", "wav",
    "wma", "wv",
];

/// What a refresh did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Summary {
    /// Songs forgotten because their files are gone.
    pub removed: usize,
    /// Songs imported.
    pub imported: usize,
    /// Music files left alone.
    pub left: usize,
}

/// One of beets' songs.
struct Song {
    id: u64,
    album: Option<u64>,
    path: PathBuf,
    on_disk: bool,
}

/// Folders an import must never touch: slskd's downloads and the review
/// folder. `None` when the downloads folder can't be found out, so nothing
/// may be imported.
pub async fn protected(dl: Option<&DownloadConfig>, beets: &BeetsConfig) -> Option<Vec<PathBuf>> {
    let mut out = vec![beets.review_dir.clone()];
    if let Some(dl) = dl {
        match &dl.downloads_dir {
            Some(d) => out.push(d.clone()),
            None => {
                let found = async {
                    let slskd = crate::slskd::Slskd::new(&dl.slskd_url, &dl.slskd_api_key)?;
                    crate::slskd::default_downloads_dir(&slskd).await
                };
                match found.await {
                    Ok(d) => out.push(d),
                    Err(e) => {
                        logw!("slskd's downloads folder isn't known, so new files won't be imported: {e:#}");
                        return None;
                    }
                }
            }
        }
    }
    Some(out)
}

/// Every song beets has, and whether its file is there.
async fn songs(beets: &Beets) -> Result<Vec<Song>> {
    let rows = beets.rows(false, &["id", "album_id", "path"], "").await?;
    tokio::task::spawn_blocking(move || {
        rows.iter()
            .map(|r| {
                let get = |k: &str| r.get(k).map(String::as_str).unwrap_or_default();
                let path = PathBuf::from(get("path"));
                Ok(Song {
                    id: get("id").parse().context("reading beets' songs")?,
                    album: get("album_id").parse().ok(),
                    on_disk: path.is_file(),
                    path,
                })
            })
            .collect()
    })
    .await?
}

/// Refuse when missing files look like a drive that isn't mounted.
fn check_mounted(dir: &Path, songs: &[Song], whole: bool) -> Result<()> {
    let filled = std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_some());
    ensure!(
        filled,
        "the music folder {} is missing or empty, so nothing was changed. Is the drive mounted?",
        dir.display()
    );
    if songs.is_empty() {
        return Ok(());
    }
    let gone = songs.iter().filter(|s| !s.on_disk).count();
    ensure!(
        gone < songs.len(),
        "none of beets' files can be found, so nothing was changed. Is the music drive mounted?"
    );
    if whole && gone > 20 && gone * 4 > songs.len() {
        bail!(
            "{gone} of beets' {} songs have no file, so nothing was changed. If a drive isn't mounted, mount it. If they were really deleted, run `beet update` yourself.",
            songs.len()
        );
    }
    Ok(())
}

/// Bring beets in line with the music folder, or with one album's folders.
/// `skip` is [`protected`]; `None` imports nothing.
pub async fn refresh(
    beets: &Beets,
    album: Option<u64>,
    skip: Option<&[PathBuf]>,
) -> Result<Summary> {
    let Some(dir) = beets.music_dir()? else {
        logw!("The beets config sets no music folder (directory), so only missing songs are checked");
        return Ok(Summary::default());
    };
    let _library = LIBRARY_LOCK
        .try_lock()
        .ok()
        .context("a playlist sync is running; try again when it's done")?;
    let _one_at_a_time = IMPORT_LOCK.lock().await;
    let beets = beets.clone().with_timeout(TIMEOUT);
    let before = songs(&beets).await?;
    check_mounted(&dir, &before, album.is_none())?;
    // Noted before the update forgets deleted songs.
    let folders: BTreeSet<PathBuf> = before
        .iter()
        .filter(|s| album.is_some() && s.album == album)
        .filter_map(|s| s.path.parent().map(Path::to_path_buf))
        .collect();

    beets.update_files(album).await?;
    let now = songs(&beets).await?;
    let ids = |s: &[Song]| s.iter().map(|s| s.id).collect::<BTreeSet<_>>();
    let mut sum = Summary {
        removed: ids(&before).difference(&ids(&now)).count(),
        ..Summary::default()
    };
    let with_songs: HashSet<u64> = now.iter().filter_map(|s| s.album).collect();
    let empty: Vec<u64> = match album {
        Some(a) if beets.album_name(a).await?.is_some() => vec![a],
        Some(_) => Vec::new(),
        None => beets.albums().await?.iter().map(|a| a.album_id).collect(),
    };
    for id in empty.into_iter().filter(|id| !with_songs.contains(id)) {
        beets.forget_album(id).await?;
        logi!("  Forgot album {id}: it has no songs left");
    }

    match skip {
        Some(_) if now.is_empty() => {
            logw!("beets has no songs, so nothing is imported by a scan; run `beet import` once first");
        }
        Some(skip) => {
            let folders = album.map(|_| folders);
            if import_new(&beets, &dir, folders.clone(), skip, &now).await? {
                let after = songs(&beets).await?;
                sum.imported = ids(&after).difference(&ids(&now)).count();
                sum.left = look(&dir, folders, skip, &after).await?.files;
            }
        }
        None => {}
    }
    logi!(
        "Beets updated: {} song(s) forgotten, {} imported, {} new file(s) left alone",
        sum.removed,
        sum.imported,
        sum.left
    );
    Ok(sum)
}

/// New music found in the folder.
#[derive(Debug, Default, PartialEq)]
struct Found {
    /// Folders with none of beets' files anywhere in them.
    fresh: Vec<PathBuf>,
    /// New files next to beets' files, by folder.
    stray: BTreeMap<PathBuf, Vec<PathBuf>>,
    /// Files in folders that can't be imported on their own.
    left: Vec<PathBuf>,
    /// How many new files that is altogether.
    files: usize,
}

/// What one folder holds.
struct Node {
    /// It and everything below can be imported as a whole.
    clean: bool,
    audio: bool,
    /// Topmost importable folders below.
    fresh: Vec<PathBuf>,
}

/// Look through `dir`. Paths in `tracked` and `skip` are canonical, and so
/// must `dir` be. Hidden entries and links are never followed.
fn walk(
    dir: &Path,
    root: &Path,
    tracked: &HashSet<PathBuf>,
    skip: &[PathBuf],
    deep: bool,
    out: &mut Found,
) -> Result<Node> {
    let mut node = Node {
        clean: dir != root,
        audio: false,
        fresh: Vec::new(),
    };
    let (mut new, mut has_tracked, mut settling) = (Vec::new(), false, false);
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .collect::<std::io::Result<_>>()?;
    entries.sort_by_key(|e| e.file_name());
    let mut dirs = Vec::new();
    for e in entries {
        let (path, kind) = (e.path(), e.file_type()?);
        let hidden = e.file_name().to_string_lossy().starts_with('.');
        if kind.is_symlink() || (kind.is_dir() && (hidden || skip.contains(&path))) {
            node.clean = false;
        } else if kind.is_dir() {
            dirs.push(path);
        } else if !hidden {
            let changed = e.metadata()?.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            settling |= changed.elapsed().unwrap_or_default() < SETTLE;
            let ext = path.extension().unwrap_or_default().to_string_lossy();
            if tracked.contains(&path) {
                has_tracked = true;
            } else if AUDIO.contains(&ext.to_ascii_lowercase().as_str()) {
                new.push(path);
            }
        }
    }
    // beets retags files it imports, so only new files make a folder unsettled.
    let settling = settling && !new.is_empty();
    node.audio = !new.is_empty();
    out.files += new.len();
    node.clean &= !has_tracked && !settling;
    if deep {
        for d in dirs {
            let sub = walk(&d, root, tracked, skip, true, out)?;
            node.clean &= sub.clean;
            node.audio |= sub.audio;
            node.fresh.extend(sub.fresh);
        }
    }
    if node.clean && node.audio && deep {
        node.fresh = vec![dir.to_path_buf()];
    } else if !new.is_empty() {
        if has_tracked && !settling {
            out.stray.insert(dir.to_path_buf(), new);
        } else {
            out.left.extend(new);
        }
    }
    Ok(node)
}

/// Find new music under `root`, or directly in `folders`.
fn find(
    root: &Path,
    folders: Option<BTreeSet<PathBuf>>,
    skip: &[PathBuf],
    songs: Vec<PathBuf>,
) -> Result<Found> {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let root = canon(root);
    let skip: Vec<PathBuf> = skip.iter().map(|p| canon(p)).collect();
    let mut out = Found::default();
    let tracked: HashSet<PathBuf> = songs.iter().map(|p| canon(p)).collect();
    match folders {
        None if skip.iter().any(|s| root.starts_with(s)) => {
            logw!("The music folder is inside the downloads or review folder, so nothing is imported");
        }
        None => out.fresh = walk(&root, &root, &tracked, &skip, true, &mut out)?.fresh,
        Some(folders) => {
            for d in folders.iter().map(|d| canon(d)) {
                let inside = d.starts_with(&root) && !skip.iter().any(|s| d.starts_with(s));
                if inside && d.is_dir() {
                    walk(&d, &root, &tracked, &skip, false, &mut out)?;
                }
            }
        }
    }
    Ok(out)
}

/// [`find`] without blocking other work.
async fn look(
    root: &Path,
    folders: Option<BTreeSet<PathBuf>>,
    skip: &[PathBuf],
    songs: &[Song],
) -> Result<Found> {
    let paths = songs.iter().map(|s| s.path.clone()).collect();
    let (root, skip) = (root.to_path_buf(), skip.to_vec());
    tokio::task::spawn_blocking(move || find(&root, folders, &skip, paths)).await?
}

/// Import what [`find`] finds. Returns whether there was anything new.
async fn import_new(
    beets: &Beets,
    root: &Path,
    folders: Option<BTreeSet<PathBuf>>,
    skip: &[PathBuf],
    songs: &[Song],
) -> Result<bool> {
    let found = look(root, folders, skip, songs).await?;
    for f in &found.left {
        logi!("  Left {} alone: it's still changing, or its folder can't be imported on its own", f.display());
    }
    for dir in &found.fresh {
        logi!("  Importing {}", dir.display());
        match beets.import_folder(dir).await {
            Ok(0) => {}
            Ok(n) => logw!("  beets skipped {n} item(s) in {} (no close match, or already in the library)", dir.display()),
            Err(e) => logw!("  Importing {} failed: {e:#}", dir.display()),
        }
    }
    for (dir, files) in found.stray {
        if let Err(e) = import_stray(beets, root, &dir, files, songs).await {
            logw!("  New file(s) in {} left alone: {e:#}", dir.display());
        }
    }
    Ok(found.files > 0)
}

/// Import the new `files` in `dir` that its album is missing.
async fn import_stray(
    beets: &Beets,
    root: &Path,
    dir: &Path,
    files: Vec<PathBuf>,
    songs: &[Song],
) -> Result<()> {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let here: BTreeSet<Option<u64>> = songs
        .iter()
        .filter(|s| s.path.parent().is_some_and(|p| canon(p) == dir))
        .map(|s| s.album)
        .collect();
    let [Some(album)] = here.into_iter().collect::<Vec<_>>()[..] else {
        bail!("the folder doesn't belong to exactly one album");
    };
    ensure!(
        beets.transfer()? == Transfer::Move,
        "beets isn't set to move files"
    );
    let missing = beets.missing_tracks(Some(&format!("id:{album}"))).await?;
    let pairs = pair(
        files.into_iter().map(|f| (tags(&f), f)).collect(),
        &missing,
    );
    let Some((_, first)) = pairs.first() else {
        bail!("none of them is a song the album is missing");
    };
    let (release, name, artist) = (&first.release_mbid, &first.album, &first.albumartist);
    let originals: Vec<PathBuf> = pairs.iter().map(|(f, _)| f.clone()).collect();
    let (staging, staged) = albumfill::stage(&originals, root)?;
    let mut tagged = Ok(());
    for (file, (_, t)) in staged.iter().zip(&pairs) {
        let track = WantedTrack {
            title: t.title.clone(),
            artist: t.artist.clone(),
            album: Some(t.album.clone()),
            duration_secs: t.length_secs,
            mbid: Some(t.recording_mbid.clone()),
        };
        tagged = tagged.and(mbtags::write(
            file,
            &mbtags::Ids {
                release_mbid: release,
                album: name,
                albumartist: artist,
                track: &track,
            },
        ));
    }
    let result = match tagged {
        Ok(()) => beets.import_release(&staged, release).await,
        Err(e) => Err(e),
    };
    albumfill::unstage(&staging, &staged, &originals);
    match result? {
        ImportResult::Imported => {
            logi!("  Added {} song(s) to {artist} - {name}", pairs.len());
            Ok(())
        }
        ImportResult::Failed(why) => bail!("{why}"),
        other => bail!("beets didn't take them ({other:?})"),
    }
}

/// A file's recording id, title and length.
type Tags = (Option<String>, String, u32);

/// Read the tags [`pair`] needs; a file that can't be read matches nothing.
fn tags(file: &Path) -> Tags {
    let Ok(f) = lofty::read_from_path(file) else {
        return (None, String::new(), 0);
    };
    let secs = f.properties().duration().as_secs() as u32;
    let tag = f.primary_tag().or_else(|| f.first_tag());
    (
        tag.and_then(|t| t.get_string(ItemKey::MusicBrainzRecordingId))
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty()),
        tag.and_then(|t| t.title()).unwrap_or_default().to_string(),
        secs,
    )
}

/// Which missing song each file is: the same recording, else the same title
/// at about the same length. A file or song is used once.
fn pair(files: Vec<(Tags, PathBuf)>, missing: &[MissingRow]) -> Vec<(PathBuf, MissingRow)> {
    let mut used = HashSet::new();
    let mut out = Vec::new();
    for ((recording, title, secs), file) in files {
        let title = normalize_title(&title);
        let same = |t: &MissingRow| match &recording {
            Some(r) => t.recording_mbid.eq_ignore_ascii_case(r),
            None => {
                !title.is_empty()
                    && normalize_title(&t.title) == title
                    && t.length_secs.is_some_and(|l| l.abs_diff(secs) <= 10)
            }
        };
        if let Some(t) = missing
            .iter()
            .find(|t| same(t) && !used.contains(&t.recording_mbid))
        {
            used.insert(t.recording_mbid.clone());
            out.push((file, t.clone()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An old empty file, so its folder counts as settled.
    fn touch(p: &Path) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let f = std::fs::File::create(p).unwrap();
        f.set_modified(SystemTime::now() - 2 * SETTLE).unwrap();
    }

    fn song(id: u64, on_disk: bool) -> Song {
        Song {
            id,
            album: Some(1),
            path: format!("/m/{id}.mp3").into(),
            on_disk,
        }
    }

    #[test]
    fn missing_drives_are_refused() {
        let dir = std::env::temp_dir().join(format!("jspf-mounted-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(check_mounted(&dir, &[song(1, true)], true).is_err(), "no folder");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(check_mounted(&dir, &[song(1, true)], true).is_err(), "empty");
        touch(&dir.join("a.mp3"));
        assert!(check_mounted(&dir, &[song(1, false)], false).is_err(), "all gone");
        let many = |gone: u64| (0..80).map(|i| song(i, i >= gone)).collect::<Vec<_>>();
        assert!(check_mounted(&dir, &many(20), true).is_ok());
        assert!(check_mounted(&dir, &many(21), true).is_err());
        assert!(check_mounted(&dir, &many(21), false).is_ok(), "one album");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_folders_without_beets_files_are_imported_whole() {
        let root = std::env::temp_dir().join(format!("jspf-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for f in [
            "Known/LP/1.mp3",
            "Known/LP/2.mp3",
            "Known/New/1.flac",
            "Other/CD1/1.mp3",
            "Other/CD2/1.mp3",
            "downloads/x/1.mp3",
            "jspf/review/1.mp3",
            ".hidden/1.mp3",
            "top.mp3",
            "Art/cover.jpg",
        ] {
            touch(&root.join(f));
        }
        std::fs::create_dir_all(root.join("Busy")).unwrap();
        std::fs::write(root.join("Busy/1.mp3"), "").unwrap();
        let root = root.canonicalize().unwrap();
        let skip = [root.join("downloads"), root.join("jspf/review")];
        let songs = vec![root.join("Known/LP/1.mp3")];
        let f = find(&root, None, &skip, songs.clone()).unwrap();
        assert_eq!(f.fresh, [root.join("Known/New"), root.join("Other")]);
        assert_eq!(
            f.stray,
            BTreeMap::from([(root.join("Known/LP"), vec![root.join("Known/LP/2.mp3")])])
        );
        assert_eq!(f.left, [root.join("Busy/1.mp3"), root.join("top.mp3")]);
        // One album: only its own folder.
        let one = BTreeSet::from([root.join("Known/LP"), root.join("gone")]);
        let f = find(&root, Some(one), &skip, songs).unwrap();
        assert!(f.fresh.is_empty() && f.stray.len() == 1);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn files_pair_with_missing_songs_once() {
        let row = |rec: &str, title: &str| MissingRow {
            album_id: 1,
            release_mbid: "rel".into(),
            release_group_mbid: None,
            albumartist: "A".into(),
            album: "B".into(),
            year: None,
            disc: 1,
            track: 1,
            recording_mbid: rec.into(),
            artist: "A".into(),
            title: title.into(),
            length_secs: Some(100),
        };
        let missing = [row("r1", "One"), row("r2", "Two")];
        let file = |rec: Option<&str>, title: &str, secs| {
            ((rec.map(Into::into), title.into(), secs), PathBuf::from(title))
        };
        let got = pair(
            vec![
                file(Some("other"), "One", 100), // a copy of something else
                file(None, "two", 105),
                file(None, "Two", 100),
                file(None, "One", 300),
                file(Some("r1"), "x", 5),
            ],
            &missing,
        );
        let ids: Vec<_> = got.iter().map(|(f, t)| (f.to_str().unwrap(), t.recording_mbid.as_str())).collect();
        assert_eq!(ids, [("two", "r2"), ("x", "r1")]);
    }
}
