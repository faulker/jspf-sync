//! One album's page: its songs lined up with its MusicBrainz tracklist, and
//! the changes the page can make (tags, refresh, delete, replacing a file).
//!
//! [`detail`] only reads. The others change beets and files on disk; callers
//! hold the busy slot and the library lock while they run.

use crate::albummerge::{self, Item, Slot};
use crate::beets::Beets;
use crate::filetags::{self, FileTag};
use crate::incomplete::{Cache, IncompleteAlbum, MissingTrack};
use crate::jspf::WantedTrack;
use anyhow::{bail, ensure, Context, Result};
use lofty::config::WriteOptions;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::tag::{Tag, TagExt};
use rand::distributions::{Alphanumeric, DistString};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// How far a replacement's length may be from the song's, in seconds.
const LENGTH_SLACK: u32 = 10;

/// What a row of the page is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RowState {
    /// In beets, with its file on disk.
    Have,
    /// In beets, but not on the release.
    Bonus,
    /// In beets, but its file isn't on disk.
    Gone,
    /// On the release, but not in beets.
    Missing,
}

/// One song of the album, in beets or missing.
#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub state: RowState,
    pub disc: u32,
    pub track: u32,
    pub title: String,
    pub artist: String,
    /// Seconds.
    pub length: Option<u32>,
    pub recording: Option<String>,
    /// Why the last fetch of a missing song failed.
    pub note: Option<String>,
    /// Missing, but the user doesn't want it.
    pub ignored: bool,
    /// The file, unless the song is missing.
    pub item: Option<Item>,
}

/// Everything the page shows.
#[derive(Debug, Clone, Serialize)]
pub struct Detail {
    pub album_id: u64,
    pub albumartist: String,
    pub album: String,
    pub year: Option<u32>,
    pub release_mbid: Option<String>,
    pub release_group_mbid: Option<String>,
    pub rows: Vec<Row>,
    /// Why missing songs may be incomplete.
    pub notice: Option<String>,
}

impl Detail {
    /// The missing songs as an entry of the incomplete list, `None` when
    /// nothing that can be fetched is missing.
    pub fn incomplete(&self) -> Option<IncompleteAlbum> {
        let missing: Vec<MissingTrack> = self
            .rows
            .iter()
            .filter(|r| r.state == RowState::Missing)
            .filter_map(|r| {
                Some(MissingTrack {
                    disc: r.disc,
                    track: r.track,
                    title: r.title.clone(),
                    artist: r.artist.clone(),
                    recording_mbid: r.recording.clone()?,
                    length_secs: r.length,
                    note: None,
                })
            })
            .collect();
        (!missing.is_empty()).then_some(IncompleteAlbum {
            album_id: self.album_id,
            release_mbid: self.release_mbid.clone()?,
            release_group_mbid: self.release_group_mbid.clone(),
            albumartist: self.albumartist.clone(),
            album: self.album.clone(),
            year: self.year,
            missing,
            tried_at: None,
            attempts: 0,
            last_error: None,
        })
    }
}

/// The album's songs as beets has them.
pub async fn items(beets: &Beets, album: u64) -> Result<Vec<Item>> {
    let rows = beets
        .rows(false, albummerge::ITEM_FIELDS, &format!("album_id:{album}"))
        .await?;
    let items: Vec<Item> = rows.iter().filter_map(albummerge::item_from).collect();
    ensure!(
        items.len() == rows.len(),
        "could not read every song of album {album}"
    );
    Ok(items)
}

