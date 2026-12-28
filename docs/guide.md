# droidvm guide

## How it works

1. **Hardware In-Kernel GICv3 (`hv_gic_create`)** — Zero userspace GIC emulation, zero Big QEMU Lock (BQL), zero `pthread_kill` IPI storms, zero VM exits on `WFI` or timer ticks.
2. **Lock-Free Per-vCPU & Async VirtIO Architecture** — Each vCPU runs independently; `virtio-gpu` executes on a dedicated FIFO worker thread with async multi-timeline fences and zero-copy `hv_vm_map` host-visible blobs.
3. **Pure Metal GPU & Native Display Pipeline** — Loads the SDK's `libgfxstream_backend.dylib` with **ANGLE-on-Metal** for OpenGL ES. gfxstream draws straight into the Metal layer of a native Cocoa `NSWindow`: no copy, no Qt, no Chromium. The guest display runs at the Mac display's rate, up to 120 Hz. Guest Vulkan is off, as in the stock macOS emulator. Compiled shaders are cached in `~/.cache/droidvm/shaders`.
4. **Native Touch & Keyboard (`virtio-input`)** — Exposes `DroidVM Touchscreen` (`TOUCH | TOUCH_MT`) and `DroidVM Keyboard` (`KEYBOARD | ALPHAKEY`) directly to Android's `InputFlinger`.
5. **APFS Copy-on-Write Disks (`clonefile`)** — Instant, zero-copy sparse raw disk snapshots handled natively by APFS instead of `qcow2` L2-cache thrashing.
6. **Stock Android SDK Image Compatibility** — Directly boots unmodified `arm64-v8a` images from `~/Library/Android/sdk/system-images/` (`kernel-ranchu`, `ramdisk.img`, `system.img`, `vendor.img`) with `#BOOTCONFIG` + `adbkey.pub` injection and a `virtio-vsock` ADB bridge.

## Android versions

| Image | First start | Later starts | Notes |
|---|---|---|---|
| Android 17 (API 37.2), Google Play | 8 – 16 s | 3 – 5 s | |
| Android 13 (API 33), Android TV | 12 – 18 s | 6 – 9 s | Arrow keys, Enter and `Esc` work as the remote |
| Android 9 (API 28), Google APIs | 4 – 5 s | 3 – 5 s | At most 4 cores |
| Android 7 (API 24), Google APIs | 4 – 7 s | 2.5 – 3 s | At most 4 cores |

Measured on 28 December 2026 with other programs running; the lower numbers are from quieter moments.

Other versions from API 24 on use the same parts but have not been tried. `src/board.rs` lists what differs between them.

The first launch after installing droidvm compiles shaders and takes 9 – 13 s, once.

## Launcher

`droidvm.app` creates, starts and manages devices. It is a native Metal app built with [Rune](https://github.com/anomalyco/rune).

```bash
./scripts/launcher.sh            # builds target/droidvm.app and opens it
./scripts/launcher.sh --no-open  # only builds it
```

Drag `target/droidvm.app` to `/Applications` to keep it. The app contains droidvm, but still needs the Android SDK for the system image, the graphics library and `adb`.

- **New device** (`Cmd+N`) picks a name and a system image. Each device is a folder in `~/.cache/droidvm/instances`, so devices made on the command line show up too.
- **Settings** are screen (phone, tall phone, tablet, TV, car), smoothness, memory, cores, space for apps, sound, microphone and whether to show a window. They apply on the next start.
- **Erase** starts a device over. That is also how a device gets a different amount of space.
- **Install an app** by dropping an `.apk` on the window or with *Install app…*.
- Devices keep running when the launcher quits, and it finds them again when it opens.
- **Delete** moves a device to the Trash, and *Erase* its old disks.

`DROIDVM_DEVICES` points the launcher at another devices folder and `DROIDVM_BIN` at another droidvm.

## In place of Google's emulator

Tools that start virtual devices by the SDK's `emulator` command, such as T3 Code, Expo and Gradle, can use droidvm without knowing it:

```bash
./scripts/launcher.sh --no-open   # builds the app, which holds the new `emulator`
./scripts/sdk.sh                  # makes ~/.droidvm/sdk: links to the real SDK, but with that `emulator`
export ANDROID_HOME=~/.droidvm/sdk ANDROID_SDK_ROOT=~/.droidvm/sdk
```

- `emulator -list-avds` lists the devices of Android Studio and of the launcher. `emulator -avd NAME` starts one in droidvm. A device from Android Studio starts empty the first time, as one of the launcher's with the same name, image and screen; the original is not touched.
- Google's emulator still runs what droidvm cannot: Android versions it was not tried with, and options it does not know. `DROIDVM_EMULATOR=google` always picks it.
- droidvm shows up as `emulator-5554` and so on, as it should: it has the control console (`adb emu avd name`, `kill`, `rotate`, `sensor set acceleration`, `geo fix`) and the part of the gRPC service that shows the screen (`getScreenshot`, `streamScreenshot`).
- It needs `target/droidvm.app` to stay where it is.

## Build & Run

```bash
# Launch with native macOS Metal display window + multitouch + keyboard + ADB on port 5555
./scripts/run.sh \
  --sdk-image ~/Library/Android/sdk/system-images/android-37.2/google_apis_playstore_ps16k/arm64-v8a \
  --data-dir ~/.cache/droidvm/instances/pixel-api37

# Headless mode (CI / benchmarks / ADB-only)
./scripts/run.sh \
  --headless \
  --sdk-image ~/Library/Android/sdk/system-images/android-37.2/google_apis_playstore_ps16k/arm64-v8a \
  --data-dir ~/.cache/droidvm/instances/pixel-api37

# droidvm registers itself with adb once Android has booted
adb -s emulator-5554 shell
```

`--width`, `--height`, `--density`, `--fps`, `--ram-mb`, `--cpus`, `--data-gb`, `--mute`, `--microphone`, `--adb-port` and `--name` change the defaults; `--help` lists everything. With an odd `--adb-port` from 5555 to 5683 the device is `emulator-<port - 1>`, with any other `127.0.0.1:<port>`.

### Window Shortcuts

- **Click & Drag:** Single-finger touch / swipe (`virtio-input` multitouch)
- **Typing / Arrow Keys / Enter / Backspace:** Native keyboard (`virtio-input` keyboard)
- **`Esc` or `Cmd+[`:** Android Back
- **`Cmd+H`:** Android Home
- **`Cmd+R`:** Android Recents
- **`Cmd+P`:** Power Button
- **`Cmd+Q`, closing the window or `Ctrl-C`:** Shuts Android down cleanly. Do it twice, or wait 8 seconds, to cut the power

> Note: macOS requires the `com.apple.security.hypervisor` entitlement on the binary. `scripts/run.sh` builds and ad-hoc signs with `entitlements.plist` automatically.

## Network

Android gets `10.0.2.15` or a neighbour behind `10.0.2.2`, which is this Mac: a server on `localhost:3000` here is `http://10.0.2.2:3000` there. Connections go out as the Mac's own, so a VPN and its DNS apply too. Nothing outside can reach the guest except through `adb`.

## Known Gaps

- `/data` cannot be resized, because Android encrypts it. New devices get 10 GB unless told otherwise; older ones keep their 2 GB until they are erased.
- The microphone is off by default, and recording from a real one has not been tried yet.
- No camera, and no Vulkan inside Android.
- Android 9 has Wi-Fi switched on but does not join by itself. It is online through its mobile network.
- How the clock behaves after the Mac has slept has not been tried.
