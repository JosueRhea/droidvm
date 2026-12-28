//! The guest's TCP connections, each paired with a socket on the Mac.
//!
//! The link to the guest loses nothing in normal operation, so this side is simple: no congestion control, and what
//! does go missing is resent from the oldest unacknowledged byte.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::{AsRawFd, OwnedFd};
use std::time::{Duration, Instant};

use super::packet::{self, Path, Tcp, TcpHead, TCP_ACK, TCP_FIN, TCP_PSH, TCP_RST, TCP_SYN};
use super::sys::{self, Queue};
use super::{outside, Output, Token, HOST};

/// How much is read ahead for the guest, and accepted from it, per connection.
const BUFFER: usize = 2 * 1024 * 1024;
/// Our window scale: windows are announced in units of 128 bytes.
const SCALE: u8 = 7;
/// The most payload in one large packet, leaving room for headers in 64 KB.
const LARGE: usize = 62 * 1024;
const FIRST_RESEND: Duration = Duration::from_millis(300);
const LAST_RESEND: Duration = Duration::from_secs(10);
/// A guest that stays silent through this many resends is gone.
const MAX_RESENDS: u32 = 12;
/// How long a connection the guest has finished may stay silent.
const HALF_OPEN: Duration = Duration::from_secs(120);
/// What one connection may move before the others get a turn.
const TURN: usize = 1024 * 1024;

type Key = (usize, Ipv4Addr, u16, Ipv4Addr, u16);

#[derive(PartialEq, Clone, Copy, Debug)]
enum Phase {
    /// The Mac's socket is still connecting; the guest has not been answered.
    Connecting,
    /// The guest was told yes and has to confirm.
    Answered,
    Open,
}

struct Flow {
    key: Key,
    path: Path,
    socket: OwnedFd,
    phase: Phase,
    /// The guest's largest segment and window scale.
    mss: u16,
    scale: Option<u8>,

    /// Next byte expected from the guest.
    rcv_nxt: u32,
    /// Oldest byte the guest has not confirmed; `to_guest` starts here once open.
    snd_una: u32,
    snd_nxt: u32,
    /// The end of what was ever sent; `snd_nxt` falls behind it while resending.
    snd_max: u32,
    snd_wnd: usize,
    to_guest: VecDeque<u8>,
    to_host: VecDeque<u8>,

    readable: bool,
    writable: bool,
    host_done: bool,
    guest_done: bool,
    fin_sent: bool,
    fin_confirmed: bool,
    host_told: bool,

    ack_due: bool,
    /// Free space last announced to the guest.
    announced: usize,
    duplicates: u32,
    resend_at: Option<Instant>,
    resends: u32,
    /// Resends since the guest last said anything.
    unanswered: u32,
    tried_v6: bool,
    active: Instant,
}

/// What to do with a flow after working on it.
#[derive(PartialEq)]
enum Next {
    Keep,
    /// More to move, but others go first.
    Again,
    Close,
    Reset,
}

impl Flow {
    fn port(&self) -> u16 {
        self.key.4
    }

    fn free(&self) -> usize {
        BUFFER - self.to_host.len().min(BUFFER)
    }

    fn window(&mut self) -> u16 {
        self.announced = self.free();
        let shift = if self.scale.is_some() { SCALE } else { 0 };
        (self.announced >> shift).min(0xffff) as u16
    }

    fn send(&mut self, out: &mut Output, seq: u32, flags: u8, range: std::ops::Range<usize>) {
        let head = TcpHead {
            src_port: self.port(),
            dst_port: self.key.2,
            seq,
            ack: self.rcv_nxt,
            flags,
            window: self.window(),
            options: &[],
        };
        let (a, b) = self.to_guest.as_slices();
        let split = a.len();
        let first = &a[range.start.min(split)..range.end.min(split)];
        let second = &b[range.start.max(split) - split..range.end.max(split) - split];
        let large = range.len() > self.mss as usize;
        let frame = packet::tcp(&self.path, &head, (first, second), out.next_id(), large);
        out.send(self.key.0, frame, large.then_some(self.mss));
        self.ack_due = false;
    }

