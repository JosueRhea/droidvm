//! Minimal host-side controllers for the guest's Bluetooth, NFC, UWB and cellular HALs.
//!
//! The ranchu image talks to each radio over a named virtio-serial port. If nothing answers, the Bluetooth
//! HAL busy-loops on a full vCPU and the NFC and phone processes are repeatedly killed and
//! respawned. These responders implement just enough HCI / NCI / UCI / AT for each stack to initialise and then block
//! on an idle port. No radio is modelled: scans complete and find nothing.
//!
//! Every reply is produced synchronously from the command, so there are no threads or timers.

use crate::devices::virtio::serial::SerialPeer;

/// Splits a byte stream into packets. `need` returns the full packet length once enough header
/// bytes are buffered, `Some(0)` if the stream is out of sync, or `None` if more bytes are needed.
fn drain_packets(buf: &mut Vec<u8>, need: fn(&[u8]) -> Option<usize>, mut f: impl FnMut(&[u8])) {
    let mut pos = 0;
    while pos < buf.len() {
        match need(&buf[pos..]) {
            Some(0) => pos += 1, // resync
            Some(n) if buf.len() - pos >= n => {
                f(&buf[pos..pos + n]);
                pos += n;
            }
            _ => break,
        }
    }
    buf.drain(..pos);
}

// ---------------------------------------------------------------------------
// Bluetooth: HCI over H4
// ---------------------------------------------------------------------------

const HCI_OK: u8 = 0x00;
const HCI_ERR_UNKNOWN_COMMAND: u8 = 0x01;
const HCI_ERR_COMMAND_DISALLOWED: u8 = 0x0c;

const BD_ADDR: [u8; 6] = [0x01, 0x00, 0x00, 0x56, 0x44, 0x02]; // 02:44:56:00:00:01, LSB first
/// BR/EDR + LE dual-mode controller, SSP, extended features.
const LMP_FEATURES: u64 = 0x875b_3fd8_fe8f_feff;
/// LE encryption, data length extension, LL privacy.
const LE_FEATURES: u64 = (1 << 0) | (1 << 5) | (1 << 6);

pub struct BluetoothController {
    buf: Vec<u8>,
    name: [u8; 248],
    /// LMP extended features page 1 (host-enabled SSP / LE / Secure Connections).
    host_features: u64,
    debug: bool,
}

impl BluetoothController {
    pub fn new(debug: bool) -> Self {
        Self {
            buf: Vec::new(),
            name: [0; 248],
            host_features: 0,
            debug,
        }
    }

    fn supported_commands() -> [u8; 64] {
        let mut c = [0u8; 64];
        c[..=28].fill(0xff);
        c[33] = 0xc0; // LE set data length, read suggested default data length
        c[34] = 0xf9; // write suggested default data length, resolving list, peer RPA
        c[35] = 0x0f; // local RPA, address resolution, RPA timeout, max data length
        c
    }

    fn event(out: &mut Vec<u8>, code: u8, params: &[u8]) {
        out.extend_from_slice(&[0x04, code, params.len() as u8]);
        out.extend_from_slice(params);
    }

    fn complete(out: &mut Vec<u8>, op: u16, ret: &[u8]) {
        let mut p = vec![1, op as u8, (op >> 8) as u8];
        p.extend_from_slice(ret);
        Self::event(out, 0x0e, &p);
    }

    fn status(out: &mut Vec<u8>, op: u16, status: u8) {
        Self::event(out, 0x0f, &[status, 1, op as u8, (op >> 8) as u8]);
    }

    fn set_host_feature(&mut self, bit: u32, on: Option<&u8>) {
        if on.is_some_and(|&v| v != 0) {
            self.host_features |= 1 << bit;
        } else {
            self.host_features &= !(1 << bit);
        }
    }

