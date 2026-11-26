//! One-off album jobs: paste a ListenBrainz or MusicBrainz link (or a bare
//! MusicBrainz id) to an album or a release, and jspf-sync downloads every
//! track of that release and imports it with beets pinned to it. A recording
//! means just that song of its album, or the whole album (see
//! [`RecordingScope`]). A job can also hold files the user picked from a
//! Soulseek search ([`create_picked`]).
//!
//! Jobs live in `.jspf-sync-album-jobs.json` only until the user marks them
//! complete; nothing is synced again on a schedule. Each write re-reads the
//! file, so a CLI run next to a running `serve` doesn't drop the other's jobs.
//!
//! Which edition of an album: a release link is used as is. For an album
//! (release group), a release beets already has from that group wins;
//! otherwise the `album_edition` setting picks the earliest official release
//! (`auto`) or leaves the job waiting for the user to choose (`ask`).

use crate::albumfill::{self, How, Pick, Target, TrackState};
use crate::beets::Beets;
use crate::config::DownloadConfig;
use crate::mbhttp;
use anyhow::{bail, Context, Result};
use jspf_sync_core::jspf::WantedTrack;
use jspf_sync_core::musicbrainz::{self as mb, Edition, Entity, Release};
use jspf_sync_core::slskd_api as api;
use rand::distributions::{Alphanumeric, DistString};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// Store file name, next to the other state files.
pub const FILE_NAME: &str = ".jspf-sync-album-jobs.json";

/// How a release group's edition is chosen when beets has none of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EditionMode {
    /// The earliest official release.
    #[default]
    Auto,
    /// Wait for the user to pick one.
    Ask,
}

impl EditionMode {
    /// Read the `album_edition` setting; anything but `ask` is auto.
    pub fn from_setting(s: Option<&str>) -> Self {
        match s.map(str::trim) {
            Some(s) if s.eq_ignore_ascii_case("ask") => EditionMode::Ask,
            _ => EditionMode::Auto,
        }
    }
}

/// What a recording stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingScope {
    /// Just that song, filed under its album.
    Song,
    /// The whole album it's on.
    Album,
}

/// Where a job stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// Waiting for the user to pick an edition.
    ChooseEdition,
    /// Release known, not run yet.
    Queued,
    Running,
    /// Ran; check the tracks, retry, or mark it complete.
    Idle,
}

/// One album job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    /// The link it was made from.
    pub source: String,
    pub created_at: u64,
    pub updated_at: u64,
    pub state: JobState,
    pub release_group_mbid: Option<String>,
    /// Editions to choose from, while `state` is `ChooseEdition`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub editions: Vec<Edition>,
    /// The recording of a single-song job; `release` then has just its track.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub song: Option<String>,
    /// Files to take instead of searching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pick: Option<Pick>,
    pub release: Option<Release>,
    /// One per `release.tracks` entry.
    #[serde(default)]
    pub tracks: Vec<TrackState>,
    /// Why the last run stopped early, if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Job {
    /// Short name for logs and lists.
    pub fn label(&self) -> String {
        match &self.release {
            Some(r) if self.song.is_some() && r.tracks.len() == 1 => {
                format!("{} - {}", r.tracks[0].artist, r.tracks[0].title)
            }
            Some(r) => format!("{} - {}", r.artist, r.title),
            None => self.source.clone(),
        }
    }

    /// Tracks in the library, out of all.
    pub fn progress(&self) -> (usize, usize) {
        let done = self
            .tracks
            .iter()
            .filter(|t| **t == TrackState::InLibrary)
            .count();
        (done, self.tracks.len())
    }

    /// The release as a fill target.
    fn target(&self) -> Option<Target> {
        let r = self.release.as_ref()?;
        Some(Target {
            release_mbid: r.mbid.clone(),
            albumartist: r.artist.clone(),
            album: r.title.clone(),
            tracks: r
                .tracks
                .iter()
                .map(|t| WantedTrack {
                    title: t.title.clone(),
                    artist: t.artist.clone(),
                    album: Some(r.title.clone()),
                    duration_secs: t.length_secs,
                    mbid: Some(t.recording_mbid.clone()),
                })
                .collect(),
        })
    }
}

/// The store file's contents.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Store {
    pub jobs: Vec<Job>,
}

/// Serializes this process's read-modify-write cycles on the store file.
static FILE_LOCK: Mutex<()> = Mutex::new(());

