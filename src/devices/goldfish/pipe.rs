//! `/dev/goldfish_pipe`: byte streams between the guest's processes and named services on the Mac. OpenGL is one of
//! them, so its speed matters: data moves straight between guest memory and the service.
//!
//! There are two generations of the driver. The old one, in Linux 3.18, passes requests through registers or a small
//! block of memory; the new one gives every pipe a page of its own with a list of buffers.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, RwLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use super::Irq;
use crate::devices::MmioDevice;
use crate::mem::GuestMemory;

pub const POLL_IN: u32 = 1;
pub const POLL_OUT: u32 = 2;
pub const POLL_HANGUP: u32 = 4;

const WAKE_CLOSED: u32 = 1;
const WAKE_READ: u32 = 2;
const WAKE_WRITE: u32 = 4;

/// The error codes of the protocol.
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(i32)]
pub enum Error {
    Invalid = -1,
    /// Nothing to read, or no room to write, right now.
    Again = -2,
    Io = -4,
}

/// The Mac's end of a pipe.
pub trait HostEnd: Send {
    /// Takes data from the guest and returns how much of it.
    fn send(&mut self, data: &[&[u8]]) -> Result<usize, Error>;
    /// Hands data to the guest and returns how much.
    fn recv(&mut self, space: &mut [&mut [u8]]) -> Result<usize, Error>;
    fn poll(&self) -> u32;
    /// The guest goes to sleep until `events`, `POLL_` flags. Call the `Waker` when they happen.
    fn want(&self, _events: u32) {}
    /// Whether answers usually come within microseconds, so that the guest had better wait than sleep.
    fn quick(&self) -> bool {
        false
    }
}

/// Finds services by name, which is what a guest process writes first, such as `pipe:opengles`.
pub trait Services: Send + Sync {
    fn open(&self, name: &str, waker: Waker) -> Option<Box<dyn HostEnd>>;
}

/// Tells the guest that a pipe became readable, writable or closed.
#[derive(Clone)]
pub struct Waker {
    device: Weak<GoldfishPipe>,
    pipe: Weak<Pipe>,
}

impl Waker {
    pub fn wake(&self) {
        if let (Some(device), Some(pipe)) = (self.device.upgrade(), self.pipe.upgrade()) {
            // Not from here: the caller may hold a lock that `poll` needs.
            device.ask(pipe);
        }
    }
}

enum End {
    /// Still being named.
    New(Vec<u8>),
    Open(Box<dyn HostEnd>),
    Broken,
}

struct Pipe {
    /// The driver's name for it: a small number, or in the old driver a pointer.
    id: u64,
    /// The new driver's page for this pipe.
    page: u64,
    state: Mutex<PipeState>,
}

struct PipeState {
    end: End,
    /// What the guest sleeps for, as `WAKE_` flags.
    wanted: u32,
}

impl PipeState {
    fn poll(&self) -> u32 {
        match &self.end {
            End::New(_) => POLL_OUT,
            End::Open(end) => end.poll(),
            End::Broken => POLL_HANGUP,
        }
    }

    /// What the guest wanted and now has.
    fn due(&mut self) -> u32 {
        let now = self.poll();
        let mut due = 0;
        if now & POLL_IN != 0 {
            due |= WAKE_READ;
        }
        if now & POLL_OUT != 0 {
            due |= WAKE_WRITE;
        }
        due &= self.wanted;
        if now & POLL_HANGUP != 0 && self.wanted != 0 {
            due |= WAKE_CLOSED | self.wanted;
        }
        self.wanted &= !due;
        due
    }
}

#[derive(Default)]
struct Registers {
    driver_version: u32,
    /// New driver: where to list the pipes to wake, and how many fit.
    signal_buffer: u64,
    signal_capacity: u32,
    open_buffer: u64,
    /// Old driver: the request being put together.
    channel: u64,
    size: u32,
    address: u64,
    status: i32,
    params: u64,
    /// Wake flags of the pipe that `CHANNEL` last named.
    wakes: u32,
    /// Pipes to wake that the guest has not heard of yet.
    due: VecDeque<(u64, u32)>,
}

