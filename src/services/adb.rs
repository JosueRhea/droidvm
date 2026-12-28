use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use crate::devices::virtio::vsock::{ConnKey, VsockConnectionHandler, VsockSender};

pub const GUEST_ADB_VSOCK_PORT: u32 = 5555;

/// Starts a host TCP listener on `127.0.0.1:<host_port>` and proxies every accepted
/// `adb` client connection directly to guest `adbd` over `virtio-vsock` port 5555.
pub fn spawn_adb_tcp_bridge(
    host_port: u16,
    vsock_tx: VsockSender,
    shutdown: Arc<AtomicBool>,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", host_port))?;
    listener.set_nonblocking(true)?;
    eprintln!(
        "[droidvm] ADB bridge listening on 127.0.0.1:{host_port} -> guest vsock:{GUEST_ADB_VSOCK_PORT} (run: adb connect 127.0.0.1:{host_port})"
    );

    thread::Builder::new()
        .name("adb-bridge".to_string())
        .spawn(move || {
            while !shutdown.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _peer)) => {
                        // On macOS/BSD, accepted sockets inherit O_NONBLOCK from the listener!
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_nodelay(true);
                        let tx = vsock_tx.clone();
                        thread::spawn(move || handle_adb_client(stream, tx));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(20));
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

fn handle_adb_client(mut tcp_read: TcpStream, vsock_tx: VsockSender) {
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
                .wait_timeout(c, std::time::Duration::from_secs(3))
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

    let mut buf = [0u8; 32 * 1024];
    loop {
        match tcp_read.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                vsock_tx.send(key, &buf[..n]);
            }
            Err(_) => break,
        }
    }
    vsock_tx.close(key);
}
