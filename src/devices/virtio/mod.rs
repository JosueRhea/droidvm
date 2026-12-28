pub mod blk;
pub mod console;
pub mod gpu;
pub mod input;
pub mod rng;
pub mod vsock;

use std::sync::atomic::{fence, Ordering};
use std::sync::{Arc, Mutex};

use crate::devices::MmioDevice;
use crate::hv;
use crate::mem::GuestMemory;

const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976; // "virt"
const VIRTIO_MMIO_VERSION: u32 = 2; // Modern VirtIO 1.0+
const VIRTIO_MMIO_VENDOR: u32 = 0x4456_4d31; // "DVM1"

pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;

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

pub trait VirtioBackend: Send + Sync {
    fn device_id(&self) -> u32;
    fn features(&self) -> u64;
    fn queue_max_sizes(&self) -> &[u16];
    fn read_config(&self, offset: u64, size: usize) -> u64;
    fn write_config(&self, _offset: u64, _size: usize, _val: u64) {}
    /// Process available buffers on `queue_idx`. Returns true if any used buffers were pushed.
    fn process_queue(&self, queue_idx: usize, queue: &mut VirtQueue, mem: &GuestMemory) -> bool;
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
}

pub struct VirtioMmioDevice<B: VirtioBackend> {
    backend: B,
    mem: Arc<GuestMemory>,
    spi_intid: u32,
    state: Mutex<TransportState>,
}

impl<B: VirtioBackend> VirtioMmioDevice<B> {
    pub fn new(backend: B, mem: Arc<GuestMemory>, spi_intid: u32) -> Self {
        let queues = backend
            .queue_max_sizes()
            .iter()
            .map(|&s| VirtQueue::new(s))
            .collect();
        Self {
            backend,
            mem,
            spi_intid,
            state: Mutex::new(TransportState {
                dev_feat_sel: 0,
                drv_feat_sel: 0,
                drv_features: 0,
                queue_sel: 0,
                queues,
                interrupt_status: 0,
                status: 0,
                irq_asserted: false,
            }),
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
            0x004 => VIRTIO_MMIO_VERSION,
            0x008 => self.backend.device_id(),
            0x00c => VIRTIO_MMIO_VENDOR,
            0x010 => {
                let feats = self.backend.features() | VIRTIO_F_VERSION_1;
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
            0x044 => {
                if let Some(q) = st.queues.get_mut(qsel) {
                    q.ready = v != 0;
                }
            }
            0x050 => {
                let qidx = v as usize;
                let notified = if let Some(q) = st.queues.get_mut(qidx) {
                    self.backend.process_queue(qidx, q, &self.mem)
                } else {
                    false
                };
                if notified {
                    st.interrupt_status |= 1;
                    self.update_irq(&mut st);
                }
            }
            0x064 => {
                st.interrupt_status &= !v;
                self.update_irq(&mut st);
            }
            0x070 => {
                st.status = v;
                if v == 0 {
                    st.interrupt_status = 0;
                    for q in &mut st.queues {
                        q.reset();
                    }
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
