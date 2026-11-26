//! Merge two or more beets albums that are really one album.
//!
//! [`plan`] only reads: it lines the albums' files up with the tracklist of
//! the release being kept (or, when that album has no usable MusicBrainz release,
//! with the files' own tags) and says which playlists hold their songs.
//! [`start`] checks the user's choices against a fresh plan and writes a
//! [`Journal`] (`.jspf-sync-merge.json`) holding everything still to do,
//! including each playlist as it was. [`run`] carries the journal out.
//!
//! Every step of [`run`] can be repeated, so a merge that failed part way is
//! resumed by running its journal again. Duplicates are deleted only once
//! every kept file is confirmed to be in the surviving album and on disk.

use crate::albumjobs::{self, JobState};
use crate::beets::{parse_length, Beets, IMPORT_LOCK};
use crate::decisions::Decisions;
use crate::incomplete;
use crate::lbcache::Cache;
use crate::matcher::{normalize, normalize_title};
use crate::mbhttp;
use crate::navidrome::{Navidrome, Song};
use crate::state::State;
use anyhow::{bail, ensure, Context, Result};
use futures_util::stream::{self, StreamExt, TryStreamExt};
use jspf_sync_core::musicbrainz::Release;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Journal file name, next to the other state files.
pub const FILE_NAME: &str = ".jspf-sync-merge.json";

/// Held by a sync round and by a merge, so they never overlap: a merge
/// changes song ids and rewrites playlists.
pub static LIBRARY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Release cache file name, next to the other state files.
pub const CACHE_NAME: &str = "musicbrainz-cache.json";

/// How long a cached release is used. MusicBrainz answers "busy" often enough
/// that asking it on every opening of the dialog made that take many seconds.
const RELEASE_MAX_AGE: u64 = 7 * 24 * 3600;

/// How many playlists are read from Navidrome at once for a plan.
const PLAYLISTS_AT_ONCE: usize = 6;

/// How long to wait for Navidrome to index the merged files.
const SCAN_TIMEOUT: Duration = Duration::from_secs(1800);

/// Album details the user picks per field: key, label, and the beets fields
/// that go together (an artist's name with its ids, a date's parts).
const CHOICES: &[(&str, &str, &[&str])] = &[
    (
        "albumartist",
        "Album artist",
        &[
            "albumartist",
            "albumartists",
            "albumartist_sort",
            "albumartists_sort",
            "albumartist_credit",
            "albumartists_credit",
            "mb_albumartistid",
            "mb_albumartistids",
        ],
    ),
    ("album", "Album", &["album"]),
    ("year", "Year", &["year", "month", "day"]),
    (
        "original_year",
        "Original year",
        &["original_year", "original_month", "original_day"],
    ),
    ("genres", "Genres", &["genres"]),
    ("label", "Label", &["label"]),
    ("catalognum", "Catalog no.", &["catalognum"]),
    ("country", "Country", &["country"]),
    ("albumdisambig", "Disambiguation", &["albumdisambig"]),
];

/// Album fields that always follow the kept album.
const FOLLOW: &[&str] = &[
    "mb_albumid",
    "mb_releasegroupid",
    "albumtype",
    "albumtypes",
    "albumstatus",
    "asin",
    "barcode",
    "comp",
    "language",
    "script",
    "style",
    "releasegroupdisambig",
];

/// Item fields a plan reads.
pub(crate) const ITEM_FIELDS: &[&str] = &[
    "id",
    "album_id",
    "disc",
    "track",
    "title",
    "artist",
    "mb_trackid",
    "length",
    "format",
    "bitrate",
    "path",
    "album",
];

pub(crate) type Row = BTreeMap<String, String>;

/// One of the albums being merged.
#[derive(Debug, Clone, Serialize)]
pub struct Album {
    pub id: u64,
    pub albumartist: String,
    pub album: String,
    pub year: String,
    pub release_mbid: Option<String>,
    pub tracks: usize,
    pub cover: Option<PathBuf>,
    /// Every field read, for building what's written.
    #[serde(skip)]
    row: Row,
}

/// One file of the albums being merged.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Item {
    pub id: u64,
    pub album_id: u64,
    pub disc: u32,
    pub track: u32,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub recording: Option<String>,
    /// Seconds.
    pub length: Option<u32>,
    pub format: String,
    /// kbps.
    pub bitrate: u32,
    pub path: PathBuf,
    /// Whether the file is there.
    pub on_disk: bool,
    /// The slot it was paired with; `None` is a bonus track.
    pub slot: Option<usize>,
    /// Whether it's the suggested file for its slot (bonus tracks always
    /// are). Never a file that's gone.
    pub best: bool,
}

/// One position of the merged album.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Slot {
    pub disc: u32,
    pub track: u32,
    /// Track number to write (counts across discs unless beets numbers per disc).
    pub number: u32,
    /// Track total to write; `None` leaves it alone.
    pub total: Option<u32>,
    pub title: String,
    pub artist: String,
    /// Seconds.
    pub length: Option<u32>,
    /// `None` when the slots come from the files' own tags.
    pub recording: Option<String>,
    pub release_track: Option<String>,
}

/// A detail the albums disagree on.
#[derive(Debug, Clone, Serialize)]
pub struct Field {
    pub key: String,
    pub label: String,
    /// Value by album id.
    pub values: BTreeMap<u64, String>,
}

/// A playlist holding songs of the albums.
#[derive(Debug, Clone, Serialize)]
pub struct AffectedPlaylist {
    pub name: String,
    pub songs: usize,
    pub writable: bool,
}

/// Everything the merge dialog shows.
#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    pub base: u64,
    pub albums: Vec<Album>,
    pub fields: Vec<Field>,
    /// Whether the slots come from a MusicBrainz release.
    pub from_release: bool,
    /// Whether the kept album's release is gone from MusicBrainz, so the slots
    /// come from the files' own tags.
    pub dead_release: bool,
    pub slots: Vec<Slot>,
    pub items: Vec<Item>,
    pub playlists: Vec<AffectedPlaylist>,
    /// Changes whenever the albums or their files do.
    pub fingerprint: String,
    /// Tracks per disc, for `disctotal`; 0 leaves it alone.
    #[serde(skip)]
    discs: u32,
}

