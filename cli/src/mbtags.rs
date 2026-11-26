//! Write MusicBrainz ids into a downloaded file before a release-pinned
//! beets import, so beets knows exactly which recording of which release the
//! file is.
//!
//! Soulseek files often carry tags from another edition (or none), and in
//! album mode beets assigns files to the release's tracks by distance. A
//! matching `mb_trackid` is the strongest part of that distance, so with it
//! set the file lands on the right track instead of a near miss (or a weak
//! match quiet mode skips). lofty's keys map to the same frames beets reads:
//! the `http://musicbrainz.org` UFID for MP3, `MUSICBRAINZ_TRACKID` for
//! Vorbis/FLAC, and the iTunes freeform atoms for MP4.

use anyhow::{bail, ensure, Context, Result};
use jspf_sync_core::jspf::WantedTrack;
use jspf_sync_core::musicbrainz::{Release, ReleaseTrack};
use lofty::config::WriteOptions;
use lofty::file::TaggedFileExt;
use lofty::tag::{ItemKey, Tag, TagExt};
use std::ops::Range;
use std::path::Path;

/// The ids and names to write for one file.
#[derive(Debug, Clone, PartialEq)]
pub struct Ids<'a> {
    pub release_mbid: &'a str,
    pub album: &'a str,
    pub albumartist: &'a str,
    /// The track: `mbid` is its recording id, plus its title and artist.
    pub track: &'a WantedTrack,
}

/// Set the recording id, release id, title, artist, album and album artist
/// in the file's main tag (adding one if it has none). The release track id
/// is removed, since one from another edition would contradict the rest.
/// Does nothing when the track has no recording id.
pub fn write(path: &Path, ids: &Ids<'_>) -> Result<()> {
    let Some(rec) = ids
        .track
        .mbid
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    else {
        return Ok(());
    };
    edit(path, &|tag| {
        tag.insert_text(ItemKey::MusicBrainzRecordingId, rec.to_string());
        tag.insert_text(ItemKey::MusicBrainzReleaseId, ids.release_mbid.to_string());
        tag.remove_key(ItemKey::MusicBrainzTrackId);
        let mut text = |key, value: &str| {
            if !value.trim().is_empty() {
                tag.insert_text(key, value.to_string());
            }
        };
        text(ItemKey::TrackTitle, &ids.track.title);
        text(ItemKey::TrackArtist, &ids.track.artist);
        text(ItemKey::AlbumTitle, ids.album);
        text(ItemKey::AlbumArtist, ids.albumartist);
    })
}

/// Make the file say it is `track` of `release`, whatever it said before:
/// tags that identify an edition are set, or cleared when the release has no
/// value for them. Artwork, genre, lyrics and comments are kept.
pub fn force(path: &Path, release: &Release, track: &ReleaseTrack) -> Result<()> {
    let (disc, position) = (track.disc.to_string(), track.position.to_string());
    let set: [(ItemKey, Option<&str>); 21] = [
        (ItemKey::MusicBrainzRecordingId, Some(&track.recording_mbid)),
        (ItemKey::MusicBrainzTrackId, track.track_mbid.as_deref()),
        (ItemKey::MusicBrainzReleaseId, Some(&release.mbid)),
        (ItemKey::MusicBrainzReleaseGroupId, release.release_group_mbid.as_deref()),
        (ItemKey::MusicBrainzArtistId, None),
        (ItemKey::MusicBrainzReleaseArtistId, None),
        (ItemKey::TrackTitle, Some(&track.title)),
        (ItemKey::TrackArtist, Some(&track.artist)),
        (ItemKey::AlbumTitle, Some(&release.title)),
        (ItemKey::AlbumArtist, Some(&release.artist)),
        (ItemKey::TrackNumber, Some(&position)),
        (ItemKey::TrackTotal, None),
        (ItemKey::DiscNumber, Some(&disc)),
        (ItemKey::DiscTotal, None),
        (ItemKey::RecordingDate, release.date.as_deref()),
        (ItemKey::ReleaseCountry, release.country.as_deref()),
        (ItemKey::CatalogNumber, None),
        (ItemKey::Label, None),
        (ItemKey::Publisher, None),
        (ItemKey::Barcode, None),
        (ItemKey::OriginalMediaType, None),
    ];
    edit(path, &|tag| {
        for (key, _) in &set {
            tag.remove_key(*key);
        }
        for (key, value) in &set {
            if let Some(v) = value.filter(|v| !v.trim().is_empty()) {
                tag.insert_text(*key, v.to_string());
            }
        }
    })
}