/// Read the album. When MusicBrainz can't say what's on it, the missing songs
/// come from the last scan.
pub async fn detail(ctx: &albummerge::Ctx<'_>, cache: &Cache, album: u64) -> Result<Detail> {
    let fields = [
        "id",
        "albumartist",
        "album",
        "year",
        "mb_albumid",
        "mb_releasegroupid",
    ];
    let rows = ctx
        .beets
        .rows(true, &fields, &format!("id:{album}"))
        .await?;
    let row = rows
        .first()
        .with_context(|| format!("beets has no album {album}"))?;
    let mut items = items(ctx.beets, album).await?;
    let release_mbid = albummerge::opt(row, "mb_albumid");
    let mut notice = None;
    let mut slots = None;
    match &release_mbid {
        Some(mbid) => match albummerge::cached_release(ctx, mbid).await {
            Ok(r) => slots = Some(albummerge::release_slots(&r, false)),
            Err(e) => notice = Some(format!("MusicBrainz couldn't be asked for the tracklist, so missing songs are from the last scan: {e:#}")),
        },
        None => notice = Some("beets has no MusicBrainz release for this album, so missing songs can't be listed.".into()),
    }
    let cached = cache.albums.iter().find(|a| a.album_id == album);
    let rows = match slots {
        Some(slots) => {
            for i in &mut items {
                i.slot = albummerge::pair(i, &slots);
            }
            line_up(slots, items, true, cached)
        }
        None => {
            let slots = albummerge::own_slots(&mut items);
            line_up(slots, items, false, cached)
        }
    };
    Ok(Detail {
        album_id: album,
        albumartist: albummerge::get(row, "albumartist").into(),
        album: albummerge::get(row, "album").into(),
        year: albummerge::get(row, "year").parse().ok().filter(|y| *y > 0),
        release_group_mbid: albummerge::opt(row, "mb_releasegroupid"),
        release_mbid,
        rows,
        notice,
    })
}

/// Rows in album order. With the release's slots an empty one is missing;
/// otherwise the missing songs are the last scan's.
fn line_up(
    slots: Vec<Slot>,
    items: Vec<Item>,
    from_release: bool,
    cached: Option<&IncompleteAlbum>,
) -> Vec<Row> {
    let have = |i: Item, bonus: bool| Row {
        state: match (i.path.is_file(), bonus) {
            (false, _) => RowState::Gone,
            (true, true) => RowState::Bonus,
            (true, false) => RowState::Have,
        },
        disc: i.disc,
        track: i.track,
        title: i.title.clone(),
        artist: i.artist.clone(),
        length: i.length,
        recording: i.recording.clone(),
        note: None,
        ignored: false,
        item: Some(i),
    };
    let missing = |disc, track, title, artist, length, recording: Option<String>| Row {
        state: RowState::Missing,
        disc,
        track,
        title,
        artist,
        length,
        note: cached
            .and_then(|a| {
                a.missing
                    .iter()
                    .find(|t| Some(&t.recording_mbid) == recording.as_ref())
            })
            .and_then(|t| t.note.clone()),
        recording,
        ignored: false,
        item: None,
    };
    let (placed, bonus): (Vec<Item>, Vec<Item>) = items.into_iter().partition(|i| i.slot.is_some());
    let mut rows = Vec::new();
    for (n, s) in slots.into_iter().enumerate() {
        let mine: Vec<&Item> = placed.iter().filter(|i| i.slot == Some(n)).collect();
        if mine.is_empty() && from_release {
            rows.push(missing(s.disc, s.track, s.title, s.artist, s.length, s.recording));
        } else {
            for i in mine {
                rows.push(Row {
                    disc: s.disc,
                    track: s.track,
                    ..have(i.clone(), false)
                });
            }
        }
    }
    rows.extend(bonus.into_iter().map(|i| have(i, true)));
    if !from_release {
        for t in cached.iter().flat_map(|a| &a.missing) {
            rows.push(missing(
                t.disc,
                t.track,
                t.title.clone(),
                t.artist.clone(),
                t.length_secs,
                Some(t.recording_mbid.clone()),
            ));
        }
        rows.sort_by_key(|r| (r.disc, r.track));
    }
    rows
}