    fn command(&mut self, op: u16, p: &[u8], out: &mut Vec<u8>) {
        if self.debug {
            eprintln!("[bt] cmd 0x{op:04x} {p:02x?}");
        }
        // Return parameters that follow the status byte.
        let mut ret = vec![HCI_OK];
        match op {
            // Link control commands are answered with Command Status, not Command Complete.
            0x0401 => {
                Self::status(out, op, HCI_OK); // Inquiry
                return Self::event(out, 0x01, &[HCI_OK]); // Inquiry Complete, nothing found
            }
            0x0402 | 0x0408 | 0x041a => {} // inquiry / create-connection / name-request cancel
            0x0400..=0x07ff | 0x200d | 0x2043 => {
                return Self::status(out, op, HCI_ERR_COMMAND_DISALLOWED);
            }

            0x080e => ret.extend([0, 0]), // default link policy

            0x0c03 => self.host_features = 0, // Reset
            0x0c0d => ret.extend([0; 4]),     // stored link keys: max, count
            0x0c12 => ret.extend([0; 2]),     // deleted link keys
            0x0c13 => {
                let n = p.len().min(self.name.len());
                self.name[..n].copy_from_slice(&p[..n]);
            }
            0x0c14 => ret.extend(self.name),
            0x0c15 => ret.extend([0xa0, 0x1f]),             // connection accept timeout
            0x0c17 => ret.extend([0x00, 0x20]),             // page timeout
            0x0c19 => ret.push(0),                          // scan enable
            0x0c1b | 0x0c1d => ret.extend([0, 8, 0x12, 0]), // page / inquiry scan activity
            0x0c1f => ret.push(0),                          // authentication enable
            0x0c23 => ret.extend([0; 3]),                   // class of device
            0x0c25 => ret.extend([0x60, 0x00]),             // voice setting
            0x0c38 => ret.push(1),                          // supported IACs
            0x0c39 => ret.extend([1, 0x33, 0x8b, 0x9e]),    // current IAC (GIAC)
            0x0c42 | 0x0c44 | 0x0c46 => ret.push(0),        // inquiry scan type / mode, page scan type
            0x0c51 => ret.extend([0; 241]),                 // extended inquiry response
            0x0c55 => ret.push((self.host_features & 1) as u8),
            0x0c56 => self.set_host_feature(0, p.first()), // simple pairing
            0x0c58 => ret.push(0),                         // inquiry response TX power
            0x0c5a => ret.push(0),                         // default erroneous data reporting
            0x0c6c => ret.extend([(self.host_features >> 1 & 1) as u8, 0]),
            0x0c6d => self.set_host_feature(1, p.first()), // LE host support
            0x0c79 => ret.push((self.host_features >> 3 & 1) as u8),
            0x0c7a => self.set_host_feature(3, p.first()), // secure connections

            // Local version: HCI/LMP 5.0, manufacturer Google
            0x1001 => ret.extend([0x09, 0, 0, 0x09, 0xe0, 0x00, 0, 0]),
            0x1002 => ret.extend(Self::supported_commands()),
            0x1003 => ret.extend(LMP_FEATURES.to_le_bytes()),
            0x1004 => {
                let page = p.first().copied().unwrap_or(0);
                let bits = match page {
                    0 => LMP_FEATURES,
                    1 => self.host_features,
                    _ => 0,
                };
                ret.extend([page, 1]);
                ret.extend(bits.to_le_bytes());
            }
            0x1005 => ret.extend([0x00, 0x04, 0xff, 0x0a, 0x00, 0x0a, 0x00]), // ACL/SCO buffers
            0x1009 => ret.extend(BD_ADDR),
            0x100b => ret.extend([0, 0]), // no SCO codecs

            0x2002 => ret.extend([0xfb, 0x00, 0x0a]), // LE ACL buffers
            0x2003 => ret.extend(LE_FEATURES.to_le_bytes()),
            0x2007 => ret.push(0),    // advertising TX power
            0x200f => ret.push(16),   // filter accept list size
            0x2017 => ret.extend([0; 16]),
            0x2018 => {
                let mut r = [0u8; 8];
                unsafe { libc::arc4random_buf(r.as_mut_ptr().cast(), r.len()) };
                ret.extend(r);
            }
            0x201c => ret.extend(0x0000_03ff_ffff_ffffu64.to_le_bytes()), // supported states
            0x2023 => ret.extend([0x1b, 0x00, 0x48, 0x01]),
            0x202a => ret.push(16), // resolving list size
            0x202b | 0x202c => ret.extend([0; 6]),
            0x202f => ret.extend([0xfb, 0x00, 0x48, 0x08, 0xfb, 0x00, 0x48, 0x08]),

            0x0c00..=0x0fff | 0x0800..=0x0bff | 0x2000..=0x2031 => {} // plain setters
            _ => {
                if self.debug {
                    eprintln!("[bt] unsupported cmd 0x{op:04x}");
                }
                ret[0] = HCI_ERR_UNKNOWN_COMMAND;
            }
        }
        Self::complete(out, op, &ret);
    }
}

fn h4_len(b: &[u8]) -> Option<usize> {
    match b[0] {
        0x01 => b.get(3).map(|&n| 4 + n as usize), // command
        0x02 | 0x05 => (b.len() >= 5).then(|| 5 + u16::from_le_bytes([b[3], b[4]]) as usize),
        0x03 => b.get(3).map(|&n| 4 + n as usize), // SCO
        _ => Some(0),
    }
}

