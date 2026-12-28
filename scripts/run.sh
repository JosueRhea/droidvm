#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

PROFILE="${DROIDVM_PROFILE:-release}"
if [ "$PROFILE" = "debug" ]; then
  cargo build
  BIN="$ROOT/target/debug/droidvm"
else
  cargo build --release
  BIN="$ROOT/target/release/droidvm"
fi

codesign --sign - --entitlements "$ROOT/entitlements.plist" --force "$BIN" >/dev/null 2>&1

# If no --sdk-image or --kernel was passed, auto-detect the newest arm64-v8a Android SDK system image
if [ "$#" -eq 0 ]; then
  IMG="$(find "$HOME/Library/Android/sdk/system-images" -maxdepth 3 -type d -name arm64-v8a 2>/dev/null | sort -V | tail -n 1 || true)"
  if [ -z "$IMG" ]; then
    echo "No arm64-v8a Android SDK system image found under ~/Library/Android/sdk/system-images" >&2
    exit 1
  fi
  exec "$BIN" --sdk-image "$IMG" --data-dir "$HOME/.cache/droidvm/instances/pixel-api37"
fi

exec "$BIN" "$@"
