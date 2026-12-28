#!/bin/bash
# Compares droidvm with Google's emulator on a throwaway device, one start at a time. Nothing of yours is changed.
# usage: bench/compare.sh [starts of each, default 3] [full: also CPU, memory, scrolling and copying, 2 minutes each]
# IMAGE, WIDTH, HEIGHT, DENSITY, CPUS, RAM_MB and MODES ("droidvm host auto snapshot") change what is compared.
set -u
cd "$(dirname "$0")/.."
SDK="$(cd "${SDK:-$HOME/Library/Android/sdk}" && pwd -P)"
IMAGE="${IMAGE:-android-37.2/google_apis_playstore_ps16k/arm64-v8a}"
WIDTH="${WIDTH:-1080}" HEIGHT="${HEIGHT:-2400}" DENSITY="${DENSITY:-420}" CPUS="${CPUS:-4}" RAM_MB="${RAM_MB:-3072}"
MODES="${MODES:-droidvm host auto snapshot}" ROUNDS="${1:-3}" FULL="${2:-}"
DROIDVM="$PWD/target/droidvm.app/Contents/Helpers/droidvm" ADB="$SDK/platform-tools/adb" SERIAL=emulator-5580

[ -x "$DROIDVM" ] || { echo "Build droidvm first: scripts/launcher.sh --no-open" >&2; exit 1; }
[ -d "$SDK/system-images/$IMAGE" ] || { echo "Not installed: $IMAGE" >&2; exit 1; }
if pgrep -x droidvm >/dev/null || pgrep qemu-system >/dev/null; then echo "Close the other emulators first" >&2; exit 1; fi

WORK="$(mktemp -d)"
trap '"$ADB" -s $SERIAL emu kill >/dev/null 2>&1; gone; rm -rf "$WORK"' EXIT
export ANDROID_AVD_HOME="$WORK/avd" ANDROID_HOME="$SDK" ANDROID_SDK_ROOT="$SDK"
mkdir -p "$WORK/avd/bench.avd"
printf 'avd.ini.encoding=UTF-8\npath=%s\ntarget=android\n' "$WORK/avd/bench.avd" > "$WORK/avd/bench.ini"
cat > "$WORK/avd/bench.avd/config.ini" <<CONFIG
AvdId=bench
PlayStore.enabled=true
abi.type=arm64-v8a
disk.dataPartition.size=10G
hw.camera.back=none
hw.camera.front=none
hw.cpu.arch=arm64
hw.cpu.ncore=$CPUS
hw.gpu.enabled=yes
hw.keyboard=yes
hw.lcd.density=$DENSITY
hw.lcd.height=$HEIGHT
hw.lcd.width=$WIDTH
hw.mainKeys=no
hw.ramSize=$RAM_MB
image.sysdir.1=system-images/$IMAGE/
tag.id=$(echo "$IMAGE" | cut -d/ -f2 | sed 's/_ps16k//')
CONFIG

now() { perl -MTime::HiRes=time -e 'printf "%.3f", time'; }
calc() { awk "BEGIN { printf \"%.${2:-2}f\", $1 }"; }
vm() { pgrep -f "$WORK/data|qemu-system-aarch64.*-avd bench"; }
gone() { while vm >/dev/null; do sleep .05; done; }
# With the helper that Google's emulator starts for Wi-Fi and Bluetooth.
all() { { vm; pgrep netsimd; } | paste -sd, -; }
cpu_secs() { ps -o cputime= -p "$(all)" | awk -F'[:.]' '{ s += $(NF-2) * 60 + $(NF-1) + $NF / 100 } END { print s }'; }
shell() { "$ADB" -s $SERIAL shell "$@"; }

start() {
  case $1 in
    droidvm) "$DROIDVM" --sdk-image "$SDK/system-images/$IMAGE" --data-dir "$WORK/data" --width "$WIDTH" --height "$HEIGHT" \
      --density "$DENSITY" --cpus "$CPUS" --ram-mb "$RAM_MB" --fps 60 --headless --mute --adb-port 5581 ;;
    snapshot) "$SDK/emulator/emulator" -avd bench -port 5580 -no-window -no-audio -gpu host ;;
    *) "$SDK/emulator/emulator" -avd bench -port 5580 -no-window -no-audio -no-snapshot -gpu "$1" ;;
  esac > "$WORK/log" 2>&1 &
  local from; from=$(now)
  for _ in $(seq 1200); do
    [ "$(shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = 1 ] && { calc "$(now) - $from"; return; }
    sleep .1
  done
  echo "did not start: $(tail -1 "$WORK/log")"
}

stop() {
  local from; from=$(now)
  "$ADB" -s $SERIAL emu kill >/dev/null 2>&1; gone
  calc "$(now) - $from"
}

measure() {
  local c t c2 t2 size=300
  sleep 75
  c=$(cpu_secs) t=$(now); sleep 20; c2=$(cpu_secs) t2=$(now)
  echo "  idle: $(calc "($c2 - $c) / ($t2 - $t) * 100" 0)% CPU"
  echo "  memory: $(for p in $(all | tr , ' '); do top -l 1 -pid "$p" -stats mem | tail -1; done | paste -sd+ -)"
  shell "settings put system screen_off_timeout 1800000; am start -W -a android.settings.SETTINGS" >/dev/null; sleep 4
  shell dumpsys gfxinfo com.android.settings reset >/dev/null
  c=$(cpu_secs) t=$(now)
  shell "for i in 1 2 3 4 5 6 7 8 9 10 11 12; do
    input swipe $((WIDTH / 2)) $((HEIGHT * 4 / 5)) $((WIDTH / 2)) $((HEIGHT / 5)) 400
    input swipe $((WIDTH / 2)) $((HEIGHT / 5)) $((WIDTH / 2)) $((HEIGHT * 4 / 5)) 400; done"
  c2=$(cpu_secs) t2=$(now)
  echo "  scrolling: $(calc "($c2 - $c) / ($t2 - $t) * 100" 0)% CPU, $(shell dumpsys gfxinfo com.android.settings | grep -E 'Total frames|Janky frames:|^50th percentile' | tr -s '\r\n' ' ')"
  [ -f "$WORK/blob" ] || dd if=/dev/urandom of="$WORK/blob" bs=1m count=$size 2>/dev/null
  t=$(now); "$ADB" -s $SERIAL push "$WORK/blob" /data/local/tmp/blob >/dev/null 2>&1
  t2=$(now); echo "  push: $(calc "$size / ($t2 - $t)" 0) MB/s"
  t=$(now); "$ADB" -s $SERIAL pull /data/local/tmp/blob "$WORK/back" >/dev/null 2>&1
  t2=$(now); echo "  pull: $(calc "$size / ($t2 - $t)" 0) MB/s"
  shell rm /data/local/tmp/blob
}

echo "First start of a new device, which is slower"
for mode in $MODES; do
  case $mode in auto) continue ;; esac  # the same device as host
  echo "$mode: $(start "$mode") s"; sleep 3; stop >/dev/null
done
for round in $(seq "$ROUNDS"); do
  echo "Round $round"
  for mode in $MODES; do
    echo "$mode: started in $(start "$mode") s"
    if [ "$FULL" = full ]; then measure; else sleep 3; fi
    echo "  shut down in $(stop) s"
  done
done
