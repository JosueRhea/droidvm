use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::devices::MmioDevice;

const RTCDR: u64 = 0x000; // now
const RTCMR: u64 = 0x004; // alarm
const RTCLR: u64 = 0x008; // set
const RTCCR: u64 = 0x00c; // enabled

const PRIMECELL_ID: [u32; 8] = [0x31, 0x10, 0x04, 0x00, 0x0d, 0xf0, 0x05, 0xb1];

/// ARM's PL031 real-time clock, showing the Mac's time. Android reads it once while booting. Alarms never fire:
/// the guest does not sleep, so it needs none.
pub struct Pl031 {
    /// Seconds between the Mac's clock and what the guest set.
    offset: AtomicI64,
}

fn host_seconds() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

impl Pl031 {
    pub fn new() -> Self {
        Self { offset: AtomicI64::new(0) }
    }
}

impl MmioDevice for Pl031 {
    fn read(&self, offset: u64, _size: usize) -> u64 {
        match offset {
            RTCDR | RTCLR => (host_seconds() + self.offset.load(Ordering::Relaxed)) as u32 as u64,
            RTCCR => 1,
            0xfe0..=0xffc if offset & 3 == 0 => PRIMECELL_ID[((offset - 0xfe0) >> 2) as usize] as u64,
            RTCMR => 0,
            _ => 0,
        }
    }

    fn write(&self, offset: u64, _size: usize, value: u64) {
        if offset == RTCLR {
            self.offset.store(value as u32 as i64 - host_seconds(), Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_the_macs_time_until_set() {
        let rtc = Pl031::new();
        assert!((rtc.read(RTCDR, 4) as i64 - host_seconds()).abs() <= 1);
        rtc.write(RTCLR, 4, 1_000_000);
        assert!((1_000_000..=1_000_001).contains(&rtc.read(RTCDR, 4)));
    }
}
