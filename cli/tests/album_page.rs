//! One album's page against a fake `beet`: what it shows, and that its
//! changes are guarded and undone when they fail.

use jspf_sync::beets::Beets;
use jspf_sync::config::ServerConfig;
use jspf_sync::incomplete::{Area, BusyGuard};
use jspf_sync::runner::Runner;
use jspf_sync::serve::{allowed_hosts, router, App, TOKEN_HEADER};
use jspf_sync::{albummerge, albumpage};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

const REL: &str = "aaaaaaaa-0000-0000-0000-000000000001";

/// The busy slot is shared by the whole process, so these run one at a time.
static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Fake `beet`: answers `ls` for the album and its items in the fields asked
/// for, logs every change to `calls`, and fails commands listed in `fail`.
const SCRIPT: &str = r#"#!/bin/sh
dir=$(dirname "$0")
cmd=$3
fields=""
album=no
query=""
if [ "$cmd" = fields ]; then
  printf 'Item fields:\n  id\n  title\n  artist\n  artists\n  lyrics\n  track\n  path\nAlbum fields:\n  id\nItem flexible attributes:\n  mood\n'
  exit 0
fi
if [ "$cmd" = ls ]; then
  shift 3
  while [ $# -gt 0 ]; do
    case "$1" in -a) album=yes ;; -f) shift; fields=$1 ;; *) query=$1 ;; esac
    shift
  done
  if [ $album = yes ]; then src=albums; else src=items; fi
  awk -v fmt="$fields" -v q="$query" -v src=$src 'BEGIN { FS="=" }
    function flush(  out, k) {
      if (!seen) return
      split(q, p, ":")
      if (q != "" && p[2] != "" && v[p[1]] != p[2]) { delete v; seen=0; return }
      out=fmt
      while (match(out, /\$[a-z_]+/)) {
        k=substr(out, RSTART+1, RLENGTH-1)
        out=substr(out, 1, RSTART-1) v[k] substr(out, RSTART+RLENGTH)
      }
      print out; delete v; seen=0
    }
    /^--/ { flush(); next }
    { i=index($0, "="); v[substr($0, 1, i-1)]=substr($0, i+1); seen=1 }
    END { flush() }' "$dir/$src"
  exit 0
fi
shift 2
echo "$*" >> "$dir/calls"
if [ "$cmd" = remove ] && [ -f "$dir/drop" ]; then : > "$dir/items"; : > "$dir/albums"; fi
grep -qx "$cmd" "$dir/fail" 2>/dev/null && { echo boom >&2; exit 1; }
exit 0
"#;

