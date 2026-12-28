use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::devices::virtio::vsock::{
    ConnKey, VsockConnectionHandler, VsockHostListener, VsockSender,
};

pub const VSOCK_PIPE_PORT: u32 = 5000;

/// Multiplexes Android `qemu_pipe_open_ns` connections over virtio-vsock port 5000.
pub struct AndroidPipeListener {
    boot_props: Arc<Vec<(String, String)>>,
    vm_start: Instant,
    boot_completed: Arc<AtomicBool>,
    debug: bool,
}

impl AndroidPipeListener {
    pub fn new(
        boot_props: Vec<(String, String)>,
        vm_start: Instant,
        boot_completed: Arc<AtomicBool>,
        debug: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            boot_props: Arc::new(boot_props),
            vm_start,
            boot_completed,
            debug,
        })
    }
}

impl VsockHostListener for AndroidPipeListener {
    fn on_accept(&self, _key: ConnKey) -> Option<Arc<dyn VsockConnectionHandler>> {
        Some(Arc::new(PipeSession {
            boot_props: self.boot_props.clone(),
            vm_start: self.vm_start,
            boot_completed: self.boot_completed.clone(),
            debug: self.debug,
            state: Mutex::new(PipeSessionState {
                service: None,
                buf: Vec::with_capacity(256),
            }),
        }))
    }
}

struct PipeSessionState {
    service: Option<String>,
    buf: Vec<u8>,
}

struct PipeSession {
    boot_props: Arc<Vec<(String, String)>>,
    vm_start: Instant,
    boot_completed: Arc<AtomicBool>,
    debug: bool,
    state: Mutex<PipeSessionState>,
}

impl PipeSession {
    fn handle_service_data(&self, svc: &str, buf: &mut Vec<u8>, key: ConnKey, tx: &VsockSender) {
        if svc == "qemud:boot-properties" || svc == "boot-properties" {
            // qemud protocol: 4 ASCII hex digits length prefix + payload
            while buf.len() >= 4 {
                let len_str = match std::str::from_utf8(&buf[..4]) {
                    Ok(s) => s,
                    Err(_) => {
                        buf.clear();
                        return;
                    }
                };
                let msg_len = match usize::from_str_radix(len_str, 16) {
                    Ok(n) => n,
                    Err(_) => {
                        // Fallback: raw "list" without 4-hex prefix
                        let raw = String::from_utf8_lossy(buf).trim().to_string();
                        buf.clear();
                        if raw.starts_with("list") {
                            self.send_boot_props(key, tx);
                        }
                        return;
                    }
                };
                if buf.len() < 4 + msg_len {
                    return;
                }
                let msg = buf[4..4 + msg_len].to_vec();
                buf.drain(..4 + msg_len);
                let cmd = String::from_utf8_lossy(&msg);
                if self.debug {
                    eprintln!("[pipe:boot-properties] cmd={cmd:?}");
                }
                if cmd.trim_end_matches('\0') == "list" {
                    self.send_boot_props(key, tx);
                }
            }
            return;
        }

        if svc == "QemuMiscPipe" {
            // QemuMiscPipe framing: u32_le length + message bytes (or raw ASCII)
            loop {
                if buf.len() < 4 {
                    break;
                }
                let maybe_len = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
                let cmd_str = if maybe_len > 0 && maybe_len <= 4096 {
                    if buf.len() < 4 + maybe_len {
                        break;
                    }
                    let msg = buf[4..4 + maybe_len].to_vec();
                    buf.drain(..4 + maybe_len);
                    String::from_utf8_lossy(&msg).trim_end_matches('\0').to_string()
                } else {
                    let msg = std::mem::take(buf);
                    String::from_utf8_lossy(&msg)
                        .trim_end_matches(['\0', '\n', '\r'])
                        .to_string()
                };

                if self.debug || cmd_str == "bootcomplete" {
                    eprintln!("[pipe:QemuMiscPipe] cmd={cmd_str:?}");
                }
                if cmd_str == "bootcomplete" {
                    self.boot_completed.store(true, Ordering::SeqCst);
                    eprintln!(
                        "[droidvm] *** ANDROID BOOT COMPLETED in {:.2}s ***",
                        self.vm_start.elapsed().as_secs_f64()
                    );
                }

                // Reply with u32_le(3) + "OK\0"
                let mut resp = Vec::with_capacity(7);
                resp.extend_from_slice(&3u32.to_le_bytes());
                resp.extend_from_slice(b"OK\0");
                tx.send(key, &resp);
            }
            return;
        }

        if svc == "qemud:sensors" || svc == "sensors" {
            // qemud 4-hex-digit framed protocol (device/generic/goldfish/sensors)
            while buf.len() >= 4 {
                let Ok(len_str) = std::str::from_utf8(&buf[..4]) else {
                    buf.clear();
                    return;
                };
                let Ok(msg_len) = usize::from_str_radix(len_str, 16) else {
                    buf.clear();
                    return;
                };
                if buf.len() < 4 + msg_len {
                    return;
                }
                let msg = buf[4..4 + msg_len].to_vec();
                buf.drain(..4 + msg_len);
                let cmd = String::from_utf8_lossy(&msg);
                let cmd = cmd.trim_end_matches('\0');
                if self.debug {
                    eprintln!("[pipe:sensors] cmd={cmd:?}");
                }
                if cmd == "list-sensors" {
                    // Bitmask 0 -> registers ISensors/default immediately with zero polling overhead
                    tx.send(key, b"00010");
                }
            }
            return;
        }

        if svc == "qemud:camera" || svc == "camera" {
            let cmd = String::from_utf8_lossy(buf).trim_end_matches('\0').to_string();
            buf.clear();
            if self.debug {
                eprintln!("[pipe:camera] cmd={cmd:?}");
            }
            if cmd.starts_with("list") {
                tx.send(key, b"ok:\0");
            } else {
                tx.send(key, b"ok\0");
            }
            return;
        }

        // For other services (refcount, GLProcessPipe, etc.) keep open cleanly
        if self.debug && !buf.is_empty() {
            eprintln!("[pipe:{svc}] received {} bytes", buf.len());
        }
        buf.clear();
    }

