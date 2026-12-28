mod boot;
mod devices;
mod fdt;
mod gfxstream;
mod hv;
mod mem;
mod psci;
mod services;
mod storage;
mod window;

use std::fs::File;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

static SIG_STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    SIG_STOP_REQUESTED.store(true, Ordering::SeqCst);
}

use clap::Parser;

use crate::devices::pl011::Pl011;
use crate::devices::virtio::blk::VirtioBlk;
use crate::devices::virtio::console::VirtioConsole;
use crate::devices::virtio::gpu::{VirtioGpu, VirtioGpuMmio, GPU_SHM_BASE, GPU_SHM_LEN};
use crate::devices::virtio::input::{VirtioKeyboard, VirtioTouchscreen};
use crate::devices::virtio::rng::VirtioRng;
use crate::devices::virtio::vsock::{VirtioVsock, VirtioVsockMmio, GUEST_CID};
use crate::devices::virtio::VirtioMmioDevice;
use crate::devices::MmioBus;
use crate::fdt::{FdtConfig, VirtioMmioNode};
use crate::hv::sys;
use crate::mem::GuestMemory;
use crate::psci::PsciController;
use crate::services::pipe::{AndroidPipeListener, VSOCK_PIPE_PORT};

const RAM_BASE: u64 = 0x4000_0000;
const GIC_DIST_PREFERRED: u64 = 0x0800_0000;
const PL011_BASE: u64 = 0x0900_0000;
const PL011_SPI_OFFSET: u32 = 1; // INTID 33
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

    /// Persistent data directory for mutable disk images (omit for ephemeral APFS-cloned run)
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Guest RAM in MiB
    #[arg(long, default_value_t = 3072)]
    ram_mb: usize,

    /// Number of vCPUs
    #[arg(long, default_value_t = 6)]
    cpus: u32,

    /// Display width in pixels
    #[arg(long, default_value_t = 720)]
    width: u32,

    /// Display height in pixels
    #[arg(long, default_value_t = 1280)]
    height: u32,

    /// Run without opening a native macOS Metal display window
    #[arg(long, default_value_t = false)]
    headless: bool,

    /// Host TCP port bridged to guest adbd over virtio-vsock (0 disables)
    #[arg(long, default_value_t = 5555)]
    adb_port: u16,

    /// Optional file path to stream guest Android logcat (/dev/hvc1)
    #[arg(long)]
    logcat: Option<PathBuf>,

    /// Extra kernel command line arguments
    #[arg(long, default_value = "console=ttyAMA0 earlycon=pl011,0x09000000 printk.devkmsg=on")]
    cmdline: String,

    /// Enable verbose vsock & pipe debugging logs
    #[arg(long, default_value_t = false)]
    debug_vsock: bool,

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
    let args = Args::parse();

    if args.headless {
        return run_vm(args, None);
    }

    // macOS AppKit requires NSWindow + NSApp event loop on the main thread (thread 0).
    // Size the window at 0.5x points for crisp 2x Retina pixel mapping (e.g. 360x640 pt -> 720x1280 px).
    let win_w = ((args.width / 2).max(240)) as i32;
    let win_h = ((args.height / 2).max(320)) as i32;
    let title = format!("droidvm — Android 17 ({}x{} Metal)", args.width, args.height);
    let win_handle = window::create_window(win_w, win_h, &title);

    let vmm_thread = thread::Builder::new()
        .name("vmm-main".to_string())
        .spawn(move || {
            if let Err(e) = run_vm(args, Some((win_handle, win_w, win_h))) {
                eprintln!("[droidvm] Fatal VM error: {e}");
            }
            window::stop_event_loop();
        })?;

    window::run_event_loop();
    let _ = vmm_thread.join();
    std::process::exit(0);
}

