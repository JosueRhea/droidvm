//! Internet access for the guest without root or special entitlements.
//!
//! The guest sees a small network, 10.0.2.0/24, laid out like the Android emulator's: 10.0.2.2 is the Mac itself and
//! 10.0.2.3 answers DNS. Nothing is bridged. Each TCP connection of the guest ends here and is carried on by an
//! ordinary socket of this process, and datagrams go out through one socket per guest port. One thread owns all of it.

mod dns;
mod packet;
pub mod sys;
mod tcp;

use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub use packet::{Mac, ETHERTYPE_IPV4};
use packet::{be16, Ipv4, Path, Tcp, ETHERTYPE_ARP, ETH_LEN, PROTO_ICMP, PROTO_TCP, PROTO_UDP};
use sys::{Event, Filter, Queue};

/// The address a frame to everyone goes to.
pub const BROADCAST: Mac = [0xff; 6];
/// The router's own hardware address.
pub const ROUTER_MAC: Mac = [0x52, 0x55, 0x0a, 0x00, 0x02, 0x02];

const HOST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
const DNS: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);
/// The first guest network card gets this address, the next ones follow.
const FIRST_LEASE: u8 = 15;

const UDP_IDLE: Duration = Duration::from_secs(120);
const MAX_UDP: usize = 512;
const LOOKUP_TIME: Duration = Duration::from_secs(8);
const PING_TIME: Duration = Duration::from_secs(10);
/// How often timers are looked at while any run.
const TICK: Duration = Duration::from_millis(100);

/// The guest's network card, seen from the router.
pub trait Nic: Send + Sync {
    /// Hands the guest an Ethernet frame. With `segment` set it is one large TCP packet the guest may split up, its
    /// checksum left to complete.
    fn deliver(&self, frame: Vec<u8>, segment: Option<u16>);
    /// Whether `deliver` may be given large packets.
    fn takes_large(&self) -> bool;
}

enum Input {
    Attach(usize, Arc<dyn Nic>),
    Frame(usize, Vec<u8>),
}

struct Inbox {
    waiting: Mutex<Vec<Input>>,
    queue: Queue,
    cards: AtomicUsize,
}

impl Inbox {
    fn push(&self, input: Input) {
        let mut waiting = self.waiting.lock().unwrap();
        waiting.push(input);
        // Whoever fills an empty inbox wakes the router; it always empties it whole.
        if waiting.len() == 1 {
            drop(waiting);
            self.queue.wake();
        }
    }
}

/// The router. Cards hold a `Port` each to send frames into it.
pub struct Router {
    inbox: Arc<Inbox>,
}

/// One card's connection to the router.
#[derive(Clone)]
pub struct Port {
    inbox: Arc<Inbox>,
    card: usize,
}

impl Port {
    /// Takes an Ethernet frame from the guest.
    pub fn send(&self, frame: Vec<u8>) {
        self.inbox.push(Input::Frame(self.card, frame));
    }

    /// Sets where frames for the guest go.
    pub fn attach(&self, nic: Arc<dyn Nic>) {
        self.inbox.push(Input::Attach(self.card, nic));
    }
}

impl Router {
    pub fn start() -> io::Result<Self> {
        let inbox = Arc::new(Inbox { waiting: Mutex::default(), queue: Queue::new()?, cards: AtomicUsize::new(0) });
        let mut engine = Engine::new(inbox.clone());
        std::thread::Builder::new().name("network".into()).spawn(move || engine.run())?;
        Ok(Self { inbox })
    }

    pub fn port(&self) -> Port {
        Port { inbox: self.inbox.clone(), card: self.inbox.cards.fetch_add(1, Ordering::Relaxed) }
    }
}

/// What a kernel event belongs to. Packed into the event's user data.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Token(u64);

impl Token {
    const TCP: u64 = 0;
    const UDP: u64 = 1;
    const DNS: u64 = 2;
    const PING: u64 = 3;

    fn new(kind: u64, id: u64) -> Self {
        Self(kind << 60 | id)
    }

    fn split(self) -> (u64, u64) {
        (self.0 >> 60, self.0 & (1 << 60) - 1)
    }
}

/// The outside address of a TCP or UDP peer the guest asked for.
fn outside(ip: Ipv4Addr, port: u16) -> SocketAddr {
    let ip = if ip == HOST { Ipv4Addr::LOCALHOST } else { ip };
    SocketAddr::V4(SocketAddrV4::new(ip, port))
}

/// Whether an address can be reached through a socket at all.
fn routable(ip: Ipv4Addr) -> bool {
    let local = ip.octets()[..3] == HOST.octets()[..3];
    !(ip.is_multicast() || ip.is_broadcast() || ip.is_unspecified() || ip.is_loopback() || local && ip != HOST)
}

