use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::sync::{Arc, Mutex};

use crate::devices::MmioDevice;
use crate::hv::{self, sys};
use crate::mem::GuestMemory;

/// Where the guest finds the bus: its settings, a window for registers and one for memory.
pub const PCI_CONFIG_BASE: u64 = 0x3f00_0000;
pub const PCI_CONFIG_SIZE: u64 = 0x10_0000; // one bus
pub const PCI_REGISTERS_BASE: u64 = 0x1000_0000;
pub const PCI_REGISTERS_SIZE: u64 = 0x100_0000;
pub const PCI_MEMORY_BASE: u64 = 0x2_0000_0000;
pub const PCI_MEMORY_SIZE: u64 = 0x1_0000_0000;

/// Bus 0, device 1, function 0.
const CONFIG_OFFSET: u64 = 1 << 15;
const REGISTERS_SIZE: u32 = 0x1000;
/// The Mac shares memory with the guest in pieces of this size.
const PAGE: u64 = 0x4000;

const COMMAND: u64 = 0;
const STATUS: u64 = 4;
const GUEST_PAGE_SIZE: u64 = 8;
const BLOCK_SIZE: u64 = 12;
const BLOCK_OFFSET: u64 = 20;
const PING: u64 = 28;
const PING_INFO: u64 = 32;
const HANDLE: u64 = 40;
const MEMORY_START: u64 = 44;
const REGISTERS: usize = 52;

const ALLOCATE_BLOCK: u32 = 1;
const DEALLOCATE_BLOCK: u32 = 2;
const GEN_HANDLE: u32 = 3;
const DESTROY_HANDLE: u32 = 4;
const TELL_PING_INFO: u32 = 5;

/// What an open file is for. Its first message says so.
const HOST_MEMORY: u64 = 5;
const HOST_MEMORY_SHARED_SLOTS: u64 = 6;
const HOST_MEMORY_ALLOCATE: u64 = 1;
const HOST_MEMORY_FREE: u64 = 2;

/// A card on a PCI bus of its own that hands out address space, and memory of the Mac to go there. Android's picture
/// buffers live in it when the image does not use virtio graphics.
pub struct AddressSpace {
    mem: Arc<GuestMemory>,
    state: Mutex<State>,
}

struct State {
    bars: [u32; 3],
    command: u32,
    registers: [u8; REGISTERS],
    /// The pieces given out: start and length, relative to the memory window.
    blocks: BTreeMap<u64, u64>,
    files: HashMap<u32, OpenFile>,
    next_handle: u32,
}

#[derive(Default)]
struct OpenFile {
    message_at: u64,
    kind: Option<u64>,
    memory: HashMap<u64, HostMemory>,
}

/// Memory of the Mac that the guest sees at `guest_address`.
struct HostMemory {
    guest_address: u64,
    host_address: *mut c_void,
    size: usize,
}

// SAFETY: only the owner touches the mapping, and only to undo it.
unsafe impl Send for HostMemory {}

impl HostMemory {
    fn new(guest_address: u64, size: u64) -> Option<Self> {
        let size = size.checked_next_multiple_of(PAGE)? as usize;
        let inside = guest_address >= PCI_MEMORY_BASE
            && guest_address.checked_add(size as u64)? <= PCI_MEMORY_BASE + PCI_MEMORY_SIZE;
        if size == 0 || guest_address % PAGE != 0 || !inside {
            return None;
        }
        // SAFETY: new memory of our own, that stays until it is taken from the guest again.
        unsafe {
            let mut host_address = std::ptr::null_mut();
            if sys::hv_vm_allocate(&mut host_address, size, 0) != sys::HV_SUCCESS {
                return None;
            }
            if let Err(e) = hv::vm_map(host_address, guest_address, size, sys::HV_MEMORY_READ | sys::HV_MEMORY_WRITE) {
                eprintln!("[address-space] cannot share {size} bytes at 0x{guest_address:x}: {e}");
                sys::hv_vm_deallocate(host_address, size);
                return None;
            }
            Some(Self { guest_address, host_address, size })
        }
    }
}