/// What the user decided about one file.
#[derive(Debug, Clone, Deserialize)]
pub struct Assign {
    pub id: u64,
    pub slot: Option<usize>,
    pub keep: bool,
}

/// The user's choices.
#[derive(Debug, Clone, Deserialize)]
pub struct Choices {
    pub ids: Vec<u64>,
    pub base: u64,
    /// Field key to the album whose value is used (default: the kept album).
    #[serde(default)]
    pub fields: BTreeMap<String, u64>,
    pub items: Vec<Assign>,
    pub fingerprint: String,
    /// How many files the user agreed to delete.
    pub delete: usize,
}

/// What a merge works with.
pub struct Ctx<'a> {
    pub beets: &'a Beets,
    pub http: &'a reqwest::Client,
    pub mb_base: &'a str,
    /// `None` when Navidrome isn't connected.
    pub nav: Option<&'a Navidrome>,
    /// The sync state file; the other state files sit beside it.
    pub state_file: &'a Path,
}

/// A kept file and the tags it gets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Keep {
    pub id: u64,
    pub set: Vec<(String, String)>,
    /// What Navidrome will show it as.
    pub title: String,
    pub album: String,
    pub disc: u32,
    pub track: u32,
    pub recording: Option<String>,
}

/// A file to delete. The path is checked again right before deleting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Dropped {
    pub id: u64,
    pub path: PathBuf,
}

/// A playlist as it was before the merge.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: String,
    pub name: String,
    pub songs: Vec<String>,
    #[serde(default)]
    pub done: bool,
}

/// A merge to carry out, or one that stopped part way.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Journal {
    pub label: String,
    pub base: u64,
    /// The albums that disappear.
    pub sources: Vec<u64>,
    pub album_set: Vec<(String, String)>,
    pub keep: Vec<Keep>,
    pub drop: Vec<Dropped>,
    /// Covers of the albums that disappear.
    pub covers: Vec<PathBuf>,
    /// Folders the files were in, removed once empty.
    pub dirs: Vec<PathBuf>,
    /// Whether Navidrome was connected, so playlists need updating.
    pub navidrome: bool,
    pub playlists: Vec<Snapshot>,
    /// Old song id to the kept item it becomes (`None`: deleted without one).
    pub songs: BTreeMap<String, Option<u64>>,
    /// Beets and the files are finished.
    #[serde(default)]
    pub files_done: bool,
    /// Old song id to new, for songs found so far.
    #[serde(default)]
    pub remapped: BTreeMap<String, Option<String>>,
    /// Why the last run stopped.
    #[serde(default)]
    pub error: Option<String>,
}

/// Journal path beside the sync state file.
pub fn path_for(state_path: &Path) -> PathBuf {
    state_path.with_file_name(FILE_NAME)
}

/// The unfinished merge, if there is one.
pub fn load(path: &Path) -> Result<Option<Journal>> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(Some(
            serde_json::from_str(&t).with_context(|| format!("parsing {}", path.display()))?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Write the journal, replacing it in one step.
fn save(path: &Path, j: &Journal) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(j)?)
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
}

/// A field of a row, empty when absent.
pub(crate) fn get<'a>(r: &'a Row, k: &str) -> &'a str {
    r.get(k).map_or("", String::as_str)
}

/// A non-empty field of a row.
pub(crate) fn opt(r: &Row, k: &str) -> Option<String> {
    Some(get(r, k).to_string()).filter(|s| !s.is_empty())
}

/// Read one item row; `None` without an id or path.
pub(crate) fn item_from(r: &Row) -> Option<Item> {
    let path = PathBuf::from(opt(r, "path")?);
    Some(Item {
        id: get(r, "id").parse().ok()?,
        album_id: get(r, "album_id").parse().ok()?,
        disc: get(r, "disc").parse().unwrap_or(0),
        track: get(r, "track").parse().unwrap_or(0),
        title: get(r, "title").into(),
        artist: get(r, "artist").into(),
        album: get(r, "album").into(),
        recording: opt(r, "mb_trackid"),
        length: parse_length(get(r, "length")),
        format: get(r, "format").into(),
        bitrate: get(r, "bitrate")
            .trim_end_matches("kbps")
            .trim()
            .parse()
            .unwrap_or(0),
        on_disk: path.is_file(),
        path,
        slot: None,
        best: false,
    })
}

/// The slots of a release, numbered the way beets numbers tracks.
pub(crate) fn release_slots(release: &Release, per_disc: bool) -> Vec<Slot> {
    let all = release.tracks.len() as u32;
    release
        .tracks
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let on_disc = release.tracks.iter().filter(|o| o.disc == t.disc).count();
            Slot {
                disc: t.disc,
                track: t.position,
                number: if per_disc { t.position } else { i as u32 + 1 },
                total: Some(if per_disc { on_disc as u32 } else { all }),
                title: t.title.clone(),
                artist: t.artist.clone(),
                length: t.length_secs,
                recording: Some(t.recording_mbid.clone()),
                release_track: t.track_mbid.clone(),
            }
        })
        .collect()
}

/// Slots made from the files' own tags: the same disc, number and title is
/// the same slot.
pub(crate) fn own_slots(items: &mut [Item]) -> Vec<Slot> {
    items.sort_by_key(|i| (i.disc, i.track, i.id));
    let mut slots: Vec<Slot> = Vec::new();
    for item in items {
        let same = |s: &Slot| {
            s.disc == item.disc
                && s.track == item.track
                && normalize_title(&s.title) == normalize_title(&item.title)
        };
        let pos = slots.iter().position(same).unwrap_or_else(|| {
            slots.push(Slot {
                disc: item.disc,
                track: item.track,
                number: item.track,
                total: None,
                title: item.title.clone(),
                artist: item.artist.clone(),
                length: item.length,
                recording: None,
                release_track: None,
            });
            slots.len() - 1
        });
        item.slot = Some(pos);
    }
    slots
}

