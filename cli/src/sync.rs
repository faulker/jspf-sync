//! The end-to-end flow: match playlist tracks in Navidrome, download the
//! missing ones through slskd, import them with beets, rescan, then write the
//! Navidrome playlist.

use crate::active::{self, Entry, Outcome};
use crate::beets::{self, Beets, ImportMode, ImportResult, ReviewItem, IMPORT_LOCK};
use crate::config::{Config, DownloadConfig};
use crate::decisions::{self, Candidate, Decisions};
use crate::download::{self, FetchOpts, FetchResult};
use crate::jspf::{Playlist, WantedTrack};
use crate::lbpush::ListenBrainz;
use crate::matcher;
use crate::navidrome::{Navidrome, Song};
use crate::pending::{self, Pending, Request};
use crate::prompt::{self, Decision, Destination, SameSongAnswer};
use crate::slskd::Slskd;
use crate::state::State;
use anyhow::{bail, Context, Result};
use futures_util::stream::{FuturesUnordered, StreamExt};
use jspf_sync_core::listenbrainz as lb;
use jspf_sync_core::playlist_sync::{next_baseline, plan, SyncMode};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Options from the command line.
#[derive(Debug, Clone)]
pub struct Options {
    /// Which Navidrome playlist to write, and in which mode.
    pub decision: Decision,
    /// Where per-playlist baselines are kept.
    pub state_path: PathBuf,
    /// ListenBrainz API base (the official one unless a test overrides it).
    pub lb_base: String,
    /// Only report what is found and missing; change nothing.
    pub dry_run: bool,
    /// How long to wait for all downloads and imports together.
    pub download_timeout: Duration,
    /// How long to wait for the Navidrome scan.
    pub scan_timeout: Duration,
    /// Fetch and import missing tracks as whole albums instead of one by one.
    pub album: bool,
    /// Only fetch these missing tracks (1-based positions); the rest stay
    /// missing this run. A retry also ignores another sync's open request.
    pub only: Option<BTreeSet<usize>>,
    /// How a retried track (1-based position, also in `only`) treats a song
    /// beets already has; positions left out use [`RetryMode::Normal`].
    pub retry: BTreeMap<usize, RetryMode>,
    /// Ask in the terminal about possible matches. When false they are saved
    /// as open questions (see [`decisions`]) and the track is held.
    pub interactive: bool,
}

/// How a single-track retry handles a song beets says it already has.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RetryMode {
    /// Download it unless beets has it.
    #[default]
    Normal,
    /// Only look for it again: check beets' copy is still on disk, rescan
    /// Navidrome and search. Never downloads.
    Locate,
    /// Download it even though beets has it; the new files replace beets' copy.
    Download,
}

impl Options {
    /// The retry mode for the track at result index `i`.
    pub fn retry_mode(&self, i: usize) -> RetryMode {
        self.retry.get(&(i + 1)).copied().unwrap_or_default()
    }
}

/// What happened to one playlist track.
#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    /// Already in the library.
    Found,
    /// Downloaded by this run and now in the library.
    Downloaded,
    /// Not in the library (dry run, or never showed up after downloading).
    Missing(String),
    /// Downloaded, but beets found no close match; the files wait in the
    /// review folder.
    NeedsManual(String),
    /// Imported by beets, but Navidrome search can't match it.
    Unmatched(String),
    /// A library song looks like it but isn't a sure match; held, not
    /// downloaded, until the user answers.
    Unsure(String),
    /// Already in the beets library (found before downloading, or beets
    /// skipped the download as a duplicate); waits for the Navidrome rescan.
    InBeets,
    /// Still downloading or importing when the wait ran out.
    TimedOut,
    /// Not in the library, and the user marked it ignored, so it isn't
    /// searched for unless retried on its own.
    Ignored,
    Failed(String),
}

/// Per-track result, in playlist order.
#[derive(Debug, Clone)]
pub struct TrackResult {
    pub track: WantedTrack,
    pub status: Status,
    pub song_id: Option<String>,
    /// beets' copy of a track Navidrome can't match, for the report.
    pub beets: Option<beets::LibraryItem>,
}

/// Result of a whole run.
#[derive(Debug)]
pub struct Report {
    pub tracks: Vec<TrackResult>,
    pub playlist_id: Option<String>,
    /// What was written to Navidrome (and ListenBrainz); `None` for dry runs
    /// and when no track was in the library.
    pub write: Option<WriteSummary>,
}

/// What the playlist write did.
#[derive(Debug, Clone, Default)]
pub struct WriteSummary {
    pub playlist_name: String,
    pub created: bool,
    pub mode: SyncMode,
    pub added: usize,
    pub removed: usize,
    pub pushed_added: usize,
    pub pushed_removed: usize,
    /// Problems and skips worth telling the user about.
    pub notes: Vec<String>,
}

impl Report {
    /// True when every track ended up in the library or is ignored.
    pub fn complete(&self) -> bool {
        self.tracks
            .iter()
            .all(|t| t.song_id.is_some() || t.status == Status::Ignored)
    }

    /// Human-readable summary, one line per track plus totals.
    pub fn render(&self) -> String {
        let mut out = String::new();
        let (mut found, mut downloaded, mut missing, mut unsure, mut ignored) = (0, 0, 0, 0, 0);
        for (i, t) in self.tracks.iter().enumerate() {
            let label = match &t.status {
                Status::Found => {
                    found += 1;
                    "found".to_string()
                }
                Status::Downloaded => {
                    downloaded += 1;
                    "downloaded".to_string()
                }
                Status::Missing(why) => {
                    missing += 1;
                    format!("missing: {why}")
                }
                Status::NeedsManual(why) => {
                    missing += 1;
                    format!("needs review: {why}")
                }
                Status::Unmatched(why) => {
                    missing += 1;
                    format!("unmatched: {why}")
                }
                Status::Unsure(why) => {
                    unsure += 1;
                    format!("possible match: {why}")
                }
                Status::InBeets => {
                    missing += 1;
                    "in the beets library, not found in Navidrome".to_string()
                }
                Status::TimedOut => {
                    missing += 1;
                    "still downloading or importing at timeout".to_string()
                }
                Status::Ignored => {
                    ignored += 1;
                    "ignored, not searched".to_string()
                }
                Status::Failed(why) => {
                    missing += 1;
                    format!("failed: {why}")
                }
            };
            out.push_str(&format!(
                "{:>3}. {} - {}  [{}]\n",
                i + 1,
                t.track.artist,
                t.track.title,
                label
            ));
        }
        out.push_str(&format!(
            "\n{found} already in library, {downloaded} downloaded, {missing} still missing\n"
        ));
        if unsure > 0 {
            out.push_str(&format!(
                "{unsure} possible match(es) waiting for your answer, not downloaded\n"
            ));
        }
        if ignored > 0 {
            out.push_str(&format!(
                "{ignored} ignored track(s) not searched (retry one by position to try it)\n"
            ));
        }
        if let Some(id) = &self.playlist_id {
            out.push_str(&format!("Navidrome playlist id: {id}\n"));
        }
        if let Some(w) = &self.write {
            if w.created {
                out.push_str(&format!(
                    "Created playlist '{}' with {} songs.\n",
                    w.playlist_name, w.added
                ));
            } else {
                out.push_str(&format!(
                    "Updated playlist '{}' (mode: {}): {} added, {} removed.\n",
                    w.playlist_name,
                    w.mode.as_str(),
                    w.added,
                    w.removed
                ));
            }
            if w.mode == SyncMode::TwoWay && !w.created {
                out.push_str(&format!(
                    "ListenBrainz: {} added, {} removed.\n",
                    w.pushed_added, w.pushed_removed
                ));
            }
            for n in &w.notes {
                out.push_str(&format!("note: {n}\n"));
            }
        }
        out
    }
}