/// Read the store; a missing file has no jobs.
pub fn load(path: &Path) -> Result<Store> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Store::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Re-read the store, change it with `f`, and write it back.
fn update<T>(path: &Path, f: impl FnOnce(&mut Store) -> Result<T>) -> Result<T> {
    let _one = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut store = load(path)?;
    let out = f(&mut store)?;
    let json = serde_json::to_string_pretty(&store)?;
    std::fs::write(path, json).with_context(|| format!("writing {}", path.display()))?;
    Ok(out)
}

/// Change job `id` with `f` (bumping `updated_at`) and return its new copy.
fn update_job(path: &Path, id: &str, f: impl FnOnce(&mut Job)) -> Result<Job> {
    update(path, |s| {
        let job = s
            .jobs
            .iter_mut()
            .find(|j| j.id == id)
            .with_context(|| format!("no album job {id}"))?;
        f(job);
        job.updated_at = crate::runner::now();
        Ok(job.clone())
    })
}

/// One job by id.
pub fn get(path: &Path, id: &str) -> Result<Job> {
    load(path)?
        .jobs
        .into_iter()
        .find(|j| j.id == id)
        .with_context(|| format!("no album job {id}"))
}

/// Store path beside the sync state file.
pub fn path_for(state_path: &Path) -> PathBuf {
    state_path.with_file_name(FILE_NAME)
}

/// What [`create`] needs to look things up.
pub struct Lookup<'a> {
    pub http: &'a reqwest::Client,
    /// MusicBrainz API root; tests point it at a mock server.
    pub mb_base: &'a str,
    pub beets: &'a Beets,
}

/// What a link or id names.
pub struct Found {
    pub group: Option<String>,
    /// The recording, when it's about one song.
    pub song: Option<String>,
    /// Editions to choose from; empty when one release was named.
    pub editions: Vec<Edition>,
    /// The release named, asked for, or already in beets.
    pub release: Option<String>,
}

impl Found {
    /// The release to use unless the user chooses another.
    pub fn default_release(&self) -> Option<String> {
        self.release
            .clone()
            .or_else(|| mb::pick_edition(&self.editions).map(|e| e.mbid.clone()))
    }
}

/// Look up a link or id. `release` pins an edition, which must be one of the
/// choices. For a song only editions that have it count.
pub async fn find(
    lk: &Lookup<'_>,
    input: &str,
    scope: RecordingScope,
    release: Option<&str>,
) -> Result<Found> {
    let (group, song) = match mbhttp::resolve(lk.http, lk.mb_base, input).await? {
        Entity::Release(id) => {
            return Ok(Found {
                group: None,
                song: None,
                editions: Vec::new(),
                release: Some(id),
            })
        }
        Entity::ReleaseGroup(g) => (g, None),
        Entity::Recording(r) => {
            let g = mbhttp::recording_album(lk.http, lk.mb_base, &r).await?;
            (g, (scope == RecordingScope::Song).then_some(r))
        }
    };
    let have = match lk.beets.releases_in_group(&group).await {
        Ok(h) => h,
        Err(e) => {
            logw!("Checking beets for an edition of {group} failed: {e:#}");
            Vec::new()
        }
    };
    let editions = match &song {
        Some(r) => mbhttp::song_editions(lk.http, lk.mb_base, r, &group).await?,
        None => mbhttp::editions(lk.http, lk.mb_base, &group).await?,
    };
    let listed = |id: &str| editions.iter().any(|e| e.mbid.eq_ignore_ascii_case(id));
    let release = match release {
        Some(r) if !listed(r) => bail!("release {r} isn't an edition of this album"),
        Some(r) => Some(r.to_string()),
        None => {
            let h = have.into_iter().find(|h| song.is_none() || listed(h));
            if let Some(h) = &h {
                logi!("beets already has release {h} of this album; using it");
            }
            h
        }
    };
    Ok(Found {
        group: Some(group),
        song,
        editions,
        release,
    })
}

/// A new, unsaved job for what `input` turned out to be.
fn new_job(input: &str, found: &Found) -> Job {
    let now = crate::runner::now();
    Job {
        id: Alphanumeric
            .sample_string(&mut rand::thread_rng(), 6)
            .to_lowercase(),
        source: input.trim().to_string(),
        created_at: now,
        updated_at: now,
        state: JobState::Queued,
        release_group_mbid: found.group.clone(),
        editions: Vec::new(),
        song: found.song.clone(),
        pick: None,
        release: None,
        tracks: Vec::new(),
        error: None,
    }
}

/// Add a job to the store.
fn save(path: &Path, job: Job) -> Result<Job> {
    let saved = job.clone();
    update(path, |s| {
        s.jobs.push(saved);
        Ok(())
    })?;
    logi!("Album job {} added: {}", job.id, job.label());
    Ok(job)
}

