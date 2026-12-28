use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::devices::virtio::vsock::{ConnKey, VsockConnectionHandler, VsockSender};

pub const GUEST_ADB_VSOCK_PORT: u32 = 5555;

/// Starts a host TCP listener on `127.0.0.1:<host_port>` and hands every connection to `serve` on a thread of its own.
pub fn spawn_adb_tcp_bridge(
    host_port: u16,
    shutdown: Arc<AtomicBool>,
    serve: impl Fn(TcpStream) + Send + Sync + 'static,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", host_port)).map_err(|e| match e.kind() {
        std::io::ErrorKind::AddrInUse => {
            std::io::Error::new(e.kind(), format!("Another program is using port {host_port}. Pick another with --adb-port"))
        }
        _ => e,
    })?;
    listener.set_nonblocking(true)?;
    let serve = Arc::new(serve);
    eprintln!("[droidvm] ADB bridge listening on 127.0.0.1:{host_port}");

    thread::Builder::new()
        .name("adb-bridge".to_string())
        .spawn(move || {
            while !shutdown.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _peer)) => {
                        // On macOS/BSD, accepted sockets inherit O_NONBLOCK from the listener!
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_nodelay(true);
                        let serve = serve.clone();
                        thread::spawn(move || serve(stream));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
        })?;
    Ok(())
}

struct AdbVsockProxy {
    tcp_write: Mutex<TcpStream>,
    connected: Mutex<Option<bool>>, // None = pending, Some(true) = ok, Some(false) = closed/rst
    ready_cv: Condvar,
}

impl VsockConnectionHandler for AdbVsockProxy {
    fn on_connected(&self, _key: ConnKey, _tx: &VsockSender) {
        let mut c = self.connected.lock().unwrap();
        *c = Some(true);
        self.ready_cv.notify_all();
    }

    fn on_data(&self, _key: ConnKey, data: &[u8], _tx: &VsockSender) {
        if let Ok(mut s) = self.tcp_write.lock() {
            let _ = s.write_all(data);
        }
    }

    fn on_close(&self, _key: ConnKey) {
        {
            let mut c = self.connected.lock().unwrap();
            *c = Some(false);
            self.ready_cv.notify_all();
        }
        if let Ok(s) = self.tcp_write.lock() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

/// Passes a connection on to the guest's adbd over virtio-vsock port 5555.
pub fn serve_over_vsock(mut tcp_read: TcpStream, vsock_tx: VsockSender) {
    let Ok(tcp_write) = tcp_read.try_clone() else {
        return;
    };
    let proxy = Arc::new(AdbVsockProxy {
        tcp_write: Mutex::new(tcp_write),
        connected: Mutex::new(None),
        ready_cv: Condvar::new(),
    });

    let key = vsock_tx.connect_guest(GUEST_ADB_VSOCK_PORT, proxy.clone());
    eprintln!("[adb] TCP client accepted -> dialing guest vsock:{GUEST_ADB_VSOCK_PORT} (host_port={})", key.host_port);

    // Wait for guest adbd vsock RESPONSE (or RST if adbd not up yet)
    {
        let mut c = proxy.connected.lock().unwrap();
        while c.is_none() {
            let (guard, res) = proxy
                .ready_cv
                .wait_timeout(c, Duration::from_secs(3))
                .unwrap();
            c = guard;
            if res.timed_out() {
                eprintln!("[adb] guest vsock:{GUEST_ADB_VSOCK_PORT} timed out (no RESPONSE/RST)");
                vsock_tx.close(key);
                return;
            }
        }
        if *c != Some(true) {
            eprintln!("[adb] guest vsock:{GUEST_ADB_VSOCK_PORT} refused connection (RST)");
            return;
        }
        eprintln!("[adb] guest vsock:{GUEST_ADB_VSOCK_PORT} CONNECTED!");
    }

    let mut buf = vec![0u8; 256 * 1024];
    loop {
        match tcp_read.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                vsock_tx.send_blocking(key, &buf[..n]);
            }
            Err(_) => break,
        }
    }
    vsock_tx.close(key);
}

/// Finds `adb`: next to the system image's SDK, then the usual SDK locations, then `PATH`.
pub fn find_adb(sdk_image: &Path) -> Option<PathBuf> {
    let env_sdk = ["ANDROID_HOME", "ANDROID_SDK_ROOT"].iter().filter_map(std::env::var_os).map(PathBuf::from);
    let home_sdk = std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Android/sdk"));
    let on_path = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).map(|d| d.join("adb")).collect::<Vec<_>>())
        .unwrap_or_default();
    sdk_image
        .ancestors()
        .map(Path::to_path_buf)
        .chain(env_sdk)
        .chain(home_sdk)
        .map(|sdk| sdk.join("platform-tools/adb"))
        .chain(on_path)
        .find(|p| p.is_file())
}

/// The port of the control console, for an adb port that can have one. Such a device calls itself `emulator-<console>`,
/// as those of Google do, and tools treat it as an emulator. adb insists on neighbouring ports, the console's even.
pub fn console_port(adb_port: u16) -> Option<u16> {
    (5555..=5683).contains(&adb_port).then(|| adb_port - 1).filter(|p| p % 2 == 0)
}