/// Run the whole sync for one playlist.
pub async fn run(cfg: &Config, playlist: &Playlist, opts: &Options) -> Result<Report> {
    let nav = Navidrome::new(cfg.navidrome.clone());
    nav.ping().await?;
    // Load before downloading anything so a corrupt file fails early.
    let mut state = State::load(&opts.state_path)?;

    let decisions_path = decisions::path_for(&opts.state_path);
    let mut answers = Decisions::load(&decisions_path)?;
    let mut skipped: HashSet<String> = HashSet::new();

    let mut results = Vec::with_capacity(playlist.tracks.len());
    for (i, t) in playlist.tracks.iter().enumerate() {
        let key = pending::track_key(t);
        if let Some(s) = nav.find(t).await? {
            logi!("  in library: {} - {}  (song {})", t.artist, t.title, s.id);
            if !opts.dry_run && answers.get(&key).is_some_and(|e| e.asked.is_some()) {
                Decisions::update(&decisions_path, |d| d.clear_question(&key))?;
                answers = Decisions::load(&decisions_path)?;
            }
            results.push(found(t, &s, Status::Found));
            continue;
        }
        if let Some(s) = confirmed_song(&nav, &answers, &decisions_path, &key, opts.dry_run).await?
        {
            logi!(
                "  in library (you confirmed it): {} - {}  (song {})",
                t.artist,
                t.title,
                s.id
            );
            results.push(found(t, &s, Status::Found));
            continue;
        }
        if answers.is_ignored(&key) && !retrying(opts, i) {
            logi!("  ignored, not searching: {} - {}", t.artist, t.title);
            results.push(TrackResult {
                track: t.clone(),
                status: Status::Ignored,
                song_id: None,
                beets: None,
            });
            continue;
        }
        logi!("  not in library: {} - {}", t.artist, t.title);
        let near = near_misses(&nav, t).await;
        let rejected = answers
            .get(&key)
            .map(|e| e.different.clone())
            .unwrap_or_default();
        let candidates: Vec<Candidate> = near
            .iter()
            .filter(|s| matcher::is_maybe(t, s) && !rejected.contains(&s.id))
            .take(decisions::MAX_CANDIDATES)
            .map(Candidate::from)
            .collect();
        let result = if candidates.is_empty() {
            None
        } else {
            let ask = AskCtx {
                opts,
                path: &decisions_path,
                near: &near,
            };
            ask_about(&ask, t, &key, &candidates, &mut skipped)?
        };
        answers = Decisions::load(&decisions_path)?;
        results.push(result.unwrap_or_else(|| TrackResult {
            track: t.clone(),
            status: Status::Missing("not in library".into()),
            song_id: None,
            beets: None,
        }));
    }
    let held = results
        .iter()
        .filter(|r| matches!(r.status, Status::Unsure(_)))
        .count();
    if held > 0 {
        logi!("{held} possible match(es) held for your answer instead of downloading");
    }
    let missing: Vec<usize> = (0..results.len())
        .filter(|&i| {
            results[i].song_id.is_none()
                && !matches!(results[i].status, Status::Unsure(_) | Status::Ignored)
        })
        .collect();
    logi!(
        "{} of {} tracks already in Navidrome",
        results.len() - missing.len(),
        results.len()
    );

    if opts.dry_run {
        return Ok(Report {
            tracks: results,
            playlist_id: None,
            write: None,
        });
    }

    // Tracks beets already has, keyed by result index, as beets tags them.
    let mut aliases: HashMap<usize, WantedTrack> = HashMap::new();
    let pl_name = playlist.title.as_deref().or(playlist.identifier.as_deref());
    let fetch = to_fetch(&missing, opts.only.as_ref());
    if !fetch.is_empty() {
        download_missing(cfg, opts, &nav, &mut results, &fetch, &mut aliases, pl_name).await?;
    }
    // Album mode also completes the albums of tracks already here as singletons.
    let upgraded = if opts.album && opts.only.is_none() {
        complete_albums(cfg, opts, &results, &mut aliases, pl_name).await?
    } else {
        Vec::new()
    };
    // Old singleton song id -> the album copy's, for the playlist write.
    let mut renamed: HashMap<String, String> = HashMap::new();
    // Only rescan when something new reached the library.
    if !upgraded.is_empty()
        || missing
            .iter()
            .any(|&i| matches!(results[i].status, Status::Downloaded | Status::InBeets))
    {
        logi!("Scanning Navidrome library...");
        nav.scan_and_wait(opts.scan_timeout).await?;
        for &i in &upgraded {
            let t = results[i].track.clone();
            let old = results[i].song_id.clone();
            let mut hit = nav.find(&t).await?.filter(|s| Some(&s.id) != old.as_ref());
            if hit.is_none() {
                if let Some(alias) = aliases.get(&i) {
                    hit = nav
                        .find(alias)
                        .await?
                        .filter(|s| Some(&s.id) != old.as_ref());
                }
            }
            match (hit, old) {
                (Some(s), Some(old)) => {
                    logi!("  now from its album: {} - {}  (song {})", t.artist, t.title, s.id);
                    renamed.insert(old, s.id.clone());
                    results[i] = found(&t, &s, Status::Found);
                }
                _ => logw!(
                    "  Navidrome doesn't show the album copy of {} - {} yet; the playlist keeps the old song",
                    t.artist,
                    t.title
                ),
            }
        }
        for &i in &missing {
            let t = results[i].track.clone();
            let mut hit = nav.find(&t).await?;
            if hit.is_none() {
                if let Some(alias) = aliases.get(&i) {
                    hit = nav.find(alias).await?;
                }
            }
            if let Some(s) = hit {
                logi!(
                    "  now in library: {} - {}  (song {})",
                    t.artist,
                    t.title,
                    s.id
                );
                let status = if results[i].status == Status::Downloaded {
                    Status::Downloaded
                } else {
                    Status::Found
                };
                results[i] = found(&t, &s, status);
            } else if results[i].status == Status::InBeets {
                logi!(
                    "  beets has it but Navidrome can't find it: {} - {}",
                    t.artist,
                    t.title
                );
                results[i].status = Status::Unmatched(
                    "beets already has it, but Navidrome can't find it by the playlist's names or beets' tags (check the tags)".into(),
                );
                results[i].beets = beets_copy(cfg, &t, aliases.get(&i)).await;
            } else if results[i].status == Status::Downloaded {
                logi!(
                    "  imported by beets but not found in Navidrome: {} - {}",
                    t.artist,
                    t.title
                );
                log_near_misses(&nav, &t).await;
                results[i].status = Status::Unmatched(
                    "beets imported it but Navidrome search can't find it (tags may differ)".into(),
                );
                results[i].beets = beets_copy(cfg, &t, aliases.get(&i)).await;
            } else {
                logi!("  still missing: {} - {}", t.artist, t.title);
            }
        }
    }
    // Repeats of a replaced track point at the album copy too.
    for r in results.iter_mut() {
        if let Some(new) = r.song_id.as_ref().and_then(|id| renamed.get(id)) {
            r.song_id = Some(new.clone());
        }
    }
    forget_found_requests(opts, &results);

    let ids: Vec<String> = results.iter().filter_map(|r| r.song_id.clone()).collect();
    if ids.is_empty() {
        logi!("No tracks in the library; not writing a playlist.");
        return Ok(Report {
            tracks: results,
            playlist_id: None,
            write: None,
        });
    }
    let (playlist_id, summary) = write_playlist(
        cfg, &nav, playlist, opts, &results, &ids, &renamed, &mut state,
    )
    .await?;
    Ok(Report {
        tracks: results,
        playlist_id: Some(playlist_id),
        write: Some(summary),
    })
}

/// Whether this run retries the track at index `i` on its own (its 1-based
/// position is in `only`), which searches for it even when it's ignored.
pub fn retrying(opts: &Options, i: usize) -> bool {
    opts.only.as_ref().is_some_and(|o| o.contains(&(i + 1)))
}

