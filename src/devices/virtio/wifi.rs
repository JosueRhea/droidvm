//! Wi-Fi for Android images that have no other way to get online.
//!
//! Their kernels simulate a radio (`mac80211_hwsim`) that hands every 802.11 frame it would transmit to a virtio
//! device, and hears the frames that device returns. This is the other end of the air: an open access point called
//! "AndroidWifi", which the images are set up to join.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Instant;

use crate::devices::virtio::{ChainWriter, VirtQueue, VirtioBackend, VirtioMmioDevice};
use crate::mem::GuestMemory;
use crate::net::{Mac, Nic, Port, BROADCAST};

const VIRTIO_ID_MAC80211_HWSIM: u32 = 29;
const TX: usize = 0;
const RX: usize = 1;

const SSID: &[u8] = b"AndroidWifi";
const BSSID: Mac = [0x02, 0x15, 0xb2, 0x00, 0x01, 0x00];
const CHANNEL: u8 = 1;
const FREQUENCY: u32 = 2412;
/// Time between beacons in units of 1.024 ms. Ten times the usual, because each one wakes the guest.
const BEACON_INTERVAL: u16 = 1000;
pub const BEACON_TIME: std::time::Duration = std::time::Duration::from_micros(BEACON_INTERVAL as u64 * 1024);
/// The kernel's index of 54 Mbit/s.
const RATE: u32 = 11;
const SIGNAL: i32 = -40;
const MAX_WAITING: usize = 8192;

// Generic netlink messages of mac80211_hwsim.
const CMD_FRAME: u8 = 2;
const CMD_TX_INFO: u8 = 3;
const ATTR_RECEIVER: u16 = 1;
const ATTR_TRANSMITTER: u16 = 2;
const ATTR_FRAME: u16 = 3;
const ATTR_FLAGS: u16 = 4;
const ATTR_RX_RATE: u16 = 5;
const ATTR_SIGNAL: u16 = 6;
const ATTR_TX_INFO: u16 = 7;
const ATTR_COOKIE: u16 = 8;
const ATTR_FREQ: u16 = 19;
const FLAG_ACKED: u32 = 4;

// 802.11 frame types: type in bits 2-3, subtype in bits 4-7.
const ASSOC_REQUEST: u8 = 0x00;
const ASSOC_RESPONSE: u8 = 0x10;
const REASSOC_REQUEST: u8 = 0x20;
const REASSOC_RESPONSE: u8 = 0x30;
const PROBE_REQUEST: u8 = 0x40;
const PROBE_RESPONSE: u8 = 0x50;
const BEACON: u8 = 0x80;
const DISASSOC: u8 = 0xa0;
const AUTH: u8 = 0xb0;
const DEAUTH: u8 = 0xc0;
const DATA: u8 = 0x08;
const NO_DATA_BIT: u8 = 0x40;
const QOS_BIT: u8 = 0x80;
const TO_DS: u8 = 0x01;
const FROM_DS: u8 = 0x02;
const DOZING: u8 = 0x10;
const ORDER: u8 = 0x80;

const LLC_SNAP: [u8; 6] = [0xaa, 0xaa, 0x03, 0, 0, 0];

struct Station {
    /// The radio it uses, by hwsim's name for it.
    radio: Mac,
    joined: bool,
    /// Away on another channel, to scan. It would miss frames now.
    away: bool,
    held: VecDeque<Vec<u8>>,
}

struct Air {
    stations: HashMap<Mac, Station>,
    to_guest: VecDeque<Vec<u8>>,
    sequence: u16,
    /// The guest's number for hwsim's netlink family, taken from its messages.
    family: u16,
    started: Instant,
    debug: bool,
}

pub struct VirtioWifi {
    port: Port,
    air: Mutex<Air>,
}

