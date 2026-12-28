use std::collections::VecDeque;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

use crate::devices::virtio::{VirtQueue, VIRTIO_F_VERSION_1};
use crate::devices::MmioDevice;
use crate::hv;
use crate::mem::GuestMemory;

pub const VIRTIO_ID_INPUT: u32 = 18;

const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976;
const VIRTIO_MMIO_VERSION: u32 = 2;
const VIRTIO_MMIO_VENDOR: u32 = 0x4456_4d31;

// virtio_input_config_select values
const VIRTIO_INPUT_CFG_UNSET: u8 = 0x00;
const VIRTIO_INPUT_CFG_ID_NAME: u8 = 0x01;
const VIRTIO_INPUT_CFG_ID_SERIAL: u8 = 0x02;
const VIRTIO_INPUT_CFG_ID_DEVIDS: u8 = 0x03;
const VIRTIO_INPUT_CFG_PROP_BITS: u8 = 0x10;
const VIRTIO_INPUT_CFG_EV_BITS: u8 = 0x11;
const VIRTIO_INPUT_CFG_ABS_INFO: u8 = 0x12;

// Linux evdev event types & codes
const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;

const SYN_REPORT: u16 = 0;

const BTN_TOUCH: u16 = 330;

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;

const INPUT_PROP_DIRECT: u8 = 0x01;

pub const TOUCH_MAX_COORD: i32 = 32767;

#[derive(Clone, Copy)]
pub struct InputEvent {
    pub ev_type: u16,
    pub code: u16,
    pub value: u32,
}

impl InputEvent {
    fn to_bytes(self) -> [u8; 8] {
        let mut b = [0u8; 8];
        b[0..2].copy_from_slice(&self.ev_type.to_le_bytes());
        b[2..4].copy_from_slice(&self.code.to_le_bytes());
        b[4..8].copy_from_slice(&self.value.to_le_bytes());
        b
    }
}

#[derive(Clone, Copy)]
enum InputKind {
    Touchscreen,
    Keyboard,
}

struct InputInner {
    dev_feat_sel: u32,
    drv_feat_sel: u32,
    drv_features: u64,
    queue_sel: usize,
    queues: [VirtQueue; 2], // 0 = eventq, 1 = statusq
    interrupt_status: u32,
    status: u32,
    irq_asserted: bool,

    // Config space selector registers
    cfg_select: u8,
    cfg_subsel: u8,

    // Pending events waiting for guest RX descriptors in eventq
    pending: VecDeque<InputEvent>,
}

struct VirtioInputCore {
    kind: InputKind,
    name: &'static str,
    serial: &'static str,
    product_id: u16,
    mem: Arc<GuestMemory>,
    spi_intid: u32,
    inner: Mutex<InputInner>,
}

impl VirtioInputCore {
    fn new(
        kind: InputKind,
        name: &'static str,
        serial: &'static str,
        product_id: u16,
        mem: Arc<GuestMemory>,
        spi_intid: u32,
    ) -> Arc<Self> {
        Arc::new(Self {
            kind,
            name,
            serial,
            product_id,
            mem,
            spi_intid,
            inner: Mutex::new(InputInner {
                dev_feat_sel: 0,
                drv_feat_sel: 0,
                drv_features: 0,
                queue_sel: 0,
                queues: [VirtQueue::new(64), VirtQueue::new(16)],
                interrupt_status: 0,
                status: 0,
                irq_asserted: false,
                cfg_select: VIRTIO_INPUT_CFG_UNSET,
                cfg_subsel: 0,
                pending: VecDeque::with_capacity(128),
            }),
        })
    }

    fn update_irq_locked(&self, st: &mut InputInner) {
        let level = st.interrupt_status != 0;
        if level != st.irq_asserted {
            st.irq_asserted = level;
            let _ = hv::gic_set_spi(self.spi_intid, level);
        }
    }

