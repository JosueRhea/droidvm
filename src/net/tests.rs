use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, UdpSocket};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

use super::packet::*;
use super::*;

const GUEST_MAC: Mac = [2, 0, 0, 0, 0, 9];
const GUEST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);

struct Card {
    to_guest: Mutex<Sender<(Vec<u8>, Option<u16>)>>,
    large: bool,
}

impl Nic for Card {
    fn deliver(&self, frame: Vec<u8>, segment: Option<u16>) {
        let _ = self.to_guest.lock().unwrap().send((frame, segment));
    }
    fn takes_large(&self) -> bool {
        self.large
    }
}

struct Guest {
    port: Port,
    inbox: Receiver<(Vec<u8>, Option<u16>)>,
}

impl Guest {
    fn new(large: bool) -> Self {
        let (tx, inbox) = channel();
        let port = Router::start().unwrap().port();
        port.attach(Arc::new(Card { to_guest: Mutex::new(tx), large }));
        Self { port, inbox }
    }

    fn frame(&self) -> Vec<u8> {
        self.inbox.recv_timeout(Duration::from_secs(5)).expect("a frame").0
    }

    fn send_all(&self, frames: Vec<Vec<u8>>) {
        frames.into_iter().for_each(|f| self.port.send(f));
    }
}

fn path(dst: Ipv4Addr) -> Path {
    Path { src_mac: GUEST_MAC, dst_mac: ROUTER_MAC, src: GUEST, dst }
}

/// The guest's end of one TCP connection.
struct Conn<'a> {
    guest: &'a Guest,
    to: u16,
    seq: u32,
    ack: u32,
    window: u16,
}

impl<'a> Conn<'a> {
    fn send(&self, flags: u8, data: &[u8], options: &[u8]) {
        let h = TcpHead { src_port: 40000, dst_port: self.to, seq: self.seq, ack: self.ack, flags, window: self.window, options };
        self.guest.port.send(tcp(&path(HOST), &h, (data, &[]), 1, false));
    }

    fn open(guest: &'a Guest, to: u16) -> Self {
        let mut c = Self { guest, to, seq: 1000, ack: 0, window: 0xffff };
        c.send(TCP_SYN, &[], &[2, 4, 5, 0xb4, 1, 3, 3, 4]);
        let f = guest.frame();
        let ip = Ipv4::parse(&f[ETH_LEN..]).unwrap();
        let t = Tcp::parse(ip.payload).unwrap();
        assert_eq!((t.flags, t.ack), (TCP_SYN | TCP_ACK, 1001));
        assert_eq!(t.syn_options(), (Some(1460), Some(7)));
        (c.seq, c.ack) = (1001, t.seq.wrapping_add(1));
        c.send(TCP_ACK, &[], &[]);
        c
    }

    /// Receives until the server ends the stream, dropping the packets `lose` picks. Returns the data.
    fn receive(&mut self, mut lose: impl FnMut(usize) -> bool) -> Vec<u8> {
        let (mut data, mut n) = (Vec::new(), 0);
        loop {
            let (f, segment) = self.guest.inbox.recv_timeout(Duration::from_secs(5)).expect("more data");
            let ip = Ipv4::parse(&f[ETH_LEN..]).unwrap();
            let t = Tcp::parse(ip.payload).unwrap();
            assert!(!t.has(TCP_RST));
            assert!(segment.is_some() || f.len() <= 1514);
            n += 1;
            if lose(n) {
                continue;
            }
            if t.seq == self.ack {
                data.extend_from_slice(t.payload);
                self.ack = self.ack.wrapping_add(t.payload.len() as u32 + t.has(TCP_FIN) as u32);
            }
            self.send(TCP_ACK, &[], &[]);
            if t.has(TCP_FIN) && self.ack == t.seq.wrapping_add(t.payload.len() as u32 + 1) {
                return data;
            }
        }
    }
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len as u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect()
}

fn download(large: bool, lose: impl FnMut(usize) -> bool) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let to = server.local_addr().unwrap().port();
    let sent = pattern(3_000_000);
    let body = sent.clone();
    let t = std::thread::spawn(move || {
        let (mut s, _) = server.accept().unwrap();
        s.write_all(&body).unwrap();
        s.shutdown(Shutdown::Write).unwrap();
        let mut rest = Vec::new();
        s.read_to_end(&mut rest).unwrap();
        rest
    });
    let guest = Guest::new(large);
    let mut c = Conn::open(&guest, to);
    let got = c.receive(lose);
    assert!(got == sent, "{} of {} bytes", got.len(), sent.len());
    // The guest may still talk after the server is done.
    c.send(TCP_ACK | TCP_PSH, b"bye", &[]);
    c.seq += 3;
    c.send(TCP_ACK | TCP_FIN, &[], &[]);
    assert_eq!(t.join().unwrap(), b"bye");
}

#[test]
fn downloads_arrive_whole() {
    download(false, |_| false);
    download(true, |_| false);
}

#[test]
fn lost_packets_are_sent_again() {
    download(false, |n| n % 97 == 5);
    download(true, |n| n == 2 || n == 9 || n == 10);
}