/// The missing indices to fetch: all of them, or only those whose 1-based
/// position is in `only`.
pub fn to_fetch(missing: &[usize], only: Option<&BTreeSet<usize>>) -> Vec<usize> {
    missing
        .iter()
        .copied()
        .filter(|i| only.is_none_or(|o| o.contains(&(i + 1))))
        .collect()
}

/// Why two-way sync can't be used for this playlist, or `None` when it can:
/// the playlist needs a ListenBrainz identifier and `LISTENBRAINZ_TOKEN` must be set.
pub fn two_way_blocked(cfg: &Config, playlist: &Playlist) -> Option<String> {
    let has_lb = playlist
        .identifier
        .as_deref()
        .and_then(lb::playlist_mbid)
        .is_some();
    match (has_lb, cfg.listenbrainz_token.is_some()) {
        (true, true) => None,
        (false, true) => Some("the JSPF doesn't point at a ListenBrainz playlist".into()),
        (true, false) => Some("LISTENBRAINZ_TOKEN isn't set".into()),
        (false, false) => Some(
            "the JSPF doesn't point at a ListenBrainz playlist and LISTENBRAINZ_TOKEN isn't set"
                .into(),
        ),
    }
}

/// `ids` with every id in `renamed` swapped for its new one.
pub fn rename_ids(ids: &[String], renamed: &HashMap<String, String>) -> Vec<String> {
    ids.iter()
        .map(|id| renamed.get(id).unwrap_or(id).clone())
        .collect()
}

/// Write the matched songs `ids` to Navidrome as the decision says, push
/// two-way edits to ListenBrainz, and save the new baseline. Songs in
/// `renamed` (singletons replaced by their album copy) count as the same
/// song under the new id, so no mode drops or doubles them. Returns the
/// playlist id and a summary.
#[allow(clippy::too_many_arguments)]
async fn write_playlist(
    cfg: &Config,
    nav: &Navidrome,
    playlist: &Playlist,
    opts: &Options,
    results: &[TrackResult],
    ids: &[String],
    renamed: &HashMap<String, String>,
    state: &mut State,
) -> Result<(String, WriteSummary)> {
    let mode = opts.decision.mode;
    let labels = song_labels(results);
    let (id, name) = match &opts.decision.dest {
        Destination::New { name } => {
            let id = nav.create_playlist(name, ids).await?;
            logi!(
                "Created playlist '{name}' (id {id}) with {} tracks",
                ids.len()
            );
            for s in ids {
                logi!("  + {}", labels.get(s).map_or(s.as_str(), String::as_str));
            }
            state.set(&id, next_baseline(ids, ids, &[], &[]));
            state.save(&opts.state_path)?;
            let summary = WriteSummary {
                playlist_name: name.clone(),
                created: true,
                mode,
                added: ids.len(),
                ..WriteSummary::default()
            };
            return Ok((id, summary));
        }
        Destination::Existing { id, name } => (id.clone(), name.clone()),
    };

    let entries = nav.playlist_entries(&id).await?;
    let written: Vec<String> = entries.iter().map(|e| e.id.clone()).collect();
    let current = rename_ids(&written, renamed);
    if !renamed.is_empty() {
        if let Some(b) = state.get(&id).cloned() {
            let b = jspf_sync_core::playlist_sync::Baseline {
                playlist: rename_ids(&b.playlist, renamed),
                source: rename_ids(&b.source, renamed),
            };
            state.set(&id, b);
        }
    }
    let p = plan(mode, &current, ids, state.get(&id));
    let in_current: HashSet<&String> = current.iter().collect();
    let in_new: HashSet<&String> = p.playlist.iter().collect();
    let mut summary = WriteSummary {
        playlist_name: name,
        mode,
        added: p
            .playlist
            .iter()
            .filter(|s| !in_current.contains(s))
            .count(),
        removed: current.iter().filter(|s| !in_new.contains(s)).count(),
        ..WriteSummary::default()
    };
    if p.playlist != written {
        nav.replace_playlist(&id, &p.playlist).await?;
        logi!(
            "Updated playlist '{}' (mode {}): {} added, {} removed, {} tracks now",
            summary.playlist_name,
            mode.as_str(),
            summary.added,
            summary.removed,
            p.playlist.len()
        );
        for s in p.playlist.iter().filter(|s| !in_current.contains(s)) {
            logi!("  + {}", labels.get(s).map_or(s.as_str(), String::as_str));
        }
        for e in entries.iter().filter(|e| !in_new.contains(&e.id)) {
            logi!("  - {}", e.label);
        }
    } else {
        logi!(
            "Playlist '{}' already up to date ({} tracks)",
            summary.playlist_name,
            current.len()
        );
    }
    let skipped = ids.iter().filter(|s| !in_new.contains(s)).count();
    if skipped > 0 {
        logi!(
            "  {skipped} library track(s) from the source were not added because of mode {}",
            mode.as_str()
        );
    }

    let (mut added_ok, mut removed_ok) = (Vec::new(), Vec::new());
    if mode == SyncMode::TwoWay {
        let mbid = playlist.identifier.as_deref().and_then(lb::playlist_mbid);
        let (Some(mbid), Some(token)) = (mbid, cfg.listenbrainz_token.as_deref()) else {
            bail!("two-way sync needs a ListenBrainz playlist in the JSPF and LISTENBRAINZ_TOKEN");
        };
        let lbc = ListenBrainz::new(&opts.lb_base, token);
        let nav_mbids: HashMap<&str, &str> = entries
            .iter()
            .filter_map(|e| Some((e.id.as_str(), e.mbid.as_deref()?)))
            .collect();
        push_add(
            &lbc,
            &mbid,
            &p.push_add,
            &nav_mbids,
            &mut added_ok,
            &mut summary,
        )
        .await;
        push_remove(
            &lbc,
            &mbid,
            &p.push_remove,
            results,
            &mut removed_ok,
            &mut summary,
        )
        .await;
    }

    state.set(&id, next_baseline(&p.playlist, ids, &added_ok, &removed_ok));
    state.save(&opts.state_path)?;
    Ok((id, summary))
}

/// Add songs that were added in Navidrome to the ListenBrainz playlist.
/// Songs without a MusicBrainz id are skipped and noted. A failed request is
/// noted too, and leaves `added_ok` empty so the baseline stays honest.
async fn push_add(
    lbc: &ListenBrainz,
    mbid: &str,
    songs: &[String],
    nav_mbids: &HashMap<&str, &str>,
    added_ok: &mut Vec<String>,
    summary: &mut WriteSummary,
) {
    let (with, without): (Vec<&String>, Vec<&String>) = songs
        .iter()
        .partition(|s| nav_mbids.contains_key(s.as_str()));
    if !without.is_empty() {
        summary.notes.push(format!(
            "{} added song(s) have no MusicBrainz id, so they weren't sent to ListenBrainz",
            without.len()
        ));
    }
    if with.is_empty() {
        return;
    }
    let mut recordings: Vec<String> = Vec::new();
    for s in &with {
        let m = nav_mbids[s.as_str()].to_string();
        if !recordings.contains(&m) {
            recordings.push(m);
        }
    }
    match lbc.add_recordings(mbid, &recordings).await {
        Ok(()) => {
            summary.pushed_added = recordings.len();
            added_ok.extend(with.into_iter().cloned());
        }
        Err(e) => summary
            .notes
            .push(format!("couldn't add songs to ListenBrainz: {e:#}")),
    }
}

