//! Integration tests for the Navidrome client and a dry run,
//! against local mock HTTP servers.

use jspf_sync::config::{Config, ServerConfig};
use jspf_sync::jspf::{self};
use jspf_sync::lbpush::ListenBrainz;
use jspf_sync::navidrome::Navidrome;
use jspf_sync::prompt::{Decision, Destination};
use jspf_sync::state::State;
use jspf_sync::sync::{self, Status};
use jspf_sync_core::listenbrainz as lb;
use jspf_sync_core::playlist_sync::{Baseline, SyncMode};
use serde_json::json;
use std::time::Duration;
use wiremock::matchers::{body_json, header_regex, method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

fn ok(body: serde_json::Value) -> ResponseTemplate {
    let mut inner = json!({"status": "ok", "version": "1.16.1"});
    inner
        .as_object_mut()
        .unwrap()
        .extend(body.as_object().unwrap().clone());
    ResponseTemplate::new(200).set_body_json(json!({"subsonic-response": inner}))
}

fn server(url: &str) -> ServerConfig {
    ServerConfig {
        url: url.into(),
        user: "alice".into(),
        pass: "secret".into(),
    }
}

fn has_auth(req: &Request) -> bool {
    let q: Vec<(String, String)> = req.url.query_pairs().into_owned().collect();
    let get = |k: &str| q.iter().find(|(a, _)| a == k).map(|(_, v)| v.clone());
    match (get("u"), get("t"), get("s"), get("f")) {
        (Some(u), Some(t), Some(s), Some(f)) => {
            u == "alice" && f == "json" && t == jspf_sync::navidrome::auth_token("secret", &s)
        }
        _ => false,
    }
}

#[tokio::test]
async fn navidrome_creates_playlist_with_repeated_song_ids() {
    let ms = MockServer::start().await;
    Mock::given(path("/rest/createPlaylist"))
        .and(has_auth)
        .and(query_param("name", "Mix"))
        .and(|req: &Request| {
            let ids: Vec<String> = req
                .url
                .query_pairs()
                .filter(|(k, _)| k == "songId")
                .map(|(_, v)| v.into_owned())
                .collect();
            ids == ["s2", "s1"]
        })
        .respond_with(ok(json!({"playlist": {"id": "new", "name": "Mix"}})))
        .expect(1)
        .mount(&ms)
        .await;

    let nav = Navidrome::new(server(&ms.uri()));
    let id = nav
        .create_playlist("Mix", &["s2".into(), "s1".into()])
        .await
        .unwrap();
    assert_eq!(id, "new");
}

#[tokio::test]
async fn navidrome_replaces_playlist_by_id_and_reads_entries() {
    let ms = MockServer::start().await;
    Mock::given(path("/rest/getPlaylists"))
        .respond_with(ok(
            json!({"playlists": {"playlist": [{"id": "p9", "name": "Mix", "songCount": 2}]}}),
        ))
        .mount(&ms)
        .await;
    Mock::given(path("/rest/getPlaylist"))
        .and(query_param("id", "p9"))
        .respond_with(ok(json!({"playlist": {"id": "p9", "entry": [
            {"id": "a", "musicBrainzId": "mbid-a"},
            {"id": "b"}
        ]}})))
        .mount(&ms)
        .await;
    Mock::given(path("/rest/createPlaylist"))
        .and(query_param("playlistId", "p9"))
        .respond_with(ok(json!({})))
        .expect(1)
        .mount(&ms)
        .await;
    let nav = Navidrome::new(server(&ms.uri()));
    let lists = nav.playlists().await.unwrap();
    assert_eq!((lists[0].id.as_str(), lists[0].song_count), ("p9", Some(2)));
    let entries = nav.playlist_entries("p9").await.unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].mbid.as_deref(), Some("mbid-a"));
    assert!(entries[1].mbid.is_none());
    nav.replace_playlist("p9", &["a".into()]).await.unwrap();
}

#[tokio::test]
async fn listenbrainz_add_and_remove_use_the_token() {
    let ms = MockServer::start().await;
    let pl = "aaaaaaaa-0000-0000-0000-000000000000";
    let (m1, m2) = (
        "11111111-1111-1111-1111-111111111111",
        "22222222-2222-2222-2222-222222222222",
    );
    Mock::given(method("POST"))
        .and(path(format!("/1/playlist/{pl}/item/add")))
        .and(header_regex("authorization", "^Token tok$"))
        .and(body_json(lb::item_add_body(&[m1.to_string()])))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&ms)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/1/playlist/{pl}")))
        .and(header_regex("authorization", "^Token tok$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(lb_playlist(&[m1, m2, m1])))
        .mount(&ms)
        .await;
    // m1 sits at positions 0 and 2: deleted highest first.
    Mock::given(method("POST"))
        .and(path(format!("/1/playlist/{pl}/item/delete")))
        .and(body_json(lb::item_delete_body(2, 1)))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&ms)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/1/playlist/{pl}/item/delete")))
        .and(body_json(lb::item_delete_body(0, 1)))
        .respond_with(ResponseTemplate::new(403).set_body_string("not yours"))
        .expect(1)
        .mount(&ms)
        .await;

    let client = ListenBrainz::new(&ms.uri(), "tok");
    client.add_recordings(pl, &[m1.to_string()]).await.unwrap();
    let out = client
        .remove_recordings(pl, &[m1.to_string()])
        .await
        .unwrap();
    assert!(
        out.gone.is_empty(),
        "a failed deletion must not count as gone"
    );
    assert!(out.error.unwrap().contains("403"));
}

