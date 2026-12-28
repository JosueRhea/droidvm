use crate::hv::GicLayout;

const FDT_MAGIC: u32 = 0xd00d_feed;
const FDT_VERSION: u32 = 17;
const FDT_LAST_COMP_VERSION: u32 = 16;

const FDT_BEGIN_NODE: u32 = 1;
const FDT_END_NODE: u32 = 2;
const FDT_PROP: u32 = 3;
const FDT_END: u32 = 9;

pub const GIC_PHANDLE: u32 = 1;
pub const CLK_PHANDLE: u32 = 2;

/// A device of Google's emulator. `name` is what its driver looks for, without the vendor.
pub struct GoldfishNode {
    pub name: &'static str,
    pub base: u64,
    pub size: u64,
    pub spi_offset: u32,
}

pub struct VirtioMmioNode {
    pub base: u64,
    pub size: u64,
    /// SPI offset (0-based, i.e., INTID - 32)
    pub spi_offset: u32,
}

pub struct FdtConfig<'a> {
    pub num_cpus: u32,
    pub ram_base: u64,
    pub ram_size: u64,
    pub gic: GicLayout,
    pub pl011_base: u64,
    pub pl011_spi_offset: u32,
    pub pl031_base: u64,
    pub pl031_spi_offset: u32,
    pub initrd_start: Option<u64>,
    pub initrd_end: Option<u64>,
    pub bootargs: &'a str,
    pub virtio_devices: &'a [VirtioMmioNode],
    pub goldfish_devices: &'a [GoldfishNode],
    pub vendor_partition: Option<&'a str>,
    pub pci: Option<PciNode>,
}

/// A PCI bus with a window for registers and one, prefetchable, for memory. Each is a start and a length.
pub struct PciNode {
    pub config: (u64, u64),
    pub registers: (u64, u64),
    pub memory: (u64, u64),
}

struct FdtBuilder {
    struct_buf: Vec<u8>,
    strings_buf: Vec<u8>,
}

impl FdtBuilder {
    fn new() -> Self {
        Self {
            struct_buf: Vec::with_capacity(4096),
            strings_buf: Vec::with_capacity(1024),
        }
    }

    fn push_u32(&mut self, v: u32) {
        self.struct_buf.extend_from_slice(&v.to_be_bytes());
    }

    fn align4(&mut self) {
        while self.struct_buf.len() % 4 != 0 {
            self.struct_buf.push(0);
        }
    }

    fn intern_string(&mut self, s: &str) -> u32 {
        let needle = [s.as_bytes(), &[0]].concat();
        if let Some(pos) = self
            .strings_buf
            .windows(needle.len())
            .position(|w| w == needle.as_slice() && (w.as_ptr() == self.strings_buf.as_ptr()))
        {
            return pos as u32;
        }
        // Simple scan at NUL boundaries
        let mut idx = 0usize;
        while idx < self.strings_buf.len() {
            if self.strings_buf[idx..].starts_with(&needle) {
                return idx as u32;
            }
            while idx < self.strings_buf.len() && self.strings_buf[idx] != 0 {
                idx += 1;
            }
            idx += 1;
        }
        let off = self.strings_buf.len() as u32;
        self.strings_buf.extend_from_slice(&needle);
        off
    }

    fn begin_node(&mut self, name: &str) {
        self.push_u32(FDT_BEGIN_NODE);
        self.struct_buf.extend_from_slice(name.as_bytes());
        self.struct_buf.push(0);
        self.align4();
    }

    fn end_node(&mut self) {
        self.push_u32(FDT_END_NODE);
    }

    fn prop_bytes(&mut self, name: &str, val: &[u8]) {
        let nameoff = self.intern_string(name);
        self.push_u32(FDT_PROP);
        self.push_u32(val.len() as u32);
        self.push_u32(nameoff);
        self.struct_buf.extend_from_slice(val);
        self.align4();
    }

    fn prop_empty(&mut self, name: &str) {
        self.prop_bytes(name, &[]);
    }

    fn prop_u32(&mut self, name: &str, v: u32) {
        self.prop_bytes(name, &v.to_be_bytes());
    }

    fn prop_u64(&mut self, name: &str, v: u64) {
        self.prop_bytes(name, &v.to_be_bytes());
    }

    fn prop_u32_list(&mut self, name: &str, vals: &[u32]) {
        let mut buf = Vec::with_capacity(vals.len() * 4);
        for v in vals {
            buf.extend_from_slice(&v.to_be_bytes());
        }
        self.prop_bytes(name, &buf);
    }

    fn prop_u64_list(&mut self, name: &str, vals: &[u64]) {
        let mut buf = Vec::with_capacity(vals.len() * 8);
        for v in vals {
            buf.extend_from_slice(&v.to_be_bytes());
        }
        self.prop_bytes(name, &buf);
    }

    fn prop_str(&mut self, name: &str, s: &str) {
        let mut buf = Vec::with_capacity(s.len() + 1);
        buf.extend_from_slice(s.as_bytes());
        buf.push(0);
        self.prop_bytes(name, &buf);
    }