/// Which slot a file belongs in: the same recording, else the same title at
/// about the same length. Several (a reprise, say) are told apart by number.
pub(crate) fn pair(item: &Item, slots: &[Slot]) -> Option<usize> {
    let near = |i: &usize| {
        let s = &slots[*i];
        (
            s.disc != item.disc.max(1),
            s.track
                .abs_diff(item.track)
                .min(s.number.abs_diff(item.track)),
        )
    };
    let rec = item.recording.as_deref().filter(|r| !r.is_empty());
    let by_recording = (0..slots.len())
        .filter(|i| {
            matches!((&slots[*i].recording, rec), (Some(a), Some(b)) if a.eq_ignore_ascii_case(b))
        })
        .min_by_key(near);
    by_recording.or_else(|| {
        let title = normalize_title(&item.title);
        (0..slots.len())
            .filter(|i| !title.is_empty() && normalize_title(&slots[*i].title) == title)
            .filter(|i| match (slots[*i].length, item.length) {
                (Some(a), Some(b)) => a.abs_diff(b) <= 10,
                _ => true,
            })
            .min_by_key(near)
    })
}

/// Mark the best file of each slot: on disk, lossless, then highest bitrate,
/// then from the kept album. Bonus tracks are all kept.
fn mark_best(items: &mut [Item], slots: usize, base: u64) {
    let rank = |i: &Item| {
        let lossless = ["FLAC", "ALAC", "WAV", "AIFF", "APE", "WAVPACK"]
            .contains(&i.format.to_uppercase().as_str());
        (i.on_disk, lossless, i.bitrate, i.album_id == base)
    };
    for i in items.iter_mut().filter(|i| i.slot.is_none()) {
        i.best = i.on_disk;
    }
    for s in 0..slots {
        let best = items
            .iter()
            .filter(|i| i.slot == Some(s))
            .max_by_key(|i| (rank(i), std::cmp::Reverse(i.id)))
            .map(|i| i.id);
        for i in items.iter_mut().filter(|i| i.slot == Some(s)) {
            i.best = i.on_disk && Some(i.id) == best;
        }
    }
}

/// The items a Navidrome song could be, narrowed by recording id, then track
/// and disc number, then length, whenever that leaves any.
fn candidates<'a>(song: &Song, items: &'a [Item]) -> Vec<&'a Item> {
    let mut found: Vec<&Item> = items
        .iter()
        .filter(|i| {
            normalize_title(&i.title) == normalize_title(&song.title)
                && song.album.as_deref().map(normalize) == Some(normalize(&i.album))
                && match (&song.music_brainz_id, &i.recording) {
                    (Some(a), Some(b)) if !a.is_empty() => a.eq_ignore_ascii_case(b),
                    _ => true,
                }
        })
        .collect();
    type Test<'t> = &'t dyn Fn(&Item) -> bool;
    let by_track: Test = &|i| song.track == Some(i.track);
    let by_disc: Test = &|i| song.disc_number.unwrap_or(1) == i.disc.max(1);
    let by_length: Test =
        &|i| matches!((song.duration, i.length), (Some(a), Some(b)) if a.abs_diff(b) <= 1);
    for test in [by_track, by_disc, by_length] {
        let narrowed: Vec<&Item> = found.iter().copied().filter(|i| test(i)).collect();
        if !narrowed.is_empty() {
            found = narrowed;
        }
    }
    found
}

/// A release from the cache, or from MusicBrainz (and then cached). A failure
/// is never cached.
pub(crate) async fn cached_release(ctx: &Ctx<'_>, mbid: &str) -> Result<Release> {
    let cache = Cache::new(Some(ctx.state_file.with_file_name(CACHE_NAME)));
    let (key, now) = (format!("release/{mbid}"), crate::runner::now());
    if let Some(text) = cache.get(&key, RELEASE_MAX_AGE, now) {
        if let Ok(release) = serde_json::from_str(&text) {
            return Ok(release);
        }
    }
    let release = mbhttp::release(ctx.http, ctx.mb_base, mbid).await?;
    if let Err(e) = cache.put(&key, &serde_json::to_string(&release)?, now) {
        logw!("Could not save the MusicBrainz cache: {e:#}");
    }
    Ok(release)
}

