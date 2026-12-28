mod audio;
mod board;
mod boot;
mod devices;
mod fdt;
mod gfxstream;
mod hv;
mod instance;
mod mem;
mod net;
mod psci;
mod services;
mod storage;
mod window;

use std::fs::File;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

static STOP_SIGNALS: AtomicU32 = AtomicU32::new(0);

extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    STOP_SIGNALS.fetch_add(1, Ordering::SeqCst);
}

use clap::Parser;

use crate::board::{Board, Disk, DISK_SLOTS};
use crate::devices::goldfish::audio::GoldfishAudio;
use crate::devices::goldfish::battery::Battery;
use crate::devices::goldfish::events::GoldfishEvents;
use crate::devices::goldfish::pipe::GoldfishPipe;
use crate::devices::pl011::Pl011;
use crate::devices::pl031::Pl031;
use crate::devices::virtio::blk::VirtioBlk;
use crate::devices::virtio::console::VirtioConsole;
use crate::devices::virtio::gpu::{VirtioGpu, VirtioGpuMmio, GPU_SHM_BASE, GPU_SHM_LEN};
use crate::devices::virtio::input::{virtio_keyboard, virtio_touchscreen, Keyboard, Touchscreen};
use crate::devices::virtio::net::VirtioNet;
use crate::devices::virtio::rng::VirtioRng;
use crate::devices::virtio::serial::VirtioSerial;
use crate::devices::virtio::sound::VirtioSound;
use crate::devices::virtio::vsock::{VirtioVsock, VirtioVsockMmio, GUEST_CID};
use crate::devices::virtio::wifi::{self, VirtioWifi};
use crate::devices::virtio::VirtioMmioDevice;
use crate::devices::MmioBus;
use crate::fdt::{FdtConfig, GoldfishNode, PciNode, VirtioMmioNode};
use crate::gfxstream::{Gfxstream, GuestGraphics, StreamRendererFence};
use crate::hv::sys;
use crate::mem::GuestMemory;
use crate::psci::PsciController;
use crate::services::goldfish::{AdbDoor, HostServices};
use crate::services::pipe::{AndroidPipeListener, PipeServices, VSOCK_PIPE_PORT};
use crate::services::modem::Modem;
use crate::services::radio::{BluetoothController, NfcController, UwbController};

const RAM_BASE: u64 = 0x4000_0000;
const GIC_DIST_PREFERRED: u64 = 0x0800_0000;
const PL011_BASE: u64 = 0x0900_0000;
const PL011_SPI_OFFSET: u32 = 1; // INTID 33
const PL031_BASE: u64 = 0x0901_0000;
const PL031_SPI_OFFSET: u32 = 2;
const GOLDFISH_BASE: u64 = 0x0902_0000;
const GOLDFISH_STRIDE: u64 = 0x1_0000;
const GOLDFISH_SPI_BASE_OFFSET: u32 = 4; // INTID 36+
const VIRTIO_MMIO_BASE: u64 = 0x0a00_0000;
const VIRTIO_MMIO_STRIDE: u64 = 0x0200;
const VIRTIO_SPI_BASE_OFFSET: u32 = 16; // INTID 48+

const DTB_OFFSET: u64 = 0x07e0_0000;
const INITRD_OFFSET: u64 = 0x0800_0000;

#[derive(Parser, Debug)]
#[command(name = "droidvm", about = "Fast native Apple Silicon Android VMM")]
struct Args {
    /// Path to Android SDK arm64-v8a system image directory (containing kernel-ranchu, ramdisk.img, system.img, vendor.img)
    #[arg(long)]
    sdk_image: Option<PathBuf>,

    /// Explicit path to ARM64 kernel (overrides --sdk-image/kernel-ranchu)
    #[arg(long)]
    kernel: Option<PathBuf>,

    /// Explicit path to initrd/ramdisk (overrides --sdk-image/ramdisk.img)
    #[arg(long)]
    initrd: Option<PathBuf>,

    /// Device name shown in the window title
    #[arg(long)]
    name: Option<String>,

    /// Name that adb and other tools see [default: --name, with _ for spaces]
    #[arg(long)]
    avd_name: Option<String>,

    /// Persistent data directory for mutable disk images (omit for ephemeral APFS-cloned run)
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Guest RAM in MiB
    #[arg(long, default_value_t = 3072)]
    ram_mb: usize,

    /// Space for apps and files in GiB, chosen when the device first starts: Android encrypts the disk, so it cannot be
    /// resized from here. Only what is used takes up space on this Mac
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(2..=2048))]
    data_gb: u64,

    /// Number of vCPUs
    #[arg(long, default_value_t = 6)]
    cpus: u32,

    /// Display width in pixels [default: 720, or 1920 for a TV]
    #[arg(long, default_value_t = 0, hide_default_value = true)]
    width: u32,

    /// Display height in pixels [default: 1280, or 1080 for a TV]
    #[arg(long, default_value_t = 0, hide_default_value = true)]
    height: u32,

    /// Screen density in dpi (0 = as if the shorter side were 360 dp wide, like a phone)
    #[arg(long, default_value_t = 0)]
    density: u32,

    /// Display refresh rate in Hz (0 = match this Mac's screen; 60 when headless)
    #[arg(long, default_value_t = 0)]
    fps: u32,

    /// Run without opening a native macOS Metal display window
    #[arg(long, default_value_t = false)]
    headless: bool,

    /// Do not play the guest's sound. Implied by --headless
    #[arg(long, default_value_t = false)]
    mute: bool,

    /// Let the guest hear this Mac's microphone. Otherwise it records silence
    #[arg(long, default_value_t = false)]
    microphone: bool,

    /// Also write what the guest plays to this file, as raw 16-bit samples
    #[arg(long)]
    sound_file: Option<PathBuf>,

    /// Port on this Mac that leads to the guest's adb (0 disables). An odd one from 5555 to 5683 makes the device show up
    /// as emulator-<port - 1>, with a control console on that port
    #[arg(long, default_value_t = 5555)]
    adb_port: u16,

    /// Optional file path to stream guest Android logcat (/dev/hvc1)
    #[arg(long)]
    logcat: Option<PathBuf>,

    /// Extra kernel command line arguments
    #[arg(long, default_value = "console=ttyAMA0 earlycon=pl011,0x09000000 quiet loglevel=3")]
    cmdline: String,

    /// Enable verbose vsock & pipe debugging logs
    #[arg(long, default_value_t = false)]
    debug_vsock: bool,

    /// Log every Bluetooth / NFC / UWB / modem command the guest sends
    #[arg(long, default_value_t = false)]
    debug_radio: bool,

    /// Optional timeout in seconds (useful for automated boot benchmarks)
    #[arg(long)]
    timeout_secs: Option<u64>,
}

