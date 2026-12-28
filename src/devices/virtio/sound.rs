use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::audio::{self, Format};
use crate::devices::virtio::{ChainWriter, Desc, VirtQueue, VirtioBackend, VirtioMmioDevice};
use crate::mem::GuestMemory;

const VIRTIO_ID_SOUND: u32 = 25;

const CONTROL: usize = 0;
const EVENT: usize = 1;
const TX: usize = 2;
const RX: usize = 3;

const JACK_INFO: u32 = 1;
const PCM_INFO: u32 = 0x100;
const PCM_SET_PARAMS: u32 = 0x101;
const PCM_PREPARE: u32 = 0x102;
const PCM_RELEASE: u32 = 0x103;
const PCM_START: u32 = 0x104;
const PCM_STOP: u32 = 0x105;
const CHMAP_INFO: u32 = 0x200;

const OK: u32 = 0x8000;
const BAD_MESSAGE: u32 = 0x8001;
const NOT_SUPPORTED: u32 = 0x8002;

const FORMAT_S16: u8 = 5;
/// Sample rates by their virtio number.
const RATES: [u32; 8] = [5512, 8000, 11025, 16000, 22050, 32000, 44100, 48000];

/// Stream 0 plays, stream 1 records.
const PLAY: usize = 0;
const RECORD: usize = 1;

/// A piece of sound the guest handed over: samples to play, or space to record into. It stays in guest memory until
/// its turn, because older kernels hand it over first and fill it later.
struct Piece {
    head: u16,
    chain: Vec<Desc>,
    /// Where the samples are, as address and length. What was played or recorded is cut off the front.
    samples: VecDeque<(u64, usize)>,
    recorded: u32,
}

impl Piece {
    fn new(head: u16, chain: Vec<Desc>, stream: usize) -> Self {
        let recording = stream == RECORD;
        let mut samples: VecDeque<_> =
            chain.iter().filter(|d| d.is_write_only() == recording).map(|d| (d.addr, d.len as usize)).collect();
        if recording {
            // The status comes last.
            let mut status = 8;
            while let Some((_, len)) = samples.back_mut() {
                let cut = status.min(*len);
                (*len, status) = (*len - cut, status - cut);
                if *len > 0 {
                    break;
                }
                samples.pop_back();
            }
        } else {
            // The stream's number comes first.
            Self::skip(&mut samples, 4);
        }
        samples.retain(|(_, len)| *len > 0);
        Self { head, chain, samples, recorded: 0 }
    }

    fn skip(samples: &mut VecDeque<(u64, usize)>, mut n: usize) {
        while let Some((addr, len)) = samples.front_mut() {
            let cut = n.min(*len);
            (*addr, *len, n) = (*addr + cut as u64, *len - cut, n - cut);
            if *len > 0 {
                break;
            }
            samples.pop_front();
        }
    }
}

struct Stream {
    format: Format,
    running: bool,
    waiting: VecDeque<Piece>,
    /// Ready to go back to the guest.
    finished: Vec<Piece>,
}

enum Work {
    Start(usize),
    Stop(usize),
    /// A piece is finished.
    Return(usize),
}

struct Shared {
    streams: [Mutex<Stream>; 2],
    work: Mutex<Sender<Work>>,
    mem: Arc<GuestMemory>,
    copy: Mutex<Option<File>>,
}

impl Shared {
    fn send(&self, work: Work) {
        let _ = self.work.lock().unwrap().send(work);
    }

    /// Fills `out` with what is played next, or with silence.
    fn play(&self, out: &mut [u8]) {
        out.fill(0);
        self.advance(PLAY, out.len(), |addr, at, n| {
            let _ = self.mem.read_slice(addr, &mut out[at..at + n]);
        });
        if let Some(f) = &mut *self.copy.lock().unwrap() {
            let _ = f.write_all(out);
        }
    }

    fn record(&self, heard: &[u8]) {
        self.advance(RECORD, heard.len(), |addr, at, n| {
            let _ = self.mem.write_slice(addr, &heard[at..at + n]);
        });
    }

