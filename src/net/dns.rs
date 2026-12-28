//! Answers the guest's DNS questions through macOS's own resolver.
//!
//! That way VPNs, private domains and `/etc/hosts` work as they do for every other app on the Mac, and nothing here
//! needs to know which name servers are in use.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::ptr;

const TYPE_CNAME: u16 = 5;
const FLAG_MORE_COMING: u32 = 0x1;
const FLAG_RETURN_INTERMEDIATES: u32 = 0x1000;
const FLAG_TIMEOUT: u32 = 0x10000;
const ERR_NO_SUCH_NAME: i32 = -65538;
const ERR_NO_SUCH_RECORD: i32 = -65554;

const RCODE_SERVFAIL: u8 = 2;
const RCODE_NXDOMAIN: u8 = 3;
const RCODE_NOTIMP: u8 = 4;

type ServiceRef = *mut c_void;
type Callback = unsafe extern "C" fn(
    ServiceRef, u32, u32, i32, *const c_char, u16, u16, u16, *const c_void, u32, *mut c_void,
);

unsafe extern "C" {
    fn DNSServiceQueryRecord(
        out: *mut ServiceRef, flags: u32, interface: u32, name: *const c_char, rrtype: u16, rrclass: u16,
        callback: Callback, context: *mut c_void,
    ) -> i32;
    fn DNSServiceRefSockFD(service: ServiceRef) -> c_int;
    fn DNSServiceProcessResult(service: ServiceRef) -> i32;
    fn DNSServiceRefDeallocate(service: ServiceRef);
}

struct Record {
    owner: Vec<u8>,
    rrtype: u16,
    rrclass: u16,
    ttl: u32,
    data: Vec<u8>,
}

struct Progress {
    want: u16,
    records: Vec<Record>,
    done: Option<u8>,
}

/// One question on its way.
pub struct Query {
    service: ServiceRef,
    progress: Box<Progress>,
    question: Vec<u8>,
}

// The service is only ever used by the thread that owns the query.
unsafe impl Send for Query {}

pub enum Started {
    Running(Query),
    /// The answer needed no lookup.
    Answer(Vec<u8>),
    /// Not a question.
    Ignored,
}

impl Query {
    pub fn start(message: &[u8]) -> Started {
        // Only plain questions, one at a time, which is all that resolvers send.
        if message.len() < 12 || message[2] & 0xf8 != 0 || message[4..6] != [0, 1] {
            return Started::Ignored;
        }
        let Some((name, end)) = read_name(message, 12) else { return Started::Ignored };
        if message.len() < end + 4 {
            return Started::Ignored;
        }
        let rrtype = u16::from_be_bytes([message[end], message[end + 1]]);
        let rrclass = u16::from_be_bytes([message[end + 2], message[end + 3]]);
        let question = message[..end + 4].to_vec();
        let Ok(name) = CString::new(name) else { return Started::Ignored };
        if rrtype == 255 {
            return Started::Answer(answer(&question, &[], RCODE_NOTIMP));
        }
        let mut progress = Box::new(Progress { want: rrtype, records: Vec::new(), done: None });
        let mut service = ptr::null_mut();
        // SAFETY: the context lives in the query and outlives the service, which `drop` ends first.
        let err = unsafe {
            DNSServiceQueryRecord(
                &mut service, FLAG_RETURN_INTERMEDIATES | FLAG_TIMEOUT, 0, name.as_ptr(), rrtype, rrclass, on_record,
                &mut *progress as *mut Progress as *mut c_void,
            )
        };
        if err != 0 {
            return Started::Answer(answer(&question, &[], RCODE_SERVFAIL));
        }
        Started::Running(Self { service, progress, question })
    }

    /// Becomes readable when `advance` has something to do.
    pub fn fd(&self) -> c_int {
        unsafe { DNSServiceRefSockFD(self.service) }
    }

    /// Reads what the resolver sent. Returns the finished DNS message, if that completed it.
    pub fn advance(&mut self) -> Option<Vec<u8>> {
        // SAFETY: called when the descriptor is readable, so this does not block.
        if unsafe { DNSServiceProcessResult(self.service) } != 0 {
            return Some(self.give_up());
        }
        self.progress.done.map(|rcode| answer(&self.question, &self.progress.records, rcode))
    }

    pub fn give_up(&self) -> Vec<u8> {
        answer(&self.question, &[], RCODE_SERVFAIL)
    }
}

impl Drop for Query {
    fn drop(&mut self) {
        unsafe { DNSServiceRefDeallocate(self.service) }
    }
}