pub struct GoldfishPipe {
    mem: Arc<GuestMemory>,
    services: Arc<dyn Services>,
    irq: Irq,
    pipes: RwLock<HashMap<u64, Arc<Pipe>>>,
    regs: Mutex<Registers>,
    /// Pipes to look at again.
    asked: Mutex<Vec<Arc<Pipe>>>,
    asked_change: Condvar,
    me: Weak<GoldfishPipe>,
}

/// How long a read waits for the renderer before the guest is told to sleep. Most answers take less, and sleeping
/// costs the guest an interrupt and two context switches.
const PATIENCE: Duration = Duration::from_micros(60);

impl GoldfishPipe {
    pub fn new(mem: Arc<GuestMemory>, intid: u32, services: Arc<dyn Services>) -> Arc<Self> {
        let this = Arc::new_cyclic(|me| Self {
            mem,
            services,
            irq: Irq::new(intid),
            pipes: RwLock::default(),
            regs: Mutex::default(),
            asked: Mutex::default(),
            asked_change: Condvar::new(),
            me: me.clone(),
        });
        let weak = Arc::downgrade(&this);
        thread::Builder::new().name("pipe-wake".into()).spawn(move || Self::watch(weak)).expect("thread");
        this
    }

    fn ask(&self, pipe: Arc<Pipe>) {
        self.asked.lock().unwrap().push(pipe);
        self.asked_change.notify_one();
    }

    /// Looks at the pipes that something happened to.
    fn watch(device: Weak<Self>) {
        while let Some(device) = device.upgrade() {
            let mut asked = device.asked.lock().unwrap();
            if asked.is_empty() {
                asked = device.asked_change.wait_timeout(asked, Duration::from_secs(1)).unwrap().0;
            }
            let pipes = std::mem::take(&mut *asked);
            drop(asked);
            for pipe in pipes {
                let due = pipe.state.lock().unwrap().due();
                if due != 0 {
                    device.signal(pipe.id, due);
                }
            }
        }
    }

    fn signal(&self, id: u64, flags: u32) {
        let mut regs = self.regs.lock().unwrap();
        match regs.due.iter_mut().find(|(i, _)| *i == id) {
            Some((_, f)) => *f |= flags,
            None => regs.due.push_back((id, flags)),
        }
        self.irq.set(true);
    }

    fn open(&self, id: u64, page: u64) -> i32 {
        let state = Mutex::new(PipeState { end: End::New(Vec::new()), wanted: 0 });
        self.pipes.write().unwrap().insert(id, Arc::new(Pipe { id, page, state }));
        0
    }

    fn close(&self, id: u64) -> i32 {
        let pipe = self.pipes.write().unwrap().remove(&id);
        if let Some(pipe) = pipe {
            // Dropped here, not whenever the last reference goes.
            let mut state = pipe.state.lock().unwrap();
            state.wanted = 0;
            state.end = End::Broken;
        }
        self.regs.lock().unwrap().due.retain(|(i, _)| *i != id);
        0
    }

    fn get(&self, id: u64) -> Option<Arc<Pipe>> {
        self.pipes.read().unwrap().get(&id).cloned()
    }