fn run_vm(
    args: Args,
    native_window: Option<(window::NativeWindowHandle, i32, i32)>,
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

    let mut virtio_nodes = Vec::new();

    // Register a VirtIO-MMIO device at an explicit slot (0..31 -> 0x0a000000 + slot*0x200).
    // Android's ranchu fstab hardcodes:
    //   slot 31 (0x0a003e00) = vendor.img        (vda)
    //   slot 30 (0x0a003c00) = encryptionkey.img (vdb, metadata)
    //   slot 29 (0x0a003a00) = userdata.img      (vdc, /data)
    //   slot 28 (0x0a003800) = cache.img         (vdd)
    //   slot 27 (0x0a003600) = system.img        (vde, vbmeta + super)
    macro_rules! attach_virtio_slot {
        ($slot:expr, $backend:expr) => {{
            let slot: u32 = $slot;
            let base = VIRTIO_MMIO_BASE + (slot as u64) * VIRTIO_MMIO_STRIDE;
            let spi_offset = VIRTIO_SPI_BASE_OFFSET + slot;
            let dev = Arc::new(VirtioMmioDevice::new($backend, mem.clone(), 32 + spi_offset));
            bus.register(base, VIRTIO_MMIO_STRIDE, dev);
            virtio_nodes.push(VirtioMmioNode {
                base,
                size: VIRTIO_MMIO_STRIDE,
                spi_offset,
            });
            base
        }};
    }

    let ephemeral = args.data_dir.is_none();
    let instance_dir = args
        .data_dir
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join(format!("droidvm-{}", std::process::id())));
    std::fs::create_dir_all(&instance_dir)?;

    let mut system_mmio_dev = None;
    let mut rw_disk_files: Vec<File> = Vec::new();
    if let Some(ven_path) = &vendor_img {
        let blk = VirtioBlk::open(ven_path, true, "vendor")?;
        let mb = blk.capacity_bytes() / (1024 * 1024);
        let base = attach_virtio_slot!(31, blk);
        eprintln!("[droidvm] Attached virtio-blk vda vendor.img ({mb} MiB, ro) @ 0x{base:x}");
    }
    if let Some(enc_path) = &encryptionkey_img {
        let cloned = instance_dir.join("encryptionkey.img");
        if !cloned.exists() {
            devices::virtio::blk::apfs_clone_disk(enc_path, &cloned)?;
        }
        let blk = VirtioBlk::open(&cloned, false, "metadata")?;
        if let Ok(f) = blk.try_clone_file() {
            rw_disk_files.push(f);
        }
        let mb = blk.capacity_bytes() / (1024 * 1024);
        let base = attach_virtio_slot!(30, blk);
        eprintln!(
            "[droidvm] Attached virtio-blk vdb metadata via APFS clonefile ({mb} MiB, rw) @ 0x{base:x}"
        );
    }
    if system_img.is_some() {
        let ud_path = instance_dir.join("userdata.img");
        if !ud_path.exists() {
            storage::provision_ext4_disk("userdata", 2048, "encrypt,quota,verity", &ud_path)?;
        }
        let ud_blk = VirtioBlk::open(&ud_path, false, "userdata")?;
        if let Ok(f) = ud_blk.try_clone_file() {
            rw_disk_files.push(f);
        }
        let base_ud = attach_virtio_slot!(29, ud_blk);
        eprintln!(
            "[droidvm] Attached virtio-blk vdc userdata.img (2048 MiB ext4 via APFS clonefile, rw) @ 0x{base_ud:x}"
        );

        let cache_path = instance_dir.join("cache.img");
        if !cache_path.exists() {
            storage::provision_ext4_disk("cache", 64, "", &cache_path)?;
        }
        let cache_blk = VirtioBlk::open(&cache_path, false, "cache")?;
        if let Ok(f) = cache_blk.try_clone_file() {
            rw_disk_files.push(f);
        }
        let base_c = attach_virtio_slot!(28, cache_blk);
        eprintln!(
            "[droidvm] Attached virtio-blk vdd cache.img (64 MiB ext4 via APFS clonefile, rw) @ 0x{base_c:x}"
        );
    }
    if let Some(sys_path) = &system_img {
        let blk = VirtioBlk::open(sys_path, true, "system")?;
        let mb = blk.capacity_bytes() / (1024 * 1024);
        let base = attach_virtio_slot!(27, blk);
        system_mmio_dev = Some(format!("{base:x}.virtio_mmio"));
        eprintln!("[droidvm] Attached virtio-blk vde system.img ({mb} MiB, ro) @ 0x{base:x}");
    }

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
    let vsock_slot = 23u32;
    let vsock_base = VIRTIO_MMIO_BASE + (vsock_slot as u64) * VIRTIO_MMIO_STRIDE;
    let vsock_spi_off = VIRTIO_SPI_BASE_OFFSET + vsock_slot;
    let vsock = VirtioVsock::new(GUEST_CID, mem.clone(), 32 + vsock_spi_off, args.debug_vsock);
    bus.register(
        vsock_base,
        VIRTIO_MMIO_STRIDE,
        Arc::new(VirtioVsockMmio::new(vsock.clone())),
    );
    virtio_nodes.push(VirtioMmioNode {
        base: vsock_base,
        size: VIRTIO_MMIO_STRIDE,
        spi_offset: vsock_spi_off,
    });

    // Slot 21: VirtIO-Console hvc2 (silent Bluetooth HCI sink so bt_vhci_forwarder doesn't spin on ENOENT)
    attach_virtio_slot!(21, VirtioConsole::discard());

    let boot_completed = Arc::new(AtomicBool::new(false));
    let boot_props = vec![
        ("ro.opengles.version".into(), "196608".into()),
        ("dalvik.vm.heapsize".into(), "576m".into()),
        ("qemu.sf.lcd_density".into(), "480".into()),
        ("qemu.hw.mainkeys".into(), "0".into()),
        ("qemu.adb.secure".into(), "1".into()),
        ("vendor.qemu.sf.fake_camera".into(), "none".into()),
        ("vendor.qemu.vport.bluetooth".into(), "/dev/hvc2".into()),
    ];
    vsock.register_listener(
        VSOCK_PIPE_PORT,
        AndroidPipeListener::new(boot_props, t_start, boot_completed.clone(), args.debug_vsock),
    );
    eprintln!(
        "[droidvm] Attached virtio-vsock (guest CID={GUEST_CID}, pipe mux port {VSOCK_PIPE_PORT}) @ 0x{vsock_base:x}"
    );

    // Slot 22: Hardware-accelerated VirtIO-GPU 3D (gfxstream + Mesa KosmicKrisp + ANGLE Metal + zero-copy blobs!)
    let gpu_slot = 22u32;
    let gpu_base = VIRTIO_MMIO_BASE + (gpu_slot as u64) * VIRTIO_MMIO_STRIDE;
    let gpu_spi_off = VIRTIO_SPI_BASE_OFFSET + gpu_slot;
    let gpu = VirtioGpu::new(
        args.width,
        args.height,
        mem.clone(),
        32 + gpu_spi_off,
        true,
        native_window,
    )?;
    bus.register(
        gpu_base,
        VIRTIO_MMIO_STRIDE,
        Arc::new(VirtioGpuMmio::new(gpu.clone())),
    );
    virtio_nodes.push(VirtioMmioNode {
        base: gpu_base,
        size: VIRTIO_MMIO_STRIDE,
        spi_offset: gpu_spi_off,
    });
    eprintln!(
        "[droidvm] Attached virtio-gpu 3D (KosmicKrisp + ANGLE Metal, {}x{}, SHM=0x{:x} {} MiB) @ 0x{:x}",
        args.width,
        args.height,
        GPU_SHM_BASE,
        GPU_SHM_LEN / (1024 * 1024),
        gpu_base
    );

    // Slot 20: VirtIO-Input Multitouch Touchscreen
    let touch_slot = 20u32;
    let touch_base = VIRTIO_MMIO_BASE + (touch_slot as u64) * VIRTIO_MMIO_STRIDE;
    let touch_spi_off = VIRTIO_SPI_BASE_OFFSET + touch_slot;
    let touchscreen = VirtioTouchscreen::new(mem.clone(), 32 + touch_spi_off);
    bus.register(touch_base, VIRTIO_MMIO_STRIDE, touchscreen.mmio());
    virtio_nodes.push(VirtioMmioNode {
        base: touch_base,
        size: VIRTIO_MMIO_STRIDE,
        spi_offset: touch_spi_off,
    });

    // Slot 19: VirtIO-Input Keyboard
    let kbd_slot = 19u32;
    let kbd_base = VIRTIO_MMIO_BASE + (kbd_slot as u64) * VIRTIO_MMIO_STRIDE;
    let kbd_spi_off = VIRTIO_SPI_BASE_OFFSET + kbd_slot;
    let keyboard = VirtioKeyboard::new(mem.clone(), 32 + kbd_spi_off);
    bus.register(kbd_base, VIRTIO_MMIO_STRIDE, keyboard.mmio());
    virtio_nodes.push(VirtioMmioNode {
        base: kbd_base,
        size: VIRTIO_MMIO_STRIDE,
        spi_offset: kbd_spi_off,
    });
    eprintln!(
        "[droidvm] Attached virtio-input touchscreen (@ 0x{touch_base:x}) + keyboard (@ 0x{kbd_base:x})"
    );

    if native_window.is_some() {
        window::attach_input(touchscreen.clone(), keyboard.clone());
    }

    let bus = Arc::new(bus);

    // Load initrd + #BOOTCONFIG
    let (initrd_start, initrd_end, extra_cmdline) = if let Some(ref rd) = initrd_path {
        let mut bc = String::from(
            "androidboot.hardware=\"ranchu\"\n\
             androidboot.qemu=\"1\"\n\
             androidboot.veritymode=\"enforcing\"\n\
             androidboot.serialno=\"DROIDVM0001\"\n\
             androidboot.dalvik.vm.heapsize=\"576m\"\n\
             androidboot.opengles.version=\"196608\"\n\
             androidboot.hardware.gralloc=\"minigbm\"\n\
             androidboot.hardwareegl=\"emulation\"\n\
             androidboot.hardware.vulkan=\"ranchu\"\n\
             androidboot.hardware.gltransport=\"virtio-gpu-asg\"\n\
             androidboot.debug.hwui.renderer=\"skiagl\"\n\
             androidboot.debug.renderengine.backend=\"skiaglthreaded\"\n\
             androidboot.debug.sf.nobootanimation=\"1\"\n\
             androidboot.logcat=\"*:W\"\n",
        );
        if let Some(sys_dev) = &system_mmio_dev {
            bc.push_str(&format!("androidboot.boot_devices=\"{sys_dev}\"\n"));
        }
        if let Some(pubkey) = read_host_adb_pubkey() {
            bc.push_str(&format!("androidboot.qemu.adb.pubkey=\"{pubkey}\"\n"));
            eprintln!("[droidvm] Injected host ~/.android/adbkey.pub into bootconfig");
        }
        if let Some(vb_path) = &vbmeta_params {
            if let Ok(txt) = std::fs::read_to_string(vb_path) {
                for line in txt.lines() {
                    let line = line.trim();
                    if let Some(rest) = line.strip_prefix("param: \"") {
                        if let Some(kv) = rest.strip_suffix('"') {
                            if let Some((k, v)) = kv.split_once('=') {
                                bc.push_str(&format!("{k}=\"{v}\"\n"));
                            }
                        }
                    }
                }
            }
        }
        let (s, e) = boot::load_initrd(&mem, rd, RAM_BASE + INITRD_OFFSET, Some(&bc))?;
        eprintln!(
            "[droidvm] Loaded initrd {} (+bootconfig) -> IPA 0x{:x}..0x{:x} ({} KB)",
            rd.display(),
            s,
            e,
            (e - s) / 1024
        );
        (Some(s), Some(e), " bootconfig")
    } else {
        (None, None, "")
    };

    let full_cmdline = format!("{}{}", args.cmdline, extra_cmdline);
    let dtb = fdt::build_fdt(&FdtConfig {
        num_cpus,
        ram_base: RAM_BASE,
        ram_size: ram_size as u64,
        gic,
        pl011_base: PL011_BASE,
        pl011_spi_offset: PL011_SPI_OFFSET,
        initrd_start,
        initrd_end,
        bootargs: &full_cmdline,
        virtio_devices: &virtio_nodes,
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
    let adb_shutdown = Arc::new(AtomicBool::new(false));
    if args.adb_port != 0 {
        services::adb::spawn_adb_tcp_bridge(args.adb_port, vsock.sender(), adb_shutdown.clone())?;
    }

    // Wire native window close button -> clean VM shutdown
    if native_window.is_some() {
        let psci_close = psci.clone();
        let ids_close = vcpu_ids.clone();
        let adb_close = adb_shutdown.clone();
        window::set_on_close(move || {
            eprintln!("[droidvm] Window closed, shutting down VM cleanly...");
            adb_close.store(true, Ordering::SeqCst);
            psci_close.request_shutdown();
            let mut ids = ids_close.lock().unwrap().clone();
            let _ = hv::force_exit_vcpus(&mut ids);
        });
    }

    // Install SIGINT/SIGTERM handler so Ctrl-C exits cleanly and flushes mutable disks
    unsafe {
        libc::signal(libc::SIGINT, handle_termination_signal as *const () as usize);
        libc::signal(libc::SIGTERM, handle_termination_signal as *const () as usize);
    }
    {
        let psci_sig = psci.clone();
        let ids_sig = vcpu_ids.clone();
        let adb_sig = adb_shutdown.clone();
        thread::Builder::new()
            .name("signal-watcher".to_string())
            .spawn(move || {
                while !psci_sig.shutdown.load(Ordering::Relaxed) {
                    if SIG_STOP_REQUESTED.load(Ordering::Relaxed) {
                        eprintln!("\n[droidvm] Signal received, shutting down VM cleanly...");
                        adb_sig.store(true, Ordering::SeqCst);
                        psci_sig.request_shutdown();
                        let mut ids = ids_sig.lock().unwrap().clone();
                        let _ = hv::force_exit_vcpus(&mut ids);
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            })?;
    }

    // Optional timeout watchdog for benchmarking
    if let Some(secs) = args.timeout_secs {
        let psci_wd = psci.clone();
        let ids_wd = vcpu_ids.clone();
        let adb_wd = adb_shutdown.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(secs));
            eprintln!("\n[droidvm] Timeout ({secs}s) reached, shutting down VM cleanly...");
            adb_wd.store(true, Ordering::SeqCst);
            psci_wd.request_shutdown();
            let mut ids = ids_wd.lock().unwrap().clone();
            let _ = hv::force_exit_vcpus(&mut ids);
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

    if ephemeral {
        let _ = std::fs::remove_dir_all(&instance_dir);
    }
    // Exit directly so gfxstream background ring threads (whose guest vCPUs are already stopped)
    // do not stall process exit.
    let _ = gpu;
    if native_window.is_some() {
        window::stop_event_loop();
    }
    std::process::exit(0);
}
