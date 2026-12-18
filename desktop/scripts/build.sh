#!/bin/bash
# Release build of the desktop app (plan §11): the kernel sidecar, the
# frontend, then the Tauri bundle (.app and .dmg, ad-hoc signed). Builds go
# to target/desktop-kernel and target/desktop-shell only, never to
# target/debug or target/release.
set -eu
desktop="$(cd "$(dirname "$0")/.." && pwd)"
repo="$(cd "$desktop/.." && pwd)"
triple=aarch64-apple-darwin
RUAGENT_BUILD_ID="$(uuidgen)"
test -n "$RUAGENT_BUILD_ID"
export RUAGENT_BUILD_ID

cd "$repo"
CARGO_TARGET_DIR="$repo/target/desktop-kernel" cargo build --release --target "$triple"
mkdir -p "$desktop/src-tauri/binaries"
cp "$repo/target/desktop-kernel/$triple/release/ruagent" "$desktop/src-tauri/binaries/ruagent-$triple"
test "$("$desktop/src-tauri/binaries/ruagent-$triple" --desktop-build-id)" = "$RUAGENT_BUILD_ID"

cd "$desktop"
npm ci
npm run build
CARGO_TARGET_DIR="$repo/target/desktop-shell" npx tauri build --target "$triple" "$@"
bundle="$repo/target/desktop-shell/$triple/release/bundle/macos/ruagent.app/Contents/MacOS"
test "$("$bundle/ruagent-desktop" --desktop-build-id)" = "$RUAGENT_BUILD_ID"
test "$("$bundle/ruagent" --desktop-build-id)" = "$RUAGENT_BUILD_ID"
echo "bundles: $repo/target/desktop-shell/$triple/release/bundle"
