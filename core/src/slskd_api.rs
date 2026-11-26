//! slskd REST API shapes (base `/api/v0/`) plus the pure logic that picks
//! which Soulseek search result to download: file ranking, album folder
//! grouping, search query building and remote-to-local path mapping.
//! No I/O happens here; the CLI's `slskd` client does the HTTP.

use crate::jspf::WantedTrack;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// `GET application`: only the Soulseek server connection state is read.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Application {
    #[serde(default)]
    pub server: ServerState,
}

/// Connection state of slskd's link to the Soulseek network.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerState {
    #[serde(default)]
    pub is_connected: bool,
    #[serde(default)]
    pub is_logged_in: bool,
}

/// Body of `POST searches`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchRequest {
    pub id: String,
    pub search_text: String,
    /// Milliseconds slskd keeps collecting responses.
    pub search_timeout: u64,
    pub filter_responses: bool,
    pub minimum_peer_upload_speed: u64,
}

/// A search as returned by `POST searches` and `GET searches/{id}`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchState {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub is_complete: bool,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub response_count: u32,
    #[serde(default)]
    pub file_count: u32,
}

/// One peer's answer to a search (`GET searches/{id}/responses`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Response {
    pub username: String,
    #[serde(default)]
    pub has_free_upload_slot: bool,
    #[serde(default)]
    pub upload_speed: u64,
    #[serde(default)]
    pub queue_length: u64,
    #[serde(default)]
    pub files: Vec<File>,
}

/// A shared file in a search response. `filename` is the peer's full remote
/// path with backslash separators, e.g. `@@abcde\Music\Artist\Album\01 - Title.flac`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct File {
    pub filename: String,
    #[serde(default)]
    pub size: u64,
    /// Kbps.
    #[serde(default)]
    pub bit_rate: Option<u32>,
    /// Seconds.
    #[serde(default)]
    pub length: Option<u32>,
    #[serde(default)]
    pub sample_rate: Option<u32>,
    #[serde(default)]
    pub bit_depth: Option<u32>,
    #[serde(default)]
    pub extension: Option<String>,
    #[serde(default)]
    pub is_variable_bit_rate: Option<bool>,
    #[serde(default)]
    pub is_locked: Option<bool>,
}

/// One entry of the `POST transfers/downloads/{username}` body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnqueueFile {
    pub filename: String,
    pub size: u64,
}

/// `GET transfers/downloads/{username}`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserTransfers {
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub directories: Vec<TransferDirectory>,
}

/// Transfers grouped by remote directory.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferDirectory {
    #[serde(default)]
    pub directory: String,
    #[serde(default)]
    pub files: Vec<Transfer>,
}

/// One download and its progress.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Transfer {
    #[serde(default)]
    pub id: String,
    pub filename: String,
    /// e.g. `Queued, Remotely`, `InProgress`, `Completed, Succeeded`, `Completed, Errored`.
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub bytes_transferred: u64,
    #[serde(default)]
    pub percent_complete: f64,
    /// Bytes per second.
    #[serde(default)]
    pub average_speed: f64,
    #[serde(default)]
    pub size: u64,
}

/// Where a transfer stands, derived from its `state` string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferOutcome {
    Pending,
    Succeeded,
    /// Carries the raw state, e.g. `Completed, Rejected`.
    Failed(String),
}

impl Transfer {
    /// Classify the state: anything with "Succeeded" is done, any other
    /// "Completed, *" is a failure, everything else is still pending.
    pub fn outcome(&self) -> TransferOutcome {
        if self.state.contains("Succeeded") {
            TransferOutcome::Succeeded
        } else if self.state.starts_with("Completed") {
            TransferOutcome::Failed(self.state.clone())
        } else {
            TransferOutcome::Pending
        }
    }
}

/// Which file formats to accept and in what order of preference.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FormatPrefs {
    /// Lowercase extensions, most preferred first.
    pub formats: Vec<String>,
    /// Minimum kbps for lossy formats; lossless files ignore it.
    pub min_bitrate: u32,
}

impl Default for FormatPrefs {
    /// FLAC first, then MP3 at 320 kbps or better.
    fn default() -> Self {
        Self {
            formats: vec!["flac".into(), "mp3".into()],
            min_bitrate: 320,
        }
    }
}

/// A ranked single file from one peer.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub username: String,
    pub file: File,
    pub score: f32,
}

/// A ranked album folder from one peer.
#[derive(Debug, Clone, PartialEq)]
pub struct AlbumCandidate {
    pub username: String,
    /// Remote directory, backslash separated, without a trailing separator.
    pub directory: String,
    pub files: Vec<File>,
    pub score: f32,
}

/// One file of a [`ResultFolder`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResultFile {
    pub file: File,
    /// File name without its folder.
    pub name: String,
    /// Unlocked, and of an accepted format and bitrate.
    pub preferred: bool,
}

