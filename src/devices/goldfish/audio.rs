use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::thread;

use super::Irq;
use crate::audio::{self, Format};
use crate::devices::MmioDevice;
use crate::mem::GuestMemory;

const PLAY: Format = Format { rate: 44100, channels: 2 };
const RECORD: Format = Format { rate: 8000, channels: 1 };

const BUFFER_1_EMPTY: u32 = 1;
const BUFFER_2_EMPTY: u32 = 2;
const RECORDED: u32 = 4;

const LARGEST: usize = 1 << 16;

/// The sound card of Android 9 and older: two buffers that are played in turns, and one to record into.
pub struct GoldfishAudio {
    mem: Arc<GuestMemory>,
    shared: Arc<Shared>,
    muted: bool,
    microphone: bool,
    copy: Mutex<Option<File>>,
}

struct Shared {
    mem: Arc<GuestMemory>,
    irq: Irq,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    status: u32,
    enabled: u32,
    /// Where the guest puts sound to play, and wants recordings.
    buffers: [u64; 3],
    /// What is still to be played of which buffer.
    playing: VecDeque<(u32, VecDeque<u8>)>,
    /// How much the guest wants to record, and what there is of it.
    wanted: usize,
    recorded: Vec<u8>,
    player: Option<audio::Stream>,
    recorder: Option<audio::Stream>,
}

impl Shared {
    fn raise(&self, st: &mut State, what: u32) {
        st.status |= what;
        self.irq.set(st.status & st.enabled != 0);
    }

    fn play(&self, out: &mut [u8]) {
        let mut st = self.state.lock().unwrap();
        let mut done = 0;
        while let Some((buffer, data)) = st.playing.front_mut().filter(|_| done < out.len()) {
            let n = data.len().min(out.len() - done);
            for (to, from) in out[done..].iter_mut().zip(data.drain(..n)) {
                *to = from;
            }
            done += n;
            if data.is_empty() {
                let empty = *buffer;
                st.playing.pop_front();
                self.raise(&mut st, empty);
            }
        }
        out[done..].fill(0);
    }

    fn record(&self, heard: &[u8]) {
        let mut st = self.state.lock().unwrap();
        if st.wanted == 0 {
            return;
        }
        let n = heard.len().min(st.wanted - st.recorded.len());
        st.recorded.extend_from_slice(&heard[..n]);
        if st.recorded.len() == st.wanted {
            let _ = self.mem.write_slice(st.buffers[2], &st.recorded);
            st.wanted = 0;
            self.raise(&mut st, RECORDED);
        }
    }
}

impl GoldfishAudio {
    pub fn new(mem: Arc<GuestMemory>, intid: u32, muted: bool, microphone: bool, copy: Option<File>) -> Self {
        let shared = Arc::new(Shared { mem: mem.clone(), irq: Irq::new(intid), state: Mutex::default() });
        Self { mem, shared, muted, microphone, copy: Mutex::new(copy) }
    }

    fn start_playing(&self, buffer: usize, len: usize) {
        let mut data = Vec::new();
        let mut st = self.shared.state.lock().unwrap();
        self.mem.append_to(st.buffers[buffer], len.min(LARGEST), &mut data);
        if let Some(f) = &mut *self.copy.lock().unwrap() {
            let _ = f.write_all(&data);
        }
        st.playing.push_back(([BUFFER_1_EMPTY, BUFFER_2_EMPTY][buffer], data.into()));
        if st.player.is_none() {
            let shared = self.shared.clone();
            st.player = Some(audio::play(PLAY, self.muted, Box::new(move |out| shared.play(out))));
        }
    }

    fn start_recording(&self, len: usize) {
        let mut st = self.shared.state.lock().unwrap();
        st.wanted = len.min(LARGEST);
        st.recorded.clear();
        if st.recorder.is_none() {
            let shared = self.shared.clone();
            st.recorder = Some(audio::record(RECORD, self.microphone, Box::new(move |heard| shared.record(heard))));
        }
    }
}

impl MmioDevice for GoldfishAudio {
    fn read(&self, offset: u64, _size: usize) -> u64 {
        let mut st = self.shared.state.lock().unwrap();
        match offset {
            0x00 => {
                let status = st.status & st.enabled;
                st.status &= !status;
                self.shared.irq.set(false);
                status as u64
            }
            0x18 => 1, // can record
            0x24 => st.recorded.len() as u64,
            _ => 0,
        }
    }

    fn write(&self, offset: u64, _size: usize, value: u64) {
        let mut st = self.shared.state.lock().unwrap();
        let low = |old: u64| old & !0xffff_ffff | value & 0xffff_ffff;
        let high = |old: u64| old & 0xffff_ffff | value << 32;
        match offset {
            0x04 => {
                st.enabled = value as u32;
                self.shared.raise(&mut st, 0);
                if value == 0 {
                    // The guest closed the device. Streams wait for their callback to end, which may want the lock.
                    let streams = (st.player.take(), st.recorder.take());
                    st.playing.clear();
                    st.wanted = 0;
                    drop(st);
                    thread::spawn(move || drop(streams));
                }
            }
            0x08 => st.buffers[0] = low(st.buffers[0]),
            0x28 => st.buffers[0] = high(st.buffers[0]),
            0x0c => st.buffers[1] = low(st.buffers[1]),
            0x30 => st.buffers[1] = high(st.buffers[1]),
            0x1c => st.buffers[2] = low(st.buffers[2]),
            0x34 => st.buffers[2] = high(st.buffers[2]),
            0x10 | 0x14 => {
                drop(st);
                self.start_playing((offset == 0x14) as usize, value as usize);
            }
            0x20 => {
                drop(st);
                self.start_recording(value as usize);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plays_buffers_in_turn_and_reports_them_empty() {
        let mem = Arc::new(GuestMemory::allocate(0x4000_0000, 1 << 16).unwrap());
        let dev = GoldfishAudio::new(mem.clone(), 42, true, false, None);
        dev.write(0x08, 4, 0x4000_0000);
        dev.write(0x0c, 4, 0x4000_1000);
        dev.write(0x04, 4, 7);
        // Queued by hand rather than through the timer, which would race with this test.
        let mut st = dev.shared.state.lock().unwrap();
        st.playing.push_back((BUFFER_1_EMPTY, vec![1; 4].into()));
        st.playing.push_back((BUFFER_2_EMPTY, vec![2; 4].into()));
        drop(st);
        let mut out = [9; 6];
        dev.shared.play(&mut out);
        assert_eq!(out, [1, 1, 1, 1, 2, 2]);
        assert_eq!((dev.read(0, 4), dev.read(0, 4)), (BUFFER_1_EMPTY as u64, 0));
        dev.shared.play(&mut out);
        assert_eq!(out, [2, 2, 0, 0, 0, 0]);
        assert_eq!(dev.read(0, 4), BUFFER_2_EMPTY as u64);
    }
}
