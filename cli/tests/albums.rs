//! Album jobs against a mock MusicBrainz and a fake `beet`: picking the
//! edition (beets' own, auto, or asked), filling a release beets already
//! has, and marking a job complete.

use jspf_sync::albumfill::{self, Target, TrackState};
use jspf_sync::albumjobs::{self, EditionMode, JobState, Lookup, RecordingScope};
use jspf_sync::beets::Beets;
use jspf_sync::download::FetchOpts;
use jspf_sync::jspf::WantedTrack;
use jspf_sync::slskd::Slskd;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const RG: &str = "11111111-2222-3333-4444-555555555555";
const OLD: &str = "aaaaaaaa-0000-0000-0000-000000000001";
const NEW: &str = "aaaaaaaa-0000-0000-0000-000000000002";

/// Fake `beet`: `ls -a` prints `ls-group`, `ls` prints `ls-release`.
const SCRIPT: &str = r#"#!/bin/sh
dir=$(dirname "$0")
case " $* " in
  *" ls -a "*) cat "$dir/ls-group" 2>/dev/null ;;
  *" ls "*) cat "$dir/ls-release" 2>/dev/null ;;
esac
exit 0
"#;

/// A temp dir with the fake beet, a config, and the jobs file path.
struct Fixture {
    dir: PathBuf,
    beets: Beets,
    jobs: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("jspf-albums-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("beet");
        std::fs::write(&bin, SCRIPT).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cfg = dir.join("beets.yaml");
        std::fs::write(&cfg, "library: db/library.db\nplugins: [musicbrainz]\n").unwrap();
        Self {
            beets: Beets::with_bin(bin, cfg),
            jobs: dir.join(albumjobs::FILE_NAME),
            dir,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Mount the release group's editions and both releases' tracklists.
async fn musicbrainz() -> MockServer {
    let ms = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/release"))
        .and(query_param("release-group", RG))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"releases": [
            {"id": NEW, "title": "Album", "status": "Official", "date": "2010", "media": [{"format": "CD", "track-count": 2}]},
            {"id": OLD, "title": "Album", "status": "Official", "date": "1999", "media": [{"format": "CD", "track-count": 2}]}
        ]})))
        .mount(&ms)
        .await;
    for id in [OLD, NEW] {
        Mock::given(method("GET"))
            .and(path(format!("/release/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": id, "title": "Album", "date": "1999",
                "artist-credit": [{"name": "Artist"}],
                "release-group": {"id": RG},
                "media": [{"position": 1, "tracks": [
                    {"position": 1, "title": "One", "length": 100000, "recording": {"id": "rec-1"}},
                    {"position": 2, "title": "Two", "length": 120000, "recording": {"id": "rec-2"}}
                ]}]
            })))
            .mount(&ms)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/recording/rec-1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"releases": [
                {"id": OLD, "status": "Official", "date": "1999",
                 "release-group": {"id": RG, "primary-type": "Album", "secondary-types": []}}
            ]})),
        )
        .mount(&ms)
        .await;
    ms
}

#[tokio::test]
async fn album_link_auto_picks_the_earliest_official_edition() {
    let f = Fixture::new("auto");
    let ms = musicbrainz().await;
    let http = reqwest::Client::new();
    let lk = Lookup {
        http: &http,
        mb_base: &ms.uri(),
        beets: &f.beets,
    };
    let link = format!("https://listenbrainz.org/album/{RG}");
    let job = albumjobs::create(&lk, &f.jobs, &link, RecordingScope::Album, EditionMode::Auto, None)
        .await
        .unwrap();
    assert_eq!(job.state, JobState::Queued);
    assert_eq!(job.release.as_ref().unwrap().mbid, OLD);
    assert_eq!(job.tracks, vec![TrackState::Waiting; 2]);
    assert_eq!(albumjobs::load(&f.jobs).unwrap().jobs, vec![job]);
}

