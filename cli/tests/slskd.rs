//! Integration tests for the slskd client and the download flow, against a
//! local mock slskd.

use jspf_sync::download::{fetch_album, fetch_album_tracks, fetch_track, FetchOpts, FetchResult};
use jspf_sync::jspf::WantedTrack;
use jspf_sync::slskd::{default_downloads_dir, folder_candidates, Slskd};
use jspf_sync_core::slskd_api::File;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wiremock::matchers::{body_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const KEY: &str = "test-key";

/// A fresh, empty directory standing in for slskd's downloads folder.
fn temp_downloads(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("jspf-sync-slskd-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Fetch options with fast polling so tests finish quickly.
fn fast_opts(downloads: PathBuf) -> FetchOpts {
    FetchOpts {
        search_timeout: Duration::from_secs(2),
        download_timeout: Duration::from_secs(2),
        search_poll: Duration::from_millis(10),
        transfer_poll: Duration::from_millis(10),
        ..FetchOpts::new(downloads)
    }
}

/// The track most tests ask for.
fn karma_police() -> WantedTrack {
    WantedTrack {
        title: "Karma Police".into(),
        artist: "Radiohead".into(),
        album: Some("OK Computer".into()),
        duration_secs: Some(264),
        mbid: None,
    }
}

/// Mount a search that completes immediately with `responses`, and expect it
/// to be deleted afterwards.
async fn mount_search(ms: &MockServer, responses: Value, searches: u64) {
    Mock::given(method("POST"))
        .and(path("/api/v0/searches"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"id": "s1", "isComplete": false})),
        )
        .expect(searches)
        .mount(ms)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v0/searches/s1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id": "s1", "isComplete": true, "state": "Completed"})),
        )
        .mount(ms)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v0/searches/s1/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(responses))
        .mount(ms)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/api/v0/searches/s1"))
        .respond_with(ResponseTemplate::new(204))
        .expect(searches)
        .mount(ms)
        .await;
}

/// Make the first transfer list request (the pre-enqueue snapshot) find no
/// transfers. Must be mounted before the peer's other GET mock.
async fn mount_empty_snapshot(ms: &MockServer, user: &str) {
    Mock::given(method("GET"))
        .and(path(format!("/api/v0/transfers/downloads/{user}")))
        .respond_with(ResponseTemplate::new(404))
        .up_to_n_times(1)
        .expect(1)
        .mount(ms)
        .await;
}

/// Mount a peer's enqueue endpoint, an empty snapshot, then a transfer list
/// reporting `state` for `filename`.
async fn mount_peer(ms: &MockServer, user: &str, filename: &str, state: &str, enqueues: u64) {
    mount_empty_snapshot(ms, user).await;
    Mock::given(method("POST"))
        .and(path(format!("/api/v0/transfers/downloads/{user}")))
        .respond_with(ResponseTemplate::new(201))
        .expect(enqueues)
        .mount(ms)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/api/v0/transfers/downloads/{user}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "username": user,
            "directories": [{"directory": "x", "files": [
                {"id": "t1", "filename": filename, "state": state, "bytesTransferred": 10, "percentComplete": 100.0, "size": 10}
            ]}]
        })))
        .mount(ms)
        .await;
}

#[tokio::test]
async fn check_sends_api_key_and_reports_login_state() {
    let ms = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v0/application"))
        .and(header("X-API-Key", KEY))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"server": {"isConnected": true, "isLoggedIn": false}})),
        )
        .expect(1)
        .mount(&ms)
        .await;
    let err = Slskd::new(&ms.uri(), KEY)
        .unwrap()
        .check()
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("not logged in"), "{err:#}");
}

#[tokio::test]
async fn unauthorized_mentions_api_key() {
    let ms = MockServer::start().await;
    Mock::given(path("/api/v0/application"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&ms)
        .await;
    let err = Slskd::new(&ms.uri(), "wrong")
        .unwrap()
        .check()
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("check SLSKD_API_KEY"),
        "{err:#}"
    );
}

#[tokio::test]
async fn forbidden_explains_the_key_role() {
    // A readonly key can read but slskd refuses searches with 403.
    let ms = MockServer::start().await;
    Mock::given(path("/api/v0/searches"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&ms)
        .await;
    let err = Slskd::new(&ms.uri(), KEY)
        .unwrap()
        .search("artist title")
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("role must be readwrite"),
        "{err:#}"
    );
}

