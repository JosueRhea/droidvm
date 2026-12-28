use std::collections::VecDeque;
use std::sync::Mutex;

use crate::devices::virtio::{VirtQueue, VirtioBackend};
use crate::mem::GuestMemory;

const VIRTIO_ID_CONSOLE: u32 = 3;
const VIRTIO_CONSOLE_F_MULTIPORT: u64 = 1 << 1;

// Control events
const DEVICE_READY: u16 = 0;
const PORT_ADD: u16 = 1;
const PORT_READY: u16 = 3;
const PORT_OPEN: u16 = 6;
const PORT_NAME: u16 = 7;

const CONTROL_RX: usize = 2;
const CONTROL_TX: usize = 3;
const QUEUE_SIZES: [u16; 2 * (VirtioSerial::MAX_PORTS + 1)] =
    [64; 2 * (VirtioSerial::MAX_PORTS + 1)];

/// Host-side endpoint of a port: consumes guest output and returns bytes to send back.
pub trait SerialPeer: Send {
    fn receive(&mut self, data: &[u8]) -> Vec<u8>;
}

struct Port {
    name: &'static str,
    peer: Box<dyn SerialPeer>,
    /// Replies waiting for the guest to post receive buffers.
    to_guest: VecDeque<u8>,
}

struct State {
    /// Port `i` here is virtio port id `i + 1`; id 0 is reserved for a console.
    ports: Vec<Port>,
    control: VecDeque<Vec<u8>>,
}

/// Multiport virtio-serial device exposing named ports as `/dev/vportNpM`.
///
/// Android's `qemu-props` finds ports by name and publishes `vendor.qemu.vport.<name>`, which
/// init then symlinks for the HAL. Plain `/dev/hvcN` consoles can't be used for HALs: ueventd
/// leaves them root-only.
pub struct VirtioSerial {
    state: Mutex<State>,
}

impl VirtioSerial {
    /// Including the reserved port 0.
    const MAX_PORTS: usize = 8;

    pub fn new(ports: Vec<(&'static str, Box<dyn SerialPeer>)>) -> Self {
        assert!(ports.len() < Self::MAX_PORTS);
        Self {
            state: Mutex::new(State {
                ports: ports
                    .into_iter()
                    .map(|(name, peer)| Port {
                        name,
                        peer,
                        to_guest: VecDeque::new(),
                    })
                    .collect(),
                control: VecDeque::new(),
            }),
        }
    }

    /// Index into `State::ports` for a data queue pair, if it belongs to a named port.
    fn port_index(queue_idx: usize) -> Option<usize> {
        (queue_idx >= 4).then(|| queue_idx / 2 - 2)
    }
}

impl State {
    fn send_control(&mut self, id: u32, event: u16, value: u16, extra: &[u8]) {
        let mut m = Vec::with_capacity(8 + extra.len());
        m.extend_from_slice(&id.to_le_bytes());
        m.extend_from_slice(&event.to_le_bytes());
        m.extend_from_slice(&value.to_le_bytes());
        m.extend_from_slice(extra);
        self.control.push_back(m);
    }

    fn on_control(&mut self, msg: &[u8]) {
        if msg.len() < 8 {
            return;
        }
        let id = u32::from_le_bytes(msg[0..4].try_into().unwrap());
        let event = u16::from_le_bytes(msg[4..6].try_into().unwrap());
        let value = u16::from_le_bytes(msg[6..8].try_into().unwrap());
        match event {
            DEVICE_READY if value == 1 => {
                self.control.clear();
                for id in 1..=self.ports.len() as u32 {
                    self.send_control(id, PORT_ADD, 1, &[]);
                }
            }
            PORT_READY if value == 1 => {
                let Some(port) = (id as usize).checked_sub(1).and_then(|i| self.ports.get(i))
                else {
                    return;
                };
                let name = port.name;
                self.send_control(id, PORT_NAME, 1, name.as_bytes());
                self.send_control(id, PORT_OPEN, 1, &[]);
            }
            PORT_OPEN => {
                // Don't hand a new opener replies meant for the previous one.
                if let Some(port) = (id as usize)
                    .checked_sub(1)
                    .and_then(|i| self.ports.get_mut(i))
                {
                    port.to_guest.clear();
                }
            }
            _ => {}
        }
    }
}

impl VirtioBackend for VirtioSerial {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_CONSOLE
    }

    fn features(&self) -> u64 {
        VIRTIO_CONSOLE_F_MULTIPORT
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &QUEUE_SIZES
    }

    fn read_config(&self, offset: u64, size: usize) -> u64 {
        // struct virtio_console_config { cols: u16, rows: u16, max_nr_ports: u32, emerg_wr: u32 }
        let mut cfg = [0u8; 12];
        cfg[4..8].copy_from_slice(&(Self::MAX_PORTS as u32).to_le_bytes());
        let mut out = [0u8; 8];
        let start = (offset as usize).min(cfg.len());
        let n = size.min(8).min(cfg.len() - start);
        out[..n].copy_from_slice(&cfg[start..start + n]);
        u64::from_le_bytes(out)
    }

    fn follow_up_queue(&self, queue_idx: usize) -> Option<usize> {
        // Guest output (odd queues) may have produced replies for the paired input queue.
        (queue_idx % 2 == 1).then(|| queue_idx - 1)
    }

    fn process_queue(&self, queue_idx: usize, queue: &mut VirtQueue, mem: &GuestMemory) -> bool {
        let state = &mut *self.state.lock().unwrap();
        let mut any = false;

        if queue_idx % 2 == 1 {
            while let Some(head) = queue.pop_avail(mem) {
                let mut data = Vec::new();
                for d in queue.read_chain(mem, head).unwrap_or_default() {
                    let start = data.len();
                    data.resize(start + d.len as usize, 0);
                    if mem.read_slice(d.addr, &mut data[start..]).is_none() {
                        data.truncate(start);
                    }
                }
                if queue_idx == CONTROL_TX {
                    state.on_control(&data);
                } else if let Some(port) =
                    Self::port_index(queue_idx).and_then(|i| state.ports.get_mut(i))
                {
                    let reply = port.peer.receive(&data);
                    port.to_guest.extend(reply);
                }
                let _ = queue.push_used(mem, head, 0);
                any = true;
            }
            return any;
        }

        loop {
            // Control messages are one per buffer; port data is a plain byte stream.
            let has_data = if queue_idx == CONTROL_RX {
                !state.control.is_empty()
            } else {
                Self::port_index(queue_idx)
                    .and_then(|i| state.ports.get(i))
                    .is_some_and(|p| !p.to_guest.is_empty())
            };
            if !has_data {
                return any;
            }
            let Some(head) = queue.pop_avail(mem) else {
                return any;
            };
            let chain = queue.read_chain(mem, head).unwrap_or_default();
            let capacity: usize = chain.iter().map(|d| d.len as usize).sum();
            let data: Vec<u8> = if queue_idx == CONTROL_RX {
                state.control.pop_front().unwrap_or_default()
            } else {
                let pending = &mut state.ports[queue_idx / 2 - 2].to_guest;
                let n = pending.len().min(capacity);
                pending.drain(..n).collect()
            };
            let mut written = 0;
            for d in &chain {
                let n = (d.len as usize).min(data.len() - written);
                let _ = mem.write_slice(d.addr, &data[written..written + n]);
                written += n;
            }
            let _ = queue.push_used(mem, head, written as u32);
            any = true;
        }
    }
}
