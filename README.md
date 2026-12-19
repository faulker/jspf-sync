<div align="center">

# jspf-sync

**Turn your ListenBrainz playlists into real playlists on your own Navidrome server.**

[![Release](https://img.shields.io/github/v/release/faulker/jspf-sync?style=flat-square)](https://github.com/faulker/jspf-sync/releases)
![Platform](https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey?style=flat-square)
![Built with](https://img.shields.io/badge/built%20with-Rust-orange?style=flat-square)

<img src="docs/screenshots/playlists.png" alt="jspf-sync playlists page" width="720">

</div>

## What it does

jspf-sync looks at a [ListenBrainz](https://listenbrainz.org) playlist, works out which songs you're missing, and downloads them from Soulseek. Then it adds them to your library and builds the playlist in [Navidrome](https://www.navidrome.org) in the right order. Leave it running and it keeps your playlists up to date.

## Why use it

- 🔄 **Playlists stay in sync.** It checks on a schedule and fills in new songs.
- 🎯 **Fills in gaps.** Finds albums with missing songs and downloads just those.
- 🖥️ **Simple web page.** A setup wizard walks you through every step.
- ⌨️ **CLI too.** Sync a single playlist from the terminal.

## Install

Download a binary (macOS Apple Silicon, Linux x86_64, Linux ARM64) from the [Releases page](https://github.com/faulker/jspf-sync/releases), unpack it with `tar -xzf`, and put `jspf-sync` on your PATH.

Or build it:

```bash
git clone https://github.com/faulker/jspf-sync.git
cd jspf-sync
./build.sh
```

You also need Navidrome, [slskd](https://github.com/slskd/slskd), and [beets](https://beets.io). See the [user guide](docs/GUIDE.md#what-you-need).

## Quick start

1. Make a folder for settings and start the server from inside it:
   ```bash
   mkdir ~/music-sync && cd ~/music-sync
   /path/to/jspf-sync/target/release/jspf-sync serve
   ```
2. Open **http://127.0.0.1:8765** and follow the setup wizard.
3. Tick the playlists you want under **All playlists** and press **Sync**.

<img src="docs/screenshots/setup-wizard.png" alt="jspf-sync setup wizard" width="720">

More: [User guide](docs/GUIDE.md) · [Full reference](docs/advanced.md)

## Development

```bash
./build.sh
cargo test
```

See [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) for setup, releases, and internals.

---

<div align="center">
<sub>Made by <a href="https://github.com/faulker">Winter Faulk</a> · <a href="https://github.com/faulker?tab=repositories">More projects</a></sub>
</div>
