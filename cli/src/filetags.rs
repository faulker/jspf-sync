//! Every tag inside an audio file, as raw name and values, and editing them.
//! This covers what beets has no field for, such as custom `TXXX` frames.
//!
//! ID3v2 (MP3, AAC, AIFF, WAV), Vorbis comments (FLAC, Ogg, Opus, Speex) and
//! MP4 atoms are supported. Names are the format's own, with the parts that
//! tell two frames apart after colons: `TIT2`, `TXXX:description`,
//! `COMM:eng:description`, `TITLE`, `©nam`, `----:com.apple.iTunes:MOOD`.
//! Pictures and other binary data are listed as locked and left alone.

use anyhow::{bail, ensure, Context, Result};
use lofty::aac::AacFile;
use lofty::config::{ParseOptions, WriteOptions};
use lofty::file::{AudioFile, FileType};
use lofty::flac::FlacFile;
use lofty::id3::v2::{
    CommentFrame, ExtendedTextFrame, ExtendedUrlFrame, Frame, FrameId, Id3v2Tag, Id3v2Version,
    KeyValueFrame, PopularimeterFrame, TextInformationFrame, TimestampFrame,
    UniqueFileIdentifierFrame, UnsynchronizedTextFrame, UrlLinkFrame,
};
use lofty::iff::aiff::AiffFile;
use lofty::iff::wav::WavFile;
use lofty::mp4::{Atom, AtomData, AtomIdent, Ilst, Mp4File};
use lofty::mpeg::MpegFile;
use lofty::ogg::tag::VorbisComments;
use lofty::ogg::{OpusFile, SpeexFile, VorbisFile};
use lofty::probe::Probe;
use lofty::tag::TagExt;
use lofty::TextEncoding;
use rand::distributions::{Alphanumeric, DistString};
use serde::Serialize;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

/// New values by tag name. No values removes the tag.
pub type Edits = BTreeMap<String, Vec<String>>;

/// Longest name and value accepted (lyrics can be long).
const MAX_KEY: usize = 200;
const MAX_VALUE: usize = 100_000;

/// One tag of a file.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FileTag {
    pub key: String,
    /// The text, or a description of locked data.
    pub values: Vec<String>,
    /// Binary or numeric data that can't be edited as text.
    pub locked: bool,
}

/// A file's tags, opened for editing. Files keep the whole lofty file when
/// saving the tag alone would lose something (FLAC pictures).
enum Open {
    Id3 { tag: Id3v2Tag, v23: bool },
    Flac(FlacFile),
    Vorbis(VorbisComments),
    Mp4(Ilst),
}

/// Read a file's tags with lofty.
fn open(path: &Path) -> Result<Open> {
    let kind = Probe::open(path)
        .and_then(|p| Ok(p.guess_file_type()?))
        .with_context(|| format!("opening {}", path.display()))?
        .file_type()
        .context("the file's format isn't known")?;
    let mut r = BufReader::new(File::open(path)?);
    let o = ParseOptions::new().read_properties(false);
    let id3 = |t: Option<&Id3v2Tag>| Open::Id3 {
        v23: t.is_some_and(|t| t.original_version() == Id3v2Version::V3),
        tag: t.cloned().unwrap_or_default(),
    };
    let opened = match kind {
        FileType::Mpeg => id3(MpegFile::read_from(&mut r, o)?.id3v2()),
        FileType::Aac => id3(AacFile::read_from(&mut r, o)?.id3v2()),
        FileType::Aiff => id3(AiffFile::read_from(&mut r, o)?.id3v2()),
        FileType::Wav => id3(WavFile::read_from(&mut r, o)?.id3v2()),
        FileType::Flac => {
            let mut f = FlacFile::read_from(&mut r, o)?;
            if f.vorbis_comments().is_none() {
                f.set_vorbis_comments(VorbisComments::new());
            }
            Open::Flac(f)
        }
        FileType::Vorbis => Open::Vorbis(VorbisFile::read_from(&mut r, o)?.vorbis_comments().clone()),
        FileType::Opus => Open::Vorbis(OpusFile::read_from(&mut r, o)?.vorbis_comments().clone()),
        FileType::Speex => Open::Vorbis(SpeexFile::read_from(&mut r, o)?.vorbis_comments().clone()),
        FileType::Mp4 => Open::Mp4(Mp4File::read_from(&mut r, o)?.ilst().cloned().unwrap_or_default()),
        _ => bail!("tags inside this type of file can't be edited here"),
    };
    Ok(opened)
}

