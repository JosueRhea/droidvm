use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use super::Irq;
use crate::devices::virtio::input::{EventSink, InputEvent, BTN_TOUCH, KEY_BITS, TOUCH_AXES};
use crate::devices::MmioDevice;

const EV_SYN: u32 = 0;
const EV_KEY: u32 = 1;
const EV_ABS: u32 = 3;

const PAGE_NAME: u32 = 0;
const PAGE_EVENT_BITS: u32 = 0x10000;
const PAGE_AXES: u32 = 0x20000 | EV_ABS;

/// Touchscreen and keyboard in one device, for kernels without virtio input. Android knows it by name: the image has a
/// key map and touch settings for `qwerty2`.
pub struct GoldfishEvents {
    irq: Irq,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    page: Vec<u8>,
    /// Type, code and value of each event, read one after another.
    queue: VecDeque<u32>,
}

impl GoldfishEvents {
    pub fn new(intid: u32) -> Arc<Self> {
        Arc::new(Self { irq: Irq::new(intid), state: Mutex::default() })
    }

    fn page(page: u32) -> Vec<u8> {
        let mut bits = Vec::new();
        let mut set = |bit: usize| {
            bits.resize(bits.len().max(bit / 8 + 1), 0);
            bits[bit / 8] |= 1u8 << (bit % 8);
        };
        match page {
            PAGE_NAME => return b"qwerty2".to_vec(),
            // The first of these lists the types themselves.
            PAGE_EVENT_BITS => [EV_SYN, EV_KEY, EV_ABS].iter().for_each(|&t| set(t as usize)),
            _ if page == PAGE_EVENT_BITS | EV_KEY => KEY_BITS.for_each(&mut set),
            _ if page == PAGE_EVENT_BITS | EV_ABS => TOUCH_AXES.iter().for_each(|(axis, _)| set(*axis as usize)),
            PAGE_AXES => {
                let last = TOUCH_AXES.iter().map(|(axis, _)| *axis).max().unwrap_or(0) as usize;
                let mut table = vec![0u8; (last + 1) * 16]; // lowest, highest, fuzz, flat
                for (axis, highest) in TOUCH_AXES {
                    let at = axis as usize * 16 + 4;
                    table[at..at + 4].copy_from_slice(&highest.to_le_bytes());
                }
                return table;
            }
            _ => {}
        }
        bits
    }
}

impl EventSink for GoldfishEvents {
    fn push(&self, events: &[InputEvent]) {
        let mut st = self.state.lock().unwrap();
        if st.queue.len() > 3 * 512 {
            return; // nobody listens
        }
        // The kernel's driver ends a report after every key, which would put a finger down before saying where. The
        // tracking id already says that a finger is down.
        for e in events.iter().filter(|e| e.code != BTN_TOUCH) {
            st.queue.extend([e.ev_type as u32, e.code as u32, e.value]);
        }
        self.irq.set(true);
    }
}

impl MmioDevice for GoldfishEvents {
    fn read(&self, offset: u64, size: usize) -> u64 {
        let mut st = self.state.lock().unwrap();
        match offset {
            0x00 => {
                let next = st.queue.pop_front().unwrap_or(0);
                if st.queue.is_empty() {
                    self.irq.set(false);
                }
                next as u64
            }
            0x04 => st.page.len() as u64,
            _ => {
                let at = offset as usize - 8;
                let mut bytes = [0u8; 8];
                for (i, b) in bytes.iter_mut().enumerate().take(size) {
                    *b = st.page.get(at + i).copied().unwrap_or(0);
                }
                u64::from_le_bytes(bytes)
            }
        }
    }

    fn write(&self, offset: u64, _size: usize, value: u64) {
        if offset == 0 {
            self.state.lock().unwrap().page = Self::page(value as u32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_itself_and_delivers_events_in_order() {
        let dev = GoldfishEvents::new(41);
        dev.write(0, 4, PAGE_NAME as u64);
        let name: Vec<u8> = (0..dev.read(4, 4)).map(|i| dev.read(8 + i, 1) as u8).collect();
        assert_eq!(name, b"qwerty2");
        dev.write(0, 4, PAGE_EVENT_BITS as u64);
        assert_eq!((dev.read(4, 4), dev.read(8, 1)), (1, 0b1011));
        dev.write(0, 4, PAGE_AXES as u64);
        assert_eq!(dev.read(8 + 0x35 * 16 + 4, 4), 32767);
        dev.push(&[InputEvent { ev_type: 1, code: BTN_TOUCH, value: 1 }, InputEvent { ev_type: 1, code: 30, value: 1 }, InputEvent { ev_type: 0, code: 0, value: 0 }]);
        let got: Vec<u64> = (0..7).map(|_| dev.read(0, 4)).collect();
        assert_eq!(got, [1, 30, 1, 0, 0, 0, 0]);
    }
}