struct VcpuStats {
    exits: AtomicU64,
    mmio_exits: AtomicU64,
    hvc_exits: AtomicU64,
    sysreg_exits: AtomicU64,
}

impl VcpuStats {
    fn new() -> Self {
        Self {
            exits: AtomicU64::new(0),
            mmio_exits: AtomicU64::new(0),
            hvc_exits: AtomicU64::new(0),
            sysreg_exits: AtomicU64::new(0),
        }
    }
}

/// Turns the device off. Android gets a chance to shut down by itself first; asking again, or a guest that cannot be
/// reached, cuts the power instead.
struct Stopper {
    psci: Arc<PsciController>,
    vcpu_ids: Arc<Mutex<Vec<sys::hv_vcpu_t>>>,
    adb_shutdown: Arc<AtomicBool>,
    adb: Option<services::adb::Guest>,
    boot_completed: Arc<AtomicBool>,
    claim: Arc<instance::Claim>,
    asked: AtomicBool,
}

impl Stopper {
    const PATIENCE: Duration = Duration::from_secs(8);

    fn request(self: &Arc<Self>) {
        let again = self.asked.swap(true, Ordering::SeqCst);
        self.claim.stopping();
        match &self.adb {
            Some(guest) if !again && self.boot_completed.load(Ordering::Relaxed) => {
                eprintln!("[droidvm] Asking Android to shut down (ask again to cut the power)...");
                let (this, guest) = (self.clone(), guest.clone());
                thread::spawn(move || {
                    let deadline = Instant::now() + Self::PATIENCE;
                    let power = this.clone();
                    thread::spawn(move || {
                        if !guest.power_off() {
                            power.cut_power();
                        }
                    });
                    while Instant::now() < deadline && !this.psci.shutdown.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(50));
                    }
                    this.cut_power();
                });
            }
            _ => self.cut_power(),
        }
    }

    fn cut_power(&self) {
        self.adb_shutdown.store(true, Ordering::SeqCst);
        self.psci.request_shutdown();
        let mut ids = self.vcpu_ids.lock().unwrap().clone();
        let _ = hv::force_exit_vcpus(&mut ids);
    }
}

fn sign_extend(val: u64, bits: u32) -> u64 {
    let shift = 64 - bits;
    ((val << shift) as i64 >> shift) as u64
}

fn read_host_adb_pubkey() -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let p = PathBuf::from(home).join(".android/adbkey.pub");
    let raw = std::fs::read_to_string(p).ok()?;
    let trimmed = raw.trim().replace('\n', "").replace('\r', "");
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = Args::parse();
    (args.width, args.height) = Board::of(args.sdk_image.as_deref()).screen(args.width, args.height)?;

    if args.headless {
        return run_vm(args, None);
    }

    // macOS AppKit requires NSWindow + NSApp event loop on the main thread (thread 0).
    // Size the window at 0.5x points for crisp 2x Retina pixel mapping (e.g. 360x640 pt -> 720x1280 px).
    // Half size, or larger for a tiny screen, but always in proportion.
    let shorter = args.width.min(args.height) as f64;
    let scale = (240.0 / shorter).max(0.5);
    let win_w = (args.width as f64 * scale).round() as i32;
    let win_h = (args.height as f64 * scale).round() as i32;
    let title = args.name.clone().unwrap_or_else(|| "droidvm".to_string());
    let win_handle = window::create_window(win_w, win_h, &title);

    let vmm_thread = thread::Builder::new()
        .name("vmm-main".to_string())
        .spawn(move || {
            if let Err(e) = run_vm(args, Some(win_handle)) {
                eprintln!("[droidvm] Fatal VM error: {e}");
                std::process::exit(1);
            }
            window::stop_event_loop();
        })?;

    window::run_event_loop();
    let _ = vmm_thread.join();
    std::process::exit(0);
}

/// The Mac's time zone, like "America/New_York".
fn host_timezone() -> String {
    let zone = std::fs::read_link("/etc/localtime").ok();
    let zone = zone.as_deref().and_then(|p| p.to_str()).and_then(|p| p.split_once("zoneinfo/"));
    zone.map_or("GMT", |(_, name)| name).to_string()
}

