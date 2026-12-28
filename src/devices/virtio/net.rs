use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use crate::devices::virtio::{ChainWriter, VirtQueue, VirtioBackend, VirtioMmioDevice, VIRTIO_F_VERSION_1};
use crate::mem::GuestMemory;
use crate::net::{Mac, Nic, Port};

const VIRTIO_ID_NET: u32 = 1;

const F_CSUM: u64 = 1 << 0; // the guest may leave checksums to us
const F_GUEST_CSUM: u64 = 1 << 1; // and we to the guest
const F_MAC: u64 = 1 << 5;
const F_GUEST_TSO4: u64 = 1 << 7; // large TCP packets to the guest
const F_HOST_TSO4: u64 = 1 << 11; // and from it
const F_MRG_RXBUF: u64 = 1 << 15; // one packet may fill several buffers
const F_STATUS: u64 = 1 << 16;

const HDR_NEEDS_CSUM: u8 = 1;
const HDR_DATA_VALID: u8 = 2;
const GSO_TCPV4: u8 = 1;

const RX: usize = 0;
const TX: usize = 1;
/// Frames kept while the guest has no buffers free. TCP never gets here; its window is smaller.
const MAX_WAITING: usize = 8192;

/// A virtio network card. Packets of up to 64 KB pass in one piece both ways and nobody computes checksums inside
/// the machine, which is most of its speed.
pub struct VirtioNet {
    mac: Mac,
    port: Port,
    accepted: AtomicU64,
    to_guest: Mutex<VecDeque<(Vec<u8>, Option<u16>)>>,
}

impl VirtioNet {
    pub fn new(mac: Mac, port: Port) -> Self {
        Self { mac, port, accepted: AtomicU64::new(0), to_guest: Mutex::default() }
    }

    fn has(&self, feature: u64) -> bool {
        self.accepted.load(Ordering::Relaxed) & feature != 0
    }

    fn header_len(&self) -> usize {
        if self.has(VIRTIO_F_VERSION_1) || self.has(F_MRG_RXBUF) { 12 } else { 10 }
    }

    /// Puts one frame in as many buffers as it needs. False, with nothing used, if the guest has too few.
    fn receive(&self, queue: &mut VirtQueue, mem: &GuestMemory, frame: &[u8], segment: Option<u16>) -> bool {
        let head_len = self.header_len();
        let need = head_len + frame.len();
        let (mut buffers, mut room) = (Vec::new(), 0);
        while room < need {
            let more = buffers.is_empty() || self.has(F_MRG_RXBUF);
            let Some(head) = more.then(|| queue.pop_avail(mem)).flatten() else {
                if more {
                    queue.next_avail = queue.next_avail.wrapping_sub(buffers.len() as u16);
                    return false;
                }
                break; // it will never fit; what follows sends it cut short, which the guest drops
            };
            let chain = queue.read_chain(mem, head).unwrap_or_default();
            room += chain.iter().filter(|d| d.is_write_only()).map(|d| d.len as usize).sum::<usize>();
            buffers.push((head, chain));
        }

        let mut h = [0u8; 12];
        if let Some(size) = segment {
            (h[0], h[1]) = (HDR_NEEDS_CSUM, GSO_TCPV4);
            h[2..4].copy_from_slice(&54u16.to_le_bytes()); // Ethernet, IP and TCP headers
            h[4..6].copy_from_slice(&size.to_le_bytes());
            h[6..8].copy_from_slice(&34u16.to_le_bytes()); // checksum what follows the IP header
            h[8..10].copy_from_slice(&16u16.to_le_bytes()); // and put it here in the TCP header
        } else if self.has(F_GUEST_CSUM) {
            h[0] = HDR_DATA_VALID;
        }
        h[10..12].copy_from_slice(&(buffers.len() as u16).to_le_bytes());

        let mut rest = frame;
        for (i, (head, chain)) in buffers.iter().enumerate() {
            let mut out = ChainWriter::new(mem, chain);
            if i == 0 {
                out.write(&h[..head_len]);
            }
            let n = rest.len().min(out.capacity());
            out.write(&rest[..n]);
            rest = &rest[n..];
            let _ = queue.push_used(mem, *head, out.written as u32);
        }
        true
    }
}

impl VirtioBackend for VirtioNet {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_NET
    }

    fn features(&self) -> u64 {
        F_CSUM | F_GUEST_CSUM | F_MAC | F_GUEST_TSO4 | F_HOST_TSO4 | F_MRG_RXBUF | F_STATUS
    }

    fn accept_features(&self, features: u64) {
        self.accepted.store(features, Ordering::Relaxed);
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[1024, 1024]
    }

    fn read_config(&self, offset: u64, size: usize) -> u64 {
        let mut config = [0u8; 16];
        config[..6].copy_from_slice(&self.mac);
        config[6] = 1; // the link is up
        let mut out = [0u8; 8];
        let start = (offset as usize).min(config.len());
        let n = size.min(8).min(config.len() - start);
        out[..n].copy_from_slice(&config[start..start + n]);
        u64::from_le_bytes(out)
    }

    fn process_queue(&self, queue_idx: usize, queue: &mut VirtQueue, mem: &GuestMemory) -> bool {
        let mut any = false;
        match queue_idx {
            RX => {
                let mut waiting = self.to_guest.lock().unwrap();
                while let Some((frame, segment)) = waiting.front() {
                    if !self.receive(queue, mem, frame, *segment) {
                        break;
                    }
                    waiting.pop_front();
                    any = true;
                }
            }
            TX => {
                while let Some(head) = queue.pop_avail(mem) {
                    let chain = queue.read_chain(mem, head).unwrap_or_default();
                    let mut frame = Vec::with_capacity(chain.iter().map(|d| d.len as usize).sum());
                    let mut skip = self.header_len();
                    for d in chain.iter().filter(|d| !d.is_write_only()) {
                        let cut = skip.min(d.len as usize);
                        skip -= cut;
                        mem.append_to(d.addr + cut as u64, d.len as usize - cut, &mut frame);
                    }
                    let _ = queue.push_used(mem, head, 0);
                    any = true;
                    self.port.send(frame);
                }
            }
            _ => {}
        }
        any
    }
}

impl Nic for VirtioMmioDevice<VirtioNet> {
    fn deliver(&self, frame: Vec<u8>, segment: Option<u16>) {
        {
            let mut waiting = self.backend().to_guest.lock().unwrap();
            if waiting.len() >= MAX_WAITING {
                return;
            }
            waiting.push_back((frame, segment));
        }
        self.kick(RX);
    }

    fn takes_large(&self) -> bool {
        self.backend().has(F_GUEST_TSO4) && self.backend().has(F_MRG_RXBUF)
    }
}