struct Fixture {
    dir: PathBuf,
    base: String,
    beets: Beets,
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

/// A silent MP3 about `secs` long.
fn mp3(secs: usize) -> Vec<u8> {
    let mut frame = vec![0xFF, 0xFB, 0x90, 0x64];
    frame.resize(417, 0);
    frame.repeat(secs * 39)
}

impl Fixture {
    /// Album 7 has "One" (item 11, on disk); the release also has "Two".
    async fn new(name: &str) -> Self {
        let _lock = ONE.lock().await;
        let dir = std::env::temp_dir().join(format!("jspf-albumpage-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("music")).unwrap();
        let bin = dir.join("beet");
        std::fs::write(&bin, SCRIPT).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(dir.join("beets.yaml"), "library: db/library.db\nplugins: [musicbrainz]\n").unwrap();
        let song = dir.join("music/01 One.mp3");
        std::fs::write(&song, mp3(3)).unwrap();
        std::fs::write(dir.join("albums"), format!("id=7\nalbumartist=Artist\nalbum=Album\nyear=1999\nmb_albumid={REL}\nmb_releasegroupid=\nartpath=\n")).unwrap();
        std::fs::write(dir.join("items"), format!("id=11\nalbum_id=7\ndisc=1\ntrack=1\ntitle=One\nartist=Artist\nalbum=Album\nmb_trackid=rec-1\nlength=0:03\nformat=MP3\nbitrate=128kbps\npath={}\n", song.display())).unwrap();
        let mb = MockServer::start().await;
        Mock::given(path(format!("/release/{REL}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": REL, "title": "Album", "artist-credit": [{"name": "Artist"}],
                "media": [{"position": 1, "tracks": [
                    {"position": 1, "title": "One", "length": 3000, "recording": {"id": "rec-1"}},
                    {"position": 2, "title": "Two", "length": 120000, "recording": {"id": "rec-2"}}
                ]}]
            })))
            .mount(&mb)
            .await;
        let settings_file = dir.join("jspf-sync.json");
        let settings = json!({"slskd_url": "http://127.0.0.1:9", "slskd_api_key": "k", "slskd_downloads_dir": dir.join("music"), "beet_bin": bin});
        std::fs::write(&settings_file, settings.to_string()).unwrap();
        let app = App {
            navidrome: RwLock::new(None::<ServerConfig>),
            settings_file,
            runner: Arc::new(Runner::new(None, dir.join("state.json")).unwrap()),
            lb_base: mb.uri(),
            mb_base: mb.uri(),
            http: reqwest::Client::new(),
            lb_cache: jspf_sync::lbcache::Cache::new(None),
            token: "t".into(),
            allowed_hosts: allowed_hosts("127.0.0.1:0".parse().unwrap(), &[]),
            env_file: None,
            sessions: Default::default(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/api/library/album/7", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _mb = mb;
            axum::serve(listener, router(app)).await.unwrap()
        });
        Self {
            beets: Beets::with_bin(bin, dir.join("beets.yaml")),
            base,
            dir,
            _lock,
        }
    }

    /// Call a path under the album; returns whether it worked, and the body.
    async fn call(&self, what: &str, body: Option<Value>) -> (bool, Value) {
        let http = reqwest::Client::new();
        let url = format!("{}{what}", self.base);
        let req = match body {
            Some(b) => http.post(url).json(&b),
            None => http.get(url),
        };
        let r = req.header(TOKEN_HEADER, "t").send().await.unwrap();
        (r.status().is_success(), r.json().await.unwrap_or(Value::Null))
    }

    /// Wait until no change is running.
    async fn idle(&self) {
        while jspf_sync::incomplete::busy().is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    fn calls(&self) -> String {
        std::fs::read_to_string(self.dir.join("calls")).unwrap_or_default()
    }

    async fn item(&self) -> albummerge::Item {
        albumpage::song(&self.beets, 7, 11).await.unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn shows_existing_and_missing_songs() {
    let f = Fixture::new("show").await;
    let (ok, v) = f.call("", None).await;
    assert!(ok, "{v}");
    let rows = v["album"]["rows"].as_array().unwrap();
    assert_eq!(rows[0]["state"], "have");
    assert_eq!(rows[0]["item"]["id"], 11);
    assert_eq!((&rows[1]["state"], &rows[1]["title"]), (&json!("missing"), &json!("Two")));
}

#[tokio::test]
async fn fetch_works_without_a_scan() {
    let f = Fixture::new("fetch").await;
    let (ok, v) = f.call("/fetch", Some(json!({"track": "rec-2"}))).await;
    assert!(ok, "{v}");
    let cache = std::fs::read_to_string(f.dir.join(".jspf-sync-incomplete.json")).unwrap();
    assert!(cache.contains("rec-2"), "{cache}");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    f.idle().await;
}

#[tokio::test]
async fn tags_refresh_and_wrong_songs() {
    let f = Fixture::new("tags").await;
    let (ok, v) = f.call("/songs/11/tags", Some(json!({"beets": {"title": "New"}}))).await;
    assert!(ok, "{v}");
    f.idle().await;
    assert!(f.calls().contains("modify -y -M -w id:11 title=New"), "{}", f.calls());
    let (ok, v) = f.call("/tags", Some(json!({"album": "Better"}))).await;
    assert!(ok, "{v}");
    f.idle().await;
    assert!(f.calls().contains("modify -a -y -M -W -I id:7 album=Better"), "{}", f.calls());
    assert!(!f.call("/songs/11/tags", Some(json!({"beets": {"path": "/x"}}))).await.0);
    f.idle().await;
    for what in ["tags", "refresh", "delete", "redownload"] {
        let (ok, v) = f.call(&format!("/songs/99/{what}"), Some(json!({"beets": {"title": "x"}}))).await;
        assert!(!ok, "{what}: {v}");
        f.idle().await;
    }
    assert!(!f.calls().contains("id:99"));
    assert!(f.call("/refresh", Some(json!({}))).await.0);
    f.idle().await;
    assert!(f.calls().contains("update album_id:7"));
    // An unmounted drive must not make beets forget the album.
    std::fs::remove_file(f.dir.join("music/01 One.mp3")).unwrap();
    std::fs::remove_file(f.dir.join("calls")).unwrap();
    assert!(!f.call("/refresh", Some(json!({}))).await.0);
    f.idle().await;
    assert_eq!(f.calls(), "");
}

#[tokio::test]
async fn every_tag_of_a_song_can_be_edited() {
    let f = Fixture::new("alltags").await;
    let tags = "/songs/11/tags";
    let (ok, v) = f.call(tags, None).await;
    assert!(ok, "{v}");
    let has = |key: &str, locked: bool| {
        v["beets"].as_array().unwrap().iter().any(|t| t["key"] == key && t["locked"] == locked)
    };
    assert!(has("title", false) && has("path", true), "{v}");
    assert_eq!(v["file_kind"], "ID3v2");

    let edit = json!({
        "beets": {"artist": "Me", "lyrics": "one\ntwo", "mood": "", "my_field": "x"},
        "file": {"TXXX:NOTE": ["a", "b"], "TMOO": ["calm"]},
    });
    let (ok, v) = f.call(tags, Some(edit)).await;
    assert!(ok, "{v}");
    f.idle().await;
    let calls = f.calls();
    assert!(calls.contains("modify -y -M -w id:11 artists=Me artist=Me lyrics=one\ntwo my_field=x mood!"), "{calls}");
    assert!(calls.contains("update id:11") && calls.contains("move -a id:7"), "{calls}");
    let (_, v) = f.call(tags, None).await;
    let note = json!({"key": "TXXX:NOTE", "values": ["a", "b"], "locked": false});
    assert!(v["file"].as_array().unwrap().contains(&note), "{v}");

    // A bad edit of either kind changes nothing.
    std::fs::remove_file(f.dir.join("calls")).unwrap();
    for bad in [
        json!({}),
        json!({"beets": {"title": ""}}),
        json!({"beets": {"track": "abc"}}),
        json!({"beets": {"Bad name": "x"}}),
        json!({"beets": {"title": "x"}, "file": {"nope": ["x"]}}),
    ] {
        assert!(!f.call(tags, Some(bad.clone())).await.0, "{bad}");
        f.idle().await;
    }
    assert_eq!(f.calls(), "");
}

#[tokio::test]
async fn delete_is_guarded() {
    let f = Fixture::new("delete").await;
    let (ok, v) = f.call("/delete", Some(json!({"ids": [11, 12]}))).await;
    assert!(!ok && v["error"].as_str().unwrap().contains("changed"), "{v}");
    f.idle().await;
    let busy = BusyGuard::claim(Area::Incomplete, "testing").unwrap();
    let (ok, v) = f.call("/delete", Some(json!({"ids": [11]}))).await;
    assert!(!ok && v["error"].as_str().unwrap().contains("busy"), "{v}");
    drop(busy);
    assert_eq!(f.calls(), "");
    // A cover another album uses too would go with the last song.
    let albums = std::fs::read_to_string(f.dir.join("albums")).unwrap();
    let shared = albums.replace("artpath=", "artpath=/c.jpg");
    std::fs::write(f.dir.join("albums"), format!("{shared}--\nid=8\nartpath=/c.jpg\n")).unwrap();
    assert!(albumpage::delete(&f.beets, 7, &BTreeSet::from([11]), true).await.is_err());
    std::fs::write(f.dir.join("albums"), albums).unwrap();
    std::fs::write(f.dir.join("drop"), "").unwrap();
    let (ok, v) = f.call("/delete", Some(json!({"ids": [11]}))).await;
    assert!(ok, "{v}");
    assert_eq!(v["album_gone"], true);
    f.idle().await;
    assert_eq!(f.calls(), "remove -d -f id:11\n");
}

#[tokio::test]
async fn albums_are_listed_and_deleted_from_the_list() {
    let f = Fixture::new("bulk").await;
    let (ok, v) = f.call("/../../albums/files", Some(json!({"ids": [7]}))).await;
    assert!(ok, "{v}");
    assert_eq!(v["albums"][0]["items"][0]["id"], 11);
    assert_eq!(v["albums"][0]["items"][0]["on_disk"], true);
    assert!(!f.call("/../../albums/files", Some(json!({"ids": [99]}))).await.0);
    assert!(!f.call("/../../albums/delete", Some(json!({"albums": []}))).await.0);
    let cache = json!({"scanned_at": 1, "albums": [{"album_id": 7, "release_mbid": REL, "release_group_mbid": null, "albumartist": "Artist", "album": "Album", "year": null,
        "missing": [{"disc": 1, "track": 2, "title": "Two", "artist": "Artist", "recording_mbid": "rec-2", "length_secs": 120}]}]});
    std::fs::write(f.dir.join(jspf_sync::incomplete::FILE_NAME), cache.to_string()).unwrap();
    let (ok, _) = f.call("/../../../incomplete/ignore", Some(json!({"ids": [7], "ignored": true}))).await;
    assert!(ok);

    // A stale or unknown album fails by itself; the rest are deleted.
    std::fs::write(f.dir.join("drop"), "").unwrap();
    let body = json!({"albums": [{"id": 99, "ids": [1]}, {"id": 7, "ids": [11, 12]}, {"id": 7, "ids": [11]}]});
    let (ok, v) = f.call("/../../albums/delete", Some(body)).await;
    assert!(ok, "{v}");
    let failed: Vec<bool> = v["results"].as_array().unwrap().iter().map(|r| !r["error"].is_null()).collect();
    assert_eq!(failed, [true, true, false], "{v}");
    assert_eq!(f.calls(), "remove -d -f id:11\n");
    let left = std::fs::read_to_string(f.dir.join(jspf_sync::incomplete::FILE_NAME)).unwrap();
    assert!(!left.contains(REL));
    let ignored = std::fs::read_to_string(f.dir.join(jspf_sync::ignored::FILE_NAME)).unwrap();
    assert_eq!(ignored, "{}", "forgotten with the album");
}

#[tokio::test]
async fn ignored_songs_are_shown_but_not_fetched() {
    let f = Fixture::new("ignore").await;
    // Not in any scan: the release comes from beets.
    let ignore = |body: Value| f.call("/../../../incomplete/ignore", Some(body));
    assert!(!ignore(json!({"ids": [], "ignored": true})).await.0);
    assert!(!ignore(json!({"ids": [7, 8], "track": "rec-2", "ignored": true})).await.0);
    assert!(ignore(json!({"ids": [7], "track": "rec-2", "ignored": true})).await.0);
    let (_, v) = f.call("", None).await;
    assert_eq!(v["album"]["rows"][1]["ignored"], true);
    let (ok, v) = f.call("/fetch", Some(json!({}))).await;
    assert!(!ok && v["error"].as_str().unwrap().contains("ignored"), "{v}");
    // One song the user asks for is still tried, and the failed try is noted.
    let (ok, v) = f.call("/fetch", Some(json!({"track": "rec-2"}))).await;
    assert!(ok, "{v}");
    let path = f.dir.join(jspf_sync::incomplete::FILE_NAME);
    let mut tried = None;
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        tried = jspf_sync::incomplete::load(&path).unwrap().albums.pop();
        if tried.as_ref().is_some_and(|a| a.last_error.is_some()) { break; }
    }
    let tried = tried.unwrap();
    assert_eq!(tried.attempts, 1);
    assert!(tried.last_error.unwrap().contains("slskd"));
    f.idle().await;
    assert!(ignore(json!({"ids": [7], "ignored": false})).await.0);
    let (_, v) = f.call("", None).await;
    assert_eq!(v["album"]["rows"][1]["ignored"], false);
}

#[tokio::test]
async fn changes_wait_for_an_unfinished_merge() {
    let f = Fixture::new("merge").await;
    let journal = json!({"label": "x", "base": 7, "sources": [], "album_set": [], "keep": [], "drop": [], "covers": [], "dirs": [], "navidrome": false, "playlists": [], "songs": {}});
    std::fs::write(f.dir.join(".jspf-sync-merge.json"), journal.to_string()).unwrap();
    for what in ["/refresh", "/songs/11/redownload"] {
        let (ok, v) = f.call(what, Some(json!({}))).await;
        assert!(!ok && v["error"].as_str().unwrap().contains("merge"), "{v}");
    }
}

#[tokio::test]
async fn replacing_a_file_swaps_it_or_puts_the_old_one_back() {
    let f = Fixture::new("replace").await;
    let song = f.dir.join("music/01 One.mp3");
    let old = std::fs::read(&song).unwrap();
    let new = f.dir.join("new.mp3");
    let names = || std::fs::read_dir(f.dir.join("music")).unwrap().count();

    // Not audio, or the wrong length: untouched.
    for bad in [b"not audio".to_vec(), mp3(60)] {
        std::fs::write(&new, bad).unwrap();
        assert!(albumpage::replace_file(&f.beets, &f.item().await, &new).await.is_err());
        assert_eq!(std::fs::read(&song).unwrap(), old);
    }
    // beets fails at either step: the old file comes back.
    std::fs::write(&new, mp3(4)).unwrap();
    for step in ["write", "update"] {
        std::fs::write(f.dir.join("fail"), format!("{step}\n")).unwrap();
        let e = albumpage::replace_file(&f.beets, &f.item().await, &new).await.unwrap_err();
        assert!(format!("{e:#}").contains("the old file was kept"), "{e:#}");
        assert_eq!(std::fs::read(&song).unwrap(), old, "{step}");
        assert_eq!(names(), 1, "{step} left files behind");
    }
    std::fs::remove_file(f.dir.join("fail")).unwrap();
    albumpage::replace_file(&f.beets, &f.item().await, &new).await.unwrap();
    assert_eq!(std::fs::read(&song).unwrap(), mp3(4));
    assert_eq!(names(), 1);
    assert!(f.calls().contains("write -f id:11"));
}

#[tokio::test]
async fn failed_downloads_are_retried_through_their_album() {
    let f = Fixture::new("retry").await;
    let entry = |id: u64, extra: Value| {
        let mut v = json!({"id": id, "label": "Artist - Two", "source": "album:Artist - Album", "release": null, "recordings": [], "started_at": 1,
            "phase": "searching", "peer": null, "files": [], "finished_at": 2, "outcome": "failed", "detail": "not found on Soulseek"});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        format!("{v}\n")
    };
    let file = f.dir.join("history.jsonl");
    let lines = [
        entry(1, json!({"release": REL, "recordings": ["rec-2"]})),
        entry(2, json!({"item": 11})),
        entry(3, json!({"item": 99})),
        entry(4, json!({"release": "gone"})),
    ];
    std::fs::write(&file, lines.concat()).unwrap();
    jspf_sync::history::init(&file).unwrap();
    let root = f.base.trim_end_matches("/api/library/album/7").to_string();
    let retry = |id: u64| {
        let url = format!("{root}/api/downloads/{id}/retry");
        async move {
            let r = reqwest::Client::new().post(url).header(TOKEN_HEADER, "t").send().await.unwrap();
            (r.status().is_success(), r.text().await.unwrap())
        }
    };
    let (ok, text) = retry(1).await;
    assert!(ok, "{text}");
    f.idle().await;
    let cache = jspf_sync::incomplete::load(&f.dir.join(jspf_sync::incomplete::FILE_NAME)).unwrap();
    assert_eq!(cache.albums[0].attempts, 1, "the album page's fetch ran");

    let (ok, text) = retry(2).await;
    assert!(ok, "{text}");
    f.idle().await;
    let mut again = None;
    for _ in 0..50 {
        let (list, _) = jspf_sync::history::query(&Default::default());
        again = list.into_iter().find(|a| a.id > 4 && a.item == Some(11));
        if again.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(again.expect("a new entry").album.unwrap().title, "Album");
    for (id, why) in [(3, "no longer"), (4, "Add page")] {
        let (ok, text) = retry(id).await;
        assert!(!ok && text.contains(why), "{text}");
    }
}