/// Read the albums and their files and propose a merge. Changes nothing.
pub async fn plan(ctx: &Ctx<'_>, ids: &[u64], base: Option<u64>) -> Result<Plan> {
    let ids: Vec<u64> = ids
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    ensure!(ids.len() >= 2, "pick at least two albums");

    let mut fields = vec!["id", "artpath"];
    fields.extend(CHOICES.iter().flat_map(|(_, _, f)| f.iter()));
    fields.extend(FOLLOW);
    let (mut albums, mut items) = (Vec::new(), Vec::new());
    let mut seen = String::new();
    for id in &ids {
        let (album_query, item_query) = (format!("id:{id}"), format!("album_id:{id}"));
        let (album_rows, item_rows) = tokio::try_join!(
            ctx.beets.rows(true, &fields, &album_query),
            ctx.beets.rows(false, ITEM_FIELDS, &item_query),
        )?;
        let row = album_rows
            .into_iter()
            .next()
            .with_context(|| format!("beets has no album {id}"))?;
        seen.push_str(&format!("{row:?}{item_rows:?}"));
        let mine: Vec<Item> = item_rows.iter().filter_map(item_from).collect();
        ensure!(
            mine.len() == item_rows.len(),
            "could not read every track of album {id}"
        );
        albums.push(Album {
            id: *id,
            albumartist: get(&row, "albumartist").into(),
            album: get(&row, "album").into(),
            year: get(&row, "year").trim_start_matches('0').into(),
            release_mbid: opt(&row, "mb_albumid"),
            tracks: mine.len(),
            cover: opt(&row, "artpath").map(PathBuf::from),
            row,
        });
        items.extend(mine);
    }
    if let Some(b) = base {
        ensure!(
            albums.iter().any(|a| a.id == b),
            "the album to keep isn't one of the picked albums"
        );
    }
    // Suggest the album with a release and the most files, passing over
    // releases MusicBrainz no longer has.
    let on_disk = |a: &Album| {
        let mine = |i: &&Item| i.album_id == a.id && i.on_disk;
        items.iter().filter(mine).count()
    };
    let mut ranked: Vec<&Album> = albums.iter().collect();
    ranked.sort_by_key(|a| {
        std::cmp::Reverse((
            on_disk(a) > 0,
            a.release_mbid.is_some(),
            on_disk(a),
            std::cmp::Reverse(a.id),
        ))
    });
    let mut dead: Vec<u64> = Vec::new();
    let mut found = None;
    for a in ranked.iter().filter(|a| base.is_none_or(|b| b == a.id)) {
        let Some(mbid) = &a.release_mbid else {
            continue;
        };
        match cached_release(ctx, mbid).await {
            Ok(r) => {
                found = Some((a.id, r));
                break;
            }
            Err(e) if e.downcast_ref::<mbhttp::NotFound>().is_some() => dead.push(a.id),
            Err(e) => return Err(e),
        }
    }
    let base = base
        .or(found.as_ref().map(|(id, _)| *id))
        .or(ranked.iter().find(|a| !dead.contains(&a.id)).map(|a| a.id))
        .unwrap_or(ranked[0].id);

    let mut discs = 0;
    let from_release = found.is_some();
    let slots = match found {
        Some((_, release)) => {
            let slots = release_slots(&release, ctx.beets.per_disc_numbering()?);
            discs = slots.iter().map(|s| s.disc).max().unwrap_or(0);
            for item in &mut items {
                item.slot = pair(item, &slots);
            }
            slots
        }
        None => own_slots(&mut items),
    };
    mark_best(&mut items, slots.len(), base);

    let fields = CHOICES
        .iter()
        .filter_map(|(key, label, _)| {
            let values: BTreeMap<u64, String> = albums
                .iter()
                .map(|a| (a.id, get(&a.row, key).trim_start_matches('0').to_string()))
                .collect();
            (values.values().collect::<BTreeSet<_>>().len() > 1).then(|| Field {
                key: key.to_string(),
                label: label.to_string(),
                values,
            })
        })
        .collect();

    let mut playlists = Vec::new();
    if let Some(nav) = ctx.nav {
        let reads = nav.playlists().await?.into_iter().map(|p| async move {
            let songs = nav.playlist_songs(&p.id).await?;
            anyhow::Ok((p, songs))
        });
        let all: Vec<_> = stream::iter(reads)
            .buffered(PLAYLISTS_AT_ONCE)
            .try_collect()
            .await?;
        for (p, songs) in all {
            let n = songs
                .iter()
                .filter(|s| !candidates(s, &items).is_empty())
                .count();
            if n > 0 {
                playlists.push(AffectedPlaylist {
                    writable: nav.can_write(&p),
                    name: p.name,
                    songs: n,
                });
            }
        }
    }
    Ok(Plan {
        base,
        fields,
        from_release,
        dead_release: dead.contains(&base),
        slots,
        items,
        playlists,
        fingerprint: format!("{:x}", md5::compute(format!("{base}{from_release}{seen}"))),
        discs,
        albums,
    })
}

