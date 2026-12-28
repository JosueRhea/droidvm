//! Building and reading Ethernet, ARP, IPv4, UDP, ICMP and TCP packets.

use std::net::Ipv4Addr;

pub type Mac = [u8; 6];

pub const ETH_LEN: usize = 14;
pub const ETHERTYPE_IPV4: u16 = 0x0800;
pub const ETHERTYPE_ARP: u16 = 0x0806;
pub const PROTO_ICMP: u8 = 1;
pub const PROTO_TCP: u8 = 6;
pub const PROTO_UDP: u8 = 17;

pub const TCP_FIN: u8 = 0x01;
pub const TCP_SYN: u8 = 0x02;
pub const TCP_RST: u8 = 0x04;
pub const TCP_PSH: u8 = 0x08;
pub const TCP_ACK: u8 = 0x10;

pub fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

pub fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub fn ip_at(b: &[u8], at: usize) -> Ipv4Addr {
    Ipv4Addr::new(b[at], b[at + 1], b[at + 2], b[at + 3])
}

/// One's-complement sum, not yet folded or inverted. `data` has to start at an even offset of what is summed.
pub fn sum(data: &[u8]) -> u64 {
    let mut total = 0u64;
    let mut words = data.chunks_exact(4);
    for w in &mut words {
        total += u32::from_be_bytes([w[0], w[1], w[2], w[3]]) as u64;
    }
    let mut rest = words.remainder().chunks_exact(2);
    for w in &mut rest {
        total += u16::from_be_bytes([w[0], w[1]]) as u64;
    }
    if let [last] = rest.remainder() {
        total += (*last as u64) << 8;
    }
    total
}

pub fn fold(mut total: u64) -> u16 {
    while total >> 16 != 0 {
        total = (total & 0xffff) + (total >> 16);
    }
    total as u16
}

fn pseudo_sum(src: Ipv4Addr, dst: Ipv4Addr, proto: u8, len: usize) -> u64 {
    sum(&src.octets()) + sum(&dst.octets()) + proto as u64 + len as u64
}

/// Where a packet comes from and goes to.
#[derive(Clone, Copy, Debug)]
pub struct Path {
    pub src_mac: Mac,
    pub dst_mac: Mac,
    pub src: Ipv4Addr,
    pub dst: Ipv4Addr,
}

fn ethernet(out: &mut Vec<u8>, path: &Path, ethertype: u16) {
    out.extend_from_slice(&path.dst_mac);
    out.extend_from_slice(&path.src_mac);
    out.extend_from_slice(&ethertype.to_be_bytes());
}

fn ipv4(out: &mut Vec<u8>, path: &Path, proto: u8, payload: usize, id: u16, fragment: u16) {
    let at = out.len();
    out.extend_from_slice(&[0x45, 0]);
    out.extend_from_slice(&((20 + payload) as u16).to_be_bytes());
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&fragment.to_be_bytes());
    out.extend_from_slice(&[64, proto, 0, 0]);
    out.extend_from_slice(&path.src.octets());
    out.extend_from_slice(&path.dst.octets());
    let check = !fold(sum(&out[at..]));
    out[at + 10..at + 12].copy_from_slice(&check.to_be_bytes());
}

/// An ARP message: `op` 1 asks, 2 answers.
pub fn arp(path: &Path, op: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(42);
    ethernet(&mut out, path, ETHERTYPE_ARP);
    out.extend_from_slice(&[0, 1, 8, 0, 6, 4]);
    out.extend_from_slice(&op.to_be_bytes());
    out.extend_from_slice(&path.src_mac);
    out.extend_from_slice(&path.src.octets());
    out.extend_from_slice(&path.dst_mac);
    out.extend_from_slice(&path.dst.octets());
    out
}

/// Splits `body`, an IPv4 payload, into as many frames as the MTU of 1500 needs.
fn ip_frames(path: &Path, proto: u8, body: &[u8], id: u16) -> Vec<Vec<u8>> {
    const PIECE: usize = 1480;
    let pieces = body.len().div_ceil(PIECE).max(1);
    (0..pieces)
        .map(|i| {
            let part = &body[i * PIECE..body.len().min((i + 1) * PIECE)];
            let more = if i + 1 < pieces { 0x2000 } else { 0 };
            let mut out = Vec::with_capacity(ETH_LEN + 20 + part.len());
            ethernet(&mut out, path, ETHERTYPE_IPV4);
            ipv4(&mut out, path, proto, part.len(), id, more | (i * PIECE / 8) as u16);
            out.extend_from_slice(part);
            out
        })
        .collect()
}