#[tokio::test]
async fn other_errors_include_status_and_body() {
    let ms = MockServer::start().await;
    Mock::given(path("/api/v0/searches/s1/responses"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&ms)
        .await;
    let err = Slskd::new(&ms.uri(), KEY)
        .unwrap()
        .responses("s1")
        .await
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("500") && msg.contains("boom"), "{msg}");
}

#[tokio::test]
async fn search_lifecycle_polls_until_complete() {
    let ms = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v0/searches"))
        .and(|req: &Request| {
            let b: Value = serde_json::from_slice(&req.body).unwrap();
            b["searchText"] == "radiohead karma police"
                && b["searchTimeout"] == 15000
                && b["filterResponses"] == true
                && b["id"].as_str().is_some_and(|id| id.len() == 36)
        })
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "s1"})))
        .expect(1)
        .mount(&ms)
        .await;
    // First poll: still running. Later polls: complete.
    Mock::given(method("GET"))
        .and(path("/api/v0/searches/s1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"id": "s1", "isComplete": false})),
        )
        .up_to_n_times(1)
        .expect(1)
        .mount(&ms)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v0/searches/s1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id": "s1", "isComplete": true, "responseCount": 1})),
        )
        .expect(1)
        .mount(&ms)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v0/searches/s1/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"username": "alice", "hasFreeUploadSlot": true, "uploadSpeed": 1000, "queueLength": 0,
             "files": [{"filename": "@@a\\Radiohead\\OK Computer\\06 - Karma Police.flac", "size": 30000000, "length": 264}]}
        ])))
        .mount(&ms)
        .await;

    let client = Slskd::new(&ms.uri(), KEY).unwrap();
    let id = client.search("radiohead karma police").await.unwrap();
    assert_eq!(id, "s1");
    client
        .wait_search(
            &id,
            Instant::now() + Duration::from_secs(2),
            Duration::from_millis(10),
        )
        .await
        .unwrap();
    let responses = client.responses(&id).await.unwrap();
    assert_eq!(responses[0].username, "alice");
    assert_eq!(responses[0].files[0].length, Some(264));
    assert_eq!(responses[0].files[0].bit_rate, None);
}

/// slskd answers 429 while another search start is in flight; the client
/// waits and tries again instead of failing the track.
#[tokio::test]
async fn search_retries_after_429() {
    let ms = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v0/searches"))
        .respond_with(
            ResponseTemplate::new(429)
                .set_body_string("Only one concurrent operation is permitted."),
        )
        .up_to_n_times(2)
        .expect(2)
        .mount(&ms)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v0/searches"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "s1"})))
        .expect(1)
        .mount(&ms)
        .await;

    let client = Slskd::new(&ms.uri(), KEY).unwrap();
    assert_eq!(client.search("radiohead karma police").await.unwrap(), "s1");
}

/// A 429 that never clears is reported with the status after the retries.
#[tokio::test]
async fn search_gives_up_on_persistent_429() {
    let ms = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v0/searches"))
        .respond_with(ResponseTemplate::new(429).set_body_string("busy"))
        .expect(6)
        .mount(&ms)
        .await;

    let client = Slskd::new(&ms.uri(), KEY).unwrap();
    let err = client.search("x").await.unwrap_err().to_string();
    assert!(err.contains("429"), "{err}");
}

#[tokio::test]
async fn enqueue_sends_filename_and_size() {
    let ms = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v0/transfers/downloads/some%20user"))
        .and(body_json(
            json!([{"filename": "@@a\\X\\Y\\01 Song.flac", "size": 1234}]),
        ))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&ms)
        .await;
    let file = File {
        filename: "@@a\\X\\Y\\01 Song.flac".into(),
        size: 1234,
        bit_rate: Some(900),
        ..Default::default()
    };
    Slskd::new(&ms.uri(), KEY)
        .unwrap()
        .enqueue("some user", &[file])
        .await
        .unwrap();
}

