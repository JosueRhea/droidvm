use crate::devices::MmioDevice;

/// A full battery on a charger. Without one, Android shows a question mark.
pub struct Battery;

impl MmioDevice for Battery {
    fn read(&self, offset: u64, _size: usize) -> u64 {
        match offset {
            0x08 => 1,         // on AC power
            0x0c => 4,         // status: full
            0x10 => 1,         // health: good
            0x14 => 1,         // present
            0x18 => 100,       // charge in percent
            0x1c => 5_000_000, // voltage in microvolts
            0x20 => 250,       // temperature in tenths of a degree
            0x24 => 3_000_000, // charge counter in microampere hours
            0x28 | 0x2c => 0,  // current
            0x30 => 5_000_000, // highest voltage
            0x34 => 3_000_000, // highest current
            _ => 0,            // interrupts: nothing ever changes
        }
    }

    fn write(&self, _offset: u64, _size: usize, _value: u64) {}
}