/// The song `id`, if it's on `album`.
pub async fn song(beets: &Beets, album: u64, id: u64) -> Result<Item> {
    albummerge::current(beets, id)
        .await?
        .filter(|i| i.album_id == album)
        .with_context(|| format!("song {id} isn't on this album any more; reload the page"))
}

/// Album fields the page can edit, with the fields that repeat the same name.
const ALBUM_FIELDS: &[(&str, &[&str])] = &[
    (
        "albumartist",
        &[
            "albumartists",
            "albumartist_sort",
            "albumartists_sort",
            "albumartist_credit",
            "albumartists_credit",
        ],
    ),
    ("album", &[]),
    ("year", &[]),
];

/// Song fields with other fields that repeat the same name, which follow an
/// edit unless they're edited too.
const SONG_REPEATS: &[&str] = &["artist", "albumartist"];

/// Song fields that describe the file or belong to beets itself.
const LOCKED: &[&str] = &[
    "added",
    "album_id",
    "bitdepth",
    "bitrate",
    "bitrate_mode",
    "channels",
    "encoder_info",
    "encoder_settings",
    "filesize",
    "format",
    "id",
    "length",
    "mtime",
    "path",
    "samplerate",
    "singleton",
];

/// What a song field holds, so a typo isn't silently stored as 0 by beets.
enum Kind {
    Whole,
    Decimal,
    YesNo,
    Text,
}

/// The kind of a song field.
fn kind(field: &str) -> Kind {
    match field {
        "year" | "month" | "day" | "original_year" | "original_month" | "original_day"
        | "track" | "tracktotal" | "disc" | "disctotal" | "bpm" | "discogs_albumid"
        | "discogs_artistid" | "discogs_labelid" => Kind::Whole,
        "rg_track_gain" | "rg_track_peak" | "rg_album_gain" | "rg_album_peak"
        | "r128_track_gain" | "r128_album_gain" => Kind::Decimal,
        "comp" => Kind::YesNo,
        _ => Kind::Text,
    }
}

/// One beets field of a song.
#[derive(Debug, Serialize)]
pub struct BeetsTag {
    pub key: String,
    pub value: String,
    pub locked: bool,
}

/// Every tag of a song: beets' fields, and what's inside its file.
#[derive(Debug, Serialize)]
pub struct SongTags {
    pub beets: Vec<BeetsTag>,
    /// What the file's tags are called, such as "ID3v2".
    pub file_kind: Option<&'static str>,
    pub file: Vec<FileTag>,
    /// Why the file's tags can't be shown.
    pub file_error: Option<String>,
}

/// An edit of a song's tags. Only what changed is given.
#[derive(Debug, Default, Deserialize)]
pub struct SongEdit {
    /// beets fields. An empty value clears the field.
    #[serde(default)]
    pub beets: BTreeMap<String, String>,
    /// Tags inside the file.
    #[serde(default)]
    pub file: filetags::Edits,
}

/// Read every tag of a song.
pub async fn song_tags(beets: &Beets, album: u64, id: u64) -> Result<SongTags> {
    let item = song(beets, album, id).await?;
    let (mut fields, flexible) = beets.item_fields().await?;
    fields.extend(flexible);
    let fields: Vec<&str> = fields.iter().map(String::as_str).collect();
    let values = beets
        .item_values(id, &fields)
        .await?
        .with_context(|| format!("beets has no song {id}"))?;
    let tags = values
        .into_iter()
        .map(|(key, value)| BeetsTag {
            locked: LOCKED.contains(&key.as_str()),
            key,
            value,
        })
        .collect();
    let (file_kind, file, file_error) = if item.path.is_file() {
        match filetags::read(&item.path) {
            Ok((kind, tags)) => (Some(kind), tags, None),
            Err(e) => (None, Vec::new(), Some(format!("{e:#}"))),
        }
    } else {
        (None, Vec::new(), Some("the file isn't on disk".into()))
    };
    Ok(SongTags {
        beets: tags,
        file_kind,
        file,
        file_error,
    })
}