    fn push_events(&self, events: &[InputEvent]) {
        let mut st = self.inner.lock().unwrap();
        for &ev in events {
            if st.pending.len() >= 512 {
                st.pending.pop_front();
            }
            st.pending.push_back(ev);
        }
        self.flush_eventq_locked(&mut st);
    }

    fn flush_eventq_locked(&self, st: &mut InputInner) {
        if !st.queues[0].ready {
            return;
        }
        let mut pushed = false;
        while let Some(ev) = st.pending.front().copied() {
            let Some(head) = st.queues[0].pop_avail(&self.mem) else {
                break;
            };
            let Some(chain) = st.queues[0].read_chain(&self.mem, head) else {
                break;
            };
            st.pending.pop_front();
            let bytes = ev.to_bytes();
            let mut written = 0u32;
            for d in &chain {
                if d.is_write_only() && d.len >= 8 {
                    let _ = self.mem.write_slice(d.addr, &bytes);
                    written = 8;
                    break;
                }
            }
            let _ = st.queues[0].push_used(&self.mem, head, written);
            pushed = true;
        }
        if pushed {
            st.interrupt_status |= 1;
            self.update_irq_locked(st);
        }
    }

    fn build_config_payload(&self, select: u8, subsel: u8) -> (u8, [u8; 128]) {
        let mut data = [0u8; 128];
        let set_bit = |buf: &mut [u8; 128], bit: usize| {
            if bit / 8 < buf.len() {
                buf[bit / 8] |= 1 << (bit % 8);
            }
        };

        match select {
            VIRTIO_INPUT_CFG_ID_NAME => {
                let b = self.name.as_bytes();
                let n = b.len().min(128);
                data[..n].copy_from_slice(&b[..n]);
                (n as u8, data)
            }
            VIRTIO_INPUT_CFG_ID_SERIAL => {
                let b = self.serial.as_bytes();
                let n = b.len().min(128);
                data[..n].copy_from_slice(&b[..n]);
                (n as u8, data)
            }
            VIRTIO_INPUT_CFG_ID_DEVIDS => {
                // struct virtio_input_devids { u16 bustype, vendor, product, version }
                data[0..2].copy_from_slice(&0x0006u16.to_le_bytes()); // BUS_VIRTUAL
                data[2..4].copy_from_slice(&0x1af4u16.to_le_bytes());
                data[4..6].copy_from_slice(&self.product_id.to_le_bytes());
                data[6..8].copy_from_slice(&0x0001u16.to_le_bytes());
                (8, data)
            }
            VIRTIO_INPUT_CFG_PROP_BITS => match self.kind {
                InputKind::Touchscreen => {
                    set_bit(&mut data, INPUT_PROP_DIRECT as usize);
                    (1, data)
                }
                InputKind::Keyboard => (0, data),
            },
            VIRTIO_INPUT_CFG_EV_BITS => match (self.kind, subsel as u16) {
                (InputKind::Touchscreen, EV_SYN) => {
                    set_bit(&mut data, SYN_REPORT as usize);
                    (1, data)
                }
                (InputKind::Touchscreen, EV_KEY) => {
                    set_bit(&mut data, BTN_TOUCH as usize);
                    (((BTN_TOUCH as usize) / 8 + 1) as u8, data)
                }
                (InputKind::Touchscreen, EV_ABS) => {
                    for code in [
                        ABS_X,
                        ABS_Y,
                        ABS_MT_SLOT,
                        ABS_MT_POSITION_X,
                        ABS_MT_POSITION_Y,
                        ABS_MT_TRACKING_ID,
                    ] {
                        set_bit(&mut data, code as usize);
                    }
                    (((ABS_MT_TRACKING_ID as usize) / 8 + 1) as u8, data)
                }
                (InputKind::Keyboard, EV_SYN) => {
                    set_bit(&mut data, SYN_REPORT as usize);
                    (1, data)
                }
                (InputKind::Keyboard, EV_KEY) => {
                    // Advertise standard Linux keys 1..255 + Android KEY_APPSELECT (580)
                    for code in 1usize..=255 {
                        set_bit(&mut data, code);
                    }
                    set_bit(&mut data, 580); // KEY_APPSELECT
                    (74, data) // covers up to bit 591
                }
                _ => (0, data),
            },
            VIRTIO_INPUT_CFG_ABS_INFO => {
                if let InputKind::Touchscreen = self.kind {
                    let (min, max): (i32, i32) = match subsel as u16 {
                        ABS_X | ABS_Y | ABS_MT_POSITION_X | ABS_MT_POSITION_Y => {
                            (0, TOUCH_MAX_COORD)
                        }
                        ABS_MT_SLOT => (0, 9),
                        ABS_MT_TRACKING_ID => (0, 65535),
                        _ => return (0, data),
                    };
                    // struct virtio_input_absinfo { u32 min, max, fuzz, flat, res }
                    data[0..4].copy_from_slice(&(min as u32).to_le_bytes());
                    data[4..8].copy_from_slice(&(max as u32).to_le_bytes());
                    (20, data)
                } else {
                    (0, data)
                }
            }
            _ => (0, data),
        }
    }
}

