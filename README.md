# droidvm

A fast Android emulator for Apple Silicon Macs. It starts the stock Android SDK system images in about 4 seconds, with its own virtual machine written in Rust on Apple's Hypervisor.framework.

<img src="docs/window.png" width="260" alt="Android 17 running in a droidvm window">

## Compared with Google's emulator

| | droidvm | Google, `-gpu host` | Google, `-gpu auto` |
|---|---|---|---|
| Cold start | **3.9 s** (3.1 – 12.3) | 11.9 s (11.1 – 14.4) | 16.6 s (16.3 – 17.1) |
| Start from a snapshot | not available | 5.6 s (5.1 – 7.2) | not measured |
| Memory, with 3 GB for Android | **3.5 GB** | 6.9 – 7.3 GB | 7.0 – 7.2 GB |
| CPU when idle | **7 – 18%** | 18 – 29% | 13 – 17% |
| CPU while scrolling | **34 – 39%** | 48 – 111% | 398 – 466% |
| Time to draw a frame, median | **5 ms** | 17 – 46 ms | 17 – 27 ms |
| `adb pull` | **500 – 690 MB/s** | about 210 MB/s | 240 – 260 MB/s |
| `adb push` | 130 – 340 MB/s | 120 – 320 MB/s | 350 – 380 MB/s |
| Shutdown | about 1 s | about 1 s | about 1 s |

100% CPU is one core. Times to start are medians, with the fastest and slowest in brackets.

<details>
<summary>How this was measured</summary>

On 28 December 2026, on an Apple M5 with 16 GB and macOS 27.3.1, against emulator 37.1.11. Both ran the same Android 17 (API 37.2, Google Play) image at 1080 × 2400 and 60 Hz, with 4 cores, 3 GB, no window and no sound, taking turns. `-gpu auto` draws on the CPU when there is no window.

- **Starts** are from the command until `sys.boot_completed`: 10 for droidvm, 5 for each mode of Google's emulator and 7 from a snapshot. The first start of a new device is not included; it took 13 s in droidvm and 16 s in Google's.
- **Everything else** was measured twice, so take it as a rough range. Idle is over 20 s, a bit more than a minute after the start. Scrolling is 24 swipes through Settings.
- Other programs were running, which explains the wide ranges. droidvm's slowest starts were in the busiest moments.

[`bench/compare.sh`](bench/compare.sh) repeats it on your Mac.

</details>

### What droidvm does not have

Snapshots, a camera, Vulkan inside Android, foldables, more than one display, and support for Intel Macs. It is young, and was only tried on one Mac with Android 7, 9, 13 (TV) and 17.

## Use it

You need an Apple Silicon Mac with macOS 15 or later, Rust, Xcode's command line tools, and the Android SDK with its *Android Emulator* package and an `arm64-v8a` system image. droidvm uses the graphics library of that package.

```bash
git clone https://github.com/JosueRhea/droidvm && cd droidvm
./scripts/launcher.sh   # builds droidvm.app and opens it
```

There you create and start devices. They show up in `adb` as usual.

To have Expo, Gradle, T3 Code and other tools start droidvm instead of Google's emulator:

```bash
./scripts/sdk.sh
export ANDROID_HOME=~/.droidvm/sdk ANDROID_SDK_ROOT=~/.droidvm/sdk
```

Your Android SDK stays as it is. Devices from Android Studio keep their names and start empty.

## More

- [Guide](docs/guide.md): how it works, options, shortcuts, network and known gaps
- [Investigation](docs/investigation.md): why Google's emulator is slow on these Macs
- The launcher is built with [Rune](https://github.com/anomalyco/rune)

Not affiliated with Google. Android is a trademark of Google LLC.
