#!/usr/bin/env bash
# Makes ~/.droidvm/sdk: links to everything in the Android SDK, except that its `emulator` starts droidvm. Point
# ANDROID_HOME at it to have tools use droidvm. The SDK itself is not changed. Run it again after moving either one, or
# when the SDK gets a new top-level folder.
# usage: scripts/sdk.sh [path of the Android SDK]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OURS="$ROOT/target/droidvm.app/Contents/Helpers/emulator"
SDK="$(cd "${1:-$HOME/Library/Android/sdk}" && pwd -P)"
DEST="$HOME/.droidvm/sdk"

[ -x "$OURS" ] || { echo "Build the app first: scripts/launcher.sh --no-open" >&2; exit 1; }
[ -d "$SDK/platform-tools" ] || { echo "Not an Android SDK: $SDK" >&2; exit 1; }
mkdir -p "$DEST/emulator"
[ "$SDK" != "$(cd "$DEST" && pwd -P)" ] || { echo "Give the path of the real Android SDK" >&2; exit 1; }

# Replaces links only, so nothing that a tool put here is lost.
link() { if [ -L "$2" ] || [ ! -e "$2" ]; then ln -sfn "$1" "$2"; else echo "Kept $2, which is not a link" >&2; fi; }
for entry in "$SDK"/* "$SDK"/.[!.]*; do
  [ -e "$entry" ] && [ "$(basename "$entry")" != emulator ] && link "$entry" "$DEST/$(basename "$entry")"
done
for entry in "$SDK"/emulator/*; do
  [ -e "$entry" ] && [ "$(basename "$entry")" != emulator ] && link "$entry" "$DEST/emulator/$(basename "$entry")"
done
link "$OURS" "$DEST/emulator/emulator"
echo "Made $DEST from $SDK"