    /// Goes through the next `len` bytes of a stream. `copy` gets a guest address, how far along it is, and a length.
    fn advance(&self, stream: usize, len: usize, mut copy: impl FnMut(u64, usize, usize)) {
        let mut done = 0;
        let mut returned = false;
        {
            let mut s = self.streams[stream].lock().unwrap();
            while s.running && done < len {
                let Some(piece) = s.waiting.front_mut() else { break };
                if let Some(&(addr, left)) = piece.samples.front() {
                    let n = (len - done).min(left);
                    copy(addr, done, n);
                    Piece::skip(&mut piece.samples, n);
                    piece.recorded += n as u32;
                    done += n;
                }
                if piece.samples.is_empty() {
                    let piece = s.waiting.pop_front().expect("just seen");
                    s.finished.push(piece);
                    returned = true;
                }
            }
        }
        if returned {
            self.send(Work::Return(stream));
        }
    }
}

/// A sound card with one output and one input.
pub struct VirtioSound {
    shared: Arc<Shared>,
    work: Mutex<Option<Receiver<Work>>>,
    muted: bool,
    microphone: bool,
}

impl VirtioSound {
    /// `muted` plays into the void. Without `microphone` the guest records silence. `copy` gets the raw samples of
    /// everything played.
    pub fn new(mem: Arc<GuestMemory>, muted: bool, microphone: bool, copy: Option<File>) -> Self {
        let (tx, rx) = channel();
        let stream = || {
            let format = Format { rate: 48000, channels: 2 };
            Mutex::new(Stream { format, running: false, waiting: VecDeque::new(), finished: Vec::new() })
        };
        let shared = Shared { streams: [stream(), stream()], work: Mutex::new(tx), mem, copy: Mutex::new(copy) };
        Self { shared: Arc::new(shared), work: Mutex::new(Some(rx)), muted, microphone }
    }

    fn control(&self, m: &[u8]) -> Vec<u8> {
        let word = |i: usize| m.get(i * 4..i * 4 + 4).map(|b| u32::from_le_bytes(b.try_into().expect("four bytes")));
        let Some(code) = word(0) else { return BAD_MESSAGE.to_le_bytes().to_vec() };
        let mut reply = OK.to_le_bytes().to_vec();
        match code {
            PCM_INFO => {
                let (Some(first), Some(count)) = (word(1), word(2)) else { return BAD_MESSAGE.to_le_bytes().to_vec() };
                for id in first..first.saturating_add(count).min(2) {
                    reply.extend_from_slice(&[0; 8]); // no function group, no features
                    reply.extend_from_slice(&(1u64 << FORMAT_S16).to_le_bytes());
                    reply.extend_from_slice(&0xffu64.to_le_bytes()); // every rate in RATES
                    reply.extend_from_slice(&[id as u8, 1, 2, 0, 0, 0, 0, 0]); // direction, one or two channels
                }
            }
            PCM_SET_PARAMS | PCM_PREPARE | PCM_RELEASE | PCM_START | PCM_STOP => {
                let Some(id) = word(1).map(|i| i as usize).filter(|i| *i < 2) else {
                    return BAD_MESSAGE.to_le_bytes().to_vec();
                };
                let mut s = self.shared.streams[id].lock().unwrap();
                match code {
                    PCM_SET_PARAMS => {
                        let Some(&[channels, format, rate, _]) = m.get(20..24) else {
                            return BAD_MESSAGE.to_le_bytes().to_vec();
                        };
                        match RATES.get(rate as usize) {
                            Some(&rate) if format == FORMAT_S16 && matches!(channels, 1 | 2) => {
                                s.format = Format { rate, channels: channels as u32 };
                            }
                            _ => return NOT_SUPPORTED.to_le_bytes().to_vec(),
                        }
                    }
                    PCM_START => {
                        s.running = true;
                        self.shared.send(Work::Start(id));
                    }
                    PCM_STOP | PCM_RELEASE => {
                        s.running = false;
                        self.shared.send(Work::Stop(id));
                        if code == PCM_RELEASE {
                            // Everything handed over has to come back first.
                            let left = std::mem::take(&mut s.waiting);
                            s.finished.extend(left);
                        }
                    }
                    _ => {}
                }
            }
            JACK_INFO | CHMAP_INFO => {}
            _ => return NOT_SUPPORTED.to_le_bytes().to_vec(),
        }
        reply
    }

