//! End-to-end tests for `serve`: settings
//! saved to a local file, and the runner syncing picked playlists itself.
//! Navidrome's Subsonic API, slskd and ListenBrainz are mocked, and a fake
//! `beet` shell script stands in for beets.

use jspf_sync::config::ServerConfig;
use jspf_sync::missing::{MissingTrack, PlaylistMissing, Reason, Store};
use jspf_sync::runner::{self, Forced, Runner};
use jspf_sync::serve::{allowed_hosts, router, App, TOKEN_HEADER};
use jspf_sync::sync::RetryMode;
use jspf_sync_core::listenbrainz as lb;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "test-token";

/// A Subsonic `ok` response with `body` merged in.
fn ok(body: Value) -> ResponseTemplate {
    let mut inner = json!({"status": "ok", "version": "1.16.1"});
    inner
        .as_object_mut()
        .unwrap()
        .extend(body.as_object().unwrap().clone());
    ResponseTemplate::new(200).set_body_json(json!({"subsonic-response": inner}))
}

/// A fresh, empty temp directory for one test.
fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("jspf-standalone-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A standalone app whose settings file holds `settings`.
fn app(nav: &MockServer, lb: &MockServer, dir: &std::path::Path, settings: Value) -> App {
    let settings_file = dir.join("jspf-sync.json");
    std::fs::write(&settings_file, settings.to_string()).unwrap();
    let mut runner = Runner::new(None, dir.join("state.json")).unwrap();
    runner.missing_file = Some(dir.join("missing.json"));
    App {
        navidrome: RwLock::new(Some(ServerConfig {
            url: nav.uri(),
            user: "alice".into(),
            pass: "pw".into(),
        })),
        settings_file,
        runner: Arc::new(runner),
        lb_base: lb.uri(),
        mb_base: lb.uri(),
        http: reqwest::Client::new(),
        lb_cache: jspf_sync::lbcache::Cache::new(None),
        token: TOKEN.into(),
        allowed_hosts: allowed_hosts("127.0.0.1:0".parse().unwrap(), &[]),
        env_file: None,
        sessions: Default::default(),
    }
}

/// Settings with slskd filled in and the given picked URLs.
fn settings(urls: &[&str]) -> Value {
    json!({"slskd_url": "http://slskd.invalid", "slskd_api_key": "k", "slskd_downloads_dir": "dl", "playlist_urls": urls})
}

/// Navidrome with no playlists that finds "Ann - Alpha" as song sAlpha.
async fn navidrome() -> MockServer {
    let ms = MockServer::start().await;
    Mock::given(path("/rest/ping"))
        .respond_with(ok(json!({})))
        .mount(&ms)
        .await;
    Mock::given(path("/rest/getPlaylists"))
        .respond_with(ok(json!({"playlists": {}})))
        .mount(&ms)
        .await;
    Mock::given(path("/rest/search3"))
        .and(query_param("query", "ann alpha"))
        .respond_with(ok(json!({"searchResult3": {"song": [{"id": "sAlpha", "title": "Alpha", "artist": "Ann"}]}})))
        .mount(&ms)
        .await;
    ms
}

/// ListenBrainz serving playlist `m1` ("Mix", one track).
async fn listenbrainz() -> MockServer {
    let ms = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/1/playlist/m1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"playlist": {
                "title": "Mix",
                "identifier": "https://listenbrainz.org/playlist/m1",
                "track": [{"title": "Alpha", "creator": "Ann"}]
            }})),
        )
        .mount(&ms)
        .await;
    ms
}