#[tokio::test]
async fn fetch_track_downloads_best_candidate() {
    let ms = MockServer::start().await;
    let remote = "@@a\\Music\\Radiohead\\OK Computer\\06 - Karma Police.flac";
    mount_search(
        &ms,
        json!([
            {"username": "mp3peer", "hasFreeUploadSlot": true, "files": [
                {"filename": "@@m\\Radiohead\\OK Computer\\06 - Karma Police.mp3", "size": 9, "bitRate": 320, "length": 264}]},
            {"username": "alice", "hasFreeUploadSlot": true, "files": [{"filename": remote, "size": 10, "length": 264}]}
        ]),
        1,
    )
    .await;
    mount_peer(&ms, "alice", remote, "Completed, Succeeded", 1).await;

    let downloads = temp_downloads("success");
    // Simulate slskd having written the file.
    std::fs::create_dir_all(downloads.join("OK Computer")).unwrap();
    let local = downloads.join("OK Computer").join("06 - Karma Police.flac");
    std::fs::write(&local, b"audio").unwrap();

    let client = Slskd::new(&ms.uri(), KEY).unwrap();
    let result = fetch_track(&client, &karma_police(), &fast_opts(downloads.clone())).await;
    assert_eq!(
        result,
        FetchResult::Downloaded {
            local_paths: vec![local],
            username: "alice".into(),
            remote_files: vec![remote.into()]
        }
    );
    std::fs::remove_dir_all(downloads).unwrap();
}

#[tokio::test]
async fn fetch_track_flags_missing_local_file() {
    let ms = MockServer::start().await;
    let remote = "@@a\\Radiohead\\OK Computer\\06 - Karma Police.flac";
    mount_search(
        &ms,
        json!([{"username": "alice", "files": [{"filename": remote, "size": 10}]}]),
        1,
    )
    .await;
    mount_peer(&ms, "alice", remote, "Completed, Succeeded", 1).await;

    let downloads = temp_downloads("missing");
    let client = Slskd::new(&ms.uri(), KEY).unwrap();
    match fetch_track(&client, &karma_police(), &fast_opts(downloads.clone())).await {
        FetchResult::Failed(msg) => assert!(msg.contains("SLSKD_DOWNLOADS_DIR"), "{msg}"),
        other => panic!("expected Failed, got {other:?}"),
    }
    std::fs::remove_dir_all(downloads).unwrap();
}

#[tokio::test]
async fn failed_transfer_falls_back_to_another_user() {
    let ms = MockServer::start().await;
    let alice_file = "@@a\\Radiohead\\OK Computer\\06 - Karma Police.flac";
    let alice_alt = "@@a\\Backup\\Radiohead\\OK Computer\\06 - Karma Police.flac";
    let bob_file = "@@b\\Radiohead\\OK Computer\\06 Karma Police.flac";
    mount_search(
        &ms,
        json!([
            {"username": "alice", "hasFreeUploadSlot": true, "files": [
                {"filename": alice_file, "size": 10}, {"filename": alice_alt, "size": 10}]},
            {"username": "bob", "hasFreeUploadSlot": false, "files": [{"filename": bob_file, "size": 10}]}
        ]),
        1,
    )
    .await;
    // Alice is tried once (her second copy is skipped), then Bob.
    mount_peer(&ms, "alice", alice_file, "Completed, Rejected", 1).await;
    // Alice's failed transfer is cancelled and removed before moving on.
    Mock::given(method("DELETE"))
        .and(path("/api/v0/transfers/downloads/alice/t1"))
        .and(query_param("remove", "true"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&ms)
        .await;
    mount_peer(&ms, "bob", bob_file, "Completed, Succeeded", 1).await;

    let downloads = temp_downloads("fallback");
    std::fs::create_dir_all(downloads.join("OK Computer")).unwrap();
    std::fs::write(
        downloads.join("OK Computer").join("06 Karma Police.flac"),
        b"audio",
    )
    .unwrap();

    let client = Slskd::new(&ms.uri(), KEY).unwrap();
    match fetch_track(&client, &karma_police(), &fast_opts(downloads.clone())).await {
        FetchResult::Downloaded { username, .. } => assert_eq!(username, "bob"),
        other => panic!("expected Downloaded, got {other:?}"),
    }
    std::fs::remove_dir_all(downloads).unwrap();
}

#[tokio::test]
async fn no_results_after_every_query() {
    let ms = MockServer::start().await;
    // Both queries ("artist title", then "title") come back empty.
    mount_search(&ms, json!([]), 2).await;
    let client = Slskd::new(&ms.uri(), KEY).unwrap();
    let result = fetch_track(
        &client,
        &karma_police(),
        &fast_opts(PathBuf::from("/nonexistent")),
    )
    .await;
    assert_eq!(result, FetchResult::NoResults);
}

#[tokio::test]
async fn fetch_album_downloads_whole_folder() {
    let ms = MockServer::start().await;
    let dir = "@@a\\Music\\Radiohead\\OK Computer";
    mount_search(
        &ms,
        json!([{"username": "alice", "hasFreeUploadSlot": true, "files": [
            {"filename": format!("{dir}\\01 Airbag.flac"), "size": 10},
            {"filename": format!("{dir}\\02 Paranoid Android.flac"), "size": 10},
            {"filename": format!("{dir}\\folder.jpg"), "size": 1}
        ]}]),
        1,
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/api/v0/transfers/downloads/alice"))
        .and(body_json(json!([
            {"filename": format!("{dir}\\01 Airbag.flac"), "size": 10},
            {"filename": format!("{dir}\\02 Paranoid Android.flac"), "size": 10}
        ])))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&ms)
        .await;
    mount_empty_snapshot(&ms, "alice").await;
    let done = |name: &str| json!({"id": name, "filename": format!("{dir}\\{name}"), "state": "Completed, Succeeded", "size": 10});
    Mock::given(method("GET"))
        .and(path("/api/v0/transfers/downloads/alice"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"username": "alice", "directories": [
            {"directory": dir, "files": [done("01 Airbag.flac"), done("02 Paranoid Android.flac")]}
        ]})))
        .mount(&ms)
        .await;

    let downloads = temp_downloads("album");
    let album_dir = downloads.join("OK Computer");
    std::fs::create_dir_all(&album_dir).unwrap();
    std::fs::write(album_dir.join("01 Airbag.flac"), b"a").unwrap();
    std::fs::write(album_dir.join("02 Paranoid Android.flac"), b"b").unwrap();

    let client = Slskd::new(&ms.uri(), KEY).unwrap();
    match fetch_album(&client, &karma_police(), &fast_opts(downloads.clone())).await {
        FetchResult::Downloaded { local_paths, .. } => assert_eq!(local_paths.len(), 2),
        other => panic!("expected Downloaded, got {other:?}"),
    }
    std::fs::remove_dir_all(downloads).unwrap();
}