fn attr(out: &mut Vec<u8>, kind: u16, value: &[u8]) {
    out.extend_from_slice(&(4 + value.len() as u16).to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(value);
    out.resize(out.len().next_multiple_of(4), 0);
}

fn message(family: u16, command: u8, attrs: &[(u16, &[u8])]) -> Vec<u8> {
    let mut out = Vec::with_capacity(20 + attrs.iter().map(|(_, v)| v.len() + 8).sum::<usize>());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&family.to_le_bytes());
    out.extend_from_slice(&[0; 10]);
    out.extend_from_slice(&[command, 1, 0, 0]);
    for (kind, value) in attrs {
        attr(&mut out, *kind, value);
    }
    let len = out.len() as u32;
    out[..4].copy_from_slice(&len.to_le_bytes());
    out
}

fn attrs(mut b: &[u8]) -> HashMap<u16, &[u8]> {
    let mut found = HashMap::new();
    while b.len() >= 4 {
        let len = u16::from_le_bytes([b[0], b[1]]) as usize;
        if len < 4 || len > b.len() {
            break;
        }
        found.insert(u16::from_le_bytes([b[2], b[3]]) & 0x3fff, &b[4..len]);
        b = &b[len.next_multiple_of(4).min(b.len())..];
    }
    found
}

fn mac_at(b: &[u8], at: usize) -> Mac {
    b[at..at + 6].try_into().expect("six bytes")
}

impl Air {
    /// The start of a frame from the access point. The fields after the addresses are the caller's.
    fn head(&mut self, kind: u8, flags: u8, to: Mac, source: Mac) -> Vec<u8> {
        self.sequence = self.sequence.wrapping_add(16);
        let mut f = Vec::with_capacity(128);
        f.extend_from_slice(&[kind, flags, 0, 0]);
        f.extend_from_slice(&to);
        f.extend_from_slice(&BSSID);
        f.extend_from_slice(&source);
        f.extend_from_slice(&self.sequence.to_le_bytes());
        f
    }

    fn transmit(&mut self, radio: Mac, frame: &[u8]) {
        let m = message(self.family, CMD_FRAME, &[
            (ATTR_RECEIVER, &radio),
            (ATTR_FRAME, frame),
            (ATTR_RX_RATE, &RATE.to_le_bytes()),
            (ATTR_SIGNAL, &SIGNAL.to_le_bytes()),
            (ATTR_FREQ, &FREQUENCY.to_le_bytes()),
        ]);
        if self.to_guest.len() < MAX_WAITING {
            self.to_guest.push_back(m);
        }
    }

    /// A beacon or probe response, which describe the network.
    fn describe(&mut self, kind: u8, to: Mac) -> Vec<u8> {
        let mut f = self.head(kind, 0, to, BSSID);
        f.extend_from_slice(&(self.started.elapsed().as_micros() as u64).to_le_bytes());
        f.extend_from_slice(&BEACON_INTERVAL.to_le_bytes());
        f.extend_from_slice(&0x0401u16.to_le_bytes()); // an access point, short slots, no encryption
        f.extend_from_slice(&[0, SSID.len() as u8]);
        f.extend_from_slice(SSID);
        f.extend_from_slice(&[1, 8, 0x82, 0x84, 0x8b, 0x96, 0x24, 0x30, 0x48, 0x6c]);
        f.extend_from_slice(&[3, 1, CHANNEL]);
        if kind == BEACON {
            f.extend_from_slice(&[5, 4, 0, 1, 0, 0]); // nothing is waiting for sleepers
        }
        f.extend_from_slice(&[42, 1, 0, 50, 4, 0x0c, 0x12, 0x18, 0x60]);
        f
    }