/// Fields to set, with their values.
type Fields = Vec<(String, String)>;

/// Check an edit of beets fields. Returns the fields to set and the flexible
/// ones to delete. A name beets doesn't know becomes a new flexible field.
fn check_song(
    edit: &BTreeMap<String, String>,
    built_in: &[String],
) -> Result<(Fields, Vec<String>)> {
    let known = |k: &str| built_in.iter().any(|f| f == k);
    let (mut set, mut delete) = (Vec::new(), Vec::new());
    for (key, raw) in edit {
        ensure!(
            key.len() <= 100
                && key.starts_with(|c: char| c.is_ascii_lowercase())
                && key.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
            "“{key}” isn't a usable field name; use lowercase letters, numbers and _"
        );
        ensure!(!LOCKED.contains(&key.as_str()), "{key} can't be edited here");
        let text = raw.trim();
        let value = match kind(key) {
            Kind::Whole if text.is_empty() => "0".to_string(),
            Kind::Whole => {
                let max = if key.starts_with("discogs_") { u32::MAX } else { 9999 };
                ensure!(
                    text.parse::<u32>().is_ok_and(|n| n <= max),
                    "{key} must be a number from 0 to {max}"
                );
                text.to_string()
            }
            Kind::Decimal => {
                ensure!(
                    text.is_empty() || text.parse::<f64>().is_ok_and(f64::is_finite),
                    "{key} must be a number"
                );
                text.to_string()
            }
            Kind::YesNo => match text.to_ascii_lowercase().as_str() {
                "true" | "yes" | "1" => "true".into(),
                "false" | "no" | "0" | "" => "false".into(),
                _ => bail!("{key} must be true or false"),
            },
            Kind::Text => {
                ensure!(
                    !text.is_empty()
                        || !matches!(key.as_str(), "title" | "artist" | "album" | "albumartist"),
                    "{key} can't be empty"
                );
                ensure!(
                    text.len() <= 100_000
                        && !text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')),
                    "{key} is too long or has unusual characters"
                );
                text.to_string()
            }
        };
        if value.is_empty() && !known(key) {
            delete.push(key.clone());
            continue;
        }
        if SONG_REPEATS.contains(&key.as_str()) {
            let one = key.clone();
            let many = format!("{key}s");
            for base in [&one, &many] {
                for end in ["", "_sort", "_credit"] {
                    let f = format!("{base}{end}");
                    if f != *key && known(&f) && !edit.contains_key(&f) {
                        set.push((f, value.clone()));
                    }
                }
            }
        }
        set.push((key.clone(), value));
    }
    Ok((set, delete))
}

/// Check an edit. Returns the fields to set; repeated names only where this
/// beets version has that field (`known`).
fn check_tags(
    allowed: &[(&str, &[&str])],
    edit: &BTreeMap<String, String>,
    known: &BTreeSet<String>,
) -> Result<Vec<(String, String)>> {
    ensure!(!edit.is_empty(), "nothing was changed");
    let mut set = Vec::new();
    for (key, raw) in edit {
        let Some((_, same)) = allowed.iter().find(|(k, _)| k == key) else {
            bail!("{key} can't be edited here");
        };
        let value = raw.trim();
        if key == "year" {
            ensure!(
                value.parse::<u32>().is_ok_and(|n| n <= 9999),
                "{key} must be a number from 0 to 9999"
            );
        } else {
            ensure!(!value.is_empty(), "{key} can't be empty");
            ensure!(
                value.len() <= 500 && !value.chars().any(char::is_control),
                "{key} is too long or has unusual characters"
            );
        }
        set.push((key.clone(), value.to_string()));
        for s in same.iter().filter(|s| known.contains(**s)) {
            set.push((s.to_string(), value.to_string()));
        }
    }
    Ok(set)
}