    fn answer_syn(&mut self, out: &mut Output) {
        let mut options = vec![2, 4, 5, 0xb4]; // largest segment: 1460
        if self.scale.is_some() {
            options.extend_from_slice(&[1, 3, 3, SCALE]);
        }
        self.announced = BUFFER;
        let head = TcpHead {
            src_port: self.port(),
            dst_port: self.key.2,
            seq: self.snd_una,
            ack: self.rcv_nxt,
            flags: TCP_SYN | TCP_ACK,
            window: 0xffff,
            options: &options,
        };
        let frame = packet::tcp(&self.path, &head, (&[], &[]), out.next_id(), false);
        out.send(self.key.0, frame, None);
        self.advance(1);
        self.start_timer();
    }

    /// Notes `n` more sequence numbers as sent.
    fn advance(&mut self, n: u32) {
        self.snd_nxt = self.snd_nxt.wrapping_add(n);
        if self.snd_nxt.wrapping_sub(self.snd_max) as i32 > 0 {
            self.snd_max = self.snd_nxt;
        }
    }

    fn start_timer(&mut self) {
        let wait = (FIRST_RESEND * 2u32.pow(self.resends.min(6))).min(LAST_RESEND);
        self.resend_at = Some(Instant::now() + wait);
    }

    /// Goes back to the oldest unconfirmed byte.
    fn rewind(&mut self) {
        self.snd_nxt = self.snd_una;
        self.fin_sent = false;
    }

    fn on_segment(&mut self, seg: &Tcp, out: &mut Output) {
        self.unanswered = 0;
        self.active = Instant::now();
        if seg.has(TCP_SYN) {
            // The guest did not hear the answer yet.
            if self.phase == Phase::Answered {
                self.snd_nxt = self.snd_una;
                self.answer_syn(out);
            }
            return;
        }
        if !seg.has(TCP_ACK) || self.phase == Phase::Connecting {
            return;
        }
        if self.phase == Phase::Answered {
            if seg.ack != self.snd_nxt {
                return;
            }
            self.phase = Phase::Open;
            self.snd_una = seg.ack;
            self.resend_at = None;
            self.resends = 0;
        }

        let window = (seg.window as usize) << self.scale.unwrap_or(0);
        let confirmed = seg.ack.wrapping_sub(self.snd_una) as usize;
        let in_flight = self.snd_nxt.wrapping_sub(self.snd_una) as usize;
        // After going back to resend, the guest may still confirm bytes from before that.
        let sent = self.snd_max.wrapping_sub(self.snd_una) as usize;
        if confirmed > 0 && confirmed <= sent {
            let data = confirmed.min(self.to_guest.len());
            self.fin_confirmed |= confirmed > data;
            self.to_guest.drain(..data);
            self.snd_una = seg.ack;
            if confirmed > in_flight {
                self.snd_nxt = seg.ack;
                self.fin_sent |= self.fin_confirmed;
            }
            self.duplicates = 0;
            self.resends = 0;
            self.resend_at = None;
            if self.snd_nxt != self.snd_una {
                self.start_timer();
            }
        } else if confirmed == 0 && in_flight > 0 && seg.payload.is_empty() && window == self.snd_wnd && !seg.has(TCP_FIN) {
            self.duplicates += 1;
            if self.duplicates == 3 {
                self.rewind();
            }
        }
        self.snd_wnd = window;

        let skip = self.rcv_nxt.wrapping_sub(seg.seq) as usize;
        if skip <= seg.payload.len() {
            let fresh = &seg.payload[skip..];
            let taken = fresh.len().min(self.free());
            if taken > 0 {
                if !self.host_told {
                    self.to_host.extend(&fresh[..taken]);
                }
                self.rcv_nxt = self.rcv_nxt.wrapping_add(taken as u32);
                self.ack_due = true;
            }
            if taken < seg.payload.len() {
                self.ack_due = true;
            }
            if seg.has(TCP_FIN) && taken == fresh.len() && !self.guest_done {
                self.guest_done = true;
                self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
                self.ack_due = true;
            }
        } else {
            // Out of order, a repeat, or a keep-alive: say what is expected.
            self.ack_due = true;
        }
    }

