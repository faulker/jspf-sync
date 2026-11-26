//! The library scan against a real beets and music folder (skipped when beets
//! or ffmpeg isn't installed). It must never delete music beets has.

use jspf_sync::beets::Beets;
use jspf_sync::{incomplete, libscan};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

/// The busy slot and library lock are shared by the whole process.
static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Whether `bin` runs.
fn installed(bin: &str, arg: &str) -> bool {
    let mut c = Command::new(bin);
    c.arg(arg).stdout(Stdio::null()).stderr(Stdio::null());
    c.status().is_ok_and(|s| s.success())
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
    assert!(out.status.success(), "beet {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A short tagged MP3, old enough to count as settled.
fn mp3(file: &Path, album: &str, title: &str, track: u32) {
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut c = Command::new("ffmpeg");
    c.args(["-v", "error", "-f", "lavfi", "-i", "sine", "-t", "1"]);
    for kv in [
        format!("title={title}"),
        format!("album={album}"),
        "artist=Artist".into(),
        "album_artist=Artist".into(),
        format!("track={track}"),
    ] {
        c.arg("-metadata").arg(kv);
    }
    assert!(c.arg(file).status().unwrap().success());
    std::fs::File::options()
        .write(true)
        .open(file)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
}

/// Albums "LP" (One, Two) and "EP" (Three), with imports set to delete
/// duplicates. Matching is off (`autotag: no`), so nothing goes online.
fn library(name: &str) -> Option<(PathBuf, Beets)> {
    if !installed("beet", "version") || !installed("ffmpeg", "-version") {
        eprintln!("beet or ffmpeg isn't installed; skipping");
        return None;
    }
    let dir = std::env::temp_dir().join(format!("jspf-libscan-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("lib")).unwrap();
    let dir = dir.canonicalize().unwrap();
    std::fs::write(
        dir.join("beets.yaml"),
        format!(
            "directory: {0}/lib\nlibrary: {0}/l.db\nplugins: [musicbrainz]\nimport: {{move: yes, copy: no, duplicate_action: remove, autotag: no}}\npaths:\n  default: $albumartist/$album/$track $title\n",
            dir.display()
        ),
    )
    .unwrap();
    mp3(&dir.join("in/a/1.mp3"), "LP", "One", 1);
    mp3(&dir.join("in/a/2.mp3"), "LP", "Two", 2);
    mp3(&dir.join("in/b/1.mp3"), "EP", "Three", 1);
    for d in ["in/a", "in/b"] {
        beet(&dir, &["import", "-q", dir.join(d).to_str().unwrap()]);
    }
    let beets = Beets::with_bin("beet", dir.join("beets.yaml"));
    Some((dir, beets))
}

#[tokio::test]
async fn deleted_folders_are_forgotten_and_new_ones_imported() {
    let _one = ONE.lock().await;
    let Some((dir, beets)) = library("update") else { return };
    std::fs::remove_dir_all(dir.join("lib/Artist/EP")).unwrap();
    mp3(&dir.join("lib/Incoming/x.mp3"), "New", "Four", 1);
    mp3(&dir.join("lib/downloads/x.mp3"), "Download", "Five", 1);
    let skip = [dir.join("lib/downloads")];
    let s = libscan::refresh(&beets, None, Some(&skip)).await.unwrap();
    assert_eq!((s.removed, s.imported), (1, 1), "{s:?}");
    assert_eq!(beet(&dir, &["ls", "-a", "-f", "$album", "album+"]), "LP\nNew");
    assert!(dir.join("lib/Artist/New/01 Four.mp3").is_file());
    assert!(dir.join("lib/downloads/x.mp3").is_file());
    // Nothing more to do, and nothing is imported without a skip list.
    mp3(&dir.join("lib/Incoming/y.mp3"), "Newer", "Six", 1);
    let s = libscan::refresh(&beets, None, None).await.unwrap();
    assert_eq!(s, libscan::Summary::default());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn duplicates_never_delete_what_beets_has() {
    let _one = ONE.lock().await;
    let Some((dir, beets)) = library("dup") else { return };
    // A lone copy of one song: with `duplicate_action: remove` beets would
    // delete the whole album.
    mp3(&dir.join("lib/Copy/1.mp3"), "LP", "One", 1);
    // A stray in the album's own folder.
    mp3(&dir.join("lib/Artist/LP/stray.mp3"), "LP", "One", 1);
    let s = libscan::refresh(&beets, None, Some(&[])).await.unwrap();
    assert_eq!((s.removed, s.imported, s.left), (0, 0, 2), "{s:?}");
    for f in ["Artist/LP/01 One.mp3", "Artist/LP/02 Two.mp3", "Artist/LP/stray.mp3", "Copy/1.mp3"] {
        assert!(dir.join("lib").join(f).is_file(), "{f}");
    }
    assert_eq!(beet(&dir, &["ls", "album:LP"]).lines().count(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn one_album_whose_folder_is_gone_leaves_the_list() {
    let _one = ONE.lock().await;
    let Some((dir, beets)) = library("one") else { return };
    let cache = dir.join(incomplete::FILE_NAME);
    let id: u64 = beet(&dir, &["ls", "-a", "-f", "$id", "album:EP"]).parse().unwrap();
    std::fs::remove_dir_all(dir.join("lib/Artist/EP")).unwrap();
    let n = incomplete::scan_one(&beets, &cache, id, "Artist - EP", Some(&[])).await.unwrap();
    assert_eq!(n, 0);
    assert_eq!(beet(&dir, &["ls", "-a", "-f", "$album"]), "LP");

    // The whole drive gone: refused, and beets keeps everything.
    std::fs::rename(dir.join("lib"), dir.join("unmounted")).unwrap();
    let err = incomplete::scan(&beets, &cache, Some(&[])).await.unwrap_err();
    assert!(err.to_string().contains("mounted"), "{err:#}");
    assert_eq!(beet(&dir, &["ls", "-a", "-f", "$album"]), "LP");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_stray_missing_song_is_merged_into_its_album() {
    use std::os::unix::fs::PermissionsExt;
    let _one = ONE.lock().await;
    if !installed("ffmpeg", "-version") {
        return;
    }
    let dir = std::env::temp_dir().join(format!("jspf-libscan-{}-stray", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let lp = dir.join("lib/LP");
    mp3(&lp.join("1.mp3"), "LP", "One", 1);
    mp3(&lp.join("new.mp3"), "whatever", "Two", 2);
    mp3(&lp.join("other.mp3"), "whatever", "Unrelated", 3);
    std::fs::write(
        dir.join("beets.yaml"),
        format!("directory: {}/lib\nplugins: [musicbrainz]\nimport: {{move: yes, duplicate_action: remove}}\n", dir.display()),
    )
    .unwrap();
    // Fake beet: one song of album 7, which is missing "Two". An import
    // notes its settings and takes the files.
    let bin = dir.join("beet");
    std::fs::write(&bin, r#"#!/bin/sh
dir=$(dirname "$0")
echo "$*" >> "$dir/calls"
case "$3 $*" in
  "ls "*" -a "*) echo 7 ;;
  "ls "*) printf '11\0377\037%s/lib/LP/1.mp3\n' "$dir" ;;
  *" missing "*) printf '7\trel\t\tArtist\tLP\t2001\t1\t2\trec-2\tArtist\tTwo\t0:01\n' ;;
  "import "*)
    grep duplicate_action "$2" >> "$dir/calls"
    for last; do :; done
    ls "$last" >> "$dir/calls"
    rm "$last"/* ;;
esac
exit 0
"#).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let beets = Beets::with_bin(&bin, dir.join("beets.yaml"));
    let s = libscan::refresh(&beets, None, Some(&[])).await.unwrap();
    let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
    assert!(calls.contains(" update -M\n"), "{calls}");
    let import: Vec<&str> = calls.lines().skip_while(|l| !l.contains(" import ")).collect();
    assert!(import[0].contains("-S rel"), "pinned: {calls}");
    assert!(!import[0].ends_with("/lib/LP"), "never the album's own folder: {calls}");
    assert_eq!(import[1].trim(), "duplicate_action: merge");
    assert_eq!(import[2], "new.mp3", "only the missing song: {calls}");
    assert!(lp.join("1.mp3").is_file() && lp.join("other.mp3").is_file());
    assert_eq!(s.left, 1);
    let _ = std::fs::remove_dir_all(&dir);
}