/// Fields of `allowed` (and their repeats) this beets version has.
async fn known_fields(
    beets: &Beets,
    albums: bool,
    allowed: &[(&str, &[&str])],
    query: &str,
) -> Result<BTreeSet<String>> {
    let fields: Vec<&str> = allowed.iter().flat_map(|(_, s)| s.iter().copied()).collect();
    if fields.is_empty() {
        return Ok(BTreeSet::new());
    }
    // The id keeps a row of empty fields from reading as no row.
    let fields: Vec<&str> = std::iter::once("id").chain(fields).collect();
    let rows = beets.rows(albums, &fields, query).await?;
    Ok(rows.into_iter().flat_map(|r| r.into_keys()).collect())
}

/// Edit the album's own details on the album and every song, then move the
/// files to match.
pub async fn edit_album(beets: &Beets, album: u64, edit: &BTreeMap<String, String>) -> Result<()> {
    let known = known_fields(beets, true, ALBUM_FIELDS, &format!("id:{album}")).await?;
    let item_known = known_fields(beets, false, ALBUM_FIELDS, &format!("album_id:{album}")).await?;
    let set = check_tags(ALBUM_FIELDS, edit, &known)?;
    let item_set = check_tags(ALBUM_FIELDS, edit, &item_known)?;
    for i in items(beets, album).await? {
        beets.modify_item(i.id, &item_set, i.path.is_file()).await?;
    }
    beets.modify_album(album, &set).await?;
    beets.move_album(album).await
}

/// Edit a song's tags, then move the files to match. beets' fields go first
/// (into the file too), then the file's own tags, which beets reads back.
pub async fn edit_song(beets: &Beets, album: u64, id: u64, edit: &SongEdit) -> Result<()> {
    ensure!(
        !edit.beets.is_empty() || !edit.file.is_empty(),
        "nothing was changed"
    );
    let item = song(beets, album, id).await?;
    let (built_in, _) = beets.item_fields().await?;
    let (set, delete) = check_song(&edit.beets, &built_in)?;
    let on_disk = item.path.is_file();
    if !edit.file.is_empty() {
        ensure!(on_disk, "the song's file isn't on disk");
        filetags::check(&item.path, &edit.file)?;
    }
    beets.edit_item(id, &set, &delete, on_disk).await?;
    let in_file = async {
        if edit.file.is_empty() {
            return Ok(());
        }
        filetags::write(&item.path, &edit.file).map_err(|e| match edit.beets.is_empty() {
            true => e,
            false => e.context("beets' tags were saved, but the file's own were not"),
        })?;
        touch(&item.path)?;
        beets
            .update_item(id)
            .await
            .context("the file's tags were saved, but beets could not read them back")
    }
    .await;
    // beets' own edits may have changed the file's name either way.
    beets.move_album(album).await?;
    in_file
}

/// Read the files again (`beet update`): one song, or all of the album.
/// Refused when no file of the album can be seen, since beets would forget
/// them all just because a drive isn't mounted.
pub async fn refresh(beets: &Beets, album: u64, id: Option<u64>) -> Result<()> {
    let all = items(beets, album).await?;
    ensure!(
        all.iter().any(|i| i.path.is_file()),
        "none of this album's files can be found, so nothing was changed. Is the music drive mounted? Delete removes the album from beets."
    );
    match id {
        Some(id) => {
            song(beets, album, id).await?;
            beets.update_item(id).await
        }
        None => beets.update_album(album).await,
    }
}