#[test]
fn uploads_arrive_whole_and_wait_for_a_slow_server() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let to = server.local_addr().unwrap().port();
    let t = std::thread::spawn(move || {
        let (mut s, _) = server.accept().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let mut all = Vec::new();
        s.read_to_end(&mut all).unwrap();
        all
    });
    let guest = Guest::new(false);
    let mut c = Conn::open(&guest, to);
    let data = pattern(12_000_000);
    let (mut at, mut limit, mut confirmed) = (0usize, 0xffffusize, 0usize);
    while confirmed < data.len() {
        while at < data.len().min(limit) {
            let n = 1400.min(data.len().min(limit) - at);
            c.send(TCP_ACK, &data[at..at + n], &[]);
            (at, c.seq) = (at + n, c.seq + n as u32);
        }
        let f = guest.frame();
        let t = Tcp::parse(Ipv4::parse(&f[ETH_LEN..]).unwrap().payload).unwrap();
        confirmed = confirmed.max(t.ack.wrapping_sub(1001) as usize);
        limit = limit.max(confirmed + ((t.window as usize) << 7));
    }
    c.send(TCP_ACK | TCP_FIN, &[], &[]);
    assert!(t.join().unwrap() == data);
}

#[test]
fn a_paused_reader_gets_the_rest_later() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let to = server.local_addr().unwrap().port();
    let t = std::thread::spawn(move || server.accept().unwrap().0.write_all(&pattern(50_000)).unwrap());
    let guest = Guest::new(false);
    let mut c = Conn::open(&guest, to);
    c.window = 0;
    c.send(TCP_ACK, &[], &[]);
    std::thread::sleep(Duration::from_millis(900));
    while guest.inbox.try_recv().is_ok() {}
    c.window = 0xffff;
    c.send(TCP_ACK, &[], &[]);
    assert!(c.receive(|_| false) == pattern(50_000));
    t.join().unwrap();
}

#[test]
fn closed_ports_are_refused_and_ipv6_only_servers_found() {
    let guest = Guest::new(false);
    let free = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let c = Conn { guest: &guest, to: free, seq: 5, ack: 0, window: 100 };
    c.send(TCP_SYN, &[], &[]);
    let f = guest.frame();
    let t = Tcp::parse(Ipv4::parse(&f[ETH_LEN..]).unwrap().payload).unwrap();
    assert!(t.has(TCP_RST) && t.ack == 6);

    let v6 = TcpListener::bind("[::1]:0").unwrap();
    let to = v6.local_addr().unwrap().port();
    let t = std::thread::spawn(move || v6.accept().unwrap().0.write_all(b"six").unwrap());
    assert_eq!(Conn::open(&guest, to).receive(|_| false), b"six");
    t.join().unwrap();
}

#[test]
fn datagrams_go_both_ways() {
    let server = UdpSocket::bind("127.0.0.1:0").unwrap();
    let to = server.local_addr().unwrap().port();
    let guest = Guest::new(false);
    guest.send_all(udp(&path(HOST), 5000, to, b"ping", 1));
    let mut buf = [0; 100];
    let (n, from) = server.recv_from(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"ping");
    server.send_to(b"pong", from).unwrap();
    let f = guest.frame();
    let ip = Ipv4::parse(&f[ETH_LEN..]).unwrap();
    assert_eq!((ip.src, ip.dst, be16(ip.payload, 0), be16(ip.payload, 2)), (HOST, GUEST, to, 5000));
    assert_eq!(&ip.payload[8..], b"pong");
}

#[test]
fn dhcp_arp_ping_and_dns_answer() {
    let guest = Guest::new(false);
    let dhcp = |kind: u8, wanted: Option<Ipv4Addr>| {
        let mut m = vec![0; 240];
        m[..4].copy_from_slice(&[1, 1, 6, 0]);
        m[28..34].copy_from_slice(&GUEST_MAC);
        m[236..].copy_from_slice(&[99, 130, 83, 99]);
        m.extend_from_slice(&[53, 1, kind]);
        if let Some(ip) = wanted {
            m.extend_from_slice(&[50, 4]);
            m.extend_from_slice(&ip.octets());
        }
        m.push(255);
        let mut p = path(Ipv4Addr::BROADCAST);
        p.src = Ipv4Addr::UNSPECIFIED;
        guest.send_all(udp(&p, 68, 67, &m, 1));
        let f = guest.frame();
        let m = Ipv4::parse(&f[ETH_LEN..]).unwrap().payload[8..].to_vec();
        (m[242], ip_at(&m, 16))
    };
    assert_eq!(dhcp(1, None), (2, GUEST));
    assert_eq!(dhcp(3, Some(GUEST)), (5, GUEST));
    assert_eq!(dhcp(3, Some(Ipv4Addr::new(192, 168, 1, 5))).0, 6);

    // The guest checks that nobody else has its address, and nobody may claim to.
    guest.port.send(arp(&path(GUEST), 1));
    guest.port.send(arp(&path(HOST), 1));
    let f = guest.frame();
    assert_eq!((be16(&f, 20), ip_at(&f, 28)), (2, HOST));

    guest.send_all(icmp(&path(DNS), vec![8, 0, 0, 0, 0, 7, 0, 1, 42], 1));
    let f = guest.frame();
    let ip = Ipv4::parse(&f[ETH_LEN..]).unwrap();
    assert_eq!((ip.src, ip.payload[0], ip.payload[8]), (DNS, 0, 42));

    let mut q = vec![1, 2, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 9];
    q.extend_from_slice(b"localhost\0\0\x01\0\x01");
    guest.send_all(udp(&path(DNS), 5353, 53, &q, 1));
    let f = guest.frame();
    assert_eq!(f[f.len() - 4..], [127, 0, 0, 1]);
}