/// Remove songs that were removed in Navidrome from the ListenBrainz playlist,
/// finding their recording ids through the source tracks.
async fn push_remove(
    lbc: &ListenBrainz,
    mbid: &str,
    songs: &[String],
    results: &[TrackResult],
    removed_ok: &mut Vec<String>,
    summary: &mut WriteSummary,
) {
    let mut wanted: Vec<(String, String)> = Vec::new();
    let mut skipped = 0;
    for song in songs {
        let track_mbid = results
            .iter()
            .find(|r| r.song_id.as_ref() == Some(song))
            .and_then(|r| r.track.mbid.clone());
        match track_mbid {
            Some(m) => wanted.push((song.clone(), m)),
            None => skipped += 1,
        }
    }
    if skipped > 0 {
        summary.notes.push(format!("{skipped} removed song(s) have no MusicBrainz id in the JSPF, so they weren't removed from ListenBrainz"));
    }
    if wanted.is_empty() {
        return;
    }
    let recordings: Vec<String> = wanted.iter().map(|(_, m)| m.clone()).collect();
    match lbc.remove_recordings(mbid, &recordings).await {
        Ok(out) => {
            if let Some(e) = out.error {
                summary
                    .notes
                    .push(format!("some ListenBrainz deletions failed: {e}"));
            }
            let done: Vec<&(String, String)> = wanted
                .iter()
                .filter(|(_, m)| out.gone.contains(&m.to_lowercase()))
                .collect();
            summary.pushed_removed = done.len();
            removed_ok.extend(done.into_iter().map(|(s, _)| s.clone()));
        }
        Err(e) => summary
            .notes
            .push(format!("couldn't remove songs from ListenBrainz: {e:#}")),
    }
}

/// Song id to "Artist - Title" of the source track it matched, for logging.
fn song_labels(results: &[TrackResult]) -> HashMap<String, String> {
    results
        .iter()
        .filter_map(|r| {
            Some((
                r.song_id.clone()?,
                format!("{} - {}", r.track.artist, r.track.title),
            ))
        })
        .collect()
}

/// Log the closest Navidrome songs for a track the matcher rejected, so a
/// tag or search mismatch is visible. Search errors are logged, not returned.
async fn log_near_misses(nav: &Navidrome, t: &WantedTrack) {
    near_misses(nav, t).await;
}

/// Search Navidrome by title alone, log the top few songs with their scores,
/// and return everything the search gave (empty when it failed).
async fn near_misses(nav: &Navidrome, t: &WantedTrack) -> Vec<Song> {
    let query = matcher::normalize_title(&t.title);
    match nav.search_songs(&query).await {
        Ok(songs) if songs.is_empty() => {
            logi!("    Navidrome search '{query}' returned nothing; the file may be outside Navidrome's music folder or not scanned yet");
            songs
        }
        Ok(songs) => {
            for s in songs.iter().take(3) {
                logi!(
                    "    candidate: {} - {} ({}s, mbid {}) scored {} (needs {})",
                    s.artist.as_deref().unwrap_or("?"),
                    s.title,
                    s.duration.map_or("?".into(), |d| d.to_string()),
                    s.music_brainz_id
                        .as_deref()
                        .filter(|m| !m.is_empty())
                        .unwrap_or("none"),
                    matcher::score(t, s),
                    matcher::MATCH_THRESHOLD
                );
            }
            songs
        }
        Err(e) => {
            logw!("    Navidrome search '{query}' failed: {e:#}");
            Vec::new()
        }
    }
}

/// The song the user confirmed for this track, if it's still in Navidrome.
/// A confirmed song that's gone is forgotten.
/// A dry run doesn't forget anything.
async fn confirmed_song(
    nav: &Navidrome,
    answers: &Decisions,
    path: &Path,
    key: &str,
    dry_run: bool,
) -> Result<Option<Song>> {
    let Some(id) = answers.get(key).and_then(|e| e.same.clone()) else {
        return Ok(None);
    };
    match nav.get_song(&id).await? {
        Some(s) => Ok(Some(s)),
        None => {
            logw!("  the song you confirmed (id {id}) is no longer in Navidrome; forgetting it");
            if !dry_run {
                Decisions::update(path, |d| d.forget_same(key))?;
            }
            Ok(None)
        }
    }
}

/// What [`ask_about`] needs besides the track.
struct AskCtx<'a> {
    opts: &'a Options,
    path: &'a Path,
    /// The Navidrome songs the candidates came from.
    near: &'a [Song],
}

/// Settle a track that has possible matches: ask in the terminal, or save
/// the question and hold the track. `None` means download it as usual.
fn ask_about(
    ctx: &AskCtx<'_>,
    t: &WantedTrack,
    key: &str,
    candidates: &[Candidate],
    skipped: &mut HashSet<String>,
) -> Result<Option<TrackResult>> {
    let label = format!("{} - {}", t.artist, t.title);
    let held = |why: String| {
        Some(TrackResult {
            track: t.clone(),
            status: Status::Unsure(why),
            song_id: None,
            beets: None,
        })
    };
    let first = candidates[0].label();
    if ctx.opts.dry_run {
        logi!("    possible match: {first}");
        return Ok(held(first));
    }
    if skipped.contains(key) {
        return Ok(held(format!("{first}; skipped, asked again next sync")));
    }
    if !ctx.opts.interactive {
        logi!("    possible match: {first}; holding it until you answer on the playlist page");
        Decisions::update(ctx.path, |d| {
            d.ask(key, label, candidates.to_vec(), now_secs())
        })?;
        return Ok(held(format!("{first}; answer on the playlist page")));
    }
    let answer = prompt::ask_same_song(
        &mut std::io::stdin().lock(),
        &mut std::io::stdout(),
        &label,
        candidates,
    )?;
    match answer {
        SameSongAnswer::Same(id) => {
            Decisions::update(ctx.path, |d| d.answer_same(key, &id))?;
            let song = ctx
                .near
                .iter()
                .find(|s| s.id == id)
                .expect("candidates come from near");
            logi!(
                "  you confirmed: {} - {} is song {}",
                t.artist,
                t.title,
                song.id
            );
            Ok(Some(found(t, song, Status::Found)))
        }
        SameSongAnswer::Download => {
            let ids: Vec<String> = candidates.iter().map(|c| c.id.clone()).collect();
            Decisions::update(ctx.path, |d| d.answer_download(key, &ids))?;
            Ok(None)
        }
        SameSongAnswer::Skip => {
            skipped.insert(key.to_string());
            Ok(held(format!("{first}; skipped, asked again next sync")))
        }
    }
}

fn found(t: &WantedTrack, s: &Song, status: Status) -> TrackResult {
    TrackResult {
        track: t.clone(),
        status,
        song_id: Some(s.id.clone()),
        beets: None,
    }
}

/// Current time in Unix seconds.
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Reason stored with review items beets couldn't match.
const NO_MATCH: &str = "no close beets match";

/// One unit of download work, by index into the sync results.
#[derive(Debug, Clone, PartialEq)]
pub enum Job {
    /// Fetch one file and import it as a singleton.
    Track(usize),
    /// Fetch the album folder of the first track and import it as an album.
    Album {
        tracks: Vec<usize>,
        /// Release MBID to pin beets to, when every track agrees on one.
        mbid: Option<String>,
        /// Why no MBID is pinned although tracks had some, for the log.
        note: Option<String>,
    },
}

impl Job {
    /// The result indices this job covers.
    pub fn tracks(&self) -> &[usize] {
        match self {
            Job::Track(i) => std::slice::from_ref(i),
            Job::Album { tracks, .. } => tracks,
        }
    }
}

/// Lowercased, trimmed (artist, album) with look-alikes folded ("alt‐J" and
/// "alt-J" are one album), used to group tracks into albums.
pub(crate) fn album_key(t: &WantedTrack) -> Option<(String, String)> {
    let fold = |s: &str| crate::matcher::fold_lookalikes(s.trim()).to_lowercase();
    let album = t
        .album
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty())?;
    Some((fold(&t.artist), fold(album)))
}

