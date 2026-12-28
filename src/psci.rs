use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};

// SMCCC / PSCI function IDs
pub const SMCCC_VERSION: u32 = 0x8000_0000;
pub const SMCCC_ARCH_FEATURES: u32 = 0x8000_0001;

pub const PSCI_VERSION: u32 = 0x8400_0000;
pub const PSCI_CPU_OFF: u32 = 0x8400_0002;
pub const PSCI_CPU_ON_32: u32 = 0x8400_0003;
pub const PSCI_CPU_ON_64: u32 = 0xc400_0003;
pub const PSCI_AFFINITY_INFO_32: u32 = 0x8400_0004;
pub const PSCI_AFFINITY_INFO_64: u32 = 0xc400_0004;
pub const PSCI_SYSTEM_OFF: u32 = 0x8400_0008;
pub const PSCI_SYSTEM_RESET: u32 = 0x8400_0009;
pub const PSCI_FEATURES: u32 = 0x8400_000a;

pub const PSCI_SUCCESS: i64 = 0;
pub const PSCI_NOT_SUPPORTED: i64 = -1;
pub const PSCI_INVALID_PARAMETERS: i64 = -2;
pub const PSCI_ALREADY_ON: i64 = -4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuStartRequest {
    pub entry_ipa: u64,
    pub context_id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuPowerState {
    Off,
    Starting(CpuStartRequest),
    On,
}

pub struct CpuControlSlot {
    pub state: Mutex<CpuPowerState>,
    pub wake: Condvar,
}

impl CpuControlSlot {
    pub fn new(initial: CpuPowerState) -> Self {
        Self {
            state: Mutex::new(initial),
            wake: Condvar::new(),
        }
    }
}

pub struct PsciController {
    pub cpus: Vec<CpuControlSlot>,
    pub shutdown: AtomicBool,
}

impl PsciController {
    pub fn new(num_cpus: usize) -> Self {
        let mut cpus = Vec::with_capacity(num_cpus);
        for i in 0..num_cpus {
            let init = if i == 0 {
                CpuPowerState::On
            } else {
                CpuPowerState::Off
            };
            cpus.push(CpuControlSlot::new(init));
        }
        Self {
            cpus,
            shutdown: AtomicBool::new(false),
        }
    }

    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        for slot in &self.cpus {
            let _g = slot.state.lock().unwrap();
            slot.wake.notify_all();
        }
    }

    /// Wait until this secondary vCPU receives a PSCI `CPU_ON` or the VM shuts down.
    pub fn wait_for_start(&self, cpu_id: usize) -> Option<CpuStartRequest> {
        let slot = &self.cpus[cpu_id];
        let mut st = slot.state.lock().unwrap();
        loop {
            if self.shutdown.load(Ordering::SeqCst) {
                return None;
            }
            match *st {
                CpuPowerState::Starting(req) => {
                    *st = CpuPowerState::On;
                    return Some(req);
                }
                CpuPowerState::On => return None,
                CpuPowerState::Off => {
                    st = slot.wake.wait(st).unwrap();
                }
            }
        }
    }

    /// Handle an HVC/SMC PSCI call. Returns `(return_value_x0, should_stop_this_vcpu)`.
    pub fn handle_call(&self, func_id: u32, x1: u64, x2: u64, x3: u64) -> (u64, bool) {
        match func_id {
            SMCCC_VERSION => (0x0001_0001, false), // SMCCC 1.1
            SMCCC_ARCH_FEATURES => (PSCI_NOT_SUPPORTED as u64, false),
            PSCI_VERSION => (0x0001_0001, false), // PSCI 1.1
            PSCI_FEATURES => {
                let target = x1 as u32;
                let supported = matches!(
                    target,
                    SMCCC_VERSION
                        | PSCI_VERSION
                        | PSCI_CPU_OFF
                        | PSCI_CPU_ON_32
                        | PSCI_CPU_ON_64
                        | PSCI_AFFINITY_INFO_32
                        | PSCI_AFFINITY_INFO_64
                        | PSCI_SYSTEM_OFF
                        | PSCI_SYSTEM_RESET
                        | PSCI_FEATURES
                );
                let ret = if supported {
                    PSCI_SUCCESS
                } else {
                    PSCI_NOT_SUPPORTED
                };
                (ret as u64, false)
            }
            PSCI_CPU_ON_32 | PSCI_CPU_ON_64 => {
                let target_cpu = (x1 & 0xff) as usize;
                if target_cpu >= self.cpus.len() {
                    return (PSCI_INVALID_PARAMETERS as u64, false);
                }
                let slot = &self.cpus[target_cpu];
                let mut st = slot.state.lock().unwrap();
                match *st {
                    CpuPowerState::Off => {
                        *st = CpuPowerState::Starting(CpuStartRequest {
                            entry_ipa: x2,
                            context_id: x3,
                        });
                        slot.wake.notify_all();
                        (PSCI_SUCCESS as u64, false)
                    }
                    _ => (PSCI_ALREADY_ON as u64, false),
                }
            }
            PSCI_AFFINITY_INFO_32 | PSCI_AFFINITY_INFO_64 => {
                let target_cpu = (x1 & 0xff) as usize;
                if target_cpu >= self.cpus.len() {
                    return (PSCI_INVALID_PARAMETERS as u64, false);
                }
                let st = self.cpus[target_cpu].state.lock().unwrap();
                let ret = match *st {
                    CpuPowerState::Off => 1u64, // OFF
                    _ => 0u64,                  // ON
                };
                (ret, false)
            }
            PSCI_CPU_OFF => (PSCI_SUCCESS as u64, true),
            PSCI_SYSTEM_OFF | PSCI_SYSTEM_RESET => {
                eprintln!("[droidvm] Guest requested PSCI shutdown/reset (0x{func_id:x})");
                self.request_shutdown();
                (PSCI_SUCCESS as u64, true)
            }
            _ => (PSCI_NOT_SUPPORTED as u64, false),
        }
    }
}