#[tokio::test]
async fn an_edition_beets_already_has_wins() {
    let f = Fixture::new("have");
    std::fs::write(f.dir.join("ls-group"), format!("{NEW}\n")).unwrap();
    let ms = musicbrainz().await;
    let http = reqwest::Client::new();
    let lk = Lookup {
        http: &http,
        mb_base: &ms.uri(),
        beets: &f.beets,
    };
    let job = albumjobs::create(
        &lk,
        &f.jobs,
        &format!("https://musicbrainz.org/release-group/{RG}"),
        RecordingScope::Album,
        EditionMode::Ask,
        None,
    )
    .await
    .unwrap();
    assert_eq!(job.state, JobState::Queued);
    assert_eq!(job.release.unwrap().mbid, NEW);
}

#[tokio::test]
async fn ask_mode_waits_for_an_edition_then_completes() {
    let f = Fixture::new("ask");
    let ms = musicbrainz().await;
    let http = reqwest::Client::new();
    let lk = Lookup {
        http: &http,
        mb_base: &ms.uri(),
        beets: &f.beets,
    };
    // A recording link means its album.
    let job = albumjobs::create(
        &lk,
        &f.jobs,
        "https://listenbrainz.org/track/aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
        RecordingScope::Album,
        EditionMode::Ask,
        None,
    )
    .await
    .unwrap_err();
    assert!(job.to_string().contains("doesn't know"), "{job:#}");
    Mock::given(method("GET"))
        .and(path("/recording/aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"releases": [
            {"id": OLD, "status": "Official", "release-group": {"id": RG, "primary-type": "Album"}}
        ]})))
        .mount(&ms)
        .await;
    let job = albumjobs::create(
        &lk,
        &f.jobs,
        "https://listenbrainz.org/track/aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
        RecordingScope::Album,
        EditionMode::Ask,
        None,
    )
    .await
    .unwrap();
    assert_eq!(job.state, JobState::ChooseEdition);
    assert_eq!(job.editions.len(), 2);
    assert!(job.release.is_none());

    assert!(
        albumjobs::choose_edition(&lk, &f.jobs, &job.id, "not-an-edition")
            .await
            .is_err()
    );
    let picked = albumjobs::choose_edition(&lk, &f.jobs, &job.id, NEW)
        .await
        .unwrap();
    assert_eq!(picked.state, JobState::Queued);
    assert_eq!(picked.release.unwrap().mbid, NEW);
    assert!(picked.editions.is_empty());

    let removed = albumjobs::complete(&f.jobs, &job.id).unwrap();
    assert_eq!(removed.id, job.id);
    assert!(albumjobs::load(&f.jobs).unwrap().jobs.is_empty());
    assert!(albumjobs::complete(&f.jobs, &job.id).is_err());
}

#[tokio::test]
async fn a_release_beets_already_has_is_not_downloaded() {
    let f = Fixture::new("fill");
    std::fs::write(f.dir.join("ls-release"), "REC-1\nrec-2\n").unwrap();
    // No slskd is listening; a fetch would fail the test.
    let slskd = Slskd::new("http://127.0.0.1:9", "key").unwrap();
    let fetch = FetchOpts::new(f.dir.clone());
    let ctx = albumfill::Ctx {
        slskd: &slskd,
        beets: &f.beets,
        fetch: &fetch,
        review_dir: &f.dir,
    };
    let track = |t: &str, m: &str| WantedTrack {
        title: t.into(),
        artist: "Artist".into(),
        album: Some("Album".into()),
        duration_secs: None,
        mbid: Some(m.into()),
    };
    let target = Target {
        release_mbid: OLD.into(),
        albumartist: "Artist".into(),
        album: "Album".into(),
        tracks: vec![track("One", "rec-1"), track("Two", "rec-2")],
    };
    let states = albumfill::fill_release(&ctx, &target, albumfill::How::Search, &|_| {}).await;
    assert_eq!(states, vec![TrackState::InLibrary; 2]);
}

/// Recording id of [`mount_song`]'s song.
const REC: &str = "bbbbbbbb-0000-0000-0000-000000000001";