/// Split missing tracks into jobs. Singleton mode gives one job per track.
/// Album mode groups tracks by (artist, album), in playlist order; tracks
/// without an album stay singletons. An album job pins the MBID its tracks
/// share (taken as the release id); when they disagree, none is used.
pub fn plan_jobs(tracks: &[(usize, &WantedTrack)], album_mode: bool) -> Vec<Job> {
    if !album_mode {
        return tracks.iter().map(|(i, _)| Job::Track(*i)).collect();
    }
    let mut jobs: Vec<Job> = Vec::new();
    let mut groups: HashMap<(String, String), usize> = HashMap::new();
    let mut mbids: Vec<Vec<String>> = Vec::new();
    for (i, t) in tracks {
        let Some(key) = album_key(t) else {
            jobs.push(Job::Track(*i));
            mbids.push(Vec::new());
            continue;
        };
        let n = *groups.entry(key).or_insert_with(|| {
            jobs.push(Job::Album {
                tracks: Vec::new(),
                mbid: None,
                note: None,
            });
            mbids.push(Vec::new());
            jobs.len() - 1
        });
        if let Job::Album { tracks, .. } = &mut jobs[n] {
            tracks.push(*i);
        }
        if let Some(m) = t.mbid.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
            if !mbids[n].iter().any(|x| x.eq_ignore_ascii_case(m)) {
                mbids[n].push(m.to_string());
            }
        }
    }
    for (job, ids) in jobs.iter_mut().zip(mbids) {
        if let Job::Album { mbid, note, tracks } = job {
            match ids.len() {
                0 => {}
                1 => *mbid = ids.into_iter().next(),
                n => *note = Some(format!("{} tracks carry {n} different MusicBrainz ids, so beets matches the album without one", tracks.len())),
            }
        }
    }
    jobs
}

/// Whether a review item already holds `t` (the same track, or for an album
/// item, the same artist and album).
fn in_review(item: &ReviewItem, t: &WantedTrack) -> bool {
    pending::track_key(&item.wanted) == pending::track_key(t)
        || (item.mode == ImportMode::Album
            && album_key(&item.wanted).is_some()
            && album_key(&item.wanted) == album_key(t))
}

/// Extra time after the overall deadline for fetches to cancel their transfers.
const CANCEL_GRACE: Duration = Duration::from_secs(30);

/// What a job needs to run.
struct JobCtx<'a> {
    slskd: &'a Slskd,
    beets: &'a Beets,
    fetch: &'a FetchOpts,
    review_dir: &'a Path,
    /// Playlist name recorded on anything parked in the review folder.
    playlist: Option<&'a str>,
    /// Result indices the user asked to download although beets has them;
    /// their import replaces beets' copy.
    replace: &'a HashSet<usize>,
}

/// Fetch one job's files through slskd and import them with beets. The
/// returned status applies to every track in the job.
async fn run_job(ctx: &JobCtx<'_>, job: &Job, first: &WantedTrack) -> Status {
    let label = match job {
        Job::Track(_) => format!("{} - {}", first.artist, first.title),
        Job::Album { .. } => format!(
            "{} - {} (album)",
            first.artist,
            first.album.as_deref().unwrap_or_default()
        ),
    };
    // An album job's id is its release; only a single track's is a recording.
    let entry = match job {
        Job::Track(_) => active::start(&label, None, std::slice::from_ref(first)),
        Job::Album { mbid, .. } => active::start_about(
            &label,
            mbid.as_deref(),
            &[],
            active::About {
                album: active::album_of(first),
                item: None,
            },
        ),
    };
    let status = fetch_and_import(ctx, job, first, &label, &entry).await;
    match &status {
        Status::Downloaded => entry.finish(Outcome::Imported, None),
        Status::InBeets => entry.finish(Outcome::Duplicate, None),
        Status::NeedsManual(why) => entry.finish(Outcome::Review, Some(why)),
        Status::Missing(why) | Status::Failed(why) => entry.finish(Outcome::Failed, Some(why)),
        _ => {}
    }
    status
}

