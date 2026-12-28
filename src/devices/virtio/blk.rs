use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::devices::virtio::{VirtQueue, VirtioBackend};
use crate::mem::GuestMemory;

const VIRTIO_ID_BLOCK: u32 = 2;

const VIRTIO_BLK_F_SIZE_MAX: u64 = 1 << 1;
const VIRTIO_BLK_F_SEG_MAX: u64 = 1 << 2;
const VIRTIO_BLK_F_RO: u64 = 1 << 5;
const VIRTIO_BLK_F_BLK_SIZE: u64 = 1 << 6;
const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;
const VIRTIO_BLK_F_DISCARD: u64 = 1 << 13;

const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;
const VIRTIO_BLK_T_GET_ID: u32 = 8;
const VIRTIO_BLK_T_DISCARD: u32 = 11;

/// Space is given back to the Mac in pieces of this size.
const BLOCK: u64 = 4096;

const VIRTIO_BLK_S_OK: u8 = 0;
const VIRTIO_BLK_S_IOERR: u8 = 1;
const VIRTIO_BLK_S_UNSUPP: u8 = 2;

extern "C" {
    fn clonefile(
        src: *const libc::c_char,
        dst: *const libc::c_char,
        flags: u32,
    ) -> libc::c_int;
}

/// Instant, zero-copy APFS Copy-on-Write clone (replaces QEMU qcow2 overlays).
#[allow(dead_code)]
pub fn apfs_clone_disk(src: &Path, dst: &Path) -> io::Result<()> {
    let c_src = CString::new(src.to_string_lossy().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid src path"))?;
    let c_dst = CString::new(dst.to_string_lossy().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid dst path"))?;
    let ret = unsafe { clonefile(c_src.as_ptr(), c_dst.as_ptr(), 0) };
    if ret == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub struct VirtioBlk {
    file: File,
    capacity_sectors: u64,
    read_only: bool,
    unsafe_cache: bool,
    serial: String,
    config: [u8; 64],
    /// Text the guest sees in place of what the file says, and where.
    substitute: Option<(u64, Vec<u8>)>,
}

impl VirtioBlk {
    pub fn open(path: &Path, read_only: bool, serial: impl Into<String>) -> io::Result<Self> {
        let file = if read_only {
            OpenOptions::new().read(true).open(path)?
        } else {
            OpenOptions::new().read(true).write(true).open(path)?
        };
        let len = file.metadata()?.len();
        let capacity_sectors = len / 512;

        let mut config = [0u8; 64];
        config[0..8].copy_from_slice(&capacity_sectors.to_le_bytes());
        config[8..12].copy_from_slice(&(1024 * 1024u32).to_le_bytes()); // size_max
        config[12..16].copy_from_slice(&128u32.to_le_bytes()); // seg_max
        config[20..24].copy_from_slice(&512u32.to_le_bytes()); // blk_size
        config[36..40].copy_from_slice(&(1u32 << 22).to_le_bytes()); // max_discard_sectors: 2 GiB
        config[40..44].copy_from_slice(&64u32.to_le_bytes()); // max_discard_seg
        config[44..48].copy_from_slice(&(BLOCK as u32 / 512).to_le_bytes()); // discard_sector_alignment

        Ok(Self {
            file,
            capacity_sectors,
            read_only,
            unsafe_cache: true,
            serial: serial.into(),
            config,
            substitute: None,
        })
    }

    /// Lets the guest read `new` where the file says `old`, which leaves the file as it is. Both are equally long.
    pub fn substitute(&mut self, old: &[u8], new: &[u8]) {
        assert_eq!(old.len(), new.len());
        self.substitute = crate::storage::find(&self.file, old).map(|at| (at, new.to_vec()));
    }

    /// Reads one piece. What lies behind the end of the file is empty.
    fn read(&self, offset: u64, into: &mut [u8]) {
        if self.file.read_exact_at(into, offset).is_err() {
            into.fill(0);
        }
        if let Some((at, text)) = &self.substitute {
            let start = offset.max(*at);
            let end = (offset + into.len() as u64).min(at + text.len() as u64);
            if start < end {
                into[(start - offset) as usize..(end - offset) as usize]
                    .copy_from_slice(&text[(start - at) as usize..(end - at) as usize]);
            }
        }
    }

    pub fn capacity_bytes(&self) -> u64 {
        self.capacity_sectors * 512
    }

    pub fn try_clone_file(&self) -> io::Result<File> {
        self.file.try_clone()
    }

    /// Gives the space of a range back to the Mac. It reads as zeros from then on.
    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        let end = offset.saturating_add(len);
        if end > self.capacity_bytes() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let (start, end) = (offset.next_multiple_of(BLOCK), end / BLOCK * BLOCK);
        if start >= end {
            return Ok(());
        }
        let hole = libc::fpunchhole_t { fp_flags: 0, reserved: 0, fp_offset: start as i64, fp_length: (end - start) as i64 };
        // SAFETY: the kernel only reads `hole`.
        match unsafe { libc::fcntl(self.file.as_raw_fd(), libc::F_PUNCHHOLE, &hole) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

impl VirtioBackend for VirtioBlk {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_BLOCK
    }

    fn features(&self) -> u64 {
        let mut f = VIRTIO_BLK_F_SIZE_MAX
            | VIRTIO_BLK_F_SEG_MAX
            | VIRTIO_BLK_F_BLK_SIZE
            | VIRTIO_BLK_F_FLUSH;
        if self.read_only {
            f |= VIRTIO_BLK_F_RO;
        } else {
            f |= VIRTIO_BLK_F_DISCARD;
        }
        f
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[256]
    }

    fn read_config(&self, offset: u64, size: usize) -> u64 {
        let off = offset as usize;
        if off + size > self.config.len() {
            return 0;
        }
        let mut bytes = [0u8; 8];
        bytes[..size].copy_from_slice(&self.config[off..off + size]);
        u64::from_le_bytes(bytes)
    }

    fn process_queue(&self, _queue_idx: usize, queue: &mut VirtQueue, mem: &GuestMemory) -> bool {
        let mut any = false;
        while let Some(head) = queue.pop_avail(mem) {
            let Some(chain) = queue.read_chain(mem, head) else {
                break;
            };
            if chain.len() < 2 {
                let _ = queue.push_used(mem, head, 0);
                any = true;
                continue;
            }

            let hdr = &chain[0];
            let status_desc = chain.last().unwrap();
            let data_descs = &chain[1..chain.len() - 1];

            let mut hdr_bytes = [0u8; 16];
            if hdr.len < 16 || mem.read_slice(hdr.addr, &mut hdr_bytes).is_none() {
                let _ = mem.write_slice(status_desc.addr, &[VIRTIO_BLK_S_IOERR]);
                let _ = queue.push_used(mem, head, 1);
                any = true;
                continue;
            }

            let req_type = u32::from_le_bytes(hdr_bytes[0..4].try_into().unwrap());
            let sector = u64::from_le_bytes(hdr_bytes[8..16].try_into().unwrap());
            let mut file_off = sector.saturating_mul(512);
            let mut total_written = 0u32;
            let mut status = VIRTIO_BLK_S_OK;

            match req_type {
                VIRTIO_BLK_T_IN => {
                    for d in data_descs {
                        if !d.is_write_only() {
                            status = VIRTIO_BLK_S_IOERR;
                            break;
                        }
                        if let Some(dst) = mem.gpa_to_host(d.addr, d.len as usize) {
                            let slice =
                                unsafe { std::slice::from_raw_parts_mut(dst, d.len as usize) };
                            self.read(file_off, slice);
                            file_off += d.len as u64;
                            total_written += d.len;
                        } else {
                            status = VIRTIO_BLK_S_IOERR;
                            break;
                        }
                    }
                }
                VIRTIO_BLK_T_OUT => {
                    if self.read_only {
                        status = VIRTIO_BLK_S_IOERR;
                    } else {
                        for d in data_descs {
                            if let Some(src) = mem.gpa_to_host(d.addr, d.len as usize) {
                                let slice =
                                    unsafe { std::slice::from_raw_parts(src, d.len as usize) };
                                if self.file.write_all_at(slice, file_off).is_err() {
                                    status = VIRTIO_BLK_S_IOERR;
                                    break;
                                }
                                file_off += d.len as u64;
                            } else {
                                status = VIRTIO_BLK_S_IOERR;
                                break;
                            }
                        }
                    }
                }
                VIRTIO_BLK_T_FLUSH => {
                    if !self.read_only && !self.unsafe_cache && self.file.sync_data().is_err() {
                        status = VIRTIO_BLK_S_IOERR;
                    }
                }
                VIRTIO_BLK_T_DISCARD if !self.read_only => {
                    let mut ranges = Vec::new();
                    for d in data_descs {
                        mem.append_to(d.addr, (d.len as usize).min(4096), &mut ranges);
                    }
                    for r in ranges.chunks_exact(16) {
                        let sector = u64::from_le_bytes(r[..8].try_into().unwrap());
                        let sectors = u32::from_le_bytes(r[8..12].try_into().unwrap()) as u64;
                        if self.discard(sector.saturating_mul(512), sectors * 512).is_err() {
                            status = VIRTIO_BLK_S_IOERR;
                        }
                    }
                }
                VIRTIO_BLK_T_GET_ID => {
                    if let Some(d) = data_descs.first() {
                        let mut id = [0u8; 20];
                        let s = self.serial.as_bytes();
                        let n = s.len().min(20);
                        id[..n].copy_from_slice(&s[..n]);
                        let copy_len = (d.len as usize).min(20);
                        let _ = mem.write_slice(d.addr, &id[..copy_len]);
                        total_written += copy_len as u32;
                    }
                }
                _ => {
                    status = VIRTIO_BLK_S_UNSUPP;
                }
            }

            let _ = mem.write_slice(status_desc.addr, &[status]);
            let _ = queue.push_used(mem, head, total_written + 1);
            any = true;
        }
        any
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn shows_other_text_than_the_file() {
        let path = std::env::temp_dir().join(format!("droidvm-blk-text-{}", std::process::id()));
        std::fs::write(&path, b"....must...").unwrap();
        let mut blk = VirtioBlk::open(&path, true, "test").unwrap();
        blk.substitute(b"none", b"NONE");
        blk.substitute(b"must", b"may ");
        let read = |at, len| {
            let mut piece = vec![0; len];
            blk.read(at, &mut piece);
            String::from_utf8(piece).unwrap()
        };
        assert_eq!([read(0, 11), read(0, 5), read(6, 3), read(8, 3)], ["....may ...", "....m", "y .", "..."]);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn discarded_space_goes_back_to_the_mac() {
        let path = std::env::temp_dir().join(format!("droidvm-blk-{}", std::process::id()));
        std::fs::write(&path, vec![7u8; 1 << 20]).unwrap();
        let blk = VirtioBlk::open(&path, false, "test").unwrap();
        let used = || std::fs::metadata(&path).unwrap().blocks() * 512;
        let before = used();
        // Not on a block boundary: only the whole blocks inside may go.
        blk.discard(1000, (1 << 19) - 1000).unwrap();
        assert!(used() <= before - (1 << 19) + 2 * BLOCK, "{before} to {}", used());
        let data = std::fs::read(&path).unwrap();
        assert!(data[..BLOCK as usize].iter().all(|&b| b == 7));
        assert!(data[BLOCK as usize..1 << 19].iter().all(|&b| b == 0));
        assert!(data[1 << 19..].iter().all(|&b| b == 7));
        assert!(blk.discard(1 << 20, 4096).is_err());
        std::fs::remove_file(&path).unwrap();
    }
}
