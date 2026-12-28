#!/usr/bin/env bash
# Builds droidvm and its launcher into target/droidvm.app and opens it.
# --no-open only builds. Needs Rust; rustup fetches the launcher's toolchain (launcher/rust-toolchain.toml) by itself.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP="$ROOT/target/droidvm.app"

(cd "$ROOT" && cargo build --release)
(cd "$ROOT/launcher" && cargo build --release)

mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Helpers" "$APP/Contents/Resources"
# Copied under a new name and moved into place, so a running copy keeps the file it was started from.
put() { cp "$1" "$2.new" && mv -f "$2.new" "$2"; }
put "$ROOT/launcher/target/release/droidvm-launcher" "$APP/Contents/MacOS/droidvm-launcher"
put "$ROOT/target/release/droidvm" "$APP/Contents/Helpers/droidvm"
put "$ROOT/launcher/target/release/emulator" "$APP/Contents/Helpers/emulator"
put "$ROOT/launcher/assets/Info.plist" "$APP/Contents/Info.plist"
put "$ROOT/launcher/assets/AppIcon.icns" "$APP/Contents/Resources/AppIcon.icns"

# droidvm needs the hypervisor entitlement; the others do not.
codesign --force --sign - --entitlements "$ROOT/entitlements.plist" "$APP/Contents/Helpers/droidvm"
codesign --force --sign - "$APP/Contents/Helpers/emulator"
codesign --force --sign - "$APP"

echo "Built $APP"
[ "${1:-}" = "--no-open" ] || open "$APP"