type Endpoint = (usize, Ipv4Addr, u16);

struct UdpFlow {
    guest: Endpoint,
    mac: Mac,
    socket: OwnedFd,
    used: Instant,
}

struct Lookup {
    query: dns::Query,
    card: usize,
    path: Path,
    port: u16,
    started: Instant,
}

struct Ping {
    card: usize,
    path: Path,
    sent: Instant,
}

/// Delivers finished packets to the cards.
struct Output {
    cards: HashMap<usize, Arc<dyn Nic>>,
    packet_id: u16,
}

impl Output {
    fn next_id(&mut self) -> u16 {
        self.packet_id = self.packet_id.wrapping_add(1);
        self.packet_id
    }

    fn send(&self, card: usize, frame: Vec<u8>, segment: Option<u16>) {
        if let Some(nic) = self.cards.get(&card) {
            nic.deliver(frame, segment);
        }
    }

    fn send_all(&self, card: usize, frames: Vec<Vec<u8>>) {
        for f in frames {
            self.send(card, f, None);
        }
    }

    fn takes_large(&self, card: usize) -> bool {
        self.cards.get(&card).is_some_and(|n| n.takes_large())
    }
}

struct Engine {
    inbox: Arc<Inbox>,
    out: Output,
    leases: Vec<Mac>,
    tcp: tcp::Table,
    udp: HashMap<u64, UdpFlow>,
    udp_ids: HashMap<Endpoint, u64>,
    lookups: HashMap<u64, Lookup>,
    ping_socket: Option<OwnedFd>,
    pings: HashMap<(Ipv4Addr, u16, u16), Ping>,
    next_id: u64,
    scratch: Vec<u8>,
}

impl Engine {
    fn new(inbox: Arc<Inbox>) -> Self {
        Self {
            inbox,
            out: Output { cards: HashMap::new(), packet_id: 0 },
            leases: Vec::new(),
            tcp: tcp::Table::new(),
            udp: HashMap::new(),
            udp_ids: HashMap::new(),
            lookups: HashMap::new(),
            ping_socket: None,
            pings: HashMap::new(),
            next_id: 0,
            scratch: vec![0; 256 * 1024],
        }
    }

    fn run(&mut self) {
        let inbox = self.inbox.clone();
        let mut events: Vec<Event> = Vec::new();
        let mut last_tick = Instant::now();
        loop {
            let wait = if self.tcp.is_busy() {
                Some(Duration::ZERO)
            } else if self.tcp.has_timers() || !self.lookups.is_empty() || !self.pings.is_empty() {
                Some(TICK)
            } else if !self.udp.is_empty() || !self.tcp.is_empty() {
                Some(Duration::from_secs(10))
            } else {
                None
            };
            inbox.queue.wait(&mut events, wait);

            let waiting = std::mem::take(&mut *inbox.waiting.lock().unwrap());
            for input in waiting {
                match input {
                    Input::Attach(card, nic) => {
                        self.out.cards.insert(card, nic);
                    }
                    Input::Frame(card, frame) => self.on_frame(card, &frame),
                }
            }
            for e in &events {
                self.on_event(e);
            }
            self.tcp.flush(&mut self.out, &mut self.scratch);

            let now = Instant::now();
            if now - last_tick >= TICK {
                last_tick = now;
                self.on_tick(now);
            }
        }
    }