pub fn udp(path: &Path, src_port: u16, dst_port: u16, payload: &[u8], id: u16) -> Vec<Vec<u8>> {
    let len = 8 + payload.len();
    let mut body = Vec::with_capacity(len);
    body.extend_from_slice(&src_port.to_be_bytes());
    body.extend_from_slice(&dst_port.to_be_bytes());
    body.extend_from_slice(&(len as u16).to_be_bytes());
    body.extend_from_slice(&[0, 0]);
    body.extend_from_slice(payload);
    let check = match !fold(pseudo_sum(path.src, path.dst, PROTO_UDP, len) + sum(&body)) {
        0 => 0xffff,
        c => c,
    };
    body[6..8].copy_from_slice(&check.to_be_bytes());
    ip_frames(path, PROTO_UDP, &body, id)
}

/// An ICMP message. `body` is complete except for its checksum.
pub fn icmp(path: &Path, mut body: Vec<u8>, id: u16) -> Vec<Vec<u8>> {
    body[2..4].copy_from_slice(&[0, 0]);
    let check = !fold(sum(&body));
    body[2..4].copy_from_slice(&check.to_be_bytes());
    ip_frames(path, PROTO_ICMP, &body, id)
}

pub struct TcpHead<'a> {
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    pub options: &'a [u8],
}

/// A TCP segment whose payload is the two slices in turn. With `partial_checksum` the checksum field holds only the
/// sum of the pseudo header, for a network card that completes it.
pub fn tcp(path: &Path, h: &TcpHead, payload: (&[u8], &[u8]), id: u16, partial_checksum: bool) -> Vec<u8> {
    debug_assert_eq!(h.options.len() % 4, 0);
    let head = 20 + h.options.len();
    let len = head + payload.0.len() + payload.1.len();
    let mut out = Vec::with_capacity(ETH_LEN + 20 + len);
    ethernet(&mut out, path, ETHERTYPE_IPV4);
    ipv4(&mut out, path, PROTO_TCP, len, id, 0x4000); // don't fragment
    let at = out.len();
    out.extend_from_slice(&h.src_port.to_be_bytes());
    out.extend_from_slice(&h.dst_port.to_be_bytes());
    out.extend_from_slice(&h.seq.to_be_bytes());
    out.extend_from_slice(&h.ack.to_be_bytes());
    out.extend_from_slice(&[(head as u8 / 4) << 4, h.flags]);
    out.extend_from_slice(&h.window.to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(h.options);
    out.extend_from_slice(payload.0);
    out.extend_from_slice(payload.1);
    let pseudo = pseudo_sum(path.src, path.dst, PROTO_TCP, len);
    let check = if partial_checksum { fold(pseudo) } else { !fold(pseudo + sum(&out[at..])) };
    out[at + 16..at + 18].copy_from_slice(&check.to_be_bytes());
    out
}

/// A received IPv4 packet: header length and total length are checked to lie inside the frame.
pub struct Ipv4<'a> {
    pub src: Ipv4Addr,
    pub dst: Ipv4Addr,
    pub proto: u8,
    pub fragmented: bool,
    pub payload: &'a [u8],
}

impl<'a> Ipv4<'a> {
    pub fn parse(b: &'a [u8]) -> Option<Self> {
        if b.len() < 20 || b[0] >> 4 != 4 {
            return None;
        }
        let head = (b[0] & 15) as usize * 4;
        let total = be16(b, 2) as usize;
        if head < 20 || total < head || total > b.len() {
            return None;
        }
        Some(Self {
            src: ip_at(b, 12),
            dst: ip_at(b, 16),
            proto: b[9],
            fragmented: be16(b, 6) & 0x3fff != 0,
            payload: &b[head..total],
        })
    }
}

impl Ipv4<'_> {
    /// The payload of a packet read from a raw socket, where macOS leaves the length in its own form.
    pub fn parse_received(b: &[u8]) -> Option<&[u8]> {
        let head = (*b.first()? & 15) as usize * 4;
        b.get(head..)
    }
}