pub struct VirtioTouchscreen {
    core: Arc<VirtioInputCore>,
    next_tracking_id: AtomicI32,
    active_touch: Mutex<bool>,
}

impl VirtioTouchscreen {
    pub fn new(mem: Arc<GuestMemory>, spi_intid: u32) -> Arc<Self> {
        Arc::new(Self {
            core: VirtioInputCore::new(
                InputKind::Touchscreen,
                "DroidVM Touchscreen",
                "droidvm-touch-0",
                0x0010,
                mem,
                spi_intid,
            ),
            next_tracking_id: AtomicI32::new(1),
            active_touch: Mutex::new(false),
        })
    }

    pub fn mmio(self: &Arc<Self>) -> Arc<dyn MmioDevice> {
        Arc::new(VirtioInputMmio {
            core: self.core.clone(),
        })
    }

    /// Deliver a single-finger touch down / move / up event in `[0..32767]` coordinates.
    pub fn send_touch(&self, down: bool, x: i32, y: i32) {
        let x = x.clamp(0, TOUCH_MAX_COORD) as u32;
        let y = y.clamp(0, TOUCH_MAX_COORD) as u32;
        let mut active = self.active_touch.lock().unwrap();
        let mut evs = Vec::with_capacity(8);

        if down {
            evs.push(InputEvent {
                ev_type: EV_ABS,
                code: ABS_MT_SLOT,
                value: 0,
            });
            if !*active {
                let tid = self.next_tracking_id.fetch_add(1, Ordering::Relaxed) & 0xffff;
                evs.push(InputEvent {
                    ev_type: EV_ABS,
                    code: ABS_MT_TRACKING_ID,
                    value: tid as u32,
                });
                evs.push(InputEvent {
                    ev_type: EV_KEY,
                    code: BTN_TOUCH,
                    value: 1,
                });
                *active = true;
            }
            evs.push(InputEvent {
                ev_type: EV_ABS,
                code: ABS_MT_POSITION_X,
                value: x,
            });
            evs.push(InputEvent {
                ev_type: EV_ABS,
                code: ABS_MT_POSITION_Y,
                value: y,
            });
            evs.push(InputEvent {
                ev_type: EV_ABS,
                code: ABS_X,
                value: x,
            });
            evs.push(InputEvent {
                ev_type: EV_ABS,
                code: ABS_Y,
                value: y,
            });
            evs.push(InputEvent {
                ev_type: EV_SYN,
                code: SYN_REPORT,
                value: 0,
            });
        } else if *active {
            *active = false;
            evs.push(InputEvent {
                ev_type: EV_ABS,
                code: ABS_MT_SLOT,
                value: 0,
            });
            evs.push(InputEvent {
                ev_type: EV_ABS,
                code: ABS_MT_TRACKING_ID,
                value: u32::MAX, // -1 releases finger slot
            });
            evs.push(InputEvent {
                ev_type: EV_KEY,
                code: BTN_TOUCH,
                value: 0,
            });
            evs.push(InputEvent {
                ev_type: EV_SYN,
                code: SYN_REPORT,
                value: 0,
            });
        }

        if !evs.is_empty() {
            self.core.push_events(&evs);
        }
    }
}

