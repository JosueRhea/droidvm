use std::ffi::c_void;
use std::io;
use std::ptr;

/// Guest RAM backed by anonymous demand-paged `mmap`.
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
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                aligned_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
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
            libc::munmap(self.ptr as *mut c_void, self.size);
        }
    }
}