    fn prop_str_list(&mut self, name: &str, list: &[&str]) {
        let mut buf = Vec::new();
        for s in list {
            buf.extend_from_slice(s.as_bytes());
            buf.push(0);
        }
        self.prop_bytes(name, &buf);
    }

    fn finish(mut self) -> Vec<u8> {
        self.push_u32(FDT_END);

        let header_size = 40u32;
        let rsvmap_offset = 48u32; // 8-byte aligned
        let rsvmap_size = 16u32; // one empty terminator entry (16 zero bytes)
        let struct_offset = rsvmap_offset + rsvmap_size;
        let struct_size = self.struct_buf.len() as u32;
        let strings_offset = struct_offset + struct_size;
        let strings_size = self.strings_buf.len() as u32;
        let totalsize = strings_offset + strings_size;

        let mut out = Vec::with_capacity(totalsize as usize);
        out.extend_from_slice(&FDT_MAGIC.to_be_bytes());
        out.extend_from_slice(&totalsize.to_be_bytes());
        out.extend_from_slice(&struct_offset.to_be_bytes());
        out.extend_from_slice(&strings_offset.to_be_bytes());
        out.extend_from_slice(&rsvmap_offset.to_be_bytes());
        out.extend_from_slice(&FDT_VERSION.to_be_bytes());
        out.extend_from_slice(&FDT_LAST_COMP_VERSION.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes()); // boot_cpuid_phys
        out.extend_from_slice(&strings_size.to_be_bytes());
        out.extend_from_slice(&struct_size.to_be_bytes());
        debug_assert_eq!(out.len(), header_size as usize);

        // Padding to rsvmap_offset (8 bytes) + empty mem_rsvmap entry (16 bytes)
        out.resize((rsvmap_offset + rsvmap_size) as usize, 0);
        out.extend_from_slice(&self.struct_buf);
        out.extend_from_slice(&self.strings_buf);
        out
    }
}

