//! Tests for the beets wrapper using a fake `beet` shell script.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use jspf_sync::beets::*;
use jspf_sync::jspf::WantedTrack;

/// A temp dir holding a fake `beet`, a config and a `work/` folder.
struct Fixture {
    dir: PathBuf,
    beets: Beets,
}

const SCRIPT: &str = r#"#!/bin/sh
dir=$(dirname "$0")
echo "$@" >> "$dir/argv.log"
echo "$BEETSDIR" > "$dir/beetsdir.log"
mode=$(cat "$dir/mode" 2>/dev/null)
log=""; prev=""
for a in "$@"; do
  [ "$prev" = "-l" ] && log="$a"
  [ "$prev" = "-c" ] && cfg="$a"
  prev="$a"
done
cp "$cfg" "$dir/last-config.yaml" 2>/dev/null
case " $* " in
  *" missing "*) cat "$dir/missing-out" 2>/dev/null; exit 0 ;;
  *" ls "*) for q in "$@"; do last="$q"; done
    case "$last" in
      mb_trackid:*) cat "$dir/ls-mbid" 2>/dev/null ;;
      mb_albumid:*) cat "$dir/ls-release" 2>/dev/null ;;
      mb_releasegroupid:*) cat "$dir/ls-group" 2>/dev/null ;;
      *) cat "$dir/ls-artist" 2>/dev/null ;;
    esac; exit 0 ;;
  *" update "*) [ "$mode" = "fail" ] && { echo "database locked" >&2; exit 1; }; exit 0 ;;
  *" remove "*) [ "$mode" = "fail" ] && { echo "no such item" >&2; exit 1; }; exit 0 ;;
  *" version "*) echo "beets version 2.11.0"; echo "plugins: musicbrainz"; exit 0 ;;
  *" config "*) [ "$mode" = "badconfig" ] && { echo "bad yaml thing" >&2; exit 1; }; exit 0 ;;