impl Open {
    /// What this kind of tag is called.
    fn kind(&self) -> &'static str {
        match self {
            Open::Id3 { v23: true, .. } => "ID3v2.3",
            Open::Id3 { .. } => "ID3v2",
            Open::Flac(_) | Open::Vorbis(_) => "Vorbis comments",
            Open::Mp4(_) => "MP4",
        }
    }

    /// Every tag, sorted by name.
    fn list(&self) -> Vec<FileTag> {
        let mut out: Vec<FileTag> = Vec::new();
        // beets writes empty Vorbis comments, which lofty drops when saving.
        let mut add = |key: String, mut values: Vec<String>, locked: bool| {
            values.retain(|v| !v.is_empty());
            if values.is_empty() {
                return;
            }
            match out.iter_mut().find(|t| t.key == key && t.locked == locked) {
                Some(t) => t.values.extend(values),
                None => out.push(FileTag { key, values, locked }),
            }
        };
        match self {
            Open::Id3 { tag, .. } => {
                for f in tag {
                    match frame_text(f) {
                        Some(values) => add(frame_key(f), values, false),
                        None => add(frame_key(f), vec![frame_note(f)], true),
                    }
                }
            }
            Open::Flac(f) => {
                for (k, v) in f.vorbis_comments().into_iter().flat_map(|t| t.items()) {
                    add(k.to_ascii_uppercase(), vec![v.into()], false);
                }
            }
            Open::Vorbis(t) => {
                for (k, v) in t.items() {
                    add(k.to_ascii_uppercase(), vec![v.into()], false);
                }
            }
            Open::Mp4(t) => {
                for a in t {
                    match atom_text(a) {
                        Some(values) => add(atom_key(a.ident()), values, false),
                        None => add(atom_key(a.ident()), vec!["binary or number".into()], true),
                    }
                }
            }
        }
        out.sort_by(|a, b| a.key.cmp(&b.key));
        out
    }

    /// Apply edits in memory.
    fn apply(&mut self, edits: &Edits) -> Result<()> {
        let before = self.list();
        for (key, raw) in edits {
            ensure!(
                !key.is_empty() && key.len() <= MAX_KEY && !key.chars().any(char::is_control),
                "“{key}” isn't a usable tag name"
            );
            ensure!(
                !before.iter().any(|t| t.locked && t.key == *key),
                "{key} holds data that can't be edited as text"
            );
            let values: Vec<&str> = raw.iter().map(|v| v.trim()).filter(|v| !v.is_empty()).collect();
            for v in &values {
                ensure!(
                    v.len() <= MAX_VALUE
                        && !v.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')),
                    "{key} is too long or has unusual characters"
                );
            }
            match self {
                Open::Id3 { tag, .. } => {
                    let new = (!values.is_empty()).then(|| frame(key, &values)).transpose()?;
                    tag.retain(|f| frame_key(f) != *key);
                    if let Some(f) = new {
                        tag.insert(f);
                    }
                }
                Open::Flac(f) => {
                    let t = f.vorbis_comments_mut().context("no Vorbis comments")?;
                    set_comment(t, key, &values)?;
                }
                Open::Vorbis(t) => set_comment(t, key, &values)?,
                Open::Mp4(t) => {
                    let ident = atom_ident(key, &before)?;
                    drop(t.remove(&ident));
                    let data = values.iter().map(|v| AtomData::UTF8(v.to_string())).collect();
                    if let Some(a) = Atom::from_collection(ident, data) {
                        t.insert(a);
                    }
                }
            }
        }
        // lofty writes a link in its description's encoding but reads it as
        // Latin-1, so in ID3v2.3 (no UTF-8) only Latin-1 comes back right.
        if let Open::Id3 { tag, v23: true } = self {
            tag.retain_mut(|f| {
                if let Frame::UserUrl(u) = f {
                    u.encoding = TextEncoding::Latin1;
                }
                true
            });
        }
        Ok(())
    }

    /// Write the tags into `path`, a copy of the file they came from.
    fn save(&self, path: &Path) -> Result<()> {
        let mut o = WriteOptions::default();
        match self {
            Open::Id3 { tag, v23 } => tag.save_to_path(path, o.use_id3v23(*v23))?,
            Open::Flac(f) => f.save_to_path(path, o)?,
            Open::Vorbis(t) => t.save_to_path(path, o)?,
            Open::Mp4(t) => t.save_to_path(path, o)?,
        }
        Ok(())
    }
}

