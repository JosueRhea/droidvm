use std::fs::File;
use std::io::{self, Write};
use std::sync::Mutex;

use crate::devices::virtio::{VirtQueue, VirtioBackend};
use crate::mem::GuestMemory;

const VIRTIO_ID_CONSOLE: u32 = 3;

pub enum ConsoleSink {
    Stdout,
    Discard,
    File(Mutex<File>),
}

/// VirtIO console (`hvc0` / `hvc1`) streaming guest output to stdout, a log file, or discard.
pub struct VirtioConsole {
    sink: ConsoleSink,
}

impl VirtioConsole {
    pub fn stdout() -> Self {
        Self {
            sink: ConsoleSink::Stdout,
        }
    }

    pub fn discard() -> Self {
        Self {
            sink: ConsoleSink::Discard,
        }
    }

    pub fn to_file(file: File) -> Self {
        Self {
            sink: ConsoleSink::File(Mutex::new(file)),
        }
    }
}

impl VirtioBackend for VirtioConsole {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_CONSOLE
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_max_sizes(&self) -> &[u16] {
        // queue 0 = rx, queue 1 = tx
        &[64, 64]
    }

    fn read_config(&self, _offset: u64, _size: usize) -> u64 {
        0
    }

    fn process_queue(&self, queue_idx: usize, queue: &mut VirtQueue, mem: &GuestMemory) -> bool {
        if queue_idx != 1 {
            return false;
        }
        let mut any = false;
        while let Some(head) = queue.pop_avail(mem) {
            if let Some(chain) = queue.read_chain(mem, head) {
                match &self.sink {
                    ConsoleSink::Stdout => {
                        let mut out = io::stdout().lock();
                        for d in &chain {
                            if let Some(src) = mem.gpa_to_host(d.addr, d.len as usize) {
                                let slice =
                                    unsafe { std::slice::from_raw_parts(src, d.len as usize) };
                                let _ = out.write_all(slice);
                            }
                        }
                        let _ = out.flush();
                    }
                    ConsoleSink::File(f) => {
                        if let Ok(mut guard) = f.lock() {
                            for d in &chain {
                                if let Some(src) = mem.gpa_to_host(d.addr, d.len as usize) {
                                    let slice =
                                        unsafe { std::slice::from_raw_parts(src, d.len as usize) };
                                    let _ = guard.write_all(slice);
                                }
                            }
                        }
                    }
                    ConsoleSink::Discard => {}
                }
            }
            let _ = queue.push_used(mem, head, 0);
            any = true;
        }
        any
    }
}