/// One peer's folder in a manual search, for the user to pick from.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResultFolder {
    pub username: String,
    /// Remote directory, backslash separated, without a trailing separator.
    pub directory: String,
    pub has_free_upload_slot: bool,
    pub upload_speed: u64,
    pub queue_length: u64,
    pub files: Vec<ResultFile>,
}

/// Extensions that don't lose quality, so the bitrate floor doesn't apply.
const LOSSLESS: &[&str] = &["flac", "wav", "alac", "aiff", "aif", "ape", "wv"];

/// Extensions treated as audio when grouping album folders.
const AUDIO: &[&str] = &[
    "flac", "mp3", "m4a", "aac", "ogg", "opus", "wav", "alac", "aiff", "aif", "ape", "wv", "wma",
];

/// Bracketed words that mark a release or file tag rather than a different
/// recording, so the bracket is ignored when comparing titles.
const NOISE_WORDS: &[&str] = &[
    "remaster",
    "remastered",
    "feat",
    "featuring",
    "ft",
    "with",
    "mono",
    "stereo",
    "flac",
    "mp3",
    "320",
    "kbps",
    "web",
    "cd",
    "explicit",
    "clean",
    "deluxe",
];

/// Words that mean a different version than the plain recording.
const VERSION_WORDS: &[&str] = &[
    "live",
    "remix",
    "instrumental",
    "karaoke",
    "acoustic",
    "demo",
    "cover",
    "edit",
    "mix",
];

/// Lowercase, turn `&` and other punctuation into spaces, collapse whitespace.
fn normalize(s: &str) -> String {
    let cleaned: String = s
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Normalize a title, dropping bracketed parts that only carry noise words
/// ("(feat. X)", "[Remastered]", "[FLAC]", "(2011)") but keeping ones like "(Live)".
fn clean_title(title: &str) -> String {
    let mut out = String::new();
    let mut bracket = String::new();
    let mut depth = 0usize;
    for c in title.chars() {
        match c {
            '(' | '[' | '{' => {
                depth += 1;
                if depth == 1 {
                    bracket.clear();
                    continue;
                }
            }
            ')' | ']' | '}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    let words = normalize(&bracket);
                    let noise = words
                        .split(' ')
                        .all(|w| w.is_empty() || w.chars().all(|c| c.is_ascii_digit()))
                        || words.split(' ').any(|w| NOISE_WORDS.contains(&w));
                    if !noise {
                        out.push(' ');
                        out.push_str(&bracket);
                    }
                    continue;
                }
            }
            _ => {}
        }
        if depth > 0 {
            bracket.push(c);
        } else {
            out.push(c);
        }
    }
    // Unbalanced brackets: keep whatever was collected.
    if depth > 0 {
        out.push_str(&bracket);
    }
    let norm = normalize(&out);
    // Inline "feat. X" credits.
    let cut = [" feat ", " ft ", " featuring "]
        .iter()
        .filter_map(|sep| format!("{norm} ").find(sep))
        .min();
    match cut {
        Some(i) => norm[..i].trim().to_string(),
        None => norm,
    }
}

/// The first credited artist ("A feat. B", "A & B", "A, B" all become "a").
fn primary_artist(artist: &str) -> String {
    let lower = artist.to_lowercase();
    let cut = [
        " feat. ",
        " feat ",
        " ft. ",
        " featuring ",
        " & ",
        " x ",
        ", ",
        " vs. ",
        "; ",
        " / ",
    ]
    .iter()
    .filter_map(|sep| lower.find(sep))
    .min()
    .unwrap_or(lower.len());
    normalize(&lower[..cut])
}

/// True when every word of `needle` appears, in order and adjacent, in
/// `haystack` (both already normalized).
fn contains_words(haystack: &str, needle: &str) -> bool {
    !needle.is_empty() && format!(" {haystack} ").contains(&format!(" {needle} "))
}

/// Split a remote path on backslashes (and forward slashes, just in case).
fn segments(remote: &str) -> Vec<&str> {
    remote
        .split(['\\', '/'])
        .filter(|s| !s.is_empty())
        .collect()
}

/// Lowercase extension: the response's `extension` field if set, else the file name's.
fn extension(file: &File) -> String {
    let from_field = file
        .extension
        .as_deref()
        .map(|e| e.trim_start_matches('.').to_lowercase())
        .filter(|e| !e.is_empty());
    from_field.unwrap_or_else(|| {
        let name = segments(&file.filename).last().copied().unwrap_or("");
        name.rsplit_once('.')
            .map(|(_, e)| e.to_lowercase())
            .unwrap_or_default()
    })
}