/// Turn the user's choices into a journal, checking them against `plan`.
/// The playlist parts are left empty.
fn build(plan: &Plan, c: &Choices) -> Result<Journal> {
    ensure!(
        c.fingerprint == plan.fingerprint,
        "the albums changed since the dialog opened; open it again"
    );
    let by_id: BTreeMap<u64, &Assign> = c.items.iter().map(|a| (a.id, a)).collect();
    ensure!(
        by_id.len() == c.items.len()
            && by_id.len() == plan.items.len()
            && plan.items.iter().all(|i| by_id.contains_key(&i.id)),
        "the choices don't cover exactly the albums' files"
    );
    let mut used = HashSet::new();
    for a in c.items.iter().filter(|a| a.keep) {
        if let Some(s) = a.slot {
            ensure!(s < plan.slots.len(), "there's no track slot {s}");
            ensure!(
                used.insert(s),
                "two files are kept for “{}”; keep only one",
                plan.slots[s].title
            );
        }
    }
    let (kept, dropped): (Vec<&Item>, Vec<&Item>) =
        plan.items.iter().partition(|i| by_id[&i.id].keep);
    ensure!(!kept.is_empty(), "keep at least one file");
    ensure!(
        dropped.len() == c.delete,
        "{} file(s) would be deleted, but {} were confirmed",
        dropped.len(),
        c.delete
    );
    if let Some(gone) = kept.iter().find(|i| !i.path.is_file()) {
        bail!("{} is missing on disk", gone.path.display());
    }
    // Two entries for one file: deleting one would delete the kept file too.
    for d in &dropped {
        let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        ensure!(
            !kept.iter().any(|k| real(&k.path) == real(&d.path)),
            "{} is both kept and deleted",
            d.path.display()
        );
    }

    let album = |id: u64| {
        plan.albums
            .iter()
            .find(|a| a.id == id)
            .with_context(|| format!("album {id} isn't part of this merge"))
    };
    let base = album(plan.base)?;
    for key in c.fields.keys() {
        ensure!(
            CHOICES.iter().any(|(k, ..)| k == key),
            "unknown field {key}"
        );
    }
    let mut album_set: Vec<(String, String)> = Vec::new();
    for (key, _, names) in CHOICES {
        let from = album(c.fields.get(*key).copied().unwrap_or(plan.base))?;
        for n in *names {
            if let Some(v) = from.row.get(*n) {
                album_set.push((n.to_string(), v.clone()));
            }
        }
    }
    for n in FOLLOW {
        if let Some(v) = base.row.get(*n) {
            album_set.push((n.to_string(), v.clone()));
        }
    }
    if plan.discs > 0 {
        album_set.push(("disctotal".into(), plan.discs.to_string()));
    }
    let album_name = album_set
        .iter()
        .find(|(k, _)| k == "album")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();

    let keep = kept
        .iter()
        .map(|i| {
            let mut set = vec![("album_id".to_string(), plan.base.to_string())];
            set.extend(album_set.iter().cloned());
            let mut k = Keep {
                id: i.id,
                set: Vec::new(),
                title: i.title.clone(),
                album: album_name.clone(),
                disc: i.disc,
                track: i.track,
                recording: i.recording.clone(),
            };
            if let Some(s) = by_id[&i.id].slot.map(|s| &plan.slots[s]) {
                set.push(("disc".into(), s.disc.to_string()));
                set.push(("track".into(), s.number.to_string()));
                set.push(("title".into(), s.title.clone()));
                if normalize(&s.artist) != normalize(&i.artist) {
                    set.push(("artist".into(), s.artist.clone()));
                }
                if let Some(t) = s.total {
                    set.push(("tracktotal".into(), t.to_string()));
                }
                if let Some(r) = &s.recording {
                    set.push(("mb_trackid".into(), r.clone()));
                    set.push((
                        "mb_releasetrackid".into(),
                        s.release_track.clone().unwrap_or_default(),
                    ));
                    k.recording = Some(r.clone());
                }
                (k.title, k.disc, k.track) = (s.title.clone(), s.disc, s.number);
            }
            k.set = set;
            k
        })
        .collect();

    let dirs: BTreeSet<PathBuf> = plan
        .items
        .iter()
        .filter_map(|i| i.path.parent().map(Path::to_path_buf))
        .collect();
    let sources = plan.albums.iter().filter(|a| a.id != plan.base);
    Ok(Journal {
        label: format!("{} - {}", base.albumartist, album_name),
        base: plan.base,
        sources: sources.clone().map(|a| a.id).collect(),
        album_set,
        keep,
        drop: dropped
            .iter()
            .map(|i| Dropped {
                id: i.id,
                path: i.path.clone(),
            })
            .collect(),
        covers: sources.filter_map(|a| a.cover.clone()).collect(),
        dirs: dirs.into_iter().collect(),
        navidrome: false,
        playlists: Vec::new(),
        songs: BTreeMap::new(),
        files_done: false,
        remapped: BTreeMap::new(),
        error: None,
    })
}

/// The kept item each file ends up as: itself, or the one kept for its slot.
fn outcomes(plan: &Plan, c: &Choices) -> BTreeMap<u64, Option<u64>> {
    let kept_for = |slot: Option<usize>| {
        let s = slot?;
        c.items
            .iter()
            .find(|a| a.keep && a.slot == Some(s))
            .map(|a| a.id)
    };
    plan.items
        .iter()
        .filter_map(|i| c.items.iter().find(|a| a.id == i.id))
        .map(|a| (a.id, if a.keep { Some(a.id) } else { kept_for(a.slot) }))
        .collect()
}

/// What an old song becomes: `None` when it's not one of the merged songs.
/// Files that could be it but end up differently are an error.
fn song_outcome(
    song: &Song,
    items: &[Item],
    outcomes: &BTreeMap<u64, Option<u64>>,
) -> Result<Option<Option<u64>>> {
    let ends: BTreeSet<Option<u64>> = candidates(song, items)
        .iter()
        .filter_map(|i| outcomes.get(&i.id).copied())
        .collect();
    ensure!(
        ends.len() <= 1,
        "can't tell which file Navidrome's “{}” ({}) is, so its playlists couldn't be updated safely",
        song.title,
        song.album.as_deref().unwrap_or("no album")
    );
    Ok(ends.into_iter().next())
}

/// Check the choices against a fresh plan and write the journal. Beets and
/// the files are untouched until [`run`].
pub async fn start(ctx: &Ctx<'_>, c: &Choices) -> Result<Journal> {
    let path = path_for(ctx.state_file);
    if let Some(j) = load(&path)? {
        bail!(
            "the merge of {} isn't finished; resume or discard it first",
            j.label
        );
    }
    let plan = plan(ctx, &c.ids, Some(c.base)).await?;
    for job in albumjobs::load(&albumjobs::path_for(ctx.state_file))?.jobs {
        let release = job.release.as_ref().map(|r| &r.mbid);
        let same = plan
            .albums
            .iter()
            .any(|a| a.release_mbid.as_ref() == release);
        ensure!(
            !(job.state == JobState::Running && release.is_some() && same),
            "an album download for {} is running; wait for it",
            job.label()
        );
    }
    let mut j = build(&plan, c)?;
    if let Some(nav) = ctx.nav {
        j.navidrome = true;
        let outcomes = outcomes(&plan, c);
        let mut known = HashSet::new();
        for p in nav
            .playlists()
            .await?
            .into_iter()
            .filter(|p| nav.can_write(p))
        {
            let songs = nav.playlist_songs(&p.id).await?;
            let mut affected = false;
            for s in &songs {
                known.insert(s.id.clone());
                if let Some(end) = song_outcome(s, &plan.items, &outcomes)? {
                    j.songs.insert(s.id.clone(), end);
                    affected = true;
                }
            }
            if affected {
                j.playlists.push(Snapshot {
                    id: p.id,
                    name: p.name,
                    songs: songs.into_iter().map(|s| s.id).collect(),
                    done: false,
                });
            }
        }
        // Songs only our own state files mention.
        let mut others = Decisions::load(&crate::decisions::path_for(ctx.state_file))?.song_ids();
        others.extend(State::load(ctx.state_file)?.song_ids());
        for id in others.into_iter().filter(|id| !known.contains(id)) {
            if let Some(s) = nav.get_song(&id).await? {
                if let Some(end) = song_outcome(&s, &plan.items, &outcomes)? {
                    j.songs.insert(id, end);
                }
            }
        }
    }
    save(&path, &j)?;
    Ok(j)
}

