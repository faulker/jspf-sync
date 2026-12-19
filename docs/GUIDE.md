# User guide

Setup, daily use, and filling in incomplete albums.

[Back to README](../README.md)

## What you need

jspf-sync connects a few tools together, so you'll need these set up first:

- **[Navidrome](https://www.navidrome.org)**, the music server where your playlists end up.
- **[slskd](https://github.com/slskd/slskd)**, which downloads songs from Soulseek. Its downloads folder has to be reachable from the computer running jspf-sync.
- **[beets](https://beets.io)**, which tags and files new songs into your music library. Install it with `pipx install beets`. Make sure Navidrome scans the same folder beets puts music in.
- **[Rust](https://rustup.rs)**, only needed to build jspf-sync.
- A **[ListenBrainz](https://listenbrainz.org)** account is optional, but it's the easiest way to pick playlists.

## Start it

Make a folder for jspf-sync to keep its settings in, then start the web page from inside it:

```
mkdir ~/music-sync
cd ~/music-sync
/path/to/jspf-sync/target/release/jspf-sync serve
```

Open **http://127.0.0.1:8765** in your browser.

## First-time setup

The first time you open the page, a setup wizard walks you through each step: connecting Navidrome, slskd, beets and ListenBrainz, and choosing how often to check for changes. Each step has a test button so you know it's working before moving on.

![The setup wizard](screenshots/setup-wizard.png)

**Need an slskd API key?** Click "How do I get one?" on the slskd step. It makes a key for you and shows exactly what to paste into slskd's settings file.

You can change any of this later under **Settings**.

![Settings](screenshots/settings.png)

## Using it

1. Go to **All playlists**. Your ListenBrainz playlists show up here. You can also paste a playlist link or upload a `.jspf` file.
2. Tick the playlists you want to sync.
3. Press **Sync** (or wait, it checks on a schedule).

jspf-sync finds each song in your library, downloads the ones you don't have, and creates the playlist in Navidrome. Click a playlist's name to see every track and whether it's in your library.

![A playlist's page](screenshots/playlist-page.png)

If a song can't be found, you can **Retry** it, **Ignore** it, or **Link** it to a song you already have. The **Downloads** page shows what's downloading right now, and **Logs** shows everything that happened.

## Fill in incomplete albums

Lots of libraries have albums with a few songs missing. jspf-sync can find them and download just the songs you don't have.

1. Go to **Incomplete** and press **Rescan library**. jspf-sync compares each album in your library with its full tracklist on [MusicBrainz](https://musicbrainz.org). The first scan of a big library can take a while.
2. You'll get a list of every album that's missing songs, with a count of how many.
3. Press **Download missing** on an album, or **Download every album** to do them all. Only the missing songs are downloaded, and they're added to the album you already have.

![Incomplete albums](screenshots/incomplete-albums.png)

Click an album's name to see every song on it, which ones you have, and which are missing. From there you can download a single song, re-download a bad copy, fix tags, or **Ignore** songs you don't want (like bonus tracks) so the album stops showing as incomplete.

![An album's page](screenshots/album-page.png)

**All albums** lists everything in your library. If beets ever splits one album into two, tick both and use **Merge selected** to put them back together.

Only albums that beets has matched to MusicBrainz can be checked. If your music was never imported with beets, see [Incomplete albums](advanced.md#incomplete-albums) in the full reference for how to add it.

## Other things it can do

- **Add**: download a whole album or a single song from a link or a Soulseek search.
- **Command line**: sync a single playlist from the terminal with `jspf-sync <file or URL>`.
- **Run in the background**: on Linux, `sudo jspf-sync daemon install` sets it up to start automatically.
- **Login**: add a password under Settings, Security, if other people can reach the page.

## Want more detail?

Everything else (all the options, how matching works, the files it creates, the command line, building and running tests) is in the [full reference](advanced.md).