/// A transfer record for `filename` as slskd lists it.
fn transfer(id: &str, filename: &str, state: &str) -> Value {
    json!({"id": id, "filename": filename, "state": state, "bytesTransferred": 0, "percentComplete": 0.0, "size": 10})
}

#[tokio::test]
async fn old_failed_record_is_not_mistaken_for_the_new_attempt() {
    let ms = MockServer::start().await;
    let remote = "@@a\\Radiohead\\OK Computer\\06 - Karma Police.flac";
    mount_search(
        &ms,
        json!([{"username": "alice", "files": [{"filename": remote, "size": 10}]}]),
        1,
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/api/v0/transfers/downloads/alice"))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&ms)
        .await;
    // Snapshot: only a failed record from an earlier run.
    let list = |files: Vec<Value>| json!({"username": "alice", "directories": [{"directory": "x", "files": files}]});
    Mock::given(method("GET"))
        .and(path("/api/v0/transfers/downloads/alice"))
        .respond_with(ResponseTemplate::new(200).set_body_json(list(vec![transfer(
            "old",
            remote,
            "Completed, Errored",
        )])))
        .up_to_n_times(1)
        .expect(1)
        .mount(&ms)
        .await;
    // After enqueue: the old record is still listed next to the new, finished one.
    Mock::given(method("GET"))
        .and(path("/api/v0/transfers/downloads/alice"))
        .respond_with(ResponseTemplate::new(200).set_body_json(list(vec![
            transfer("old", remote, "Completed, Errored"),
            transfer("new", remote, "Completed, Succeeded"),
        ])))
        .mount(&ms)
        .await;

    let downloads = temp_downloads("stale");
    std::fs::create_dir_all(downloads.join("OK Computer")).unwrap();
    std::fs::write(
        downloads.join("OK Computer").join("06 - Karma Police.flac"),
        b"audio",
    )
    .unwrap();

    let client = Slskd::new(&ms.uri(), KEY).unwrap();
    match fetch_track(&client, &karma_police(), &fast_opts(downloads.clone())).await {
        FetchResult::Downloaded { username, .. } => assert_eq!(username, "alice"),
        other => panic!("expected Downloaded, got {other:?}"),
    }
    std::fs::remove_dir_all(downloads).unwrap();
}

#[tokio::test]
async fn timed_out_transfer_is_cancelled_and_removed() {
    let ms = MockServer::start().await;
    let remote = "@@a\\Radiohead\\OK Computer\\06 - Karma Police.flac";
    mount_search(
        &ms,
        json!([{"username": "alice", "files": [{"filename": remote, "size": 10}]}]),
        1,
    )
    .await;
    mount_peer(&ms, "alice", remote, "Queued, Remotely", 1).await;
    Mock::given(method("DELETE"))
        .and(path("/api/v0/transfers/downloads/alice/t1"))
        .and(query_param("remove", "true"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&ms)
        .await;

    let client = Slskd::new(&ms.uri(), KEY).unwrap();
    let opts = FetchOpts {
        download_timeout: Duration::from_millis(100),
        ..fast_opts(PathBuf::from("/nonexistent"))
    };
    match fetch_track(&client, &karma_police(), &opts).await {
        FetchResult::Failed(msg) => assert!(msg.contains("timed out"), "{msg}"),
        other => panic!("expected Failed, got {other:?}"),
    }
}

#[tokio::test]
async fn overall_deadline_cancels_in_flight_transfers() {
    let ms = MockServer::start().await;
    let remote = "@@a\\Radiohead\\OK Computer\\06 - Karma Police.flac";
    mount_search(
        &ms,
        json!([{"username": "alice", "files": [{"filename": remote, "size": 10}]}]),
        1,
    )
    .await;
    mount_peer(&ms, "alice", remote, "Queued, Remotely", 1).await;
    Mock::given(method("DELETE"))
        .and(path("/api/v0/transfers/downloads/alice/t1"))
        .and(query_param("remove", "true"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&ms)
        .await;

    let client = Slskd::new(&ms.uri(), KEY).unwrap();
    // The per-attempt timeout is far away; only the overall deadline can end this.
    let opts = FetchOpts {
        download_timeout: Duration::from_secs(60),
        deadline: Some(Instant::now() + Duration::from_millis(300)),
        ..fast_opts(PathBuf::from("/nonexistent"))
    };
    let started = Instant::now();
    match fetch_track(&client, &karma_police(), &opts).await {
        FetchResult::Failed(msg) => assert!(msg.contains("overall deadline"), "{msg}"),
        other => panic!("expected Failed, got {other:?}"),
    }
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn downloads_dir_is_read_from_options() {
    let ms = MockServer::start().await;
    Mock::given(path("/api/v0/options"))
        .and(header("x-api-key", KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"directories": {"downloads": " /app/downloads ", "incomplete": "/app/incomplete"}})))
        .mount(&ms)
        .await;
    let dir = Slskd::new(&ms.uri(), KEY)
        .unwrap()
        .downloads_dir()
        .await
        .unwrap();
    assert_eq!(dir.as_deref(), Some("/app/downloads"));
}

#[test]
fn folder_candidates_put_existing_folders_first() {
    let home = temp_downloads("cand-home");
    let default = home.join(".local/share/slskd/downloads");
    std::fs::create_dir_all(&default).unwrap();
    let reported_here = temp_downloads("cand-reported");

    // Reported and present here: it comes first, then slskd's default folder.
    let c = folder_candidates(Some(reported_here.to_str().unwrap()), Some(&home));
    assert_eq!(
        c.iter().map(|c| c.path.clone()).collect::<Vec<_>>(),
        vec![reported_here.clone(), default.clone()]
    );
    assert!(c.iter().all(|c| c.exists));

    // Reported but only inside slskd's Docker container: listed last, marked missing.
    let c = folder_candidates(Some("/app/downloads"), Some(&home));
    assert_eq!(c[0].path, default);
    assert_eq!(
        (c[1].path.clone(), c[1].exists),
        (PathBuf::from("/app/downloads"), false)
    );

    // Nothing reported and no default folder: no candidates.
    assert!(folder_candidates(None, Some(&reported_here.join("nope"))).is_empty());
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&reported_here);
}

#[tokio::test]
async fn default_downloads_dir_uses_the_reported_folder_when_it_exists() {
    let dl = temp_downloads("default-dl");
    let ms = MockServer::start().await;
    Mock::given(path("/api/v0/options"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"directories": {"downloads": dl}})),
        )
        .mount(&ms)
        .await;
    let got = default_downloads_dir(&Slskd::new(&ms.uri(), KEY).unwrap())
        .await
        .unwrap();
    assert_eq!(got, dl);
    let _ = std::fs::remove_dir_all(&dl);
}