    /// Moves data both ways as far as it goes.
    fn pump(&mut self, out: &mut Output, scratch: &mut [u8]) -> Next {
        if self.phase != Phase::Open {
            return Next::Keep;
        }
        while self.writable && !self.to_host.is_empty() {
            match sys::write(&self.socket, self.to_host.as_slices().0) {
                Ok(n) => drop(self.to_host.drain(..n)),
                Err(e) if e.kind() == ErrorKind::WouldBlock => self.writable = false,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => return Next::Reset,
            }
        }
        if self.guest_done && self.to_host.is_empty() && !self.host_told {
            sys::finish_writing(&self.socket);
            self.host_told = true;
        }
        // A guest that was told to wait has to hear when there is room again.
        self.ack_due |= self.announced < BUFFER / 4 && self.free() >= BUFFER / 2;

        let large = if out.takes_large(self.key.0) { LARGE } else { 0 };
        let most = large.max(self.mss as usize);
        let mut moved = 0;
        loop {
            while self.readable && self.to_guest.len() < BUFFER && moved < TURN {
                match sys::read(&self.socket, scratch) {
                    Ok(0) => {
                        self.host_done = true;
                        self.readable = false;
                    }
                    Ok(n) => {
                        self.active = Instant::now();
                        self.to_guest.extend(&scratch[..n]);
                        moved += n;
                        if self.to_guest.len() >= most * 4 {
                            break;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => self.readable = false,
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(_) => return Next::Reset,
                }
            }
            let sent_before = self.snd_nxt;
            self.fill_window(out, most);
            if !self.readable || moved >= TURN || self.snd_nxt == sent_before {
                break;
            }
        }
        if self.ack_due {
            self.send(out, self.snd_nxt, TCP_ACK, 0..0);
        }
        if self.fin_confirmed && self.guest_done && self.host_told {
            return Next::Close;
        }
        let blocked = self.snd_nxt.wrapping_sub(self.snd_una) as usize >= self.snd_wnd;
        if self.readable && moved >= TURN && !blocked {
            Next::Again
        } else {
            Next::Keep
        }
    }

    /// Sends what the guest's window allows.
    fn fill_window(&mut self, out: &mut Output, most: usize) {
        while !self.fin_sent {
            let at = self.snd_nxt.wrapping_sub(self.snd_una) as usize;
            let left = self.to_guest.len() - at.min(self.to_guest.len());
            if left == 0 {
                if self.host_done {
                    self.send(out, self.snd_nxt, TCP_FIN | TCP_ACK, 0..0);
                    self.advance(1);
                    self.fin_sent = true;
                    self.resend_at.is_none().then(|| self.start_timer());
                }
                return;
            }
            let n = left.min(most).min(self.snd_wnd.saturating_sub(at));
            if n == 0 {
                // Full. The timer later sends a byte to ask whether that is still so.
                self.resend_at.is_none().then(|| self.start_timer());
                return;
            }
            let push = if n == left { TCP_PSH } else { 0 };
            self.send(out, self.snd_nxt, TCP_ACK | push, at..at + n);
            self.advance(n as u32);
            self.resend_at.is_none().then(|| self.start_timer());
        }
    }

    fn on_timer(&mut self, out: &mut Output) -> Next {
        self.resends += 1;
        self.unanswered += 1;
        if self.unanswered > MAX_RESENDS {
            return Next::Reset;
        }
        match self.phase {
            Phase::Connecting => self.resend_at = None,
            Phase::Answered => {
                self.snd_nxt = self.snd_una;
                self.answer_syn(out);
            }
            Phase::Open => {
                self.rewind();
                if self.snd_wnd == 0 && !self.to_guest.is_empty() {
                    // The guest is expected to refuse this byte and announce its window.
                    self.send(out, self.snd_una, TCP_ACK, 0..1);
                    self.advance(1);
                    self.snd_nxt = self.snd_una;
                }
                self.start_timer();
            }
        }
        Next::Keep
    }
}

pub struct Table {
    flows: HashMap<u64, Flow>,
    ids: HashMap<Key, u64>,
    /// Flows to pump before waiting again.
    busy: HashSet<u64>,
}

impl Table {
    pub fn new() -> Self {
        Self { flows: HashMap::new(), ids: HashMap::new(), busy: HashSet::new() }
    }

    pub fn has_timers(&self) -> bool {
        self.flows.values().any(|f| f.resend_at.is_some())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_segment(
        &mut self, card: usize, path: Path, seg: &Tcp, reachable: bool, queue: &Queue, ids: &mut u64, out: &mut Output,
    ) {
        let key = (card, path.dst, seg.src_port, path.src, seg.dst_port);
        if let Some(&id) = self.ids.get(&key) {
            let f = self.flows.get_mut(&id).expect("both maps agree");
            if seg.has(TCP_RST) {
                return self.close(id, true);
            }
            // The guest may reuse a port before this side is done with the last connection on it.
            let fresh = seg.has(TCP_SYN) && !seg.has(TCP_ACK) && seg.seq.wrapping_add(1) != f.rcv_nxt;
            if !fresh {
                f.on_segment(seg, out);
                self.busy.insert(id);
                return;
            }
            self.close(id, true);
        }
        if seg.has(TCP_RST) {
            return;
        }
        let socket = (seg.has(TCP_SYN) && !seg.has(TCP_ACK) && reachable).then(|| sys::connect(&outside(path.src, seg.dst_port)));
        let Some(Ok(socket)) = socket else {
            return refuse(card, &path, seg, out);
        };
        *ids += 1;
        let id = *ids;
        queue.watch(socket.as_raw_fd(), Token::new(Token::TCP, id).0, true);
        let (mss, scale) = seg.syn_options();
        let start = std::hash::BuildHasher::hash_one(&std::hash::RandomState::new(), id) as u32;
        let flow = Flow {
            key,
            path,
            socket,
            phase: Phase::Connecting,
            mss: mss.unwrap_or(536).clamp(536, 1460),
            scale,
            rcv_nxt: seg.seq.wrapping_add(1),
            snd_una: start,
            snd_nxt: start,
            snd_max: start,
            snd_wnd: seg.window as usize,
            to_guest: VecDeque::new(),
            to_host: VecDeque::new(),
            readable: false,
            writable: false,
            host_done: false,
            guest_done: false,
            fin_sent: false,
            fin_confirmed: false,
            host_told: false,
            ack_due: false,
            announced: BUFFER,
            duplicates: 0,
            resend_at: None,
            resends: 0,
            unanswered: 0,
            tried_v6: false,
            active: Instant::now(),
        };
        self.flows.insert(id, flow);
        self.ids.insert(key, id);
    }

    pub fn on_event(&mut self, id: u64, write: bool, queue: &Queue, out: &mut Output) {
        let Some(f) = self.flows.get_mut(&id) else { return };
        if write {
            f.writable = true;
        } else {
            f.readable = true;
        }
        if f.phase == Phase::Connecting {
            match sys::connect_result(&f.socket) {
                Ok(true) => {
                    f.phase = Phase::Answered;
                    f.answer_syn(out);
                }
                Ok(false) => {}
                Err(e) => {
                    // Servers on "localhost" often listen on IPv6 only.
                    let again = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), f.port());
                    let v6 = (e.kind() == ErrorKind::ConnectionRefused && f.path.src == HOST && !f.tried_v6)
                        .then(|| sys::connect(&again).ok())
                        .flatten();
                    match v6 {
                        Some(socket) => {
                            queue.watch(socket.as_raw_fd(), Token::new(Token::TCP, id).0, true);
                            f.socket = socket;
                            f.tried_v6 = true;
                            (f.readable, f.writable) = (false, false);
                        }
                        None => self.reset(id, out),
                    }
                    return;
                }
            }
        }
        self.busy.insert(id);
    }

    /// Pumps every flow something happened to.
    pub fn flush(&mut self, out: &mut Output, scratch: &mut [u8]) {
        // One round each. Whoever has more to move stays busy, and `is_busy` keeps the router from sleeping.
        let turn: Vec<u64> = self.busy.drain().collect();
        for id in turn {
            if self.step(id, out, scratch) {
                self.busy.insert(id);
            }
        }
    }

    pub fn is_busy(&self) -> bool {
        !self.busy.is_empty()
    }

    fn step(&mut self, id: u64, out: &mut Output, scratch: &mut [u8]) -> bool {
        let Some(f) = self.flows.get_mut(&id) else { return false };
        match f.pump(out, scratch) {
            Next::Keep => return false,
            Next::Again => return true,
            Next::Close => self.close(id, false),
            Next::Reset => self.reset(id, out),
        }
        false
    }

    pub fn on_tick(&mut self, now: Instant, out: &mut Output, scratch: &mut [u8]) {
        let due: Vec<u64> = self.flows.iter().filter(|(_, f)| f.resend_at.is_some_and(|t| t <= now)).map(|(&id, _)| id).collect();
        for id in due {
            match self.flows.get_mut(&id).map(|f| f.on_timer(out)) {
                Some(Next::Reset) => self.reset(id, out),
                _ => {
                    self.busy.insert(id);
                }
            }
        }
        // A guest that hung up does not wait for ever for a server that never does.
        let stale = |f: &Flow| f.guest_done && now - f.active > HALF_OPEN;
        let gone: Vec<u64> = self.flows.iter().filter(|(_, f)| stale(f)).map(|(&id, _)| id).collect();
        gone.into_iter().for_each(|id| self.reset(id, out));
        self.flush(out, scratch);
    }

    pub fn is_empty(&self) -> bool {
        self.flows.is_empty()
    }

    /// Ends the connection on both sides with an error.
    fn reset(&mut self, id: u64, out: &mut Output) {
        if let Some(f) = self.flows.get_mut(&id) {
            f.to_guest.clear();
            f.send(out, f.snd_nxt, TCP_RST | TCP_ACK, 0..0);
        }
        self.close(id, true);
    }

    fn close(&mut self, id: u64, abruptly: bool) {
        if let Some(f) = self.flows.remove(&id) {
            self.ids.remove(&f.key);
            self.busy.remove(&id);
            if abruptly {
                sys::reset_on_close(&f.socket);
            }
        }
    }
}

/// Tells the guest that nothing answers there.
fn refuse(card: usize, path: &Path, seg: &Tcp, out: &mut Output) {
    let used = seg.payload.len() as u32 + seg.has(TCP_SYN) as u32 + seg.has(TCP_FIN) as u32;
    let (seq, ack, flags) = match seg.has(TCP_ACK) {
        true => (seg.ack, 0, TCP_RST),
        false => (0, seg.seq.wrapping_add(used), TCP_RST | TCP_ACK),
    };
    let head = TcpHead { src_port: seg.dst_port, dst_port: seg.src_port, seq, ack, flags, window: 0, options: &[] };
    let frame = packet::tcp(path, &head, (&[], &[]), out.next_id(), false);
    out.send(card, frame, None);
}
