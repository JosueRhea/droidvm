use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

use flate2::read::GzDecoder;
use thiserror::Error;

use crate::mem::GuestMemory;

#[derive(Debug, Error)]
pub enum BootError {
    #[error("I/O error reading `{path}`: {source}")]
    Io { path: String, source: io::Error },
    #[error("Invalid ARM64 Linux Image header (missing ARM\\x64 magic at offset 0x38)")]
    InvalidKernelHeader,
    #[error("Guest memory too small to load `{what}` at 0x{addr:x} ({size} bytes)")]
    OutOfMemory {
        what: &'static str,
        addr: u64,
        size: usize,
    },
}

pub struct LoadedKernel {
    pub entry_ipa: u64,
    pub end_ipa: u64,
}

/// Loads an ARM64 Linux kernel (`Image` or gzipped `kernel-ranchu`) according to the
/// ARM64 Linux boot protocol (2 MiB aligned base + `text_offset`).
pub fn load_kernel(mem: &GuestMemory, path: &Path) -> Result<LoadedKernel, BootError> {
    let io_err = |source| BootError::Io {
        path: path.display().to_string(),
        source,
    };
    let mut file = BufReader::new(File::open(path).map_err(io_err)?);
    let gzipped = file.fill_buf().map_err(io_err)?.starts_with(&[0x1f, 0x8b]);
    let mut image: Box<dyn Read> = if gzipped {
        Box::new(GzDecoder::new(file))
    } else {
        Box::new(file)
    };

    let mut header = [0u8; 64];
    image.read_exact(&mut header).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => BootError::InvalidKernelHeader,
        _ => io_err(e),
    })?;
    if &header[0x38..0x3c] != b"ARM\x64" {
        return Err(BootError::InvalidKernelHeader);
    }

    let text_offset = u64::from_le_bytes(header[8..16].try_into().unwrap());
    let image_size = u64::from_le_bytes(header[16..24].try_into().unwrap());
    let effective_offset = if image_size == 0 {
        0x8_0000
    } else {
        text_offset
    };

    // Place kernel at RAM_BASE (which is 2 MiB aligned) + text_offset
    let entry_ipa = mem.base_ipa() + effective_offset;

    // Stream it in: malloc never returns freed whole-image buffers (~64 MB) to the system.
    let mut chunk = vec![0u8; 256 * 1024];
    chunk[..header.len()].copy_from_slice(&header);
    let mut filled = header.len();
    let mut loaded = 0usize;
    while filled > 0 {
        mem.write_slice(entry_ipa + loaded as u64, &chunk[..filled])
            .ok_or(BootError::OutOfMemory {
                what: "kernel",
                addr: entry_ipa,
                size: loaded + filled,
            })?;
        loaded += filled;
        filled = loop {
            match image.read(&mut chunk) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                r => break r.map_err(io_err)?,
            }
        };
    }

    let total_span = (image_size as usize).max(loaded);
    Ok(LoadedKernel {
        entry_ipa,
        end_ipa: entry_ipa + total_span as u64,
    })
}

/// Packs files the way the kernel reads a ramdisk (cpio, "newc"), with the folders they are in.
fn pack(files: &[(&str, &str)]) -> Vec<u8> {
    let mut archive = Vec::new();
    let mut add = |name: &str, mode: u32, data: &[u8]| {
        archive.extend_from_slice(b"070701");
        // inode, mode, owner, group, links, time, size, 4 device numbers, name length, checksum
        for field in [0, mode, 0, 0, 1, 0, data.len() as u32, 0, 0, 0, 0, name.len() as u32 + 1, 0] {
            archive.extend_from_slice(format!("{field:08x}").as_bytes());
        }
        archive.extend_from_slice(name.as_bytes());
        archive.push(0);
        archive.resize(archive.len().next_multiple_of(4), 0);
        archive.extend_from_slice(data);
        archive.resize(archive.len().next_multiple_of(4), 0);
    };
    for (path, text) in files {
        for (end, _) in path.match_indices('/') {
            add(&path[..end], 0o040755, b"");
        }
        add(path, 0o100644, text.as_bytes());
    }
    add("TRAILER!!!", 0, b"");
    archive
}

/// Loads `ramdisk.img`, adds a few files to it and optionally appends a Linux `#BOOTCONFIG` trailer.
/// Note: Linux requires initrd size to be 4-byte aligned before appending bootconfig,
/// and bootconfig payload itself padded with NUL bytes to a 4-byte boundary.
pub fn load_initrd(
    mem: &GuestMemory,
    path: &Path,
    load_ipa: u64,
    additions: &[(&str, &str)],
    bootconfig: Option<&str>,
) -> Result<(u64, u64), BootError> {
    let mut data = Vec::new();
    File::open(path)
        .and_then(|mut f| f.read_to_end(&mut data))
        .map_err(|e| BootError::Io {
            path: path.display().to_string(),
            source: e,
        })?;

    if !additions.is_empty() {
        data.resize(data.len().next_multiple_of(4), 0);
        data.extend(pack(additions));
    }

    if let Some(bc) = bootconfig {
        if !bc.is_empty() {
            // Align initrd to 4 bytes before bootconfig
            while data.len() % 4 != 0 {
                data.push(0);
            }
            let mut bc_bytes = bc.as_bytes().to_vec();
            if !bc_bytes.ends_with(b"\n") {
                bc_bytes.push(b'\n');
            }
            bc_bytes.push(0); // NUL terminator
            while bc_bytes.len() % 4 != 0 {
                bc_bytes.push(0);
            }
            let bc_size = bc_bytes.len() as u32;
            let csum: u32 = bc_bytes.iter().fold(0u32, |acc, &b| acc.wrapping_add(b as u32));
            data.extend_from_slice(&bc_bytes);
            data.extend_from_slice(&bc_size.to_le_bytes());
            data.extend_from_slice(&csum.to_le_bytes());
            data.extend_from_slice(b"#BOOTCONFIG\n");
        }
    }

    let len = data.len();
    mem.write_slice(load_ipa, &data)
        .ok_or(BootError::OutOfMemory {
            what: "initrd",
            addr: load_ipa,
            size: len,
        })?;

    Ok((load_ipa, load_ipa + len as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_files_with_their_folders() {
        let dir = std::env::temp_dir().join(format!("droidvm-cpio-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.cpio"), pack(&[("x/y/z.rc", "hello\n")])).unwrap();
        let ok = std::process::Command::new("cpio").args(["-id", "--quiet", "-F", "a.cpio"]).current_dir(&dir).status();
        assert!(ok.unwrap().success());
        assert_eq!(std::fs::read_to_string(dir.join("x/y/z.rc")).unwrap(), "hello\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