#[tokio::test]
async fn default_downloads_dir_explains_a_folder_missing_here() {
    let ms = MockServer::start().await;
    Mock::given(path("/api/v0/options"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"directories": {"downloads": "/no/such/slskd/downloads"}})),
        )
        .mount(&ms)
        .await;
    let err = default_downloads_dir(&Slskd::new(&ms.uri(), KEY).unwrap()).await;
    // Unless this machine happens to have slskd's default folder in $HOME.
    if let Err(e) = err {
        let msg = format!("{e:#}");
        assert!(
            msg.contains("/no/such/slskd/downloads") && msg.contains("SLSKD_DOWNLOADS_DIR"),
            "{msg}"
        );
    }
}

#[tokio::test]
async fn fetch_album_tracks_enqueues_only_the_missing_files() {
    let ms = MockServer::start().await;
    let dir = "@@a\\Music\\Radiohead\\OK Computer";
    mount_search(
        &ms,
        json!([{"username": "alice", "hasFreeUploadSlot": true, "files": [
            {"filename": format!("{dir}\\01 Airbag.flac"), "size": 10},
            {"filename": format!("{dir}\\06 Karma Police.flac"), "size": 10}
        ]}]),
        1,
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/api/v0/transfers/downloads/alice"))
        .and(body_json(
            json!([{"filename": format!("{dir}\\06 Karma Police.flac"), "size": 10}]),
        ))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&ms)
        .await;
    mount_empty_snapshot(&ms, "alice").await;
    Mock::given(method("GET"))
        .and(path("/api/v0/transfers/downloads/alice"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"username": "alice", "directories": [
            {"directory": dir, "files": [{"id": "k", "filename": format!("{dir}\\06 Karma Police.flac"), "state": "Completed, Succeeded", "size": 10}]}
        ]})))
        .mount(&ms)
        .await;

    let downloads = temp_downloads("album-tracks");
    let album_dir = downloads.join("OK Computer");
    std::fs::create_dir_all(&album_dir).unwrap();
    std::fs::write(album_dir.join("06 Karma Police.flac"), b"k").unwrap();

    let client = Slskd::new(&ms.uri(), KEY).unwrap();
    let only = vec![karma_police()];
    match fetch_album_tracks(
        &client,
        &karma_police(),
        &only,
        &fast_opts(downloads.clone()),
    )
    .await
    {
        FetchResult::Downloaded { local_paths, .. } => {
            assert_eq!(local_paths, vec![album_dir.join("06 Karma Police.flac")])
        }
        other => panic!("expected Downloaded, got {other:?}"),
    }
    std::fs::remove_dir_all(downloads).unwrap();
}