    /// Handles a frame a radio sent. Returns the Ethernet frame it carried, if any.
    fn hear(&mut self, radio: Mac, f: &[u8]) -> Option<Vec<u8>> {
        if f.len() < 24 {
            return None;
        }
        let (kind, flags) = (f[0], f[1]);
        let (to, from) = (mac_at(f, 4), mac_at(f, 10));
        if kind & 0x0c == DATA {
            return self.hear_data(kind, flags, to, from, f);
        }
        if kind == PROBE_REQUEST {
            let asked = f.get(26..26 + *f.get(25)? as usize)?;
            if f[24] == 0 && (asked.is_empty() || asked == SSID) {
                let reply = self.describe(PROBE_RESPONSE, from);
                self.transmit(radio, &reply);
            }
            return None;
        }
        if to != BSSID {
            return None;
        }
        if self.debug {
            eprintln!("[wifi] frame {kind:#04x} from {from:02x?}");
        }
        match kind {
            AUTH if f.len() >= 30 && f[24..28] == [0, 0, 1, 0] => {
                self.stations.insert(from, Station { radio, joined: false, away: false, held: VecDeque::new() });
                let mut reply = self.head(AUTH, 0, from, BSSID);
                reply.extend_from_slice(&[0, 0, 2, 0, 0, 0]); // open, second step, welcome
                self.transmit(radio, &reply);
            }
            ASSOC_REQUEST | REASSOC_REQUEST => {
                self.stations.get_mut(&from)?.joined = true;
                let answer = if kind == ASSOC_REQUEST { ASSOC_RESPONSE } else { REASSOC_RESPONSE };
                let mut reply = self.head(answer, 0, from, BSSID);
                reply.extend_from_slice(&[0x01, 0x04, 0, 0, 0x01, 0xc0]); // welcome, as station 1
                reply.extend_from_slice(&[1, 8, 0x82, 0x84, 0x8b, 0x96, 0x24, 0x30, 0x48, 0x6c]);
                reply.extend_from_slice(&[50, 4, 0x0c, 0x12, 0x18, 0x60]);
                self.transmit(radio, &reply);
            }
            DISASSOC | DEAUTH => drop(self.stations.remove(&from)),
            _ => {}
        }
        None
    }

    fn hear_data(&mut self, kind: u8, flags: u8, to: Mac, from: Mac, f: &[u8]) -> Option<Vec<u8>> {
        let station = self.stations.get_mut(&from).filter(|s| s.joined)?;
        if to != BSSID || flags & (TO_DS | FROM_DS) != TO_DS {
            return None;
        }
        let away = flags & DOZING != 0;
        let back = station.away && !away;
        station.away = away;
        if back {
            let (radio, held) = (station.radio, std::mem::take(&mut station.held));
            held.iter().for_each(|f| self.transmit(radio, f));
        }
        if kind & NO_DATA_BIT != 0 {
            return None;
        }
        let head = match kind & QOS_BIT != 0 {
            true if flags & ORDER != 0 => 30,
            true => 26,
            false => 24,
        };
        let body = f.get(head..)?.strip_prefix(&LLC_SNAP)?;
        let mut frame = Vec::with_capacity(12 + body.len());
        frame.extend_from_slice(&f[16..22]);
        frame.extend_from_slice(&from);
        frame.extend_from_slice(body);
        Some(frame)
    }

    /// Sends an Ethernet frame through the air.
    fn carry(&mut self, frame: &[u8]) {
        let to = mac_at(frame, 0);
        let mut f = self.head(DATA, FROM_DS, to, mac_at(frame, 6));
        f.extend_from_slice(&LLC_SNAP);
        f.extend_from_slice(&frame[12..]);
        let everyone = to == BROADCAST;
        let mut now = Vec::new();
        for (mac, s) in self.stations.iter_mut().filter(|(mac, s)| s.joined && (everyone || **mac == to)) {
            if !s.away {
                now.push(s.radio);
            } else if s.held.len() < MAX_WAITING {
                s.held.push_back(f.clone());
            }
            let _ = mac;
        }
        now.into_iter().for_each(|radio| self.transmit(radio, &f));
    }
}

impl VirtioWifi {
    pub fn new(port: Port, debug: bool) -> Self {
        let air = Air {
            stations: HashMap::new(),
            to_guest: VecDeque::new(),
            sequence: 0,
            family: 0,
            started: Instant::now(),
            debug,
        };
        Self { port, air: Mutex::new(air) }
    }

