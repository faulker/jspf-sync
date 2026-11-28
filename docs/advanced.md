# jspf-sync: full reference

This is the detailed reference for every feature, option and file. New to jspf-sync? Start with the [README](../README.md).

Takes a [JSPF](https://www.xspf.org/jspf) playlist (for example a [ListenBrainz](https://listenbrainz.org) export), finds which tracks are missing from your [Navidrome](https://www.navidrome.org) library, downloads them from Soulseek through [slskd](https://github.com/slskd/slskd), imports them into your library with a local [beets](https://beets.io), and builds the playlist in Navidrome in the original order. It replaces the old Soulbeet integration; old `SOULBEET_*` settings are ignored.

It comes in two forms that share one core:

- **CLI**: a one-shot run from your machine for one playlist file or URL, with live download progress.
- **Server** (`jspf-sync serve`, same binary): a small web page with a setup wizard, settings, and a playlist picker. It syncs the playlists you pick (and, optionally, every playlist on a ListenBrainz account) on a schedule, running the same full process as the CLI: match, download, import, rescan, create or update the Navidrome playlist.

```
jspf-sync/
  core/     shared logic: JSPF parsing, slskd API shapes, beets config editing, Subsonic helpers, sync-mode planner
  cli/      the command-line tool and server (tokio + reqwest + axum)
```

## Requirements

- Rust stable, to build it.
- [Navidrome](https://www.navidrome.org) (any user account; playlists are created as that user).
- [slskd](https://github.com/slskd/slskd) with an API key (see below). Its downloads folder must be visible on the machine running jspf-sync (same box, or a mounted share), because beets imports straight from it.

  slskd has no button for API keys; add one to `slskd.yml` (`/app/slskd.yml` in Docker, `~/.local/share/slskd/slskd.yml` otherwise). The key must be 16 to 255 characters and the role must be `readwrite`, because the default `readonly` can't search or download. slskd reloads the file on its own. The setup page's "How do I get one?" link generates a key and this block for you.

  ```yaml
  web:
    authentication:
      api_keys:
        jspf_sync:
          key: <16 to 255 random characters>
          role: readwrite
          cidr: 0.0.0.0/0,::/0
  ```
- [beets](https://beets.io) on the machine running jspf-sync, e.g. `pipx install beets`, with the `musicbrainz` plugin enabled (the default config jspf-sync writes already does this). Navidrome should scan beets' library folder.

## CLI

### How it works

1. Loads the playlist from a file or URL and parses it (title, creator, album, duration, MusicBrainz recording id).
2. Looks up each track with Navidrome's Subsonic `search3`. The match uses the MusicBrainz id when both sides have one, otherwise normalized artist and title ("feat." and "Remastered" are ignored) with duration as a tiebreaker.
   If a library song looks like the track but isn't a sure match (same title, plus a shared artist word, a length within 5 seconds or the same album), it asks instead of downloading. See [Possible matches](#possible-matches).
3. Checks the beets library for each missing track (by MusicBrainz id, then by artist). If beets already has it, the song is looked up in Navidrome again by beets' tags and added to the playlist, with no download. If beets' database lists the song but its file is gone from disk, `beet update` drops the stale entry and the track is downloaded as usual. A track listed more than once in the playlist is only fetched once.
4. Searches slskd for each missing track (3 at a time by default), ranks the results by format, bitrate, name and duration, downloads the best one and falls back to other peers when a transfer fails. With `--album` (or "Album mode" on a picked playlist) it downloads each missing track's whole album folder instead. When the overall `--timeout` passes, transfers still running are cancelled and removed in slskd, so nothing lands in the downloads folder later.
5. Imports each download with beets (one import at a time): as a singleton by default, as an album in album mode, pinned to the playlist's MusicBrainz id when it has one. Files beets can't match closely are moved to the review folder (see [Review folder](#review-folder)). If beets says a download is already in the library, the downloaded files are deleted and the existing song is used.
6. Triggers a Navidrome scan and searches again for the new tracks (and by beets' tags for songs beets already had).
7. Writes the playlist the way you chose before step 4 (see [Existing playlists](#existing-playlists)).

Exit code is `0` when every track ended up in the playlist and `2` when some are still missing.

### Possible matches

When Navidrome has a song that looks like a playlist track but isn't a sure match, jspf-sync doesn't download it until you say whether it's the same song:

- **CLI in a terminal:** it asks right away. Pick the song, choose "No, download it", or skip (Enter) to be asked next sync.
- **`serve`, or the CLI without a terminal:** the track is held and shows as `Possible match` on the playlist's page, listing the library songs to pick from, then **This is it** and **No match, download it** buttons. Answering syncs that track again straight away.
- **`--dry-run`:** it reports the possible match and asks nothing.

Answers are saved in `.jspf-sync-decisions.json` next to the sync state and apply to every playlist with that track. "Yes" links the track to that song from then on. "No" never offers that song again. Delete the file to forget all answers.

### Linking a track by hand

Sometimes the song is already in Navidrome, but its tags differ too much for the search to find it, or slskd and beets keep failing on it. On a playlist's page, every missing track (not found, unmatched, needs review, possible match, timed out or ignored) has a **Link** button. It opens a panel that searches Navidrome (prefilled with beets' tags when beets has a copy, otherwise the playlist's artist and title). Pick a song, or paste a Navidrome song link or id, then **Link this song**. That track is synced again straight away, shows as In library, and is added to the Navidrome playlist. From then on syncs use that song without searching or downloading. Linking also clears an ignore mark. A linked track has an **Unlink** button to undo it. Links are saved in `.jspf-sync-decisions.json`, the same way "This is it" answers are.

### Ignored tracks

Some tracks slskd just never finds. On a playlist's page, any missing track has an **Ignore** button. Ignored tracks are still matched against the library on every sync, but slskd isn't searched for them, and they don't keep a playlist counted as unfinished (so the scheduler stops re-syncing it just for them). **Retry** on an ignored track still searches for it once, so you can try it by hand now and then. **Unignore** puts it back in every sync. The mark is saved in `.jspf-sync-decisions.json` and applies to every playlist with that track.

### Album vs singleton mode

By default each missing track is downloaded on its own and imported by beets as a singleton. With `--album` (or **Album mode** on a picked playlist in the server), missing tracks are grouped by artist and album, each group's whole album folder is downloaded, and beets imports it as an album. Tracks without an album are still fetched one by one.

Album mode also completes albums for tracks that are already in the library as beets singletons (for example a playlist synced before album mode was turned on). Their albums are downloaded and imported, then the singleton copy is deleted (`beet remove -d`) and the Navidrome playlist is pointed at the album's copy of the song. Tracks beets doesn't know about (added to Navidrome some other way) and albums waiting in the review folder are left alone. If an album download or import fails, the singleton stays.

MusicBrainz pinning: when the playlist track carries a MusicBrainz id, beets is told to import the download as exactly that recording (singleton mode) or release (album mode, when the grouped tracks agree on one release) instead of choosing its own match. Without an id, beets matches by tags and anything not close enough goes to the review folder.

### Setup

Set these in your environment or in a `.env` file in the directory you run from (`.env` is gitignored), or save them with the `serve` wizard:

```
NAVIDROME_URL=https://navidrome.example.com
NAVIDROME_USER=...
NAVIDROME_PASS=...
SLSKD_URL=http://localhost:5030
SLSKD_API_KEY=...
```

`SLSKD_*` isn't needed for `--dry-run`. Optional settings, with their defaults:

- `SLSKD_DOWNLOADS_DIR`: slskd's downloads folder as this machine sees it. When unset, jspf-sync asks slskd for its folder and uses it if it exists here, else slskd's default `~/.local/share/slskd/downloads`. Set it when slskd runs in Docker, since slskd then reports a path inside the container (such as `/app/downloads`). On the server page, Test connection lists the folders found and fills in the first one.
- `FORMATS=flac,mp3`: file types to accept, most preferred first.
- `MIN_BITRATE=320`: minimum kbps for lossy formats.
- `MAX_PARALLEL=3`: tracks (or albums) fetched at the same time.
- `BEET_BIN=beet`: the beets command. From the page it can only be `beet` or a full path ending in `/beet`; set anything else here in `.env`.
- `BEETS_CONFIG=beets.yaml`: the beets config jspf-sync uses. It's created with sensible defaults the first time; edit it with `jspf-sync beets edit` or in the beets section of the server's Settings page.
- `REVIEW_DIR=review`: where downloads beets couldn't match are parked.
- `LISTENBRAINZ_TOKEN=...` (from [ListenBrainz settings](https://listenbrainz.org/settings/)): for two-way sync or private ListenBrainz playlists.
- `ALBUM_EDITION=auto`: `auto` or `ask`, see [Album jobs](#album-jobs).

The `serve` page saves the same settings to `jspf-sync.json` under lowercase keys: `slskd_url`, `slskd_api_key`, `slskd_downloads_dir`, `formats`, `min_bitrate`, `max_parallel`, `beet_bin`, `beets_config`, `review_dir`, `listenbrainz_token`, `album_edition`, plus server-only keys: `listenbrainz_user`, `listenbrainz_watch_mine`, `listenbrainz_watch_created_for`, `give_up_hours`, `schedule_enabled`, `sync_every_minutes`, `listenbrainz_cache_minutes`, `sync_attempts_shown`, `playlist_urls` and `playlist_options`. Obsolete keys from earlier versions are ignored and dropped on the next save.

Relative paths are relative to the directory you run from (the server resolves them next to its settings file).

If you've set up `jspf-sync serve` in the same directory, the CLI falls back to the slskd, beets and ListenBrainz settings it saved in `jspf-sync.json`, so only `NAVIDROME_*` is needed (and the server already wrote those to `.env`).

### Build and run

```
cargo build --release
./target/release/jspf-sync playlist.jspf --dry-run   # report only
./target/release/jspf-sync playlist.jspf             # download + create playlist
./target/release/jspf-sync https://listenbrainz.org/playlist/<id>   # straight from a URL
```

Or use `./build.sh [native|linux|all]` (default `native`). `linux` builds a fully static Linux amd64 binary from macOS with [cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild) (needs `zig`, e.g. `brew install zig`, and `cargo install cargo-zigbuild`; the script adds the musl target itself):

```
./build.sh linux
# -> target/x86_64-unknown-linux-musl/release/jspf-sync
```

Options:

- `--dry-run`: report which tracks are found or missing, change nothing
- `--name <NAME>`: playlist name (default: JSPF title, then file name)
- `--album`: download missing tracks as whole albums and import them with beets in album mode
- `--timeout <MIN>`: wait for all downloads and imports (default 30); unfinished transfers are then cancelled
- `--scan-timeout <MIN>`: wait for the Navidrome scan (default 10)
- `--mode <one-way|add-only|remove-only|two-way>`: how to update an existing playlist (skips that question)
- `--playlist-id <ID>`: update this Navidrome playlist, whatever its name
- `--new`: always create a new playlist (can't be combined with `--playlist-id`)

### Fetch one track

`jspf-sync fetch <ARTIST> <TITLE> [--album <ALBUM>] [--whole-album]` is a development helper: it searches slskd for one track (or, with `--whole-album`, its album folder) and downloads the best match, without beets or Navidrome.

### Missing tracks

After every real sync (not `--dry-run`), the CLI and `serve` both save which tracks are still missing, and why, to `.jspf-sync-missing.json`. List them per playlist with:

```
./target/release/jspf-sync missing            # playlists with something missing
./target/release/jspf-sync missing jams -d    # filter by name, show the reason per track
./target/release/jspf-sync missing --all      # include complete playlists
./target/release/jspf-sync missing --json     # raw report
```

Each track is tagged `not found` (slskd couldn't get it, or the beets import failed), `needs review` (downloaded, but beets found no close match), `maybe match` (held until you answer a [possible match](#possible-matches)), `unmatched` (imported, but Navidrome's search doesn't match its tags; the report also keeps how beets tagged it, the file's path, and a link to the MusicBrainz recording beets matched, shown on the playlist page and with `--details`), `ignored` (you [ignored](#ignored-tracks) it) or `timed out` (still downloading when the sync stopped waiting). The web page shows the same report on each playlist's page (with reason filters and a text filter), and up to three count badges next to every playlist in the picker, showing just the number: red for missing (not found or timed out), yellow for unmatched (unmatched or needs review) and blue for possible matches (hover each for what it counts). The Playlists tab's red badge counts playlists missing songs (ignored tracks don't count; hover for the song total), and its yellow badge counts playlist downloads waiting in **Needs review**. The Incomplete (red) and Downloads (yellow) links do the same for albums: red for incomplete albums, yellow for album downloads waiting for review.

### Incomplete albums

`jspf-sync incomplete` lists albums in the beets library that are missing tracks, compared with each album's MusicBrainz release by beets' built-in `missing` plugin (loaded just for this, so it doesn't need to be in your config). Only albums beets tagged with a MusicBrainz release id are checked, and MusicBrainz is only asked about albums whose track count looks short. A scan first brings beets up to date (see [What a scan changes](#what-a-scan-changes)). A scan of a big library is slow, so the result is cached in `.jspf-sync-incomplete.json` and only redone on request:

```
./target/release/jspf-sync incomplete --rescan     # scan the library (slow), then list
./target/release/jspf-sync incomplete              # list the last scan
./target/release/jspf-sync incomplete scan 12      # check just album 12 again
./target/release/jspf-sync incomplete fetch 12 40  # fetch the missing tracks of albums 12 and 40
./target/release/jspf-sync incomplete fetch --all
```

The numbers are beets' album ids. A fetch downloads the album folder from slskd but only the files for the missing tracks, imports them pinned to the album's MusicBrainz release so beets merges them into the album you already have, then tries any track still missing on its own. Before each import the files are moved into a clean staging folder (so leftovers from earlier attempts aren't pulled in) and each file that is a wanted track gets that track's MusicBrainz recording and release ids written into its tags, so beets files it as exactly that song. If beets still puts a song somewhere else, its note (and the Logs page) says which album it landed on. Afterwards the album is checked again: complete albums drop off the list, and tracks still missing get a note saying why. The server's **Incomplete** page does the same (see [the server's page](#server-jspf-sync-serve)). One scan or download runs at a time. beets merges the new files into the album and gives it a new id, so the list follows the album by its MusicBrainz release and it stays listed while songs are still missing.

The scan only sees what's in beets' own database, so music that was never run through `beet import` is invisible, and an empty list says so (with how many albums beets has and how many have a MusicBrainz id). To index an existing folder without moving, copying or retagging anything (`-A` keeps the tags already in the files):

```
beet -c beets.yaml import -A -C -M -W /music
```

Albums whose files carry no MusicBrainz album id (not tagged by beets or Picard) still can't be checked; a normal autotagging import (without `-A`) adds the ids.

#### What a scan changes

Before checking for missing songs, a scan (of the library or of one album) updates beets:

- Songs and albums whose files were deleted are removed from beets, and changed files are read again (`beet update -M`).
- A library scan imports new folders under the music folder with your own import settings, so files can be moved or converted. Weak matches stay where they are.
- A new file in an album's folder is imported only when it's a song that album is missing (by recording id, or title and length) and beets is set to move files.

It never deletes music: `duplicate_action` is always `skip` here, because with `remove` beets deletes every file of an album it finds again. slskd's downloads folder, the review folder, hidden folders, links and folders changed in the last 5 minutes are left alone. Nothing is changed when the music folder is missing or empty, none of beets' files can be found, or (library scan) more than 20 songs and over a quarter of the library are gone, since that looks like an unmounted drive. A scan imports nothing into an empty beets library. Back up beets' database before your first scan.

#### Ignored songs

Albums and single songs can be ignored on the server's pages. They're hidden from Incomplete (its **Ignored** filter shows them, to un-ignore), not counted, and skipped by downloads of whole albums and `fetch --all`. `--json` lists them marked `ignored`.

### Merging albums

When beets filed one album as two (or more), tick them on the server's **All albums** or **Incomplete** page and pick **Merge selected**. The dialog asks which album to keep (its MusicBrainz release and cover are used), which details to keep where they differ, and which file to keep for each song. Files are lined up with the kept release's tracklist (or with their own tags, when the kept album has no release or MusicBrainz no longer has it); a file can be moved to another track, and files that fit none stay as bonus tracks. Songs whose file is gone are marked and can't be kept; merging makes beets forget them.

The merge then retags the kept files, moves them into one folder, updates beets' database, **permanently deletes** the files you didn't keep (after a confirmation), rescans Navidrome and points your playlists at the merged songs, in the same order. Match answers and sync history follow along. Only playlists the configured user can write are changed. If Navidrome gives a song a new id, its stars, rating and play count may not carry over.

What's left to do is kept in `.jspf-sync-merge.json` until it's finished. If something fails part way (say Navidrome is down), the album pages say why and offer **Resume** and **Discard**. A merge won't start while the server is syncing, and syncs wait for it; a separate CLI sync isn't held back, so don't run one during a merge. Back up beets' library database before your first one.

### Album jobs

`jspf-sync album add <LINK>` downloads every track of one album and imports it with beets pinned to its MusicBrainz release, so beets gets the album's identity and, through the release's tracklist, each song's recording id. The link can be a ListenBrainz album (`listenbrainz.org/album/<id>`), a ListenBrainz or MusicBrainz release, a MusicBrainz release group, or a recording (`listenbrainz.org/track/<id>`, `musicbrainz.org/recording/<id>`), which means the studio album it's on.

An album has several editions (releases). A release link is used as is. Otherwise, if beets already has an edition of the album, that one is filled in. If not, the **Album edition** setting decides (`album_edition` in `jspf-sync.json`, or `ALBUM_EDITION`): `auto` (default) takes the earliest official release, and `ask` makes the job wait until you pick one (a terminal prompt on the CLI, or `album edition <ID> <RELEASE>`, and buttons on the page). `--release <MBID>` picks one up front.

A job is one-off. It's kept in `.jspf-sync-album-jobs.json` with each track's state until you mark it complete, and is never synced again on a schedule:

```
./target/release/jspf-sync album add https://listenbrainz.org/album/<id>
./target/release/jspf-sync album list
./target/release/jspf-sync album retry <ID>   # try the missing tracks again
./target/release/jspf-sync album done <ID>    # mark complete: removes the job, the music stays
```

The server's **Add** page takes the same links, or a bare MusicBrainz id, shows each job's tracks as they come in, and has **Retry missing** and **Mark complete**. One difference: there a recording means just that song. Only it is downloaded, and it's filed under its album (an edition that has the recording), so the album then shows as incomplete.

### Adding from a Soulseek search

The **Add** page can also search Soulseek through slskd. Pick a folder or a single file, paste the MusicBrainz link or id of the album or song it is, and check which file is which track. Files set to "Don't download" and tracks beets already has are skipped.

The picked files come only from that peer. They're retagged to the release and imported pinned to it, accepted whatever beets' match score, since you said what they are. It's refused when beets has the album as another edition. If the download fails, **Retry** tries the same files again, and **Find elsewhere** searches automatically instead.

Both features import with a temporary copy of the beets config (`.jspf-pin-*.yaml`, deleted afterwards) that sets `import.duplicate_action: merge` and stops beets from refusing a match only because tracks are missing. That's safe because the import is pinned to one release; without it, beets in quiet mode skips any album that isn't complete. MusicBrainz lookups are spaced a second apart, per [its rate limit](https://musicbrainz.org/doc/MusicBrainz_API/Rate_Limiting).

### Review folder

When beets finds no close match for a download, the files go to `review/<id>/` with a note of what was wanted, and later syncs leave that track alone until you deal with it:

```
./target/release/jspf-sync review list
./target/release/jspf-sync review import <id>   # import as-is, with the files' own tags
./target/release/jspf-sync review retry <id>    # match again, e.g. after editing the beets config
./target/release/jspf-sync review delete <id>
```

The server shows the same list under **Needs review**, split by where each download came from: items fetched for a playlist at the top of the Playlists page (and as buttons on the track's row on that playlist's page), and items fetched by an album fill (an incomplete album or an album job) at the top of the Add page, with the file name and the album they came from. That album name opens the album's page when beets already has it. Older items that recorded neither show on the Albums page.

Beets can skip a download even when the track's MusicBrainz id is known, because it still scores the files' own tags and length against it (a different master, or sparse tags, is enough). **Use MBID** on a review item imports it pinned to a MusicBrainz id or link you give (a recording for a single track, a release for an album; ListenBrainz track links work too), prefilled with the item's own id. That import uses a temporary `.jspf-pin-*.yaml` config that accepts the pinned match whatever its score, since you picked the id. The files are retagged first: a single track gets the recording id, and an album's files get the release's ids, titles, numbers, date and country (tags naming another edition are cleared; artwork, genre, lyrics and comments stay). Junk between an MP3's tag and its audio, which stops tags being saved, is removed. Album files are merged into that release if beets has part of it. Nothing is changed if a file can't be matched to a track, beets already has that track, or beets has the album as a different edition. Tags stay rewritten if the import then fails, and Retry uses the id you gave.

### beets config

```
./target/release/jspf-sync beets path    # where the config is
./target/release/jspf-sync beets show
./target/release/jspf-sync beets check   # beet version, and have beets load the config
./target/release/jspf-sync beets edit    # open it in $EDITOR, then check it
./target/release/jspf-sync beets import ~/.config/beets/config.yaml --check   # check an existing config
./target/release/jspf-sync beets import ~/.config/beets/config.yaml --fix     # copy it in, with fixes
```

To start from a beets config you already have, upload it or give its path in the beets section of the server's Settings page (or in the setup wizard), or use `beets import`. By path, the page only reads files named `config.yaml` or `beets.yaml` (`.yml` too); upload anything else. The config file setting on the page must be a `.yaml` file inside the settings folder; use `BEETS_CONFIG` in `.env` for a path elsewhere. It's always copied over jspf-sync's own `beets.yaml`; your original file is never changed, and the previous `beets.yaml` is kept as `beets.yaml.bak`. Before copying, it's checked:

- **Must change** (blocks using it until fixed): `import.quiet_fallback` must be `skip`, and `plugins` must include `musicbrainz`. beets itself must also accept the file.
- **Recommended**: an explicit `import.duplicate_action` other than `ask` (and not `remove`, which deletes the song you already had when a duplicate is downloaded), `import.move: true` (so downloads don't pile up in slskd's folder), `import.incremental` off, and absolute paths for `library`, `directory`, `include` and `pluginpath`, because the copy lives in a different folder. Plugins that fail to load are listed too.

#### Look-alike characters

MusicBrainz tags often use typographic characters (`alt‐J` with U+2010, `Guns N’ Roses` with U+2019) where older files used plain ASCII. The default config has a `replace:` block that folds these dashes, quotes and spaces in folder and file names, so both spellings share one folder. It also repeats beets' own default rules, since setting `replace` drops them. The config check recommends adding the block and the fix keeps your own rules. Accents (é, ñ) are left alone. jspf-sync's own matching (Navidrome, the beets check before downloading, album grouping) ignores the same characters, so it doesn't download a song again because of them.

To merge folders that are already split, preview with `beet -c <beets.yaml> move -p`, then run it without `-p`. Tags inside the files keep their original characters.

"Apply fixes" (`--fix` on the CLI) makes every change it can: the settings above, and relative paths made absolute against the original file's folder (only possible when loading by path). The fixed copy loses YAML comments. Without `--fix`, `beets import` refuses a file with must-change problems.

### Existing playlists

Before downloading anything, the CLI looks for a Navidrome playlist with the same name (ignoring case).

- **If one exists**, it asks whether to update it or create a new one (you can give the new one a name). If you update, it asks how:
  - **One-way:** the Navidrome playlist matches the source exactly. This is the default and the old behavior.
  - **Just add:** add tracks that are new in the source, never remove any.
  - **Just remove:** remove tracks that left the source, never add any.
  - **Two-way:** changes on either side flow to the other. Tracks you added or removed in Navidrome are added to or removed from the ListenBrainz playlist. It's only offered when the JSPF's `identifier` is a ListenBrainz playlist and `LISTENBRAINZ_TOKEN` is set, and ListenBrainz only accepts edits to playlists you own. Two-way syncs against the playlist as it is on ListenBrainz now, not the file, so an old export can't undo earlier edits.
- **If none exists**, it asks whether to create one or pick one of your existing playlists to update anyway.

Press Enter for the default at each question. When stdin isn't a terminal (scripts, cron) and a flag doesn't answer a question, the old behavior is used: update by name or create, one-way. `--dry-run` asks nothing and just says what it would do.

To tell your edits apart from tracks that were always there, the CLI remembers what each playlist looked like after its last sync in `.jspf-sync-state.json`, in the directory you run from. Without that history (the first sync), just remove drops everything not in the source, and two-way merges both lists, sending Navidrome-only tracks to ListenBrainz. Songs without a MusicBrainz id can't be sent to ListenBrainz; the report lists them.

## Server (`jspf-sync serve`)

```
./target/release/jspf-sync serve            # then open http://127.0.0.1:8765
```

A sidebar holds the pages in three groups: Playlists, Albums (All albums, Incomplete, Add) and Other (Downloads, Logs, Settings, and Sign out when login is on). A spinner on an item shows something is running there; hover it to see what. The button at the top, or Cmd/Ctrl+B, collapses it to icons; on a phone it slides in. The page has these parts:

- **Setup wizard.** Opens on its own until setup is done. It walks through the Navidrome connection (any user; playlists are created as that user), slskd (with a **Test connection** button), beets (the beet command, the config file, a **Test beets** button, and the main library settings), ListenBrainz (with a **Check account** button), and the schedule. You can run it again later from Settings.
- **Settings.** Edit everything the wizard sets, any time. A menu on the left picks the section (Navidrome, slskd, Downloads, beets, ListenBrainz, Schedule, Security), and each has a link like `#settings/beets`. Passwords and the ListenBrainz token are never sent back to the browser. Leave a password field blank to keep the saved one. That only works while the URL and username stay the same, so a saved password is never sent to a different server.
- **Settings, beets.** Besides the beet command, config file and review folder, this section edits the beets config itself: import an existing config, the main settings as a form (library folder, database, path formats, move or copy, duplicates, plugins), and the raw YAML. Either is only saved if it passes the checks and beets accepts it. "Check config" next to "Save YAML" runs the same checks on the editor's text without saving (relative paths are fine there, since the file isn't moving), has beets load it, and lists what it recommends. "Apply fixes to the editor" puts the fixed YAML in the box for you to review and save.
- **Missing.** Tracks still missing per playlist, plus **Needs review**: downloads beets couldn't match and the playlist each came from, with Import as-is, Retry, Use MBID and Delete. Each missing track has its own **Retry**, and **Retry all** re-syncs the whole playlist.
- **All albums and Incomplete.** Every album in the beets library, or just the ones missing songs, with a filter box (artist, album or missing song title) and sorting by artist or album name, or on Incomplete by how many songs are missing. Incomplete can also show just the albums not tried yet, tried but still missing songs, or ignored. A **Tried** pill counts download attempts; hover it for when and why the last one failed. An album missing songs has a red pill with the count, which opens a dialog of those songs, downloadable one at a time, and **Download missing**. **Scan** [updates beets](#what-a-scan-changes) and checks just that album, **Delete** permanently deletes the album and its files (after listing them), and Incomplete also has **Download every album** (see [Incomplete albums](#incomplete-albums)). The search box, the Show filter and the sort sit on the same line as **Rescan library** and **Download every album**. Tick albums to download, [merge](#merging-albums), ignore or delete them from the list header. That header's checkbox selects or clears every album matching the filter, including ones still behind Show more, and the header actions stay visible, disabled until albums are ticked. Shift-click selects the range between two albums. **Download every album** follows that filter: with text in the search box, or a Show choice other than all incomplete, it downloads only the matching albums (ignored songs are still skipped). The status card says which album or song is being fetched.
- **Album page.** Click an album's title. It lists every song, existing and missing (compared live with the MusicBrainz release, so no scan is needed), with the file, format and bitrate. The album has Download missing, Scan, Refresh, Edit tags, Merge with and Delete album; each song has Download, or Re-download, Refresh, Edit tags and Delete. A song's Edit tags shows every tag it has: all of beets' fields (custom ones too), and everything inside the file (ID3v2 frames, Vorbis comments or MP4 atoms, including ones beets has no field for). Tags can be changed, cleared or added. beets' fields are written into the file; file tags are saved after that and read back into beets, so they win where both changed. Pictures, other binary data and details of the audio itself are shown but can't be edited, and the files of other formats (APE, WavPack, Musepack) only have their beets fields editable. Deleting is permanent and asks first (a playlist that still has the song downloads it again). Re-download keeps the old file until beets has the new one, and puts it back on any failure. It keeps beets' tags and the embedded cover but doesn't run beets import plugins such as `convert`. Refresh is refused when none of the album's files can be found, so an unmounted drive doesn't empty beets.
- **Add.** Add an album or song by link or MusicBrainz id, or from a Soulseek search, with per-track status, Retry and Mark complete (see [Album jobs](#album-jobs)), plus album downloads that need review.
- **Downloads.** Every song the server is searching for, downloading or importing right now, with progress, the peer, and the playlist or album it's for. Below that are the filters and clear buttons for the history, then the history of past downloads: imported, failed (with why), needs review, or already in beets. Each shows its album, linked to the album's page when it's in the library. A failed one says what kind of failure it was (not found, search failed, timed out, download failed, import failed or interrupted), and **Retry** tries it again the way it was started (album fetches run one at a time). **Clear imported**, **Clear failed** and **Clear all** forget past downloads, whatever the filters; music, the review folder and running downloads aren't touched. Filter the history by outcome, by playlists or albums, by time, or by text; the running list always shows everything. A CLI run in another terminal doesn't show here. A song's status also shows on its album's page.
- **Playlist page.** Open one by clicking a picked playlist's title. It shows the last result with a **Sync now** button, links to the playlist on ListenBrainz and Navidrome, every track with its status, a MusicBrainz link, Import as-is, Retry, Use MBID and Delete on a track waiting in the review folder (once its files have left the folder, imported or deleted elsewhere, it gets a normal Retry that syncs it again), a per-track **Retry** (on an unmatched track, Retry only looks again: it checks beets' copy is still on disk, runs `beet update` and marks the track not found if the file is gone, then rescans Navidrome, and a **Download** button fetches it from slskd anyway, replacing beets' copy), a missing count with **Retry missing**, chips to show only missing tracks or one reason, a filter box, the most recent sync attempts (3 by default, set under Settings, Schedule, **Sync attempts shown**), and that playlist's log lines.
- **Logs.** Everything the syncs print, filterable by kind (playlist syncs or album work, meaning album jobs and incomplete-album downloads), playlist, level and text. New lines are followed while you're at the bottom; scroll up and it stays put, with a **Jump to bottom** button.
- **Playlists.** Lists your ListenBrainz playlists ("Your playlists", then "Made for you", which only shows when **Watch playlists made for me** is on or one of them is still picked) plus any URL you add or JSPF file you upload. Each playlist's **Change** button opens its settings, where **Enabled** turns syncing on or off; disabled playlists are grayed out and have no **Sync** button. The checkboxes are for bulk actions: tick one or more and a bar appears with **Enable**, **Disable** and **Sync** for all the ticked ones (bulk Enable uses the default settings for playlists that have none yet). An enabled playlist's title opens its page, the sync icon queues a sync, and the arrow icon opens it on ListenBrainz. The **Add a playlist** panel takes either a link (any JSPF URL or a ListenBrainz playlist link) or, switched to **Upload**, a JSPF file. An upload stores the file in an `uploads` folder next to `jspf-sync.json` and picks it as `upload:<name>.jspf` (the name is cleaned to letters, digits, `.`, `_` and `-`). Uploading a file with the same name again replaces it and, if it's picked, syncs it straight away. The settings panel checks for a Navidrome playlist with the same name and asks the same questions as the CLI (update it or create a new one, which sync mode, or pick an existing playlist when nothing matches), and has the **Album mode** switch. The answer shows under the playlist. Two-way is only offered for ListenBrainz playlists you created, and needs the token in Settings.

### Login

Off by default. Turn it on under Settings, Security, or with `jspf-sync login set <username>` (it asks for the password). `login status` and `login disable` do what they say, and all three work while `serve` runs, so `login set` is also how to reset a forgotten password. Use `--settings <FILE>` if you don't use the default file. The password is stored as an Argon2id hash in `jspf-sync.json`. Sign-ins last 30 days or until `serve` restarts, changing the password signs everyone out, and repeated wrong passwords get slower. Plain HTTP isn't encrypted, so put an HTTPS proxy in front outside a network you trust.

### How it syncs

Turn **Sync on a schedule** off (Settings, Schedule) to only sync by hand: nothing runs at startup, on a timer, when settings change or when you pick a playlist. The Sync and Retry buttons still work. The rest of this section describes the schedule.

While `serve` is running, it checks the picked playlists right away, then every **Check every (minutes)** (default 60). Picks save as you change them (there's no Save button). A newly picked playlist, or one whose options changed, syncs straight away; un-picking starts nothing. Saving settings, or pressing **Sync all now**, starts a full round straight away. **Check for changes** fetches fresh copies of the ListenBrainz listings and every picked or watched playlist and only reports what's new or changed (changed ones are marked under the playlist) without downloading anything; press **Sync** or **Sync all now** to act on it. A playlist's own **Sync** (or **Retry**) button syncs just that playlist, and a track's **Retry** only re-fetches that track; neither moves the next scheduled round. Each round fetches every picked URL plus, if ListenBrainz watching is on, the 25 most recent playlists of each watched kind, and runs the CLI's full sync for each one, one at a time. Each picked playlist shows its last result (or error) under it, and the bar at the top says what's syncing now and when the next check is. Errors and warnings on the page can be dismissed with ×; a dismissed round error stays gone after a reload until a new round fails. A ListenBrainz or Navidrome load error has a **Retry** that asks again without the cache.

To avoid redoing work, a playlist is skipped when its content hasn't changed and the last sync finished with every track in the library. Unfinished playlists are retried each round until **Retry missing tracks for (hours)** (default 24) has passed since the playlist last changed. Pressing a Sync or Retry button ignores that window (and syncs even a finished, unchanged playlist), so after you add a track slskd couldn't find by hand, a retry picks it up from Navidrome and adds it to the playlist. (The one-shot CLI, `jspf-sync <file or URL>`, always does a full sync.) Two-way playlists sync every round, since your Navidrome edits need sending back. A playlist the server created is remembered, so "create a new playlist" creates it once and later rounds update it.

ListenBrainz [rate limits its API](https://listenbrainz.readthedocs.io/en/latest/users/api/index.html#rate-limiting) (at most one call a second, `429 Too Many Requests` past that). jspf-sync spaces its calls a second apart, sends a `jspf-sync/<version>` User-Agent, and on a 429 waits the `X-RateLimit-Reset-In` seconds it's told (up to a minute) and retries, up to 4 tries. On top of that, `serve` caches fetched playlists and listings in `listenbrainz-cache.json` next to the settings file and reuses them for **Reuse fetched playlists for (minutes)** (`listenbrainz_cache_minutes`, default 30, `0` turns it off). So saving settings or reloading the picker doesn't refetch everything. **Sync now** and **Retry** always fetch fresh copies, and the "Check" button on the ListenBrainz settings always asks ListenBrainz directly.

### Files

Everything lives in the directory you run `serve` from:

- `.env`: the Navidrome connection (`NAVIDROME_URL`, `NAVIDROME_USER`, `NAVIDROME_PASS`), shared with the CLI. Shell environment variables win over `.env`, so if you export `NAVIDROME_*` yourself, a change made on the page only lasts until `serve` restarts. You can also put `JSPF_SYNC_HOST` and `JSPF_SYNC_PORT` here to set where the page listens.
- `jspf-sync.json`: every other setting and your picks, including the slskd API key and ListenBrainz token. Change the path with `--settings <FILE>`.
- `.jspf-sync-runs.json`: each playlist's last sync result and its last 20 attempts.
- `.jspf-sync-log.jsonl`: the last 5000 log lines (the Logs page and playlist pages). Lines also still go to stderr.
- `.jspf-sync-downloads.jsonl`: the last 2000 finished downloads (the Downloads page).
- `.jspf-sync-missing.json`: tracks still missing per playlist (the counts and statuses on the playlist pages), shared with the CLI.
- `.jspf-sync-state.json`: sync history for the sync modes, shared with the CLI.
- `beets.yaml` and `review/`: the beets config and the review folder (paths can be changed in Settings).
- `.jspf-sync-incomplete.json`: the last [incomplete albums](#incomplete-albums) scan, shared with the CLI.
- `.jspf-sync-ignored.json`: [ignored](#ignored-songs) albums and songs.
- `musicbrainz-cache.json`: releases looked up for [album merges](#merging-albums), reused for a week. Safe to delete.
- `.jspf-sync-merge.json`: an [album merge](#merging-albums) that isn't finished.
- `.jspf-sync-album-jobs.json`: [album jobs](#album-jobs) until you mark them complete, shared with the CLI.
- `.jspf-sync-decisions.json`: your answers to [possible matches](#possible-matches), open questions, [hand-made links](#linking-a-track-by-hand), and [ignored tracks](#ignored-tracks), shared with the CLI. Delete it to forget them.
- `.jspf-sync-pending.json`: tracks a sync is fetching right now, shared with the CLI, so a CLI run next to a running `serve` doesn't download the same track twice. Entries are dropped when the fetch ends; one left behind by a crashed run stops counting after 6 hours. Delete the file to forget them all.

`.env` and `jspf-sync.json` are made readable only by you. All of these are gitignored.

### Options

- `--host <IP|INTERFACE>`: IP address or interface name (like `en0` or `eth0`) to listen on (default `127.0.0.1`, or `JSPF_SYNC_HOST`). An interface uses its IPv4 address if it has one.
- `--port <PORT>`: port to listen on (default `8765`, or `JSPF_SYNC_PORT`).
- `--bind <ADDR>`: a full `IP:PORT` instead of `--host`/`--port`. The page has no login unless you [turn one on](#login). It only answers requests addressed to a known host name (which blocks DNS-rebinding tricks from other websites), refuses API calls sent from other sites' pages, and its API needs a random token that changes every run. Bound to `0.0.0.0` or `::`, the known names are every address of this machine plus `localhost`; `serve` prints the list at startup. Without a login, anyone who can reach the page can change what gets synced, so only open it up on a network you trust.
- `--allowed-host <NAME>`: another name the page may be opened under, such as `nas.local` or a reverse proxy's host name. Repeat it for more, or set `JSPF_SYNC_ALLOWED_HOSTS=nas.local,music.home` (in `.env` too, which is how to give it to the daemon). Opening the page under an unknown name gets a 403 that names the flag to add.
- `--settings <FILE>`: settings file (default `jspf-sync.json`).

To keep it running in the background, start it from a service manager (launchd, systemd, a Docker container) with the directory above as its working directory.

### Running as a Linux service (`jspf-sync daemon`)

On Linux, `daemon` installs `serve` as a systemd service that starts at boot and restarts if it crashes. Run it from the directory that holds `.env` and `jspf-sync.json` (or pass `--dir`). Copy the binary somewhere stable first, since the unit points at the binary you run it with.

```
sudo cp target/release/jspf-sync /usr/local/bin/
cd ~/music-sync
sudo jspf-sync daemon install --host 0.0.0.0   # system service, runs as you (the sudo user)
jspf-sync daemon status
journalctl -u jspf-sync -f                     # logs
sudo jspf-sync daemon uninstall
```

- `install` writes `/etc/systemd/system/jspf-sync.service`, then enables and starts it. `--force` replaces an existing unit.
- `--run-as <USER>` runs a system service as another user (e.g. a dedicated `music` account) instead of the one who ran `sudo`. That user needs to own the folder: `sudo chown -R music: ~/music-sync`.
- `--user` uses a `systemctl --user` service in `~/.config/systemd/user/` instead (no sudo). It stops when you log out unless you run `sudo loginctl enable-linger $USER`.
- `print` shows the unit without installing anything (works on any OS).
- `--name` changes the service name (default `jspf-sync`). `--host`, `--port`, `--bind` and `--settings` are passed through to `serve`; leave them out to use `JSPF_SYNC_HOST`/`JSPF_SYNC_PORT` from `.env`.
- The unit copies your current `PATH` so `beet` is found the same way. `sudo` may reset `PATH`, so if beets isn't found, set `BEET_BIN` in Settings or `.env`.

## Logs

The CLI and server print each track's progress to stderr:

- whether each track is already in the library, and its Navidrome song id
- each slskd search, the peer picked, download progress and failures (with the peer's reason), and slskd transfers cancelled at a timeout
- each beets import: imported, parked for review, or failed, with beets' own output (plugin lines like `convert: Encoding ...` included). If the config has `convert` with `auto: yes` but beets printed nothing from it, a warning says the file wasn't converted
- the Navidrome scan starting and finishing, and whether each downloaded track was found afterwards. When an imported track still can't be matched, the CLI lists the closest Navidrome search results and their match scores
- every track added to or removed from a playlist

A `doesn't exist; check SLSKD_DOWNLOADS_DIR` failure means slskd reports a finished download that jspf-sync can't see on disk, so the downloads folder setting (or the mount) is wrong.

## Build and test

```
cargo build --release     # target/release/jspf-sync (or ./build.sh)
cargo test                # core + CLI
cargo clippy --all-targets -- -D warnings
```

The core tests cover JSPF parsing, ListenBrainz listing parsing and write-back helpers, slskd response shapes and candidate ranking, beets config editing, Subsonic helpers and the sync-mode planner. The CLI tests cover matching, the existing-playlist prompts and flags, the sync history file, two-way ListenBrainz pushes, the picker's merge and save logic, settings validation and secret handling, the settings file (including dropping obsolete keys), the runner's skip/retry and target decisions, and `.env` writing. Integration tests run against mock HTTP servers and a fake `beet` script: `cli/tests/slskd.rs` (the slskd client, peer fallback, and cancelling transfers on timeout or at the overall deadline), `cli/tests/beets.rs` (imports and the review folder), `cli/tests/serve.rs` and `cli/tests/standalone.rs` (the page's API end to end, the runner syncing a ListenBrainz playlist, downloading through slskd and beets, the review workflow), and `cli/tests/clients.rs` (the Navidrome client and a dry run).

## Releases

`.github/workflows/release.yml` builds, tests and publishes binaries for `aarch64-apple-darwin`, `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu`, plus a `checksums-sha256.txt`. There are two ways to start it:

- **Actions tab, Release, Run workflow**, pick `patch`, `minor` or `major`. It bumps from the latest `v*` tag, builds every target, and only after all of them pass commits the new version to `cli/Cargo.toml` and `core/Cargo.toml`, pushes `main`, and tags it. If `main` is protected, add a `RELEASE_PAT` secret that can push to it.
- **Push a tag** like `v0.2.0`. The build stamps the tag's version into the binary, but nothing is committed back, so bump both manifests yourself if you want the repo to match.

macOS signing and notarization are optional. Set `APPLE_CERTIFICATE_P12`, `APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY`, `APPLE_NOTARY_KEY`, `APPLE_NOTARY_KEY_ID` and `APPLE_NOTARY_ISSUER_ID` to turn them on; without them the macOS binary ships unsigned.

## Caveats

- slskd is driven through its REST API (`/api/v0/...`); other slskd versions may differ, and unexpected responses are reported instead of guessed at.
- When beets finds no close match, the download is parked in the review folder and the track is reported as "needs review". The CLI picks a fixed track up on a rerun, and the server on its next check.
- Sync history is shared between the CLI and the server when they run from the same directory (`.jspf-sync-state.json`).
- The server syncs one playlist at a time, and a playlist with missing tracks waits up to 30 minutes for downloads, so a big first round can take a while. Watched playlists with no saved choice always use the default (the playlist with the same name, one-way).
- If an edit can't be written back to ListenBrainz (no MusicBrainz id, a failed request, or not your playlist), it stays in Navidrome only and isn't retried.
