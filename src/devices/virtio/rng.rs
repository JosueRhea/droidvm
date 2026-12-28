use std::fs::File;
use std::io::Read;

use crate::devices::virtio::{VirtQueue, VirtioBackend};
use crate::mem::GuestMemory;

const VIRTIO_ID_RNG: u32 = 4;

pub struct VirtioRng {
    urandom: File,
}

impl VirtioRng {
    pub fn new() -> std::io::Result<Self> {
        Ok(Self {
            urandom: File::open("/dev/urandom")?,
        })
    }
}

impl VirtioBackend for VirtioRng {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_RNG
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[64]
    }

    fn read_config(&self, _offset: u64, _size: usize) -> u64 {
        0
    }

    fn process_queue(&self, _queue_idx: usize, queue: &mut VirtQueue, mem: &GuestMemory) -> bool {
        let mut any = false;
        let mut urandom = &self.urandom;
        while let Some(head) = queue.pop_avail(mem) {
            let Some(chain) = queue.read_chain(mem, head) else {
                break;
            };
            let mut total = 0u32;
            for d in &chain {
                if d.is_write_only() {
                    if let Some(dst) = mem.gpa_to_host(d.addr, d.len as usize) {
                        let slice = unsafe { std::slice::from_raw_parts_mut(dst, d.len as usize) };
                        if urandom.read_exact(slice).is_ok() {
                            total += d.len;
                        }
                    }
                }
            }
            let _ = queue.push_used(mem, head, total);
            any = true;
        }
        any
    }
}