    fn new_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn on_frame(&mut self, card: usize, f: &[u8]) {
        if f.len() < ETH_LEN {
            return;
        }
        let guest_mac: Mac = f[6..12].try_into().expect("six bytes");
        match be16(f, 12) {
            ETHERTYPE_ARP => self.on_arp(card, &f[ETH_LEN..]),
            ETHERTYPE_IPV4 => {
                let Some(ip) = Ipv4::parse(&f[ETH_LEN..]) else { return };
                // The way back to the sender.
                let path = Path { src_mac: ROUTER_MAC, dst_mac: guest_mac, src: ip.dst, dst: ip.src };
                match ip.proto {
                    _ if ip.fragmented => {}
                    PROTO_TCP => {
                        let Some(seg) = Tcp::parse(ip.payload) else { return };
                        let ok = routable(ip.dst);
                        let queue = &self.inbox.queue;
                        self.tcp.on_segment(card, path, &seg, ok, queue, &mut self.next_id, &mut self.out);
                    }
                    PROTO_UDP => self.on_udp(card, path, ip.payload),
                    PROTO_ICMP => self.on_icmp(card, path, ip.payload),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn on_arp(&mut self, card: usize, b: &[u8]) {
        if b.len() < 28 || be16(b, 6) != 1 {
            return;
        }
        let asked = packet::ip_at(b, 24);
        if asked == HOST || asked == DNS {
            let mac: Mac = b[8..14].try_into().expect("six bytes");
            let path = Path { src_mac: ROUTER_MAC, dst_mac: mac, src: asked, dst: packet::ip_at(b, 14) };
            self.out.send(card, packet::arp(&path, 2), None);
        }
    }

    fn on_udp(&mut self, card: usize, path: Path, b: &[u8]) {
        if b.len() < 8 {
            return;
        }
        let (from, to, len) = (be16(b, 0), be16(b, 2), be16(b, 4) as usize);
        let Some(data) = b.get(8..len.max(8)) else { return };
        if to == 67 {
            return self.on_dhcp(card, path.dst_mac, data);
        }
        if path.src == DNS {
            if to == 53 {
                self.on_question(card, path, from, data);
            }
            return;
        }
        if !routable(path.src) {
            return;
        }
        let guest = (card, path.dst, from);
        let id = match self.udp_ids.get(&guest) {
            Some(&id) => id,
            None => {
                let Ok(socket) = sys::udp_socket() else { return };
                let id = self.new_id();
                self.inbox.queue.watch(socket.as_raw_fd(), Token::new(Token::UDP, id).0, false);
                if self.udp.len() >= MAX_UDP {
                    let oldest = self.udp.iter().min_by_key(|(_, f)| f.used).map(|(&id, _)| id);
                    oldest.into_iter().for_each(|id| self.forget_udp(id));
                }
                self.udp.insert(id, UdpFlow { guest, mac: path.dst_mac, socket, used: Instant::now() });
                self.udp_ids.insert(guest, id);
                id
            }
        };
        let flow = self.udp.get_mut(&id).expect("both maps agree");
        flow.used = Instant::now();
        sys::send_to(&flow.socket, data, &outside(path.src, to));
    }

    fn forget_udp(&mut self, id: u64) {
        if let Some(f) = self.udp.remove(&id) {
            self.udp_ids.remove(&f.guest);
        }
    }

    fn on_question(&mut self, card: usize, path: Path, port: u16, message: &[u8]) {
        match dns::Query::start(message) {
            dns::Started::Running(query) => {
                let id = self.new_id();
                self.inbox.queue.watch(query.fd(), Token::new(Token::DNS, id).0, false);
                self.lookups.insert(id, Lookup { query, card, path, port, started: Instant::now() });
            }
            dns::Started::Answer(reply) => {
                let id = self.out.next_id();
                self.out.send_all(card, packet::udp(&path, 53, port, &reply, id));
            }
            dns::Started::Ignored => {}
        }
    }

    fn on_icmp(&mut self, card: usize, path: Path, b: &[u8]) {
        if b.len() < 8 || b[0] != 8 {
            return;
        }
        if path.src == HOST || path.src == DNS {
            let mut reply = b.to_vec();
            reply[0] = 0;
            let id = self.out.next_id();
            return self.out.send_all(card, packet::icmp(&path, reply, id));
        }
        if !routable(path.src) {
            return;
        }
        if self.ping_socket.is_none() {
            let Ok(s) = sys::ping_socket() else { return };
            self.inbox.queue.watch(s.as_raw_fd(), Token::new(Token::PING, 0).0, false);
            self.ping_socket = Some(s);
        }
        self.pings.insert((path.src, be16(b, 4), be16(b, 6)), Ping { card, path, sent: Instant::now() });
        sys::send_to(self.ping_socket.as_ref().expect("just made"), b, &outside(path.src, 0));
    }

    fn on_event(&mut self, e: &Event) {
        let (kind, id) = Token(e.token).split();
        match kind {
            Token::TCP => self.tcp.on_event(id, e.filter == Filter::Write, &self.inbox.queue, &mut self.out),
            Token::UDP => {
                let Some(flow) = self.udp.get_mut(&id) else { return };
                while let Some((n, SocketAddr::V4(from))) = sys::recv_from(&flow.socket, &mut self.scratch) {
                    flow.used = Instant::now();
                    let src = if from.ip().is_loopback() { HOST } else { *from.ip() };
                    let (card, dst, port) = flow.guest;
                    let path = Path { src_mac: ROUTER_MAC, dst_mac: flow.mac, src, dst };
                    let id = self.out.next_id();
                    self.out.send_all(card, packet::udp(&path, from.port(), port, &self.scratch[..n], id));
                }
            }
            Token::DNS => {
                let Some(l) = self.lookups.get_mut(&id) else { return };
                if let Some(reply) = l.query.advance() {
                    self.answer(id, &reply);
                }
            }
            Token::PING => {
                let Some(s) = &self.ping_socket else { return };
                while let Some((n, SocketAddr::V4(from))) = sys::recv_from(s, &mut self.scratch) {
                    // macOS puts the IP header in front.
                    let Some(ip) = Ipv4::parse_received(&self.scratch[..n]) else { continue };
                    if ip.len() < 8 || ip[0] != 0 {
                        continue;
                    }
                    if let Some(p) = self.pings.remove(&(*from.ip(), be16(ip, 4), be16(ip, 6))) {
                        let id = self.out.next_id();
                        self.out.send_all(p.card, packet::icmp(&p.path, ip.to_vec(), id));
                    }
                }
            }
            _ => {}
        }
    }

    fn answer(&mut self, id: u64, reply: &[u8]) {
        if let Some(l) = self.lookups.remove(&id) {
            let id = self.out.next_id();
            self.out.send_all(l.card, packet::udp(&l.path, 53, l.port, reply, id));
        }
    }

    fn on_tick(&mut self, now: Instant) {
        self.tcp.on_tick(now, &mut self.out, &mut self.scratch);
        let late: Vec<u64> = self.lookups.iter().filter(|(_, l)| now - l.started > LOOKUP_TIME).map(|(&id, _)| id).collect();
        for id in late {
            let reply = self.lookups[&id].query.give_up();
            self.answer(id, &reply);
        }
        self.pings.retain(|_, p| now - p.sent < PING_TIME);
        let idle: Vec<u64> = self.udp.iter().filter(|(_, f)| now - f.used > UDP_IDLE).map(|(&id, _)| id).collect();
        idle.into_iter().for_each(|id| self.forget_udp(id));
    }

    fn on_dhcp(&mut self, card: usize, mac: Mac, m: &[u8]) {
        const COOKIE: [u8; 4] = [99, 130, 83, 99];
        if m.len() < 241 || m[0] != 1 || m[236..240] != COOKIE {
            return;
        }
        let (mut kind, mut wanted, mut o) = (0, None, &m[240..]);
        while let [code, rest @ ..] = o {
            match code {
                255 => break,
                0 => o = rest,
                _ => {
                    let Some(&len) = rest.first() else { break };
                    let Some(v) = rest.get(1..1 + len as usize) else { break };
                    match (code, v.len()) {
                        (53, 1) => kind = v[0],
                        (50, 4) => wanted = Some(packet::ip_at(v, 0)),
                        _ => {}
                    }
                    o = &rest[1 + len as usize..];
                }
            }
        }
        let current = packet::ip_at(m, 12);
        let place = self.leases.iter().position(|l| *l == mac).unwrap_or_else(|| {
            self.leases.push(mac);
            self.leases.len() - 1
        });
        let lease = Ipv4Addr::new(10, 0, 2, FIRST_LEASE + (place % 200) as u8);
        let wanted = wanted.or((!current.is_unspecified()).then_some(current));
        let answer = match kind {
            1 => 2,                                       // discover: offer
            3 if wanted.is_some_and(|w| w != lease) => 6, // request for another address: refuse
            3 | 8 => 5,                                   // request or inform: acknowledge
            _ => return,
        };
        let mut r = m[..240].to_vec();
        r[0] = 2;
        r[8..12].fill(0); // seconds and flags; the flags are put back below
        r[10..12].copy_from_slice(&m[10..12]);
        if answer != 6 {
            r[16..20].copy_from_slice(&lease.octets());
        }
        r[20..24].copy_from_slice(&HOST.octets());
        r[44..236].fill(0);
        r.extend_from_slice(&[53, 1, answer, 54, 4]);
        r.extend_from_slice(&HOST.octets());
        if answer != 6 {
            r.extend_from_slice(&[51, 4]);
            r.extend_from_slice(&86_400u32.to_be_bytes());
            r.extend_from_slice(&[1, 4, 255, 255, 255, 0, 28, 4, 10, 0, 2, 255, 3, 4]);
            r.extend_from_slice(&HOST.octets());
            r.extend_from_slice(&[6, 4]);
            r.extend_from_slice(&DNS.octets());
        }
        r.push(255);
        r.resize(r.len().max(300), 0);
        let everyone = answer == 6 || m[10] & 0x80 != 0;
        let (dst_mac, dst) = if everyone { (BROADCAST, Ipv4Addr::BROADCAST) } else { (mac, lease) };
        let id = self.out.next_id();
        self.out.send_all(card, packet::udp(&Path { src_mac: ROUTER_MAC, dst_mac, src: HOST, dst }, 67, 68, &r, id));
    }
}

#[cfg(test)]
mod tests;