/// A `WantedTrack` with a recording id.
fn with_id(mbid: &str) -> WantedTrack {
    WantedTrack { mbid: Some(mbid.into()), ..karma_police() }
}

#[tokio::test]
async fn a_pick_asks_one_peer_for_exactly_its_files_and_reports_progress() {
    use jspf_sync::active::{self, Phase};
    use jspf_sync::download::fetch_picked;
    let ms = MockServer::start().await;
    let remote = "@@a\\OK Computer\\odd name.flac";
    Mock::given(method("POST"))
        .and(path("/api/v0/transfers/downloads/alice"))
        .and(body_json(json!([{"filename": remote, "size": 10}])))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&ms)
        .await;
    mount_empty_snapshot(&ms, "alice").await;
    let transfers = |state: &str, pct: f64| {
        ResponseTemplate::new(200).set_body_json(json!({"username": "alice", "directories": [
            {"directory": "x", "files": [{"id": "t", "filename": remote, "state": state, "size": 10, "percentComplete": pct, "averageSpeed": 5.5}]}
        ]}))
    };
    Mock::given(method("GET"))
        .and(path("/api/v0/transfers/downloads/alice"))
        .respond_with(transfers("InProgress", 40.0))
        .up_to_n_times(20)
        .mount(&ms)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v0/transfers/downloads/alice"))
        .respond_with(transfers("Completed, Succeeded", 100.0))
        .mount(&ms)
        .await;
    let downloads = temp_downloads("pick");
    std::fs::create_dir_all(downloads.join("OK Computer")).unwrap();
    std::fs::write(downloads.join("OK Computer/odd name.flac"), b"x").unwrap();

    let label = "pick-progress-test";
    let listed = || active::list().into_iter().find(|a| a.label == label);
    let entry = active::start(label, Some("rel"), &[]);
    let opts = fast_opts(downloads.clone()).tracked(&entry);
    let client = Slskd::new(&ms.uri(), KEY).unwrap();
    let files = [File { filename: remote.into(), size: 10, ..File::default() }];
    let recs = ["REC".to_string()];
    let fetch = fetch_picked(&client, "alice", &files, &recs, &opts);
    let watch = async {
        loop {
            if let Some(a) = listed().filter(|a| a.phase == Phase::Downloading) {
                break a;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let (result, seen) = tokio::join!(fetch, watch);
    assert!(matches!(result, FetchResult::Downloaded { .. }), "{result:?}");
    assert_eq!(seen.peer.as_deref(), Some("alice"));
    assert_eq!(seen.files[0].recording.as_deref(), Some("rec"));
    assert_eq!((seen.files[0].percent, seen.files[0].speed), (40.0, 5.5));
    drop(opts);
    drop(entry);
    assert!(listed().is_none());

    let bad = [File { filename: "a\\..\\x".into(), ..File::default() }];
    let r = fetch_picked(&client, "alice", &bad, &recs, &fast_opts(downloads.clone())).await;
    assert!(matches!(r, FetchResult::Failed(why) if why.contains("unsafe")));
    std::fs::remove_dir_all(downloads).unwrap();
}

#[tokio::test]
async fn a_dropped_fetch_stops_being_listed() {
    use jspf_sync::active;
    let ms = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v0/searches"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "s1"})).set_delay(Duration::from_secs(5)))
        .mount(&ms)
        .await;
    let label = "dropped-fetch-test";
    let client = Slskd::new(&ms.uri(), KEY).unwrap();
    let wanted = with_id("R");
    let run = async {
        let entry = active::start(label, None, std::slice::from_ref(&wanted));
        fetch_track(&client, &wanted, &fast_opts(temp_downloads("dropped")).tracked(&entry)).await
    };
    let listed = || active::list().into_iter().find(|a| a.label == label);
    {
        let mut run = std::pin::pin!(run);
        let out = tokio::time::timeout(Duration::from_millis(50), &mut run).await;
        assert!(out.is_err());
        assert_eq!(listed().unwrap().recordings, ["r"]);
    }
    assert!(listed().is_none());
}

#[tokio::test]
async fn a_song_fill_never_enqueues_a_folder() {
    use jspf_sync::albumfill::{self, How, Target, TrackState};
    use jspf_sync::beets::Beets;
    use std::os::unix::fs::PermissionsExt;
    let ms = MockServer::start().await;
    // Only a folder search would match this; the song isn't in it.
    let dir = "@@a\\Radiohead\\OK Computer";
    Mock::given(method("POST"))
        .and(path("/api/v0/searches"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "s1"})))
        .mount(&ms)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v0/searches/s1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "s1", "isComplete": true})))
        .mount(&ms)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v0/searches/s1/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"username": "alice", "hasFreeUploadSlot": true, "files": [{"filename": format!("{dir}\\01 Airbag.flac"), "size": 10}]}
        ])))
        .mount(&ms)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v0/transfers/downloads/alice"))
        .respond_with(ResponseTemplate::new(201))
        .expect(0)
        .mount(&ms)
        .await;
    let downloads = temp_downloads("song-fill");
    let bin = downloads.join("beet");
    std::fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(downloads.join("beets.yaml"), "library: db/library.db\n").unwrap();
    let beets = Beets::with_bin(bin, downloads.join("beets.yaml"));
    let client = Slskd::new(&ms.uri(), KEY).unwrap();
    let fetch = fast_opts(downloads.clone());
    let ctx = albumfill::Ctx { slskd: &client, beets: &beets, fetch: &fetch, review_dir: &downloads };
    let target = Target {
        release_mbid: "rel".into(),
        albumartist: "Radiohead".into(),
        album: "OK Computer".into(),
        tracks: vec![with_id("rec")],
    };
    let states = albumfill::fill_release(&ctx, &target, How::Song, &|_| {}).await;
    assert_eq!(states, vec![TrackState::Missing("not found on Soulseek".into())]);
    std::fs::remove_dir_all(downloads).unwrap();
}

