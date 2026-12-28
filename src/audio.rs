//! Playing and recording through CoreAudio.
//!
//! Both sides are pulled along by a clock: the Mac's sound device when it is used, else a timer of the same pace,
//! so that a muted guest behaves like one that is heard.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{mem, ptr, thread};

/// Signed 16-bit samples, channels interleaved.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Format {
    pub rate: u32,
    pub channels: u32,
}

impl Format {
    fn frame(&self) -> u32 {
        self.channels * 2
    }

    fn describe(&self) -> StreamDescription {
        StreamDescription {
            rate: self.rate as f64,
            format: u32::from_be_bytes(*b"lpcm"),
            flags: 4 | 8, // signed integers, packed
            bytes_per_packet: self.frame(),
            frames_per_packet: 1,
            bytes_per_frame: self.frame(),
            channels: self.channels,
            bits: 16,
            reserved: 0,
        }
    }
}

type Fill = Box<dyn FnMut(&mut [u8]) + Send>;
type Take = Box<dyn FnMut(&[u8]) + Send>;

/// Sound going one way until dropped.
pub struct Stream(#[allow(dead_code)] Kind);

#[allow(dead_code)]
enum Kind {
    Unit(OutputUnit),
    Queue(InputQueue),
    Timer(Timer),
}

/// Plays what `fill` produces. If the Mac has no sound output, or `muted`, it is thrown away at the same pace.
pub fn play(format: Format, muted: bool, fill: Fill) -> Stream {
    let fill = match muted {
        true => fill,
        false => match OutputUnit::start(format, fill) {
            Ok(unit) => return Stream(Kind::Unit(unit)),
            Err((status, fill)) => {
                eprintln!("[audio] cannot play on the Mac ({status}); staying silent");
                fill
            }
        },
    };
    Stream(Kind::Timer(Timer::start(format, fill)))
}

/// Passes on what the Mac's microphone hears, or silence without `microphone`.
pub fn record(format: Format, microphone: bool, mut take: Take) -> Stream {
    if microphone {
        match InputQueue::start(format, take) {
            Ok(queue) => return Stream(Kind::Queue(queue)),
            Err((status, back)) => {
                eprintln!("[audio] cannot record on the Mac ({status}); recording silence");
                take = back;
            }
        }
    }
    let silence = move |buf: &mut [u8]| {
        buf.fill(0);
        take(buf);
    };
    Stream(Kind::Timer(Timer::start(format, Box::new(silence))))
}

struct Timer(Arc<AtomicBool>);

impl Timer {
    fn start(format: Format, mut work: Fill) -> Self {
        const STEP: Duration = Duration::from_millis(10);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let mut buf = vec![0; (format.rate / 100 * format.frame()) as usize];
        thread::spawn(move || {
            let mut next = Instant::now();
            while !stopped.load(Ordering::Relaxed) {
                work(&mut buf);
                next += STEP;
                match next.checked_duration_since(Instant::now()) {
                    Some(wait) => thread::sleep(wait),
                    None => next = Instant::now(), // the Mac slept
                }
            }
        });
        Self(stop)
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[repr(C)]
struct StreamDescription {
    rate: f64,
    format: u32,
    flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels: u32,
    bits: u32,
    reserved: u32,
}

#[repr(C)]
struct ComponentDescription {
    kind: u32,
    subtype: u32,
    manufacturer: u32,
    flags: u32,
    mask: u32,
}

#[repr(C)]
struct BufferList {
    count: u32,
    /// The buffers behind it hold pointers, so they start at a multiple of 8.
    _pad: u32,
    channels: u32,
    size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct RenderCallback {
    call: unsafe extern "C" fn(*mut c_void, *mut u32, *const c_void, u32, u32, *mut BufferList) -> i32,
    context: *mut c_void,
}

#[repr(C)]
struct QueueBuffer {
    capacity: u32,
    data: *mut c_void,
    size: u32,
}

type InputCallback = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut QueueBuffer, *const c_void, u32, *const c_void);

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioComponentFindNext(after: *mut c_void, wanted: *const ComponentDescription) -> *mut c_void;
    fn AudioComponentInstanceNew(component: *mut c_void, out: *mut *mut c_void) -> i32;
    fn AudioComponentInstanceDispose(unit: *mut c_void) -> i32;
    fn AudioUnitSetProperty(unit: *mut c_void, id: u32, scope: u32, bus: u32, data: *const c_void, size: u32) -> i32;
    fn AudioUnitInitialize(unit: *mut c_void) -> i32;
    fn AudioOutputUnitStart(unit: *mut c_void) -> i32;
    fn AudioOutputUnitStop(unit: *mut c_void) -> i32;
    fn AudioQueueNewInput(
        format: *const StreamDescription, callback: InputCallback, context: *mut c_void, run_loop: *mut c_void,
        mode: *const c_void, flags: u32, out: *mut *mut c_void,
    ) -> i32;
    fn AudioQueueAllocateBuffer(queue: *mut c_void, size: u32, out: *mut *mut QueueBuffer) -> i32;
    fn AudioQueueEnqueueBuffer(queue: *mut c_void, buffer: *mut QueueBuffer, count: u32, packets: *const c_void) -> i32;
    fn AudioQueueStart(queue: *mut c_void, at: *const c_void) -> i32;
    fn AudioQueueDispose(queue: *mut c_void, now: u8) -> i32;
}

/// The Mac's default sound output. It follows when the user picks another one.
struct OutputUnit {
    unit: *mut c_void,
    fill: *mut Fill,
}

// The unit's functions may be called from any thread.
unsafe impl Send for OutputUnit {}

impl OutputUnit {
    fn start(format: Format, fill: Fill) -> Result<Self, (i32, Fill)> {
        const PROPERTY_FORMAT: u32 = 8;
        const PROPERTY_RENDER_CALLBACK: u32 = 23;
        const SCOPE_INPUT: u32 = 1;
        let wanted = ComponentDescription {
            kind: u32::from_be_bytes(*b"auou"),
            subtype: u32::from_be_bytes(*b"def "),
            manufacturer: u32::from_be_bytes(*b"appl"),
            flags: 0,
            mask: 0,
        };
        let mut this = Self { unit: ptr::null_mut(), fill: Box::into_raw(Box::new(fill)) };
        let callback = RenderCallback { call: render, context: this.fill as *mut c_void };
        let format = format.describe();
        // SAFETY: plain CoreAudio calls. `fill` stays alive until `drop` has disposed of the unit.
        let status = unsafe {
            let component = AudioComponentFindNext(ptr::null_mut(), &wanted);
            let set = |unit, id, data: *const c_void, size| AudioUnitSetProperty(unit, id, SCOPE_INPUT, 0, data, size as u32);
            match AudioComponentInstanceNew(component, &mut this.unit) {
                0 => [
                    set(this.unit, PROPERTY_FORMAT, &format as *const _ as *const _, mem::size_of_val(&format)),
                    set(this.unit, PROPERTY_RENDER_CALLBACK, &callback as *const _ as *const _, mem::size_of_val(&callback)),
                    AudioUnitInitialize(this.unit),
                    AudioOutputUnitStart(this.unit),
                ]
                .into_iter()
                .find(|s| *s != 0)
                .unwrap_or(0),
                e => e,
            }
        };
        match status {
            0 => Ok(this),
            e => {
                this.end();
                let fill = unsafe { *Box::from_raw(this.fill) };
                mem::forget(this);
                Err((e, fill))
            }
        }
    }

    fn end(&mut self) {
        if !self.unit.is_null() {
            unsafe {
                AudioOutputUnitStop(self.unit);
                AudioComponentInstanceDispose(self.unit);
            }
        }
    }
}

impl Drop for OutputUnit {
    fn drop(&mut self) {
        self.end();
        // SAFETY: the unit is gone, so nothing calls `fill` any more.
        drop(unsafe { Box::from_raw(self.fill) });
    }
}

unsafe extern "C" fn render(context: *mut c_void, _: *mut u32, _: *const c_void, _: u32, _: u32, out: *mut BufferList) -> i32 {
    // SAFETY: CoreAudio passes one interleaved buffer, and never calls this twice at once.
    unsafe {
        let fill = &mut *(context as *mut Fill);
        fill(std::slice::from_raw_parts_mut((*out).data as *mut u8, (*out).size as usize));
    }
    0
}

struct InputQueue {
    queue: *mut c_void,
    take: *mut Take,
}

unsafe impl Send for InputQueue {}

impl InputQueue {
    fn start(format: Format, take: Take) -> Result<Self, (i32, Take)> {
        let mut this = Self { queue: ptr::null_mut(), take: Box::into_raw(Box::new(take)) };
        let size = format.rate / 100 * format.frame();
        // SAFETY: as for the output unit.
        let status = unsafe {
            let context = this.take as *mut c_void;
            let mut status =
                AudioQueueNewInput(&format.describe(), hear, context, ptr::null_mut(), ptr::null(), 0, &mut this.queue);
            for _ in 0..4 {
                let mut buffer = ptr::null_mut();
                if status == 0 {
                    status = AudioQueueAllocateBuffer(this.queue, size, &mut buffer);
                }
                if status == 0 {
                    status = AudioQueueEnqueueBuffer(this.queue, buffer, 0, ptr::null());
                }
            }
            if status == 0 { AudioQueueStart(this.queue, ptr::null()) } else { status }
        };
        match status {
            0 => Ok(this),
            e => {
                this.end();
                let take = unsafe { *Box::from_raw(this.take) };
                mem::forget(this);
                Err((e, take))
            }
        }
    }

    fn end(&mut self) {
        if !self.queue.is_null() {
            unsafe { AudioQueueDispose(self.queue, 1) };
        }
    }
}

impl Drop for InputQueue {
    fn drop(&mut self) {
        self.end();
        drop(unsafe { Box::from_raw(self.take) });
    }
}

unsafe extern "C" fn hear(
    context: *mut c_void, queue: *mut c_void, buffer: *mut QueueBuffer, _: *const c_void, _: u32, _: *const c_void,
) {
    // SAFETY: CoreAudio passes a filled buffer that is ours until it is queued again.
    unsafe {
        let take = &mut *(context as *mut Take);
        take(std::slice::from_raw_parts((*buffer).data as *const u8, (*buffer).size as usize));
        AudioQueueEnqueueBuffer(queue, buffer, 0, ptr::null());
    }
}