impl SerialPeer for BluetoothController {
    fn receive(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = std::mem::take(&mut self.buf);
        buf.extend_from_slice(data);
        drain_packets(&mut buf, h4_len, |pkt| {
            if pkt[0] == 0x01 {
                self.command(u16::from_le_bytes([pkt[1], pkt[2]]), &pkt[4..], &mut out);
            }
        });
        self.buf = buf;
        out
    }
}

// ---------------------------------------------------------------------------
// NFC: NCI 2.0
// ---------------------------------------------------------------------------

pub struct NfcController {
    buf: Vec<u8>,
    debug: bool,
}

impl NfcController {
    pub fn new(debug: bool) -> Self {
        Self { buf: Vec::new(), debug }
    }

    fn command(&self, gid: u8, oid: u8, p: &[u8], out: &mut Vec<u8>) {
        if self.debug {
            eprintln!("[nfc] cmd gid={gid:x} oid={oid:02x} {p:02x?}");
        }
        let mut send = |mt: u8, params: &[u8]| {
            out.extend_from_slice(&[mt << 5 | gid, oid, params.len() as u8]);
            out.extend_from_slice(params);
        };
        const RSP: u8 = 2;
        const NTF: u8 = 3;
        match (gid, oid) {
            // CORE_RESET: status, then notification (trigger, config status, NCI 2.0, manufacturer)
            (0, 0) => {
                send(RSP, &[0]);
                send(NTF, &[2, p.first().copied().unwrap_or(1), 0x20, 0, 0]);
            }
            // CORE_INIT: features, 1 logical conn, routing table 512 B, 255-byte packets,
            // one credit on the static HCI connection, NFC-V max 255, frame RF interface only
            (0, 1) => send(RSP, &[0, 0x1a, 0x7e, 0x06, 0x00, 1, 0x00, 0x02, 0xff, 0xff, 1, 0xff, 0x00, 1, 1, 0]),
            (0, 2) => send(RSP, &[0, 0]),    // CORE_SET_CONFIG, no invalid parameters
            (0, 3) => send(RSP, &[0, 0]),    // CORE_GET_CONFIG, no parameters
            (0, 4) => send(RSP, &[0, 0xff, 1, 0]), // CORE_CONN_CREATE
            // NFCEE_DISCOVER: Android won't finish enabling without an HCI network, so expose an
            // empty one (id 1, disabled, no protocols, no info)
            (2, 0) => {
                send(RSP, &[0, 1]);
                send(NTF, &[1, 1, 0, 0, 0]);
            }
            // NFCEE_MODE_SET
            (2, 1) => {
                send(RSP, &[0]);
                send(NTF, &[0]);
            }
            (0x0f, _) => send(RSP, &[1]), // proprietary: rejected
            _ => send(RSP, &[0]),
        }
    }
}

/// Answers an HCP command sent over the static HCI connection (ETSI TS 102 622). The network has
/// no secure elements, so every command simply succeeds.
fn hcp_reply(data: &[u8], out: &mut Vec<u8>) {
    let &[pipe, instruction, ref params @ ..] = data else {
        return;
    };
    const ANY_GET_PARAMETER: u8 = 0x02;
    let mut hcp = vec![pipe | 0x80, 0x80]; // ANY_OK
    if instruction == ANY_GET_PARAMETER {
        match params.first() {
            Some(1) => hcp.extend([0xff; 8]), // session identity: uninitialised
            Some(4) => hcp.push(0),           // host list: just the controller
            _ => {}
        }
    }
    out.extend_from_slice(&[0x60, 0x06, 3, 1, 1, 1]); // CORE_CONN_CREDITS: conn 1, one credit
    if instruction >> 6 == 0 {
        out.extend_from_slice(&[1, 0, hcp.len() as u8]);
        out.extend_from_slice(&hcp);
    }
}

fn nci_len(b: &[u8]) -> Option<usize> {
    b.get(2).map(|&n| 3 + n as usize)
}

impl SerialPeer for NfcController {
    fn receive(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = std::mem::take(&mut self.buf);
        buf.extend_from_slice(data);
        drain_packets(&mut buf, nci_len, |pkt| {
            match pkt[0] >> 5 {
                0 => {
                    if self.debug {
                        eprintln!("[nfc] data {pkt:02x?}");
                    }
                    hcp_reply(&pkt[3..], &mut out);
                }
                1 => self.command(pkt[0] & 0x0f, pkt[1] & 0x3f, &pkt[3..], &mut out),
                _ => {}
            }
        });
        self.buf = buf;
        out
    }
}