/// The file name's stem as a cleaned title, with a leading track number
/// ("01 - ", "01.", "1-03 ") removed unless the wanted title starts with that number.
fn file_title(filename: &str, wanted_title: &str) -> String {
    let name = segments(filename).last().copied().unwrap_or("");
    let stem = name.rsplit_once('.').map_or(name, |(s, _)| s);
    let cleaned = clean_title(stem);
    let wanted_first = wanted_title.split(' ').next().unwrap_or("");
    let mut words: Vec<&str> = cleaned.split(' ').collect();
    // Disc-track forms like "1-03" normalize to two numeric words.
    while words.len() > 1
        && words[0].len() <= 3
        && words[0].chars().all(|c| c.is_ascii_digit())
        && words[0] != wanted_first
    {
        words.remove(0);
    }
    words.join(" ")
}

/// Title similarity in 0..=1: exact, contained as whole words (e.g. "artist
/// title"), or the share of wanted words present. Extra version words like
/// "live" or "remix" that the wanted title lacks halve the score.
fn title_similarity(wanted: &str, found: &str) -> f32 {
    if wanted.is_empty() || found.is_empty() {
        return 0.0;
    }
    let base = if wanted == found {
        1.0
    } else if contains_words(found, wanted) {
        0.9
    } else {
        let want: Vec<&str> = wanted.split(' ').collect();
        let have: Vec<&str> = found.split(' ').collect();
        let hits = want.iter().filter(|w| have.contains(w)).count();
        0.8 * hits as f32 / want.len() as f32
    };
    let extra_version = found
        .split(' ')
        .any(|w| VERSION_WORDS.contains(&w) && !wanted.split(' ').any(|x| x == w));
    if extra_version {
        base * 0.5
    } else {
        base
    }
}

/// Score 0..=1 for format preference: first listed format is 1, last is 1/len.
fn format_score(index: usize, prefs: &FormatPrefs) -> f32 {
    (prefs.formats.len() - index) as f32 / prefs.formats.len() as f32
}

/// The index of an allowed, unlocked file's format in `prefs`, or None if the
/// file is locked, its format isn't listed, or it's lossy below the bitrate floor.
fn allowed_format(file: &File, prefs: &FormatPrefs) -> Option<usize> {
    if file.is_locked == Some(true) {
        return None;
    }
    let ext = extension(file);
    let index = prefs
        .formats
        .iter()
        .position(|f| f.eq_ignore_ascii_case(&ext))?;
    let lossy = !LOSSLESS.contains(&ext.as_str());
    if lossy && file.bit_rate.is_some_and(|b| b < prefs.min_bitrate) {
        return None;
    }
    Some(index)
}

/// Minimum title similarity for a file to count as the wanted track.
const MIN_TITLE: f32 = 0.6;

/// Score a search result file against the wanted track, 0..=100, or None if
/// it is unusable: locked, a format not in `prefs`, lossy below
/// `prefs.min_bitrate`, the primary artist nowhere in the path, or a title
/// similarity under 0.6.
///
/// Weights: title 40 (scaled by similarity), artist 20 (in the file name or
/// its two parent folders) or 10 (only higher up the path), album 10 (album
/// words in the parent folder, 5 when the playlist has no album, 0 on a
/// mismatch), duration 15 (full within 3s, linear down to 0 at 30s, 5 when
/// either side is unknown), format 15 (first listed format gets all of it,
/// later ones proportionally less). Lossy files without a reported bitrate
/// lose 5.
pub fn rank_file(wanted: &WantedTrack, file: &File, prefs: &FormatPrefs) -> Option<f32> {
    let format_index = allowed_format(file, prefs)?;
    let segs = segments(&file.filename);
    let artist = primary_artist(&wanted.artist);
    let near: String = normalize(
        &segs
            .iter()
            .rev()
            .take(3)
            .copied()
            .collect::<Vec<_>>()
            .join(" "),
    );
    let whole = normalize(&segs.join(" "));
    let artist_points = if contains_words(&near, &artist) {
        20.0
    } else if contains_words(&whole, &artist) {
        10.0
    } else {
        return None;
    };

    let wanted_title = clean_title(&wanted.title);
    let similarity = title_similarity(&wanted_title, &file_title(&file.filename, &wanted_title));
    if similarity < MIN_TITLE {
        return None;
    }

    let parent = segs
        .len()
        .checked_sub(2)
        .map(|i| normalize(segs[i]))
        .unwrap_or_default();
    let album_points = match wanted
        .album
        .as_deref()
        .map(clean_title)
        .filter(|a| !a.is_empty())
    {
        Some(album) if contains_words(&parent, &album) => 10.0,
        Some(_) => 0.0,
        None => 5.0,
    };

    let duration_points = match (wanted.duration_secs, file.length) {
        (Some(a), Some(b)) => {
            let diff = a.abs_diff(b) as f32;
            15.0 * (1.0 - ((diff - 3.0) / 27.0).clamp(0.0, 1.0))
        }
        _ => 5.0,
    };

    let ext = extension(file);
    let missing_bitrate = !LOSSLESS.contains(&ext.as_str()) && file.bit_rate.is_none();
    let penalty = if missing_bitrate { 5.0 } else { 0.0 };

    Some(
        40.0 * similarity
            + artist_points
            + album_points
            + duration_points
            + 15.0 * format_score(format_index, prefs)
            - penalty,
    )
}

