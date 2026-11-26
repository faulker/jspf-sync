//! Syncs where Navidrome has a song that looks like a playlist track but
//! isn't a sure match: held as a question, a remembered "same" answer, and a
//! remembered "different" answer, and ignored tracks, against a mock Navidrome.

use jspf_sync::config::{Config, ServerConfig};
use jspf_sync::decisions::{self, Candidate, Decisions};
use jspf_sync::jspf;
use jspf_sync::pending;
use jspf_sync::prompt::{Decision, Destination};
use jspf_sync::sync::{self, Status};
use jspf_sync_core::playlist_sync::SyncMode;
use serde_json::json;
use std::path::PathBuf;
use std::time::Duration;
use wiremock::matchers::{path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn ok(body: serde_json::Value) -> ResponseTemplate {
    let mut inner = json!({"status": "ok", "version": "1.16.1"});
    inner
        .as_object_mut()
        .unwrap()
        .extend(body.as_object().unwrap().clone());
    ResponseTemplate::new(200).set_body_json(json!({"subsonic-response": inner}))
}

/// The library copy is credited "Lennox, A.", which the matcher can't be sure of.
fn library_song() -> serde_json::Value {
    json!({"id": "sX", "title": "Alpha", "artist": "Lennox, A.", "album": "LP", "duration": 200})
}

/// Navidrome where every search returns the library song.
async fn navidrome() -> MockServer {
    let ms = MockServer::start().await;
    Mock::given(path("/rest/ping"))
        .respond_with(ok(json!({})))
        .mount(&ms)
        .await;
    Mock::given(path("/rest/search3"))
        .respond_with(ok(json!({"searchResult3": {"song": [library_song()]}})))
        .mount(&ms)
        .await;
    ms
}

/// A temp folder for the sync state (the decisions file sits next to it).
fn state_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("jspf-possible-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d.join("state.json")
}

fn playlist() -> jspf::Playlist {
    let text = json!({"playlist": {"title": "Mix", "track": [{"title": "Alpha", "creator": "Annie Lennox", "duration": 201000}]}});
    jspf::parse(&text.to_string()).unwrap()
}

fn key() -> String {
    pending::track_key(&playlist().tracks[0])
}

async fn run(nav: &MockServer, state: &std::path::Path) -> anyhow::Result<sync::Report> {
    run_only(nav, state, None).await
}

/// Sync, retrying just the `only` positions when given.
async fn run_only(
    nav: &MockServer,
    state: &std::path::Path,
    only: Option<std::collections::BTreeSet<usize>>,
) -> anyhow::Result<sync::Report> {
    let cfg = Config {
        navidrome: ServerConfig {
            url: nav.uri(),
            user: "u".into(),
            pass: "p".into(),
        },
        download: None,
        listenbrainz_token: None,
    };
    let opts = sync::Options {
        decision: Decision {
            dest: Destination::New { name: "Mix".into() },
            mode: SyncMode::OneWay,
        },
        state_path: state.to_path_buf(),
        lb_base: "http://127.0.0.1:9".into(),
        dry_run: false,
        download_timeout: Duration::from_secs(1),
        scan_timeout: Duration::from_secs(1),
        album: false,
        only,
        retry: Default::default(),
        interactive: false,
    };
    sync::run(&cfg, &playlist(), &opts).await
}

#[tokio::test]
async fn unsure_match_is_held_and_saved_as_a_question() {
    let nav = navidrome().await;
    let state = state_dir("held");
    // No slskd is configured, so reaching the download step would fail the run.
    let report = run(&nav, &state)
        .await
        .expect("held, so nothing is downloaded");
    match &report.tracks[0].status {
        Status::Unsure(why) => assert!(why.contains("Lennox, A. - Alpha"), "{why}"),
        other => panic!("expected Unsure, got {other:?}"),
    }
    assert!(report
        .render()
        .contains("1 possible match(es) waiting for your answer"));

    let saved = Decisions::load(&decisions::path_for(&state)).unwrap();
    let q = saved
        .get(&key())
        .unwrap()
        .asked
        .as_ref()
        .expect("question saved");
    assert_eq!(q.candidates[0].id, "sX");
    assert_eq!(q.label, "Annie Lennox - Alpha");
}

#[tokio::test]
async fn a_confirmed_song_goes_into_the_playlist() {
    let nav = navidrome().await;
    Mock::given(path("/rest/getSong"))
        .and(query_param("id", "sX"))
        .respond_with(ok(json!({"song": library_song()})))
        .expect(1)
        .mount(&nav)
        .await;
    Mock::given(path("/rest/createPlaylist"))
        .and(query_param("songId", "sX"))
        .respond_with(ok(json!({"playlist": {"id": "p1", "name": "Mix"}})))
        .expect(1)
        .mount(&nav)
        .await;
    let state = state_dir("same");
    let cand = Candidate {
        id: "sX".into(),
        artist: None,
        title: "Alpha".into(),
        album: None,
        duration: None,
    };
    Decisions::update(&decisions::path_for(&state), |d| {
        d.ask(&key(), "Annie Lennox - Alpha".into(), vec![cand], 1);
        d.answer_same(&key(), "sX");
    })
    .unwrap();

    let report = run(&nav, &state).await.unwrap();
    assert_eq!(report.tracks[0].status, Status::Found);
    assert_eq!(report.tracks[0].song_id.as_deref(), Some("sX"));
    assert_eq!(report.playlist_id.as_deref(), Some("p1"));
}

#[tokio::test]
async fn a_rejected_song_is_downloaded_instead() {
    let nav = navidrome().await;
    let state = state_dir("different");
    Decisions::update(&decisions::path_for(&state), |d| {
        d.answer_download(&key(), &["sX".into()])
    })
    .unwrap();
    let err = run(&nav, &state)
        .await
        .expect_err("it goes on to download, which isn't configured here");
    assert!(format!("{err:#}").contains("aren't configured"), "{err:#}");
}

#[tokio::test]
async fn an_ignored_track_is_skipped_unless_retried_on_its_own() {
    let nav = navidrome().await;
    let state = state_dir("ignored");
    Decisions::update(&decisions::path_for(&state), |d| {
        d.answer_download(&key(), &["sX".into()]);
        d.set_ignored(&key(), "Annie Lennox - Alpha".into(), true, 1);
    })
    .unwrap();
    // No slskd is configured, so reaching the download step would fail the run.
    let report = run(&nav, &state).await.expect("ignored, so not downloaded");
    assert_eq!(report.tracks[0].status, Status::Ignored);
    assert!(
        report.complete(),
        "ignored tracks don't keep a playlist unfinished"
    );
    assert!(report.render().contains("1 ignored track(s) not searched"));
    let entry = jspf_sync::missing::from_report(&report, "Mix", 0);
    assert_eq!(entry.tracks[0].reason, jspf_sync::missing::Reason::Ignored);

    let err = run_only(&nav, &state, Some([1].into()))
        .await
        .expect_err("a retry of just this track searches for it");
    assert!(format!("{err:#}").contains("aren't configured"), "{err:#}");
}