/// Set the file's recording id and drop its release track id, for a single
/// track whose recording the user picked.
pub fn force_recording(path: &Path, recording: &str) -> Result<()> {
    edit(path, &|tag| {
        tag.insert_text(ItemKey::MusicBrainzRecordingId, recording.to_string());
        tag.remove_key(ItemKey::MusicBrainzTrackId);
    })
}

/// Change the file's main tag and save it. An MP3 whose tag can't be saved
/// because junk sits between its ID3 tag and its audio gets the junk removed
/// first, on a copy that replaces the file only once it is tagged and reads
/// back.
fn edit(path: &Path, change: &dyn Fn(&mut Tag)) -> Result<()> {
    let Err(err) = save(path, change) else {
        return Ok(());
    };
    if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("mp3")) {
        return Err(err);
    }
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let Some(junk) = mp3_junk(&bytes) else {
        return Err(err);
    };
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temp = path.with_file_name(format!(".jspf-fix-{}-{name}", std::process::id()));
    let fixed = std::fs::write(&temp, [&bytes[..junk.start], &bytes[junk.end..]].concat())
        .with_context(|| format!("writing {}", temp.display()))
        .and_then(|()| save(&temp, change))
        .and_then(|()| {
            lofty::read_from_path(&temp).context("reading the repaired file back")?;
            std::fs::rename(&temp, path).with_context(|| format!("replacing {}", path.display()))
        });
    if fixed.is_err() {
        let _ = std::fs::remove_file(&temp);
    } else {
        logi!("  removed {} bytes of junk before the audio in {name}", junk.len());
    }
    fixed
}

/// Apply `change` to the file's main tag (added if missing), in place.
fn save(path: &Path, change: &dyn Fn(&mut Tag)) -> Result<()> {
    let mut file = lofty::read_from_path(path)
        .with_context(|| format!("reading tags of {}", path.display()))?;
    if file.primary_tag().is_none() {
        let kind = file.primary_tag_type();
        file.insert_tag(Tag::new(kind));
    }
    let tag = file
        .primary_tag_mut()
        .context("the file has no writable tag")?;
    change(tag);
    tag.save_to_path(path, WriteOptions::default())
        .with_context(|| format!("writing tags to {}", path.display()))?;
    Ok(())
}

/// The bytes between an MP3's leading ID3v2 tag and its first audio frame.
/// `None` when there are none, or no run of frames is found.
fn mp3_junk(bytes: &[u8]) -> Option<Range<usize>> {
    let mut start = 0;
    if bytes.len() >= 10 && bytes.starts_with(b"ID3") {
        let size = bytes[6..10].iter().fold(0usize, |n, b| n << 7 | (b & 0x7F) as usize);
        let footer = if bytes[5] & 0x10 != 0 { 10 } else { 0 };
        start = 10 + size + footer;
    }
    let end = (start..bytes.len()).find(|at| frames_from(bytes, *at))?;
    (end > start).then_some(start..end)
}

/// Whether several Layer III frames follow one another starting at `at`, so
/// stray sync bytes in junk aren't taken for audio.
fn frames_from(bytes: &[u8], mut at: usize) -> bool {
    for _ in 0..4 {
        let Some(len) = bytes.get(at..).and_then(frame_len) else {
            return false;
        };
        at += len;
    }
    at <= bytes.len()
}

