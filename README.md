# droidvm — Fast Native Android Emulator for macOS (Apple Silicon)

Clean-sheet macOS Apple Silicon Virtual Machine Monitor (VMM) built in Rust + native Cocoa/Metal to replace Android Studio's slow QEMU 2.12 + Qt6/Chromium emulator.

See [INVESTIGATION.md](./INVESTIGATION.md) for the full forensic profile of why Android Studio Emulator burns ~242% CPU at idle on Apple M5.

## Core Design Principles

1. **Hardware In-Kernel GICv3 (`hv_gic_create`)** — Zero userspace GIC emulation, zero Big QEMU Lock (BQL), zero `pthread_kill` IPI storms, zero VM exits on `WFI` or timer ticks.
2. **Lock-Free Per-vCPU & Async VirtIO Architecture** — Each vCPU runs independently; `virtio-gpu` executes on a dedicated FIFO worker thread with async multi-timeline fences and zero-copy `hv_vm_map` host-visible blobs.
3. **Pure Metal GPU & Native Display Pipeline** — Dynamically loads `libgfxstream_backend.dylib` with **Mesa KosmicKrisp** (Vulkan 1.4-on-Metal) and **ANGLE-on-Metal** (OpenGL ES 3.0-on-Metal), delivering frames via `FrameBuffer::setPostCallback` straight into a double-buffered **`IOSurface` / `CALayer`** inside a lightweight native Cocoa `NSWindow` (App Nap disabled via `NSActivityLatencyCritical`, zero Qt6/Chromium).
4. **Native Touch & Keyboard (`virtio-input`)** — Exposes `DroidVM Touchscreen` (`TOUCH | TOUCH_MT`) and `DroidVM Keyboard` (`KEYBOARD | ALPHAKEY`) directly to Android's `InputFlinger`.
5. **APFS Copy-on-Write Disks (`clonefile`)** — Instant, zero-copy sparse raw disk snapshots handled natively by APFS instead of `qcow2` L2-cache thrashing.
6. **Stock Android SDK Image Compatibility** — Directly boots unmodified `arm64-v8a` images from `~/Library/Android/sdk/system-images/` (`kernel-ranchu`, `ramdisk.img`, `system.img`, `vendor.img`) with `#BOOTCONFIG` + `adbkey.pub` injection and `300+ MB/s` `virtio-vsock` ADB bridging.

## Measured Results (Apple M5, Android 17 / API 37.2 `arm64-v8a` Play Store Image, 259 packages)

| Metric | Android Studio Emulator (`37.1.11`) | `droidvm` (Live Metal GUI) |
|---|---|---|
| **Binary / install footprint** | 1,100 MB (308 MB QtWebEngine/Chromium + 288 MB Vulkan) | **1.4 MB** single native binary |
| **AVD disk footprint** | 19 GB (`qcow2` overlays) | **924 MB** (APFS CoW `clonefile()`) |
| **Cold boot to `enable_screen`** | — | **3.46 s** (`start` 1.40s → `pms` 2.70s → `ams` 2.99s) |
| **Cold boot to `sys.boot_completed=1`** | 18.63 s (`-gpu auto`) / 12.38 s (`-gpu host`) | **10.43 s – 11.12 s** (full Google Play Store image) |
| **Graphics backend** | Deprecated Apple OpenGL 4.1 + MoltenVK (or CPU `llvmpipe`) | **Mesa KosmicKrisp** (Vulkan 1.3.348) + **ANGLE Metal** (GLES 3.0) → **`IOSurface` Metal** |
| **Host threads** | **145** (105 QEMU + 40 `netsimd`) | **30 – 43** |
| **Non-Bluetooth idle CPU** | **242.6%** (`-gpu host`) / **638.7%** (`-gpu auto`) | **~2% host CPU** (0% IRQ/SIRQ; guest `bluetooth-service` HCI stub pending) |
| **ADB throughput (`adb pull`)** | Legacy `goldfish_pipe` + TCP | **309 – 339 MB/s** over native `virtio-vsock` |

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

# Connect ADB in another terminal (zero-prompt auth via ~/.android/adbkey.pub)
adb connect 127.0.0.1:5555
adb -s 127.0.0.1:5555 shell
```

### Window Shortcuts

- **Click & Drag:** Single-finger touch / swipe (`virtio-input` multitouch)
- **Typing / Arrow Keys / Enter / Backspace:** Native keyboard (`virtio-input` keyboard)
- **`Esc` or `Cmd+[`:** Android Back
- **`Cmd+H`:** Android Home
- **`Cmd+R`:** Android Recents
- **`Cmd+P`:** Power Button
- **`Cmd+Q` or Close Window / `Ctrl-C`:** Clean VM shutdown + disk flush

> Note: macOS requires the `com.apple.security.hypervisor` entitlement on the binary. `scripts/run.sh` builds and ad-hoc signs with `entitlements.plist` automatically.

## Roadmap

- [x] **Milestone 1:** `Hypervisor.framework` + `hv_gic_create` (GICv3), ARM64 FDT generator, gzip `kernel-ranchu` + `initrd`/`#BOOTCONFIG` loader, SMP PSCI, PL011 UART, `virtio-mmio` (`virtio-blk` with APFS `clonefile`, `virtio-rng`, `virtio-console`)
- [x] **Milestone 2:** `virtio-vsock` + Android pipe mux (`qemud:boot-properties`, `QemuMiscPipe`, `qemud:sensors`, `qemud:camera`), `adbd` TCP-to-vsock bridge (`309+ MB/s`) with `adbkey.pub` injection, `virtio-gpu` 3D (`libgfxstream_backend` + **KosmicKrisp** Vulkan-on-Metal + **ANGLE Metal** + zero-copy `hv_vm_map` blobs + async multi-timeline fences)
- [x] **Milestone 3:** Native Cocoa/Metal live display window (double-buffered `IOSurface` + `CALayer`, App Nap disabled), `virtio-input` multitouch touchscreen + keyboard
- [ ] **Milestone 4:** `virtio-net` host networking (`vmnet.framework` / userspace NAT), minimal Bluetooth HCI responder (to eliminate the guest `bluetooth-service` 100% spin and bring total host idle CPU to ~2%), and `virtio-snd` audio
