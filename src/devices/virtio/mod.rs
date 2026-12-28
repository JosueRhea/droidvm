pub mod blk;
pub mod console;
pub mod gpu;
pub mod input;
pub mod net;
pub mod rng;
pub mod serial;
pub mod sound;
pub mod vsock;
pub mod wifi;

use std::collections::VecDeque;
use std::sync::atomic::{fence, Ordering};
use std::sync::{Arc, Mutex};

use crate::devices::MmioDevice;
use crate::hv;
use crate::mem::GuestMemory;

const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976; // "virt"
const VIRTIO_MMIO_VERSION: u32 = 2; // Modern VirtIO 1.0+
const VIRTIO_MMIO_VENDOR: u32 = 0x4456_4d31; // "DVM1"

pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;

const STATUS_FEATURES_OK: u32 = 8;
const STATUS_DRIVER_OK: u32 = 4;

const VRING_DESC_F_NEXT: u16 = 1;
const VRING_DESC_F_WRITE: u16 = 2;

#[derive(Debug, Clone, Copy)]
pub struct Desc {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

impl Desc {
    pub fn is_write_only(&self) -> bool {
        (self.flags & VRING_DESC_F_WRITE) != 0
    }
    pub fn has_next(&self) -> bool {
        (self.flags & VRING_DESC_F_NEXT) != 0
    }
}

pub struct VirtQueue {
    pub max_size: u16,
    pub size: u16,
    pub ready: bool,
    pub desc_addr: u64,
    pub avail_addr: u64,
    pub used_addr: u64,
    pub next_avail: u16,
    pub next_used: u16,
}

impl VirtQueue {
    pub fn new(max_size: u16) -> Self {
        Self {
            max_size,
            size: max_size,
            ready: false,
            desc_addr: 0,
            avail_addr: 0,
            used_addr: 0,
            next_avail: 0,
            next_used: 0,
        }
    }

    pub fn reset(&mut self) {
        self.size = self.max_size;
        self.ready = false;
        self.desc_addr = 0;
        self.avail_addr = 0;
        self.used_addr = 0;
        self.next_avail = 0;
        self.next_used = 0;
    }

    /// Lays the queue out the way drivers did before virtio 1.0: one block of pages, starting at `start`.
    fn place_legacy(&mut self, start: u64, align: u64) {
        let size = self.size as u64;
        self.desc_addr = start;
        self.avail_addr = start + 16 * size;
        self.used_addr = (self.avail_addr + 6 + 2 * size).next_multiple_of(align.max(4));
        self.next_avail = 0;
        self.next_used = 0;
        self.ready = start != 0;
    }

    pub fn pop_avail(&mut self, mem: &GuestMemory) -> Option<u16> {
        if !self.ready || self.size == 0 {
            return None;
        }
        fence(Ordering::Acquire);
        let avail_idx = mem.read_u16_le(self.avail_addr + 2)?;
        if self.next_avail == avail_idx {
            return None;
        }
        let ring_slot = (self.next_avail % self.size) as u64;
        let head = mem.read_u16_le(self.avail_addr + 4 + ring_slot * 2)?;
        self.next_avail = self.next_avail.wrapping_add(1);
        Some(head)
    }

    pub fn read_chain(&self, mem: &GuestMemory, head: u16) -> Option<Vec<Desc>> {
        let mut chain = Vec::with_capacity(4);
        let mut idx = head;
        let mut steps = 0usize;
        loop {
            if idx >= self.size || steps > self.size as usize {
                return None;
            }
            let base = self.desc_addr + (idx as u64) * 16;
            let addr = mem.read_u64_le(base)?;
            let len = mem.read_u32_le(base + 8)?;
            let flags = mem.read_u16_le(base + 12)?;
            let next = mem.read_u16_le(base + 14)?;
            let d = Desc {
                addr,
                len,
                flags,
                next,
            };
            chain.push(d);
            if !d.has_next() {
                break;
            }
            idx = d.next;
            steps += 1;
        }
        Some(chain)
    }

    pub fn push_used(&mut self, mem: &GuestMemory, head: u16, written: u32) -> Option<()> {
        let slot = (self.next_used % self.size) as u64;
        let elem = self.used_addr + 4 + slot * 8;
        mem.write_u32_le(elem, head as u32)?;
        mem.write_u32_le(elem + 4, written)?;
        fence(Ordering::Release);
        self.next_used = self.next_used.wrapping_add(1);
        mem.write_u16_le(self.used_addr + 2, self.next_used)?;
        fence(Ordering::SeqCst);
        Some(())
    }
}

/// Writes bytes one after another into the device-writable parts of a descriptor chain.
pub struct ChainWriter<'a> {
    mem: &'a GuestMemory,
    /// Free pieces: guest address and length.
    free: VecDeque<(u64, usize)>,
    pub written: usize,
}