/// Carry out the journal. A failure is saved in it for the page to show.
pub async fn run(ctx: &Ctx<'_>) -> Result<()> {
    let path = path_for(ctx.state_file);
    let mut j = load(&path)?.context("there's no merge to run")?;
    logi!(
        "Merging into {} ({} file(s) kept, {} deleted)",
        j.label,
        j.keep.len(),
        j.drop.len()
    );
    j.error = None;
    let result = run_steps(ctx, &path, &mut j).await;
    if let Err(e) = &result {
        j.error = Some(format!("{e:#}"));
        save(&path, &j)?;
        return result;
    }
    std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    logi!("Merged {}", j.label);
    Ok(())
}

/// The steps of [`run`], saving progress in the journal.
async fn run_steps(ctx: &Ctx<'_>, path: &Path, j: &mut Journal) -> Result<()> {
    if !j.files_done {
        let _one_at_a_time = IMPORT_LOCK.lock().await;
        merge_files(ctx.beets, j).await?;
        j.files_done = true;
        save(path, j)?;
    }
    if j.navidrome {
        let nav = ctx
            .nav
            .context("Navidrome isn't connected, so playlists can't be updated")?;
        nav.scan_and_wait(SCAN_TIMEOUT).await?;
        update_playlists(nav, path, j).await?;
        if !j.remapped.is_empty() {
            Decisions::update(&crate::decisions::path_for(ctx.state_file), |d| {
                d.remap(&j.remapped)
            })?;
            let mut state = State::load(ctx.state_file)?;
            state.remap(&j.remapped);
            state.save(ctx.state_file)?;
        }
    }
    let cache = incomplete::path_for(ctx.state_file);
    incomplete::update(&cache, |c| {
        c.albums.retain(|a| !j.sources.contains(&a.album_id))
    })?;
    if let Err(e) = incomplete::rescan_album(ctx.beets, &cache, j.base).await {
        logw!("Checking the merged album for missing tracks failed: {e:#}");
    }
    Ok(())
}

/// Regroup, retag, delete duplicates and move everything into one folder.
async fn merge_files(beets: &Beets, j: &Journal) -> Result<()> {
    let mut ours = j.sources.clone();
    ours.push(j.base);
    for k in &j.keep {
        ensure!(
            current(beets, k.id)
                .await?
                .is_some_and(|i| ours.contains(&i.album_id)),
            "item {} is no longer in the merged albums",
            k.id
        );
        beets.modify_item(k.id, &k.set, true).await?;
    }
    beets.modify_album(j.base, &j.album_set).await?;

    // Nothing is deleted until every kept file is where it belongs.
    for k in &j.keep {
        let item = current(beets, k.id).await?;
        ensure!(
            item.is_some_and(|i| i.album_id == j.base && i.path.is_file()),
            "item {} didn't end up in the merged album; nothing was deleted",
            k.id
        );
    }
    for d in &j.drop {
        let Some(item) = current(beets, d.id).await? else {
            continue; // deleted by an earlier run
        };
        if item.path != d.path || !ours.contains(&item.album_id) {
            logw!(
                "  {} changed since it was picked; not deleting it",
                d.path.display()
            );
            continue;
        }
        // Into the kept album first: removing an album's last item makes
        // beets delete that album's cover, which can be the kept cover too.
        let set = [("album_id".to_string(), j.base.to_string())];
        beets.modify_item(d.id, &set, false).await?;
        beets.remove_item(d.id).await?;
        logi!("  Deleted {}", d.path.display());
    }
    for id in &j.sources {
        let left = beets
            .rows(false, &["id"], &format!("album_id:{id}"))
            .await?;
        ensure!(
            left.is_empty(),
            "album {id} still has tracks; it was left alone"
        );
        if beets.album_name(*id).await?.is_some() {
            beets.forget_album(*id).await?;
        }
    }
    merge_covers(beets, j).await?;
    beets.move_album(j.base).await?;
    for d in &j.dirs {
        let _ = std::fs::remove_dir(d); // only ever removes an empty folder
    }
    Ok(())
}

/// Give the merged album a cover if it has none, and delete the covers of
/// the albums that are gone unless some album still uses the file.
async fn merge_covers(beets: &Beets, j: &Journal) -> Result<()> {
    let mut used: Vec<PathBuf> = Vec::new();
    let mut base_cover = false;
    for r in beets.rows(true, &["id", "artpath"], "").await? {
        if let Some(p) = opt(&r, "artpath") {
            base_cover |= get(&r, "id") == j.base.to_string();
            used.push(p.into());
        }
    }
    for cover in j.covers.iter().filter(|c| c.is_file()) {
        if used.contains(cover) {
            continue;
        }
        if !base_cover {
            let set = [("artpath".to_string(), cover.to_string_lossy().into_owned())];
            beets.modify_album(j.base, &set).await?;
            base_cover = true;
            used.push(cover.clone());
        } else if let Err(e) = std::fs::remove_file(cover) {
            logw!("  could not delete the old cover {}: {e}", cover.display());
        }
    }
    Ok(())
}

/// One item as beets has it now.
pub(crate) async fn current(beets: &Beets, id: u64) -> Result<Option<Item>> {
    let rows = beets.rows(false, ITEM_FIELDS, &format!("id:{id}")).await?;
    Ok(rows.first().and_then(item_from))
}