pub struct Tcp<'a> {
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    pub options: &'a [u8],
    pub payload: &'a [u8],
}

impl<'a> Tcp<'a> {
    pub fn parse(b: &'a [u8]) -> Option<Self> {
        let head = (*b.get(12)? >> 4) as usize * 4;
        if head < 20 || head > b.len() {
            return None;
        }
        Some(Self {
            src_port: be16(b, 0),
            dst_port: be16(b, 2),
            seq: be32(b, 4),
            ack: be32(b, 8),
            flags: b[13],
            window: be16(b, 14),
            options: &b[20..head],
            payload: &b[head..],
        })
    }

    pub fn has(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }

    /// The largest segment and the window scale the sender announced.
    pub fn syn_options(&self) -> (Option<u16>, Option<u8>) {
        let (mut mss, mut scale, mut o) = (None, None, self.options);
        while let [kind, rest @ ..] = o {
            match kind {
                0 => break,
                1 => o = rest,
                _ => {
                    let len = rest.first().map_or(0, |&l| l as usize);
                    if len < 2 || len > o.len() {
                        break;
                    }
                    match (kind, len) {
                        (2, 4) => mss = Some(be16(o, 2)),
                        (3, 3) => scale = Some(o[2].min(14)),
                        _ => {}
                    }
                    o = &o[len..];
                }
            }
        }
        (mss, scale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATH: Path = Path {
        src_mac: [2, 0, 0, 0, 0, 1],
        dst_mac: [2, 0, 0, 0, 0, 2],
        src: Ipv4Addr::new(10, 0, 2, 2),
        dst: Ipv4Addr::new(10, 0, 2, 15),
    };

    fn transport_sum(frame: &[u8]) -> u16 {
        let ip = Ipv4::parse(&frame[ETH_LEN..]).unwrap();
        fold(pseudo_sum(ip.src, ip.dst, ip.proto, ip.payload.len()) + sum(ip.payload))
    }

    #[test]
    fn checksums_add_up() {
        for len in [0, 1, 2, 3, 7, 1000] {
            let data: Vec<u8> = (0..len).map(|i| i as u8 ^ 0xa5).collect();
            let head = TcpHead { src_port: 80, dst_port: 4000, seq: 7, ack: 9, flags: TCP_ACK, window: 100, options: &[] };
            let (a, b) = data.split_at(len / 2);
            let f = tcp(&PATH, &head, (a, b), 1, false);
            assert_eq!(fold(sum(&f[14..34])), 0xffff);
            assert_eq!(transport_sum(&f), 0xffff);
            assert_eq!(Tcp::parse(Ipv4::parse(&f[14..]).unwrap().payload).unwrap().payload, data);
            assert_eq!(transport_sum(&udp(&PATH, 53, 4000, &data, 1)[0]), 0xffff);
        }
    }

    #[test]
    fn large_datagrams_are_fragmented() {
        let frames = udp(&PATH, 53, 4000, &[7; 4000], 9);
        assert_eq!(frames.len(), 3);
        let mut whole = Vec::new();
        for (i, f) in frames.iter().enumerate() {
            assert!(f.len() <= 1514);
            assert_eq!((be16(f, 20) & 0x1fff) as usize * 8, whole.len());
            assert_eq!(be16(f, 20) & 0x2000 != 0, i < 2);
            whole.extend_from_slice(Ipv4::parse(&f[14..]).unwrap().payload);
        }
        assert_eq!(whole.len(), 4008);
    }

    #[test]
    fn syn_options_are_read_and_bad_ones_survived() {
        let mut t = Tcp { src_port: 0, dst_port: 0, seq: 0, ack: 0, flags: 0, window: 0, payload: &[], options: &[] };
        t.options = &[2, 4, 5, 0xb4, 4, 2, 1, 3, 3, 9, 0, 0];
        assert_eq!(t.syn_options(), (Some(1460), Some(9)));
        for bad in [&[2u8, 0, 0, 0][..], &[3, 200, 1, 1], &[8]] {
            t.options = bad;
            assert_eq!(t.syn_options(), (None, None));
        }
    }
}