// ---------------------------------------------------------------------------
// UWB: FiRa UCI
// ---------------------------------------------------------------------------

pub struct UwbController {
    buf: Vec<u8>,
    debug: bool,
}

impl UwbController {
    pub fn new(debug: bool) -> Self {
        Self { buf: Vec::new(), debug }
    }

    fn command(&self, gid: u8, oid: u8, p: &[u8], out: &mut Vec<u8>) {
        if self.debug {
            eprintln!("[uwb] cmd gid={gid:x} oid={oid:02x} {p:02x?}");
        }
        let mut send = |mt: u8, oid: u8, params: &[u8]| {
            out.extend_from_slice(&[mt << 5 | gid, oid, 0, params.len() as u8]);
            out.extend_from_slice(params);
        };
        const RSP: u8 = 2;
        const NTF: u8 = 3;
        match (gid, oid) {
            (0, 0) => {
                send(RSP, 0, &[0]);
                send(NTF, 1, &[1]); // CORE_DEVICE_STATUS: ready
            }
            // CORE_DEVICE_INFO: UCI 1.1, MAC 1.1, PHY 1.1, test 1.1, no vendor data
            (0, 2) => send(RSP, oid, &[0, 1, 0x10, 1, 0x10, 1, 0x10, 1, 0x10, 0]),
            // CORE_GET_CAPS_INFO / SET_CONFIG / GET_CONFIG: status, empty list
            (0, 3..=5) => send(RSP, oid, &[0, 0]),
            (0, 8) => send(RSP, oid, &[0, 0, 0, 0, 0, 0, 0, 0, 0]), // CORE_QUERY_UWBS_TIMESTAMP
            (1, 5) => send(RSP, oid, &[0, 0]),                      // SESSION_GET_COUNT
            (1, _) => send(RSP, oid, &[2]),                         // sessions: failed
            (0x0c, 1) => send(RSP, oid, &[0]),                      // ANDROID_SET_COUNTRY_CODE
            (0x0c, 0) => send(RSP, oid, &[0, 0]),                   // ANDROID_GET_POWER_STATS
            _ => send(RSP, oid, &[1]),
        }
    }
}

fn uci_len(b: &[u8]) -> Option<usize> {
    b.get(3).map(|&n| 4 + n as usize)
}

impl SerialPeer for UwbController {
    fn receive(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = std::mem::take(&mut self.buf);
        buf.extend_from_slice(data);
        drain_packets(&mut buf, uci_len, |pkt| {
            if pkt[0] >> 5 == 1 {
                self.command(pkt[0] & 0x0f, pkt[1] & 0x3f, &pkt[4..], &mut out);
            }
        });
        self.buf = buf;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hci_reset_split_across_writes() {
        let mut bt = BluetoothController::new(false);
        assert!(bt.receive(&[0x01, 0x03]).is_empty());
        assert_eq!(bt.receive(&[0x0c, 0x00]), [4, 0x0e, 4, 1, 0x03, 0x0c, 0]);
    }

    #[test]
    fn hci_coalesced_commands_each_get_a_reply() {
        let mut bt = BluetoothController::new(false);
        let out = bt.receive(&[1, 0x09, 0x10, 0, 1, 0xff, 0xfc, 0]);
        assert_eq!(out[..7], [4, 0x0e, 10, 1, 0x09, 0x10, 0]);
        assert_eq!(out[7..13], BD_ADDR);
        assert_eq!(out[13..], [4, 0x0e, 4, 1, 0xff, 0xfc, HCI_ERR_UNKNOWN_COMMAND]);
    }

    #[test]
    fn nci_reset_replies_then_notifies() {
        let out = NfcController::new(false).receive(&[0x20, 0, 1, 1]);
        assert_eq!(out, [0x40, 0, 1, 0, 0x60, 0, 5, 2, 1, 0x20, 0, 0]);
    }

    #[test]
    fn hcp_command_returns_credit_and_ok() {
        let out = NfcController::new(false).receive(&[1, 0, 3, 0x81, 0x02, 0x04]);
        assert_eq!(out, [0x60, 6, 3, 1, 1, 1, 1, 0, 3, 0x81, 0x80, 0]);
    }

    #[test]
    fn uci_reset_reports_ready() {
        let out = UwbController::new(false).receive(&[0x20, 0, 0, 1, 0]);
        assert_eq!(out, [0x40, 0, 0, 1, 0, 0x60, 1, 0, 1, 1]);
    }
}