/// The Navidrome song of a kept file after the scan, among `songs`.
fn find_kept<'a>(k: &Keep, songs: &'a [Song]) -> Option<&'a Song> {
    let mut found: Vec<&Song> = songs
        .iter()
        .filter(|s| {
            normalize_title(&s.title) == normalize_title(&k.title)
                && s.album.as_deref().map(normalize) == Some(normalize(&k.album))
                && match (&s.music_brainz_id, &k.recording) {
                    (Some(a), Some(b)) if !a.is_empty() => a.eq_ignore_ascii_case(b),
                    _ => true,
                }
        })
        .collect();
    let exact = |s: &&Song| s.track == Some(k.track) && s.disc_number.unwrap_or(1) == k.disc.max(1);
    if found.iter().any(&exact) {
        found.retain(exact);
    }
    match found[..] {
        [one] => Some(one),
        _ => None,
    }
}

/// Search Navidrome for a kept file.
async fn search_kept(nav: &Navidrome, k: &Keep) -> Result<Option<Song>> {
    let title = normalize_title(&k.title);
    for q in [
        format!("{title} {}", normalize(&k.album)),
        title,
        k.title.clone(),
    ] {
        if q.trim().is_empty() {
            continue;
        }
        if let Some(s) = find_kept(k, &nav.search_songs(&q).await?) {
            return Ok(Some(s.clone()));
        }
    }
    Ok(None)
}

/// A playlist's new songs: `old` (how it was) with ids replaced per `map`
/// (`None` drops the song), keeping edits made since: songs gone from `now`
/// stay gone and songs only in `now` are added at the end. Different old
/// songs that became the same one are listed once.
fn merged_playlist(
    old: &[String],
    now: &[String],
    map: &BTreeMap<String, Option<String>>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut came_from: BTreeMap<&String, &String> = BTreeMap::new();
    for id in old {
        match map.get(id) {
            Some(Some(new)) => {
                if *came_from.entry(new).or_insert(id) == id {
                    out.push(new.clone());
                }
            }
            Some(None) => {}
            None if now.contains(id) => out.push(id.clone()),
            None => {}
        }
    }
    for id in now {
        // A merged song still listed under its old id isn't a new addition.
        if !old.contains(id) && !map.contains_key(id) && !out.contains(id) {
            out.push(id.clone());
        }
    }
    out
}