impl<'a> ChainWriter<'a> {
    pub fn new(mem: &'a GuestMemory, chain: &[Desc]) -> Self {
        let free = chain.iter().filter(|d| d.is_write_only()).map(|d| (d.addr, d.len as usize)).collect();
        Self { mem, free, written: 0 }
    }

    /// Leaves everything but the last `n` bytes as they are.
    pub fn skip_to_last(&mut self, n: usize) {
        let mut skip = self.capacity().saturating_sub(n);
        while let Some((addr, len)) = self.free.front_mut().filter(|_| skip > 0) {
            let cut = skip.min(*len);
            (*addr, *len, skip) = (*addr + cut as u64, *len - cut, skip - cut);
            if *len == 0 {
                self.free.pop_front();
            }
        }
    }

    /// Bytes that still fit.
    pub fn capacity(&self) -> usize {
        self.free.iter().map(|(_, len)| len).sum()
    }

    pub fn write(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let Some((addr, len)) = self.free.front_mut() else {
                return;
            };
            let n = data.len().min(*len);
            let _ = self.mem.write_slice(*addr, &data[..n]);
            *addr += n as u64;
            *len -= n;
            if *len == 0 {
                self.free.pop_front();
            }
            data = &data[n..];
            self.written += n;
        }
    }
}

pub trait VirtioBackend: Send + Sync {
    fn device_id(&self) -> u32;
    fn features(&self) -> u64;
    /// Tells the device which of its features the guest uses.
    fn accept_features(&self, _features: u64) {}
    fn queue_max_sizes(&self) -> &[u16];
    fn read_config(&self, offset: u64, size: usize) -> u64;
    fn write_config(&self, _offset: u64, _size: usize, _val: u64) {}
    /// Process available buffers on `queue_idx`. Returns true if any used buffers were pushed.
    fn process_queue(&self, queue_idx: usize, queue: &mut VirtQueue, mem: &GuestMemory) -> bool;
    /// The guest starts the device over.
    fn reset(&self) {}
    /// Another queue to process after `queue_idx`, for devices whose input on one queue produces
    /// output on another.
    fn follow_up_queue(&self, _queue_idx: usize) -> Option<usize> {
        None
    }
}

struct TransportState {
    dev_feat_sel: u32,
    drv_feat_sel: u32,
    drv_features: u64,
    queue_sel: usize,
    queues: Vec<VirtQueue>,
    interrupt_status: u32,
    status: u32,
    irq_asserted: bool,
    /// Units of the legacy layout.
    page_size: u64,
    queue_align: u64,
}

pub struct VirtioMmioDevice<B: VirtioBackend> {
    backend: B,
    mem: Arc<GuestMemory>,
    spi_intid: u32,
    /// Speak the protocol of before virtio 1.0, which is all that Linux 3.18 knows.
    legacy: bool,
    state: Mutex<TransportState>,
}

impl<B: VirtioBackend> VirtioMmioDevice<B> {
    pub fn new(backend: B, mem: Arc<GuestMemory>, spi_intid: u32, legacy: bool) -> Self {
        let queues = backend
            .queue_max_sizes()
            .iter()
            .map(|&s| VirtQueue::new(s))
            .collect();
        Self {
            backend,
            mem,
            spi_intid,
            legacy,
            state: Mutex::new(TransportState {
                dev_feat_sel: 0,
                drv_feat_sel: 0,
                drv_features: 0,
                queue_sel: 0,
                queues,
                interrupt_status: 0,
                status: 0,
                irq_asserted: false,
                page_size: 4096,
                queue_align: 4096,
            }),
        }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Processes a queue because the device, not the guest, has something for it.
    pub fn kick(&self, queue: usize) {
        self.run_queues(&mut self.state.lock().unwrap(), queue);
    }

    fn run_queues(&self, st: &mut TransportState, first: usize) {
        let mut used = false;
        let mut next = Some(first);
        while let Some(i) = next {
            if let Some(q) = st.queues.get_mut(i) {
                used |= self.backend.process_queue(i, q, &self.mem);
            }
            next = self.backend.follow_up_queue(i);
        }
        if used {
            st.interrupt_status |= 1;
            self.update_irq(st);
        }
    }

    fn update_irq(&self, st: &mut TransportState) {
        let level = st.interrupt_status != 0;
        if level != st.irq_asserted {
            st.irq_asserted = level;
            let _ = hv::gic_set_spi(self.spi_intid, level);
        }
    }
}

impl<B: VirtioBackend + 'static> MmioDevice for VirtioMmioDevice<B> {
    fn read(&self, offset: u64, size: usize) -> u64 {
        if offset >= 0x100 {
            return self.backend.read_config(offset - 0x100, size);
        }
        let st = self.state.lock().unwrap();
        let val: u32 = match offset {
            0x000 => VIRTIO_MMIO_MAGIC,
            0x004 => if self.legacy { 1 } else { VIRTIO_MMIO_VERSION },
            0x008 => self.backend.device_id(),
            0x00c => VIRTIO_MMIO_VENDOR,
            0x010 => {
                let feats = self.backend.features() | if self.legacy { 0 } else { VIRTIO_F_VERSION_1 };
                match st.dev_feat_sel {
                    0 => feats as u32,
                    1 => (feats >> 32) as u32,
                    _ => 0,
                }
            }
            0x034 => st
                .queues
                .get(st.queue_sel)
                .map(|q| q.max_size as u32)
                .unwrap_or(0),
            0x040 => st.queues.get(st.queue_sel).map_or(0, |q| (q.desc_addr / st.page_size) as u32),
            0x044 => st
                .queues
                .get(st.queue_sel)
                .map(|q| if q.ready { 1 } else { 0 })
                .unwrap_or(0),
            0x060 => st.interrupt_status,
            0x070 => st.status,
            0x0b0 | 0x0b4 | 0x0b8 | 0x0bc => u32::MAX, // SHMLen/SHMBase: ~0 means no SHM region (VirtIO 1.2 §4.2.2)
            0x0fc => 0, // ConfigGeneration
            _ => 0,
        };
        val as u64
    }

