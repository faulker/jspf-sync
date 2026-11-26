# jspf-sync

Turn your [ListenBrainz](https://listenbrainz.org) playlists into real playlists in your own [Navidrome](https://www.navidrome.org) music server, even when you don't own all the songs yet.

jspf-sync looks at a playlist, works out which songs you're missing, downloads them from Soulseek, adds them to your music library, and then builds the playlist in Navidrome in the right order. Leave it running and it keeps your playlists up to date on its own.

![The playlists page](docs/screenshots/playlists.png)

## What you need

jspf-sync connects a few tools together, so you'll need these set up first:

- **[Navidrome](https://www.navidrome.org)**, the music server where your playlists end up.
- **[slskd](https://github.com/slskd/slskd)**, which downloads songs from Soulseek. Its downloads folder has to be reachable from the computer running jspf-sync.
- **[beets](https://beets.io)**, which tags and files new songs into your music library. Install it with `pipx install beets`. Make sure Navidrome scans the same folder beets puts music in.
- **[Rust](https://rustup.rs)**, only needed to build jspf-sync.
- A **[ListenBrainz](https://listenbrainz.org)** account is optional, but it's the easiest way to pick playlists.

## Install

```
git clone https://github.com/faulker/jspf-sync.git
cd jspf-sync
./build.sh
```

That creates the app at `target/release/jspf-sync`.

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

![The setup wizard](docs/screenshots/setup-wizard.png)

**Need an slskd API key?** Click "How do I get one?" on the slskd step. It makes a key for you and shows exactly what to paste into slskd's settings file.

You can change any of this later under **Settings**.

![Settings](docs/screenshots/settings.png)

## Using it

1. Go to **All playlists**. Your ListenBrainz playlists show up here. You can also paste a playlist link or upload a `.jspf` file.
2. Tick the playlists you want to sync.
3. Press **Sync** (or wait, it checks on a schedule).

jspf-sync finds each song in your library, downloads the ones you don't have, and creates the playlist in Navidrome. Click a playlist's name to see every track and whether it's in your library.

![A playlist's page](docs/screenshots/playlist-page.png)

If a song can't be found, you can **Retry** it, **Ignore** it, or **Link** it to a song you already have. The **Downloads** page shows what's downloading right now, and **Logs** shows everything that happened.

## Other things it can do

- **Albums**: browse your library, see which albums are missing songs, and fill them in.
- **Add**: download an album or song from a link or a Soulseek search.
- **Command line**: sync a single playlist from the terminal with `jspf-sync <file or URL>`.
- **Run in the background**: on Linux, `sudo jspf-sync daemon install` sets it up to start automatically.
- **Login**: add a password under Settings, Security, if other people can reach the page.

## Want more detail?

Everything else (all the options, how matching works, the files it creates, the command line, building and running tests) is in the [full reference](docs/advanced.md).