    fn give_back(stream: usize, queue: &mut VirtQueue, mem: &GuestMemory, piece: Piece) {
        let mut out = ChainWriter::new(mem, &piece.chain);
        out.skip_to_last(8);
        out.write(&OK.to_le_bytes());
        out.write(&0u32.to_le_bytes()); // latency
        let samples = if stream == RECORD { piece.recorded } else { 0 };
        let _ = queue.push_used(mem, piece.head, samples + 8);
    }
}

impl VirtioBackend for VirtioSound {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_SOUND
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[64, 64, 256, 256]
    }

    fn read_config(&self, offset: u64, size: usize) -> u64 {
        // jacks, streams, channel maps, controls
        let config: [u8; 16] = std::array::from_fn(|i| if i == 4 { 2 } else { 0 });
        let mut out = [0u8; 8];
        let start = (offset as usize).min(config.len());
        let n = size.min(8).min(config.len() - start);
        out[..n].copy_from_slice(&config[start..start + n]);
        u64::from_le_bytes(out)
    }

    fn process_queue(&self, queue_idx: usize, queue: &mut VirtQueue, mem: &GuestMemory) -> bool {
        let mut any = false;
        match queue_idx {
            CONTROL => {
                while let Some(head) = queue.pop_avail(mem) {
                    let chain = queue.read_chain(mem, head).unwrap_or_default();
                    let mut m = Vec::new();
                    for d in chain.iter().filter(|d| !d.is_write_only()) {
                        mem.append_to(d.addr, d.len as usize, &mut m);
                    }
                    let mut out = ChainWriter::new(mem, &chain);
                    out.write(&self.control(&m));
                    let _ = queue.push_used(mem, head, out.written as u32);
                    any = true;
                }
            }
            TX | RX => {
                let id = queue_idx - TX;
                let mut s = self.shared.streams[id].lock().unwrap();
                while let Some(head) = queue.pop_avail(mem) {
                    let chain = queue.read_chain(mem, head).unwrap_or_default();
                    s.waiting.push_back(Piece::new(head, chain, id));
                }
                for piece in std::mem::take(&mut s.finished) {
                    Self::give_back(id, queue, mem, piece);
                    any = true;
                }
            }
            EVENT => {}
            _ => {}
        }
        any
    }

    fn follow_up_queue(&self, queue_idx: usize) -> Option<usize> {
        // Releasing a stream returns its pieces, which the guest waits for.
        match queue_idx {
            CONTROL => Some(TX),
            TX => Some(RX),
            _ => None,
        }
    }

    fn reset(&self) {
        for (id, s) in self.shared.streams.iter().enumerate() {
            let mut s = s.lock().unwrap();
            s.running = false;
            s.waiting.clear();
            s.finished.clear();
            self.shared.send(Work::Stop(id));
        }
    }
}