impl Drop for HostMemory {
    fn drop(&mut self) {
        // SAFETY: undoes what `new` did.
        unsafe {
            if hv::vm_unmap(self.guest_address, self.size).is_ok() {
                sys::hv_vm_deallocate(self.host_address, self.size);
            }
        }
    }
}

impl State {
    fn get(&self, at: u64) -> u32 {
        let at = at as usize;
        self.registers.get(at..at + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()))
    }

    fn get64(&self, at: u64) -> u64 {
        self.get(at) as u64 | (self.get(at + 4) as u64) << 32
    }

    fn set(&mut self, at: u64, value: u32) {
        let at = at as usize;
        if let Some(bytes) = self.registers.get_mut(at..at + 4) {
            bytes.copy_from_slice(&value.to_le_bytes());
        }
    }

    fn set64(&mut self, at: u64, value: u64) {
        self.set(at, value as u32);
        self.set(at + 4, (value >> 32) as u32);
    }

    fn memory_start(&self) -> u64 {
        (self.bars[1] as u64 & !0xf) | (self.bars[2] as u64) << 32
    }

    /// The first gap that is large enough.
    fn take_block(&mut self, size: u64) -> Option<(u64, u64)> {
        let size = size.max(1).checked_next_multiple_of(PAGE)?;
        let mut start = 0;
        for (&at, &len) in &self.blocks {
            if at - start >= size {
                break;
            }
            start = at + len;
        }
        if start.checked_add(size)? > PCI_MEMORY_SIZE {
            return None;
        }
        self.blocks.insert(start, size);
        Some((start, size))
    }

    /// Runs a command and says how it went: 0 or a Linux error number.
    fn run(&mut self, command: u32) -> u32 {
        match command {
            ALLOCATE_BLOCK => {
                let Some((start, size)) = self.take_block(self.get64(BLOCK_SIZE)) else { return libc::ENOMEM as u32 };
                self.set64(BLOCK_OFFSET, start);
                self.set64(BLOCK_SIZE, size);
            }
            DEALLOCATE_BLOCK => {
                if self.blocks.remove(&self.get64(BLOCK_OFFSET)).is_none() {
                    return libc::EINVAL as u32;
                }
            }
            GEN_HANDLE => {
                self.next_handle += 1;
                self.files.insert(self.next_handle, OpenFile::default());
                self.set(HANDLE, self.next_handle);
            }
            DESTROY_HANDLE => {
                if let Some(file) = self.files.remove(&self.get(HANDLE)) {
                    if file.kind == Some(HOST_MEMORY_SHARED_SLOTS) {
                        let start = self.memory_start();
                        self.blocks.retain(|at, _| !file.memory.contains_key(&(start + at)));
                    }
                }
            }
            TELL_PING_INFO => {
                let at = self.get64(PING_INFO);
                let Some(file) = self.files.get_mut(&self.get(HANDLE)) else { return libc::EINVAL as u32 };
                file.message_at = at;
            }
            _ => return libc::ENOSYS as u32,
        }
        0
    }

    /// Answers the message that lies ready for `handle`.
    fn ping(&mut self, handle: u32, mem: &GuestMemory) {
        let Some(file) = self.files.get(&handle) else { return };
        let (at, kind) = (file.message_at, file.kind);
        let mut message = [0u8; 24];
        if mem.read_slice(at, &mut message).is_none() {
            return;
        }
        let field = |i: usize| u64::from_le_bytes(message[i * 8..i * 8 + 8].try_into().unwrap());
        let (mut address, size, mut what) = (field(0), field(1), field(2));
        what = match kind {
            None if matches!(what, HOST_MEMORY | HOST_MEMORY_SHARED_SLOTS) => {
                self.files.get_mut(&handle).unwrap().kind = Some(what);
                0
            }
            Some(kind) if what == HOST_MEMORY_ALLOCATE => {
                if kind == HOST_MEMORY_SHARED_SLOTS {
                    address = self.take_block(size).map_or(0, |(start, _)| self.memory_start() + start);
                }
                match HostMemory::new(address, size) {
                    Some(memory) => {
                        self.files.get_mut(&handle).unwrap().memory.insert(address, memory);
                        0
                    }
                    None => u64::MAX,
                }
            }
            Some(kind) if what == HOST_MEMORY_FREE => match self.files.get_mut(&handle).unwrap().memory.remove(&address) {
                Some(_) => {
                    if kind == HOST_MEMORY_SHARED_SLOTS {
                        self.blocks.remove(&(address - self.memory_start()));
                    }
                    0
                }
                None => u64::MAX,
            },
            _ => u64::MAX,
        };
        message[0..8].copy_from_slice(&address.to_le_bytes());
        message[16..24].copy_from_slice(&what.to_le_bytes());
        let _ = mem.write_slice(at, &message);
    }

    fn config(&self, at: u64) -> u32 {
        match at {
            0x00 => 0xf153_607d, // device, vendor
            0x04 => self.command,
            0x08 => 0x0580_0001, // other memory; revision 1
            0x10 => self.bars[0],
            0x14 => self.bars[1],
            0x18 => self.bars[2],
            0x2c => 0xf153_607d,
            _ => 0,
        }
    }

    fn set_config(&mut self, at: u64, value: u32) {
        // A driver learns the size of a window from the bits that stay 0.
        match at {
            0x04 => self.command = value & 0x7,
            0x10 => self.bars[0] = value & !(REGISTERS_SIZE - 1),
            0x14 => self.bars[1] = (value & !(PCI_MEMORY_SIZE - 1) as u32) | 0xc, // 64 bits, may be read ahead
            0x18 => self.bars[2] = value & !((PCI_MEMORY_SIZE - 1) >> 32) as u32,
            _ => {}
        }
    }
}