pub struct VirtioKeyboard {
    core: Arc<VirtioInputCore>,
}

impl VirtioKeyboard {
    pub fn new(mem: Arc<GuestMemory>, spi_intid: u32) -> Arc<Self> {
        Arc::new(Self {
            core: VirtioInputCore::new(
                InputKind::Keyboard,
                "DroidVM Keyboard",
                "droidvm-kbd-0",
                0x0011,
                mem,
                spi_intid,
            ),
        })
    }

    pub fn mmio(self: &Arc<Self>) -> Arc<dyn MmioDevice> {
        Arc::new(VirtioInputMmio {
            core: self.core.clone(),
        })
    }

    pub fn send_key(&self, linux_keycode: u16, pressed: bool) {
        self.core.push_events(&[
            InputEvent {
                ev_type: EV_KEY,
                code: linux_keycode,
                value: if pressed { 1 } else { 0 },
            },
            InputEvent {
                ev_type: EV_SYN,
                code: SYN_REPORT,
                value: 0,
            },
        ]);
    }
}

struct VirtioInputMmio {
    core: Arc<VirtioInputCore>,
}

impl MmioDevice for VirtioInputMmio {
    fn read(&self, offset: u64, size: usize) -> u64 {
        let st = self.core.inner.lock().unwrap();
        if offset >= 0x100 {
            let off = (offset - 0x100) as usize;
            let (cfg_size, payload) = self.core.build_config_payload(st.cfg_select, st.cfg_subsel);
            let mut cfg = [0u8; 136];
            cfg[0] = st.cfg_select;
            cfg[1] = st.cfg_subsel;
            cfg[2] = cfg_size;
            cfg[8..136].copy_from_slice(&payload);
            if off + size <= cfg.len() {
                let mut tmp = [0u8; 8];
                tmp[..size].copy_from_slice(&cfg[off..off + size]);
                return u64::from_le_bytes(tmp);
            }
            return 0;
        }

        let val: u32 = match offset {
            0x000 => VIRTIO_MMIO_MAGIC,
            0x004 => VIRTIO_MMIO_VERSION,
            0x008 => VIRTIO_ID_INPUT,
            0x00c => VIRTIO_MMIO_VENDOR,
            0x010 => match st.dev_feat_sel {
                0 => 0,
                1 => (VIRTIO_F_VERSION_1 >> 32) as u32,
                _ => 0,
            },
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
            0x0b0 | 0x0b4 | 0x0b8 | 0x0bc => u32::MAX,
            0x0fc => 0,
            _ => 0,
        };
        val as u64
    }

    fn write(&self, offset: u64, _size: usize, value: u64) {
        let mut st = self.core.inner.lock().unwrap();
        if offset >= 0x100 {
            match offset - 0x100 {
                0 => st.cfg_select = value as u8,
                1 => st.cfg_subsel = value as u8,
                _ => {}
            }
            return;
        }

        let v = value as u32;
        if offset == 0x050 {
            if v == 0 {
                self.core.flush_eventq_locked(&mut st);
            } else if v == 1 {
                // statusq (LED updates from guest): drain and return used
                let mut any = false;
                while let Some(head) = st.queues[1].pop_avail(&self.core.mem) {
                    let _ = st.queues[1].push_used(&self.core.mem, head, 0);
                    any = true;
                }
                if any {
                    st.interrupt_status |= 1;
                    self.core.update_irq_locked(&mut st);
                }
            }
            return;
        }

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
            0x064 => {
                st.interrupt_status &= !v;
                self.core.update_irq_locked(&mut st);
            }
            0x070 => {
                st.status = v;
                if v == 0 {
                    st.interrupt_status = 0;
                    for q in &mut st.queues {
                        q.reset();
                    }
                    st.pending.clear();
                    self.core.update_irq_locked(&mut st);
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
