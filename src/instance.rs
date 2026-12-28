//! Ownership and live state of a device's data directory.
//!
//! `vm.state` in the directory is locked for as long as the VM runs, so a second VM cannot open the same disks, and
//! holds a few `key=value` lines that the launcher reads. The kernel drops the lock however the process ends, so an
//! unlocked file always means the device is off, whatever the file still says.

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::path::Path;

pub struct Claim {
    file: File,
    head: String,
}

impl Claim {
    pub fn take(dir: &Path, adb_port: u16) -> Result<Self, String> {
        let path = dir.join("vm.state");
        let file = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| format!("Cannot open {}: {e}", path.display()))?;
        // The launcher holds a shared lock for a moment each time it looks, so one refusal is not proof of a VM.
        let free = (0..5).any(|_| {
            let got = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
            if !got {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            got
        });
        if !free {
            return Err(format!("The device in {} is already running", dir.display()));
        }
        let claim = Self { file, head: format!("pid={}\nport={adb_port}\n", std::process::id()) };
        claim.write("");
        Ok(claim)
    }

    /// Records that Android finished booting, `secs` after start.
    pub fn booted(&self, secs: f64) {
        self.write(&format!("boot={secs:.2}\n"));
    }

    /// Records that the device is on its way down.
    pub fn stopping(&self) {
        self.write("stopping=1\n");
    }

    fn write(&self, tail: &str) {
        let mut f = &self.file;
        let _ = f.set_len(0);
        let _ = f.seek(SeekFrom::Start(0));
        let _ = f.write_all(format!("{}{tail}", self.head).as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_claim_fails_until_the_first_is_dropped() {
        let dir = std::env::temp_dir().join(format!("droidvm-claim-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = Claim::take(&dir, 5555).unwrap();
        first.booted(2.5);
        assert!(Claim::take(&dir, 5557).is_err());
        let state = std::fs::read_to_string(dir.join("vm.state")).unwrap();
        assert_eq!(state, format!("pid={}\nport=5555\nboot=2.50\n", std::process::id()));
        drop(first);
        assert!(Claim::take(&dir, 5557).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