#[tokio::test]
async fn syncs_picked_playlists_and_skips_finished_unchanged_ones() {
    let (nav, lb_mock) = (navidrome().await, listenbrainz().await);
    // Created once; the second round sees nothing changed and skips it.
    Mock::given(path("/rest/createPlaylist"))
        .and(query_param("name", "Mix"))
        .and(query_param("songId", "sAlpha"))
        .respond_with(ok(json!({"playlist": {"id": "new", "name": "Mix"}})))
        .expect(1)
        .mount(&nav)
        .await;
    let dir = temp_dir("sync");
    let app = app(
        &nav,
        &lb_mock,
        &dir,
        settings(&["https://listenbrainz.org/playlist/m1"]),
    );

    runner::run_once(&app, &Forced::default(), true)
        .await
        .unwrap();
    runner::run_once(&app, &Forced::default(), true)
        .await
        .unwrap();

    let snap = app.runner.snapshot();
    let run = &snap["playlists"][lb::playlist_url("m1")];
    assert_eq!(run["complete"], true, "{snap}");
    assert_eq!(run["playlist_id"], "new");
    assert_eq!(run["title"], "Mix");
    assert!(
        run["summary"].as_str().unwrap().contains("created"),
        "{run}"
    );
    assert!(run["error"].is_null());
    assert!(
        dir.join("state.json").exists(),
        "baseline saved for the CLI to share"
    );
    let report = Store::load(&dir.join("missing.json")).unwrap();
    let entry = &report.playlists[&lb::playlist_url("m1")];
    assert_eq!(
        (entry.title.as_str(), entry.total, entry.tracks.len()),
        ("Mix", 1, 0)
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_one_playlist_round_syncs_only_it_even_when_finished() {
    let (nav, lb_mock) = (navidrome().await, listenbrainz().await);
    // Created on the first round, then updated by the forced round.
    Mock::given(path("/rest/createPlaylist"))
        .respond_with(ok(json!({"playlist": {"id": "new", "name": "Mix"}})))
        .mount(&nav)
        .await;
    Mock::given(path("/1/playlist/other"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&lb_mock)
        .await;
    let dir = temp_dir("forced-one");
    let urls = [
        "https://listenbrainz.org/playlist/m1",
        "https://listenbrainz.org/playlist/other",
    ];
    let app = app(&nav, &lb_mock, &dir, settings(&urls));
    runner::run_once(&app, &Forced::default(), true)
        .await
        .unwrap();

    // Only m1 is asked for: `other` isn't fetched again (expect(1) above),
    // and m1 runs even though it's finished and unchanged.
    let forced = Forced {
        urls: [lb::playlist_url("m1")].into(),
        ..Forced::default()
    };
    runner::run_once(&app, &forced, false).await.unwrap();

    let snap = app.runner.snapshot();
    let history = snap["playlists"][lb::playlist_url("m1")]["history"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(history.len(), 2, "{snap}");
    assert_eq!(
        (history[0]["forced"].clone(), history[1]["forced"].clone()),
        (json!(false), json!(true))
    );
    assert_eq!(
        snap["playlists"][lb::playlist_url("other")]["history"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A settings fix made partway through a round (e.g. a corrected slskd API
/// key) must reach the next playlist, not wait for the next round.
#[tokio::test]
async fn settings_changed_mid_round_apply_to_the_next_playlist() {
    let (nav, lb_mock) = (navidrome().await, listenbrainz().await);
    let dir = temp_dir("midround");
    let settings_file = dir.join("jspf-sync.json");
    let urls = [
        "https://listenbrainz.org/playlist/first",
        "https://listenbrainz.org/playlist/m1",
    ];
    // Fetching the first playlist stands in for the user saving new settings
    // while the round runs. Dropping the API key makes the change visible.
    let file = settings_file.clone();
    let changed = json!({"slskd_url": "http://slskd.invalid", "slskd_downloads_dir": "dl", "playlist_urls": urls});
    Mock::given(path("/1/playlist/first"))
        .respond_with(move |_: &wiremock::Request| {
            std::fs::write(&file, changed.to_string()).unwrap();
            ResponseTemplate::new(404)
        })
        .mount(&lb_mock)
        .await;
    let app = app(&nav, &lb_mock, &dir, settings(&urls));

    runner::run_once(&app, &Forced::default(), true)
        .await
        .unwrap();

    let snap = app.runner.snapshot();
    let err = snap["playlists"][lb::playlist_url("m1")]["error"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        err.contains("slskd_api_key"),
        "second playlist should use the re-read settings: {snap}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_failing_playlist_is_recorded_and_unfinished_setup_stops_the_round() {
    let (nav, lb_mock) = (navidrome().await, listenbrainz().await);
    let dir = temp_dir("fail");
    let app = app(
        &nav,
        &lb_mock,
        &dir,
        settings(&["https://listenbrainz.org/playlist/missing"]),
    );
    runner::run_once(&app, &Forced::default(), true)
        .await
        .unwrap();
    let snap = app.runner.snapshot();
    let err = snap["playlists"][lb::playlist_url("missing")]["error"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(err.contains("404"), "{err}");

    let unfinished = self::app(&nav, &lb_mock, &dir, json!({"slskd_url": "http://slskd"}));
    let err = runner::run_once(&unfinished, &Forced::default(), true)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("slskd_api_key"), "{err}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn page_api_saves_to_the_settings_file_and_reports_runs() {
    let (nav, lb_mock) = (navidrome().await, listenbrainz().await);
    let dir = temp_dir("api");
    let app = app(&nav, &lb_mock, &dir, json!({}));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router(app)).await.unwrap() });
    let client = reqwest::Client::new();
    let get = |p: &str| {
        client
            .get(format!("{base}{p}"))
            .header(TOKEN_HEADER, TOKEN)
            .send()
    };

    let status: Value = get("/api/status").await.unwrap().json().await.unwrap();
    assert_eq!(status["connected"], true);
    assert!(status["settings_file"]
        .as_str()
        .unwrap()
        .ends_with("jspf-sync.json"));
    assert_eq!(status["missing"], json!(["slskd_url", "slskd_api_key"]));

    let saved = client
        .put(format!("{base}/api/settings"))
        .header(TOKEN_HEADER, TOKEN)
        .json(&json!({"slskd_url": "http://slskd/", "slskd_api_key": "pw", "slskd_downloads_dir": "/dl", "sync_every_minutes": 30, "max_parallel": 2}))
        .send()
        .await
        .unwrap();
    assert!(
        saved.status().is_success(),
        "{}",
        saved.text().await.unwrap()
    );
    let file: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("jspf-sync.json")).unwrap())
            .unwrap();
    assert_eq!(file["slskd_url"], "http://slskd");
    assert_eq!(file["sync_every_minutes"], 30);
    assert_eq!(file["max_parallel"], 2);

    let picked = client
        .post(format!("{base}/api/selection"))
        .header(TOKEN_HEADER, TOKEN)
        .json(&json!({"urls": ["https://listenbrainz.org/playlist/m1"]}))
        .send()
        .await
        .unwrap();
    assert!(picked.status().is_success());
    let file: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("jspf-sync.json")).unwrap())
            .unwrap();
    assert_eq!(
        file["playlist_urls"],
        json!(["https://listenbrainz.org/playlist/m1"])
    );
    assert_eq!(
        file["slskd_api_key"], "pw",
        "picking playlists keeps the other settings"
    );

    let lists: Value = get("/api/playlists").await.unwrap().json().await.unwrap();
    assert_eq!(lists["owner"], "alice");
    assert_eq!(lists["choices"][0]["selected"], true);

    let mut report = Store::default();
    report.playlists.insert(
        "https://x/a.jspf".into(),
        PlaylistMissing {
            title: "A".into(),
            checked_at: 5,
            total: 2,
            tracks: vec![MissingTrack {
                position: 2,
                artist: "Bob".into(),
                title: "Beta".into(),
                album: None,
                mbid: None,
                reason: Reason::NeedsManual,
                detail: "low score".into(),
                beets: None,
            }],
        },
    );
    report.save(&dir.join("missing.json")).unwrap();
    let missing: Value = get("/api/missing").await.unwrap().json().await.unwrap();
    assert!(missing["now"].as_u64().unwrap() > 5);
    let track = &missing["playlists"]["https://x/a.jspf"]["tracks"][0];
    assert_eq!(
        (track["title"].as_str(), track["reason"].as_str()),
        (Some("Beta"), Some("needs_manual"))
    );

    let runs: Value = get("/api/runs").await.unwrap().json().await.unwrap();
    assert_eq!(runs["running"], false);
    let queued = client
        .post(format!("{base}/api/sync"))
        .header(TOKEN_HEADER, TOKEN)
        .send()
        .await
        .unwrap();
    assert!(queued.status().is_success());
    let retry = client
        .post(format!("{base}/api/sync"))
        .header(TOKEN_HEADER, TOKEN)
        .json(&serde_json::json!({ "url": "https://x/a.jspf" }))
        .send()
        .await
        .unwrap();
    assert!(retry.status().is_success());
    let unknown = client
        .post(format!("{base}/api/sync"))
        .header(TOKEN_HEADER, TOKEN)
        .json(&serde_json::json!({ "url": "https://x/never-seen.jspf", "position": 1 }))
        .send()
        .await
        .unwrap();
    assert!(
        !unknown.status().is_success(),
        "only known playlists can be synced from the page"
    );
    let track = client
        .post(format!("{base}/api/sync"))
        .header(TOKEN_HEADER, TOKEN)
        .json(&serde_json::json!({ "url": "https://x/a.jspf", "position": 2 }))
        .send()
        .await
        .unwrap();
    assert!(track.status().is_success());
    let bad = client
        .post(format!("{base}/api/sync"))
        .header(TOKEN_HEADER, TOKEN)
        .json(&serde_json::json!({ "url": "https://x/a.jspf", "position": 0 }))
        .send()
        .await
        .unwrap();
    assert!(!bad.status().is_success(), "positions start at 1");
    assert!(
        !get("/api/users").await.unwrap().status().is_success(),
        "no owner picker standalone"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Fake `beet`: answers `version` and `config`, `ls` with `ls-out` (until
/// an `update` drops it), and for import either "moves" every file under
/// `dl/` or `review/` (deletes it and drops an `imported` marker) or, in
/// `skip` mode, logs them as unmatched. Each import's config is copied to
/// `last-config.yaml`.
const FAKE_BEET: &str = r#"#!/bin/sh
dir=$(dirname "$0")
mode=$(cat "$dir/mode" 2>/dev/null)
log=""; prev=""; cfg=""
for a in "$@"; do
  [ "$prev" = "-l" ] && log="$a"
  [ "$prev" = "-c" ] && cfg="$a"
  prev="$a"
done
case " $* " in
  *" version "*) echo "beets version 2.11.0"; exit 0 ;;
  *" config "*) exit 0 ;;
  *" ls "*) [ -f "$dir/updated" ] || cat "$dir/ls-out" 2>/dev/null; exit 0 ;;
  *" update "*) echo "$@" >> "$dir/update.log"; touch "$dir/updated"; exit 0 ;;
esac
cp "$cfg" "$dir/last-config.yaml" 2>/dev/null
for a in "$@"; do
  case "$a" in
    */dl/*|*/review/*)
      if [ "$mode" = "skip" ]; then echo "skip $a" >> "$log"; elif [ -f "$a/item.json" ]; then rm -f "$a"/*.mp3; else rm -rf "$a"; touch "$dir/imported"; fi ;;
  esac
done
exit 0
"#;

/// Write the fake beet into `dir` in `mode` and return its path.
fn fake_beet(dir: &Path, mode: &str) -> PathBuf {
    let bin = dir.join("beet");
    std::fs::write(&bin, FAKE_BEET).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(dir.join("mode"), mode).unwrap();
    local_beets_config(&dir.join("beets.yaml"));
    bin
}

/// Write the default beets config at `path` with the library db kept beside it,
/// so tests never create folders under the real ~/.config.
fn local_beets_config(path: &Path) {
    jspf_sync::beets::ensure_config(path).unwrap();
    let yaml = std::fs::read_to_string(path).unwrap();
    let yaml = yaml.replace(
        "library: ~/.config/jspf-sync/beets-library.db",
        "library: db/library.db",
    );
    assert!(
        yaml.contains("library: db/library.db"),
        "default config changed; update the test"
    );
    std::fs::write(path, yaml).unwrap();
}

/// slskd that's logged in, finds `remote` from peer `bob` for any search,
/// and reports its transfer finished.
async fn slskd(remote: &str) -> MockServer {
    let ms = MockServer::start().await;
    Mock::given(path("/api/v0/application"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"server": {"isConnected": true, "isLoggedIn": true}})),
        )
        .mount(&ms)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v0/searches"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "s1"})))
        .mount(&ms)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v0/searches/s1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"id": "s1", "isComplete": true})),
        )
        .mount(&ms)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v0/searches/s1/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"username": "bob", "hasFreeUploadSlot": true, "files": [{"filename": remote, "size": 10}]}
        ])))
        .mount(&ms)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/api/v0/searches/s1"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&ms)
        .await;
    // The pre-enqueue snapshot finds nothing; later polls see the finished transfer.
    Mock::given(method("GET"))
        .and(path("/api/v0/transfers/downloads/bob"))
        .respond_with(ResponseTemplate::new(404))
        .up_to_n_times(1)
        .mount(&ms)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v0/transfers/downloads/bob"))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&ms)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v0/transfers/downloads/bob"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "username": "bob",
            "directories": [{"directory": "x", "files": [
                {"id": "t1", "filename": remote, "state": "Completed, Succeeded", "size": 10}
            ]}]
        })))
        .mount(&ms)
        .await;
    ms
}

/// Navidrome with playlist "Mix" (`m2`: Ann - Alpha plus Bob - Beta) where
/// Beta only shows up once the fake beet has imported something.
async fn navidrome_after_import(beet_dir: &Path) -> MockServer {
    let ms = navidrome().await;
    let marker = beet_dir.join("imported");
    Mock::given(path("/rest/search3"))
        .respond_with(move |req: &wiremock::Request| {
            let beta = req.url.query_pairs().any(|(k, v)| k == "query" && v.contains("beta"));
            if beta && marker.exists() {
                ok(json!({"searchResult3": {"song": [{"id": "sBeta", "title": "Beta", "artist": "Bob"}]}}))
            } else {
                ok(json!({"searchResult3": {}}))
            }
        })
        .mount(&ms)
        .await;
    Mock::given(path("/rest/startScan"))
        .respond_with(ok(json!({})))
        .mount(&ms)
        .await;
    Mock::given(path("/rest/getScanStatus"))
        .respond_with(ok(json!({"scanStatus": {"scanning": false}})))
        .mount(&ms)
        .await;
    ms
}

/// ListenBrainz serving playlist `m2` ("Mix": Ann - Alpha, Bob - Beta).
async fn listenbrainz_two() -> MockServer {
    let ms = MockServer::start().await;
    Mock::given(path("/1/playlist/m2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"playlist": {
            "title": "Mix",
            "identifier": "https://listenbrainz.org/playlist/m2",
            "track": [{"title": "Alpha", "creator": "Ann"}, {"title": "Beta", "creator": "Bob", "album": "Best Of"}]
        }})))
        .mount(&ms)
        .await;
    ms
}

/// Settings pointing at the mocked slskd and the fake beet in `dir`.
fn download_settings(slskd: &MockServer, dir: &Path) -> Value {
    json!({
        "slskd_url": slskd.uri(), "slskd_api_key": "k", "slskd_downloads_dir": "dl",
        "beet_bin": dir.join("beet"), "playlist_urls": ["https://listenbrainz.org/playlist/m2"]
    })
}

const REMOTE_BETA: &str = "@@p\\Music\\Bob\\Best Of\\02 - Beta.flac";

#[tokio::test]
async fn downloads_a_missing_track_through_slskd_and_beets() {
    let dir = temp_dir("e2e");
    fake_beet(&dir, "move");
    let (nav, lb_mock, sk) = (
        navidrome_after_import(&dir).await,
        listenbrainz_two().await,
        slskd(REMOTE_BETA).await,
    );
    Mock::given(path("/rest/createPlaylist"))
        .and(query_param("name", "Mix"))
        .and(|req: &wiremock::Request| {
            let ids: Vec<String> = req
                .url
                .query_pairs()
                .filter(|(k, _)| k == "songId")
                .map(|(_, v)| v.into_owned())
                .collect();
            ids == ["sAlpha", "sBeta"]
        })
        .respond_with(ok(json!({"playlist": {"id": "new", "name": "Mix"}})))
        .expect(1)
        .mount(&nav)
        .await;
    // Stand in for slskd writing the finished download.
    let local = dir.join("dl").join("Best Of").join("02 - Beta.flac");
    std::fs::create_dir_all(local.parent().unwrap()).unwrap();
    std::fs::write(&local, b"audio").unwrap();
    let app = app(&nav, &lb_mock, &dir, download_settings(&sk, &dir));

    runner::run_once(&app, &Forced::default(), true)
        .await
        .unwrap();

    let snap = app.runner.snapshot();
    let run = &snap["playlists"][lb::playlist_url("m2")];
    assert_eq!(
        (run["complete"].clone(), run["playlist_id"].clone()),
        (json!(true), json!("new")),
        "{snap}"
    );
    assert!(!local.exists(), "beets moved the download away");
    assert!(
        dir.join("beets.yaml").exists(),
        "default beets config written beside the settings"
    );
    let pending = std::fs::read_to_string(dir.join(".jspf-sync-pending.json")).unwrap();
    assert_eq!(pending.trim(), "{}", "finished requests are forgotten");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn unmatched_downloads_wait_in_review_until_imported_as_is() {
    let dir = temp_dir("review");
    fake_beet(&dir, "skip");
    let (nav, lb_mock, sk) = (
        navidrome_after_import(&dir).await,
        listenbrainz_two().await,
        slskd(REMOTE_BETA).await,
    );
    Mock::given(path("/rest/createPlaylist"))
        .and(query_param("songId", "sAlpha"))
        .respond_with(ok(json!({"playlist": {"id": "new", "name": "Mix"}})))
        .expect(1)
        .mount(&nav)
        .await;
    let local = dir.join("dl").join("Best Of").join("02 - Beta.flac");
    std::fs::create_dir_all(local.parent().unwrap()).unwrap();
    std::fs::write(&local, b"audio").unwrap();
    let app = app(&nav, &lb_mock, &dir, download_settings(&sk, &dir));

    runner::run_once(&app, &Forced::default(), true)
        .await
        .unwrap();
    let report = Store::load(&dir.join("missing.json")).unwrap();
    let track = &report.playlists[&lb::playlist_url("m2")].tracks[0];
    assert_eq!(
        (track.title.as_str(), track.reason),
        ("Beta", Reason::NeedsManual)
    );
    assert!(
        track.detail.contains("no close beets match"),
        "{}",
        track.detail
    );
    assert!(!local.exists(), "moved into the review folder");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router(app)).await.unwrap() });
    let client = reqwest::Client::new();
    let review: Value = client
        .get(format!("{base}/api/review"))
        .header(TOKEN_HEADER, TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let items = review["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{review}");
    assert_eq!(
        (
            items[0]["wanted"]["title"].as_str(),
            items[0]["mode"].as_str()
        ),
        (Some("Beta"), Some("singleton"))
    );
    let id = items[0]["id"].as_str().unwrap().to_string();
    let parked = PathBuf::from(items[0]["files"][0].as_str().unwrap());
    assert!(parked.exists() && parked.starts_with(dir.join("review")));

    std::fs::write(dir.join("mode"), "move").unwrap();
    let resp = client
        .post(format!("{base}/api/review/{id}/as-is"))
        .header(TOKEN_HEADER, TOKEN)
        .send()
        .await
        .unwrap();
    let v: Value = resp.json().await.unwrap();
    assert_eq!(v["result"], "imported", "{v}");
    assert!(
        !parked.exists() && !dir.join("review").join(&id).exists(),
        "files imported and the review item removed"
    );
    let review: Value = client
        .get(format!("{base}/api/review"))
        .header(TOKEN_HEADER, TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(review["items"], json!([]));
    let gone = client
        .post(format!("{base}/api/review/{id}/delete"))
        .header(TOKEN_HEADER, TOKEN)
        .send()
        .await
        .unwrap();
    assert!(!gone.status().is_success(), "already gone");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A review action's reply.
async fn review_post(base: &str, action: &str, body: Value) -> (bool, String) {
    let resp = reqwest::Client::new()
        .post(format!("{base}/api/review/{action}"))
        .header(TOKEN_HEADER, TOKEN)
        .json(&body)
        .send()
        .await
        .unwrap();
    (resp.status().is_success(), resp.text().await.unwrap())
}

#[tokio::test]
async fn use_mbid_retags_an_album_file_and_merges_it() {
    const REL: &str = "30662bce-af0f-3aa1-859d-90a708f1c85a";
    let dir = temp_dir("use-mbid");
    fake_beet(&dir, "skip");
    let (nav, lb_mock) = (navidrome_after_import(&dir).await, MockServer::start().await);
    Mock::given(path(format!("/release/{REL}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": REL, "title": "Black Roses", "date": "1990",
            "artist-credit": [{"name": "Inner Circle"}],
            "media": [{"position": 1, "tracks": [
                {"id": "trk-2", "position": 2, "title": "One Vibe", "recording": {"id": "rec-2"}}
            ]}]
        })))
        .mount(&lb_mock)
        .await;
    let folder = dir.join("review").join("1-abc");
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("02 - One Vibe.mp3");
    let mut frame = vec![0xFF, 0xFB, 0x90, 0x64];
    frame.resize(417, 0);
    let audio = frame.repeat(8);
    std::fs::write(&file, &audio).unwrap();
    let park = |title: &str, rec: &str, file: &Path| {
        let item = json!({"id": "1-abc", "created_at": 1, "mode": "album", "mbid": "old",
            "wanted": {"title": title, "artist": "Inner Circle", "album": "Black Roses",
                       "duration_secs": null, "mbid": rec},
            "files": [file], "reason": "no match"});
        std::fs::write(folder.join("item.json"), item.to_string()).unwrap();
    };
    let app = app(&nav, &lb_mock, &dir, json!({"beet_bin": dir.join("beet")}));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router(app)).await.unwrap() });
    let body = json!({"mbid": REL});

    // A file that isn't a track of the release is named and left alone.
    let odd = folder.join("Unrelated.mp3");
    std::fs::write(&odd, &audio).unwrap();
    park("Unrelated", "other", &odd);
    let (ok, text) = review_post(&base, "1-abc/mbid", body.clone()).await;
    assert!(!ok && text.contains("Unrelated.mp3"), "{text}");
    assert_eq!(std::fs::read(&odd).unwrap(), audio);

    // A file that can't be tagged is never handed to beets.
    std::fs::write(&odd, [0u8; 3000]).unwrap();
    park("One Vibe", "rec-2", &odd);
    let (ok, text) = review_post(&base, "1-abc/mbid", body.clone()).await;
    assert!(!ok, "{text}");
    assert!(!dir.join("last-config.yaml").exists(), "beets import not run");
    std::fs::remove_file(&odd).unwrap();

    // Already on the release: nothing changes, by Use MBID or Retry.
    park("One Vibe", "rec-2", &file);
    std::fs::write(dir.join("ls-out"), "rec-2\n").unwrap();
    let (ok, text) = review_post(&base, "1-abc/mbid", body.clone()).await;
    assert!(ok && text.contains("duplicate"), "{text}");
    assert_eq!(std::fs::read(&file).unwrap(), audio);
    let (_, text) = review_post(&base, "1-abc/retry", json!({})).await;
    assert!(text.contains("duplicate"), "{text}");

    // Another edition under the same name: refused before any change.
    for (row, says) in [("Inner Circle\tother-edition\n", "other-edition"), ("Inner Circle\t\n", "no release id")] {
        std::fs::write(dir.join("ls-out"), row).unwrap();
        let (ok, text) = review_post(&base, "1-abc/mbid", body.clone()).await;
        assert!(!ok && text.contains(says), "{text}");
    }
    assert_eq!(std::fs::read(&file).unwrap(), audio);
    std::fs::remove_file(dir.join("ls-out")).unwrap();

    // beets still refuses: the file is retagged and the id remembered.
    let (ok, _) = review_post(&base, "1-abc/mbid", body.clone()).await;
    assert!(!ok);
    assert!(std::fs::read(&file).unwrap().windows(36).any(|w| w == REL.as_bytes()));
    let item = std::fs::read_to_string(folder.join("item.json")).unwrap();
    assert!(item.contains(REL), "{item}");
    let cfg = std::fs::read_to_string(dir.join("last-config.yaml")).unwrap();
    assert!(cfg.contains("duplicate_action: merge") && cfg.contains("strong_rec_thresh: 1.0"), "{cfg}");

    // Retry then merges into that release too.
    std::fs::write(dir.join("mode"), "move").unwrap();
    let (ok, text) = review_post(&base, "1-abc/retry", json!({})).await;
    assert!(ok && text.contains("imported"), "{text}");
    let cfg = std::fs::read_to_string(dir.join("last-config.yaml")).unwrap();
    assert!(cfg.contains("duplicate_action: merge"), "{cfg}");
    assert!(!folder.exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Forced retry of Beta (track 2 of `m2`) with `mode`.
fn retry_beta(mode: RetryMode) -> Forced {
    let url = lb::playlist_url("m2");
    Forced {
        tracks: [(url.clone(), [2].into())].into(),
        modes: [(url, [(2, mode)].into())].into(),
        ..Forced::default()
    }
}

#[tokio::test]
async fn locate_retry_drops_a_stale_beets_entry_and_marks_it_not_found() {
    let dir = temp_dir("locate-stale");
    fake_beet(&dir, "move");
    // beets' database lists Beta at a file that's gone.
    let gone = dir.join("library").join("Beta.flac");
    std::fs::write(
        dir.join("ls-out"),
        format!("Bob\tBeta\tBest Of\t\t3:00\t5\t{}\n", gone.display()),
    )
    .unwrap();
    let (nav, lb_mock) = (navidrome_after_import(&dir).await, listenbrainz_two().await);
    Mock::given(path("/rest/createPlaylist"))
        .respond_with(ok(json!({"playlist": {"id": "new", "name": "Mix"}})))
        .mount(&nav)
        .await;
    // Locate never downloads, so slskd answers nothing.
    let sk = MockServer::start().await;
    let app = app(&nav, &lb_mock, &dir, download_settings(&sk, &dir));

    runner::run_once(&app, &retry_beta(RetryMode::Locate), false)
        .await
        .unwrap();

    let snap = app.runner.snapshot();
    assert_eq!(
        snap["playlists"][lb::playlist_url("m2")]["error"],
        Value::Null,
        "{snap}"
    );
    let update = std::fs::read_to_string(dir.join("update.log")).unwrap();
    assert!(update.contains("update id:5"), "{update}");
    let report = Store::load(&dir.join("missing.json")).unwrap();
    let track = &report.playlists[&lb::playlist_url("m2")].tracks[0];
    assert_eq!(
        (track.title.as_str(), track.reason),
        ("Beta", Reason::NotFound)
    );
    assert!(track.detail.contains("file was gone"), "{}", track.detail);
    assert!(
        sk.received_requests().await.unwrap().is_empty(),
        "slskd untouched"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn download_retry_fetches_a_track_beets_has_and_replaces_its_copy() {
    let dir = temp_dir("download-replace");
    fake_beet(&dir, "move");
    // beets has Beta on disk, but Navidrome can't find it.
    let here = dir.join("beets.yaml");
    std::fs::write(
        dir.join("ls-out"),
        format!("Bob\tBeta\tBest Of\t\t3:00\t5\t{}\n", here.display()),
    )
    .unwrap();
    let (nav, lb_mock, sk) = (
        navidrome_after_import(&dir).await,
        listenbrainz_two().await,
        slskd(REMOTE_BETA).await,
    );
    Mock::given(path("/rest/createPlaylist"))
        .respond_with(ok(json!({"playlist": {"id": "new", "name": "Mix"}})))
        .mount(&nav)
        .await;
    let local = dir.join("dl").join("Best Of").join("02 - Beta.flac");
    std::fs::create_dir_all(local.parent().unwrap()).unwrap();
    std::fs::write(&local, b"audio").unwrap();
    let app = app(&nav, &lb_mock, &dir, download_settings(&sk, &dir));

    runner::run_once(&app, &retry_beta(RetryMode::Download), false)
        .await
        .unwrap();

    let snap = app.runner.snapshot();
    let run = &snap["playlists"][lb::playlist_url("m2")];
    assert_eq!(run["complete"], json!(true), "{snap}");
    assert!(!local.exists(), "beets imported the download");
    let used = std::fs::read_to_string(dir.join("last-config.yaml")).unwrap();
    assert!(used.contains("duplicate_action: replace"), "{used}");
    assert!(!dir.join("update.log").exists(), "the beets copy was live");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn manual_only_loop_waits_for_a_sync_button() {
    let (nav, lb) = (navidrome().await, MockServer::start().await);
    let dir = std::env::temp_dir().join(format!("jspf-manual-loop-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = settings(&[]);
    s["schedule_enabled"] = json!(false);
    let app = Arc::new(app(&nav, &lb, &dir, s));
    let runner = app.runner.clone();
    tokio::spawn(jspf_sync::runner::run_loop(app));
    let wait = || tokio::time::sleep(std::time::Duration::from_millis(200));
    wait().await;
    runner.wake.notify_one(); // what saving settings does
    wait().await;
    assert!(runner.snapshot()["last_finished_at"].is_null(), "nothing ran");
    runner.force(None);
    let mut snap = runner.snapshot();
    for _ in 0..100 {
        if !snap["last_finished_at"].is_null() {
            break;
        }
        wait().await;
        snap = runner.snapshot();
    }
    assert!(!snap["last_finished_at"].is_null(), "Sync all now runs: {snap}");
    assert!(snap["next_run_at"].is_null(), "and nothing is scheduled");
    std::fs::remove_dir_all(&dir).unwrap();
}