impl VirtioMmioDevice<VirtioSound> {
    /// Starts the thread that talks to the Mac's sound system. Opening it takes too long for a vCPU to wait.
    pub fn start(self: &Arc<Self>) {
        let Some(work) = self.backend().work.lock().unwrap().take() else { return };
        let device = self.clone();
        let run = move || {
            let mut open: [Option<audio::Stream>; 2] = [None, None];
            let sound = device.backend();
            for w in work {
                match w {
                    Work::Start(id) => {
                        let (format, running) = {
                            let s = sound.shared.streams[id].lock().unwrap();
                            (s.format, s.running)
                        };
                        if !running {
                            continue;
                        }
                        let shared = sound.shared.clone();
                        open[id] = None;
                        open[id] = Some(if id == PLAY {
                            audio::play(format, sound.muted, Box::new(move |out| shared.play(out)))
                        } else {
                            audio::record(format, sound.microphone, Box::new(move |heard| shared.record(heard)))
                        });
                    }
                    Work::Stop(id) => {
                        if !sound.shared.streams[id].lock().unwrap().running {
                            open[id] = None;
                        }
                    }
                    Work::Return(id) => device.kick(TX + id),
                }
            }
        };
        thread::Builder::new().name("audio".into()).spawn(run).expect("a thread");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 0x4000_0000;

    fn sound() -> VirtioSound {
        VirtioSound::new(Arc::new(GuestMemory::allocate(BASE, 1 << 16).unwrap()), true, false, None)
    }

    fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    #[test]
    fn describes_its_streams_and_checks_settings() {
        let s = sound();
        let info = s.control(&words(&[PCM_INFO, 0, 2, 32]));
        assert_eq!((info.len(), &info[..4]), (4 + 64, &OK.to_le_bytes()[..]));
        assert_eq!((info[4 + 24], info[36 + 24]), (0, 1));

        let params = |rate: u8, format: u8| {
            let mut m = words(&[PCM_SET_PARAMS, 0, 4096, 1024, 0]);
            m.extend_from_slice(&[2, format, rate, 0]);
            s.control(&m)
        };
        assert_eq!(params(6, FORMAT_S16), OK.to_le_bytes());
        assert_eq!(s.shared.streams[PLAY].lock().unwrap().format, Format { rate: 44100, channels: 2 });
        assert_eq!(params(6, 17), NOT_SUPPORTED.to_le_bytes());
        assert_eq!(params(200, FORMAT_S16), NOT_SUPPORTED.to_le_bytes());
        for m in [&[][..], &words(&[PCM_START]), &words(&[PCM_START, 9]), &words(&[PCM_SET_PARAMS, 0])] {
            assert_eq!(s.control(m), BAD_MESSAGE.to_le_bytes());
        }
    }

    #[test]
    fn pieces_are_played_in_order_and_returned_on_release() {
        let s = sound();
        let mem = &s.shared.mem;
        let read = |addr, len| Desc { addr, len, flags: 0, next: 0 };
        for n in 0..3u8 {
            // Handed over before it is filled, split in the middle of the stream's number.
            let at = BASE + n as u64 * 64;
            s.shared.streams[PLAY].lock().unwrap().waiting.push_back(Piece::new(n as u16, vec![read(at, 3), read(at + 32, 5)], PLAY));
            mem.write_slice(at + 33, &[n + 1; 4]).unwrap();
        }
        s.control(&words(&[PCM_START, 0]));
        let mut out = [9; 6];
        s.shared.play(&mut out);
        assert_eq!(out, [1, 1, 1, 1, 2, 2]);
        assert_eq!(s.shared.streams[PLAY].lock().unwrap().finished.len(), 1);
        let mut out = [9; 8];
        s.shared.play(&mut out);
        assert_eq!(out, [2, 2, 3, 3, 3, 3, 0, 0]);
        s.control(&words(&[PCM_RELEASE, 0]));
        assert_eq!(s.shared.streams[PLAY].lock().unwrap().finished.len(), 3);
    }

    #[test]
    fn recordings_leave_room_for_the_status() {
        let s = sound();
        let write = |addr, len| Desc { addr, len, flags: 2, next: 0 };
        let chain = vec![Desc { addr: BASE, len: 4, flags: 0, next: 0 }, write(BASE + 64, 6), write(BASE + 128, 8)];
        s.shared.streams[RECORD].lock().unwrap().waiting.push_back(Piece::new(0, chain, RECORD));
        s.control(&words(&[PCM_START, 1]));
        s.shared.record(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let mut got = [0; 6];
        s.shared.mem.read_slice(BASE + 64, &mut got).unwrap();
        assert_eq!(got, [1, 2, 3, 4, 5, 6]);
        assert_eq!(s.shared.mem.read_u32_le(BASE + 128), Some(0));
        assert_eq!(s.shared.streams[RECORD].lock().unwrap().finished[0].recorded, 6);
    }
}