/// The guest as the Mac's adb server knows it.
#[derive(Clone)]
pub struct Guest {
    bin: PathBuf,
    port: u16,
    serial: String,
}

impl Guest {
    pub fn new(bin: PathBuf, port: u16) -> Self {
        let serial = console_port(port).map_or_else(|| format!("127.0.0.1:{port}"), |c| format!("emulator-{c}"));
        Self { bin, port, serial }
    }

    fn run(&self, args: &[&str]) -> Option<String> {
        let out = Command::new(&self.bin).args(args).stdin(Stdio::null()).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn shell(&self, args: &[&str]) -> Option<String> {
        self.run(&[&["-s", &self.serial, "shell"], args].concat())
    }

    fn online(&self) -> bool {
        self.run(&["-s", &self.serial, "get-state"]).is_some_and(|s| s == "device")
    }

    fn listed_offline(&self) -> bool {
        self.run(&["devices"]).is_some_and(|list| list.lines().any(|l| l.split_whitespace().eq([self.serial.as_str(), "offline"])))
    }

    /// Makes the adb server list the guest, starting the server if need be. Harmless if it does already.
    fn connect(&self) {
        if console_port(self.port).is_none() {
            let _ = self.run(&["connect", &self.serial]);
            return;
        }
        if self.online() {
            return;
        }
        // What an emulator says to the server when it starts. There is no answer.
        let server = std::env::var("ANDROID_ADB_SERVER_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(5037);
        let request = format!("host:emulator:{}", self.port);
        let register = || TcpStream::connect(("127.0.0.1", server))?.write_all(format!("{:04x}{request}", request.len()).as_bytes());
        if register().is_err() && self.run(&["start-server"]).is_some() {
            let _ = register();
        }
        for _ in 0..10 {
            if self.online() {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// Registers the booted guest with the Mac's adb server, so Android Studio and `adb devices` list it. Also lets
    /// Android render faster than 60 fps when the display runs faster: without a minimum refresh rate it keeps drawing
    /// at 60 on a 120 Hz screen. A rate the user has already chosen is left alone.
    pub fn on_boot_completed(&self, fps: u32, shutdown: Arc<AtomicBool>) {
        // A new device has to be authorised on its screen first, which can take the user a while.
        for _ in 0..100 {
            if shutdown.load(Ordering::Relaxed) {
                return;
            }
            self.connect();
            let Some(rate) = self.shell(&["settings", "get", "system", "min_refresh_rate"]) else {
                thread::sleep(Duration::from_secs(3));
                continue;
            };
            if fps > 60 && rate == "null" && self.shell(&["settings", "put", "system", "min_refresh_rate", &format!("{fps}.0")]).is_some() {
                eprintln!("[droidvm] Android now renders at up to {fps} fps");
            }
            // Else Android forgets this Mac when the device was not used for a week, and asks for approval again.
            let _ = self.shell(&["settings", "put", "global", "adb_allowed_connection_time", "0"]);
            return;
        }
    }

    /// Waits for Android to finish booting, for images that do not report it by themselves.
    pub fn wait_for_boot(&self, stop: &AtomicBool) -> bool {
        let mut offline_since = None;
        while !stop.load(Ordering::Relaxed) {
            self.connect();
            // The server can miss that Android answers by now, and does not look again by itself.
            if !self.listed_offline() {
                offline_since = None;
            } else if offline_since.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(15) {
                let _ = self.run(&["-s", &self.serial, "reconnect"]);
                offline_since = None;
            }
            if self.shell(&["getprop", "sys.boot_completed"]).is_some_and(|v| v == "1") {
                return true;
            }
            thread::sleep(Duration::from_millis(500));
        }
        false
    }

    /// How many quarter turns Android draws away from the way the panel is built.
    pub fn turn(&self) -> Option<u32> {
        // The panel is the first display in the list.
        let line = self.shell(&["dumpsys display | grep -m1 mCurrentOrientation="])?;
        line.split_once('=')?.1.parse().ok().filter(|turn| *turn < 4)
    }

    /// Asks Android to shut down. False if the guest cannot be reached or refuses.
    pub fn power_off(&self) -> bool {
        self.connect();
        self.shell(&["reboot", "-p"]).is_some()
    }

    /// Removes the guest from the Mac's adb server so it does not linger as "offline". An emulator goes by itself.
    pub fn disconnect(&self) {
        if console_port(self.port).is_none() {
            let _ = self.run(&["disconnect", &self.serial]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ports_that_adb_accepts_make_an_emulator() {
        let serial = |port| Guest::new(PathBuf::new(), port).serial;
        assert_eq!([5555, 5601, 5683].map(serial), ["emulator-5554", "emulator-5600", "emulator-5682"]);
        assert_eq!([5553, 5602, 5685].map(serial), ["127.0.0.1:5553", "127.0.0.1:5602", "127.0.0.1:5685"]);
    }
}
