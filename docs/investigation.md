# Investigation: Why Android Studio Emulator Is Slow on macOS (Apple Silicon) & Replacement Architecture

**Measured on:** Apple M5 (10 cores, 16 GB unified RAM), macOS 27.3.1 (arm64)  
**Target inspected:** Android Emulator `37.1.11` (`build_id 15917651`) + `Pixel_9_Pro_XL` AVD (Android 17 / API 37.2 `arm64-v8a`, 16 KB page size, kernel `6.12.81-android16`)

> **Correction, 28 December 2026.** The CPU figures below were taken seconds after boot, while Android was still busy, so they do not show a settled idle. Measured again after more than a minute, the emulator used 13 – 29% of a core. The CPU cost of drawing without a window is real: about 400% while scrolling. The [README](../README.md) has a comparison under equal conditions. This text was written before droidvm, and some of its plans turned out differently.

---

## 1. Empirical Benchmarks (Live Runs on This Mac)

Cold-booting `Pixel_9_Pro_XL` (`-read-only -no-snapshot-load -no-snapshot-save -no-window -no-audio`):

| Metric | `-gpu auto` (current default in AVD launch params) | `-gpu host` (forced host GPU) |
|---|---|---|
| **Cold boot to `sys.boot_completed=1`** | **18.63 s** | **12.38 s** |
| **Selected Vulkan / GLES backend** | **Lavapipe (`llvmpipe` CPU) + SwANGLE (CPU)** | **MoltenVK + Apple OpenGL 4.1 (GLES 3.0)** |
| **CPU usage right after boot** | **638.7% CPU** | **242.6% CPU** (8 s after boot, home screen) |
| **Host RAM (RSS)** | 1.75 GB (immediately at boot) | **3.91 GB** (23.3% of 16 GB Mac) |
| **Host threads (`qemu` + `netsimd`)** | 100+ (`netsimd` alone = 40 threads) | **145 threads** (105 in QEMU + 40 in `netsimd`) |
| **Disk footprint (`Pixel_9_Pro_XL.avd`)** | **19 GB** (`14 GB` qcow2 + `3.9 GB` snapshot) | Same |
| **Emulator binary install size** | **1.1 GB** (455 MB Qt6 + 288 MB Vulkan + 65 MB ANGLE) | Same |

---

## 2. Root Causes (Verified via Binary Forensics & `sample` Profiling)

### Root Cause 1: An 8.5-Year-Old QEMU 2.12 Fork with Userspace GIC + Signal Storms + Big QEMU Lock (BQL)
- `strings qemu-system-aarch64` confirms the binary is still forked from **QEMU 2.12.0** (released April 2018).
- `nm -u qemu-system-aarch64 | grep hv_` shows it uses **zero** macOS `hv_gic_*` APIs (Apple added hardware-accelerated in-kernel GICv3 via `hv_gic_create` in macOS 15).
- Because the interrupt controller is emulated in userspace (`gicv2m` / `gic_update`), **every single timer tick, virtio IRQ, and SMP inter-processor interrupt (IPI)** forces a VM exit, acquires QEMU's global mutex (`qemu_mutex_lock_iothread` — the Big QEMU Lock), and kicks vCPUs using POSIX signals (`pthread_kill` → `_sigtramp`).
- **Measured directly in the 4-second idle `sample` trace of `qemu-system-aarch64-headless`:**
  - `969` samples blocked in `__psynch_mutexwait` (`main_loop_wait` → `qemu_mutex_lock_iothread` — BQL contention).
  - Active hot path even at idle:
    ```text
    blk_aio_complete_bh / virtio_blk_rw_complete / gicv2m_write
      -> gic_update (userspace GIC)
        -> hvf_vcpu_set_irq
          -> hv_vcpus_exit (VM exit trap)
          -> qemu_cpu_kick_thread
            -> __platform_sigaction
            -> pthread_kill -> _sigtramp
    ```
- Furthermore, QEMU passes `-cpu cortex-a53` (2012 in-order core model) on an **Apple M5**, and sets `ioeventfd=off` on virtio devices (`virtio-serial-pci,ioeventfd=off`), forcing synchronous MMIO VM exits on every ring kick.

### Root Cause 2: Legacy `select()` / `poll()` Event Loop Instead of `kqueue`
- `libglib2_darwin-aarch64.dylib` imports only `_select$DARWIN_EXTSN`.
- In our 4-second idle `sample` trace: **`3,199` samples in `__select` + `3,336` in `poll` + `116` in `__pselect`** (plus `__darwin_check_fd_set_overflow`). The main I/O loop linearly scans file descriptor sets instead of using native macOS `kqueue`.