pub fn build_fdt(cfg: &FdtConfig<'_>) -> Vec<u8> {
    let mut b = FdtBuilder::new();

    // Root node
    b.begin_node("");
    b.prop_str("compatible", "linux,dummy-virt");
    b.prop_u32("#address-cells", 2);
    b.prop_u32("#size-cells", 2);
    b.prop_u32("interrupt-parent", GIC_PHANDLE);

    // /chosen
    b.begin_node("chosen");
    b.prop_str("bootargs", cfg.bootargs);
    b.prop_str("stdout-path", &format!("/pl011@{:x}", cfg.pl011_base));
    if let (Some(start), Some(end)) = (cfg.initrd_start, cfg.initrd_end) {
        b.prop_u64("linux,initrd-start", start);
        b.prop_u64("linux,initrd-end", end);
    }
    b.end_node();

    // /memory
    b.begin_node(&format!("memory@{:x}", cfg.ram_base));
    b.prop_str("device_type", "memory");
    b.prop_u64_list("reg", &[cfg.ram_base, cfg.ram_size]);
    b.end_node();

    // /cpus
    b.begin_node("cpus");
    b.prop_u32("#address-cells", 1);
    b.prop_u32("#size-cells", 0);
    for cpu_id in 0..cfg.num_cpus {
        b.begin_node(&format!("cpu@{cpu_id}"));
        b.prop_str("device_type", "cpu");
        b.prop_str("compatible", "arm,arm-v8");
        b.prop_u32("reg", cpu_id);
        b.prop_str("enable-method", "psci");
        b.end_node();
    }
    b.end_node();

    // /psci
    b.begin_node("psci");
    b.prop_str_list("compatible", &["arm,psci-1.0", "arm,psci-0.2", "arm,psci"]);
    b.prop_str("method", "hvc");
    b.end_node();

    // /intc (Apple in-kernel GICv3)
    b.begin_node(&format!("intc@{:x}", cfg.gic.dist_base));
    b.prop_str("compatible", "arm,gic-v3");
    b.prop_u32("#interrupt-cells", 3);
    b.prop_u32("#address-cells", 2);
    b.prop_u32("#size-cells", 2);
    b.prop_empty("interrupt-controller");
    b.prop_u32("phandle", GIC_PHANDLE);
    b.prop_u32("#redistributor-regions", 1);
    b.prop_u64("redistributor-stride", cfg.gic.redist_stride);
    b.prop_u64_list(
        "reg",
        &[
            cfg.gic.dist_base,
            cfg.gic.dist_size,
            cfg.gic.redist_base,
            cfg.gic.redist_region_size,
        ],
    );
    b.end_node();

    // /timer (ARMv8 arch timer; PPIs = INTID - 16)
    let ptimer_ppi = cfg.gic.ptimer_intid.saturating_sub(16);
    let vtimer_ppi = cfg.gic.vtimer_intid.saturating_sub(16);
    b.begin_node("timer");
    b.prop_str("compatible", "arm,armv8-timer");
    b.prop_empty("always-on");
    // [sec-phys, non-sec-phys, virt, hyp], type=1 (PPI), flags=4 (active-high level)
    b.prop_u32_list(
        "interrupts",
        &[
            1, 13, 4, // secure phys
            1, ptimer_ppi, 4, // non-secure phys
            1, vtimer_ppi, 4, // virtual
            1, 10, 4, // hyp
        ],
    );
    b.end_node();

    // /apb-pclk (24 MHz reference clock for PL011)
    b.begin_node("apb-pclk");
    b.prop_str("compatible", "fixed-clock");
    b.prop_u32("#clock-cells", 0);
    b.prop_u32("clock-frequency", 24_000_000);
    b.prop_str("clock-output-names", "clk24mhz");
    b.prop_u32("phandle", CLK_PHANDLE);
    b.end_node();

    // /pl011 UART
    b.begin_node(&format!("pl011@{:x}", cfg.pl011_base));
    b.prop_str_list("compatible", &["arm,pl011", "arm,primecell"]);
    b.prop_u64_list("reg", &[cfg.pl011_base, 0x1000]);
    b.prop_u32_list("interrupts", &[0, cfg.pl011_spi_offset, 4]);
    b.prop_u32_list("clocks", &[CLK_PHANDLE, CLK_PHANDLE]);
    b.prop_str_list("clock-names", &["uartclk", "apb_pclk"]);
    b.end_node();

    // /pl031 real-time clock
    b.begin_node(&format!("pl031@{:x}", cfg.pl031_base));
    b.prop_str_list("compatible", &["arm,pl031", "arm,primecell"]);
    b.prop_u64_list("reg", &[cfg.pl031_base, 0x1000]);
    b.prop_u32_list("interrupts", &[0, cfg.pl031_spi_offset, 4]);
    b.prop_u32("clocks", CLK_PHANDLE);
    b.prop_str("clock-names", "apb_pclk");
    b.end_node();

    // /firmware/android/vbmeta (for Android Verified Boot first-stage mount)
    b.begin_node("firmware");
    b.begin_node("android");
    b.prop_str("compatible", "android,firmware");
    b.begin_node("vbmeta");
    b.prop_str("compatible", "android,vbmeta");
    b.prop_str("parts", "vbmeta");
    b.end_node();
    if let Some(dev) = cfg.vendor_partition {
        // Android 9 mounts this one before it can read its list of file systems.
        b.begin_node("fstab");
        b.prop_str("compatible", "android,fstab");
        b.begin_node("vendor");
        b.prop_str("compatible", "android,vendor");
        b.prop_str("dev", dev);
        b.prop_str("type", "ext4");
        b.prop_str("mnt_flags", "noatime,ro,errors=panic");
        b.prop_str("fsmgr_flags", "wait");
        b.end_node();
        b.end_node();
    }
    b.end_node();
    b.end_node();

    for dev in cfg.goldfish_devices {
        b.begin_node(&format!("{}@{:x}", dev.name.replace('-', "_"), dev.base));
        // The kernels of Android 8 and older use the second name.
        b.prop_str_list("compatible", &[&format!("google,{}", dev.name), &format!("generic,{}", dev.name)]);
        b.prop_u64_list("reg", &[dev.base, dev.size]);
        b.prop_u32_list("interrupts", &[0, dev.spi_offset, 4]);
        b.end_node();
    }

    if let Some(pci) = &cfg.pci {
        let split = |v: u64| [(v >> 32) as u32, v as u32];
        let range = |kind: u32, (base, size): (u64, u64)| {
            let ([hi, lo], [size_hi, size_lo]) = (split(base), split(size));
            [kind, hi, lo, hi, lo, size_hi, size_lo] // address on the bus, address outside, length
        };
        b.begin_node(&format!("pcie@{:x}", pci.config.0));
        b.prop_str("compatible", "pci-host-ecam-generic");
        b.prop_str("device_type", "pci");
        b.prop_u32("#address-cells", 3);
        b.prop_u32("#size-cells", 2);
        b.prop_u32_list("bus-range", &[0, 0]);
        b.prop_u64_list("reg", &[pci.config.0, pci.config.1]);
        b.prop_u32_list("ranges", &[range(0x0200_0000, pci.registers), range(0x4300_0000, pci.memory)].concat());
        b.prop_empty("dma-coherent");
        b.end_node();
    }

    // VirtIO-MMIO slots
    for dev in cfg.virtio_devices {
        b.begin_node(&format!("virtio_mmio@{:x}", dev.base));
        b.prop_str("compatible", "virtio,mmio");
        b.prop_u64_list("reg", &[dev.base, dev.size]);
        b.prop_u32_list("interrupts", &[0, dev.spi_offset, 4]); // SPI, level high
        b.prop_empty("dma-coherent");
        b.end_node();
    }

    b.end_node(); // root
    b.finish()
}