    /// Runs a request that is about an open pipe. `buffers` are guest addresses and lengths.
    fn run(&self, pipe: &Arc<Pipe>, command: Command, buffers: &[(u64, usize)]) -> i32 {
        let mut state = pipe.state.lock().unwrap();
        match command {
            Command::Poll => {
                let now = state.poll();
                if now & (POLL_IN | POLL_HANGUP) == 0 {
                    // A program in `epoll_wait` sleeps on this answer. The driver does not say so.
                    state.wanted |= WAKE_READ;
                    if let End::Open(end) = &state.end {
                        end.want(POLL_IN);
                    }
                }
                now as i32
            }
            Command::WakeOnRead | Command::WakeOnWrite => {
                state.wanted |= if command == Command::WakeOnRead { WAKE_READ } else { WAKE_WRITE };
                let due = state.due();
                if due != 0 {
                    self.signal(pipe.id, due);
                } else if let End::Open(end) = &state.end {
                    end.want(if state.wanted & WAKE_READ != 0 { POLL_IN } else { 0 } | if state.wanted & WAKE_WRITE != 0 { POLL_OUT } else { 0 });
                }
                0
            }
            Command::Write => {
                let mut data = Vec::with_capacity(buffers.len());
                for &(addr, len) in buffers {
                    match self.mem.gpa_to_host(addr, len) {
                        // SAFETY: inside guest memory, which lives as long as `self`.
                        Some(p) => data.push(unsafe { std::slice::from_raw_parts(p as *const u8, len) }),
                        None => return Error::Invalid as i32,
                    }
                }
                self.put(pipe, &mut state, &data).map_or_else(|e| e as i32, |n| n as i32)
            }
            Command::Read => {
                let mut space = Vec::with_capacity(buffers.len());
                for &(addr, len) in buffers {
                    match self.mem.gpa_to_host(addr, len) {
                        // SAFETY: as above. The guest gave it to us to write to.
                        Some(p) => space.push(unsafe { std::slice::from_raw_parts_mut(p, len) }),
                        None => return Error::Invalid as i32,
                    }
                }
                let End::Open(end) = &mut state.end else {
                    return Error::Io as i32;
                };
                let start = Instant::now();
                loop {
                    match end.recv(&mut space) {
                        Err(Error::Again) if end.quick() && start.elapsed() < PATIENCE => std::hint::spin_loop(),
                        got => return got.map_or_else(|e| e as i32, |n| n as i32),
                    }
                }
            }
        }
    }

    fn put(&self, pipe: &Arc<Pipe>, state: &mut PipeState, data: &[&[u8]]) -> Result<usize, Error> {
        match &mut state.end {
            End::Open(end) => end.send(data),
            End::Broken => Err(Error::Io),
            End::New(name) => {
                name.extend(data.iter().flat_map(|d| d.iter()));
                let taken = data.iter().map(|d| d.len()).sum();
                let Some(len) = name.iter().position(|&b| b == 0) else {
                    return if name.len() > 1024 { Err(Error::Invalid) } else { Ok(taken) };
                };
                let rest = name.split_off(len + 1);
                let text = String::from_utf8_lossy(&name[..len]).into_owned();
                let waker = Waker { device: self.me.clone(), pipe: Arc::downgrade(pipe) };
                let opened = self.services.open(text.strip_prefix("pipe:").unwrap_or(&text), waker);
                let Some(mut end) = opened else {
                    state.end = End::Broken;
                    return Err(Error::Invalid);
                };
                if !rest.is_empty() {
                    end.send(&[&rest])?;
                }
                state.end = End::Open(end);
                Ok(taken)
            }
        }
    }

    /// New driver: the guest wrote a pipe's number, and what it wants is in that pipe's page.
    fn run_page(&self, id: u64) {
        const MOST_BUFFERS: usize = 336;
        let pipe = self.get(id);
        let page = match &pipe {
            Some(p) => p.page,
            // Not open yet, so its page is named in the shared one.
            None => {
                let shared = self.regs.lock().unwrap().open_buffer;
                self.mem.read_u64_le(shared).unwrap_or(0)
            }
        };
        let Some(command) = self.mem.read_u32_le(page) else {
            return;
        };
        let status = match (command, &pipe) {
            (1, None) => self.open(id, page),
            (2, Some(_)) => self.close(id),
            (_, Some(pipe)) => match Command::from(command) {
                Some(c @ (Command::Read | Command::Write)) => {
                    let count = (self.mem.read_u32_le(page + 16).unwrap_or(0) as usize).min(MOST_BUFFERS);
                    let sizes = page + 24 + MOST_BUFFERS as u64 * 8;
                    let buffers: Vec<_> = (0..count as u64)
                        .map_while(|i| {
                            let addr = self.mem.read_u64_le(page + 24 + i * 8)?;
                            Some((addr, self.mem.read_u32_le(sizes + i * 4)? as usize))
                        })
                        .collect();
                    let n = self.run(pipe, c, &buffers);
                    let _ = self.mem.write_u32_le(page + 20, n.max(0) as u32);
                    n.min(0)
                }
                Some(c) => self.run(pipe, c, &[]),
                None => Error::Invalid as i32,
            },
            _ => Error::Invalid as i32,
        };
        let _ = self.mem.write_u32_le(page + 8, status as u32);
    }