/// The kind of tag in a file, and every tag it has.
pub fn read(path: &Path) -> Result<(&'static str, Vec<FileTag>)> {
    let f = open(path)?;
    Ok((f.kind(), f.list()))
}

/// Check that `edits` could be applied to a file, without changing it.
pub fn check(path: &Path, edits: &Edits) -> Result<()> {
    open(path)?.apply(edits)
}

/// Apply `edits` to a file. They're written to a copy, which only replaces
/// the file once reading it back gives exactly the tags expected.
pub fn write(path: &Path, edits: &Edits) -> Result<()> {
    let mut f = open(path)?;
    f.apply(edits)?;
    let dir = path.parent().context("the file has no folder")?;
    let ext = path.extension().and_then(|e| e.to_str()).context("the file has no extension")?;
    let tag = Alphanumeric.sample_string(&mut rand::thread_rng(), 8);
    let copy = dir.join(format!(".jspf-tags-{tag}.{ext}"));
    let written = (|| {
        std::fs::copy(path, &copy).with_context(|| format!("copying {}", path.display()))?;
        f.save(&copy).context("writing the tags")?;
        let (want, got) = (f.list(), open(&copy)?.list());
        if let Some(t) = want.iter().find(|t| !got.contains(t)) {
            bail!("{} can't be saved as given in this file; nothing was changed in it", t.key);
        }
        ensure!(want.len() == got.len(), "the file kept a tag that was removed");
        std::fs::rename(&copy, path).with_context(|| format!("replacing {}", path.display()))
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&copy);
    }
    written
}

/// The name of an ID3v2 frame, unique where the format allows several.
fn frame_key(f: &Frame<'_>) -> String {
    let lang = |l: &[u8; 3]| String::from_utf8_lossy(l).into_owned();
    match f {
        Frame::UserText(t) => format!("TXXX:{}", t.description),
        Frame::UserUrl(t) => format!("WXXX:{}", t.description),
        Frame::Comment(t) => format!("COMM:{}:{}", lang(&t.language), t.description),
        Frame::UnsynchronizedText(t) => format!("USLT:{}:{}", lang(&t.language), t.description),
        Frame::UniqueFileIdentifier(t) => format!("UFID:{}", t.owner),
        Frame::Popularimeter(t) => format!("POPM:{}", t.email),
        f => f.id_str().to_string(),
    }
}

/// The values of an ID3v2 frame, `None` when it isn't text.
fn frame_text(f: &Frame<'_>) -> Option<Vec<String>> {
    let split = |s: &str| -> Vec<String> { s.split('\0').map(str::to_string).collect() };
    Some(match f {
        Frame::Text(t) => split(&t.value),
        Frame::UserText(t) => split(&t.content),
        Frame::Url(t) => vec![t.url().to_string()],
        Frame::UserUrl(t) => vec![t.content.to_string()],
        Frame::Comment(t) => vec![t.content.to_string()],
        Frame::UnsynchronizedText(t) => vec![t.content.to_string()],
        Frame::Timestamp(t) => vec![t.timestamp.to_string()],
        Frame::Popularimeter(t) => vec![format!("{}/{}", t.rating, t.counter)],
        Frame::UniqueFileIdentifier(t) => vec![std::str::from_utf8(&t.identifier).ok()?.to_string()],
        Frame::KeyValue(t) => t.key_value_pairs.iter().map(|(k, v)| format!("{k}: {v}")).collect(),
        _ => return None,
    })
}

