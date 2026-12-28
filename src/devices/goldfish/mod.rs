//! The made-up hardware of Google's own emulator, which is all that system images before Android 14 know how to use.

pub mod address_space;
pub mod audio;
pub mod battery;
pub mod events;
pub mod pipe;

use std::sync::atomic::{AtomicBool, Ordering};

use crate::hv;

/// A level-triggered interrupt line that only tells the interrupt controller about changes.
struct Irq {
    intid: u32,
    raised: AtomicBool,
}

impl Irq {
    fn new(intid: u32) -> Self {
        Self { intid, raised: AtomicBool::new(false) }
    }

    /// Call with the device's lock held, or two threads may leave the line in the wrong state.
    fn set(&self, raised: bool) {
        if self.raised.swap(raised, Ordering::AcqRel) != raised {
            let _ = hv::gic_set_spi(self.intid, raised);
        }
    }
}
