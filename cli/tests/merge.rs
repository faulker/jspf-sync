//! A whole album merge with the real `beet` (skipped when it or `ffmpeg`
//! isn't installed), a mock Navidrome and a mock MusicBrainz: files, tags,
//! beets' database, playlists and our own state files afterwards.

use jspf_sync::albummerge::{self, Assign, Choices, Ctx};
use jspf_sync::beets::Beets;
use jspf_sync::config::ServerConfig;
use jspf_sync::decisions::{self, Decisions};
use jspf_sync::navidrome::Navidrome;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const REL: &str = "aaaaaaaa-0000-0000-0000-000000000001";

/// Whether `bin` runs.
fn installed(bin: &str, arg: &str) -> bool {
    Command::new(bin)
        .arg(arg)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Run `beet` in `dir` and return its output.
fn beet(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("beet")
        .arg("-c")
        .arg(dir.join("beets.yaml"))
        .args(args)
        .env("BEETSDIR", dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "beet {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A short MP3 with tags.
fn mp3(file: &Path, title: &str, track: u32, rec: &str, release: &str) {
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut c = Command::new("ffmpeg");
    c.args(["-v", "error", "-f", "lavfi", "-i", "sine", "-t", "1"]);
    for kv in [
        format!("title={title}"),
        "artist=Artist".into(),
        "album_artist=Artist".into(),
        "album=LP".into(),
        "date=2001".into(),
        format!("track={track}"),
        format!("MusicBrainz Album Id={release}"),
        format!("MusicBrainz Release Track Id=stale-{rec}"),
    ] {
        c.arg("-metadata").arg(kv);
    }
    assert!(c.arg(file).status().unwrap().success());
}

/// Two albums: 1 has One and Two, 2 has Two and Three. Both imported by beets.
fn library(name: &str) -> Option<PathBuf> {
    if !installed("beet", "version") || !installed("ffmpeg", "-version") {
        eprintln!("beet or ffmpeg isn't installed; skipping");
        return None;
    }
    let dir = std::env::temp_dir().join(format!("jspf-mergetest-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("lib")).unwrap();
    let dir = dir.canonicalize().unwrap();
    std::fs::write(
        dir.join("beets.yaml"),
        format!(
            "directory: {0}/lib\nlibrary: {0}/l.db\nplugins: [musicbrainz]\nimport: {{move: yes, copy: no, duplicate_action: keep}}\npaths:\n  default: $albumartist/$album%aunique{{}} ($year)/$track $title\n",
            dir.display()
        ),
    )
    .unwrap();
    mp3(&dir.join("in/a/1.mp3"), "One", 1, "r1", REL);
    mp3(&dir.join("in/a/2.mp3"), "Two", 2, "r2", REL);
    mp3(&dir.join("in/b/2.mp3"), "Two", 2, "r2", "");
    mp3(&dir.join("in/b/3.mp3"), "Three", 7, "r3", "");
    for d in ["in/a", "in/b"] {
        beet(&dir, &["import", "-q", "-A", dir.join(d).to_str().unwrap()]);
    }
    Some(dir)
}

/// MusicBrainz with the release's three tracks.
async fn musicbrainz() -> MockServer {
    let ms = MockServer::start().await;
    let t = |n: u32, title: &str| json!({"id": format!("t{n}"), "position": n, "title": title, "length": 1000, "recording": {"id": format!("r{n}")}});
    Mock::given(path(format!("/release/{REL}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": REL, "title": "LP", "artist-credit": [{"name": "Artist"}],
            "media": [{"position": 1, "tracks": [t(1, "One"), t(2, "Two"), t(3, "Three")]}]
        })))
        .mount(&ms)
        .await;
    ms
}

/// Navidrome with one playlist [x, One, Two(b), Two(a), Three, y] and one
/// other user's. After `startScan` songs have new ids; `lost` hides Three.
async fn navidrome(lost: Arc<AtomicBool>) -> (MockServer, Navidrome) {
    let ms = MockServer::start().await;
    let scanned = Arc::new(AtomicBool::new(false));
    let song = |id: &str, title: &str, track: u32| json!({"id": id, "title": title, "artist": "Artist", "album": "LP", "track": track, "duration": 1});
    let other = |id: &str| json!({"id": id, "title": id, "artist": "Z", "album": "Z"});
    Mock::given(wiremock::matchers::any())
        .respond_with(move |req: &Request| {
            let ep = req.url.path().rsplit('/').next().unwrap().to_string();
            let body: Value = match ep.as_str() {
                "startScan" => {
                    scanned.store(true, Ordering::SeqCst);
                    json!({})
                }
                "getScanStatus" => json!({"scanStatus": {"scanning": false}}),
                "getPlaylists" => json!({"playlists": {"playlist": [
                    {"id": "p", "name": "Mix", "owner": "me"},
                    {"id": "q", "name": "Theirs", "owner": "them"}
                ]}}),
                "getPlaylist" if scanned.load(Ordering::SeqCst) => {
                    json!({"playlist": {"id": "p", "entry": [other("x"), other("y")]}})
                }
                "getPlaylist" => json!({"playlist": {"id": "p", "entry": [
                    other("x"), song("o1", "One", 1), song("o2b", "Two", 2),
                    song("o2a", "Two", 2), song("o3", "Three", 7), other("y")
                ]}}),
                "search3" => {
                    let mut songs = vec![song("n1", "One", 1), song("n2", "Two", 2)];
                    if !lost.load(Ordering::SeqCst) {
                        songs.push(song("n3", "Three", 3));
                    }
                    json!({"searchResult3": {"song": songs}})
                }
                "createPlaylist" => json!({}),
                _ => json!({"status": "failed", "error": {"message": "not found"}}),
            };
            let mut inner = json!({"status": "ok"});
            inner
                .as_object_mut()
                .unwrap()
                .extend(body.as_object().unwrap().clone());
            ResponseTemplate::new(200).set_body_json(json!({"subsonic-response": inner}))
        })
        .mount(&ms)
        .await;
    let nav = Navidrome::new(ServerConfig {
        url: ms.uri(),
        user: "me".into(),
        pass: "pw".into(),
    });
    (ms, nav)
}

/// Song ids of each `createPlaylist` call.
async fn writes(ms: &MockServer) -> Vec<Vec<String>> {
    ms.received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path().ends_with("createPlaylist"))
        .map(|r| {
            assert!(r
                .url
                .query_pairs()
                .any(|(k, v)| k == "playlistId" && v == "p"));
            r.url
                .query_pairs()
                .filter(|(k, _)| k == "songId")
                .map(|(_, v)| v.into_owned())
                .collect()
        })
        .collect()
}

/// The plan's suggestions as choices, agreeing to the deletions.
fn accept(p: &albummerge::Plan) -> Choices {
    Choices {
        ids: p.albums.iter().map(|a| a.id).collect(),
        base: p.base,
        fields: BTreeMap::new(),
        items: p
            .items
            .iter()
            .map(|i| Assign {
                id: i.id,
                slot: i.slot,
                keep: i.best,
            })
            .collect(),
        fingerprint: p.fingerprint.clone(),
        delete: p.items.iter().filter(|i| !i.best).count(),
    }
}

/// Every file under `dir`, sorted.
fn files(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                todo.push(p);
            } else {
                out.push(p.strip_prefix(dir).unwrap().to_string_lossy().into_owned());
            }
        }
    }
    out.sort();
    out
}