/// Length of the MPEG Layer III frame `b` starts with.
fn frame_len(b: &[u8]) -> Option<usize> {
    const V1: [usize; 15] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];
    const V2: [usize; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    let h = b.get(..4)?;
    if h[0] != 0xFF || h[1] & 0xE0 != 0xE0 || (h[1] >> 1) & 3 != 1 {
        return None;
    }
    let (rates, div, samples) = match (h[1] >> 3) & 3 {
        3 => (&V1, 1, 144),
        2 => (&V2, 2, 72),
        0 => (&V2, 4, 72),
        _ => return None,
    };
    let rate = *rates.get((h[2] >> 4) as usize).filter(|r| **r > 0)?;
    let hz = *[44100, 48000, 32000].get(((h[2] >> 2) & 3) as usize)? / div;
    Some(samples * rate * 1000 / hz + ((h[2] >> 1) & 1) as usize)
}

/// The track of `release` each of `files` is. One file downloaded for a known
/// recording (`wanted`) is that track; otherwise the file name has to point
/// at exactly one title. Errors name the file that can't be placed.
pub fn place<'r>(
    files: &[std::path::PathBuf],
    wanted: &WantedTrack,
    release: &'r Release,
) -> Result<Vec<&'r ReleaseTrack>> {
    use jspf_sync_core::slskd_api::{pair_files_with_tracks, File};
    if let ([_], Some(rec)) = (files, wanted.mbid.as_deref()) {
        let hits: Vec<_> = release.tracks.iter()
            .filter(|t| t.recording_mbid.eq_ignore_ascii_case(rec.trim())).collect();
        if let [t] = hits[..] {
            return Ok(vec![t]);
        }
    }
    let mut out: Vec<&ReleaseTrack> = Vec::new();
    for path in files {
        let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
        let stem = path.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
        let file = [File { filename: name.clone(), ..File::default() }];
        let mut hits: Vec<_> = release.tracks.iter().filter(|t| {
            let w = WantedTrack {
                title: t.title.clone(),
                artist: t.artist.clone(),
                album: None,
                duration_secs: None,
                mbid: None,
            };
            !pair_files_with_tracks(&file, &[w]).is_empty()
        }).collect();
        if hits.len() > 1 {
            // "Intro" and "Intro II" can both be close; an exact title decides.
            let bare = stem.trim_start_matches(|c: char| c.is_ascii_digit() || " -._".contains(c));
            hits.retain(|t| t.title.to_lowercase() == bare);
        }
        let [track] = hits[..] else {
            bail!("can't tell which track of {} - {} ({}) the file {name} is; nothing was changed",
                release.artist, release.title, release.mbid);
        };
        ensure!(!out.iter().any(|t| std::ptr::eq(*t, track)),
            "two files look like the track {}; nothing was changed", track.title);
        out.push(track);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file holding one silent MPEG-1 Layer III frame (128 kbps, 44.1 kHz).
    fn tiny_mp3(path: &Path) {
        let mut frame = vec![0xFF, 0xFB, 0x90, 0x64];
        frame.resize(417, 0);
        std::fs::write(path, frame.repeat(4)).unwrap();
    }

    fn track(mbid: Option<&str>) -> WantedTrack {
        WantedTrack {
            title: "Right Song".into(),
            artist: "Artist".into(),
            album: Some("Album".into()),
            duration_secs: None,
            mbid: mbid.map(Into::into),
        }
    }

    #[test]
    fn writes_the_recording_and_release_ids() {
        let dir = std::env::temp_dir().join(format!("jspf-mbtags-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("01 - wrong.mp3");
        tiny_mp3(&path);
        let t = track(Some("rec-1"));
        let ids = Ids {
            release_mbid: "rel-1",
            album: "Album",
            albumartist: "Album Artist",
            track: &t,
        };
        write(&path, &ids).unwrap();

        let file = lofty::read_from_path(&path).unwrap();
        let tag = file.primary_tag().unwrap();
        assert_eq!(
            tag.get_string(ItemKey::MusicBrainzRecordingId),
            Some("rec-1")
        );
        assert_eq!(tag.get_string(ItemKey::MusicBrainzReleaseId), Some("rel-1"));
        assert_eq!(tag.get_string(ItemKey::TrackTitle), Some("Right Song"));
        assert_eq!(tag.get_string(ItemKey::AlbumArtist), Some("Album Artist"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn release() -> Release {
        let track = |n: u32, title: &str| ReleaseTrack {
            disc: 1,
            position: n,
            title: title.into(),
            artist: "Artist".into(),
            recording_mbid: format!("rec-{n}"),
            track_mbid: Some(format!("trk-{n}")),
            length_secs: None,
        };
        Release {
            mbid: "new-rel".into(),
            title: "Album".into(),
            artist: "Artist".into(),
            date: Some("1990".into()),
            country: None,
            release_group_mbid: Some("group".into()),
            tracks: vec![track(1, "Intro"), track(2, "One Vibe"), track(3, "Intro II")],
        }
    }

    #[test]
    fn force_repairs_junk_and_replaces_another_editions_tags() {
        use lofty::picture::{MimeType, Picture, PictureType};
        let dir = std::env::temp_dir().join(format!("jspf-mbtags-force-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("02 - One Vibe.mp3");
        tiny_mp3(&path);
        let audio = std::fs::read(&path).unwrap();
        edit(&path, &|tag| {
            for (k, v) in [
                (ItemKey::MusicBrainzReleaseId, "old-rel"),
                (ItemKey::ReleaseCountry, "JM"),
                (ItemKey::CatalogNumber, "RAS 3062"),
                (ItemKey::TrackTotal, "9"),
                (ItemKey::Genre, "Reggae"),
            ] {
                tag.insert_text(k, v.into());
            }
            tag.push_picture(
                Picture::unchecked(vec![0xFF, 0xD8, 1, 2])
                    .pic_type(PictureType::CoverFront)
                    .mime_type(MimeType::Jpeg)
                    .build(),
            );
        })
        .unwrap();
        let tagged = std::fs::read(&path).unwrap();
        let at = tagged.len() - audio.len();
        std::fs::write(&path, [&tagged[..at], &[0u8; 1044], &audio].concat()).unwrap();

        let r = release();
        assert!(save(&path, &|_| {}).is_err(), "the junk is what breaks saving");
        force(&path, &r, &r.tracks[1]).unwrap();

        let file = lofty::read_from_path(&path).unwrap();
        let tag = file.primary_tag().unwrap();
        for (k, v) in [
            (ItemKey::MusicBrainzReleaseId, Some("new-rel")),
            (ItemKey::MusicBrainzRecordingId, Some("rec-2")),
            (ItemKey::MusicBrainzTrackId, Some("trk-2")),
            (ItemKey::TrackNumber, Some("2")),
            (ItemKey::TrackTotal, None),
            (ItemKey::ReleaseCountry, None),
            (ItemKey::CatalogNumber, None),
            (ItemKey::Genre, Some("Reggae")),
        ] {
            assert_eq!(tag.get_string(k), v, "{k:?}");
        }
        assert_eq!(tag.pictures().len(), 1);
        assert!(std::fs::read(&path).unwrap().ends_with(&audio));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temp file left");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_without_audio_is_left_unchanged() {
        let dir = std::env::temp_dir().join(format!("jspf-mbtags-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.mp3");
        std::fs::write(&path, [0u8; 5000]).unwrap();
        let r = release();
        assert!(force(&path, &r, &r.tracks[0]).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), [0u8; 5000]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn files_are_placed_by_recording_then_title() {
        let r = release();
        let got = place(&["x.mp3".into()], &track(Some("REC-3")), &r).unwrap();
        assert_eq!(got[0].position, 3);
        let none = track(None);
        let got = place(&["02 - One Vibe.mp3".into(), "01 - Intro.mp3".into()], &none, &r).unwrap();
        assert_eq!((got[0].position, got[1].position), (2, 1));
        let err = place(&["Unrelated.mp3".into()], &none, &r).unwrap_err();
        assert!(err.to_string().contains("Unrelated.mp3"), "{err}");
        assert!(place(&["02 One Vibe.mp3".into(), "One Vibe.mp3".into()], &none, &r).is_err());
    }

    #[test]
    fn leaves_the_file_alone_without_a_recording_id() {
        let dir = std::env::temp_dir().join(format!("jspf-mbtags-none-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.mp3");
        tiny_mp3(&path);
        let before = std::fs::read(&path).unwrap();
        let t = track(None);
        write(
            &path,
            &Ids {
                release_mbid: "rel",
                album: "A",
                albumartist: "A",
                track: &t,
            },
        )
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