/// Permanently delete songs, files included. `ids` must be every song the
/// page showed (for the album) or the one song; returns whether the album is
/// now gone.
pub async fn delete(beets: &Beets, album: u64, ids: &BTreeSet<u64>, whole: bool) -> Result<bool> {
    let now: BTreeSet<u64> = items(beets, album).await?.iter().map(|i| i.id).collect();
    if whole {
        ensure!(
            &now == ids,
            "the album changed since the page was loaded; nothing was deleted"
        );
    } else {
        ensure!(
            !ids.is_empty() && ids.is_subset(&now),
            "the song isn't on this album any more; nothing was deleted"
        );
    }
    if &now == ids {
        // beets deletes the cover with the last song, so it must be ours alone.
        let covers = beets.rows(true, &["id", "artpath"], "").await?;
        let mine = covers
            .iter()
            .find(|r| albummerge::get(r, "id") == album.to_string())
            .and_then(|r| albummerge::opt(r, "artpath"));
        let shared = covers.iter().any(|r| {
            albummerge::get(r, "id") != album.to_string()
                && mine.is_some()
                && albummerge::opt(r, "artpath") == mine
        });
        ensure!(
            !shared,
            "another album uses the same cover file, which would be deleted too; merge them first"
        );
    }
    if now.is_empty() {
        beets.forget_album(album).await?;
        return Ok(true);
    }
    for id in ids {
        beets.remove_item(*id).await?;
        logi!("Deleted song {id}");
    }
    Ok(beets.album_name(album).await?.is_none())
}

/// What to search slskd for to replace `item`.
pub fn wanted(item: &Item) -> WantedTrack {
    WantedTrack {
        title: item.title.clone(),
        artist: item.artist.clone(),
        album: Some(item.album.clone()),
        duration_secs: item.length,
        mbid: item.recording.clone(),
    }
}

/// Put the downloaded file `new` in the place of `item`'s, keeping beets'
/// tags for it. The old file is only deleted once beets has the new one; on
/// any failure it's put back.
pub async fn replace_file(beets: &Beets, item: &Item, new: &Path) -> Result<()> {
    let now = song(beets, item.album_id, item.id).await?;
    ensure!(now.path == item.path, "the song's file moved meanwhile");
    let audio = lofty::read_from_path(new)
        .with_context(|| format!("{} isn't a readable audio file", new.display()))?;
    let length = audio.properties().duration().as_secs() as u32;
    if let Some(want) = item.length {
        ensure!(
            want.abs_diff(length) <= LENGTH_SLACK,
            "the download is {length}s long but the song is {want}s"
        );
    }
    let ext = new
        .extension()
        .and_then(|e| e.to_str())
        .context("the download has no file extension")?
        .to_ascii_lowercase();
    let old = item.path.clone();
    let same_type = old
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(&ext));
    let dest = if same_type { old.clone() } else { old.with_extension(&ext) };
    ensure!(
        same_type || !dest.exists(),
        "{} already exists",
        dest.display()
    );
    let dir = old.parent().context("the song's file has no folder")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let tag = Alphanumeric.sample_string(&mut rand::thread_rng(), 8);
    // Beside the old file, so the swap itself is two renames.
    let incoming = dir.join(format!(".jspf-new-{tag}.{ext}"));
    let backup = dir.join(format!(".jspf-old-{tag}"));
    let had_old = old.is_file();
    let staged = std::fs::copy(new, &incoming)
        .with_context(|| format!("copying the download to {}", incoming.display()));
    if let Err(e) = staged {
        let _ = std::fs::remove_file(&incoming);
        return Err(e);
    }
    if had_old {
        if let Err(e) = keep_pictures(&old, &incoming) {
            logw!("  could not keep the embedded cover: {e:#}");
        }
        if let Err(e) = std::fs::rename(&old, &backup) {
            let _ = std::fs::remove_file(&incoming);
            return Err(e).with_context(|| format!("setting {} aside", old.display()));
        }
    }
    let swapped = async {
        std::fs::rename(&incoming, &dest)
            .with_context(|| format!("moving the download to {}", dest.display()))?;
        adopt(beets, item.id, &dest, !same_type).await
    }
    .await;
    if let Err(e) = swapped {
        let _ = std::fs::remove_file(&incoming);
        let _ = std::fs::remove_file(&dest);
        if had_old {
            std::fs::rename(&backup, &old).with_context(|| {
                format!(
                    "{e:#}; and the old file could not be put back, it's at {}",
                    backup.display()
                )
            })?;
        }
        // Only worth doing with a file there: beets forgets a song without one.
        if let Err(undo) = restore(beets, item.id, &old, !same_type, had_old).await {
            logw!("  putting beets back as it was failed: {undo:#}");
        }
        return Err(e.context("the old file was kept"));
    }
    if had_old {
        std::fs::remove_file(&backup)
            .with_context(|| format!("deleting the old file {}", backup.display()))?;
    }
    Ok(())
}