    fn on_message(&self, m: &[u8]) {
        if m.len() < 20 || m[16] != CMD_FRAME {
            return;
        }
        let a = attrs(&m[20..]);
        let (Some(radio), Some(frame)) = (a.get(&ATTR_TRANSMITTER).filter(|r| r.len() == 6), a.get(&ATTR_FRAME)) else {
            return;
        };
        let mut air = self.air.lock().unwrap();
        air.family = u16::from_le_bytes([m[4], m[5]]);
        // The kernel keeps each frame until it learns how sending it went.
        if let (Some(cookie), Some(rates)) = (a.get(&ATTR_COOKIE), a.get(&ATTR_TX_INFO)) {
            let ours = frame.len() >= 10 && (frame[4] & 1 != 0 || frame[4..10] == BSSID);
            let flags = a.get(&ATTR_FLAGS).and_then(|f| f.first_chunk()).map_or(0, |f| u32::from_le_bytes(*f));
            let flags = if ours { flags | FLAG_ACKED } else { flags };
            let report = message(air.family, CMD_TX_INFO, &[
                (ATTR_TRANSMITTER, radio),
                (ATTR_FLAGS, &flags.to_le_bytes()),
                (ATTR_COOKIE, cookie),
                (ATTR_SIGNAL, &SIGNAL.to_le_bytes()),
                (ATTR_TX_INFO, rates),
            ]);
            air.to_guest.push_back(report);
        }
        let carried = air.hear(mac_at(radio, 0), frame);
        drop(air);
        if let Some(f) = carried {
            self.port.send(f);
        }
    }
}

impl VirtioBackend for VirtioWifi {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_MAC80211_HWSIM
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[1024, 1024]
    }

    fn read_config(&self, _offset: u64, _size: usize) -> u64 {
        0
    }

    fn follow_up_queue(&self, queue_idx: usize) -> Option<usize> {
        (queue_idx == TX).then_some(RX)
    }

    fn process_queue(&self, queue_idx: usize, queue: &mut VirtQueue, mem: &GuestMemory) -> bool {
        let mut any = false;
        if queue_idx == TX {
            while let Some(head) = queue.pop_avail(mem) {
                let mut m = Vec::new();
                for d in queue.read_chain(mem, head).unwrap_or_default() {
                    mem.append_to(d.addr, d.len as usize, &mut m);
                }
                let _ = queue.push_used(mem, head, 0);
                any = true;
                self.on_message(&m);
            }
        } else {
            let mut air = self.air.lock().unwrap();
            while !air.to_guest.is_empty() {
                let Some(head) = queue.pop_avail(mem) else { break };
                let chain = queue.read_chain(mem, head).unwrap_or_default();
                let mut out = ChainWriter::new(mem, &chain);
                out.write(&air.to_guest.pop_front().expect("checked above"));
                let _ = queue.push_used(mem, head, out.written as u32);
                any = true;
            }
        }
        any
    }
}

impl VirtioMmioDevice<VirtioWifi> {
    /// Shows stations that the network is still there. Call this every `BEACON_TIME`.
    pub fn beacon(&self) {
        {
            let mut air = self.backend().air.lock().unwrap();
            let radios: Vec<Mac> = air.stations.values().filter(|s| s.joined).map(|s| s.radio).collect();
            if radios.is_empty() {
                return;
            }
            let frame = air.describe(BEACON, BROADCAST);
            radios.into_iter().for_each(|r| air.transmit(r, &frame));
        }
        self.kick(RX);
    }
}

impl Nic for VirtioMmioDevice<VirtioWifi> {
    fn deliver(&self, frame: Vec<u8>, _segment: Option<u16>) {
        self.backend().air.lock().unwrap().carry(&frame);
        self.kick(RX);
    }