impl AddressSpace {
    pub fn new(mem: Arc<GuestMemory>) -> Arc<Self> {
        let state = State {
            bars: [0, 0xc, 0],
            command: 0,
            registers: [0; REGISTERS],
            blocks: BTreeMap::new(),
            files: HashMap::new(),
            next_handle: 0,
        };
        Arc::new(Self { mem, state: Mutex::new(state) })
    }
}

/// The settings of all devices on the bus.
pub struct PciConfig(pub Arc<AddressSpace>);

impl MmioDevice for PciConfig {
    fn read(&self, offset: u64, size: usize) -> u64 {
        let word = match offset.checked_sub(CONFIG_OFFSET) {
            Some(at) if at < 0x1000 => self.0.state.lock().unwrap().config(at & !3),
            _ => u32::MAX, // nobody there
        };
        (word >> ((offset & 3) * 8)) as u64 & (u64::MAX >> (64 - size * 8))
    }

    fn write(&self, offset: u64, size: usize, value: u64) {
        let Some(at) = offset.checked_sub(CONFIG_OFFSET).filter(|at| *at < 0x1000) else { return };
        let mut state = self.0.state.lock().unwrap();
        let shift = (at & 3) * 8;
        let mask = (u32::MAX as u64 >> (32 - size.min(4) * 8)) << shift;
        let word = state.config(at & !3) as u64 & !mask | (value << shift) & mask;
        state.set_config(at & !3, word as u32);
    }
}

/// The card's registers, wherever the guest puts them in the window.
impl MmioDevice for AddressSpace {
    fn read(&self, offset: u64, _size: usize) -> u64 {
        let state = self.state.lock().unwrap();
        let at = (PCI_REGISTERS_BASE + offset).wrapping_sub(state.bars[0] as u64);
        state.get(at) as u64
    }