    fn send_boot_props(&self, key: ConnKey, tx: &VsockSender) {
        let mut out = Vec::new();
        for (k, v) in self.boot_props.iter() {
            let line = format!("{k}={v}");
            out.extend_from_slice(format!("{:04x}", line.len()).as_bytes());
            out.extend_from_slice(line.as_bytes());
        }
        // Terminate property list with NUL payload ("0001\0") + "0000"
        out.extend_from_slice(b"0001\0");
        tx.send(key, &out);
        if self.debug {
            eprintln!(
                "[pipe:boot-properties] sent {} properties ({} bytes)",
                self.boot_props.len(),
                out.len()
            );
        }
    }
}

impl VsockConnectionHandler for PipeSession {
    fn on_data(&self, key: ConnKey, data: &[u8], tx: &VsockSender) {
        let mut st = self.state.lock().unwrap();
        st.buf.extend_from_slice(data);

        if st.service.is_none() {
            // First message on port 5000 is NUL-terminated pipe service name
            let Some(nul_pos) = st.buf.iter().position(|&b| b == 0) else {
                return;
            };
            let raw_name = String::from_utf8_lossy(&st.buf[..nul_pos]).to_string();
            st.buf.drain(..=nul_pos);
            let svc = raw_name
                .strip_prefix("pipe:")
                .unwrap_or(&raw_name)
                .to_string();
            if self.debug || svc == "qemud:boot-properties" || svc == "QemuMiscPipe" {
                eprintln!("[pipe] guest opened service '{svc}' (raw='{raw_name}')");
            }
            st.service = Some(svc);
        }

        let svc = st.service.clone().unwrap();
        if !st.buf.is_empty() {
            self.handle_service_data(&svc, &mut st.buf, key, tx);
        }
    }

    fn on_close(&self, _key: ConnKey) {}
}
