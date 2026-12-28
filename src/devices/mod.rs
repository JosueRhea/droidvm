pub mod goldfish;
pub mod pl011;
pub mod pl031;
pub mod virtio;

use std::sync::Arc;

pub trait MmioDevice: Send + Sync {
    fn read(&self, offset: u64, size: usize) -> u64;
    fn write(&self, offset: u64, size: usize, value: u64);
}

struct MmioRegion {
    base: u64,
    end: u64,
    dev: Arc<dyn MmioDevice>,
}

/// Lock-free immutable MMIO address router shared across all vCPU threads.
pub struct MmioBus {
    regions: Vec<MmioRegion>,
}

impl MmioBus {
    pub fn new() -> Self {
        Self {
            regions: Vec::new(),
        }
    }

    pub fn register(&mut self, base: u64, size: u64, dev: Arc<dyn MmioDevice>) {
        self.regions.push(MmioRegion {
            base,
            end: base + size,
            dev,
        });
        self.regions.sort_by_key(|r| r.base);
    }

    #[inline]
    fn find(&self, addr: u64) -> Option<(&dyn MmioDevice, u64)> {
        let idx = self.regions.partition_point(|r| r.end <= addr);
        let r = self.regions.get(idx)?;
        if addr >= r.base && addr < r.end {
            Some((r.dev.as_ref(), addr - r.base))
        } else {
            None
        }
    }

    #[inline]
    pub fn read(&self, addr: u64, size: usize) -> u64 {
        if let Some((dev, off)) = self.find(addr) {
            dev.read(off, size)
        } else {
            0
        }
    }

    #[inline]
    pub fn write(&self, addr: u64, size: usize, value: u64) {
        if let Some((dev, off)) = self.find(addr) {
            dev.write(off, size, value);
        }
    }
}
