//! What the goldfish pipe leads to: the renderer, adb, and the small services.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::modem::Modem;
use super::pipe::{PipeServices, PipeSession, MOST_UNREAD};
use crate::devices::virtio::serial::SerialPeer;
use crate::devices::goldfish::pipe::{drain, Error, HostEnd, Services, Waker, POLL_HANGUP, POLL_IN, POLL_OUT};
use crate::gfxstream::Gfxstream;

pub struct HostServices {
    pub gfx: Arc<Gfxstream>,
    pub small: Arc<PipeServices>,
    pub adb: Arc<AdbDoor>,
    /// This Mac's.
    pub timezone: String,
}

impl Services for HostServices {
    fn open(&self, name: &str, waker: Waker) -> Option<Box<dyn HostEnd>> {
        if self.small.debug() {
            eprintln!("[pipe] {name}");
        }
        match name {
            "opengles" => Some(Box::new(self.gfx.open_channel(waker)?)),
            "GLProcessPipe" => Some(Box::new(Process::new(self.gfx.clone(), waker))),
            "refcount" => Some(Box::new(References { gfx: self.gfx.clone(), buffer: None })),
            _ if name.starts_with("qemud:adb") => Some(Box::new(AdbEnd { link: self.adb.link(waker), door: self.adb.clone() })),
            "qemud:gsm" => {
                let modem = Modem::with_network(self.timezone.clone(), self.small.debug());
                Some(Box::new(Phone { modem, answers: VecDeque::new(), waker }))
            }
            _ => {
                let answers: Arc<Mutex<VecDeque<u8>>> = Arc::default();
                let (queue, bell) = (answers.clone(), waker.clone());
                let mut session = self.small.session(Arc::new(move |data| {
                    let mut queue = queue.lock().unwrap();
                    let room = queue.len() < MOST_UNREAD;
                    if room {
                        queue.extend(data);
                    }
                    drop(queue);
                    bell.wake();
                    room
                }));
                session.feed(format!("{name}\0").as_bytes(), &mut |_| {});
                Some(Box::new(Small { session, answers, waker }))
            }
        }
    }
}

/// Open for as long as a process of the guest uses the renderer.
struct Process {
    gfx: Arc<Gfxstream>,
    id: u64,
    /// The number the process gets to call itself by, once it asks.
    answer: VecDeque<u8>,
    waker: Waker,
}

impl Process {
    fn new(gfx: Arc<Gfxstream>, waker: Waker) -> Self {
        static LAST: AtomicU64 = AtomicU64::new(0);
        let id = LAST.fetch_add(1, Ordering::Relaxed) + 1;
        gfx.process_started(id);
        Self { gfx, id, answer: VecDeque::new(), waker }
    }
}

impl HostEnd for Process {
    fn send(&mut self, data: &[&[u8]]) -> Result<usize, Error> {
        self.answer = self.id.to_le_bytes().into();
        self.waker.wake();
        Ok(data.iter().map(|d| d.len()).sum())
    }

    fn recv(&mut self, space: &mut [&mut [u8]]) -> Result<usize, Error> {
        take(&mut self.answer, space)
    }

    fn poll(&self) -> u32 {
        POLL_OUT | if self.answer.is_empty() { 0 } else { POLL_IN }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.gfx.process_ended(self.id);
    }
}

/// Open for as long as any process of the guest uses the buffer that it names.
struct References {
    gfx: Arc<Gfxstream>,
    buffer: Option<u32>,
}

impl HostEnd for References {
    fn send(&mut self, data: &[&[u8]]) -> Result<usize, Error> {
        let data = data.concat();
        if let Some(handle) = data.first_chunk() {
            self.buffer = Some(u32::from_le_bytes(*handle));
        }
        Ok(data.len())
    }

    fn recv(&mut self, _space: &mut [&mut [u8]]) -> Result<usize, Error> {
        Err(Error::Io)
    }

    fn poll(&self) -> u32 {
        POLL_OUT
    }
}

impl Drop for References {
    fn drop(&mut self) {
        if let Some(buffer) = self.buffer {
            self.gfx.free_color_buffer(buffer);
        }
    }
}

fn take(from: &mut VecDeque<u8>, space: &mut [&mut [u8]]) -> Result<usize, Error> {
    match drain(from, space) {
        0 => Err(Error::Again),
        n => Ok(n),
    }
}

struct Phone {
    modem: Modem,
    answers: VecDeque<u8>,
    waker: Waker,
}

impl HostEnd for Phone {
    fn send(&mut self, data: &[&[u8]]) -> Result<usize, Error> {
        let data = data.concat();
        self.answers.extend(self.modem.receive(&data));
        self.waker.wake();
        Ok(data.len())
    }

    fn recv(&mut self, space: &mut [&mut [u8]]) -> Result<usize, Error> {
        take(&mut self.answers, space)
    }

    fn poll(&self) -> u32 {
        POLL_OUT | if self.answers.is_empty() { 0 } else { POLL_IN }
    }
}

struct Small {
    session: PipeSession,
    answers: Arc<Mutex<VecDeque<u8>>>,
    waker: Waker,
}