/// A ListenBrainz playlist as JSPF with the given recordings.
fn lb_playlist(mbids: &[&str]) -> serde_json::Value {
    let tracks: Vec<_> = mbids
        .iter()
        .map(|m| json!({"title": "t", "creator": "c", "identifier": [format!("https://musicbrainz.org/recording/{m}")]}))
        .collect();
    json!({"playlist": {"track": tracks}})
}

const SYNC_PLAYLIST: &str = "aaaaaaaa-0000-0000-0000-000000000000";
const MBID_ALPHA: &str = "11111111-1111-1111-1111-111111111111";
const MBID_BETA: &str = "22222222-2222-2222-2222-222222222222";

/// A Navidrome mock that finds songs sAlpha and sBeta and serves playlist
/// `p9` with the given entries; `create_calls` is how many playlist writes
/// the test expects.
async fn sync_navidrome(entries: serde_json::Value, create_calls: u64) -> MockServer {
    let ms = MockServer::start().await;
    Mock::given(path("/rest/ping"))
        .respond_with(ok(json!({})))
        .mount(&ms)
        .await;
    for (q, id, title, artist) in [
        ("ann alpha", "sAlpha", "Alpha", "Ann"),
        ("bob beta", "sBeta", "Beta", "Bob"),
    ] {
        Mock::given(path("/rest/search3"))
            .and(query_param("query", q))
            .respond_with(ok(
                json!({"searchResult3": {"song": [{"id": id, "title": title, "artist": artist}]}}),
            ))
            .mount(&ms)
            .await;
    }
    Mock::given(path("/rest/getPlaylist"))
        .respond_with(ok(json!({"playlist": {"id": "p9", "entry": entries}})))
        .mount(&ms)
        .await;
    Mock::given(path("/rest/createPlaylist"))
        .and(query_param("playlistId", "p9"))
        .respond_with(ok(json!({})))
        .expect(create_calls)
        .mount(&ms)
        .await;
    ms
}

/// Run a real (non-dry) sync of a two-track ListenBrainz playlist.
async fn run_sync(
    nav_url: &str,
    lb_url: &str,
    mode: SyncMode,
    state: &std::path::Path,
) -> sync::Report {
    let cfg = Config {
        navidrome: server(nav_url),
        download: None,
        listenbrainz_token: Some("tok".into()),
    };
    let text = json!({"playlist": {
        "title": "Mix",
        "identifier": format!("https://listenbrainz.org/playlist/{SYNC_PLAYLIST}"),
        "track": [
            {"title": "Alpha", "creator": "Ann", "identifier": [format!("https://musicbrainz.org/recording/{MBID_ALPHA}")]},
            {"title": "Beta", "creator": "Bob", "identifier": [format!("https://musicbrainz.org/recording/{MBID_BETA}")]}
        ]
    }});
    let playlist = jspf::parse(&text.to_string()).unwrap();
    let opts = sync::Options {
        decision: Decision {
            dest: Destination::Existing {
                id: "p9".into(),
                name: "Mix".into(),
            },
            mode,
        },
        state_path: state.to_path_buf(),
        lb_base: lb_url.into(),
        dry_run: false,
        download_timeout: Duration::from_secs(1),
        scan_timeout: Duration::from_secs(1),
        album: false,
        only: None,
        retry: Default::default(),
        interactive: false,
    };
    sync::run(&cfg, &playlist, &opts).await.unwrap()
}

fn state_file(name: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!(
        "jspf-sync-clients-{}-{name}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&p);
    p
}

#[tokio::test]
async fn two_way_first_sync_merges_and_pushes_navidrome_extras() {
    // Navidrome has sAlpha plus a song of its own; the source has Alpha and Beta.
    let nav = sync_navidrome(
        json!([{"id": "sAlpha"}, {"id": "sX", "musicBrainzId": "33333333-3333-3333-3333-333333333333"}, {"id": "sNoMbid"}]),
        1,
    )
    .await;
    let lbs = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/1/playlist/{SYNC_PLAYLIST}/item/add")))
        .and(header_regex("authorization", "^Token tok$"))
        .and(body_json(lb::item_add_body(&[
            "33333333-3333-3333-3333-333333333333".to_string(),
        ])))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&lbs)
        .await;
    let state = state_file("first");
    let report = run_sync(&nav.uri(), &lbs.uri(), SyncMode::TwoWay, &state).await;

    let w = report.write.as_ref().unwrap();
    assert_eq!(
        (w.added, w.removed, w.pushed_added, w.pushed_removed),
        (1, 0, 1, 0)
    );
    assert!(
        w.notes.iter().any(|n| n.contains("no MusicBrainz id")),
        "{:?}",
        w.notes
    );
    let out = report.render();
    assert!(
        out.contains("Updated playlist 'Mix' (mode: two_way): 1 added, 0 removed."),
        "{out}"
    );
    let saved = State::load(&state).unwrap();
    assert_eq!(
        saved.get("p9").unwrap().playlist,
        ["sAlpha", "sX", "sNoMbid", "sBeta"]
    );
    std::fs::remove_file(&state).unwrap();
}

