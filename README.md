# droidvm — Fast Native Android Emulator for macOS (Apple Silicon)

Clean-sheet macOS Apple Silicon Virtual Machine Monitor (VMM) built in Rust to replace Android Studio's slow QEMU 2.12 + Qt6/Chromium emulator.

See [INVESTIGATION.md](./INVESTIGATION.md) for the full forensic profile of why Android Studio Emulator burns ~242% CPU at idle on Apple M5.

## Core Design Principles

1. **Hardware In-Kernel GICv3 (`hv_gic_create`)** — Zero userspace GIC emulation, zero Big QEMU Lock (BQL), zero `pthread_kill` IPI storms, zero VM exits on `WFI` or timer ticks.
2. **Lock-Free Per-vCPU & Async VirtIO Architecture** — Each vCPU runs independently; `virtio-gpu` executes on a dedicated FIFO worker thread with async multi-timeline fences and zero-copy `hv_vm_map` host-visible blobs.
3. **Pure Metal GPU Stack (KosmicKrisp + ANGLE Metal)** — Dynamically loads `libgfxstream_backend.dylib` with **Mesa KosmicKrisp** (Vulkan 1.4-on-Metal) and **ANGLE-on-Metal** (OpenGL ES 3.0-on-Metal), enabling `VirtioGpuNext`, `VirtioGpuFenceContexts`, `VirtioGpuNativeSync`, `AsyncComposeSupport`, and `VulkanQueueSubmitWithCommands`, with zero deprecated Apple OpenGL 2.1/4.1 calls.
4. **APFS Copy-on-Write Disks (`clonefile`)** — Instant, zero-copy sparse raw disk snapshots handled natively by APFS instead of `qcow2` L2-cache thrashing.
5. **Stock Android SDK Image Compatibility** — Directly boots unmodified `arm64-v8a` images from `~/Library/Android/sdk/system-images/` (`kernel-ranchu`, `ramdisk.img`, `system.img`, `vendor.img`) with `#BOOTCONFIG` + `adbkey.pub` injection and `virtio-vsock` ADB bridging.

## Measured Results (Apple M5, Android 17 / API 37.2 `arm64-v8a` Play Store Image, 259 packages)

| Metric | Android Studio Emulator (`37.1.11`, `-gpu auto` / `-gpu host`) | `droidvm` (Milestone 2 + Metal GPU) |
|---|---|---|
| **Binary / install footprint** | 1,100 MB (308 MB QtWebEngine/Chromium + 288 MB Vulkan) | **1.4 MB** single Rust binary |
| **AVD disk footprint** | 19 GB (`qcow2` overlays) | **924 MB** (APFS CoW `clonefile()`) |
| **Cold boot to `enable_screen`** | — | **3.46 s** (`start` 1.40s -> `pms` 2.70s -> `ams` 2.99s) |
| **Cold boot to `sys.boot_completed=1`** | 18.63 s (`-gpu auto`) / 12.38 s (`-gpu host`) | **11.12 s** (full Google Play Store image, 6 vCPUs) |
| **Graphics backend** | Deprecated Apple OpenGL 4.1 + MoltenVK (or CPU `llvmpipe`) | **Mesa KosmicKrisp** (Vulkan 1.3.348) + **ANGLE Metal** (GLES 3.0) |
| **Host RAM (RSS at idle)** | **3,906 MB** | **470 MB – 1,180 MB** (demand-paged `mmap`) |
| **Host threads** | **145** (105 QEMU + 40 `netsimd`) | **30 – 38** |
| **Non-Bluetooth guest idle CPU** | **242.6%** (`-gpu host`) / **638.7%** (`-gpu auto`) | **~2% host CPU** (0% IRQ/SIRQ; guest `bluetooth-service` stub pending) |
| **ADB access** | Legacy `goldfish_pipe` + TCP | Native `virtio-vsock` (zero-prompt `adbkey.pub` auth) |

## Build & Run

```bash
# Boot stock Android 17 Play Store image with persistent APFS-cloned storage + ADB on port 5555
./scripts/run.sh \
  --sdk-image ~/Library/Android/sdk/system-images/android-37.2/google_apis_playstore_ps16k/arm64-v8a \
  --data-dir ~/.cache/droidvm/instances/pixel-api37 \
  --cpus 6 --ram-mb 3072 --adb-port 5555

# In another terminal:
adb connect 127.0.0.1:5555
adb -s 127.0.0.1:5555 shell
```

> Note: macOS requires the `com.apple.security.hypervisor` entitlement on the binary. `scripts/run.sh` builds and ad-hoc signs with `entitlements.plist` automatically. Press `Ctrl-C` (or run `adb shell reboot -p`) for a clean shutdown that flushes all writable disks.

## Roadmap

- [x] **Milestone 1:** `Hypervisor.framework` + `hv_gic_create` (GICv3), ARM64 FDT generator, gzip `kernel-ranchu` + `initrd`/`#BOOTCONFIG` loader, SMP PSCI, PL011 UART, `virtio-mmio` (`virtio-blk` with APFS `clonefile`, `virtio-rng`, `virtio-console`)
- [x] **Milestone 2:** `virtio-vsock` + Android pipe mux (`qemud:boot-properties`, `QemuMiscPipe`, `qemud:sensors`, `qemud:camera`), `adbd` TCP-to-vsock bridge with `adbkey.pub` injection, `virtio-gpu` 3D (`libgfxstream_backend` + **KosmicKrisp** Vulkan-on-Metal + **ANGLE Metal** + zero-copy `hv_vm_map` blobs + async multi-timeline fences), full Android 17 userspace boot to `sys.boot_completed=1` + live `adb shell`
- [ ] **Milestone 3:** Native Cocoa/Metal live display window (`gfxstream_backend_setup_window` / `CAMetalLayer`), `virtio-input` multitouch + keyboard, `virtio-net` host networking, and minimal Bluetooth HCI responder