esac
case "$mode" in
  move) for a in "$@"; do case "$a" in */work/*|*/work) rm -rf "$a" ;; esac; done; exit 0 ;;
  skip) for a in "$@"; do case "$a" in */work/*|*/work) echo "skip $a" >> "$log" ;; esac; done; exit 0 ;;
  dupskip) for a in "$@"; do case "$a" in */work/*|*/work) echo "duplicate-skip $a" >> "$log" ;; esac; done; exit 0 ;;
  dupkeep) for a in "$@"; do case "$a" in */work/*|*/work) echo "duplicate-keep $a" >> "$log"; rm -rf "$a" ;; esac; done; exit 0 ;;
  multi) echo "import started Mon" >> "$log"; echo "skip /elsewhere/x.mp3; $dir/work/a.mp3; $dir/work/b.mp3" >> "$log"; exit 0 ;;
  fail) echo "boom: database locked" >&2; exit 1 ;;
  noop) exit 0 ;;
  convert) for a in "$@"; do case "$a" in */work/*) echo "convert: Encoding $a" >&2; rm -rf "$a" ;; esac; done; exit 0 ;;
  noconvert) for a in "$@"; do case "$a" in */work/*) echo "$a" ; rm -rf "$a" ;; esac; done; exit 0 ;;
esac
exit 3
"#;

impl Fixture {
    /// Build a fixture named `name` in the OS temp dir.
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("jspf-beets-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("work")).unwrap();
        let bin = dir.join("beet");
        std::fs::write(&bin, SCRIPT).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cfg = dir.join("beets.yaml");
        ensure_config(&cfg).unwrap();
        // Keep the library db inside the fixture instead of the default under ~/.config.
        let yaml = std::fs::read_to_string(&cfg).unwrap();
        let yaml = yaml.replace(
            "library: ~/.config/jspf-sync/beets-library.db",
            "library: db/library.db",
        );
        assert!(
            yaml.contains("library: db/library.db"),
            "default config changed; update the fixture"
        );
        std::fs::write(&cfg, yaml).unwrap();
        let beets = Beets::with_bin(bin, cfg);
        Self { dir, beets }
    }

    fn mode(&self, m: &str) {
        std::fs::write(self.dir.join("mode"), m).unwrap();
    }

    /// Create a file under `work/`.
    fn file(&self, name: &str) -> PathBuf {
        let p = self.dir.join("work").join(name);
        std::fs::write(&p, b"x").unwrap();
        p
    }

    fn argv(&self) -> String {
        std::fs::read_to_string(self.dir.join("argv.log")).unwrap_or_default()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn wanted() -> WantedTrack {
    WantedTrack {
        title: "T".into(),
        artist: "A".into(),
        album: None,
        duration_secs: None,
        mbid: None,
    }
}

#[tokio::test]
async fn singleton_import_moves_files() {
    let f = Fixture::new("single");
    f.mode("move");
    let p = f.file("a.mp3");
    let r = f
        .beets
        .import(
            std::slice::from_ref(&p),
            ImportMode::Singleton,
            Some("mbid-123"),
        )
        .await
        .unwrap();
    assert_eq!(r, ImportResult::Imported);
    let argv = f.argv();
    assert!(argv.contains("-c "), "{argv}");
    assert!(argv.contains("import -q -s -S mbid-123 -l "), "{argv}");
    assert!(argv.trim_end().ends_with("a.mp3"), "{argv}");
}

#[tokio::test]
async fn album_import_passes_folder_and_release_mbid() {
    let f = Fixture::new("album");
    f.mode("move");
    let p = f.file("a.mp3");
    let r = f
        .beets
        .import(&[p], ImportMode::Album, Some("rel-9"))
        .await
        .unwrap();
    assert_eq!(r, ImportResult::Imported);
    let argv = f.argv();
    assert!(!argv.contains(" -s "), "{argv}");
    assert!(argv.contains("-S rel-9"), "{argv}");
    assert!(argv.trim_end().ends_with("/work"), "{argv}");
}

#[tokio::test]
async fn no_mbid_means_no_pin() {
    let f = Fixture::new("nopin");
    f.mode("move");
    let p = f.file("a.mp3");
    f.beets
        .import(&[p], ImportMode::Singleton, None)
        .await
        .unwrap();
    assert!(!f.argv().contains(" -S "));
}

#[tokio::test]
async fn skip_log_is_no_match() {
    let f = Fixture::new("skip");
    f.mode("skip");
    let p = f.file("a.mp3");
    let r = f
        .beets
        .import(std::slice::from_ref(&p), ImportMode::Singleton, None)
        .await
        .unwrap();
    assert_eq!(r, ImportResult::NoMatch);
    assert!(p.exists());
}

#[tokio::test]
async fn nonzero_exit_is_failed_with_stderr() {
    let f = Fixture::new("fail");
    f.mode("fail");
    let p = f.file("a.mp3");
    match f
        .beets
        .import(&[p], ImportMode::Singleton, None)
        .await
        .unwrap()
    {
        ImportResult::Failed(msg) => assert!(msg.contains("database locked"), "{msg}"),
        other => panic!("expected Failed, got {other:?}"),
    }
}

#[tokio::test]
async fn exit_zero_with_files_left_is_failed_in_move_mode() {
    let f = Fixture::new("noop");
    f.mode("noop");
    let p = f.file("a.mp3");
    let r = f
        .beets
        .import(&[p], ImportMode::Singleton, None)
        .await
        .unwrap();
    assert!(matches!(r, ImportResult::Failed(_)), "{r:?}");
}

#[tokio::test]
async fn copy_mode_counts_as_imported_without_skip() {
    let f = Fixture::new("copy");
    f.mode("noop");
    let yaml = std::fs::read_to_string(f.dir.join("beets.yaml")).unwrap();
    let mut form = jspf_sync_core::beets_config::read_form(&yaml).unwrap();
    form.transfer = jspf_sync_core::beets_config::Transfer::Copy;
    std::fs::write(
        f.dir.join("beets.yaml"),
        jspf_sync_core::beets_config::apply_form(&yaml, &form).unwrap(),
    )
    .unwrap();
    let p = f.file("a.mp3");
    let r = f
        .beets
        .import(&[p], ImportMode::Singleton, None)
        .await
        .unwrap();
    assert_eq!(r, ImportResult::Imported);
}

#[tokio::test]
async fn as_is_uses_dash_a_and_ignores_mbid() {
    let f = Fixture::new("asis");
    f.mode("move");
    let p = f.file("a.mp3");
    let r = f
        .beets
        .import_as_is(&[p], ImportMode::Singleton)
        .await
        .unwrap();
    assert_eq!(r, ImportResult::Imported);
    let argv = f.argv();
    assert!(argv.contains("import -q -A -s -l "), "{argv}");
    assert!(!argv.contains(" -S "), "{argv}");
}

#[tokio::test]
async fn missing_binary_gives_install_hint() {
    let beets = Beets::with_bin("/nonexistent/beet-xyz", "/tmp/none.yaml");
    let err = beets.version().await.unwrap_err().to_string();
    assert!(
        err.contains("BEET_BIN") && err.contains("pipx install beets"),
        "{err}"
    );
}

#[tokio::test]
async fn version_reads_first_line() {
    let f = Fixture::new("version");
    assert_eq!(f.beets.version().await.unwrap(), "beets version 2.11.0");
}

#[tokio::test]
async fn validate_creates_the_library_db_folder() {
    // beets prompts on stdin when this folder is missing, which fails headless.
    let f = Fixture::new("libdir");
    assert!(!f.dir.join("db").exists());
    f.beets.validate().await.unwrap();
    assert!(f.dir.join("db").is_dir());
    // beets resolves relative paths against BEETSDIR, so it must be the config's folder.
    let beetsdir = std::fs::read_to_string(f.dir.join("beetsdir.log")).unwrap();
    assert_eq!(beetsdir.trim(), f.dir.display().to_string());
}

#[tokio::test]
async fn import_creates_the_library_db_folder() {
    let f = Fixture::new("libdir-import");
    f.mode("move");
    let a = f.file("a.mp3");
    assert_eq!(
        f.beets
            .import(&[a], ImportMode::Singleton, None)
            .await
            .unwrap(),
        ImportResult::Imported
    );
    assert!(f.dir.join("db").is_dir());
}

#[tokio::test]
async fn validate_checks_yaml_then_beets() {
    let f = Fixture::new("validate");
    f.beets.validate().await.unwrap();
    f.mode("badconfig");
    let err = f.beets.validate().await.unwrap_err().to_string();
    assert!(err.contains("bad yaml thing"), "{err}");
    f.mode("");
    std::fs::write(
        f.dir.join("beets.yaml"),
        "import:\n  quiet_fallback: asis\nplugins: [musicbrainz]\n",
    )
    .unwrap();
    let err = format!("{:#}", f.beets.validate().await.unwrap_err());
    assert!(err.contains("quiet_fallback"), "{err}");
}

#[tokio::test]
async fn timeout_is_reported() {
    let f = Fixture::new("timeout");
    let slow = f.dir.join("slow");
    std::fs::write(&slow, "#!/bin/sh\nsleep 5\n").unwrap();
    std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
    let beets = Beets::with_bin(slow, f.dir.join("beets.yaml"))
        .with_timeout(std::time::Duration::from_millis(200));
    let p = f.file("a.mp3");
    let err = beets
        .import(&[p], ImportMode::Singleton, None)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("timed out"), "{err}");
}

#[test]
fn ensure_config_creates_but_never_overwrites() {
    let dir = std::env::temp_dir().join(format!("jspf-beets-test-{}-ensure", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cfg = dir.join("nested/beets.yaml");
    ensure_config(&cfg).unwrap();
    assert!(std::fs::read_to_string(&cfg)
        .unwrap()
        .contains("quiet_fallback: skip"));
    std::fs::write(&cfg, "mine: true\n").unwrap();
    ensure_config(&cfg).unwrap();
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), "mine: true\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn review_move_list_delete() {
    let f = Fixture::new("review");
    let review = f.dir.join("review");
    let a = f.file("a.mp3");
    let b = f.file("b.mp3");
    let item = move_to_review(
        &review,
        &wanted(),
        ImportMode::Singleton,
        Some("m"),
        &[a.clone(), b.clone()],
        "no close match",
        ReviewFor {
            playlist: Some("Weekly Jams"),
            album: None,
        },
    )
    .unwrap();
    assert_eq!(item.playlist.as_deref(), Some("Weekly Jams"));
    assert_eq!(item.album, None);
    assert!(!a.exists() && !b.exists());
    assert_eq!(item.files.len(), 2);
    assert!(item
        .files
        .iter()
        .all(|p| p.exists() && p.starts_with(review.join(&item.id))));
    let listed = list_review(&review).unwrap();
    assert_eq!(listed, vec![item.clone()]);
    assert_eq!(load_review(&review, &item.id).unwrap(), item);
    delete_review(&review, &item.id).unwrap();
    assert!(list_review(&review).unwrap().is_empty());
}

#[test]
fn review_skips_corrupt_entries_and_handles_name_collisions() {
    let f = Fixture::new("review2");
    let review = f.dir.join("review");
    std::fs::create_dir_all(review.join("bad")).unwrap();
    std::fs::write(review.join("bad/item.json"), "{nope").unwrap();
    let sub = f.dir.join("work/sub");
    std::fs::create_dir_all(&sub).unwrap();
    let a = f.file("a.mp3");
    let b = sub.join("a.mp3");
    std::fs::write(&b, b"y").unwrap();
    let item = move_to_review(
        &review,
        &wanted(),
        ImportMode::Album,
        None,
        &[a, b],
        "r",
        ReviewFor {
            playlist: None,
            album: Some("A - LP"),
        },
    )
    .unwrap();
    assert_eq!(item.playlist, None);
    assert_eq!(item.album.as_deref(), Some("A - LP"));
    assert_ne!(item.files[0], item.files[1]);
    assert_eq!(list_review(&review).unwrap().len(), 1);
    assert!(list_review(Path::new("/nonexistent/review-dir"))
        .unwrap()
        .is_empty());
}

/// Items parked before the playlist was recorded still load, with none.
#[test]
fn review_items_without_a_playlist_still_load() {
    let f = Fixture::new("review3");
    let review = f.dir.join("review");
    let a = f.file("a.mp3");
    let item = move_to_review(
        &review,
        &wanted(),
        ImportMode::Singleton,
        None,
        &[a],
        "r",
        ReviewFor {
            playlist: Some("P"),
            album: None,
        },
    )
    .unwrap();
    let path = review.join(&item.id).join("item.json");
    let mut json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    json.as_object_mut().unwrap().remove("playlist");
    std::fs::write(&path, json.to_string()).unwrap();
    let back = load_review(&review, &item.id).unwrap();
    assert_eq!(back.playlist, None);
    assert_eq!(back.album, None);
}

#[test]
fn review_rejects_path_traversal() {
    let review = std::env::temp_dir().join("jspf-beets-never-created");
    for id in ["../x", "a/b", "", "..", "a b", "x\\y"] {
        assert!(review_item_dir(&review, id).is_err(), "{id}");
        assert!(delete_review(&review, id).is_err(), "{id}");
        assert!(load_review(&review, id).is_err(), "{id}");
    }
    assert!(review_item_dir(&review, "1700000000-aB3_x").is_ok());
}

#[tokio::test]
async fn duplicate_skip_is_duplicate_and_leaves_files() {
    let f = Fixture::new("dupskip");
    f.mode("dupskip");
    let p = f.file("a.mp3");
    let r = f
        .beets
        .import(std::slice::from_ref(&p), ImportMode::Singleton, None)
        .await
        .unwrap();
    assert_eq!(r, ImportResult::Duplicate);
    assert!(p.exists());
}

#[tokio::test]
async fn duplicate_keep_counts_as_imported() {
    let f = Fixture::new("dupkeep");
    f.mode("dupkeep");
    let p = f.file("a.mp3");
    let r = f
        .beets
        .import(&[p], ImportMode::Singleton, None)
        .await
        .unwrap();
    assert_eq!(r, ImportResult::Imported);
}

#[tokio::test]
async fn multi_path_log_line_is_split_on_semicolon() {
    let f = Fixture::new("multi");
    f.mode("multi");
    let a = f.file("a.mp3");
    let b = f.file("b.mp3");
    let r = f
        .beets
        .import(&[a, b], ImportMode::Singleton, None)
        .await
        .unwrap();
    assert_eq!(r, ImportResult::NoMatch);
}

#[tokio::test]
async fn log_lines_for_other_paths_are_ignored() {
    let f = Fixture::new("other");
    f.mode("multi");
    let c = f.file("c.mp3");
    // the multi line names a.mp3 and b.mp3 plus /elsewhere, not c.mp3
    let r = f
        .beets
        .import(&[c], ImportMode::Singleton, None)
        .await
        .unwrap();
    assert!(matches!(r, ImportResult::Failed(_)), "{r:?}");
}

#[tokio::test]
async fn candidate_check_reports_plugins_that_did_not_load() {
    use jspf_sync_core::beets_config::Level;
    let f = Fixture::new("cand-plugins");
    // The fake beet reports only musicbrainz as loaded.
    let issues = f
        .beets
        .check_candidate("plugins: [musicbrainz, fetchart]\n")
        .await;
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].level, Level::Warning);
    assert!(issues[0].message.contains("fetchart"), "{issues:?}");
    // beets was pointed at a throwaway library, and the temp copy is gone.
    assert!(f.argv().contains(" -l "), "{}", f.argv());
    let leftovers: Vec<_> = std::fs::read_dir(&f.dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".check-"))
        .collect();
    assert!(leftovers.is_empty());
    assert!(
        !f.dir.join("db").exists(),
        "the check must not create the library folder"
    );
}

#[tokio::test]
async fn candidate_check_reports_beets_rejecting_the_file() {
    use jspf_sync_core::beets_config::Level;
    let f = Fixture::new("cand-bad");
    f.mode("badconfig");
    let issues = f.beets.check_candidate("plugins: [musicbrainz]\n").await;
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!((issues[0].level, issues[0].fixable), (Level::Error, false));
    assert!(issues[0].message.contains("bad yaml thing"), "{issues:?}");
}

#[tokio::test]
async fn candidate_check_without_beet_is_a_warning() {
    use jspf_sync_core::beets_config::Level;
    let f = Fixture::new("cand-nobeet");
    let issues = Beets::with_bin(f.dir.join("no-such-beet"), f.dir.join("beets.yaml"))
        .check_candidate("plugins: [musicbrainz]\n")
        .await;
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].level, Level::Warning);
    assert!(issues[0].message.contains("not found"), "{issues:?}");
}

#[tokio::test]
async fn save_config_backs_up_only_a_replaced_file() {
    let f = Fixture::new("save");
    let cfg = f.dir.join("beets.yaml");
    let before = std::fs::read_to_string(&cfg).unwrap();
    let bin = f.dir.join("beet");

    // Invalid for jspf-sync: refused, nothing written.
    let refused = save_config(&bin, &cfg, "plugins: [fetchart]\n")
        .await
        .unwrap();
    assert!(refused.unwrap_err().contains("musicbrainz"));
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), before);

    // Same text again: no backup.
    let same = save_config(&bin, &cfg, &before).await.unwrap().unwrap();
    assert_eq!(same.backup, None);

    let new = format!("{before}\n# changed\n");
    let saved = save_config(&bin, &cfg, &new).await.unwrap().unwrap();
    assert_eq!(
        saved.backup.as_deref(),
        Some(f.dir.join("beets.yaml.bak").as_path())
    );
    assert_eq!(
        std::fs::read_to_string(f.dir.join("beets.yaml.bak")).unwrap(),
        before
    );
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), new);

    // A brand new file has nothing to back up.
    let fresh = f.dir.join("fresh.yaml");
    let saved = save_config(&bin, &fresh, &before).await.unwrap().unwrap();
    assert_eq!(saved.backup, None);
}

#[test]
fn existing_config_paths_are_checked() {
    let f = Fixture::new("readpath");
    let good = f.dir.join("config.yaml");
    std::fs::write(&good, "plugins: [musicbrainz]\n").unwrap();
    let (yaml, file) = read_existing_config(good.to_str().unwrap()).unwrap();
    assert_eq!((yaml.as_str(), file), ("plugins: [musicbrainz]\n", good));

    let txt = f.dir.join("notes.txt");
    std::fs::write(&txt, "x").unwrap();
    for (path, want) in [
        ("relative/config.yaml", "full path"),
        (txt.to_str().unwrap(), "isn't a .yaml"),
        (f.dir.join("missing.yaml").to_str().unwrap(), "can't read"),
    ] {
        let err = format!("{:#}", read_existing_config(path).unwrap_err());
        assert!(err.contains(want), "{path}: {err}");
    }
}

/// Log lines mentioning `needle`, from the process-wide log.
fn logged(needle: &str) -> Vec<jspf_sync::log::Entry> {
    let filter = jspf_sync::log::Filter {
        text: Some(needle.into()),
        ..Default::default()
    };
    jspf_sync::log::with(|l| l.query(&filter))
}

/// Point the fixture's config at the convert plugin with `auto: yes`.
fn enable_auto_convert(f: &Fixture) {
    let cfg = f.dir.join("beets.yaml");
    let yaml = std::fs::read_to_string(&cfg)
        .unwrap()
        .replace("  - musicbrainz\n", "  - musicbrainz\n  - convert\n");
    std::fs::write(
        &cfg,
        format!("{yaml}convert:\n  auto: yes\n  format: mp3\n"),
    )
    .unwrap();
}

#[tokio::test]
async fn successful_import_logs_beets_output() {
    let f = Fixture::new("convertlog");
    f.mode("convert");
    enable_auto_convert(&f);
    let p = f.file("convertlog-song.flac");
    let r = f
        .beets
        .import(&[p], ImportMode::Singleton, None)
        .await
        .unwrap();
    assert_eq!(r, ImportResult::Imported);
    assert!(logged("convert: Encoding")
        .iter()
        .any(|e| e.msg.contains("convertlog-song.flac")));
    assert!(logged("nothing from the convert plugin")
        .iter()
        .all(|e| !e.msg.contains("convertlog")));
}

#[tokio::test]
async fn warns_when_auto_convert_is_on_but_did_not_run() {
    let f = Fixture::new("noconvert");
    f.mode("noconvert");
    enable_auto_convert(&f);
    let p = f.file("noconvert-song.flac");
    let r = f
        .beets
        .import(&[p], ImportMode::Singleton, None)
        .await
        .unwrap();
    assert_eq!(r, ImportResult::Imported);
    let warn = logged("nothing from the convert plugin");
    assert!(
        warn.iter()
            .any(|e| e.msg.contains("noconvert") && e.level == jspf_sync::log::Level::Warn),
        "{warn:?}"
    );
}

#[test]
fn parse_ls_reads_rows_and_lengths() {
    let rows = parse_ls("A\tT\tLP\tm1\t3:21\nB\tU\t\t\t201.6\n\tno artist\t\t\t\nC\tV\t\t\tbad\n");
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[0],
        LibraryItem {
            artist: "A".into(),
            title: "T".into(),
            album: Some("LP".into()),
            mb_trackid: Some("m1".into()),
            length_secs: Some(201),
            id: None,
            path: None,
        }
    );
    assert_eq!(
        (
            rows[1].album.clone(),
            rows[1].mb_trackid.clone(),
            rows[1].length_secs
        ),
        (None, None, Some(202))
    );
    assert_eq!(rows[2].length_secs, None);
}

#[tokio::test]
async fn lookup_tries_mbid_then_artist() {
    let f = Fixture::new("lookup");
    std::fs::write(
        f.dir.join("ls-artist"),
        "A\tOther\t\t\t1:00\nA\tT (2011 Remaster)\tLP\tm9\t3:00\n",
    )
    .unwrap();
    let mut w = wanted();
    w.mbid = Some("m1".into());
    let hit = f.beets.lookup(&w).await.unwrap().expect("found by artist");
    assert_eq!(hit.title, "T (2011 Remaster)");
    assert_eq!(hit.as_wanted().mbid.as_deref(), Some("m9"));
    let argv = f.argv();
    assert!(argv.contains("ls -f "), "{argv}");
    assert!(argv.contains("mb_trackid:m1"), "{argv}");
    assert!(argv.contains("artist:a"), "{argv}");
}

#[test]
fn artist_query_matches_lookalike_dashes_and_quotes() {
    assert_eq!(artist_query("radiohead"), "artist:radiohead");
    let q = artist_query("guns n' roses");
    assert!(q.starts_with("artist::(?i)guns n["), "{q}");
    assert!(
        q.contains("\u{2018}-\u{201B}") && q.ends_with("] roses"),
        "{q}"
    );
    let q = artist_query("alt-j");
    assert!(q.contains('\u{2010}') && q.ends_with("]j"), "{q}");
    // Regex metacharacters elsewhere in the name are escaped.
    assert!(artist_query("a-ha (live?)").ends_with(r"ha \(live\?\)"));
}

#[tokio::test]
async fn lookup_finds_a_curly_apostrophe_artist() {
    let f = Fixture::new("lookup-curly");
    std::fs::write(
        f.dir.join("ls-artist"),
        "Guns N\u{2019} Roses\tSweet Child o\u{2019} Mine\t\t\t5:56\n",
    )
    .unwrap();
    let mut w = wanted();
    w.artist = "Guns N' Roses".into();
    w.title = "Sweet Child o' Mine".into();
    assert!(f.beets.lookup(&w).await.unwrap().is_some());
    assert!(f.argv().contains("artist::(?i)guns n["), "{}", f.argv());
}

#[tokio::test]
async fn lookup_misses_when_nothing_scores() {
    let f = Fixture::new("lookup-miss");
    std::fs::write(f.dir.join("ls-artist"), "A\tWho Knows\t\t\t\n").unwrap();
    assert!(f.beets.lookup(&wanted()).await.unwrap().is_none());
}

#[tokio::test]
async fn singleton_and_album_copy_scope_the_lookup_and_read_ids() {
    let f = Fixture::new("scoped-lookup");
    std::fs::write(f.dir.join("ls-artist"), "A\tT\tLP\t\t3:00\t42\n").unwrap();
    let hit = f.beets.singleton(&wanted()).await.unwrap().expect("found");
    assert_eq!(hit.id, Some(42));
    assert!(f.beets.album_copy(&wanted()).await.unwrap().is_some());
    let argv = f.argv();
    assert!(argv.contains("singleton:true artist:a"), "{argv}");
    assert!(argv.contains("singleton:false artist:a"), "{argv}");
}

#[test]
fn parse_ls_reads_the_path_and_spots_a_gone_file() {
    let gone = std::env::temp_dir().join("jspf-beets-test-no-such-file.mp3");
    let here = std::env::current_exe().unwrap();
    let out = format!(
        "A\tT\t\t\t3:00\t7\t{}\nA\tU\t\t\t3:00\t8\t{}\nA\tV\t\t\t3:00\t9\trel/x.mp3\n",
        gone.display(),
        here.display()
    );
    let rows = parse_ls(&out);
    assert_eq!(rows[0].path.as_deref(), Some(gone.as_path()));
    assert!(rows[0].file_missing());
    assert!(!rows[1].file_missing(), "the file is there");
    assert!(!rows[2].file_missing(), "a relative path can't be checked");
}

#[tokio::test]
async fn update_item_runs_beet_update_by_id_and_reports_failures() {
    let f = Fixture::new("update");
    f.beets.update_item(7).await.unwrap();
    assert!(f.argv().contains("update id:7"), "{}", f.argv());
    f.mode("fail");
    let err = f.beets.update_item(8).await.unwrap_err();
    assert!(format!("{err:#}").contains("database locked"), "{err:#}");
}

#[tokio::test]
async fn import_replacing_uses_a_replace_config_unpinned() {
    let f = Fixture::new("import-replace");
    f.mode("move");
    let p = f.file("a.mp3");
    let r = f
        .beets
        .import_replacing(std::slice::from_ref(&p), ImportMode::Singleton, None)
        .await
        .unwrap();
    assert_eq!(r, ImportResult::Imported);
    let argv = f.argv();
    assert!(argv.contains("import -q -s -l "), "{argv}");
    assert!(!argv.contains(" -S "), "{argv}");
    let used = std::fs::read_to_string(f.dir.join("last-config.yaml")).unwrap();
    assert!(used.contains("duplicate_action: replace"), "{used}");
}

#[tokio::test]
async fn remove_item_deletes_by_id_and_reports_failures() {
    let f = Fixture::new("remove");
    f.beets.remove_item(7).await.unwrap();
    assert!(f.argv().contains("remove -d -f id:7"), "{}", f.argv());
    f.mode("fail");
    let err = f.beets.remove_item(8).await.unwrap_err();
    assert!(format!("{err:#}").contains("no such item"), "{err:#}");
}

#[test]
fn parse_missing_reads_rows_and_drops_incomplete_ones() {
    let out = "7\trel\trg\tAA\tAlbum\t1999\t1\t3\trec3\tA feat. B\tThree\t3:21\n\
               7\trel\t\tAA\tAlbum\t0\t2\t1\trec4\tA\tFour\t\n\
               x\trel\trg\tAA\tAlbum\t1999\t1\t3\trec\tA\tBad id\t1:00\n\
               8\trel\trg\tAA\tAlbum\t1999\t1\t3\t\tA\tNo recording\t1:00\n";
    let rows = parse_missing(out);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].album_id, 7);
    assert_eq!(rows[0].release_group_mbid.as_deref(), Some("rg"));
    assert_eq!(rows[0].year, Some(1999));
    assert_eq!(rows[0].length_secs, Some(201));
    assert_eq!(rows[0].artist, "A feat. B");
    assert_eq!((rows[1].disc, rows[1].track), (2, 1));
    assert_eq!(rows[1].year, None);
    assert_eq!(rows[1].release_group_mbid, None);
}

#[tokio::test]
async fn missing_tracks_loads_only_the_needed_plugins() {
    let f = Fixture::new("missing");
    std::fs::write(
        f.dir.join("missing-out"),
        "1\trel\trg\tAA\tAlbum\t2000\t1\t2\trec2\tAA\tTwo\t60\n",
    )
    .unwrap();
    let rows = f
        .beets
        .missing_tracks(Some("mb_albumid:rel"))
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].title, "Two");
    let argv = f.argv();
    assert!(
        argv.contains("-p musicbrainz,missing missing -f "),
        "{argv}"
    );
    assert!(
        argv.trim_end().ends_with("mb_albumid::.+ mb_albumid:rel"),
        "{argv}"
    );
}

#[tokio::test]
async fn album_counts_count_albums_and_those_with_an_id() {
    let f = Fixture::new("counts");
    std::fs::write(f.dir.join("ls-artist"), "x\nxrel-a\nx\nxrel-b\n").unwrap();
    assert_eq!(f.beets.album_counts().await.unwrap(), (4, 2));
    // No query, so every album is listed.
    assert!(
        f.argv().trim_end().ends_with("ls -a -f x$mb_albumid"),
        "{}",
        f.argv()
    );
}

#[tokio::test]
async fn release_lookups_read_one_field_per_row() {
    let f = Fixture::new("release");
    std::fs::write(f.dir.join("ls-release"), "rec1\n\nREC2\n").unwrap();
    std::fs::write(f.dir.join("ls-group"), "rel-a\nrel-b\n").unwrap();
    assert_eq!(
        f.beets.release_recordings("rel").await.unwrap(),
        vec!["rec1", "REC2"]
    );
    assert_eq!(
        f.beets.releases_in_group("rg").await.unwrap().first().map(String::as_str),
        Some("rel-a")
    );
    let argv = f.argv();
    assert!(argv.contains("ls -f $mb_trackid mb_albumid:rel"), "{argv}");
    assert!(
        argv.contains("ls -a -f $mb_albumid mb_releasegroupid:rg"),
        "{argv}"
    );
    std::fs::remove_file(f.dir.join("ls-group")).unwrap();
    assert!(f.beets.releases_in_group("rg").await.unwrap().is_empty());
}

#[tokio::test]
async fn release_import_uses_a_temporary_merge_config() {
    let f = Fixture::new("fillimport");
    f.mode("move");
    let p = f.file("a.mp3");
    let r = f
        .beets
        .import_release(std::slice::from_ref(&p), "rel-1")
        .await
        .unwrap();
    assert_eq!(r, ImportResult::Imported);
    let argv = f.argv();
    assert!(argv.contains("/.jspf-pin-"), "{argv}");
    assert!(argv.contains("import -q -S rel-1 -l "), "{argv}");
    assert!(
        argv.trim_end().ends_with("/work"),
        "album mode passes the folder: {argv}"
    );
    let used = std::fs::read_to_string(f.dir.join("last-config.yaml")).unwrap();
    assert!(used.contains("duplicate_action: merge"), "{used}");
    assert!(used.contains("missing_tracks: strong"), "{used}");
    let leftovers: Vec<_> = std::fs::read_dir(&f.dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".jspf-pin-"))
        .collect();
    assert!(leftovers.is_empty(), "the temporary config is removed");
}

#[tokio::test]
async fn trusted_import_pins_the_id_and_accepts_any_score() {
    let f = Fixture::new("trusted");
    f.mode("move");
    let p = f.file("a.mp3");
    let r = f
        .beets
        .import_trusted(std::slice::from_ref(&p), ImportMode::Singleton, "rec-1")
        .await
        .unwrap();
    assert_eq!(r, ImportResult::Imported);
    let argv = f.argv();
    assert!(argv.contains("/.jspf-pin-"), "{argv}");
    assert!(argv.contains("import -q -s -S rec-1 -l "), "{argv}");
    let used = std::fs::read_to_string(f.dir.join("last-config.yaml")).unwrap();
    assert!(used.contains("strong_rec_thresh: 1.0"), "{used}");
    let leftovers = std::fs::read_dir(&f.dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".jspf-pin-"))
        .count();
    assert_eq!(leftovers, 0, "the temporary config is removed");
}

#[test]
fn review_search_id_takes_ids_and_links_of_the_right_kind() {
    const ID: &str = "d00ce165-325f-4ae7-8366-eec71462ac4c";
    let s = ImportMode::Singleton;
    let a = ImportMode::Album;
    assert_eq!(
        review_search_id(&format!("  {}  ", ID.to_uppercase()), s).unwrap(),
        ID
    );
    assert_eq!(
        review_search_id(&format!("https://musicbrainz.org/recording/{ID}"), s).unwrap(),
        ID
    );
    assert_eq!(
        review_search_id(&format!("https://listenbrainz.org/track/{ID}/"), s).unwrap(),
        ID
    );
    assert_eq!(
        review_search_id(&format!("https://musicbrainz.org/release/{ID}?tab=x"), a).unwrap(),
        ID
    );
    let err = |input: String, mode| review_search_id(&input, mode).unwrap_err().to_string();
    assert!(err(format!("https://musicbrainz.org/release/{ID}"), s).contains("recording"));
    assert!(err(format!("https://musicbrainz.org/recording/{ID}"), a).contains("release"));
    assert!(
        err(format!("https://musicbrainz.org/release-group/{ID}"), a).contains("specific release")
    );
    assert!(review_search_id("not an id", s).is_err());
    assert!(review_search_id(&format!("https://example.com/recording/{ID}"), s).is_err());
}