#[tokio::test]
async fn two_way_pushes_navidrome_removals_using_the_saved_baseline() {
    // Last sync both sides had Alpha and Beta; the user then removed Beta in Navidrome.
    let nav = sync_navidrome(json!([{"id": "sAlpha"}]), 0).await;
    let lbs = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/1/playlist/{SYNC_PLAYLIST}")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(lb_playlist(&[MBID_ALPHA, MBID_BETA])),
        )
        .mount(&lbs)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/1/playlist/{SYNC_PLAYLIST}/item/delete")))
        .and(body_json(lb::item_delete_body(1, 1)))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&lbs)
        .await;
    let state = state_file("remove");
    let mut s = State::default();
    let both: Vec<String> = vec!["sAlpha".into(), "sBeta".into()];
    s.set(
        "p9",
        Baseline {
            playlist: both.clone(),
            source: both,
        },
    );
    s.save(&state).unwrap();

    let report = run_sync(&nav.uri(), &lbs.uri(), SyncMode::TwoWay, &state).await;
    let w = report.write.as_ref().unwrap();
    assert_eq!(
        (w.added, w.removed, w.pushed_added, w.pushed_removed),
        (0, 0, 0, 1)
    );
    let saved = State::load(&state).unwrap();
    assert_eq!(saved.get("p9").unwrap().playlist, ["sAlpha"]);
    assert_eq!(saved.get("p9").unwrap().source, ["sAlpha"]);
    std::fs::remove_file(&state).unwrap();
}

#[tokio::test]
async fn one_way_replaces_the_playlist_contents() {
    let nav = sync_navidrome(json!([{"id": "sOld"}]), 1).await;
    let state = state_file("oneway");
    let report = run_sync(&nav.uri(), "http://127.0.0.1:1", SyncMode::OneWay, &state).await;
    let w = report.write.as_ref().unwrap();
    assert_eq!((w.added, w.removed), (2, 1));
    assert_eq!(report.playlist_id.as_deref(), Some("p9"));
    std::fs::remove_file(&state).unwrap();
}

#[tokio::test]
async fn navidrome_error_status_is_reported() {
    let ms = MockServer::start().await;
    Mock::given(path("/rest/ping"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "subsonic-response": {"status": "failed", "error": {"code": 40, "message": "Wrong username or password"}}
        })))
        .mount(&ms)
        .await;
    let err = Navidrome::new(server(&ms.uri()))
        .ping()
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("Wrong username or password"), "{err}");
}

#[tokio::test]
async fn dry_run_reports_found_and_missing_without_changes() {
    let ms = MockServer::start().await;
    Mock::given(path("/rest/ping"))
        .respond_with(ok(json!({})))
        .mount(&ms)
        .await;
    Mock::given(path("/rest/search3"))
        .and(query_param("query", "radiohead weird fishes arpeggi"))
        .respond_with(ok(json!({"searchResult3": {"song": [
            {"id": "rh1", "title": "Weird Fishes/Arpeggi", "artist": "Radiohead", "duration": 318}
        ]}})))
        .mount(&ms)
        .await;
    // Every other search comes back empty.
    Mock::given(path("/rest/search3"))
        .respond_with(ok(json!({"searchResult3": {}})))
        .mount(&ms)
        .await;
    Mock::given(path("/rest/createPlaylist"))
        .respond_with(ok(json!({})))
        .expect(0)
        .mount(&ms)
        .await;

    let cfg = Config {
        navidrome: server(&ms.uri()),
        download: None,
        listenbrainz_token: None,
    };
    let playlist =
        jspf::parse(include_str!("../../core/tests/fixtures/listenbrainz.jspf")).unwrap();
    let opts = sync::Options {
        decision: Decision {
            dest: Destination::New {
                name: "Weekly Jams".into(),
            },
            mode: SyncMode::OneWay,
        },
        state_path: state_file("dry"),
        lb_base: lb::API_BASE.into(),
        dry_run: true,
        download_timeout: Duration::from_secs(1),
        scan_timeout: Duration::from_secs(1),
        album: false,
        only: None,
        retry: Default::default(),
        interactive: false,
    };
    let report = sync::run(&cfg, &playlist, &opts).await.unwrap();
    assert_eq!(report.tracks[0].status, Status::Found);
    assert_eq!(report.tracks[0].song_id.as_deref(), Some("rh1"));
    assert!(matches!(report.tracks[1].status, Status::Missing(_)));
    assert!(!report.complete());
    assert!(report.playlist_id.is_none());
    assert!(report
        .render()
        .contains("1 already in library, 0 downloaded, 2 still missing"));
}