/// Make a job from a link or id and save it. `release` pins an edition
/// outright (it must be one of the album's editions when the link is an
/// album). Returns the job, `Queued` or `ChooseEdition`.
pub async fn create(
    lk: &Lookup<'_>,
    path: &Path,
    link: &str,
    scope: RecordingScope,
    mode: EditionMode,
    release: Option<&str>,
) -> Result<Job> {
    let found = find(lk, link, scope, release).await?;
    let mut job = new_job(link, &found);
    let chosen = match mode {
        EditionMode::Auto => found.default_release(),
        EditionMode::Ask => found.release.clone(),
    };
    match chosen {
        Some(r) => set_release(&mut job, mbhttp::release(lk.http, lk.mb_base, &r).await?)?,
        None => {
            job.state = JobState::ChooseEdition;
            job.editions = found.editions;
        }
    }
    save(path, job)
}

/// Put the release on a job and reset its tracks. A song job keeps only its
/// own track.
fn set_release(job: &mut Job, mut r: Release) -> Result<()> {
    if let Some(song) = &job.song {
        r.tracks
            .retain(|t| t.recording_mbid.eq_ignore_ascii_case(song));
        r.tracks.truncate(1);
        if r.tracks.is_empty() {
            bail!("release {} doesn't have recording {song}", r.mbid);
        }
    }
    if job.release_group_mbid.is_none() {
        job.release_group_mbid = r.release_group_mbid.clone();
    }
    job.tracks = vec![TrackState::Waiting; r.tracks.len()];
    job.release = Some(r);
    job.editions.clear();
    job.state = JobState::Queued;
    Ok(())
}

/// Make a job from files the user picked on Soulseek for `release` of the
/// album, release or recording `input` names, and save it.
pub async fn create_picked(
    lk: &Lookup<'_>,
    path: &Path,
    input: &str,
    release: &str,
    pick: Pick,
) -> Result<Job> {
    if pick.files.is_empty() {
        bail!("pick at least one file");
    }
    if pick.username.trim().is_empty() || matches!(pick.username.trim(), "." | "..") {
        bail!("bad Soulseek user name {:?}", pick.username);
    }
    for (i, f) in pick.files.iter().enumerate() {
        if !api::safe_remote(&f.file.filename) {
            bail!("unsafe file name {:?}", f.file.filename);
        }
        if pick.files[..i].iter().any(|o| {
            o.recording.eq_ignore_ascii_case(&f.recording) || o.file.filename == f.file.filename
        }) {
            bail!("each file and each track can be picked only once");
        }
    }
    let found = find(lk, input, RecordingScope::Song, Some(release)).await?;
    let mut job = new_job(input, &found);
    set_release(&mut job, mbhttp::release(lk.http, lk.mb_base, release).await?)?;
    let tracks = job.release.iter().flat_map(|r| &r.tracks);
    let known: Vec<&str> = tracks.map(|t| t.recording_mbid.as_str()).collect();
    if let Some(f) = pick
        .files
        .iter()
        .find(|f| !known.iter().any(|k| k.eq_ignore_ascii_case(&f.recording)))
    {
        bail!("recording {} isn't on what was linked", f.recording);
    }
    job.pick = Some(pick);
    save(path, job)
}

/// Forget the picked files of job `id`, so it searches instead.
pub fn drop_pick(path: &Path, id: &str) -> Result<Job> {
    update_job(path, id, |j| j.pick = None)
}

/// Pick the edition for a job waiting on one. It must be among the job's
/// editions.
pub async fn choose_edition(lk: &Lookup<'_>, path: &Path, id: &str, release: &str) -> Result<Job> {
    let job = get(path, id)?;
    if job.state != JobState::ChooseEdition {
        bail!("album job {id} isn't waiting for an edition");
    }
    if !job
        .editions
        .iter()
        .any(|e| e.mbid.eq_ignore_ascii_case(release))
    {
        bail!("release {release} isn't one of this album's editions");
    }
    let r = mbhttp::release(lk.http, lk.mb_base, release).await?;
    let mut chosen = job;
    set_release(&mut chosen, r)?;
    update_job(path, id, |j| *j = chosen)
}