#[tokio::test]
async fn a_pick_is_retagged_and_imported_as_the_chosen_track() {
    use jspf_sync::albumfill::{self, How, Pick, PickedFile, Target, TrackState};
    use jspf_sync::beets::Beets;
    use jspf_sync_core::musicbrainz::{Release, ReleaseTrack};
    use lofty::file::TaggedFileExt;
    use lofty::tag::ItemKey;
    use std::os::unix::fs::PermissionsExt;
    let ms = MockServer::start().await;
    let remote = "@@a\\OK Computer\\odd name.mp3";
    // The other picked file is of a track beets already has, so it isn't asked for.
    Mock::given(method("POST"))
        .and(path("/api/v0/transfers/downloads/alice"))
        .and(body_json(json!([{"filename": remote, "size": 10}])))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&ms)
        .await;
    mount_empty_snapshot(&ms, "alice").await;
    Mock::given(method("GET"))
        .and(path("/api/v0/transfers/downloads/alice"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"username": "alice", "directories": [
            {"directory": "x", "files": [{"id": "t", "filename": remote, "state": "Completed, Succeeded", "size": 10}]}
        ]})))
        .mount(&ms)
        .await;
    let root = temp_downloads("pick-import");
    let downloads = root.join("downloads");
    std::fs::create_dir_all(downloads.join("OK Computer")).unwrap();
    let mut frame = vec![0xFF, 0xFB, 0x90, 0x64];
    frame.resize(417, 0);
    std::fs::write(downloads.join("OK Computer/odd name.mp3"), frame.repeat(4)).unwrap();

    // `import` takes the one staged file; `ls` of items then lists its track.
    let bin = root.join("beet");
    std::fs::write(
        &bin,
        r#"#!/bin/sh
dir=$(dirname "$0")
case " $* " in
  *" import "*) echo "$*" > "$dir/args"; mv "$dir"/downloads/jspf-fill-*/*.mp3 "$dir/library.mp3"; echo rec-2 >> "$dir/have" ;;
  *" ls -a "*) ;;
  *" ls "*) cat "$dir/have" ;;
esac
exit 0
"#,
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(root.join("have"), "rec-1\n").unwrap();
    std::fs::write(root.join("beets.yaml"), "library: db/library.db\nimport:\n  move: true\n").unwrap();
    let beets = Beets::with_bin(bin, root.join("beets.yaml"));
    let client = Slskd::new(&ms.uri(), KEY).unwrap();
    let fetch = fast_opts(downloads.clone());
    let ctx = albumfill::Ctx { slskd: &client, beets: &beets, fetch: &fetch, review_dir: &root };
    let track = |n: u32, title: &str| ReleaseTrack {
        disc: 1,
        position: n,
        title: title.into(),
        artist: "Radiohead".into(),
        recording_mbid: format!("rec-{n}"),
        track_mbid: None,
        length_secs: None,
    };
    let release = Release {
        mbid: "rel".into(),
        title: "OK Computer".into(),
        artist: "Radiohead".into(),
        date: None,
        country: None,
        release_group_mbid: None,
        tracks: vec![track(1, "Airbag"), track(2, "Paranoid Android"), track(3, "Lucky")],
    };
    let target = Target {
        release_mbid: "rel".into(),
        albumartist: "Radiohead".into(),
        album: "OK Computer".into(),
        tracks: ["rec-1", "rec-2", "rec-3"].map(with_id).to_vec(),
    };
    let file = |name: &str, rec: &str| PickedFile {
        file: File { filename: name.into(), size: 10, ..File::default() },
        recording: rec.into(),
    };
    let pick = Pick {
        username: "alice".into(),
        files: vec![file("@@a\\OK Computer\\had.mp3", "rec-1"), file(remote, "REC-2")],
    };
    jspf_sync::history::init(&root.join("history.jsonl")).unwrap();
    let states = jspf_sync::log::SOURCE.scope("album:pick-history".into(), albumfill::fill_release(&ctx, &target, How::Picked(&pick, &release), &|_| {})).await;
    assert_eq!(states[..2], [TrackState::InLibrary, TrackState::InLibrary], "{states:?}");
    assert_eq!(states[2], TrackState::Missing("no file was picked for it".into()));
    let mine = jspf_sync::history::Filter { text: Some("pick-history".into()), ..Default::default() };
    let (past, _) = jspf_sync::history::query(&mine);
    assert_eq!(past.len(), 1, "{past:?}");
    assert_eq!(past[0].outcome, Some(jspf_sync::active::Outcome::Imported));
    assert_eq!(past[0].files[0].imported, Some(true));
    let args = std::fs::read_to_string(root.join("args")).unwrap();
    assert!(args.contains("rel"), "pinned to the release: {args}");
    let tagged = lofty::read_from_path(root.join("library.mp3")).unwrap();
    let tag = tagged.primary_tag().unwrap();
    assert_eq!(tag.get_string(ItemKey::MusicBrainzRecordingId), Some("rec-2"));
    assert_eq!(tag.get_string(ItemKey::TrackTitle), Some("Paranoid Android"));
    std::fs::remove_dir_all(root).unwrap();
}