/// Make beets use the file at `dest` for a song: its tags are written into
/// the file, then the format and bitrate are read from it.
async fn adopt(beets: &Beets, id: u64, dest: &Path, moved: bool) -> Result<()> {
    if moved {
        set_path(beets, id, dest).await?;
    }
    beets.write_item(id).await?;
    touch(dest)?;
    beets.update_item(id).await?;
    let now = albummerge::current(beets, id)
        .await?
        .context("beets dropped the song")?;
    ensure!(now.path.is_file(), "beets lost track of the new file");
    Ok(())
}

/// Undo [`adopt`] once the old file is back.
async fn restore(beets: &Beets, id: u64, old: &Path, moved: bool, had_old: bool) -> Result<()> {
    if moved {
        set_path(beets, id, old).await?;
    }
    if had_old {
        touch(old)?;
        beets.update_item(id).await?;
    }
    Ok(())
}

/// Change the path beets has for a song, without moving anything.
async fn set_path(beets: &Beets, id: u64, path: &Path) -> Result<()> {
    let path = path.to_str().context("the file's path isn't valid text")?;
    let set = [("path".to_string(), path.to_string())];
    beets.modify_item(id, &set, false).await
}

/// Date a file just ahead, so `beet update` doesn't skip it as unchanged.
fn touch(path: &Path) -> Result<()> {
    std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|f| f.set_modified(SystemTime::now() + Duration::from_secs(2)))
        .with_context(|| format!("dating {}", path.display()))
}

