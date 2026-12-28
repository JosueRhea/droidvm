use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use super::motion::{Gps, Motion, Push, Sensors};
use crate::devices::virtio::vsock::{
    ConnKey, VsockConnectionHandler, VsockHostListener, VsockSender,
};

pub const VSOCK_PIPE_PORT: u32 = 5000;

/// Runs once, when Android reports that it has finished booting.
pub type OnBoot = Arc<dyn Fn() + Send + Sync>;

/// The small services Android expects from an emulator, apart from OpenGL and adb.
pub struct PipeServices {
    boot_props: Vec<(String, String)>,
    vm_start: Instant,
    boot_completed: Arc<AtomicBool>,
    on_boot: OnBoot,
    motion: Arc<Motion>,
    debug: bool,
}

impl PipeServices {
    pub fn new(
        boot_props: Vec<(String, String)>,
        vm_start: Instant,
        boot_completed: Arc<AtomicBool>,
        on_boot: OnBoot,
        motion: Arc<Motion>,
        debug: bool,
    ) -> Arc<Self> {
        Arc::new(Self { boot_props, vm_start, boot_completed, on_boot, motion, debug })
    }

    pub fn debug(&self) -> bool {
        self.debug
    }

    /// `push` sends to the guest later on, for services that speak without being asked.
    pub fn session(self: &Arc<Self>, push: Push) -> PipeSession {
        let sensors = Sensors::new(self.motion.clone());
        PipeSession { host: self.clone(), service: None, buf: Vec::with_capacity(256), push, sensors, _gps: None }
    }

    /// Android says that it finished booting. Only the first time counts.
    pub fn booted(&self) {
        if !self.boot_completed.swap(true, Ordering::SeqCst) {
            eprintln!("[droidvm] *** ANDROID BOOT COMPLETED in {:.2}s ***", self.vm_start.elapsed().as_secs_f64());
            (self.on_boot)();
        }
    }
}

/// How much a small service keeps for a guest that does not read. Old readings are of no use to it anyway.
pub const MOST_UNREAD: usize = 16 << 10;

/// Newer images reach the services through virtio-vsock port 5000.
pub struct AndroidPipeListener(pub Arc<PipeServices>);

impl VsockHostListener for AndroidPipeListener {
    fn on_accept(&self, key: ConnKey, tx: &VsockSender) -> Option<Arc<dyn VsockConnectionHandler>> {
        let tx = tx.clone();
        let push: Push = Arc::new(move |data| tx.send_unless_behind(key, data, MOST_UNREAD));
        Some(Arc::new(VsockSession(Mutex::new(self.0.session(push)))))
    }
}

struct VsockSession(Mutex<PipeSession>);

impl VsockConnectionHandler for VsockSession {
    fn on_data(&self, key: ConnKey, data: &[u8], tx: &VsockSender) {
        self.0.lock().unwrap().feed(data, &mut |reply| tx.send(key, reply));
    }

    fn on_close(&self, _key: ConnKey) {}
}

/// One connection. The guest first sends the service's name, ending in a zero.
pub struct PipeSession {
    host: Arc<PipeServices>,
    service: Option<String>,
    buf: Vec<u8>,
    push: Push,
    sensors: Sensors,
    _gps: Option<Gps>,
}

type Reply<'a> = &'a mut dyn FnMut(&[u8]);

impl PipeSession {
    fn handle_service_data(&mut self, svc: &str, buf: &mut Vec<u8>, reply: Reply) {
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
                            self.send_boot_props(reply);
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
                if self.host.debug {
                    eprintln!("[pipe:boot-properties] cmd={cmd:?}");
                }
                if cmd.trim_end_matches('\0') == "list" {
                    self.send_boot_props(reply);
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

                if self.host.debug || cmd_str == "bootcomplete" {
                    eprintln!("[pipe:QemuMiscPipe] cmd={cmd_str:?}");
                }
                if cmd_str == "bootcomplete" {
                    self.host.booted();
                }

                // Reply with u32_le(3) + "OK\0"
                let mut resp = Vec::with_capacity(7);
                resp.extend_from_slice(&3u32.to_le_bytes());
                resp.extend_from_slice(b"OK\0");
                reply(&resp);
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
                if self.host.debug {
                    eprintln!("[pipe:sensors] cmd={cmd:?}");
                }
                self.sensors.command(cmd, &self.push);
            }
            return;
        }

        if svc == "qemud:camera" || svc == "camera" {
            let cmd = String::from_utf8_lossy(buf).trim_end_matches('\0').to_string();
            buf.clear();
            if self.host.debug {
                eprintln!("[pipe:camera] cmd={cmd:?}");
            }
            if cmd.starts_with("list") {
                reply(b"ok:\0");
            } else {
                reply(b"ok\0");
            }
            return;
        }

        // For other services (refcount, GLProcessPipe, etc.) keep open cleanly
        if self.host.debug && !buf.is_empty() {
            eprintln!("[pipe:{svc}] received {} bytes", buf.len());
        }
        buf.clear();
    }

    fn send_boot_props(&self, reply: Reply) {
        let mut out = Vec::new();
        for (k, v) in self.host.boot_props.iter() {
            let line = format!("{k}={v}");
            out.extend_from_slice(format!("{:04x}", line.len()).as_bytes());
            out.extend_from_slice(line.as_bytes());
        }
        // Terminate property list with NUL payload ("0001\0") + "0000"
        out.extend_from_slice(b"0001\0");
        reply(&out);
        if self.host.debug {
            eprintln!(
                "[pipe:boot-properties] sent {} properties ({} bytes)",
                self.host.boot_props.len(),
                out.len()
            );
        }
    }
    /// Takes what the guest sent and answers it.
    pub fn feed(&mut self, data: &[u8], reply: Reply) {
        self.buf.extend_from_slice(data);
        let svc = match self.service.take() {
            Some(svc) => svc,
            None => {
                let Some(nul_pos) = self.buf.iter().position(|&b| b == 0) else {
                    return;
                };
                let raw_name = String::from_utf8_lossy(&self.buf[..nul_pos]).into_owned();
                self.buf.drain(..=nul_pos);
                let svc = raw_name.strip_prefix("pipe:").unwrap_or(&raw_name).to_string();
                if self.host.debug || svc == "qemud:boot-properties" || svc == "QemuMiscPipe" {
                    eprintln!("[pipe] guest opened service '{svc}' (raw='{raw_name}')");
                }
                if svc == "qemud:gps" || svc == "gps" {
                    self._gps = Some(Gps::new(self.host.motion.clone(), self.push.clone()));
                }
                svc
            }
        };
        let mut buf = std::mem::take(&mut self.buf);
        if !buf.is_empty() {
            self.handle_service_data(&svc, &mut buf, reply);
        }
        self.buf = buf;
        self.service = Some(svc);
    }
}