/// Make `REC` a track of `NEW` only, not of the earlier edition `OLD`.
async fn mount_song(ms: &MockServer) {
    let group = json!({"id": RG, "primary-type": "Album", "secondary-types": []});
    let on = json!({"releases": [
        {"id": NEW, "title": "Album", "status": "Official", "date": "2010", "release-group": group,
         "media": [{"format": "CD", "track-count": 2}]}
    ]});
    Mock::given(method("GET"))
        .and(path(format!("/recording/{REC}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(&on))
        .mount(ms)
        .await;
    Mock::given(method("GET"))
        .and(path("/release"))
        .and(query_param("recording", REC))
        .respond_with(ResponseTemplate::new(200).set_body_json(&on))
        .mount(ms)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/release/{NEW}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": NEW, "title": "Album", "artist-credit": [{"name": "Artist"}],
            "release-group": {"id": RG},
            "media": [{"position": 1, "tracks": [
                {"position": 1, "title": "One", "recording": {"id": "rec-1"}},
                {"position": 2, "title": "Song", "recording": {"id": REC}}
            ]}]
        })))
        .with_priority(1)
        .mount(ms)
        .await;
}

#[tokio::test]
async fn a_song_is_one_track_of_an_edition_that_has_it() {
    let f = Fixture::new("song");
    // beets has an edition without the song; it must not be used.
    std::fs::write(f.dir.join("ls-group"), format!("{OLD}\n")).unwrap();
    let ms = musicbrainz().await;
    mount_song(&ms).await;
    let http = reqwest::Client::new();
    let lk = Lookup { http: &http, mb_base: &ms.uri(), beets: &f.beets };
    // A bare id works like a link.
    for input in [REC.to_string(), format!("https://musicbrainz.org/recording/{REC}")] {
        let job = albumjobs::create(&lk, &f.jobs, &input, RecordingScope::Song, EditionMode::Auto, None)
            .await
            .unwrap();
        let r = job.release.as_ref().unwrap();
        assert_eq!(r.mbid, NEW);
        assert_eq!(r.tracks.len(), 1);
        assert_eq!(job.tracks, vec![TrackState::Waiting]);
        assert_eq!(job.song.as_deref(), Some(REC));
        assert_eq!(job.label(), "Artist - Song");
    }
    let job = albumjobs::create(&lk, &f.jobs, REC, RecordingScope::Album, EditionMode::Auto, None)
        .await
        .unwrap();
    assert_eq!((job.song, job.tracks.len()), (None, 2));
}

#[tokio::test]
async fn picked_files_must_be_safe_and_on_the_release() {
    use jspf_sync::albumfill::{Pick, PickedFile};
    use jspf_sync_core::slskd_api::File;
    let f = Fixture::new("pick");
    let ms = musicbrainz().await;
    let http = reqwest::Client::new();
    let lk = Lookup { http: &http, mb_base: &ms.uri(), beets: &f.beets };
    let link = format!("https://musicbrainz.org/release-group/{RG}");
    let pick = |files: &[(&str, &str)]| Pick {
        username: "peer".into(),
        files: files
            .iter()
            .map(|(n, r)| PickedFile {
                file: File { filename: n.to_string(), ..File::default() },
                recording: r.to_string(),
            })
            .collect(),
    };
    for bad in [
        pick(&[]),
        pick(&[("a\\..\\x.mp3", "rec-1")]),
        pick(&[("a\\x.mp3", "rec-9")]),
        pick(&[("a\\x.mp3", "rec-1"), ("a\\y.mp3", "REC-1")]),
        Pick { username: "..".into(), ..pick(&[("a\\x.mp3", "rec-1")]) },
    ] {
        assert!(albumjobs::create_picked(&lk, &f.jobs, &link, OLD, bad.clone()).await.is_err(), "{bad:?}");
    }
    let good = pick(&[("a\\x.mp3", "rec-2")]);
    let job = albumjobs::create_picked(&lk, &f.jobs, &link, NEW, good.clone()).await.unwrap();
    assert_eq!(job.release.as_ref().unwrap().mbid, NEW);
    assert_eq!(albumjobs::get(&f.jobs, &job.id).unwrap().pick, Some(good));
    assert_eq!(albumjobs::drop_pick(&f.jobs, &job.id).unwrap().pick, None);
}

#[test]
fn jobs_saved_before_songs_and_picks_still_load() {
    let f = Fixture::new("old-store");
    let old = r#"{"jobs":[{"id":"x","source":"s","created_at":1,"updated_at":1,"state":"idle","release_group_mbid":null,"release":null,"tracks":[]}]}"#;
    std::fs::write(&f.jobs, old).unwrap();
    let job = albumjobs::get(&f.jobs, "x").unwrap();
    assert!(job.song.is_none() && job.pick.is_none());
}