/// What to show for a frame that isn't text.
fn frame_note(f: &Frame<'_>) -> String {
    match f {
        Frame::Picture(p) => format!("picture, {} KB", p.picture.data().len().div_ceil(1024)),
        Frame::Private(p) => format!("private data of {}", p.owner),
        _ => "binary data".into(),
    }
}

/// Build the ID3v2 frame called `key`.
fn frame(key: &str, values: &[&str]) -> Result<Frame<'static>> {
    const ENC: TextEncoding = TextEncoding::UTF8;
    let (id, rest) = key.split_once(':').unwrap_or((key, ""));
    ensure!(
        id.len() == 4 && id.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()),
        "“{key}” isn't an ID3 tag name; use a frame like TMOO, or TXXX:name for your own"
    );
    let has_parts = matches!(id, "TXXX" | "WXXX" | "COMM" | "USLT" | "UFID" | "POPM");
    ensure!(has_parts || rest.is_empty(), "{id} has no parts after a colon");
    let many = id.starts_with('T');
    ensure!(many || values.len() == 1, "{key} can only have one value");
    let one = values[0].to_string();
    let frame_id = || FrameId::new(id.to_string()).map_err(|e| anyhow::anyhow!("{key}: {e}"));
    // "eng:description" of a comment or lyrics.
    let lang = || -> Result<([u8; 3], String)> {
        let (l, d) = rest.split_once(':').unwrap_or((rest, ""));
        let l: [u8; 3] = l.as_bytes().try_into().ok().with_context(|| {
            format!("{id} needs a three-letter language, like {id}:eng")
        })?;
        Ok((l, d.to_string()))
    };
    Ok(match id {
        "TXXX" => {
            ensure!(!rest.is_empty(), "TXXX needs a name, like TXXX:MOOD");
            Frame::UserText(ExtendedTextFrame::new(ENC, rest.to_string(), values.join("\0")))
        }
        "WXXX" => Frame::UserUrl(ExtendedUrlFrame::new(ENC, rest.to_string(), one)),
        "COMM" => {
            let (l, d) = lang()?;
            Frame::Comment(CommentFrame::new(ENC, l, d, one))
        }
        "USLT" => {
            let (l, d) = lang()?;
            Frame::UnsynchronizedText(UnsynchronizedTextFrame::new(ENC, l, d, one))
        }
        "UFID" => {
            ensure!(!rest.is_empty(), "UFID needs an owner, like UFID:http://musicbrainz.org");
            Frame::UniqueFileIdentifier(UniqueFileIdentifierFrame::new(rest.to_string(), one.into_bytes()))
        }
        "POPM" => {
            let (rating, count) = one.split_once('/').unwrap_or((&one, "0"));
            let bad = "POPM is a rating from 0 to 255 and a play count, like 196/5";
            Frame::Popularimeter(PopularimeterFrame::new(
                rest.to_string(),
                rating.trim().parse().context(bad)?,
                count.trim().parse().context(bad)?,
            ))
        }
        "TDEN" | "TDOR" | "TDRC" | "TDRL" | "TDTG" => {
            ensure!(values.len() == 1, "{key} can only have one value");
            let t = one.parse().ok().with_context(|| format!("{key} must be a date like 1999 or 1999-12-31"))?;
            Frame::Timestamp(TimestampFrame::new(frame_id()?, ENC, t))
        }
        "TIPL" | "TMCL" => {
            let pairs: Vec<(Cow<'static, str>, Cow<'static, str>)> = values
                .iter()
                .map(|v| {
                    let (k, v) = v.split_once(':').with_context(|| format!("{key} must be like “producer: Name”"))?;
                    Ok((k.trim().to_string().into(), v.trim().to_string().into()))
                })
                .collect::<Result<_>>()?;
            Frame::KeyValue(KeyValueFrame::new(frame_id()?, ENC, pairs))
        }
        _ if many => Frame::Text(TextInformationFrame::new(frame_id()?, ENC, values.join("\0"))),
        _ if id.starts_with('W') => Frame::Url(UrlLinkFrame::new(frame_id()?, one)),
        _ => bail!("{id} can't be edited as text"),
    })
}

