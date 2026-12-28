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

codesign --sign - --entitlements "$ROOT/entitlements.plist" --force "$BIN"
exec "$BIN" "$@"
