use std::ffi::c_void;
use std::io;
use std::ptr;

use crate::hv::sys;

/// Guest RAM backed by anonymous demand-paged memory from `hv_vm_allocate`.
/// Physical host pages are only faulted in when the guest touches them.
pub struct GuestMemory {
    base_ipa: u64,
    ptr: *mut u8,
    size: usize,
}

unsafe impl Send for GuestMemory {}
unsafe impl Sync for GuestMemory {}

impl GuestMemory {
    pub fn allocate(base_ipa: u64, size: usize) -> io::Result<Self> {
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let aligned_size = (size + page - 1) & !(page - 1);
        // Not mmap: macOS charges mmap'd guest RAM to the process twice (once for our mapping, once
        // for the guest's), doubling the reported footprint and memory-pressure ranking.
        let mut ptr = ptr::null_mut();
        let rc = unsafe { sys::hv_vm_allocate(&mut ptr, aligned_size, 0) };
        if rc != 0 {
            return Err(io::Error::other(format!("hv_vm_allocate failed: 0x{rc:x}")));
        }
        Ok(Self {
            base_ipa,
            ptr: ptr as *mut u8,
            size: aligned_size,
        })
    }

    pub fn base_ipa(&self) -> u64 {
        self.base_ipa
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn host_ptr(&self) -> *mut c_void {
        self.ptr as *mut c_void
    }

    #[inline]
    pub fn gpa_to_host(&self, gpa: u64, len: usize) -> Option<*mut u8> {
        let off = gpa.checked_sub(self.base_ipa)? as usize;
        let end = off.checked_add(len)?;
        if end <= self.size {
            Some(unsafe { self.ptr.add(off) })
        } else {
            None
        }
    }

    pub fn write_slice(&self, gpa: u64, data: &[u8]) -> Option<()> {
        let dst = self.gpa_to_host(gpa, data.len())?;
        unsafe {
            ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
        }
        Some(())
    }

    pub fn read_slice(&self, gpa: u64, out: &mut [u8]) -> Option<()> {
        let src = self.gpa_to_host(gpa, out.len())?;
        unsafe {
            ptr::copy_nonoverlapping(src, out.as_mut_ptr(), out.len());
        }
        Some(())
    }

    /// Appends guest memory to `out`. Adds nothing if any of it is outside.
    pub fn append_to(&self, gpa: u64, len: usize, out: &mut Vec<u8>) {
        if let Some(src) = self.gpa_to_host(gpa, len) {
            // SAFETY: the range lies inside guest RAM, and `out` is ours.
            unsafe {
                out.reserve(len);
                ptr::copy_nonoverlapping(src, out.as_mut_ptr().add(out.len()), len);
                out.set_len(out.len() + len);
            }
        }
    }

    pub fn read_u16_le(&self, gpa: u64) -> Option<u16> {
        let mut buf = [0u8; 2];
        self.read_slice(gpa, &mut buf)?;
        Some(u16::from_le_bytes(buf))
    }

    pub fn read_u32_le(&self, gpa: u64) -> Option<u32> {
        let mut buf = [0u8; 4];
        self.read_slice(gpa, &mut buf)?;
        Some(u32::from_le_bytes(buf))
    }

    pub fn read_u64_le(&self, gpa: u64) -> Option<u64> {
        let mut buf = [0u8; 8];
        self.read_slice(gpa, &mut buf)?;
        Some(u64::from_le_bytes(buf))
    }

    pub fn write_u16_le(&self, gpa: u64, v: u16) -> Option<()> {
        self.write_slice(gpa, &v.to_le_bytes())
    }

    pub fn write_u32_le(&self, gpa: u64, v: u32) -> Option<()> {
        self.write_slice(gpa, &v.to_le_bytes())
    }
}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        unsafe {
            sys::hv_vm_deallocate(self.ptr as *mut c_void, self.size);
        }
    }
}