impl HostEnd for Small {
    fn send(&mut self, data: &[&[u8]]) -> Result<usize, Error> {
        let data = data.concat();
        let answers = &self.answers;
        self.session.feed(&data, &mut |answer| answers.lock().unwrap().extend(answer));
        self.waker.wake();
        Ok(data.len())
    }

    fn recv(&mut self, space: &mut [&mut [u8]]) -> Result<usize, Error> {
        take(&mut self.answers.lock().unwrap(), space)
    }

    fn poll(&self) -> u32 {
        POLL_OUT | if self.answers.lock().unwrap().is_empty() { 0 } else { POLL_IN }
    }
}

/// Where adb connections from the Mac meet the pipes that the guest's adbd keeps waiting for them.
///
/// adbd opens a pipe and says `accept`. Once there is a connection it hears `ok` and says `start`, and from then on
/// the pipe carries that connection's bytes. Then it opens the next pipe.
#[derive(Default)]
pub struct AdbDoor {
    waiting: Mutex<VecDeque<Arc<Link>>>,
    arrived: Condvar,
}

struct Link {
    state: Mutex<LinkState>,
    room: Condvar,
    waker: Waker,
}

#[derive(Default)]
struct LinkState {
    /// What the guest said so far, until it said `start`.
    greeting: Vec<u8>,
    started: bool,
    closed: bool,
    to_guest: VecDeque<u8>,
    stream: Option<TcpStream>,
}

/// How much is kept for a guest that reads slowly.
const MOST_WAITING: usize = 4 << 20;

impl AdbDoor {
    fn link(&self, waker: Waker) -> Arc<Link> {
        Arc::new(Link { state: Mutex::default(), room: Condvar::new(), waker })
    }

    /// Passes a connection on to the guest until it ends. Gives up if the guest's adbd does not turn up.
    pub fn serve(&self, mut stream: TcpStream) {
        let link = {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut waiting = self.waiting.lock().unwrap();
            loop {
                if let Some(link) = waiting.pop_front() {
                    break link;
                }
                let Some(left) = deadline.checked_duration_since(Instant::now()) else { return };
                waiting = self.arrived.wait_timeout(waiting, left).unwrap().0;
            }
        };
        {
            let mut st = link.state.lock().unwrap();
            st.stream = stream.try_clone().ok();
            st.to_guest.extend(b"ok");
        }
        link.waker.wake();
        let mut buf = vec![0; 256 * 1024];
        while let Ok(n @ 1..) = stream.read(&mut buf) {
            let mut st = link.state.lock().unwrap();
            while st.to_guest.len() > MOST_WAITING && !st.closed {
                st = link.room.wait(st).unwrap();
            }
            if st.closed {
                break;
            }
            st.to_guest.extend(&buf[..n]);
            drop(st);
            link.waker.wake();
        }
        link.state.lock().unwrap().closed = true;
        link.waker.wake();
        let _ = stream.shutdown(Shutdown::Both);
    }
}

struct AdbEnd {
    link: Arc<Link>,
    door: Arc<AdbDoor>,
}

impl HostEnd for AdbEnd {
    fn send(&mut self, data: &[&[u8]]) -> Result<usize, Error> {
        let len = data.iter().map(|d| d.len()).sum();
        let mut st = self.link.state.lock().unwrap();
        if st.closed {
            return Err(Error::Io);
        }
        if st.started {
            let mut stream = st.stream.as_ref().and_then(|s| s.try_clone().ok()).ok_or(Error::Io)?;
            drop(st);
            for d in data {
                stream.write_all(d).map_err(|_| Error::Io)?;
            }
            return Ok(len);
        }
        data.iter().for_each(|d| st.greeting.extend_from_slice(d));
        // Either may come with or without a zero at the end.
        match st.greeting.split(|&b| b == 0).find(|w| !w.is_empty()) {
            Some(b"accept") => {
                st.greeting.clear();
                drop(st);
                self.door.waiting.lock().unwrap().push_back(self.link.clone());
                self.door.arrived.notify_one();
            }
            Some(b"start") => st.started = true,
            _ => {}
        }
        Ok(len)
    }

    fn recv(&mut self, space: &mut [&mut [u8]]) -> Result<usize, Error> {
        let mut st = self.link.state.lock().unwrap();
        let n = drain(&mut st.to_guest, space);
        self.link.room.notify_one();
        match n {
            0 if st.closed => Ok(0),
            0 => Err(Error::Again),
            n => Ok(n),
        }
    }

    fn poll(&self) -> u32 {
        let st = self.link.state.lock().unwrap();
        let mut flags = POLL_OUT;
        if !st.to_guest.is_empty() {
            flags |= POLL_IN;
        } else if st.closed {
            flags |= POLL_HANGUP;
        }
        flags
    }
}

impl Drop for AdbEnd {
    fn drop(&mut self) {
        self.door.waiting.lock().unwrap().retain(|l| !Arc::ptr_eq(l, &self.link));
        let mut st = self.link.state.lock().unwrap();
        st.closed = true;
        if let Some(stream) = st.stream.take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        self.link.room.notify_one();
    }
}