    fn write(&self, offset: u64, size: usize, value: u64) {
        if offset >= 0x100 {
            self.backend.write_config(offset - 0x100, size, value);
            return;
        }
        let v = value as u32;
        let mut st = self.state.lock().unwrap();
        let qsel = st.queue_sel;
        match offset {
            0x014 => st.dev_feat_sel = v,
            0x020 => {
                if st.drv_feat_sel == 0 {
                    st.drv_features = (st.drv_features & !0xffff_ffff) | (v as u64);
                } else if st.drv_feat_sel == 1 {
                    st.drv_features = (st.drv_features & 0xffff_ffff) | ((v as u64) << 32);
                }
            }
            0x024 => st.drv_feat_sel = v,
            0x030 => st.queue_sel = v as usize,
            0x038 => {
                if let Some(q) = st.queues.get_mut(qsel) {
                    q.size = (v as u16).min(q.max_size);
                }
            }
            0x028 if self.legacy && v != 0 => st.page_size = v as u64,
            0x03c if self.legacy => st.queue_align = v as u64,
            0x040 if self.legacy => {
                let (start, align) = (v as u64 * st.page_size, st.queue_align);
                if let Some(q) = st.queues.get_mut(qsel) {
                    q.place_legacy(start, align);
                }
            }
            0x044 => {
                if let Some(q) = st.queues.get_mut(qsel) {
                    q.ready = v != 0;
                }
            }
            0x050 => {
                self.run_queues(&mut st, v as usize);
            }
            0x064 => {
                st.interrupt_status &= !v;
                self.update_irq(&mut st);
            }
            0x070 => {
                st.status = v;
                // Older drivers have no way to say that they are done choosing features, only that all is set.
                if v & if self.legacy { STATUS_DRIVER_OK } else { STATUS_FEATURES_OK } != 0 {
                    self.backend.accept_features(st.drv_features);
                }
                if v == 0 {
                    st.interrupt_status = 0;
                    for q in &mut st.queues {
                        q.reset();
                    }
                    self.backend.reset();
                    self.update_irq(&mut st);
                }
            }
            0x080 => {
                if let Some(q) = st.queues.get_mut(qsel) {
                    q.desc_addr = (q.desc_addr & !0xffff_ffff) | (v as u64);
                }
            }
            0x084 => {
                if let Some(q) = st.queues.get_mut(qsel) {
                    q.desc_addr = (q.desc_addr & 0xffff_ffff) | ((v as u64) << 32);
                }
            }
            0x090 => {
                if let Some(q) = st.queues.get_mut(qsel) {
                    q.avail_addr = (q.avail_addr & !0xffff_ffff) | (v as u64);
                }
            }
            0x094 => {
                if let Some(q) = st.queues.get_mut(qsel) {
                    q.avail_addr = (q.avail_addr & 0xffff_ffff) | ((v as u64) << 32);
                }
            }
            0x0a0 => {
                if let Some(q) = st.queues.get_mut(qsel) {
                    q.used_addr = (q.used_addr & !0xffff_ffff) | (v as u64);
                }
            }
            0x0a4 => {
                if let Some(q) = st.queues.get_mut(qsel) {
                    q.used_addr = (q.used_addr & 0xffff_ffff) | ((v as u64) << 32);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_queues_are_one_block_of_pages() {
        let mut q = VirtQueue::new(128);
        q.place_legacy(0x4000_0000, 4096);
        assert_eq!((q.avail_addr, q.used_addr), (0x4000_0800, 0x4000_1000));
        assert!(q.ready);
        q.place_legacy(0, 4096);
        assert!(!q.ready);
    }
}
