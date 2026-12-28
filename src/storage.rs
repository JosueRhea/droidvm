use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::devices::virtio::blk::apfs_clone_disk;

fn find_mke2fs() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    let candidates = [
        PathBuf::from(&home).join("Library/Android/sdk/platform-tools/mke2fs"),
        PathBuf::from(&home).join("Library/Android/sdk/emulator/bin64/mkfs.ext4"),
        PathBuf::from("/opt/homebrew/opt/e2fsprogs/sbin/mke2fs"),
    ];
    candidates.into_iter().find(|p| p.exists())
}

fn cache_dir() -> io::Result<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    let dir = PathBuf::from(home).join(".cache/droidvm/templates");
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Ensures a cached, sparse ext4 template image exists, then APFS-clones (`clonefile`) it
/// into `dst` in <1ms with zero extra disk usage until blocks are modified.
pub fn provision_ext4_disk(
    name: &str,
    size_mb: u64,
    features: &str,
    dst: &Path,
) -> io::Result<()> {
    let tpl_dir = cache_dir()?;
    let tpl = tpl_dir.join(format!("{name}-{size_mb}m.ext4"));

    if !tpl.exists() {
        let tmp = tpl_dir.join(format!(".{name}-{size_mb}m.ext4.tmp.{}", std::process::id()));
        {
            let f = File::create(&tmp)?;
            f.set_len(size_mb * 1024 * 1024)?;
        }

        if let Some(mke2fs) = find_mke2fs() {
            let mut cmd = Command::new(&mke2fs);
            cmd.args(["-t", "ext4", "-b", "4096", "-F"]);
            if !features.is_empty() {
                cmd.args(["-O", features]);
            }
            cmd.arg(&tmp);
            let out = cmd.output()?;
            if !out.status.success() {
                let _ = fs::remove_file(&tmp);
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!(
                        "mke2fs failed: {}",
                        String::from_utf8_lossy(&out.stderr)
                    ),
                ));
            }
            eprintln!(
                "[droidvm] Created cached ext4 template {} ({size_mb} MiB)",
                tpl.display()
            );
        } else {
            eprintln!(
                "[droidvm] Warning: mke2fs not found; leaving {} unformatted",
                tpl.display()
            );
        }
        fs::rename(&tmp, &tpl)?;
    }

    if dst.exists() {
        let _ = fs::remove_file(dst);
    }
    apfs_clone_disk(&tpl, dst)
}