/// Order two peers for tie-breaking: a free upload slot first, then the
/// shorter queue, then the faster upload speed.
fn peer_order(a: &Response, b: &Response) -> Ordering {
    b.has_free_upload_slot
        .cmp(&a.has_free_upload_slot)
        .then(a.queue_length.cmp(&b.queue_length))
        .then(b.upload_speed.cmp(&a.upload_speed))
}

/// Compare scores as whole points, best first, so near-equal files fall
/// through to the peer tie-breakers.
fn score_order(a: f32, b: f32) -> Ordering {
    (b.round() as i64).cmp(&(a.round() as i64))
}

/// Every usable file across all responses, best first. Scores are compared
/// in whole points; ties go to the peer with a free slot, then the shorter
/// queue, then the faster upload speed.
pub fn rank_candidates(
    wanted: &WantedTrack,
    responses: &[Response],
    prefs: &FormatPrefs,
) -> Vec<Candidate> {
    let mut ranked: Vec<(&Response, Candidate)> = responses
        .iter()
        .flat_map(|r| {
            r.files.iter().filter_map(move |f| {
                rank_file(wanted, f, prefs).map(|score| {
                    (
                        r,
                        Candidate {
                            username: r.username.clone(),
                            file: f.clone(),
                            score,
                        },
                    )
                })
            })
        })
        .collect();
    ranked.sort_by(|(ra, a), (rb, b)| score_order(a.score, b.score).then(peer_order(ra, rb)));
    ranked.into_iter().map(|(_, c)| c).collect()
}