/// Set (or remove) one Vorbis comment.
fn set_comment(t: &mut VorbisComments, key: &str, values: &[&str]) -> Result<()> {
    ensure!(
        key.bytes().all(|b| (0x20..=0x7D).contains(&b) && b != b'='),
        "“{key}” isn't a usable tag name"
    );
    ensure!(
        !key.eq_ignore_ascii_case("METADATA_BLOCK_PICTURE"),
        "pictures can't be edited as text"
    );
    drop(t.remove(key));
    for v in values {
        t.push(key.to_ascii_uppercase(), v.to_string());
    }
    Ok(())
}

/// The name of an MP4 atom. Four-letter names are Latin-1 (`©nam`).
fn atom_key(ident: &AtomIdent<'_>) -> String {
    match ident {
        AtomIdent::Fourcc(c) => c.iter().map(|b| char::from(*b)).collect(),
        AtomIdent::Freeform { mean, name } => format!("----:{mean}:{name}"),
    }
}

/// The values of an MP4 atom, `None` when it isn't text.
fn atom_text(a: &Atom<'_>) -> Option<Vec<String>> {
    a.data()
        .map(|d| match d {
            AtomData::UTF8(s) | AtomData::UTF16(s) => Some(s.clone()),
            _ => None,
        })
        .collect()
}