    fn takes_large(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::Router;

    const STATION: Mac = [2, 0, 0, 0, 0, 0];
    const RADIO: Mac = [0x42, 0, 0, 0, 0, 0];

    fn frame(kind: u8, flags: u8, to: Mac, third: Mac, body: &[u8]) -> Vec<u8> {
        [&[kind, flags, 0, 0][..], &to, &STATION, &third, &[0, 0], body].concat()
    }

    /// Sends a frame as the kernel would. Returns the frames that come back, after checking it was reported sent.
    fn exchange(w: &VirtioWifi, f: &[u8]) -> Vec<Vec<u8>> {
        w.on_message(&message(26, CMD_FRAME, &[
            (ATTR_TRANSMITTER, &RADIO),
            (ATTR_FRAME, f),
            (ATTR_FLAGS, &1u32.to_le_bytes()),
            (ATTR_TX_INFO, &[0, 1, 0xff, 0, 0xff, 0, 0xff, 0]),
            (ATTR_COOKIE, &77u64.to_le_bytes()),
        ]));
        let mut replies = w.air.lock().unwrap().to_guest.drain(..).collect::<Vec<_>>().into_iter();
        let report = replies.next().unwrap();
        assert_eq!((report[16], report.len()), (CMD_TX_INFO, u32::from_le_bytes(report[..4].try_into().unwrap()) as usize));
        assert_eq!(attrs(&report[20..])[&ATTR_COOKIE], 77u64.to_le_bytes());
        assert_eq!(attrs(&report[20..])[&ATTR_FLAGS], 5u32.to_le_bytes());
        replies.map(|m| attrs(&m[20..])[&ATTR_FRAME].to_vec()).collect()
    }

    #[test]
    fn a_station_joins_and_frames_wait_while_it_is_away() {
        let w = VirtioWifi::new(Router::start().unwrap().port(), false);
        let probe = exchange(&w, &frame(PROBE_REQUEST, 0, BROADCAST, BROADCAST, &[0, 0, 1, 1, 2]));
        assert_eq!(probe[0][0], PROBE_RESPONSE);
        assert!(probe[0].windows(SSID.len()).any(|w| w == SSID));
        assert!(exchange(&w, &frame(PROBE_REQUEST, 0, BROADCAST, BROADCAST, &[0, 1, b'x'])).is_empty());

        let auth = exchange(&w, &frame(AUTH, 0, BSSID, BSSID, &[0, 0, 1, 0, 0, 0]));
        assert_eq!((auth[0][0], &auth[0][24..]), (AUTH, &[0, 0, 2, 0, 0, 0][..]));
        let assoc = exchange(&w, &frame(ASSOC_REQUEST, 0, BSSID, BSSID, &[0; 10]));
        assert_eq!(assoc[0][0], ASSOC_RESPONSE);

        let data = [&STATION[..], &[9; 6], &[8, 0], b"hello"].concat();
        w.air.lock().unwrap().carry(&data);
        assert_eq!(w.air.lock().unwrap().to_guest.len(), 1);
        w.air.lock().unwrap().to_guest.clear();

        let null = |flags| frame(DATA | NO_DATA_BIT, TO_DS | flags, BSSID, BSSID, &[]);
        assert!(exchange(&w, &null(DOZING)).is_empty());
        w.air.lock().unwrap().carry(&data);
        assert!(w.air.lock().unwrap().to_guest.is_empty());
        let late = exchange(&w, &null(0));
        assert_eq!(&late[0][24..], [&LLC_SNAP[..], &[8, 0], b"hello"].concat());
    }

    #[test]
    fn data_becomes_ethernet() {
        let w = VirtioWifi::new(Router::start().unwrap().port(), false);
        exchange(&w, &frame(AUTH, 0, BSSID, BSSID, &[0, 0, 1, 0, 0, 0]));
        exchange(&w, &frame(ASSOC_REQUEST, 0, BSSID, BSSID, &[0; 10]));
        let body = [&LLC_SNAP[..], &[8, 0], b"data"].concat();
        let expected = [&[7; 6][..], &STATION, &[8, 0], b"data"].concat();
        let mut air = w.air.lock().unwrap();
        assert_eq!(air.hear(RADIO, &frame(DATA, TO_DS, BSSID, [7; 6], &body)).unwrap(), expected);
        let qos = [&[0, 0][..], &body].concat();
        assert_eq!(air.hear(RADIO, &frame(DATA | QOS_BIT, TO_DS, BSSID, [7; 6], &qos)).unwrap(), expected);
        for cut in 0..40 {
            air.hear(RADIO, &frame(DATA | QOS_BIT, TO_DS, BSSID, [7; 6], &qos)[..cut.min(38)]);
        }
    }
}