/// Group each peer's audio files by remote directory and rank the folders
/// that look like the wanted album, best first.
///
/// A folder qualifies when the album's words appear in its path and the
/// primary artist's words appear in its path or file names. Only files in an
/// allowed format pass (see `rank_file`'s format rules); a folder mixing
/// formats keeps just its best-preferred format's files and loses the
/// uniformity bonus.
///
/// Weights: match 50 (album is the folder's own name: 50, elsewhere in the
/// path: 35), track count 20 (one point per track up to 20), format 20
/// (scaled like `rank_file`), uniform format 10. Ties use the same peer
/// tie-breakers as `rank_candidates`.
pub fn pick_album_folder(
    wanted_album: &str,
    wanted_artist: &str,
    responses: &[Response],
    prefs: &FormatPrefs,
) -> Vec<AlbumCandidate> {
    let album = clean_title(wanted_album);
    let artist = primary_artist(wanted_artist);
    if album.is_empty() {
        return Vec::new();
    }
    let mut ranked: Vec<(&Response, AlbumCandidate)> = Vec::new();
    for r in responses {
        let mut folders: BTreeMap<String, Vec<&File>> = BTreeMap::new();
        for f in &r.files {
            if !AUDIO.contains(&extension(f).as_str()) {
                continue;
            }
            let dir = f.filename.rsplit_once(['\\', '/']).map_or("", |(d, _)| d);
            folders.entry(dir.to_string()).or_default().push(f);
        }
        for (dir, files) in folders {
            let segs = segments(&dir);
            let path = normalize(&segs.join(" "));
            let own_name = segs.last().map(|s| clean_title(s)).unwrap_or_default();
            let names = normalize(
                &files
                    .iter()
                    .map(|f| f.filename.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
            );
            if !contains_words(&path, &album)
                || !(contains_words(&path, &artist) || contains_words(&names, &artist))
            {
                continue;
            }
            let match_points = if own_name == album || own_name.ends_with(&format!(" {album}")) {
                50.0
            } else {
                35.0
            };

            let formats: Vec<Option<usize>> =
                files.iter().map(|f| allowed_format(f, prefs)).collect();
            let Some(best) = formats.iter().flatten().min().copied() else {
                continue;
            };
            let kept: Vec<File> = files
                .iter()
                .zip(&formats)
                .filter(|(_, i)| **i == Some(best))
                .map(|(f, _)| (*f).clone())
                .collect();
            let uniform = kept.len() == files.len();

            let score = match_points
                + (kept.len().min(20) as f32)
                + 20.0 * format_score(best, prefs)
                + if uniform { 10.0 } else { 0.0 };
            ranked.push((
                r,
                AlbumCandidate {
                    username: r.username.clone(),
                    directory: dir,
                    files: kept,
                    score,
                },
            ));
        }
    }
    ranked.sort_by(|(ra, a), (rb, b)| score_order(a.score, b.score).then(peer_order(ra, rb)));
    ranked.into_iter().map(|(_, c)| c).collect()
}

/// Every peer folder holding audio, for a manual search: at most `max`.
/// Nothing is judged against a wanted track, and files outside `prefs` (or
/// locked) are kept but not `preferred`. Folders with the best preferred
/// format come first, then the usual peer order, then more preferred files.
pub fn group_results(
    responses: &[Response],
    prefs: &FormatPrefs,
    max: usize,
) -> Vec<ResultFolder> {
    let mut found: Vec<(Option<usize>, &Response, ResultFolder)> = Vec::new();
    for r in responses {
        let mut folders: BTreeMap<&str, Vec<&File>> = BTreeMap::new();
        for f in &r.files {
            if AUDIO.contains(&extension(f).as_str()) {
                let dir = f.filename.rsplit_once(['\\', '/']).map_or("", |(d, _)| d);
                folders.entry(dir).or_default().push(f);
            }
        }
        for (dir, mut files) in folders {
            files.sort_by(|a, b| a.filename.cmp(&b.filename));
            let best = files.iter().filter_map(|f| allowed_format(f, prefs)).min();
            found.push((
                best,
                r,
                ResultFolder {
                    username: r.username.clone(),
                    directory: dir.to_string(),
                    has_free_upload_slot: r.has_free_upload_slot,
                    upload_speed: r.upload_speed,
                    queue_length: r.queue_length,
                    files: files
                        .into_iter()
                        .map(|f| ResultFile {
                            name: segments(&f.filename).last().copied().unwrap_or("").to_string(),
                            preferred: allowed_format(f, prefs).is_some(),
                            file: f.clone(),
                        })
                        .collect(),
                },
            ));
        }
    }
    let preferred = |f: &ResultFolder| f.files.iter().filter(|x| x.preferred).count();
    found.sort_by(|(ba, ra, a), (bb, rb, b)| {
        (ba.unwrap_or(usize::MAX))
            .cmp(&bb.unwrap_or(usize::MAX))
            .then(peer_order(ra, rb))
            .then(preferred(b).cmp(&preferred(a)))
    });
    found.into_iter().take(max).map(|(_, _, f)| f).collect()
}

/// Whether a remote file name is safe to map into the downloads folder: it
/// names a file and has no `.` or `..` segments.
pub fn safe_remote(remote_filename: &str) -> bool {
    let segs = segments(remote_filename);
    !segs.is_empty() && !segs.iter().any(|s| matches!(s.trim(), "." | ".."))
}

/// The files of an album folder that are the `wanted` tracks: for each
/// track, the folder file whose name matches its title best (similarity of
/// at least 0.6, see `title_similarity`), with duration breaking ties. A
/// file is picked at most once. Tracks with no match are left out, so the
/// result can be shorter than `wanted`. Files come back in folder order.
pub fn files_for_tracks(folder: &[File], wanted: &[WantedTrack]) -> Vec<File> {
    let mut picked: Vec<usize> = pair_files_with_tracks(folder, wanted)
        .into_iter()
        .map(|(f, _)| f)
        .collect();
    picked.sort_unstable();
    picked.into_iter().map(|i| folder[i].clone()).collect()
}

/// Which `folder` file is which `wanted` track, as `(file index, track
/// index)` pairs in `wanted` order, by the same rules as
/// [`files_for_tracks`]. Used after a download to know which recording each
/// file is, so its MusicBrainz ids can be written before beets imports it.
pub fn pair_files_with_tracks(folder: &[File], wanted: &[WantedTrack]) -> Vec<(usize, usize)> {
    let mut picked: Vec<(usize, usize)> = Vec::new();
    for (wi, w) in wanted.iter().enumerate() {
        let title = clean_title(&w.title);
        let best = folder
            .iter()
            .enumerate()
            .filter(|(i, _)| !picked.iter().any(|(f, _)| f == i))
            .filter_map(|(i, f)| {
                let sim = title_similarity(&title, &file_title(&f.filename, &title));
                let off = match (w.duration_secs, f.length) {
                    (Some(a), Some(b)) => a.abs_diff(b) as f32,
                    _ => 15.0,
                };
                (sim >= MIN_TITLE).then_some((i, sim * 100.0 - off.min(30.0) / 10.0))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((i, _)) = best {
            picked.push((i, wi));
        }
    }
    picked
}

/// Turn text into a slskd-friendly query: drop bracketed parts and "feat."
/// credits, replace punctuation with spaces, collapse whitespace.
fn query_text(s: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    for c in s.chars() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    let norm = normalize(&out);
    let cut = [" feat ", " ft ", " featuring "]
        .iter()
        .filter_map(|sep| format!("{norm} ").find(sep))
        .min();
    match cut {
        Some(i) => norm[..i].trim().to_string(),
        None => norm,
    }
}

/// Queries to try for one track, in order: "primary artist title", then
/// "title" alone. Duplicates and empty queries are dropped.
pub fn search_queries(wanted: &WantedTrack) -> Vec<String> {
    let title = query_text(&wanted.title);
    let artist = primary_artist(&wanted.artist);
    let mut out = Vec::new();
    for q in [format!("{artist} {title}"), title] {
        let q = q.trim().to_string();
        if !q.is_empty() && !out.contains(&q) {
            out.push(q);
        }
    }
    out
}

/// Query for a whole album: "primary artist album".
pub fn album_query(artist: &str, album: &str) -> String {
    format!("{} {}", primary_artist(artist), query_text(album))
        .trim()
        .to_string()
}

/// Where slskd saves a finished download on its own disk:
/// `<downloads_dir>/<last remote directory>/<file name>`.
pub fn remote_to_local(remote_filename: &str, downloads_dir: &Path) -> PathBuf {
    let segs = segments(remote_filename);
    match segs.as_slice() {
        [] => downloads_dir.to_path_buf(),
        [name] => downloads_dir.join(name),
        [.., dir, name] => downloads_dir.join(dir).join(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_results_keep_everything_and_rank_folders() {
        let file = |name: &str| File {
            filename: name.into(),
            ..File::default()
        };
        let locked = File {
            is_locked: Some(true),
            ..file("a\\B\\2.flac")
        };
        let responses = vec![
            Response {
                username: "mp3".into(),
                has_free_upload_slot: true,
                files: vec![file("x\\B\\1.mp3"), file("x\\B\\cover.jpg")],
                ..Response::default()
            },
            Response {
                username: "ogg".into(),
                has_free_upload_slot: true,
                files: vec![file("y\\B\\1.ogg")],
                ..Response::default()
            },
            Response {
                username: "flac".into(),
                files: vec![locked, file("a\\B\\1.flac")],
                ..Response::default()
            },
        ];
        let got = group_results(&responses, &FormatPrefs::default(), 10);
        let users: Vec<&str> = got.iter().map(|f| f.username.as_str()).collect();
        assert_eq!(users, ["flac", "mp3", "ogg"]);
        assert_eq!(got[0].directory, "a\\B");
        let files: Vec<(&str, bool)> =
            got[0].files.iter().map(|f| (f.name.as_str(), f.preferred)).collect();
        assert_eq!(files, [("1.flac", true), ("2.flac", false)]);
        assert_eq!(got[1].files.len(), 1, "only audio is listed");
        assert!(!got[2].files[0].preferred);
        assert_eq!(group_results(&responses, &FormatPrefs::default(), 2).len(), 2);
    }

    #[test]
    fn remote_names_with_dots_are_unsafe() {
        assert!(safe_remote("@@a\\Album\\01 ...And.flac"));
        assert!(!safe_remote("a\\..\\x.flac"));
        assert!(!safe_remote("a/./x.flac"));
        assert!(!safe_remote("\\"));
    }

    #[test]
    fn files_for_tracks_picks_only_the_wanted_titles() {
        let folder = vec![
            file("@@x\\Music\\A\\Album\\01 - Intro.flac", None, Some(60)),
            file(
                "@@x\\Music\\A\\Album\\02 - Second Song.flac",
                None,
                Some(200),
            ),
            file(
                "@@x\\Music\\A\\Album\\03 - Third (Live).flac",
                None,
                Some(180),
            ),
            file("@@x\\Music\\A\\Album\\04 - Third.flac", None, Some(181)),
        ];
        let want = vec![
            wanted("Third", "A", Some("Album"), Some(181)),
            wanted("Second Song", "A", Some("Album"), None),
            wanted("Not There", "A", Some("Album"), None),
        ];
        let got: Vec<String> = files_for_tracks(&folder, &want)
            .into_iter()
            .map(|f| f.filename)
            .collect();
        assert_eq!(got.len(), 2);
        assert!(got[0].ends_with("02 - Second Song.flac"));
        assert!(got[1].ends_with("04 - Third.flac"));
    }

    #[test]
    fn pair_files_with_tracks_says_which_file_is_which_track() {
        let folder = vec![
            file("@@x\\Music\\A\\Album\\01 - Intro.flac", None, None),
            file("@@x\\Music\\A\\Album\\02 - Second Song.flac", None, None),
        ];
        let want = vec![
            wanted("Not There", "A", Some("Album"), None),
            wanted("Second Song", "A", Some("Album"), None),
            wanted("Intro", "A", Some("Album"), None),
        ];
        assert_eq!(pair_files_with_tracks(&folder, &want), vec![(1, 1), (0, 2)]);
    }

    fn wanted(title: &str, artist: &str, album: Option<&str>, secs: Option<u32>) -> WantedTrack {
        WantedTrack {
            title: title.into(),
            artist: artist.into(),
            album: album.map(Into::into),
            duration_secs: secs,
            mbid: None,
        }
    }

    fn file(name: &str, bit_rate: Option<u32>, length: Option<u32>) -> File {
        File {
            filename: name.into(),
            size: 1000,
            bit_rate,
            length,
            ..Default::default()
        }
    }

    fn peer(user: &str, files: Vec<File>) -> Response {
        Response {
            username: user.into(),
            has_free_upload_slot: true,
            upload_speed: 100,
            queue_length: 0,
            files,
        }
    }

    #[test]
    fn prefers_earlier_format() {
        let w = wanted("Karma Police", "Radiohead", Some("OK Computer"), Some(264));
        let flac = file(
            r"@@a\Music\Radiohead\OK Computer\06 - Karma Police.flac",
            None,
            Some(264),
        );
        let mp3 = file(
            r"@@a\Music\Radiohead\OK Computer\06 - Karma Police.mp3",
            Some(320),
            Some(264),
        );
        let prefs = FormatPrefs::default();
        assert!(rank_file(&w, &flac, &prefs).unwrap() > rank_file(&w, &mp3, &prefs).unwrap());
        let mp3_first = FormatPrefs {
            formats: vec!["mp3".into(), "flac".into()],
            min_bitrate: 320,
        };
        assert!(
            rank_file(&w, &mp3, &mp3_first).unwrap() > rank_file(&w, &flac, &mp3_first).unwrap()
        );
        let ogg = file(
            r"@@a\Radiohead\OK Computer\06 - Karma Police.ogg",
            Some(320),
            Some(264),
        );
        assert_eq!(rank_file(&w, &ogg, &prefs), None);
    }

    #[test]
    fn rejects_low_bitrate_and_penalizes_unknown() {
        let w = wanted("Karma Police", "Radiohead", None, None);
        let prefs = FormatPrefs::default();
        let low = file(r"@@a\Radiohead\06 - Karma Police.mp3", Some(192), None);
        assert_eq!(rank_file(&w, &low, &prefs), None);
        let good = rank_file(
            &w,
            &file(r"@@a\Radiohead\06 - Karma Police.mp3", Some(320), None),
            &prefs,
        )
        .unwrap();
        let unknown = rank_file(
            &w,
            &file(r"@@a\Radiohead\06 - Karma Police.mp3", None, None),
            &prefs,
        )
        .unwrap();
        assert!(good > unknown);
        let locked = File {
            is_locked: Some(true),
            ..file(r"@@a\Radiohead\06 - Karma Police.flac", None, None)
        };
        assert_eq!(rank_file(&w, &locked, &prefs), None);
    }

    #[test]
    fn duration_penalty() {
        let w = wanted("Karma Police", "Radiohead", None, Some(264));
        let prefs = FormatPrefs::default();
        let at = |len| {
            rank_file(
                &w,
                &file(r"@@a\Radiohead\Karma Police.flac", None, Some(len)),
                &prefs,
            )
            .unwrap()
        };
        assert_eq!(at(264), at(266));
        assert!(at(264) > at(280));
        assert!(at(280) > at(300));
        assert_eq!(at(300), at(400));
    }

    #[test]
    fn wrong_artist_or_title_rejected() {
        let w = wanted("Creep", "Radiohead", None, None);
        let prefs = FormatPrefs::default();
        assert_eq!(
            rank_file(
                &w,
                &file(r"@@a\Stone Temple Pilots\Core\Creep.flac", None, None),
                &prefs
            ),
            None
        );
        assert_eq!(
            rank_file(
                &w,
                &file(
                    r"@@a\Radiohead\Pablo Honey\Anyone Can Play Guitar.flac",
                    None,
                    None
                ),
                &prefs
            ),
            None
        );
        // Artist only far up the path still counts, just for less.
        let near = rank_file(
            &w,
            &file(r"@@a\Radiohead\Pablo Honey\02 Creep.flac", None, None),
            &prefs,
        )
        .unwrap();
        let far = rank_file(
            &w,
            &file(r"@@a\Radiohead\x\y\z\02 Creep.flac", None, None),
            &prefs,
        )
        .unwrap();
        assert!(near > far);
    }

    #[test]
    fn strips_track_numbers_and_brackets() {
        let t = clean_title("Karma Police");
        assert_eq!(file_title(r"x\01 - Karma Police.flac", &t), "karma police");
        assert_eq!(
            file_title(r"x\06. Karma Police [Remastered].flac", &t),
            "karma police"
        );
        assert_eq!(
            file_title(r"x\1-06 Karma Police (2017).flac", &t),
            "karma police"
        );
        // A title that itself starts with a number keeps it.
        let t = clean_title("99 Problems");
        assert_eq!(file_title(r"x\03 - 99 Problems.mp3", &t), "99 problems");
        // A live version is penalized below the title threshold.
        let w = wanted("Creep", "Radiohead", None, None);
        let prefs = FormatPrefs::default();
        let studio = rank_file(
            &w,
            &file(r"@@a\Radiohead\02 Creep.flac", None, None),
            &prefs,
        )
        .unwrap();
        assert_eq!(
            rank_file(
                &w,
                &file(r"@@a\Radiohead\02 Creep (Live).flac", None, None),
                &prefs
            ),
            None
        );
        assert!(studio > 80.0);
    }

    #[test]
    fn candidates_sorted_with_peer_tie_breaks() {
        let w = wanted("Creep", "Radiohead", None, None);
        let f = file(r"@@a\Radiohead\Pablo Honey\02 Creep.flac", None, None);
        let busy = Response {
            has_free_upload_slot: false,
            ..peer("busy", vec![f.clone()])
        };
        let slow_queue = Response {
            queue_length: 5,
            ..peer("queued", vec![f.clone()])
        };
        let best = peer("best", vec![f.clone()]);
        let worse = peer(
            "mp3",
            vec![file(
                r"@@a\Radiohead\Pablo Honey\02 Creep.mp3",
                Some(320),
                None,
            )],
        );
        let ranked = rank_candidates(
            &w,
            &[busy, worse, slow_queue, best],
            &FormatPrefs::default(),
        );
        let users: Vec<&str> = ranked.iter().map(|c| c.username.as_str()).collect();
        assert_eq!(users, ["best", "queued", "busy", "mp3"]);
    }

    #[test]
    fn album_folders_grouped_and_ranked() {
        let flac_dir = peer(
            "flac",
            vec![
                file(
                    r"@@a\Music\Radiohead\OK Computer\01 Airbag.flac",
                    None,
                    None,
                ),
                file(
                    r"@@a\Music\Radiohead\OK Computer\02 Paranoid Android.flac",
                    None,
                    None,
                ),
                file(r"@@a\Music\Radiohead\OK Computer\cover.jpg", None, None),
                file(r"@@a\Music\Radiohead\Kid A\01 Everything.flac", None, None),
            ],
        );
        let mixed = peer(
            "mixed",
            vec![
                file(r"@@b\Radiohead - OK Computer\01 Airbag.flac", None, None),
                file(
                    r"@@b\Radiohead - OK Computer\02 Paranoid Android.mp3",
                    Some(320),
                    None,
                ),
            ],
        );
        let other = peer(
            "other",
            vec![file(
                r"@@c\Muse\OK Computer Covers\01 Airbag.flac",
                None,
                None,
            )],
        );
        let ranked = pick_album_folder(
            "OK Computer",
            "Radiohead",
            &[mixed, other, flac_dir],
            &FormatPrefs::default(),
        );
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].username, "flac");
        assert_eq!(ranked[0].directory, r"@@a\Music\Radiohead\OK Computer");
        assert_eq!(ranked[0].files.len(), 2);
        assert_eq!(ranked[1].username, "mixed");
        assert_eq!(ranked[1].files.len(), 1);
        assert!(ranked[1].files[0].filename.ends_with(".flac"));
    }

    #[test]
    fn queries_strip_punctuation_and_features() {
        let w = wanted(
            "Don't Stop Me Now (feat. Someone) [Remastered]",
            "Queen & David Bowie",
            None,
            None,
        );
        assert_eq!(
            search_queries(&w),
            vec!["queen don t stop me now", "don t stop me now"]
        );
        let w = wanted("Song ft. B", "A, B", None, None);
        assert_eq!(search_queries(&w), vec!["a song", "song"]);
        assert_eq!(
            album_query("Radiohead feat. X", "OK Computer (Deluxe)"),
            "radiohead ok computer"
        );
    }

    #[test]
    fn remote_paths_map_to_local() {
        let dl = Path::new("/srv/slskd/downloads");
        assert_eq!(
            remote_to_local(r"@@abcde\Music\Artist\Album\01 - Title.flac", dl),
            PathBuf::from("/srv/slskd/downloads/Album/01 - Title.flac")
        );
        assert_eq!(
            remote_to_local("Title.mp3", dl),
            PathBuf::from("/srv/slskd/downloads/Title.mp3")
        );
    }

    #[test]
    fn transfer_outcomes() {
        let t = |s: &str| Transfer {
            filename: "f".into(),
            state: s.into(),
            ..Default::default()
        };
        assert_eq!(
            t("Completed, Succeeded").outcome(),
            TransferOutcome::Succeeded
        );
        assert_eq!(
            t("Completed, Rejected").outcome(),
            TransferOutcome::Failed("Completed, Rejected".into())
        );
        assert_eq!(t("Queued, Remotely").outcome(), TransferOutcome::Pending);
        assert_eq!(t("InProgress").outcome(), TransferOutcome::Pending);
    }
}
