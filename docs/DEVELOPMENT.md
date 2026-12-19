# Development

Build, test, and release jspf-sync.

[Back to README](../README.md)

```bash
./build.sh                # target/release/jspf-sync
cargo test                # core + CLI
cargo clippy --all-targets -- -D warnings
```

`./build.sh linux` builds a static Linux amd64 binary (needs `zig` and `cargo-zigbuild`).

Releases are built by `.github/workflows/release.yml` (Actions tab, Release, Run workflow, or push a `v*` tag).

For the details (how matching works, files it creates, tests, release secrets, caveats), see the [full reference](advanced.md), especially [Build and test](advanced.md#build-and-test) and [Releases](advanced.md#releases).

## Original install section

The easiest way is to grab a prebuilt binary (macOS Apple Silicon, Linux x86_64, Linux ARM64) from the [Releases page](https://github.com/faulker/jspf-sync/releases), unpack it with `tar -xzf`, and put `jspf-sync` somewhere on your PATH. Each release includes a `checksums-sha256.txt` so you can verify the download.

Or build it yourself:

```
git clone https://github.com/faulker/jspf-sync.git
cd jspf-sync
./build.sh
```

That creates the app at `target/release/jspf-sync`.