/// The work of [`run_job`], reporting to `entry`.
async fn fetch_and_import(
    ctx: &JobCtx<'_>,
    job: &Job,
    first: &WantedTrack,
    label: &str,
    entry: &Arc<Entry>,
) -> Status {
    let fetch = ctx.fetch.tracked(entry);
    let (mode, mbid, fetched) = match job {
        Job::Track(_) => (
            ImportMode::Singleton,
            first.mbid.clone(),
            download::fetch_track(ctx.slskd, first, &fetch).await,
        ),
        Job::Album { mbid, .. } => (
            ImportMode::Album,
            mbid.clone(),
            download::fetch_album(ctx.slskd, first, &fetch).await,
        ),
    };
    let paths = match fetched {
        FetchResult::Downloaded {
            local_paths,
            username,
            ..
        } => {
            logi!(
                "  [{label}] downloaded {} file(s) from {username}",
                local_paths.len()
            );
            local_paths
        }
        FetchResult::NoResults => {
            logw!("  [{label}] not found on Soulseek");
            return Status::Missing(active::NOT_FOUND.into());
        }
        FetchResult::Failed(why) => {
            logw!("  [{label}] download failed: {why}");
            return Status::Failed(why);
        }
    };
    entry.importing();
    let replace = job.tracks().iter().any(|i| ctx.replace.contains(i));
    // beets' library database doesn't like concurrent writers.
    let imported = {
        let _one_at_a_time = IMPORT_LOCK.lock().await;
        if replace {
            ctx.beets
                .import_replacing(&paths, mode, mbid.as_deref())
                .await
        } else {
            ctx.beets.import(&paths, mode, mbid.as_deref()).await
        }
    };
    let list = || {
        paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    match imported {
        Ok(ImportResult::Imported) => {
            logi!("  [{label}] imported by beets");
            Status::Downloaded
        }
        Ok(ImportResult::Duplicate) => {
            match download::remove_download(&paths, &ctx.fetch.downloads_dir) {
                Ok(()) => logi!("  [{label}] beets says it's already in the library; deleted the duplicate download"),
                Err(e) => logw!("  [{label}] beets says it's already in the library; could not delete {}: {e:#}", list()),
            }
            Status::InBeets
        }
        Ok(ImportResult::NoMatch) => match beets::move_to_review(
            ctx.review_dir,
            first,
            mode,
            mbid.as_deref(),
            &paths,
            NO_MATCH,
            beets::ReviewFor {
                playlist: ctx.playlist,
                album: None,
            },
        ) {
            Ok(item) => {
                logi!(
                    "  [{label}] no close beets match; moved to the review folder (id {})",
                    item.id
                );
                Status::NeedsManual(format!(
                    "{NO_MATCH}; waiting in the review folder (id {})",
                    item.id
                ))
            }
            Err(e) => Status::Failed(format!(
                "{NO_MATCH}, and moving {} to the review folder failed: {e:#}",
                list()
            )),
        },
        Ok(ImportResult::Failed(msg)) => {
            logw!("  [{label}] beets import failed, files left in place: {msg}");
            Status::Failed(format!("beets import failed: {msg}"))
        }
        Err(e) => {
            logw!("  [{label}] beets import failed, files left in place: {e:#}");
            Status::Failed(format!("{e:#}"))
        }
    }
}

/// Connect to slskd and set up fetching: the downloads folder (asked of
/// slskd when not configured) and the overall deadline.
pub async fn connect_slskd(dl: &DownloadConfig, timeout: Duration) -> Result<(Slskd, FetchOpts)> {
    let slskd = Slskd::new(&dl.slskd_url, &dl.slskd_api_key)?;
    slskd.check().await.context("checking slskd")?;
    let downloads_dir = match &dl.downloads_dir {
        Some(d) => d.clone(),
        None => {
            let d = crate::slskd::default_downloads_dir(&slskd).await?;
            logi!("  SLSKD_DOWNLOADS_DIR isn't set; using {}", d.display());
            d
        }
    };
    // Fetches stop and cancel their own slskd transfers at the overall
    // deadline; dropping them mid-flight would skip that cleanup.
    let fetch = FetchOpts {
        prefs: dl.prefs.clone(),
        deadline: Some(std::time::Instant::now() + timeout),
        ..FetchOpts::new(downloads_dir)
    };
    Ok((slskd, fetch))
}

/// Run `jobs` at most `max_parallel` at a time until done or the fetch
/// deadline passes. Returns each job's status, `TimedOut` for unfinished ones.
async fn run_jobs(
    ctx: &JobCtx<'_>,
    max_parallel: usize,
    jobs: &[Job],
    tracks: &[WantedTrack],
) -> Vec<Status> {
    let mut queue = jobs.iter().enumerate();
    let mut running = FuturesUnordered::new();
    let mut done: Vec<Option<Status>> = vec![None; jobs.len()];
    // Backstop only: fetches end themselves at the fetch deadline, so this
    // leaves them time to cancel their transfers (and imports to finish).
    let fetch_deadline = ctx
        .fetch
        .deadline
        .unwrap_or_else(|| std::time::Instant::now() + Duration::from_secs(24 * 3600));
    let deadline = tokio::time::Instant::from_std(fetch_deadline) + CANCEL_GRACE;
    loop {
        while running.len() < max_parallel.max(1) {
            let Some((n, job)) = queue.next() else { break };
            running.push(run_numbered(ctx, n, job, &tracks[job.tracks()[0]]));
        }
        if running.is_empty() {
            break;
        }
        tokio::select! {
            Some((n, status)) = running.next() => done[n] = Some(status),
            _ = tokio::time::sleep_until(deadline) => {
                logw!("download timeout reached; unfinished tracks are left for the next sync");
                break;
            }
        }
    }
    drop(running);
    done.into_iter()
        .map(|s| s.unwrap_or(Status::TimedOut))
        .collect()
}

/// [`run_job`] tagged with the job's number, so results can be matched up.
async fn run_numbered(
    ctx: &JobCtx<'_>,
    n: usize,
    job: &Job,
    first: &WantedTrack,
) -> (usize, Status) {
    (n, run_job(ctx, job, first).await)
}

/// Split `todo` into the first index of each track and (repeat, first)
/// pairs for tracks the playlist lists more than once.
pub fn dedupe(todo: &[usize], results: &[TrackResult]) -> (Vec<usize>, Vec<(usize, usize)>) {
    let mut first_of: HashMap<String, usize> = HashMap::new();
    let mut keep = Vec::new();
    let mut repeats = Vec::new();
    for &i in todo {
        match first_of.get(&pending::track_key(&results[i].track)) {
            Some(&f) => repeats.push((i, f)),
            None => {
                first_of.insert(pending::track_key(&results[i].track), i);
                keep.push(i);
            }
        }
    }
    (keep, repeats)
}

/// Give each repeated track its first copy's outcome.
fn copy_repeats(
    results: &mut [TrackResult],
    aliases: &mut HashMap<usize, WantedTrack>,
    repeats: &[(usize, usize)],
) {
    for &(i, f) in repeats {
        results[i].status = results[f].status.clone();
        results[i].song_id = results[f].song_id.clone();
        if let Some(a) = aliases.get(&f).cloned() {
            aliases.insert(i, a);
        }
    }
}

/// beets' copy of a track Navidrome can't match, looked up by the
/// playlist's names and then by beets' own tags. `None` without a download
/// config or when beets doesn't find it; a failed lookup logs a warning.
async fn beets_copy(
    cfg: &Config,
    t: &WantedTrack,
    alias: Option<&WantedTrack>,
) -> Option<beets::LibraryItem> {
    let beets = cfg.download.as_ref()?.beets.beets();
    for want in std::iter::once(t).chain(alias) {
        match beets.lookup(want).await {
            Ok(Some(item)) => return Some(item),
            Ok(None) => {}
            Err(e) => {
                logw!("  beets lookup failed for {}: {e:#}", t.title);
                return None;
            }
        }
    }
    None
}

/// Look `want` up in beets, dropping a stale entry first: when beets'
/// database points at a file that's gone, `beet update` removes it and the
/// lookup runs again. Returns the live item, if any, and whether a stale
/// entry was dropped.
async fn live_lookup(
    beets: &Beets,
    want: &WantedTrack,
) -> Result<(Option<beets::LibraryItem>, bool)> {
    let Some(item) = beets.lookup(want).await? else {
        return Ok((None, false));
    };
    let Some(id) = item.id.filter(|_| item.file_missing()) else {
        return Ok((Some(item), false));
    };
    logi!(
        "  beets' database lists {} - {} at {}, but the file is gone; updating beets",
        item.artist,
        item.title,
        item.path.as_deref().unwrap_or(Path::new("?")).display()
    );
    beets.update_item(id).await?;
    let again = beets.lookup(want).await?.filter(|i| !i.file_missing());
    Ok((again, true))
}

/// Check the beets library for each track before downloading it. A hit is
/// looked up in Navidrome by beets' tags: found means `Found`, otherwise
/// `InBeets` (and an alias for after the rescan). A stale beets entry (its
/// file is gone) is dropped first, so the track counts as not in beets.
/// Returns the tracks still to download; tracks retried with
/// [`RetryMode::Locate`] are never returned and stay missing. A failed
/// lookup only logs a warning; that track downloads.
async fn check_beets(
    beets: &Beets,
    nav: &Navidrome,
    opts: &Options,
    results: &mut [TrackResult],
    todo: Vec<usize>,
    aliases: &mut HashMap<usize, WantedTrack>,
) -> Result<Vec<usize>> {
    let mut still = Vec::new();
    for i in todo {
        let t = results[i].track.clone();
        let locate = opts.retry_mode(i) == RetryMode::Locate;
        match live_lookup(beets, &t).await {
            Ok((Some(item), _)) => {
                let alias = item.as_wanted();
                if let Some(s) = nav.find(&alias).await? {
                    logi!(
                        "  already in beets as {} - {}; found in Navidrome (song {})",
                        item.artist,
                        item.title,
                        s.id
                    );
                    results[i] = found(&t, &s, Status::Found);
                } else {
                    logi!("  already in beets as {} - {}; not downloading, rescanning Navidrome instead", item.artist, item.title);
                    results[i].status = Status::InBeets;
                    aliases.insert(i, alias);
                }
            }
            Ok((None, pruned)) => {
                let why = if pruned {
                    "beets' database listed it, but its file was gone, so the entry was removed"
                } else {
                    "not in beets' library or Navidrome"
                };
                if locate {
                    logi!(
                        "  not in beets: {} - {}; not downloading (Download fetches it)",
                        t.artist,
                        t.title
                    );
                    results[i].status = Status::Missing(why.into());
                } else {
                    still.push(i);
                }
            }
            Err(e) if locate => {
                logw!(
                    "  beets lookup failed for {} - {}: {e:#}",
                    t.artist,
                    t.title
                );
                results[i].status = Status::Failed(format!("beets lookup failed: {e:#}"));
            }
            Err(e) => {
                logw!(
                    "  beets lookup failed for {} - {}, downloading it: {e:#}",
                    t.artist,
                    t.title
                );
                still.push(i);
            }
        }
    }
    Ok(still)
}

/// Album mode for tracks already in the library: when beets has a track only
/// as a singleton, fetch its whole album, import it as an album, then delete
/// the singleton so the album copy replaces it. Tracks beets doesn't know
/// (added outside jspf-sync) and albums parked in the review folder are left
/// alone. Returns the result indices whose singleton was replaced; their
/// album copy (as beets tags it) goes into `aliases` for the rescan.
async fn complete_albums(
    cfg: &Config,
    opts: &Options,
    results: &[TrackResult],
    aliases: &mut HashMap<usize, WantedTrack>,
    playlist: Option<&str>,
) -> Result<Vec<usize>> {
    let Some(dl) = cfg.download.as_ref() else {
        return Ok(Vec::new());
    };
    let review = beets::list_review(&dl.beets.review_dir).unwrap_or_else(|e| {
        logw!("could not read the review folder: {e:#}");
        Vec::new()
    });
    let candidates = album_candidates(results, &review);
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    beets::ensure_config(&dl.beets.config)?;
    let beets = dl.beets.beets();
    let mut singles: HashMap<usize, u64> = HashMap::new();
    for i in candidates {
        let t = &results[i].track;
        let checked = async {
            let Some(item) = beets.singleton(t).await? else {
                return Ok(None);
            };
            if beets.album_copy(t).await?.is_some() {
                return Ok(None);
            }
            anyhow::Ok(item.id)
        };
        match checked.await {
            Ok(Some(id)) => {
                singles.insert(i, id);
            }
            Ok(None) => {}
            Err(e) => logw!(
                "  beets lookup failed for {} - {}: {e:#}",
                t.artist,
                t.title
            ),
        }
    }
    if singles.is_empty() {
        return Ok(Vec::new());
    }
    let mut todo: Vec<usize> = singles.keys().copied().collect();
    todo.sort_unstable();
    let tracks: Vec<WantedTrack> = results.iter().map(|r| r.track.clone()).collect();
    let wanted: Vec<(usize, &WantedTrack)> = todo.iter().map(|&i| (i, &tracks[i])).collect();
    let jobs = plan_jobs(&wanted, true);
    logi!(
        "Album mode: {} track(s) in the library are singletons; fetching {} album(s) to replace them",
        todo.len(),
        jobs.len()
    );
    let (slskd, fetch) = connect_slskd(dl, opts.download_timeout).await?;
    let ctx = JobCtx {
        slskd: &slskd,
        beets: &beets,
        fetch: &fetch,
        review_dir: &dl.beets.review_dir,
        playlist,
        replace: &HashSet::new(),
    };
    let done = run_jobs(&ctx, dl.max_parallel, &jobs, &tracks).await;
    let mut upgraded = Vec::new();
    for (job, status) in jobs.iter().zip(done) {
        if status != Status::Downloaded {
            continue;
        }
        for &i in job.tracks() {
            let t = &tracks[i];
            match beets.album_copy(t).await {
                Ok(Some(copy)) => {
                    let id = singles[&i];
                    match beets.remove_item(id).await {
                        Ok(()) => {
                            logi!(
                                "  removed the singleton copy of {} - {} (beets id {id})",
                                t.artist,
                                t.title
                            );
                            aliases.insert(i, copy.as_wanted());
                            upgraded.push(i);
                        }
                        Err(e) => logw!(
                            "  could not remove the singleton copy of {} - {}: {e:#}",
                            t.artist,
                            t.title
                        ),
                    }
                }
                Ok(None) => logw!(
                    "  the imported album doesn't list {} - {}; keeping the singleton",
                    t.artist,
                    t.title
                ),
                Err(e) => logw!(
                    "  beets lookup failed for {} - {}: {e:#}",
                    t.artist,
                    t.title
                ),
            }
        }
    }
    Ok(upgraded)
}

/// Found tracks album mode may complete: ones with an album, listed once,
/// and not already waiting in the review folder.
pub fn album_candidates(results: &[TrackResult], review: &[ReviewItem]) -> Vec<usize> {
    let mut seen = HashSet::new();
    (0..results.len())
        .filter(|&i| {
            let t = &results[i].track;
            results[i].song_id.is_some()
                && album_key(t).is_some()
                && !review.iter().any(|r| in_review(r, t))
                && seen.insert(pending::track_key(t))
        })
        .collect()
}

/// Fetch every missing track through slskd and import it with beets, a few
/// at a time. Tracks the beets library already has, tracks parked in the
/// review folder, and tracks another sync is fetching right now (see
/// [`pending`]) are skipped. A track the playlist repeats is fetched once.
async fn download_missing(
    cfg: &Config,
    opts: &Options,
    nav: &Navidrome,
    results: &mut [TrackResult],
    missing: &[usize],
    aliases: &mut HashMap<usize, WantedTrack>,
    playlist: Option<&str>,
) -> Result<()> {
    let dl = cfg.download.as_ref().context(
        "slskd and beets aren't configured (SLSKD_URL, SLSKD_API_KEY, SLSKD_DOWNLOADS_DIR)",
    )?;
    let pending_path = pending::path_for(&opts.state_path);
    let open = Pending::load(&pending_path)?;
    let started = now_secs();
    let review = beets::list_review(&dl.beets.review_dir).unwrap_or_else(|e| {
        logw!("could not read the review folder: {e:#}");
        Vec::new()
    });

    let mut todo = Vec::new();
    for &i in missing {
        let t = &results[i].track;
        if let Some(item) = review.iter().find(|r| in_review(r, t)) {
            logi!(
                "  waiting in the review folder: {} - {}  (id {})",
                t.artist,
                t.title,
                item.id
            );
            results[i].status =
                Status::NeedsManual(format!("waiting in the review folder (id {})", item.id));
            continue;
        }
        if let Some(r) = open
            .active(&pending::track_key(t), started)
            .filter(|_| opts.only.is_none())
        {
            let mins = started.saturating_sub(r.requested_at) / 60;
            logi!(
                "  another sync started fetching this {mins} min ago: {} - {}",
                t.artist,
                t.title
            );
            results[i].status = Status::Missing(format!(
                "another sync is fetching it (started {mins} min ago)"
            ));
            continue;
        }
        todo.push(i);
    }
    let (todo, repeats) = dedupe(&todo, results);
    if !repeats.is_empty() {
        logi!(
            "  {} track(s) appear more than once in the playlist; fetching each once",
            repeats.len()
        );
    }
    if todo.is_empty() {
        copy_repeats(results, aliases, &repeats);
        return Ok(());
    }

    beets::ensure_config(&dl.beets.config)?;
    let beets = dl.beets.beets();
    // Tracks the user asked to download skip the beets check: beets has
    // them, and their import replaces its copy.
    let (forced, check): (Vec<usize>, Vec<usize>) = todo
        .into_iter()
        .partition(|&i| opts.retry_mode(i) == RetryMode::Download);
    let mut todo = check_beets(&beets, nav, opts, results, check, aliases).await?;
    todo.extend(forced.iter().copied());
    todo.sort_unstable();
    let replace: HashSet<usize> = forced.into_iter().collect();
    if todo.is_empty() {
        copy_repeats(results, aliases, &repeats);
        return Ok(());
    }

    let (slskd, fetch) = connect_slskd(dl, opts.download_timeout).await?;

    let run_id = format!("{}-{started}", std::process::id());
    let keys: Vec<(String, String)> = todo
        .iter()
        .map(|&i| {
            (
                pending::track_key(&results[i].track),
                format!("{} - {}", results[i].track.artist, results[i].track.title),
            )
        })
        .collect();
    // Saved before fetching, so a sync started meanwhile doesn't fetch these too.
    let saved = Pending::update(&pending_path, |p| {
        for (key, label) in &keys {
            p.insert(
                key.clone(),
                Request {
                    run_id: run_id.clone(),
                    requested_at: started,
                    label: label.clone(),
                },
            );
        }
    });
    if let Err(e) = saved {
        logw!("could not save the open requests: {e:#}");
    }

    let tracks: Vec<WantedTrack> = results.iter().map(|r| r.track.clone()).collect();
    let wanted: Vec<(usize, &WantedTrack)> = todo.iter().map(|&i| (i, &tracks[i])).collect();
    let jobs = plan_jobs(&wanted, opts.album);
    for job in &jobs {
        if let Job::Album {
            note: Some(note),
            tracks: idx,
            ..
        } = job
        {
            let t = &tracks[idx[0]];
            logi!(
                "  {} - {}: {note}",
                t.artist,
                t.album.as_deref().unwrap_or_default()
            );
        }
    }
    logi!(
        "Fetching {} track(s) through slskd as {} job(s), {} at a time",
        todo.len(),
        jobs.len(),
        dl.max_parallel
    );

    let ctx = JobCtx {
        slskd: &slskd,
        beets: &beets,
        fetch: &fetch,
        review_dir: &dl.beets.review_dir,
        playlist,
        replace: &replace,
    };
    let done = run_jobs(&ctx, dl.max_parallel, &jobs, &tracks).await;
    for (job, status) in jobs.iter().zip(done) {
        for &i in job.tracks() {
            results[i].status = status.clone();
        }
    }
    // beets refused these as duplicates; its tags find them after the rescan.
    for &i in &todo {
        if results[i].status == Status::InBeets && !aliases.contains_key(&i) {
            match beets.lookup(&results[i].track).await {
                Ok(Some(item)) => {
                    aliases.insert(i, item.as_wanted());
                }
                Ok(None) => {}
                Err(e) => logw!(
                    "  beets lookup failed for {}: {e:#}",
                    results[i].track.title
                ),
            }
        }
    }
    copy_repeats(results, aliases, &repeats);
    if let Err(e) = Pending::update(&pending_path, |p| {
        keys.iter().for_each(|(k, _)| p.remove(k))
    }) {
        logw!("could not update the open requests: {e:#}");
    }
    Ok(())
}

/// Drop open requests for tracks that are now in the library.
fn forget_found_requests(opts: &Options, results: &[TrackResult]) {
    let path = pending::path_for(&opts.state_path);
    let found: Vec<String> = results
        .iter()
        .filter(|r| r.song_id.is_some())
        .map(|r| pending::track_key(&r.track))
        .collect();
    let has_any = match Pending::load(&path) {
        Ok(p) => found.iter().any(|k| p.get(k).is_some()),
        Err(e) => {
            logw!("{e:#}");
            false
        }
    };
    if has_any {
        if let Err(e) = Pending::update(&path, |p| found.iter().for_each(|k| p.remove(k))) {
            logw!("could not update the open requests: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(artist: &str, title: &str, album: Option<&str>, mbid: Option<&str>) -> WantedTrack {
        WantedTrack {
            title: title.into(),
            artist: artist.into(),
            album: album.map(str::to_string),
            duration_secs: None,
            mbid: mbid.map(str::to_string),
        }
    }

    #[test]
    fn album_candidates_are_found_tracks_with_an_album_not_in_review() {
        let r = |t: WantedTrack, id: Option<&str>| TrackResult {
            track: t,
            status: Status::Found,
            song_id: id.map(str::to_string),
            beets: None,
        };
        let results = [
            r(track("A", "One", Some("LP"), None), Some("s1")),
            r(track("A", "Two", None, None), Some("s2")),
            r(track("B", "Three", Some("EP"), None), None),
            r(track("A", "One", Some("LP"), None), Some("s1")),
            r(track("C", "Four", Some("Parked"), None), Some("s4")),
        ];
        let review = [ReviewItem {
            id: "x".into(),
            created_at: 0,
            wanted: track("C", "Other", Some("parked"), None),
            mode: ImportMode::Album,
            mbid: None,
            files: Vec::new(),
            reason: String::new(),
            playlist: None,
            album: None,
        }];
        assert_eq!(album_candidates(&results, &review), vec![0]);
    }

    #[test]
    fn renamed_ids_swap_only_the_replaced_songs() {
        let renamed = HashMap::from([("old".to_string(), "new".to_string())]);
        let ids = ["a".to_string(), "old".to_string(), "b".to_string()];
        assert_eq!(rename_ids(&ids, &renamed), ["a", "new", "b"]);
    }

    #[test]
    fn only_limits_which_missing_tracks_are_fetched() {
        let missing = [0, 2, 5];
        assert_eq!(to_fetch(&missing, None), vec![0, 2, 5]);
        assert_eq!(
            to_fetch(&missing, Some(&BTreeSet::from([3, 6, 9]))),
            vec![2, 5]
        );
        assert!(
            to_fetch(&missing, Some(&BTreeSet::from([2]))).is_empty(),
            "position 2 is in the library"
        );
    }

    #[test]
    fn album_mode_groups_by_artist_and_album() {
        let t = [
            track("Radiohead", "Airbag", Some("OK Computer"), Some("rel-1")),
            track("Bjork", "Joga", None, None),
            track(
                "radiohead ",
                "Karma Police",
                Some("ok computer"),
                Some("REL-1"),
            ),
            track("Radiohead", "Reckoner", Some("In Rainbows"), Some("a")),
            track("Radiohead", "Nude", Some("In Rainbows"), Some("b")),
            track("Other", "Airbag", Some("OK Computer"), None),
        ];
        let wanted: Vec<(usize, &WantedTrack)> =
            t.iter().enumerate().map(|(i, t)| (i + 10, t)).collect();

        let singles = plan_jobs(&wanted, false);
        assert_eq!(singles, (10..16).map(Job::Track).collect::<Vec<_>>());

        let jobs = plan_jobs(&wanted, true);
        assert_eq!(jobs.len(), 4, "{jobs:?}");
        assert_eq!(
            jobs[0],
            Job::Album {
                tracks: vec![10, 12],
                mbid: Some("rel-1".into()),
                note: None
            }
        );
        assert_eq!(jobs[1], Job::Track(11), "no album: singleton");
        match &jobs[2] {
            Job::Album {
                tracks,
                mbid: None,
                note: Some(note),
            } => {
                assert_eq!(tracks, &vec![13, 14]);
                assert!(note.contains("2 different"), "{note}");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            jobs[3],
            Job::Album {
                tracks: vec![15],
                mbid: None,
                note: None
            },
            "same album, other artist"
        );
    }

    #[test]
    fn album_mode_groups_lookalike_spellings_together() {
        let t = [
            track("alt-J", "Taro", Some("An Awesome Wave"), None),
            track(
                "alt\u{2010}J",
                "Breezeblocks",
                Some("An Awesome Wave"),
                None,
            ),
        ];
        let wanted: Vec<(usize, &WantedTrack)> = t.iter().enumerate().collect();
        let jobs = plan_jobs(&wanted, true);
        assert_eq!(jobs.len(), 1, "{jobs:?}");
        assert_eq!(jobs[0].tracks(), &[0, 1]);
    }

    #[test]
    fn repeated_tracks_are_fetched_once() {
        let r = |artist: &str, title: &str| TrackResult {
            track: track(artist, title, None, None),
            status: Status::Missing("x".into()),
            song_id: None,
            beets: None,
        };
        let mut results = vec![r("A", "One"), r("B", "Two"), r("a ", "one"), r("A", "One")];
        let (keep, repeats) = dedupe(&[0, 1, 2, 3], &results);
        assert_eq!(keep, vec![0, 1]);
        assert_eq!(repeats, vec![(2, 0), (3, 0)]);

        results[0].status = Status::InBeets;
        let mut aliases = HashMap::from([(0, track("A", "One (Remaster)", None, Some("m")))]);
        copy_repeats(&mut results, &mut aliases, &repeats);
        assert_eq!(results[2].status, Status::InBeets);
        assert_eq!(results[3].status, Status::InBeets);
        assert_eq!(aliases[&3].title, "One (Remaster)");
        assert_eq!(
            results[1].status,
            Status::Missing("x".into()),
            "other tracks are untouched"
        );
    }

    #[test]
    fn review_items_cover_their_track_or_album() {
        let item = |wanted: WantedTrack, mode| ReviewItem {
            id: "1".into(),
            created_at: 0,
            wanted,
            mode,
            mbid: None,
            files: vec![],
            reason: NO_MATCH.into(),
            playlist: None,
            album: None,
        };
        let single = item(track("A", "One", Some("Al"), None), ImportMode::Singleton);
        assert!(in_review(&single, &track("a", "one", None, None)));
        assert!(!in_review(&single, &track("A", "Two", Some("Al"), None)));
        let album = item(track("A", "One", Some("Al"), None), ImportMode::Album);
        assert!(in_review(&album, &track("A", "Two", Some("al"), None)));
        assert!(!in_review(&album, &track("A", "Two", None, None)));
    }
}