#[tokio::test]
async fn merges_files_database_playlists_and_state() {
    let Some(dir) = library("full") else { return };
    let mb = musicbrainz().await;
    let lost = Arc::new(AtomicBool::new(true));
    let (ms, nav) = navidrome(lost.clone()).await;
    let beets = Beets::with_bin("beet", dir.join("beets.yaml"));
    let state = dir.join("state.json");
    let http = reqwest::Client::new();
    let mb_base = mb.uri();
    let ctx = Ctx {
        beets: &beets,
        http: &http,
        mb_base: &mb_base,
        nav: Some(&nav),
        state_file: &state,
    };
    Decisions::update(&decisions::path_for(&state), |d| d.answer_same("k", "o3")).unwrap();

    let plan = albummerge::plan(&ctx, &[2, 1], None).await.unwrap();
    assert_eq!(plan.base, 1, "the album with a release is suggested");
    assert!(plan.from_release);
    assert_eq!(plan.slots.len(), 3);
    assert_eq!(plan.playlists.len(), 2);
    assert!(!plan.playlists[1].writable);
    assert_eq!(files(&dir.join("lib")).len(), 4, "planning changes nothing");

    // Stale choices are refused and nothing is written.
    let mut stale = accept(&plan);
    stale.fingerprint = "old".into();
    assert!(albummerge::start(&ctx, &stale).await.is_err());
    assert!(albummerge::load(&albummerge::path_for(&state))
        .unwrap()
        .is_none());

    albummerge::start(&ctx, &accept(&plan)).await.unwrap();
    let err = albummerge::run(&ctx).await.unwrap_err().to_string();
    assert!(err.contains("Three"), "{err}");
    let j = albummerge::load(&albummerge::path_for(&state))
        .unwrap()
        .unwrap();
    assert!(j.files_done && j.error.is_some());
    assert!(
        writes(&ms).await.is_empty(),
        "a playlist with a lost song is left alone"
    );
    assert!(
        albummerge::start(&ctx, &accept(&plan)).await.is_err(),
        "one merge at a time"
    );

    // Files and beets.
    assert_eq!(
        files(&dir.join("lib")),
        [
            "Artist/LP (2001)/01 One.mp3",
            "Artist/LP (2001)/02 Two.mp3",
            "Artist/LP (2001)/03 Three.mp3"
        ]
    );
    assert_eq!(
        beet(&dir, &["ls", "-a", "-f", "$id $mb_albumid"]),
        format!("1 {REL}")
    );
    assert_eq!(
        beet(
            &dir,
            &[
                "ls",
                "-f",
                "$album_id $track/$tracktotal $title $mb_trackid $mb_albumid [$mb_releasetrackid]",
                "track+"
            ]
        ),
        format!(
            "1 01/03 One r1 {REL} [t1]\n1 02/03 Two r2 {REL} [t2]\n1 03/03 Three r3 {REL} [t3]"
        )
    );
    // The tags are in the file too.
    let tag = lofty::read_from_path(dir.join("lib/Artist/LP (2001)/03 Three.mp3")).unwrap();
    use lofty::file::TaggedFileExt;
    let tag = tag.primary_tag().unwrap();
    assert_eq!(
        tag.get_string(lofty::tag::ItemKey::MusicBrainzRecordingId),
        Some("r3")
    );
    assert_eq!(
        tag.get_string(lofty::tag::ItemKey::MusicBrainzReleaseId),
        Some(REL)
    );

    // Navidrome catches up; resuming finishes the playlists.
    lost.store(false, Ordering::SeqCst);
    albummerge::run(&ctx).await.unwrap();
    assert_eq!(writes(&ms).await, [["x", "n1", "n2", "n3", "y"]]);
    let d = Decisions::load(&decisions::path_for(&state)).unwrap();
    assert_eq!(d.get("k").unwrap().same.as_deref(), Some("n3"));
    assert!(albummerge::load(&albummerge::path_for(&state))
        .unwrap()
        .is_none());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn covers_are_kept_or_passed_on_and_titles_are_literal() {
    let Some(dir) = library("covers") else { return };
    let beets = Beets::with_bin("beet", dir.join("beets.yaml"));
    let state = dir.join("state.json");
    let http = reqwest::Client::new();
    let ctx = Ctx {
        beets: &beets,
        http: &http,
        mb_base: "http://127.0.0.1:9",
        nav: None,
        state_file: &state,
    };
    // Only album 2 has a cover. Neither has a release, so tags make the slots.
    let cover = dir.join("lib/Artist/LP [2] (2001)/cover.jpg");
    std::fs::create_dir_all(cover.parent().unwrap()).unwrap();
    let dir2 = beet(&dir, &["ls", "-a", "-f", "$path", "id:2"]);
    let cover = Path::new(&dir2).join("cover.jpg");
    std::fs::write(&cover, "art").unwrap();
    beet(
        &dir,
        &[
            "modify",
            "-a",
            "-y",
            "-W",
            "-M",
            "id:2",
            &format!("artpath={}", cover.display()),
        ],
    );
    beet(&dir, &["modify", "-a", "-y", "-M", "id:1", "mb_albumid="]);
    beet(
        &dir,
        &[
            "modify",
            "-y",
            "-M",
            "id:4",
            "title=Th$$ree $title 100$%upper",
        ],
    );

    let plan = albummerge::plan(&ctx, &[1, 2], Some(1)).await.unwrap();
    assert!(!plan.from_release);
    albummerge::start(&ctx, &accept(&plan)).await.unwrap();
    albummerge::run(&ctx).await.unwrap();
    let left = files(&dir.join("lib"));
    assert!(
        left.iter().any(|f| f == "Artist/LP (2001)/cover.jpg"),
        "{left:?}"
    );
    assert_eq!(left.len(), 4, "{left:?}");
    let titles = beet(&dir, &["ls", "-f", "$title", "id:4"]);
    assert!(titles.contains("Th$ree Three 100%upper"), "{titles}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_cover_shared_with_the_kept_album_survives() {
    let Some(dir) = library("shared") else { return };
    let beets = Beets::with_bin("beet", dir.join("beets.yaml"));
    let state = dir.join("state.json");
    let http = reqwest::Client::new();
    let ctx = Ctx {
        beets: &beets,
        http: &http,
        mb_base: "http://127.0.0.1:9",
        nav: None,
        state_file: &state,
    };
    let cover = Path::new(&beet(&dir, &["ls", "-a", "-f", "$path", "id:1"])).join("cover.jpg");
    std::fs::write(&cover, "art").unwrap();
    for id in ["id:1", "id:2"] {
        beet(
            &dir,
            &[
                "modify",
                "-a",
                "-y",
                "-W",
                "-M",
                id,
                &format!("artpath={}", cover.display()),
            ],
        );
    }
    beet(&dir, &["modify", "-a", "-y", "-M", "id:1", "mb_albumid="]);
    let plan = albummerge::plan(&ctx, &[1, 2], Some(1)).await.unwrap();
    // Drop every file of album 2, so beets would remove it on its own.
    let mut c = accept(&plan);
    for a in c.items.iter_mut() {
        a.keep = plan.items.iter().any(|i| i.id == a.id && i.album_id == 1);
    }
    c.delete = c.items.iter().filter(|a| !a.keep).count();
    albummerge::start(&ctx, &c).await.unwrap();
    albummerge::run(&ctx).await.unwrap();
    assert_eq!(
        files(&dir.join("lib")),
        [
            "Artist/LP (2001)/01 One.mp3",
            "Artist/LP (2001)/02 Two.mp3",
            "Artist/LP (2001)/cover.jpg"
        ]
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_dead_release_is_passed_over_or_falls_back_to_tags() {
    let Some(dir) = library("dead") else { return };
    let beets = Beets::with_bin("beet", dir.join("beets.yaml"));
    let state = dir.join("state.json");
    let http = reqwest::Client::new();
    let dead = "dddddddd-0000-0000-0000-000000000009";
    // Album 1's release is gone; album 2's exists.
    beet(
        &dir,
        &[
            "modify",
            "-a",
            "-y",
            "-M",
            "id:1",
            &format!("mb_albumid={dead}"),
        ],
    );
    beet(
        &dir,
        &[
            "modify",
            "-a",
            "-y",
            "-M",
            "id:2",
            &format!("mb_albumid={REL}"),
        ],
    );
    let mb = musicbrainz().await;
    let mb_base = mb.uri();
    let ctx = Ctx {
        beets: &beets,
        http: &http,
        mb_base: &mb_base,
        nav: None,
        state_file: &state,
    };
    let p = albummerge::plan(&ctx, &[1, 2], None).await.unwrap();
    assert_eq!((p.base, p.from_release, p.dead_release), (2, true, false));
    let chosen = albummerge::plan(&ctx, &[1, 2], Some(1)).await.unwrap();
    assert_eq!(
        (chosen.base, chosen.from_release, chosen.dead_release),
        (1, false, true)
    );
    assert_eq!(chosen.slots.len(), 3, "from the files' own tags");
    assert!(albummerge::plan(&ctx, &[1, 2], Some(9)).await.is_err());

    // Both gone: still mergeable, from tags.
    beet(
        &dir,
        &[
            "modify",
            "-a",
            "-y",
            "-M",
            "id:2",
            &format!("mb_albumid={dead}"),
        ],
    );
    let p = albummerge::plan(&ctx, &[1, 2], None).await.unwrap();
    assert_eq!((p.base, p.dead_release), (1, true));

    // Any other failure is an error, not a dead release.
    let down = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(500))
        .mount(&down)
        .await;
    let down_base = down.uri();
    let ctx = Ctx {
        mb_base: &down_base,
        ..ctx
    };
    assert!(albummerge::plan(&ctx, &[1, 2], Some(1)).await.is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn the_release_is_asked_for_once() {
    let Some(dir) = library("cache") else { return };
    let beets = Beets::with_bin("beet", dir.join("beets.yaml"));
    let state = dir.join("state.json");
    let http = reqwest::Client::new();
    let mb = musicbrainz().await;
    let mb_base = mb.uri();
    let ctx = Ctx {
        beets: &beets,
        http: &http,
        mb_base: &mb_base,
        nav: None,
        state_file: &state,
    };
    let first = albummerge::plan(&ctx, &[1, 2], None).await.unwrap();
    let again = albummerge::plan(&ctx, &[1, 2], None).await.unwrap();
    assert_eq!(
        (&first.slots, &first.fingerprint),
        (&again.slots, &again.fingerprint)
    );
    assert_eq!(mb.received_requests().await.unwrap().len(), 1);
    // A cache that can't be read is ignored.
    std::fs::write(dir.join(albummerge::CACHE_NAME), "broken").unwrap();
    assert!(
        albummerge::plan(&ctx, &[1, 2], None)
            .await
            .unwrap()
            .from_release
    );
    assert_eq!(mb.received_requests().await.unwrap().len(), 2);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn files_that_are_gone_are_never_kept() {
    let Some(dir) = library("gone") else { return };
    let mb = musicbrainz().await;
    let beets = Beets::with_bin("beet", dir.join("beets.yaml"));
    let http = reqwest::Client::new();
    let state = dir.join("state.json");
    let mb_base = mb.uri();
    let ctx = Ctx {
        beets: &beets,
        http: &http,
        mb_base: &mb_base,
        nav: None,
        state_file: &state,
    };
    // Album 2's files are deleted outside beets.
    for p in beet(&dir, &["ls", "-f", "$path", "album_id:2"]).lines() {
        std::fs::remove_file(p).unwrap();
    }
    let p = albummerge::plan(&ctx, &[1, 2], None).await.unwrap();
    assert!(p.items.iter().all(|i| i.best == (i.album_id == 1) && i.on_disk == i.best));
    albummerge::start(&ctx, &accept(&p)).await.unwrap();
    albummerge::run(&ctx).await.unwrap();
    assert_eq!(beet(&dir, &["ls", "-f", "$title", "title+"]), "One\nTwo");
    assert_eq!(beet(&dir, &["ls", "-a", "-f", "$id"]), "1");
    let _ = std::fs::remove_dir_all(&dir);
}