/// Copy the covers embedded in `from` into `to`, when `to` has none.
fn keep_pictures(from: &Path, to: &PathBuf) -> Result<()> {
    let old = lofty::read_from_path(from)?;
    let pictures: Vec<_> = old.tags().iter().flat_map(|t| t.pictures()).collect();
    let mut new = lofty::read_from_path(to)?;
    if pictures.is_empty() || new.tags().iter().any(|t| !t.pictures().is_empty()) {
        return Ok(());
    }
    if new.primary_tag().is_none() {
        let kind = new.primary_tag_type();
        new.insert_tag(Tag::new(kind));
    }
    let tag = new.primary_tag_mut().context("the file has no writable tag")?;
    for p in pictures {
        tag.push_picture(p.clone());
    }
    tag.save_to_path(to, WriteOptions::default())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: u64, slot: Option<usize>, path: &Path) -> Item {
        Item {
            id,
            album_id: 1,
            disc: 1,
            track: 9,
            title: format!("T{id}"),
            artist: "A".into(),
            album: "B".into(),
            recording: None,
            length: Some(3),
            format: "MP3".into(),
            bitrate: 320,
            path: path.into(),
            on_disk: true,
            slot,
            best: true,
        }
    }

    fn slot(track: u32) -> Slot {
        Slot {
            disc: 1,
            track,
            number: track,
            total: None,
            title: format!("S{track}"),
            artist: "A".into(),
            length: None,
            recording: Some(format!("rec-{track}")),
            release_track: None,
        }
    }

    fn cached() -> IncompleteAlbum {
        IncompleteAlbum {
            album_id: 1,
            release_mbid: "rel".into(),
            release_group_mbid: None,
            albumartist: "A".into(),
            album: "B".into(),
            year: None,
            missing: vec![MissingTrack {
                disc: 1,
                track: 2,
                title: "S2".into(),
                artist: "A".into(),
                recording_mbid: "rec-2".into(),
                length_secs: None,
                note: Some("not found".into()),
            }],
            tried_at: None,
            attempts: 0,
            last_error: None,
        }
    }

    #[test]
    fn rows_line_up_with_the_release() {
        let here = std::env::current_exe().unwrap();
        let gone = Path::new("/nope/x.mp3");
        let items = vec![item(1, Some(0), &here), item(2, Some(2), gone), item(3, None, &here)];
        let rows = line_up(vec![slot(1), slot(2), slot(3)], items, true, Some(&cached()));
        let got: Vec<_> = rows.iter().map(|r| (r.state, r.track)).collect();
        assert_eq!(
            got,
            vec![
                (RowState::Have, 1),
                (RowState::Missing, 2),
                (RowState::Gone, 3),
                (RowState::Bonus, 9)
            ]
        );
        assert_eq!(rows[1].note.as_deref(), Some("not found"));
    }

    #[test]
    fn without_a_release_the_last_scan_says_whats_missing() {
        let here = std::env::current_exe().unwrap();
        let rows = line_up(vec![slot(9)], vec![item(1, Some(0), &here)], false, Some(&cached()));
        let got: Vec<_> = rows.iter().map(|r| (r.state, r.track)).collect();
        assert_eq!(got, vec![(RowState::Missing, 2), (RowState::Have, 9)]);
    }

    #[test]
    fn only_listed_album_tags_with_sane_values_are_set() {
        let edit = |k: &str, v: &str| BTreeMap::from([(k.to_string(), v.to_string())]);
        let known = BTreeSet::from(["albumartists".to_string()]);
        let ok = |k, v| check_tags(ALBUM_FIELDS, &edit(k, v), &known);
        assert_eq!(
            ok("albumartist", " X ").unwrap(),
            vec![("albumartist".into(), "X".into()), ("albumartists".into(), "X".into())]
        );
        for (k, v) in [("path", "/etc/x"), ("album", " "), ("year", "a"), ("year", "-1"), ("album", "a\nb")] {
            assert!(ok(k, v).is_err(), "{k}={v}");
        }
        assert!(check_tags(ALBUM_FIELDS, &BTreeMap::new(), &known).is_err());
    }

    #[test]
    fn song_tags_are_checked_by_kind() {
        let built_in: Vec<String> = ["artist", "artists", "artist_sort", "year", "comp", "lyrics", "rg_track_gain"]
            .map(String::from)
            .to_vec();
        let check = |e: &[(&str, &str)]| {
            let e = e.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            check_song(&e, &built_in)
        };
        let set = |e: &[(&str, &str)]| check(e).unwrap().0;
        let pairs = |p: &[(&str, &str)]| -> Vec<(String, String)> {
            p.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
        };
        assert_eq!(set(&[("artist", "X")]), pairs(&[("artist_sort", "X"), ("artists", "X"), ("artist", "X")]));
        // A repeated name that's edited too keeps its own value.
        assert_eq!(
            set(&[("artist", "X & Y"), ("artists", "X; Y")]),
            pairs(&[("artist_sort", "X & Y"), ("artist", "X & Y"), ("artists", "X; Y")])
        );
        assert_eq!(set(&[("year", ""), ("comp", "Yes")]), pairs(&[("comp", "true"), ("year", "0")]));
        assert_eq!(set(&[("lyrics", "")]), pairs(&[("lyrics", "")]));
        assert_eq!(check(&[("mood", "")]).unwrap().1, vec!["mood"]);
        for bad in [("path", "/x"), ("id", "2"), ("year", "a"), ("comp", "maybe"), ("rg_track_gain", "loud"), ("a=b", "x"), ("-x", "y"), ("artist", "")] {
            assert!(check(&[bad]).is_err(), "{bad:?}");
        }
    }
}
