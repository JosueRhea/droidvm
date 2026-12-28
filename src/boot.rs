use std::fs::{self, File};
use std::io::{self, Read};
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
    let raw = fs::read(path).map_err(|e| BootError::Io {
        path: path.display().to_string(),
        source: e,
    })?;

    let image = if raw.len() >= 2 && raw[0] == 0x1f && raw[1] == 0x8b {
        let mut dec = GzDecoder::new(&raw[..]);
        let mut out = Vec::with_capacity(48 * 1024 * 1024);
        dec.read_to_end(&mut out).map_err(|e| BootError::Io {
            path: path.display().to_string(),
            source: e,
        })?;
        out
    } else {
        raw
    };

    if image.len() < 64 || &image[0x38..0x3c] != b"ARM\x64" {
        return Err(BootError::InvalidKernelHeader);
    }

    let text_offset = u64::from_le_bytes(image[8..16].try_into().unwrap());
    let image_size = u64::from_le_bytes(image[16..24].try_into().unwrap());
    let effective_offset = if image_size == 0 {
        0x8_0000
    } else {
        text_offset
    };

    // Place kernel at RAM_BASE (which is 2 MiB aligned) + text_offset
    let entry_ipa = mem.base_ipa() + effective_offset;
    let total_span = (image_size as usize).max(image.len());
    mem.write_slice(entry_ipa, &image)
        .ok_or(BootError::OutOfMemory {
            what: "kernel",
            addr: entry_ipa,
            size: image.len(),
        })?;

    Ok(LoadedKernel {
        entry_ipa,
        end_ipa: entry_ipa + total_span as u64,
    })
}

/// Loads `ramdisk.img` and optionally appends a Linux `#BOOTCONFIG` trailer.
/// Note: Linux requires initrd size to be 4-byte aligned before appending bootconfig,
/// and bootconfig payload itself padded with NUL bytes to a 4-byte boundary.
pub fn load_initrd(
    mem: &GuestMemory,
    path: &Path,
    load_ipa: u64,
    bootconfig: Option<&str>,
) -> Result<(u64, u64), BootError> {
    let mut data = Vec::new();
    File::open(path)
        .and_then(|mut f| f.read_to_end(&mut data))
        .map_err(|e| BootError::Io {
            path: path.display().to_string(),
            source: e,
        })?;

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