/// Download and import every track of job `id` that beets doesn't have,
/// saving progress as it goes. Fails if the job has no release yet or is
/// already running. `only` narrows it to these recordings; empty means all.
pub async fn run(
    dl: &DownloadConfig,
    path: &Path,
    id: &str,
    timeout: Duration,
    only: &[String],
) -> Result<Job> {
    let job = get(path, id)?;
    let (Some(mut target), Some(release)) = (job.target(), &job.release) else {
        bail!("album job {id} needs an edition picked first");
    };
    if job.state == JobState::Running {
        bail!("album job {id} is already running");
    }
    let picked = narrow(&mut target, only);
    if target.tracks.is_empty() {
        bail!("album job {id} has none of those songs");
    }
    update_job(path, id, |j| {
        j.state = JobState::Running;
        j.error = None;
    })?;
    logi!(
        "Album job {id}: {} ({} tracks)",
        job.label(),
        target.tracks.len()
    );
    let (slskd, fetch) = match crate::sync::connect_slskd(dl, timeout).await {
        Ok(x) => x,
        Err(e) => {
            let why = format!("{e:#}");
            update_job(path, id, |j| {
                j.state = JobState::Idle;
                j.error = Some(why);
            })?;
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
    let save = |states: &[TrackState]| {
        if let Err(e) = update_job(path, id, |j| merge_states(&mut j.tracks, &picked, states)) {
            logw!("Album job {id}: saving progress failed: {e:#}");
        }
    };
    let how = match &job.pick {
        Some(pick) => How::Picked(pick, release),
        None if job.song.is_some() || only.len() == 1 => How::Song,
        None => How::Search,
    };
    let states = albumfill::fill_release(&ctx, &target, how, &save).await;
    let job = update_job(path, id, |j| {
        merge_states(&mut j.tracks, &picked, &states);
        j.state = JobState::Idle;
    })?;
    let (done, all) = job.progress();
    logi!("Album job {id}: {done} of {all} tracks in the library");
    Ok(job)
}

/// Keep only the `only` recordings in `target` (all when empty). Returns
/// where its tracks were before.
fn narrow(target: &mut Target, only: &[String]) -> Vec<usize> {
    let wanted = |t: &WantedTrack| {
        only.is_empty()
            || t.mbid
                .as_deref()
                .is_some_and(|m| only.iter().any(|o| o.eq_ignore_ascii_case(m)))
    };
    let kept: Vec<usize> = (0..target.tracks.len())
        .filter(|i| wanted(&target.tracks[*i]))
        .collect();
    target.tracks.retain(wanted);
    kept
}

/// Put the `states` of the tracks at `at` into a job's states.
fn merge_states(all: &mut [TrackState], at: &[usize], states: &[TrackState]) {
    for (i, s) in at.iter().zip(states) {
        if let Some(slot) = all.get_mut(*i) {
            *slot = s.clone();
        }
    }
}

/// Mark job `id` complete: it's dropped from the store. The music stays.
pub fn complete(path: &Path, id: &str) -> Result<Job> {
    update(path, |s| {
        let i = s
            .jobs
            .iter()
            .position(|j| j.id == id)
            .with_context(|| format!("no album job {id}"))?;
        if s.jobs[i].state == JobState::Running {
            bail!("album job {id} is still running");
        }
        Ok(s.jobs.remove(i))
    })
}

/// Jobs a crashed or stopped process left `Running` go back to `Idle`.
/// Called when `serve` starts.
pub fn reset_running(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    update(path, |s| {
        for j in s.jobs.iter_mut().filter(|j| j.state == JobState::Running) {
            j.state = JobState::Idle;
            for t in j.tracks.iter_mut().filter(|t| **t == TrackState::Fetching) {
                *t = TrackState::Missing("interrupted".into());
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limited_run_only_changes_its_own_tracks() {
        let track = |m: &str| WantedTrack {
            title: m.into(),
            artist: "A".into(),
            album: None,
            duration_secs: None,
            mbid: Some(m.into()),
        };
        let target = Target {
            release_mbid: "rel".into(),
            albumartist: "A".into(),
            album: "B".into(),
            tracks: ["R1", "R2", "R3"].map(track).to_vec(),
        };
        let mut two = target.clone();
        let at = narrow(&mut two, &["r2".into()]);
        assert_eq!((at.as_slice(), two.tracks.len()), (&[1][..], 1));
        let mut all = vec![TrackState::InLibrary, TrackState::Waiting, TrackState::Waiting];
        merge_states(&mut all, &at, &[TrackState::Fetching]);
        assert_eq!(all, [TrackState::InLibrary, TrackState::Fetching, TrackState::Waiting]);
        assert_eq!(narrow(&mut target.clone(), &[]), [0, 1, 2]);
    }

    #[test]
    fn edition_mode_reads_the_setting() {
        assert_eq!(EditionMode::from_setting(Some(" Ask ")), EditionMode::Ask);
        assert_eq!(EditionMode::from_setting(Some("auto")), EditionMode::Auto);
        assert_eq!(EditionMode::from_setting(None), EditionMode::Auto);
    }
}
