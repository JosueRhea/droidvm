//! The few BSD calls the router needs: kqueue and non-blocking sockets.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;
use std::{mem, ptr};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Filter {
    Read,
    Write,
}

pub struct Event {
    pub token: u64,
    pub filter: Filter,
}

/// A kqueue. Read and write events are edge-triggered.
pub struct Queue(OwnedFd);

const WAKE: usize = 1;

impl Queue {
    pub fn new() -> io::Result<Self> {
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let q = Self(unsafe { OwnedFd::from_raw_fd(fd) });
        q.change(WAKE, libc::EVFILT_USER, libc::EV_ADD | libc::EV_CLEAR, 0, 0)?;
        Ok(q)
    }

    fn change(&self, ident: usize, filter: i16, flags: u16, fflags: u32, token: u64) -> io::Result<()> {
        let ev = libc::kevent { ident, filter, flags, fflags, data: 0, udata: token as *mut _ };
        match unsafe { libc::kevent(self.0.as_raw_fd(), &ev, 1, ptr::null_mut(), 0, ptr::null()) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub fn wake(&self) {
        let _ = self.change(WAKE, libc::EVFILT_USER, 0, libc::NOTE_TRIGGER, 0);
    }

    /// Reports when `fd` can be read, and with `write` also when it can be written. Closing it ends that.
    pub fn watch(&self, fd: RawFd, token: u64, write: bool) {
        // DNS descriptors are read one message at a time, so a level trigger is right for reads without `write`.
        let mode = if write { libc::EV_CLEAR } else { 0 };
        let _ = self.change(fd as usize, libc::EVFILT_READ, libc::EV_ADD | mode, 0, token);
        if write {
            let _ = self.change(fd as usize, libc::EVFILT_WRITE, libc::EV_ADD | mode, 0, token);
        }
    }

    /// Waits for events and puts them in `out`. Being woken leaves it empty.
    pub fn wait(&self, out: &mut Vec<Event>, timeout: Option<Duration>) {
        out.clear();
        let mut raw: [libc::kevent; 128] = unsafe { mem::zeroed() };
        let ts = timeout.map(|t| libc::timespec { tv_sec: t.as_secs() as _, tv_nsec: t.subsec_nanos() as _ });
        let ts = ts.as_ref().map_or(ptr::null(), |t| t as *const _);
        let n = unsafe { libc::kevent(self.0.as_raw_fd(), ptr::null(), 0, raw.as_mut_ptr(), raw.len() as i32, ts) };
        for ev in &raw[..n.max(0) as usize] {
            let filter = match ev.filter {
                libc::EVFILT_READ => Filter::Read,
                libc::EVFILT_WRITE => Filter::Write,
                _ => continue,
            };
            out.push(Event { token: ev.udata as u64, filter });
        }
    }
}

fn socket(family: i32, kind: i32, proto: i32) -> io::Result<OwnedFd> {
    let fd = unsafe { libc::socket(family, kind, proto) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    unsafe {
        libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK);
        libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    }
    set(&fd, libc::SOL_SOCKET, libc::SO_NOSIGPIPE, &1i32);
    Ok(fd)
}

fn set<T>(fd: &OwnedFd, level: i32, name: i32, value: &T) {
    let len = mem::size_of::<T>() as libc::socklen_t;
    unsafe { libc::setsockopt(fd.as_raw_fd(), level, name, value as *const T as *const _, len) };
}

/// Calls `f` with the C form of an address.
fn with_addr<R>(addr: &SocketAddr, f: impl FnOnce(*const libc::sockaddr, libc::socklen_t) -> R) -> R {
    match addr {
        SocketAddr::V4(a) => {
            let mut c: libc::sockaddr_in = unsafe { mem::zeroed() };
            c.sin_len = mem::size_of_val(&c) as u8;
            c.sin_family = libc::AF_INET as u8;
            c.sin_port = a.port().to_be();
            c.sin_addr.s_addr = u32::from_ne_bytes(a.ip().octets());
            f(&c as *const _ as *const _, mem::size_of_val(&c) as _)
        }
        SocketAddr::V6(a) => {
            let mut c: libc::sockaddr_in6 = unsafe { mem::zeroed() };
            c.sin6_len = mem::size_of_val(&c) as u8;
            c.sin6_family = libc::AF_INET6 as u8;
            c.sin6_port = a.port().to_be();
            c.sin6_addr.s6_addr = a.ip().octets();
            f(&c as *const _ as *const _, mem::size_of_val(&c) as _)
        }
    }
}

/// Starts connecting. The outcome arrives as a write event.
pub fn connect(addr: &SocketAddr) -> io::Result<OwnedFd> {
    let family = if addr.is_ipv4() { libc::AF_INET } else { libc::AF_INET6 };
    let fd = socket(family, libc::SOCK_STREAM, 0)?;
    set(&fd, libc::IPPROTO_TCP, libc::TCP_NODELAY, &1i32);
    if with_addr(addr, |a, len| unsafe { libc::connect(fd.as_raw_fd(), a, len) }) != 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(e);
        }
    }
    Ok(fd)
}

