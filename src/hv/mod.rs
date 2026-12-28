pub mod sys;

use std::ffi::c_void;
use std::ptr;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum HvError {
    #[error("Hypervisor call `{op}` failed with code 0x{code:08x} ({desc})")]
    Api {
        op: &'static str,
        code: u32,
        desc: &'static str,
    },
}

pub type Result<T> = std::result::Result<T, HvError>;

fn describe(code: u32) -> &'static str {
    match code {
        0xfae9_4001 => "HV_ERROR",
        0xfae9_4002 => "HV_BUSY",
        0xfae9_4003 => "HV_BAD_ARGUMENT",
        0xfae9_4004 => "HV_ILLEGAL_GUEST_STATE",
        0xfae9_4005 => "HV_NO_RESOURCES",
        0xfae9_4006 => "HV_NO_DEVICE",
        0xfae9_4007 => "HV_DENIED (missing com.apple.security.hypervisor entitlement?)",
        0xfae9_4008 => "HV_EXISTS",
        0xfae9_400f => "HV_UNSUPPORTED",
        _ => "UNKNOWN",
    }
}

#[inline]
pub fn check(op: &'static str, ret: sys::hv_return_t) -> Result<()> {
    if ret == sys::HV_SUCCESS {
        Ok(())
    } else {
        let code = ret as u32;
        Err(HvError::Api {
            op,
            code,
            desc: describe(code),
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct GicLayout {
    pub dist_base: u64,
    pub dist_size: u64,
    pub redist_base: u64,
    pub redist_region_size: u64,
    pub redist_stride: u64,
    pub spi_base: u32,
    pub spi_count: u32,
    pub vtimer_intid: u32,
    pub ptimer_intid: u32,
}

fn align_up(val: u64, align: u64) -> u64 {
    if align == 0 {
        val
    } else {
        (val + align - 1) & !(align - 1)
    }
}

pub struct Vm;

impl Vm {
    pub fn create() -> Result<Self> {
        unsafe { check("hv_vm_create", sys::hv_vm_create(ptr::null_mut()))? };
        Ok(Self)
    }

    pub fn max_vcpu_count() -> Result<u32> {
        let mut count = 0u32;
        unsafe { check("hv_vm_get_max_vcpu_count", sys::hv_vm_get_max_vcpu_count(&mut count))? };
        Ok(count)
    }

    /// Creates macOS 15+ hardware-accelerated in-kernel GICv3.
    /// Must be called AFTER `Vm::create()` and BEFORE any `Vcpu::create()`.
    pub fn create_gic(&self, preferred_dist_base: u64) -> Result<GicLayout> {
        let mut dist_size = 0usize;
        let mut dist_align = 0usize;
        let mut redist_region_size = 0usize;
        let mut redist_stride = 0usize;
        let mut redist_align = 0usize;
        let mut spi_base = 0u32;
        let mut spi_count = 0u32;
        let mut vtimer_intid = 27u32;
        let mut ptimer_intid = 30u32;

        unsafe {
            check("hv_gic_get_distributor_size", sys::hv_gic_get_distributor_size(&mut dist_size))?;
            check(
                "hv_gic_get_distributor_base_alignment",
                sys::hv_gic_get_distributor_base_alignment(&mut dist_align),
            )?;
            check(
                "hv_gic_get_redistributor_region_size",
                sys::hv_gic_get_redistributor_region_size(&mut redist_region_size),
            )?;
            check(
                "hv_gic_get_redistributor_size",
                sys::hv_gic_get_redistributor_size(&mut redist_stride),
            )?;
            check(
                "hv_gic_get_redistributor_base_alignment",
                sys::hv_gic_get_redistributor_base_alignment(&mut redist_align),
            )?;
            check(
                "hv_gic_get_spi_interrupt_range",
                sys::hv_gic_get_spi_interrupt_range(&mut spi_base, &mut spi_count),
            )?;
            let _ = sys::hv_gic_get_intid(sys::HV_GIC_INT_EL1_VIRTUAL_TIMER, &mut vtimer_intid);
            let _ = sys::hv_gic_get_intid(sys::HV_GIC_INT_EL1_PHYSICAL_TIMER, &mut ptimer_intid);
        }

        let dist_base = align_up(preferred_dist_base, dist_align as u64);
        // Place GICR at 0x0c00_0000+ so its 32 MiB region never overlaps PL011 (0x0900_0000) or VirtIO-MMIO (0x0a00_0000).
        let redist_base = align_up(0x0c00_0000u64.max(dist_base + dist_size as u64), (redist_align as u64).max(0x10_0000));

        unsafe {
            let cfg = sys::hv_gic_config_create();
            let res = (|| -> Result<()> {
                check(
                    "hv_gic_config_set_distributor_base",
                    sys::hv_gic_config_set_distributor_base(cfg, dist_base),
                )?;
                check(
                    "hv_gic_config_set_redistributor_base",
                    sys::hv_gic_config_set_redistributor_base(cfg, redist_base),
                )?;
                check("hv_gic_create", sys::hv_gic_create(cfg))?;
                // Firmware normally hands every interrupt to the kernel (group 1) before it starts.
                // Kernels before 4.7 count on that and never get one otherwise.
                for bank in 1..(spi_base + spi_count).div_ceil(32) as u16 {
                    check(
                        "hv_gic_set_distributor_reg",
                        sys::hv_gic_set_distributor_reg(GIC_IGROUPR + bank * 4, 0xffff_ffff),
                    )?;
                }
                Ok(())
            })();
            sys::os_release(cfg);
            res?;
        }

        Ok(GicLayout {
            dist_base,
            dist_size: dist_size as u64,
            redist_base,
            redist_region_size: redist_region_size as u64,
            redist_stride: redist_stride as u64,
            spi_base,
            spi_count,
            vtimer_intid,
            ptimer_intid,
        })
    }

    pub unsafe fn map_memory(
        &self,
        host_ptr: *mut c_void,
        ipa: u64,
        size: usize,
        flags: u64,
    ) -> Result<()> {
        check("hv_vm_map", sys::hv_vm_map(host_ptr, ipa, size, flags))
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        unsafe {
            let _ = sys::hv_vm_destroy();
        }
    }
}

/// Thread-safe SPI line assertion directly into Apple's in-kernel GICv3.
/// Zero userspace GIC emulation, zero Big QEMU Lock, zero POSIX signals.
#[inline]
pub fn gic_set_spi(intid: u32, level: bool) -> Result<()> {
    unsafe { check("hv_gic_set_spi", sys::hv_gic_set_spi(intid, level)) }
}

/// Map host memory into guest IPA space (used for zero-copy VirtIO-GPU host-visible blobs).
pub unsafe fn vm_map(host_ptr: *mut c_void, ipa: u64, size: usize, flags: u64) -> Result<()> {
    check("hv_vm_map", sys::hv_vm_map(host_ptr, ipa, size, flags))
}

/// Unmap guest IPA region (used when unmapping VirtIO-GPU host-visible blobs).
pub unsafe fn vm_unmap(ipa: u64, size: usize) -> Result<()> {
    check("hv_vm_unmap", sys::hv_vm_unmap(ipa, size))
}

/// Asynchronously kick vCPUs out of `hv_vcpu_run` (used on shutdown).
pub fn force_exit_vcpus(ids: &mut [sys::hv_vcpu_t]) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    unsafe {
        check(
            "hv_vcpus_exit",
            sys::hv_vcpus_exit(ids.as_mut_ptr(), ids.len() as u32),
        )
    }
}

/// `GICD_IGROUPR<n>` / `GICR_IGROUPR0`: which interrupts belong to the kernel rather than to firmware.
const GIC_IGROUPR: u16 = 0x0080;
const GICR_SGI_FRAME: u32 = 0x1_0000;

pub struct Vcpu {
    id: sys::hv_vcpu_t,
    exit_ptr: *const sys::hv_vcpu_exit_t,
}

impl Vcpu {
    pub fn create() -> Result<Self> {
        let mut id: sys::hv_vcpu_t = 0;
        let mut exit_ptr: *const sys::hv_vcpu_exit_t = ptr::null();
        unsafe {
            check(
                "hv_vcpu_create",
                sys::hv_vcpu_create(&mut id, &mut exit_ptr, ptr::null_mut()),
            )?;
        }
        Ok(Self { id, exit_ptr })
    }

    pub fn id(&self) -> sys::hv_vcpu_t {
        self.id
    }

    #[inline]
    pub fn run(&mut self) -> Result<sys::hv_vcpu_exit_t> {
        unsafe {
            check("hv_vcpu_run", sys::hv_vcpu_run(self.id))?;
            Ok(*self.exit_ptr)
        }
    }

    #[inline]
    pub fn get_reg(&self, reg: u32) -> Result<u64> {
        let mut val = 0u64;
        unsafe { check("hv_vcpu_get_reg", sys::hv_vcpu_get_reg(self.id, reg, &mut val))? };
        Ok(val)
    }

    #[inline]
    pub fn set_reg(&mut self, reg: u32, val: u64) -> Result<()> {
        unsafe { check("hv_vcpu_set_reg", sys::hv_vcpu_set_reg(self.id, reg, val)) }
    }

    #[inline]
    pub fn get_x(&self, idx: u32) -> Result<u64> {
        if idx == 31 {
            return Ok(0); // XZR
        }
        self.get_reg(sys::HV_REG_X0 + idx)
    }

    #[inline]
    pub fn set_x(&mut self, idx: u32, val: u64) -> Result<()> {
        if idx == 31 {
            return Ok(()); // XZR
        }
        self.set_reg(sys::HV_REG_X0 + idx, val)
    }

    /// Hand this CPU's own interrupts (timers, CPU-to-CPU) to the kernel, as firmware would.
    pub fn release_private_interrupts(&self) -> Result<()> {
        let reg = GICR_SGI_FRAME + GIC_IGROUPR as u32;
        unsafe {
            check(
                "hv_gic_set_redistributor_reg",
                sys::hv_gic_set_redistributor_reg(self.id, reg, 0xffff_ffff),
            )
        }
    }

    #[allow(dead_code)]
    #[inline]
    pub fn get_sys_reg(&self, reg: u16) -> Result<u64> {
        let mut val = 0u64;
        unsafe {
            check(
                "hv_vcpu_get_sys_reg",
                sys::hv_vcpu_get_sys_reg(self.id, reg, &mut val),
            )?
        };
        Ok(val)
    }

    #[inline]
    pub fn set_sys_reg(&mut self, reg: u16, val: u64) -> Result<()> {
        unsafe {
            check(
                "hv_vcpu_set_sys_reg",
                sys::hv_vcpu_set_sys_reg(self.id, reg, val),
            )
        }
    }

    pub fn exec_time_ticks(&self) -> Result<u64> {
        let mut t = 0u64;
        unsafe { check("hv_vcpu_get_exec_time", sys::hv_vcpu_get_exec_time(self.id, &mut t))? };
        Ok(t)
    }
}

impl Drop for Vcpu {
    fn drop(&mut self) {
        unsafe {
            let _ = sys::hv_vcpu_destroy(self.id);
        }
    }
}