    /// Old driver: a request about `channel`.
    fn run_old(&self, command: u32, channel: u64, address: u64, size: u32) -> i32 {
        match command {
            1 => self.open(channel, 0),
            2 => self.close(channel),
            _ => match (Command::from(command), self.get(channel)) {
                (Some(c), Some(pipe)) => self.run(&pipe, c, &[(address, size as usize)]),
                _ => Error::Invalid as i32,
            },
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Command {
    Poll,
    Write,
    WakeOnWrite,
    Read,
    WakeOnRead,
}

impl Command {
    fn from(n: u32) -> Option<Self> {
        [Self::Poll, Self::Write, Self::WakeOnWrite, Self::Read, Self::WakeOnRead].get(n.checked_sub(3)? as usize).copied()
    }
}

fn set_low(v: &mut u64, low: u64) {
    *v = *v & !0xffff_ffff | low & 0xffff_ffff;
}

fn set_high(v: &mut u64, high: u64) {
    *v = *v & 0xffff_ffff | high << 32;
}

impl MmioDevice for GoldfishPipe {
    fn read(&self, offset: u64, _size: usize) -> u64 {
        let mut regs = self.regs.lock().unwrap();
        match offset {
            0x04 => regs.status as u32 as u64,
            // Old driver, from its interrupt handler: which pipe to wake, until there is none, and what for.
            0x08 => {
                let (channel, wakes) = regs.due.pop_front().unwrap_or_default();
                regs.channel = channel;
                regs.wakes = wakes;
                if regs.due.is_empty() {
                    self.irq.set(false);
                }
                channel & 0xffff_ffff
            }
            0x30 if regs.driver_version < 2 => regs.channel >> 32,
            0x14 => regs.wakes as u64,
            0x18 => regs.params & 0xffff_ffff,
            0x1c => regs.params >> 32,
            0x24 => if regs.driver_version >= 2 { 2 } else { 1 },
            // New driver, from its interrupt handler: how many pipes to wake are listed in the shared page.
            0x30 => {
                let n = regs.due.len().min(regs.signal_capacity as usize);
                for i in 0..n as u64 {
                    let Some((id, flags)) = regs.due.pop_front() else { break };
                    let _ = self.mem.write_u32_le(regs.signal_buffer + i * 8, id as u32);
                    let _ = self.mem.write_u32_le(regs.signal_buffer + i * 8 + 4, flags);
                }
                if regs.due.is_empty() {
                    self.irq.set(false);
                }
                n as u64
            }
            _ => 0,
        }
    }

    fn write(&self, offset: u64, _size: usize, value: u64) {
        let mut regs = self.regs.lock().unwrap();
        let new_driver = regs.driver_version >= 2;
        match offset {
            0x24 => regs.driver_version = value as u32,
            0x00 if new_driver => {
                drop(regs);
                self.run_page(value as u32 as u64);
            }
            0x04 if new_driver => set_high(&mut regs.signal_buffer, value),
            0x08 if new_driver => set_low(&mut regs.signal_buffer, value),
            0x0c if new_driver => regs.signal_capacity = value as u32,
            0x14 if new_driver => set_high(&mut regs.open_buffer, value),
            0x18 if new_driver => set_low(&mut regs.open_buffer, value),
            0x00 => {
                let (channel, address, size) = (regs.channel, regs.address, regs.size);
                drop(regs);
                let status = self.run_old(value as u32, channel, address, size);
                self.regs.lock().unwrap().status = status;
            }
            0x08 => set_low(&mut regs.channel, value),
            0x30 => set_high(&mut regs.channel, value),
            0x0c => regs.size = value as u32,
            0x10 => set_low(&mut regs.address, value),
            0x34 => set_high(&mut regs.address, value),
            0x18 => set_low(&mut regs.params, value),
            0x1c => set_high(&mut regs.params, value),
            0x20 => {
                let p = regs.params;
                drop(regs);
                let mem = &self.mem;
                let (Some(channel), Some(size), Some(address), Some(command)) =
                    (mem.read_u64_le(p), mem.read_u32_le(p + 8), mem.read_u64_le(p + 16), mem.read_u32_le(p + 24))
                else {
                    return;
                };
                let status = self.run_old(command, channel, address, size);
                let _ = mem.write_u32_le(p + 28, status as u32);
            }
            _ => {}
        }
    }
}

/// Copies from a queue into the guest's buffers.
pub fn drain(queue: &mut VecDeque<u8>, space: &mut [&mut [u8]]) -> usize {
    let mut copied = 0;
    for buf in space {
        let n = buf.len().min(queue.len());
        let (front, back) = queue.as_slices();
        let first = n.min(front.len());
        buf[..first].copy_from_slice(&front[..first]);
        buf[first..n].copy_from_slice(&back[..n - first]);
        queue.drain(..n);
        copied += n;
    }
    copied
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAM: u64 = 0x4000_0000;
    const SHARED: u64 = RAM + 0x1000;
    const PAGE: u64 = RAM + 0x2000;
    const DATA: u64 = RAM + 0x4000;

    /// Sends back what it gets.
    struct Echo(VecDeque<u8>, Waker);

    impl HostEnd for Echo {
        fn send(&mut self, data: &[&[u8]]) -> Result<usize, Error> {
            let before = self.0.len();
            data.iter().for_each(|d| self.0.extend(*d));
            self.1.wake();
            Ok(self.0.len() - before)
        }
        fn recv(&mut self, space: &mut [&mut [u8]]) -> Result<usize, Error> {
            match drain(&mut self.0, space) {
                0 => Err(Error::Again),
                n => Ok(n),
            }
        }
        fn poll(&self) -> u32 {
            POLL_OUT | if self.0.is_empty() { 0 } else { POLL_IN }
        }
    }

    struct OnlyEcho;

    impl Services for OnlyEcho {
        fn open(&self, name: &str, waker: Waker) -> Option<Box<dyn HostEnd>> {
            (name == "echo").then(|| Box::new(Echo(VecDeque::new(), waker)) as Box<dyn HostEnd>)
        }
    }

    fn device() -> (Arc<GuestMemory>, Arc<GoldfishPipe>) {
        let mem = Arc::new(GuestMemory::allocate(RAM, 1 << 16).unwrap());
        (mem.clone(), GoldfishPipe::new(mem, 40, Arc::new(OnlyEcho)))
    }

    fn wait_for(mut ready: impl FnMut() -> bool) {
        let start = Instant::now();
        while !ready() {
            assert!(start.elapsed() < Duration::from_secs(5), "nothing happened");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn new_driver_moves_data_and_wakes_sleepers() {
        let (mem, dev) = device();
        dev.write(0x24, 4, 2);
        assert_eq!(dev.read(0x24, 4), 2);
        dev.write(0x18, 4, SHARED);
        dev.write(0x08, 4, SHARED + 64);
        dev.write(0x0c, 4, 8);
        mem.write_slice(SHARED, &PAGE.to_le_bytes()).unwrap();
        let run = |command: u32, buffers: &[(u64, u32)]| {
            mem.write_u32_le(PAGE, command).unwrap();
            mem.write_u32_le(PAGE + 16, buffers.len() as u32).unwrap();
            for (i, (addr, len)) in buffers.iter().enumerate() {
                mem.write_slice(PAGE + 24 + i as u64 * 8, &addr.to_le_bytes()).unwrap();
                mem.write_u32_le(PAGE + 24 + 336 * 8 + i as u64 * 4, *len).unwrap();
            }
            dev.write(0x00, 4, 5);
            (mem.read_u32_le(PAGE + 8).unwrap() as i32, mem.read_u32_le(PAGE + 20).unwrap())
        };
        assert_eq!(run(1, &[]).0, 0);
        mem.write_slice(DATA, b"pipe:echo\0hello").unwrap();
        assert_eq!(run(4, &[(DATA, 10)]), (0, 10));
        assert_eq!(run(6, &[(DATA + 100, 8)]), (Error::Again as i32, 0));
        assert_eq!(run(7, &[]).0, 0); // sleep until readable
        assert_eq!(run(4, &[(DATA + 10, 2), (DATA + 12, 3)]), (0, 5));
        wait_for(|| dev.read(0x30, 4) == 1);
        assert_eq!((mem.read_u32_le(SHARED + 64), mem.read_u32_le(SHARED + 68)), (Some(5), Some(WAKE_READ)));
        assert_eq!(run(3, &[]).0, (POLL_IN | POLL_OUT) as i32);
        assert_eq!(run(6, &[(DATA + 100, 2), (DATA + 200, 8)]), (0, 5));
        assert_eq!(run(3, &[]).0, POLL_OUT as i32); // as `epoll_wait` does before it sleeps
        assert_eq!(run(4, &[(DATA + 10, 1)]), (0, 1));
        wait_for(|| dev.read(0x30, 4) == 1);
        assert_eq!(run(6, &[(DATA + 300, 8)]), (0, 1));
        let mut got = [0; 3];
        mem.read_slice(DATA + 200, &mut got).unwrap();
        assert_eq!(&got, b"llo");
        assert_eq!(run(2, &[]).0, 0);
        assert_eq!(run(6, &[(DATA, 1)]).0, Error::Invalid as i32);
    }

    #[test]
    fn old_driver_moves_data_and_wakes_sleepers() {
        const CHANNEL: u64 = 0xffff_ffc0_1234_5678;
        let (mem, dev) = device();
        assert_eq!(dev.read(0x24, 4), 1);
        let params = RAM + 0x100;
        dev.write(0x18, 4, params);
        dev.write(0x1c, 4, params >> 32);
        let register = |command: u32| {
            dev.write(0x08, 4, CHANNEL);
            dev.write(0x30, 4, CHANNEL >> 32);
            dev.write(0x00, 4, command as u64);
            dev.read(0x04, 4) as i32
        };
        let batch = |command: u32, addr: u64, size: u32| {
            mem.write_slice(params, &CHANNEL.to_le_bytes()).unwrap();
            mem.write_u32_le(params + 8, size).unwrap();
            mem.write_slice(params + 16, &addr.to_le_bytes()).unwrap();
            mem.write_u32_le(params + 24, command).unwrap();
            dev.write(0x20, 4, 1);
            mem.read_u32_le(params + 28).unwrap() as i32
        };
        assert_eq!(register(1), 0);
        mem.write_slice(DATA, b"pipe:echo\0hi").unwrap();
        assert_eq!(batch(4, DATA, 10), 10);
        assert_eq!(batch(6, DATA + 64, 8), Error::Again as i32);
        assert_eq!(register(7), 0);
        assert_eq!(batch(4, DATA + 10, 2), 2);
        wait_for(|| dev.read(0x08, 4) == CHANNEL & 0xffff_ffff);
        assert_eq!((dev.read(0x30, 4), dev.read(0x14, 4)), (CHANNEL >> 32, WAKE_READ as u64));
        assert_eq!(dev.read(0x08, 4), 0);
        assert_eq!(batch(6, DATA + 64, 8), 2);
        assert_eq!(register(2), 0);
        // A service that does not exist fails on its name.
        assert_eq!(register(1), 0);
        mem.write_slice(DATA, b"pipe:none\0").unwrap();
        assert_eq!(batch(4, DATA, 10), Error::Invalid as i32);
        assert_eq!(register(3), POLL_HANGUP as i32);
    }
}