/// Whether a connection attempt has succeeded, or is still going (`false`).
pub fn connect_result(fd: &OwnedFd) -> io::Result<bool> {
    let (mut err, mut len) = (0i32, mem::size_of::<i32>() as libc::socklen_t);
    let rc = unsafe {
        libc::getsockopt(fd.as_raw_fd(), libc::SOL_SOCKET, libc::SO_ERROR, &mut err as *mut i32 as *mut _, &mut len)
    };
    match (rc, err) {
        (0, 0) => {
            let mut addr: libc::sockaddr_storage = unsafe { mem::zeroed() };
            let mut len = mem::size_of_val(&addr) as libc::socklen_t;
            Ok(unsafe { libc::getpeername(fd.as_raw_fd(), &mut addr as *mut _ as *mut _, &mut len) } == 0)
        }
        (0, e) => Err(io::Error::from_raw_os_error(e)),
        _ => Err(io::Error::last_os_error()),
    }
}

pub fn read(fd: &OwnedFd, buf: &mut [u8]) -> io::Result<usize> {
    let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr() as *mut _, buf.len()) };
    usize::try_from(n).map_err(|_| io::Error::last_os_error())
}

pub fn write(fd: &OwnedFd, buf: &[u8]) -> io::Result<usize> {
    let n = unsafe { libc::write(fd.as_raw_fd(), buf.as_ptr() as *const _, buf.len()) };
    usize::try_from(n).map_err(|_| io::Error::last_os_error())
}

pub fn finish_writing(fd: &OwnedFd) {
    unsafe { libc::shutdown(fd.as_raw_fd(), libc::SHUT_WR) };
}

/// Makes closing `fd` reset the connection instead of ending it politely.
pub fn reset_on_close(fd: &OwnedFd) {
    set(fd, libc::SOL_SOCKET, libc::SO_LINGER, &libc::linger { l_onoff: 1, l_linger: 0 });
}

pub fn udp_socket() -> io::Result<OwnedFd> {
    let fd = socket(libc::AF_INET, libc::SOCK_DGRAM, 0)?;
    set(&fd, libc::SOL_SOCKET, libc::SO_RCVBUF, &(1024 * 1024i32));
    let any = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));
    match with_addr(&any, |a, len| unsafe { libc::bind(fd.as_raw_fd(), a, len) }) {
        0 => Ok(fd),
        _ => Err(io::Error::last_os_error()),
    }
}

/// macOS lets any user send echo requests through a datagram socket.
pub fn ping_socket() -> io::Result<OwnedFd> {
    socket(libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_ICMP)
}

/// Sends a datagram. Like on any network, one that cannot be sent is lost.
pub fn send_to(fd: &OwnedFd, data: &[u8], addr: &SocketAddr) {
    with_addr(addr, |a, len| unsafe {
        libc::sendto(fd.as_raw_fd(), data.as_ptr() as *const _, data.len(), 0, a, len);
    });
}

pub fn recv_from(fd: &OwnedFd, buf: &mut [u8]) -> Option<(usize, SocketAddr)> {
    let mut from: libc::sockaddr_storage = unsafe { mem::zeroed() };
    let mut len = mem::size_of_val(&from) as libc::socklen_t;
    let n = unsafe {
        libc::recvfrom(
            fd.as_raw_fd(), buf.as_mut_ptr() as *mut _, buf.len(), 0, &mut from as *mut _ as *mut _, &mut len,
        )
    };
    let n = usize::try_from(n).ok()?;
    let addr = match from.ss_family as i32 {
        libc::AF_INET => {
            let c = unsafe { &*(&from as *const _ as *const libc::sockaddr_in) };
            let ip = Ipv4Addr::from(c.sin_addr.s_addr.to_ne_bytes());
            SocketAddr::V4(SocketAddrV4::new(ip, u16::from_be(c.sin_port)))
        }
        _ => {
            let c = unsafe { &*(&from as *const _ as *const libc::sockaddr_in6) };
            SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::from(c.sin6_addr.s6_addr), u16::from_be(c.sin6_port), 0, 0))
        }
    };
    Some((n, addr))
}

/// Lets this process hold enough sockets. Apps started from the Finder get only 256 files.
pub fn raise_file_limit() {
    unsafe {
        let mut limit: libc::rlimit = mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < 10_240 {
            limit.rlim_cur = limit.rlim_max.min(10_240);
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}