    fn write(&self, offset: u64, _size: usize, value: u64) {
        let mut state = self.state.lock().unwrap();
        let value = value as u32;
        match (PCI_REGISTERS_BASE + offset).wrapping_sub(state.bars[0] as u64) {
            COMMAND => {
                let status = state.run(value);
                state.set(STATUS, status);
            }
            PING => state.ping(value, &self.mem),
            at if at >= GUEST_PAGE_SIZE && at < REGISTERS as u64 => state.set(at, value),
            _ => {}
        }
    }
}

const _: () = assert!(MEMORY_START as usize + 8 == REGISTERS);

#[cfg(test)]
mod tests {
    use super::*;

    fn card() -> (PciConfig, Arc<AddressSpace>, Arc<GuestMemory>) {
        let mem = Arc::new(GuestMemory::allocate(0x4000_0000, 1 << 20).unwrap());
        let card = AddressSpace::new(mem.clone());
        (PciConfig(card.clone()), card, mem)
    }

    #[test]
    fn is_found_on_the_bus_and_takes_addresses() {
        let (pci, card, _) = card();
        assert_eq!(pci.read(0, 4), 0xffff_ffff);
        assert_eq!((pci.read(CONFIG_OFFSET, 2), pci.read(CONFIG_OFFSET + 2, 2)), (0x607d, 0xf153));
        assert_eq!(pci.read(CONFIG_OFFSET + 8, 1), 1);
        for bar in [0x10, 0x14, 0x18] {
            pci.write(CONFIG_OFFSET + bar, 4, 0xffff_ffff);
        }
        assert_eq!(pci.read(CONFIG_OFFSET + 0x10, 4), 0xffff_f000);
        assert_eq!((pci.read(CONFIG_OFFSET + 0x14, 4), pci.read(CONFIG_OFFSET + 0x18, 4)), (0xc, 0xffff_ffff));
        pci.write(CONFIG_OFFSET + 0x10, 4, PCI_REGISTERS_BASE + 0x5000);
        card.write(0x5000 + PING_INFO, 4, 77);
        assert_eq!(card.read(0x5000 + PING_INFO, 4), 77);
    }

    #[test]
    fn hands_out_blocks_and_reuses_them() {
        let (_, card, _) = card();
        let mut state = card.state.lock().unwrap();
        let mut take = |size: u64| {
            state.set64(BLOCK_SIZE, size);
            assert_eq!(state.run(ALLOCATE_BLOCK), 0);
            (state.get64(BLOCK_OFFSET), state.get64(BLOCK_SIZE))
        };
        assert_eq!([take(1), take(PAGE + 1), take(PAGE)], [(0, PAGE), (PAGE, 2 * PAGE), (3 * PAGE, PAGE)]);
        state.set64(BLOCK_OFFSET, PAGE);
        assert_eq!((state.run(DEALLOCATE_BLOCK), state.run(DEALLOCATE_BLOCK)), (0, libc::EINVAL as u32));
        assert_eq!(state.take_block(3 * PAGE), Some((4 * PAGE, 3 * PAGE)));
        assert_eq!(state.take_block(2 * PAGE), Some((PAGE, 2 * PAGE)));
        assert_eq!(state.take_block(PCI_MEMORY_SIZE), None);
    }

    #[test]
    fn learns_what_a_file_is_for() {
        let (_, card, mem) = card();
        let mut state = card.state.lock().unwrap();
        state.run(GEN_HANDLE);
        state.set64(PING_INFO, 0x4000_1000);
        assert_eq!(state.run(TELL_PING_INFO), 0);
        let handle = state.get(HANDLE);
        let mut send = |what: u64| {
            mem.write_slice(0x4000_1010, &what.to_le_bytes()).unwrap();
            state.ping(handle, &mem);
            let mut result = [0u8; 8];
            mem.read_slice(0x4000_1010, &mut result).unwrap();
            u64::from_le_bytes(result)
        };
        assert_eq!([send(99), send(HOST_MEMORY), send(HOST_MEMORY_FREE)], [u64::MAX, 0, u64::MAX]);
        assert_eq!(state.run(DESTROY_HANDLE), 0);
        assert!(state.files.is_empty());
    }
}