### Root Cause 3: Stacked, Outdated Graphics Pipeline (and a Silent CPU-Fallback Trap)
1. **Silent CPU fallback on headless `-gpu auto` (hitting this Mac's AVDs):**
   - `Pixel_9_Pro_XL.avd/emu-launch-params.txt` launches with `-no-window -gpu auto`.
   - `emuglConfig_init` explicitly logs:
     `gpu_mode_requested: auto, no_window: 1 → vulkan_mode_selected: lavapipe, gles_mode_selected: swangle`
     falling back to **`llvmpipe` (LLVM 21 CPU rasterizer)** at **1344×2992** (16 MB per ColorBuffer, 25+ allocated at boot) → **638.7% CPU**.
   - Additionally, `VitrinaTV.avd`, `car24.avd`, and `car28.avd` all have `hw.gpu.enabled=no` in `config.ini`.
2. **Even with `-gpu host`, the pipeline is layered and throttled:**
   - **Legacy OpenGL 4.1:** Host GLES still runs through Apple's deprecated `OpenGL.framework` (`OpenGL ES 3.0 (4.1 Metal - 91.7)`).
   - **MoltenVK instead of KosmicKrisp:** Even though `libvulkan_kosmickrisp.dylib` ships in `lib64/vulkan/`, `-gpu host` still selects `MoltenVK_icd.json`.
   - **Legacy `goldfish_pipe` transport:** `initrd` bootconfig sets `androidboot.hardware.gltransport="pipe"`, with `VirtioGpuNext = 0` and `Minigbm = 0`.
   - **Disabled concurrency/performance features** (confirmed in `advancedFeatures.ini` and live verbose log):
     - `GlPipeChecksum = 1`: computes a bit-vector checksum on **every GL command** crossing guest↔host.
     - `VirtioGpuFenceContexts = 0`: **single global GPU fence timeline** (its own comment admits *"qemu doesn't support this feature yet"*). All apps + SurfaceFlinger serialize on one timeline.
     - `AsyncComposeSupport = 0`: synchronous HWComposer frame posting.
     - `VirtioGpuNativeSync = 0`: legacy `goldfish_sync` instead of native virtio-gpu fences.
     - `VulkanBatchedDescriptorSetUpdate = 0`.

### Root Cause 4: Storage & Snapshot Overhead (`qcow2` + Encryption + No On-Demand Snapshots)
- Every mutable partition (`userdata`, `encryptionkey`, `cache`) runs on `qcow2` with `l2-cache-size=1048576` (1 MB) — too small to cover L2 metadata for a 14 GB `userdata-qemu.img.qcow2` (64 KB clusters → ~1.75 MB needed), causing L2 cache eviction on random I/O.
- Guest `EncryptUserData = on` adds FBE encryption overhead on top of `dm-verity` (`androidboot.veritymode="enforcing"`).
- `OnDemandSnapshotLoad = off`: Quick Boot synchronously loads the entire **3.9 GB** RAM dump instead of demand-paging it.
- Idle `sample` showed `669` samples in `preadv`/`pread`/`pwrite` just sitting on the home screen.

### Root Cause 5: Monolithic Process with a 308 MB Chromium Engine + Peripheral Bloat + App Nap
- `qemu-system-aarch64` directly links **455 MB of Qt6**, including **`libQt6WebEngineCoreAndroidEmu.6.5.3.dylib` (308 MB — Chromium)** inside the VMM process itself.
- Running the UI and VMM in the same Cocoa/Qt app makes macOS **App Nap** throttle `qemu-system-aarch64` priority whenever the emulator window is obscured behind an IDE.
- Every boot also spins up:
  - `netsimd` (**40 tokio threads** for Wi-Fi 802.11, Bluetooth HCI, and UWB packet streams),
  - 2 user-mode SLIRP NAT NICs (`virtio-net-device` + `virtio-wifi-pci`),
  - **11 separate multi-touch PCI devices** (`virtio_input_multi_touch_pci_1..11`),
  - `modem_simulator` TCP server + `VirtualSceneManager` (3D OBJ mesh `Toren1BD.obj`).

---

## 3. What a Replacement for macOS Apple Silicon Needs

To beat Android Studio Emulator by 3–10× on boot time, idle CPU, RAM, and frame pacing while staying compatible with real Android workflows, a replacement must fix all 5 layers:

| Layer | Android Studio Emulator (Today) | Fast macOS Replacement |
|---|---|---|
| **CPU / Interrupts** | QEMU 2.12 + HVF + userspace GICv2m + `pthread_kill` + BQL + `-cpu cortex-a53` | **In-kernel GICv3** (`hv_gic_create` via Hypervisor.framework or `VZVirtualMachine`), native host CPU features, lock-free per-vCPU & per-device threads |
| **Event Loop / I/O** | GLib `select()` / `poll()` + `ioeventfd=off` | Native macOS **`kqueue` / GCD** with dedicated I/O queues per virtio device |
| **Storage / Snapshots** | `qcow2` (1 MB L2 cache) + synchronous 3.9 GB snapshot load | **Raw sparse disk images + APFS `clonefile()` CoW snapshots** (instant, zero-overhead copy-on-write handled by APFS) + mmap demand-paged RAM snapshots |
| **GPU / Display** | `goldfish_pipe` + `GLPipeChecksum` + single fence timeline + OpenGL 4.1 / MoltenVK + Qt6 | **`virtio-gpu` (cross-domain / gfxstream or Venus) → KosmicKrisp / Metal** directly to zero-copy **`IOSurface` → `CAMetalLayer`** in a separate lightweight Swift/Metal UI process |
| **Networking & ADB** | Dual SLIRP + 40-thread `netsimd` + modem + 11 touch PCI devices | Single `virtio-net` (or `vmnet.framework` / smoltcp), **`virtio-vsock` for ADB** (zero TCP/SLIRP overhead), single `virtio-input` multitouch + keyboard, optional on-demand sensors |
| **Process Model** | Monolithic QEMU + 308 MB QtWebEngine (hit by App Nap) | **Decoupled headless VMM daemon** (`NSProcessInfo` App Nap disabled) + thin **Swift/Metal** viewer app (or headless/web/gRPC) |

---

## 4. Candidate Architectures for the Replacement

### Architecture A (Recommended for Full Stock SDK Compatibility): Custom Rust + Swift VMM on `Hypervisor.framework` (`hv_gic_create`)
- **VMM core (Rust or Swift/C++):** Direct `Hypervisor.framework` with macOS 15+ **`hv_gic_create`** (in-kernel GICv3), `kqueue`, minimal `virtio-mmio` / `virtio-pci` devices (`blk`, `net`, `vsock`, `input`, `console`, `gpu`).
- **System image support:** Can boot **unmodified Android SDK `arm64-v8a` images** (including Google Play Store) OR Cuttlefish/AOSP images.
  - *Important technical constraint:* Stock Android SDK `ranchu` images expect `goldfish_pipe` + `goldfish_address_space` for graphics (`gralloc.ranchu`, `vulkan.ranchu`, `libEGL_emulation`) unless using Cuttlefish/virtio-gpu images. We can implement a clean, minimal `goldfish_pipe` + `goldfish_address_space` device forwarding directly to `libgfxstream_backend` (with KosmicKrisp/Metal) for stock SDK images, **and** `virtio-gpu` for AOSP/Cuttlefish images.
- **UI:** Decoupled native macOS Swift/Metal app presenting an `IOSurface` via `CAMetalLayer` (~15 MB app instead of 455 MB Qt6/Chromium).
- **Pros:** Maximum speed, ~5–10% idle CPU instead of 240%+, sub-second APFS snapshots, full control over GPU/display/ADB, works with existing Android SDK images.
- **Cons:** Highest engineering effort (building/integrating a clean ARM64 VMM + device models).

### Architecture B (Fastest Time-to-Working-Prototype): `libkrun` / Custom `Hypervisor.framework` + `virtio-gpu` (Venus/gfxstream) + Cuttlefish/AOSP Image
- Reuse/extend **`libkrun`** (Rust, already runs on Apple Silicon `Hypervisor.framework` with `virtio-gpu` + Venus/Metal!) or **`VFKit` / `Virtualization.framework`** for the VM lifecycle, paired with a streamlined AOSP/Cuttlefish ARM64 image (or custom vendor overlay).
- **Caveat on `Virtualization.framework` (`VZVirtualMachine`):** Gives you Apple's rock-solid in-kernel GICv3, `virtio-blk`, `virtio-net`, `virtio-vsock` for free in ~200 lines of Swift — **but** `VZVirtioGraphicsDevice` is 2D scanout only (no 3D acceleration for Linux/Android guests). To get 3D acceleration on `VZVirtualMachine`, you'd have to tunnel gfxstream/Venus over `VZVirtioSocketDevice` (`vsock`) + a guest ICD/gralloc shim (actually very doable with a custom vendor image, though not zero-touch for stock Play Store images).
- **Pros:** Working bootable prototype in days rather than months; clean Rust/Swift codebase.
- **Cons:** Stock Play Store AVD compatibility requires extra `ranchu` plumbing (or a custom AOSP image without Play Store).

### Architecture C (Pragmatic Drop-In Speedup): Stripped Upstream QEMU 10/11 + `hv_gic` + Native Swift/Metal Shell
- Replace Google's 2018 QEMU 2.12 + Qt6/WebEngine monolith with upstream QEMU (which now supports macOS `hv_gic` / `kernel-irqchip=on` and `kqueue`) + a clean native Swift/Metal frontend + APFS raw-disk clone snapshots + KosmicKrisp Vulkan-on-Metal.
- **Pros:** Broadest device compatibility quickly.
- **Cons:** Still carries QEMU's codebase weight and BQL legacy in non-accelerated paths; less "clean-sheet" than Architecture A/B.
