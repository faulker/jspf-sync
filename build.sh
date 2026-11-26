#!/usr/bin/env bash
# Build the jspf-sync CLI in release mode.
#   ./build.sh          native build (target/release/jspf-sync)
#   ./build.sh linux    static Linux amd64 build via cargo-zigbuild
#                       (target/x86_64-unknown-linux-musl/release/jspf-sync)
#   ./build.sh all      both
set -euo pipefail
cd "$(dirname "$0")"

LINUX_TARGET=x86_64-unknown-linux-musl

# Build for the host machine.
build_native() {
    cargo build --release -p jspf-sync
    echo "Built $(pwd)/target/release/jspf-sync"
}

# Cross-compile a static Linux amd64 binary, failing early if a tool is missing.
build_linux() {
    command -v zig >/dev/null || { echo "error: zig not found (brew install zig)" >&2; exit 1; }
    command -v cargo-zigbuild >/dev/null || { echo "error: cargo-zigbuild not found (cargo install cargo-zigbuild)" >&2; exit 1; }
    rustup target list --installed | grep -q "^${LINUX_TARGET}$" || rustup target add "$LINUX_TARGET"
    # zig's linker warns about the -O1 flag rustc always passes; it's harmless.
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-A linker_messages" \
        cargo zigbuild --release -p jspf-sync --target "$LINUX_TARGET"
    echo "Built $(pwd)/target/${LINUX_TARGET}/release/jspf-sync"
}

case "${1:-native}" in
    native) build_native ;;
    linux)  build_linux ;;
    all)    build_native; build_linux ;;
    *) echo "usage: $0 [native|linux|all]" >&2; exit 1 ;;
esac