/// The MP4 atom called `key`. New four-letter atoms must be known to be text.
fn atom_ident(key: &str, before: &[FileTag]) -> Result<AtomIdent<'static>> {
    const TEXT: [&str; 14] = [
        "aART", "cprt", "desc", "ldes", "soal", "soar", "soaa", "sonm", "soco", "sosn", "catg",
        "keyw", "tvsh", "purd",
    ];
    if let Some((mean, name)) = key.strip_prefix("----:").and_then(|r| r.split_once(':')) {
        ensure!(!mean.is_empty() && !name.is_empty(), "“{key}” isn't a usable tag name");
        return Ok(AtomIdent::Freeform { mean: mean.to_string().into(), name: name.to_string().into() });
    }
    let bytes: Vec<u8> = key.chars().filter_map(|c| u8::try_from(u32::from(c)).ok()).collect();
    let fourcc: [u8; 4] = bytes.try_into().ok().filter(|_| key.chars().count() == 4).with_context(|| {
        format!("“{key}” isn't an MP4 tag name; use ----:com.apple.iTunes:name for your own")
    })?;
    ensure!(
        key.starts_with('©') || TEXT.contains(&key) || before.iter().any(|t| t.key == key),
        "{key} isn't a text tag"
    );
    Ok(AtomIdent::Fourcc(fourcc))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lofty::id3::v2::AttachedPictureFrame;
    use lofty::picture::{MimeType, Picture, PictureType};

    /// A silent MP3 in its own folder, with a title, a picture and a comment.
    fn mp3(name: &str, v23: bool) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("jspf-filetags-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.mp3");
        let mut audio = vec![0xFF, 0xFB, 0x90, 0x64];
        audio.resize(417, 0);
        std::fs::write(&path, audio.repeat(40)).unwrap();
        let mut tag = Id3v2Tag::new();
        tag.insert(frame("TIT2", &["Old"]).unwrap());
        tag.insert(frame("COMM:eng:", &["hi"]).unwrap());
        let pic = Picture::unchecked(vec![1, 2, 3])
            .pic_type(PictureType::CoverFront)
            .mime_type(MimeType::Jpeg)
            .build();
        tag.insert(Frame::Picture(AttachedPictureFrame::new(TextEncoding::UTF8, pic)));
        tag.save_to_path(&path, WriteOptions::default().use_id3v23(v23)).unwrap();
        path
    }

    /// Edits from pairs of a name and its values.
    fn edits(e: &[(&str, &[&str])]) -> Edits {
        e.iter()
            .map(|(k, v)| (k.to_string(), v.iter().map(|s| s.to_string()).collect()))
            .collect()
    }

    /// The values of one tag.
    fn get(tags: &[FileTag], key: &str) -> Option<Vec<String>> {
        tags.iter().find(|t| t.key == key).map(|t| t.values.clone())
    }

    #[test]
    fn edits_adds_and_removes_id3_frames() {
        for v23 in [false, true] {
            let path = mp3(&format!("edit{v23}"), v23);
            write(&path, &edits(&[
                ("TIT2", &["New ‐ é"]),
                ("TXXX:MOOD", &["calm", "slow"]),
                ("COMM:eng:", &[]),
                ("USLT:eng:", &["one\ntwo"]),
                ("TDRC", &["1999-12-31"]),
                ("POPM:a@b", &["196/5"]),
                ("TIPL", &["producer: Someone"]),
                ("WXXX:site", &["https://example.com"]),
                ("UFID:me", &["id"]),
            ])).unwrap();
            let (kind, tags) = read(&path).unwrap();
            assert_eq!(kind, if v23 { "ID3v2.3" } else { "ID3v2" });
            assert_eq!(get(&tags, "TIT2").unwrap(), ["New ‐ é"]);
            assert_eq!(get(&tags, "TXXX:MOOD").unwrap(), ["calm", "slow"]);
            assert_eq!(get(&tags, "USLT:eng:").unwrap(), ["one\ntwo"]);
            assert_eq!(get(&tags, "TDRC").unwrap(), ["1999-12-31"]);
            assert_eq!(get(&tags, "POPM:a@b").unwrap(), ["196/5"]);
            assert_eq!(get(&tags, "TIPL").unwrap(), ["producer: Someone"]);
            assert_eq!(get(&tags, "COMM:eng:"), None);
            assert!(tags.iter().any(|t| t.key == "APIC" && t.locked));
            let dir = path.parent().unwrap();
            assert_eq!(std::fs::read_dir(dir).unwrap().count(), 1, "left a copy behind");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn bad_edits_leave_the_file_alone() {
        let path = mp3("bad", false);
        let was = std::fs::read(&path).unwrap();
        for (k, v) in [
            ("APIC", "x"), ("title", "x"), ("TXXX", "x"), ("COMM", "x"),
            ("TDRC", "soon"), ("POPM:a", "lots"), ("PRIV", "x"), ("TIT2", "a\0b"),
        ] {
            assert!(write(&path, &edits(&[(k, &[v])])).is_err(), "{k}");
        }
        assert_eq!(std::fs::read(&path).unwrap(), was);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn vorbis_comments_and_mp4_names() {
        let mut t = VorbisComments::new();
        set_comment(&mut t, "artist", &["a", "b"]).unwrap();
        assert_eq!(t.get_all("ARTIST").collect::<Vec<_>>(), ["a", "b"]);
        set_comment(&mut t, "ARTIST", &[]).unwrap();
        assert_eq!(t.items().len(), 0);
        t.push("EMPTY".into(), String::new());
        assert_eq!(Open::Vorbis(t.clone()).list(), []);
        assert!(set_comment(&mut t, "A=B", &["x"]).is_err());
        assert!(set_comment(&mut t, "METADATA_BLOCK_PICTURE", &["x"]).is_err());

        for key in ["©nam", "aART", "----:com.apple.iTunes:MOOD"] {
            assert_eq!(atom_key(&atom_ident(key, &[]).unwrap()), key);
        }
        assert!(atom_ident("trkn", &[]).is_err());
        assert!(atom_ident("title", &[]).is_err());
    }
}