/// Find every merged song's new id, then rewrite the playlists whose songs
/// were all found. Fails naming the songs Navidrome doesn't show yet.
async fn update_playlists(nav: &Navidrome, path: &Path, j: &mut Journal) -> Result<()> {
    let mut lost: Vec<String> = Vec::new();
    let mut new_ids: BTreeMap<u64, Option<String>> = BTreeMap::new();
    for (old, end) in &j.songs {
        let Some(item) = end else {
            j.remapped.insert(old.clone(), None);
            continue;
        };
        if !new_ids.contains_key(item) {
            let k = j
                .keep
                .iter()
                .find(|k| k.id == *item)
                .context("the journal is missing a kept file")?;
            let found = search_kept(nav, k).await?.map(|s| s.id);
            if found.is_none() {
                lost.push(k.title.clone());
            }
            new_ids.insert(*item, found);
        }
        if let Some(new) = &new_ids[item] {
            j.remapped.insert(old.clone(), Some(new.clone()));
        }
    }
    for p in &mut j.playlists {
        let pending = p
            .songs
            .iter()
            .any(|s| j.songs.contains_key(s) && !j.remapped.contains_key(s));
        if p.done || pending {
            continue;
        }
        let now: Vec<String> = nav
            .playlist_songs(&p.id)
            .await?
            .into_iter()
            .map(|s| s.id)
            .collect();
        let want = merged_playlist(&p.songs, &now, &j.remapped);
        if want != now && !want.is_empty() {
            nav.replace_playlist(&p.id, &want).await?;
            logi!("  Updated the playlist {}", p.name);
        }
        p.done = true;
    }
    save(path, j)?;
    ensure!(
        lost.is_empty(),
        "Navidrome doesn't show these merged songs yet, so playlists with them weren't changed: {}",
        lost.join(", ")
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jspf_sync_core::musicbrainz::ReleaseTrack;

    fn item(id: u64, album_id: u64, track: u32, title: &str) -> Item {
        Item {
            id,
            album_id,
            disc: 1,
            track,
            title: title.into(),
            artist: "Artist".into(),
            album: "LP".into(),
            recording: None,
            length: Some(100),
            format: "MP3".into(),
            bitrate: 320,
            path: format!("/nowhere/{id}.mp3").into(),
            on_disk: true,
            slot: None,
            best: false,
        }
    }

    fn release() -> Release {
        let t = |disc, position, title: &str, rec: &str| ReleaseTrack {
            disc,
            position,
            title: title.into(),
            artist: "Artist".into(),
            recording_mbid: rec.into(),
            track_mbid: None,
            length_secs: Some(100),
        };
        Release {
            mbid: "rel".into(),
            title: "LP".into(),
            artist: "Artist".into(),
            date: None,
            country: None,
            release_group_mbid: None,
            tracks: vec![
                t(1, 1, "One", "r1"),
                t(1, 2, "Two", "r2"),
                t(2, 1, "One", "r3"),
            ],
        }
    }

    #[test]
    fn slots_follow_the_numbering_setting() {
        let nums = |per| {
            release_slots(&release(), per)
                .iter()
                .map(|s| (s.number, s.total.unwrap()))
                .collect::<Vec<_>>()
        };
        assert_eq!(nums(false), [(1, 3), (2, 3), (3, 3)]);
        assert_eq!(nums(true), [(1, 2), (2, 2), (1, 1)]);
    }

    #[test]
    fn files_pair_by_recording_then_title() {
        let slots = release_slots(&release(), false);
        let mut by_rec = item(1, 1, 9, "Renamed");
        by_rec.recording = Some("R2".into());
        assert_eq!(pair(&by_rec, &slots), Some(1));
        assert_eq!(pair(&item(2, 1, 1, "one"), &slots), Some(0));
        let mut disc2 = item(3, 1, 1, "One");
        disc2.disc = 2;
        assert_eq!(pair(&disc2, &slots), Some(2));
        let mut long = item(4, 1, 2, "Two");
        long.length = Some(500);
        assert_eq!(pair(&long, &slots), None);
        assert_eq!(pair(&item(5, 1, 4, "Bonus"), &slots), None);
    }

    #[test]
    fn own_tags_make_slots_and_best_prefers_lossless() {
        let mut items = vec![
            item(1, 1, 1, "One"),
            item(2, 2, 1, "One"),
            item(3, 2, 2, "Two"),
        ];
        items[1].format = "FLAC".into();
        items[1].bitrate = 100;
        let slots = own_slots(&mut items);
        assert_eq!(slots.len(), 2);
        mark_best(&mut items, 2, 1);
        let best: Vec<u64> = items.iter().filter(|i| i.best).map(|i| i.id).collect();
        assert_eq!(best, [2, 3]);
    }

    #[test]
    fn a_song_that_could_be_two_files_is_fine_only_if_they_end_up_the_same() {
        let items = [item(1, 1, 1, "One"), item(2, 2, 1, "One")];
        let song = Song {
            id: "s".into(),
            title: "One".into(),
            album: Some("LP".into()),
            track: Some(1),
            duration: Some(100),
            ..Song::default()
        };
        let same = BTreeMap::from([(1, Some(1)), (2, Some(1))]);
        assert_eq!(song_outcome(&song, &items, &same).unwrap(), Some(Some(1)));
        let split = BTreeMap::from([(1, Some(1)), (2, Some(2))]);
        assert!(song_outcome(&song, &items, &split).is_err());
        let other = Song {
            album: Some("Other".into()),
            ..song
        };
        assert_eq!(song_outcome(&other, &items, &same).unwrap(), None);
    }

    #[test]
    fn playlists_keep_order_collapse_duplicates_and_respect_edits() {
        let ids = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        let map = BTreeMap::from([
            ("a".to_string(), Some("n".to_string())),
            ("b".to_string(), Some("n".to_string())),
            ("x".to_string(), None),
        ]);
        // Navidrome already dropped a, b and x; the user removed r and added z.
        let got = merged_playlist(&ids("1 a 2 b x r a"), &ids("1 2 z"), &map);
        assert_eq!(got, ids("1 n 2 n z"));
        assert_eq!(merged_playlist(&ids("a b"), &ids("n"), &map), ids("n"));
        assert_eq!(merged_playlist(&ids("a 1"), &ids("a 1"), &map), ids("n 1"));
    }

    /// A plan of two albums with one file each, on disk, plus its choices.
    fn small(name: &str) -> (PathBuf, Plan, Choices) {
        let dir = std::env::temp_dir().join(format!("jspf-merge-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut items = vec![item(1, 1, 1, "One"), item(2, 2, 1, "One")];
        for i in &mut items {
            i.path = dir.join(format!("{}.mp3", i.id));
            std::fs::write(&i.path, "x").unwrap();
        }
        let slots = own_slots(&mut items);
        let album = |id: u64| Album {
            id,
            albumartist: "Artist".into(),
            album: "LP".into(),
            year: String::new(),
            release_mbid: None,
            tracks: 1,
            cover: None,
            row: Row::from([("album".into(), format!("LP {id}"))]),
        };
        let plan = Plan {
            base: 1,
            albums: vec![album(1), album(2)],
            fields: vec![],
            from_release: false,
            dead_release: false,
            slots,
            items,
            playlists: vec![],
            fingerprint: "f".into(),
            discs: 0,
        };
        let c = Choices {
            ids: vec![1, 2],
            base: 1,
            fields: BTreeMap::from([("album".into(), 2)]),
            items: vec![
                Assign {
                    id: 1,
                    slot: Some(0),
                    keep: true,
                },
                Assign {
                    id: 2,
                    slot: Some(0),
                    keep: false,
                },
            ],
            fingerprint: "f".into(),
            delete: 1,
        };
        (dir, plan, c)
    }

    #[test]
    fn choices_become_a_journal() {
        let (dir, plan, c) = small("ok");
        let j = build(&plan, &c).unwrap();
        assert_eq!((j.base, &j.sources[..]), (1, &[2][..]));
        assert_eq!(j.drop[0].id, 2);
        assert!(j.keep[0].set.contains(&("album".into(), "LP 2".into())));
        assert!(j.keep[0].set.contains(&("album_id".into(), "1".into())));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unsafe_choices_are_refused() {
        let (dir, plan, good) = small("bad");
        let refused = |f: &dyn Fn(&mut Choices)| {
            let mut c = good.clone();
            f(&mut c);
            build(&plan, &c).unwrap_err().to_string()
        };
        assert!(refused(&|c| c.fingerprint = "old".into()).contains("changed"));
        assert!(refused(&|c| c.delete = 0).contains("confirmed"));
        assert!(refused(&|c| c.items[1].keep = true).contains("only one"));
        assert!(refused(&|c| c.items[1].id = 99).contains("exactly"));
        assert!(refused(&|c| c.items[0].slot = Some(7)).contains("slot"));
        assert!(refused(&|c| c.fields = BTreeMap::from([("album".into(), 5)])).contains("part"));
        assert!(refused(&|c| c.fields = BTreeMap::from([("path".into(), 1)])).contains("unknown"));
        assert!(refused(&|c| {
            c.items.iter_mut().for_each(|i| i.keep = false);
            c.delete = 2;
        })
        .contains("at least one"));
        let mut same_file = plan.clone();
        same_file.items[1].path = same_file.items[0].path.clone();
        assert!(build(&same_file, &good)
            .unwrap_err()
            .to_string()
            .contains("both"));
        std::fs::remove_file(&plan.items[0].path).unwrap();
        assert!(refused(&|_| {}).contains("missing on disk"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