unsafe extern "C" fn on_record(
    _: ServiceRef, flags: u32, _: u32, err: i32, name: *const c_char, rrtype: u16, rrclass: u16, len: u16,
    data: *const c_void, ttl: u32, context: *mut c_void,
) {
    // SAFETY: `context` is the query's progress, and the resolver's pointers are valid during this call.
    let p = unsafe { &mut *(context as *mut Progress) };
    match err {
        0 => {
            let owner = wire_name(unsafe { CStr::from_ptr(name) }.to_bytes());
            let data = unsafe { std::slice::from_raw_parts(data as *const u8, len as usize) }.to_vec();
            p.records.push(Record { owner, rrtype, rrclass, ttl, data });
            if rrtype == p.want && flags & FLAG_MORE_COMING == 0 {
                p.done = Some(0);
            }
        }
        // The resolver cannot tell a missing name from a missing record type, so only an explicit one is NXDOMAIN.
        ERR_NO_SUCH_RECORD => p.done = Some(0),
        ERR_NO_SUCH_NAME => p.done = Some(RCODE_NXDOMAIN),
        _ => p.done = Some(RCODE_SERVFAIL),
    }
}

/// Builds the reply to `question`, which is the header and question part of the request.
fn answer(question: &[u8], records: &[Record], rcode: u8) -> Vec<u8> {
    let mut out = question.to_vec();
    out[2] = 0x80 | (question[2] & 0x01); // a response; recursion desired is echoed
    out[3] = 0x80 | rcode; // recursion available
    out[6..8].copy_from_slice(&(records.len() as u16).to_be_bytes());
    out[8..12].fill(0);
    let asked = question[12..question.len() - 4].to_ascii_lowercase();
    for r in records {
        if r.owner.eq_ignore_ascii_case(&asked) {
            out.extend_from_slice(&[0xc0, 12]); // points back at the question's name
        } else {
            out.extend_from_slice(&r.owner);
        }
        out.extend_from_slice(&r.rrtype.to_be_bytes());
        out.extend_from_slice(&r.rrclass.to_be_bytes());
        out.extend_from_slice(&r.ttl.to_be_bytes());
        out.extend_from_slice(&(r.data.len() as u16).to_be_bytes());
        out.extend_from_slice(&r.data);
    }
    debug_assert!(records.iter().all(|r| r.rrtype != TYPE_CNAME || !r.data.is_empty()));
    out
}

/// Reads an uncompressed name as text the resolver takes, with `\DDD` for anything unusual. Also returns where it ends.
fn read_name(message: &[u8], mut at: usize) -> Option<(Vec<u8>, usize)> {
    let mut text = Vec::new();
    loop {
        let len = *message.get(at)? as usize;
        at += 1;
        if len == 0 {
            break;
        }
        if len > 63 {
            return None;
        }
        for &b in message.get(at..at + len)? {
            match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' => text.push(b),
                _ => text.extend_from_slice(format!("\\{b:03}").as_bytes()),
            }
        }
        text.push(b'.');
        at += len;
    }
    if text.is_empty() {
        text.push(b'.');
    }
    (text.len() < 1000).then_some((text, at))
}

fn wire_name(text: &[u8]) -> Vec<u8> {
    let (mut out, mut label, mut i) = (Vec::new(), Vec::new(), 0);
    let finish = |label: &mut Vec<u8>, out: &mut Vec<u8>| {
        if !label.is_empty() {
            out.push(label.len().min(63) as u8);
            out.extend_from_slice(&label[..label.len().min(63)]);
            label.clear();
        }
    };
    while i < text.len() {
        match text[i] {
            b'.' => finish(&mut label, &mut out),
            b'\\' => {
                let digits = text.get(i + 1..i + 4).filter(|d| d.iter().all(u8::is_ascii_digit));
                if let Some(d) = digits {
                    label.push(d.iter().fold(0u32, |n, c| n * 10 + (c - b'0') as u32) as u8);
                    i += 3;
                } else if let Some(&c) = text.get(i + 1) {
                    label.push(c);
                    i += 1;
                }
            }
            c => label.push(c),
        }
        i += 1;
    }
    finish(&mut label, &mut out);
    out.push(0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(name: &str, rrtype: u16) -> Vec<u8> {
        let mut q = vec![0xab, 0xcd, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        q.extend(wire_name(name.as_bytes()));
        q.extend(rrtype.to_be_bytes());
        q.extend([0, 1]);
        q
    }

    #[test]
    fn names_survive_a_round_trip() {
        for name in ["example.com.", "_dns.a-b.example.", ".", "a\\032b\\046c.local."] {
            let wire = wire_name(name.as_bytes());
            let (text, end) = read_name(&wire, 0).unwrap();
            assert_eq!((String::from_utf8(text).unwrap().as_str(), end), (name, wire.len()));
        }
        assert!(read_name(&[5, b'a'], 0).is_none());
        assert!(read_name(&[0xc0, 0], 0).is_none());
    }

    #[test]
    fn localhost_resolves_through_the_system() {
        let Started::Running(mut q) = Query::start(&question("localhost", 1)) else { panic!() };
        let reply = loop {
            if let Some(r) = q.advance() {
                break r;
            }
        };
        assert_eq!(reply[..2], [0xab, 0xcd]);
        assert_eq!(reply[3] & 15, 0);
        assert_eq!(reply[reply.len() - 4..], [127, 0, 0, 1]);
    }

    #[test]
    fn nonsense_is_ignored() {
        for bad in [&[][..], &[0; 11], &[0; 12], &[0, 0, 0x80, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 1]] {
            assert!(matches!(Query::start(bad), Started::Ignored));
        }
    }
}