fn run_vm(
    args: Args,
    native_window: Option<window::NativeWindowHandle>,
) -> Result<(), Box<dyn std::error::Error>> {
    let t_start = Instant::now();

    let (kernel_path, initrd_path, system_img, vendor_img, encryptionkey_img, vbmeta_params) =
        if let Some(dir) = &args.sdk_image {
            let vb = dir.join("VerifiedBootParams.textproto");
            (
                args.kernel.clone().unwrap_or_else(|| dir.join("kernel-ranchu")),
                args.initrd.clone().or_else(|| {
                    let p = dir.join("ramdisk.img");
                    p.exists().then_some(p)
                }),
                dir.join("system.img").exists().then(|| dir.join("system.img")),
                dir.join("vendor.img").exists().then(|| dir.join("vendor.img")),
                dir.join("encryptionkey.img")
                    .exists()
                    .then(|| dir.join("encryptionkey.img")),
                vb.exists().then_some(vb),
            )
        } else {
            (
                args.kernel
                    .clone()
                    .ok_or("Provide either --sdk-image <dir> or --kernel <path>")?,
                args.initrd.clone(),
                None,
                None,
                None,
                None,
            )
        };

    let board = Board::of(args.sdk_image.as_deref());
    let max_vcpus = hv::Vm::max_vcpu_count()?;
    let num_cpus = args.cpus.min(max_vcpus).max(1);

    eprintln!(
        "[droidvm] Creating Apple Silicon VM ({num_cpus} vCPUs, {} MiB RAM, in-kernel GICv3)...",
        args.ram_mb
    );
    let vm = hv::Vm::create()?;
    let gic = vm.create_gic(GIC_DIST_PREFERRED)?;
    eprintln!(
        "[droidvm] Hardware GICv3 active: GICD=0x{:x} ({} KB), GICR=0x{:x} ({} KB, stride=0x{:x}), SPIs={}..{}",
        gic.dist_base,
        gic.dist_size / 1024,
        gic.redist_base,
        gic.redist_region_size / 1024,
        gic.redist_stride,
        gic.spi_base,
        gic.spi_base + gic.spi_count,
    );

    let ram_size = args.ram_mb * 1024 * 1024;
    let mem = Arc::new(GuestMemory::allocate(RAM_BASE, ram_size)?);
    unsafe {
        vm.map_memory(
            mem.host_ptr(),
            mem.base_ipa(),
            mem.size(),
            sys::HV_MEMORY_READ | sys::HV_MEMORY_WRITE | sys::HV_MEMORY_EXEC,
        )?;
    }

    // Load kernel
    let kernel = boot::load_kernel(&mem, &kernel_path)?;
    eprintln!(
        "[droidvm] Loaded kernel {} -> IPA 0x{:x}..0x{:x} ({:.1} ms)",
        kernel_path.display(),
        kernel.entry_ipa,
        kernel.end_ipa,
        t_start.elapsed().as_secs_f64() * 1000.0
    );

    // Build MMIO devices
    let mut bus = MmioBus::new();
    let pl011 = Arc::new(Pl011::new(32 + PL011_SPI_OFFSET));
    bus.register(PL011_BASE, 0x1000, pl011.clone());
    bus.register(PL031_BASE, 0x1000, Arc::new(Pl031::new()));

    let mut virtio_nodes = Vec::new();

    // Every virtio device has a slot (0..=31 -> 0x0a000000 + slot * 0x200). Android looks for its disks in fixed ones.
    macro_rules! attach_at_slot {
        ($slot:expr, |$intid:ident| $device:expr) => {{
            let slot: u32 = $slot;
            let base = VIRTIO_MMIO_BASE + slot as u64 * VIRTIO_MMIO_STRIDE;
            let spi_offset = VIRTIO_SPI_BASE_OFFSET + slot;
            let $intid = 32 + spi_offset;
            bus.register(base, VIRTIO_MMIO_STRIDE, $device);
            virtio_nodes.push(VirtioMmioNode { base, size: VIRTIO_MMIO_STRIDE, spi_offset });
            base
        }};
    }
    macro_rules! attach_virtio_slot {
        ($slot:expr, $backend:expr) => {{
            let device;
            let base = attach_at_slot!($slot, |intid| {
                let dev = Arc::new(VirtioMmioDevice::new($backend, mem.clone(), intid, board.legacy_virtio()));
                device = dev.clone();
                dev
            });
            (base, device)
        }};
    }
    // Devices of Google's emulator, which older images rely on.
    let mut goldfish_nodes: Vec<GoldfishNode> = Vec::new();
    macro_rules! attach_goldfish {
        ($name:expr, |$intid:ident| $device:expr) => {{
            let n = goldfish_nodes.len() as u32;
            let base = GOLDFISH_BASE + n as u64 * GOLDFISH_STRIDE;
            let spi_offset = GOLDFISH_SPI_BASE_OFFSET + n;
            let $intid = 32 + spi_offset;
            bus.register(base, 0x1000, $device);
            goldfish_nodes.push(GoldfishNode { name: $name, base, size: 0x1000, spi_offset });
        }};
    }

    let ephemeral = args.data_dir.is_none();
    let instance_dir = args
        .data_dir
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join(format!("droidvm-{}", std::process::id())));
    std::fs::create_dir_all(&instance_dir)?;
    let claim = Arc::new(instance::Claim::take(&instance_dir, args.adb_port)?);

    let mut disk_devices: Vec<(Disk, String)> = Vec::new();
    let mut rw_disk_files: Vec<File> = Vec::new();
    if let Some(system_img) = &system_img {
        let mut slots = DISK_SLOTS.iter().zip('a'..);
        for &disk in board.disks() {
            let (path, name, writable) = match disk {
                Disk::System => (system_img.clone(), "system", false),
                Disk::Vendor => match &vendor_img {
                    Some(path) => (path.clone(), "vendor", false),
                    None => continue,
                },
                Disk::Metadata => {
                    let Some(original) = &encryptionkey_img else { continue };
                    let copy = instance_dir.join("encryptionkey.img");
                    if !copy.exists() {
                        devices::virtio::blk::apfs_clone_disk(original, &copy)?;
                    }
                    (copy, "metadata", true)
                }
                Disk::UserData => {
                    let path = instance_dir.join("userdata.img");
                    if !path.exists() {
                        storage::provision_ext4_disk("userdata", args.data_gb * 1024, board.disk_features(), &path)?;
                    }
                    (path, "userdata", true)
                }
                Disk::Cache => {
                    let path = instance_dir.join("cache.img");
                    if !path.exists() {
                        storage::provision_ext4_disk("cache", 64, board.cache_features(), &path)?;
                    }
                    (path, "cache", true)
                }
            };
            let (&slot, letter) = slots.next().ok_or("Too many disks")?;
            let mut blk = VirtioBlk::open(&path, !writable, name)?;
            if let (Disk::Vendor, Some((old, new))) = (disk, board.vendor_changes()) {
                blk.substitute(old, new);
            }
            if writable {
                rw_disk_files.extend(blk.try_clone_file());
            }
            let mb = blk.capacity_bytes() >> 20;
            let (base, _) = attach_virtio_slot!(slot, blk);
            disk_devices.push((disk, format!("{base:x}.virtio_mmio")));
            let mode = if writable { "rw" } else { "ro" };
            eprintln!("[droidvm] Attached disk vd{letter}: {name} ({mb} MiB, {mode}) @ 0x{base:x}");
        }
    }
    let disk_device = |which: Disk| disk_devices.iter().find(|(d, _)| *d == which).map(|(_, dev)| dev.as_str());

    // Slot 26: VirtIO-RNG
    attach_virtio_slot!(26, VirtioRng::new()?);

    // Slot 25: VirtIO-Console hvc0 (auxiliary console)
    attach_virtio_slot!(25, VirtioConsole::stdout());

    // Slot 24: VirtIO-Console hvc1 (goldfish-logcat sink)
    let logcat_con = if let Some(ref lp) = args.logcat {
        eprintln!("[droidvm] Streaming Android logcat (/dev/hvc1) -> {}", lp.display());
        VirtioConsole::to_file(File::create(lp)?)
    } else {
        VirtioConsole::discard()
    };
    attach_virtio_slot!(24, logcat_con);

    // Slot 23: VirtIO-VSOCK (guest CID = 3) -> Android pipe mux (port 5000) + ADB bridge (guest port 5555)
    let vsock = board.vsock().then(|| {
        let device;
        attach_at_slot!(23, |intid| {
            let vsock = VirtioVsock::new(GUEST_CID, mem.clone(), intid, args.debug_vsock);
            device = vsock.clone();
            Arc::new(VirtioVsockMmio::new(vsock))
        });
        device
    });

    // Slot 21: VirtIO-Serial ports backed by in-process Bluetooth / NFC / UWB / modem
    // controllers.
    // Without a peer that answers, those HALs busy-loop or crash-loop.
    attach_virtio_slot!(
        21,
        VirtioSerial::new(vec![
            ("bluetooth", Box::new(BluetoothController::new(args.debug_radio))),
            ("nfc", Box::new(NfcController::new(args.debug_radio))),
            ("uwb", Box::new(UwbController::new(args.debug_radio))),
            ("modem", Box::new(Modem::new(args.debug_radio))),
        ])
    );

    // Slots 18 and 17: a network card, and a Wi-Fi access point for images that have no use for one.
    net::sys::raise_file_limit();
    let router = net::Router::start()?;
    let port = router.port();
    let (_, card) = attach_virtio_slot!(18, VirtioNet::new([0x02, 0x15, 0xb2, 0x00, 0x00, 0x00], port.clone()));
    port.attach(card);
    if board.virtio_wifi() {
        let port = router.port();
        let (_, access_point) = attach_virtio_slot!(17, VirtioWifi::new(port.clone(), args.debug_radio));
        port.attach(access_point.clone());
        thread::Builder::new().name("wifi-beacon".into()).spawn(move || loop {
            thread::sleep(wifi::BEACON_TIME);
            access_point.beacon();
        })?;
    }

    // Has to be the first of these: Android's rules allow access to a battery at this address.
    attach_goldfish!("goldfish-battery", |_intid| Arc::new(Battery));

    // Slot 16: sound card
    let sound_file = args.sound_file.as_ref().map(File::create).transpose()?;
    let muted = args.mute || args.headless;
    if board.virtio_sound() {
        let (_, sound) = attach_virtio_slot!(16, VirtioSound::new(mem.clone(), muted, args.microphone, sound_file));
        sound.start();
    } else {
        attach_goldfish!("goldfish-audio", |intid| {
            Arc::new(GoldfishAudio::new(mem.clone(), intid, muted, args.microphone, sound_file))
        });
    }
    let boot_completed = Arc::new(AtomicBool::new(false));
    let density = match args.density {
        0 if board.tv => args.height * 320 / 1080,
        0 => args.width.min(args.height) * 160 / 360,
        d => d,
    };
    let fps = match (args.fps, &native_window) {
        (0, Some(_)) => window::max_fps(),
        (0, None) => 60,
        (f, _) => f,
    };
    let boot_props = vec![
        ("ro.opengles.version".into(), "196608".into()),
        ("dalvik.vm.heapsize".into(), "576m".into()),
        ("qemu.sf.lcd_density".into(), density.to_string()),
        ("qemu.hw.mainkeys".into(), "0".into()),
        // Older images have no way to learn this Mac's key, so they would ask for approval on every new device.
        ("qemu.adb.secure".into(), if board.bootconfig() { "1" } else { "0" }.into()),
        ("vendor.qemu.sf.fake_camera".into(), "none".into()),
        ("vendor.qemu.timezone".into(), host_timezone()),
    ];
    let adb_shutdown = Arc::new(AtomicBool::new(false));
    let adb_guest = match args.adb_port {
        0 => None,
        port => services::adb::find_adb(args.sdk_image.as_deref().unwrap_or(&kernel_path)).map(|bin| services::adb::Guest::new(bin, port)),
    };
    let on_boot: services::pipe::OnBoot = {
        let (guest, stop) = (adb_guest.clone(), adb_shutdown.clone());
        let claim = claim.clone();
        Arc::new(move || {
            claim.booted(t_start.elapsed().as_secs_f64());
            if let Some(guest) = guest.clone() {
                let stop = stop.clone();
                thread::spawn(move || guest.on_boot_completed(fps, stop));
            }
        })
    };
    let motion = Arc::new(services::motion::Motion::new(!board.tv));
    let small_services = PipeServices::new(boot_props, t_start, boot_completed.clone(), on_boot, motion.clone(), args.debug_vsock);
    if let Some(vsock) = &vsock {
        vsock.register_listener(VSOCK_PIPE_PORT, Arc::new(AndroidPipeListener(small_services.clone())));
    }

    let adb_door = Arc::new(AdbDoor::default());
    let mut pci = None;
    let renderer = match board.graphics {
        // Slot 22: Hardware-accelerated VirtIO-GPU 3D (gfxstream + ANGLE Metal + zero-copy blobs)
        GuestGraphics::VirtioGpu => {
            let intid = 32 + VIRTIO_SPI_BASE_OFFSET + 22;
            let gpu = VirtioGpu::new(args.width, args.height, mem.clone(), intid, true, fps, native_window)?;
            let renderer = gpu.gfx.clone();
            let base = attach_at_slot!(22, |_intid| Arc::new(VirtioGpuMmio::new(gpu)));
            eprintln!(
                "[droidvm] Attached virtio-gpu 3D ({}x{}, SHM=0x{GPU_SHM_BASE:x} {} MiB) @ 0x{base:x}",
                args.width,
                args.height,
                GPU_SHM_LEN >> 20,
            );
            renderer
        }
        GuestGraphics::GoldfishPipe => {
            extern "C" fn no_fences(_: *mut std::ffi::c_void, _: *const StreamRendererFence) {}
            let gfx = Arc::new(Gfxstream::load(false)?);
            gfx.init(GuestGraphics::GoldfishPipe, args.width, args.height, std::ptr::null_mut(), no_fences)?;
            gfx.set_vsync_hz(fps as i32);
            if let Some(win) = native_window {
                gfx.open_display(win, args.width, args.height, fps)?;
            }
            let services = Arc::new(HostServices { gfx: gfx.clone(), small: small_services.clone(), adb: adb_door.clone(), timezone: host_timezone() });
            attach_goldfish!("android-pipe", |intid| GoldfishPipe::new(mem.clone(), intid, services));
            if board.shares_address_space() {
                use devices::goldfish::address_space::*;
                let card = AddressSpace::new(mem.clone());
                bus.register(PCI_CONFIG_BASE, PCI_CONFIG_SIZE, Arc::new(PciConfig(card.clone())));
                bus.register(PCI_REGISTERS_BASE, PCI_REGISTERS_SIZE, card);
                pci = Some(PciNode {
                    config: (PCI_CONFIG_BASE, PCI_CONFIG_SIZE),
                    registers: (PCI_REGISTERS_BASE, PCI_REGISTERS_SIZE),
                    memory: (PCI_MEMORY_BASE, PCI_MEMORY_SIZE),
                });
            }
            gfx
        }
    };

    // Slots 20 and 19: touchscreen and keyboard
    let (touchscreen, keyboard) = if board.virtio_input() {
        let (touch, keys);
        attach_at_slot!(20, |intid| {
            let (device, sink) = virtio_touchscreen(mem.clone(), intid);
            touch = sink;
            device
        });
        attach_at_slot!(19, |intid| {
            let (device, sink) = virtio_keyboard(mem.clone(), intid);
            keys = sink;
            device
        });
        (Touchscreen::new(touch), Keyboard::new(keys))
    } else {
        // One device for both.
        let events;
        attach_goldfish!("goldfish-events-keypad", |intid| {
            let device = GoldfishEvents::new(intid);
            events = device.clone();
            device
        });
        (Touchscreen::new(events.clone()), Keyboard::new(events))
    };

    if native_window.is_some() {
        window::attach_input(touchscreen.clone(), keyboard.clone());
    }

    let bus = Arc::new(bus);

    // What Android should know about the machine. Newer versions read it from behind the ramdisk, older ones from the
    // kernel's command line.
    let mut settings: Vec<(String, String)> = Vec::new();
    let mut set = |name: &str, value: &str| settings.push((name.into(), value.into()));
    set("androidboot.hardware", "ranchu");
    set("androidboot.serialno", "DROIDVM0001");
    if board.bootconfig() {
        let virtio_gpu = board.graphics == GuestGraphics::VirtioGpu;
        set("androidboot.qemu", "1");
        set("androidboot.veritymode", "enforcing");
        set("androidboot.dalvik.vm.heapsize", "576m");
        set("androidboot.opengles.version", "196608");
        set("androidboot.hardware.gralloc", if virtio_gpu { "minigbm" } else { "ranchu" });
        set("androidboot.hardwareegl", "emulation");
        set("androidboot.hardware.vulkan", "ranchu");
        set("androidboot.debug.hwui.renderer", "skiagl");
        set("androidboot.debug.renderengine.backend", "skiagl");
        set("androidboot.debug.sf.nobootanimation", "1");
        set("androidboot.qemu.virtiowifi", "1");
        set("androidboot.logcat", "*:W");
        set("androidboot.hardware.gltransport", if virtio_gpu { "virtio-gpu-asg" } else { "pipe" });
        set("androidboot.qemu.vsync", &fps.to_string());
        if let Some(sys_dev) = disk_device(Disk::System) {
            set("androidboot.boot_devices", sys_dev);
        }
        if let Some(pubkey) = read_host_adb_pubkey() {
            set("androidboot.qemu.adb.pubkey", &pubkey);
        }
        if let Some(txt) = vbmeta_params.as_ref().and_then(|p| std::fs::read_to_string(p).ok()) {
            let params = txt.lines().filter_map(|l| l.trim().strip_prefix("param: \"")?.strip_suffix('"')?.split_once('='));
            params.for_each(|(name, value)| set(name, value));
        }
    } else {
        set("qemu", "1");
        set("qemu.gles", "1");
        set("qemu.opengles.version", "196608");
        set("qemu.dalvik.vm.heapsize", "512m");
        set("android.bootanim", "0");
        set("android.qemud", "1");
        if board.simulates_wifi() {
            set("qemu.wifi", "1");
        }
        if board.system_as_root() {
            set("root", "/dev/vda1");
            set("init", "/init");
        }
    }

    let mut cmdline = args.cmdline.clone();
    let mut bootconfig = None;
    if board.bootconfig() {
        bootconfig = Some(settings.iter().map(|(name, value)| format!("{name}=\"{value}\"\n")).collect::<String>());
        cmdline += " bootconfig";
    } else {
        if board.system_as_root() {
            cmdline += " skip_initramfs rootwait ro";
        }
        settings.iter().for_each(|(name, value)| cmdline += &format!(" {name}={value}"));
    }
    let initrd = match &initrd_path {
        Some(path) => {
            let (start, end) = boot::load_initrd(&mem, path, RAM_BASE + INITRD_OFFSET, board.ramdisk_additions(), bootconfig.as_deref())?;
            eprintln!("[droidvm] Loaded initrd {} ({} KB)", path.display(), (end - start) / 1024);
            Some((start, end))
        }
        None => None,
    };
    let vendor_partition = match board.system_as_root() {
        true => disk_device(Disk::Vendor).map(|dev| format!("/dev/block/platform/{dev}/by-name/vendor")),
        false => None,
    };

    let dtb = fdt::build_fdt(&FdtConfig {
        num_cpus,
        ram_base: RAM_BASE,
        ram_size: ram_size as u64,
        gic,
        pl011_base: PL011_BASE,
        pl011_spi_offset: PL011_SPI_OFFSET,
        pl031_base: PL031_BASE,
        pl031_spi_offset: PL031_SPI_OFFSET,
        initrd_start: initrd.map(|(start, _)| start),
        initrd_end: initrd.map(|(_, end)| end),
        bootargs: &cmdline,
        virtio_devices: &virtio_nodes,
        goldfish_devices: &goldfish_nodes,
        vendor_partition: vendor_partition.as_deref(),
        pci,
    });
    let dtb_ipa = RAM_BASE + DTB_OFFSET;
    mem.write_slice(dtb_ipa, &dtb).ok_or("DTB write failed")?;
    eprintln!(
        "[droidvm] Built ARM64 FDT ({} bytes) @ IPA 0x{:x} ({:.1} ms total setup)",
        dtb.len(),
        dtb_ipa,
        t_start.elapsed().as_secs_f64() * 1000.0
    );

    let psci = Arc::new(PsciController::new(num_cpus as usize));
    let stats = Arc::new(VcpuStats::new());
    let ready_barrier = Arc::new(Barrier::new(num_cpus as usize));
    let vcpu_ids: Arc<Mutex<Vec<sys::hv_vcpu_t>>> = Arc::new(Mutex::new(Vec::new()));

    // Start host TCP -> guest vsock:5555 ADB bridge
    if args.adb_port != 0 {
        let stop = adb_shutdown.clone();
        match &vsock {
            Some(vsock) => {
                let guest = vsock.sender();
                services::adb::spawn_adb_tcp_bridge(args.adb_port, stop, move |s| services::adb::serve_over_vsock(s, guest.clone()))?;
            }
            None => services::adb::spawn_adb_tcp_bridge(args.adb_port, stop, move |s| adb_door.serve(s))?,
        }
        if let (false, Some(guest)) = (board.reports_boot(), adb_guest.clone()) {
            let stop = adb_shutdown.clone();
            thread::spawn(move || {
                if guest.wait_for_boot(&stop) {
                    small_services.booted();
                }
            });
        }
    }

    let stopper = Arc::new(Stopper {
        psci: psci.clone(),
        vcpu_ids: vcpu_ids.clone(),
        adb_shutdown: adb_shutdown.clone(),
        adb: adb_guest.clone(),
        boot_completed: boot_completed.clone(),
        claim: claim.clone(),
        asked: AtomicBool::new(false),
    });
    let mut announcement = None;
    if let Some(port) = services::adb::console_port(args.adb_port) {
        let name = services::console::plain_name(args.avd_name.as_deref().or(args.name.as_deref()).unwrap_or("droidvm"));
        if let Some(guest) = adb_guest.clone() {
            let screen = services::screen::Screen { gfx: renderer, guest, width: args.width, height: args.height, turn: AtomicU32::new(0) };
            match services::screen::serve(screen, port, &name) {
                Ok(file) => announcement = Some(file),
                Err(e) => eprintln!("[droidvm] Other programs cannot show this screen: {e}"),
            }
        }
        let stopper = stopper.clone();
        let turn_off = Box::new(move || stopper.request());
        services::console::listen(port, services::console::Console { name, motion, turn_off })?;
    }
    if native_window.is_some() {
        let stopper = stopper.clone();
        window::set_on_close(move || stopper.request());
    }

    // Ctrl-C and SIGTERM stop the device the same way the close button does.
    unsafe {
        libc::signal(libc::SIGINT, handle_termination_signal as *const () as usize);
        libc::signal(libc::SIGTERM, handle_termination_signal as *const () as usize);
    }
    {
        let stopper = stopper.clone();
        thread::Builder::new().name("signal-watcher".to_string()).spawn(move || {
            let mut seen = 0;
            while !stopper.psci.shutdown.load(Ordering::Relaxed) {
                let count = STOP_SIGNALS.load(Ordering::Relaxed);
                if count != seen {
                    seen = count;
                    stopper.request();
                }
                thread::sleep(Duration::from_millis(50));
            }
        })?;
    }

    // Optional timeout watchdog for benchmarking
    if let Some(secs) = args.timeout_secs {
        let stopper = stopper.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(secs));
            eprintln!("\n[droidvm] Timeout ({secs}s) reached, cutting the power...");
            stopper.cut_power();
        });
    }

    // Spawn all vCPU threads so GICv3 topology is finalized before vCPU 0 enters the kernel.
    let mut handles = Vec::with_capacity(num_cpus as usize);
    for cpu_id in 0..num_cpus {
        let bus = bus.clone();
        let psci = psci.clone();
        let stats = stats.clone();
        let barrier = ready_barrier.clone();
        let vcpu_ids = vcpu_ids.clone();
        let kernel_entry = kernel.entry_ipa;

        handles.push(thread::Builder::new().name(format!("vcpu-{cpu_id}")).spawn(
            move || -> Result<(), String> {
                let mut vcpu = hv::Vcpu::create().map_err(|e| e.to_string())?;
                vcpu.set_sys_reg(sys::HV_SYS_REG_MPIDR_EL1, 0x8000_0000 | (cpu_id as u64))
                    .map_err(|e| e.to_string())?;
                vcpu.release_private_interrupts().map_err(|e| e.to_string())?;
                vcpu_ids.lock().unwrap().push(vcpu.id());

                barrier.wait();

                if cpu_id == 0 {
                    vcpu.set_reg(sys::HV_REG_CPSR, 0x3c5).map_err(|e| e.to_string())?;
                    vcpu.set_reg(sys::HV_REG_PC, kernel_entry).map_err(|e| e.to_string())?;
                    vcpu.set_x(0, dtb_ipa).map_err(|e| e.to_string())?;
                    vcpu.set_x(1, 0).map_err(|e| e.to_string())?;
                    vcpu.set_x(2, 0).map_err(|e| e.to_string())?;
                    vcpu.set_x(3, 0).map_err(|e| e.to_string())?;
                } else {
                    match psci.wait_for_start(cpu_id as usize) {
                        Some(req) => {
                            vcpu.set_reg(sys::HV_REG_CPSR, 0x3c5).map_err(|e| e.to_string())?;
                            vcpu.set_reg(sys::HV_REG_PC, req.entry_ipa)
                                .map_err(|e| e.to_string())?;
                            vcpu.set_x(0, req.context_id).map_err(|e| e.to_string())?;
                        }
                        None => return Ok(()),
                    }
                }

                while !psci.shutdown.load(Ordering::Relaxed) {
                    let exit = vcpu.run().map_err(|e| e.to_string())?;
                    stats.exits.fetch_add(1, Ordering::Relaxed);

                    match exit.reason {
                        sys::HV_EXIT_REASON_CANCELED => {
                            if psci.shutdown.load(Ordering::Relaxed) {
                                break;
                            }
                        }
                        sys::HV_EXIT_REASON_EXCEPTION => {
                            let esr = exit.exception.syndrome;
                            let ec = (esr >> 26) & 0x3f;
                            match ec {
                                // Data Abort from lower EL -> MMIO
                                0x24 => {
                                    stats.mmio_exits.fetch_add(1, Ordering::Relaxed);
                                    let isv = (esr >> 24) & 1 != 0;
                                    if !isv {
                                        let pc = vcpu.get_reg(sys::HV_REG_PC).unwrap_or(0);
                                        return Err(format!(
                                            "vcpu-{cpu_id}: Data Abort without ISV at PC=0x{pc:x} IPA=0x{:x} ESR=0x{esr:x}",
                                            exit.exception.physical_address
                                        ));
                                    }
                                    let sas = ((esr >> 22) & 3) as usize;
                                    let access_size = 1usize << sas;
                                    let sse = (esr >> 21) & 1 != 0;
                                    let srt = ((esr >> 16) & 0x1f) as u32;
                                    let sf = (esr >> 15) & 1 != 0;
                                    let wnr = (esr >> 6) & 1 != 0;
                                    let ipa = exit.exception.physical_address;

                                    if wnr {
                                        let val = vcpu.get_x(srt).map_err(|e| e.to_string())?;
                                        bus.write(ipa, access_size, val);
                                    } else {
                                        let mut val = bus.read(ipa, access_size);
                                        if sse {
                                            val = sign_extend(val, (access_size * 8) as u32);
                                            if !sf {
                                                val &= 0xffff_ffff;
                                            }
                                        }
                                        vcpu.set_x(srt, val).map_err(|e| e.to_string())?;
                                    }
                                    let pc = vcpu.get_reg(sys::HV_REG_PC).map_err(|e| e.to_string())?;
                                    vcpu.set_reg(sys::HV_REG_PC, pc + 4)
                                        .map_err(|e| e.to_string())?;
                                }
                                // HVC64 (PSCI / SMCCC)
                                0x16 => {
                                    stats.hvc_exits.fetch_add(1, Ordering::Relaxed);
                                    let x0 = vcpu.get_x(0).map_err(|e| e.to_string())?;
                                    let x1 = vcpu.get_x(1).map_err(|e| e.to_string())?;
                                    let x2 = vcpu.get_x(2).map_err(|e| e.to_string())?;
                                    let x3 = vcpu.get_x(3).map_err(|e| e.to_string())?;
                                    let (ret, stop) = psci.handle_call(x0 as u32, x1, x2, x3);
                                    vcpu.set_x(0, ret).map_err(|e| e.to_string())?;
                                    if stop {
                                        if psci.shutdown.load(Ordering::SeqCst) {
                                            let mut ids = vcpu_ids.lock().unwrap().clone();
                                            let _ = hv::force_exit_vcpus(&mut ids);
                                        }
                                        break;
                                    }
                                }
                                // SMC64
                                0x17 => {
                                    stats.hvc_exits.fetch_add(1, Ordering::Relaxed);
                                    let x0 = vcpu.get_x(0).map_err(|e| e.to_string())?;
                                    let x1 = vcpu.get_x(1).map_err(|e| e.to_string())?;
                                    let x2 = vcpu.get_x(2).map_err(|e| e.to_string())?;
                                    let x3 = vcpu.get_x(3).map_err(|e| e.to_string())?;
                                    let (ret, stop) = psci.handle_call(x0 as u32, x1, x2, x3);
                                    vcpu.set_x(0, ret).map_err(|e| e.to_string())?;
                                    let pc = vcpu.get_reg(sys::HV_REG_PC).map_err(|e| e.to_string())?;
                                    vcpu.set_reg(sys::HV_REG_PC, pc + 4)
                                        .map_err(|e| e.to_string())?;
                                    if stop {
                                        break;
                                    }
                                }
                                // Trapped MSR/MRS system register access
                                0x18 => {
                                    stats.sysreg_exits.fetch_add(1, Ordering::Relaxed);
                                    let is_read = (esr & 1) != 0;
                                    let rt = ((esr >> 5) & 0x1f) as u32;
                                    if is_read {
                                        vcpu.set_x(rt, 0).map_err(|e| e.to_string())?;
                                    }
                                    let pc = vcpu.get_reg(sys::HV_REG_PC).map_err(|e| e.to_string())?;
                                    vcpu.set_reg(sys::HV_REG_PC, pc + 4)
                                        .map_err(|e| e.to_string())?;
                                }
                                // WFI / WFE
                                0x01 => {
                                    let pc = vcpu.get_reg(sys::HV_REG_PC).map_err(|e| e.to_string())?;
                                    vcpu.set_reg(sys::HV_REG_PC, pc + 4)
                                        .map_err(|e| e.to_string())?;
                                    thread::yield_now();
                                }
                                _ => {
                                    let pc = vcpu.get_reg(sys::HV_REG_PC).unwrap_or(0);
                                    return Err(format!(
                                        "vcpu-{cpu_id}: Unhandled exception EC=0x{ec:02x} ESR=0x{esr:x} PC=0x{pc:x} IPA=0x{:x}",
                                        exit.exception.physical_address
                                    ));
                                }
                            }
                        }
                        other => {
                            return Err(format!("vcpu-{cpu_id}: Unexpected exit reason {other}"));
                        }
                    }
                }

                if let Ok(exec_ticks) = vcpu.exec_time_ticks() {
                    eprintln!("[droidvm] vcpu-{cpu_id} exiting (exec_ticks={exec_ticks})");
                }
                Ok(())
            },
        )?);
    }

    for h in handles {
        match h.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => eprintln!("[droidvm] {e}"),
            Err(_) => eprintln!("[droidvm] vCPU thread panicked"),
        }
    }

    adb_shutdown.store(true, Ordering::SeqCst);
    drop(announcement);
    for f in &rw_disk_files {
        let _ = f.sync_all();
    }
    eprintln!(
        "[droidvm] Shutdown in {:.2}s | boot_completed={} | total_exits={} (mmio={}, hvc={}, sysreg={})",
        t_start.elapsed().as_secs_f64(),
        boot_completed.load(Ordering::Relaxed),
        stats.exits.load(Ordering::Relaxed),
        stats.mmio_exits.load(Ordering::Relaxed),
        stats.hvc_exits.load(Ordering::Relaxed),
        stats.sysreg_exits.load(Ordering::Relaxed),
    );

    if let Some(guest) = &adb_guest {
        guest.disconnect();
    }
    if ephemeral {
        let _ = std::fs::remove_dir_all(&instance_dir);
    }
    // Exit directly so gfxstream background ring threads (whose guest vCPUs are already stopped)
    // do not stall process exit.
    if native_window.is_some() {
        window::stop_event_loop();
    }
    std::process::exit(0);
}
