use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use crate::devices::MmioDevice;
use crate::devices::virtio::{VirtQueue, VIRTIO_F_VERSION_1};
use crate::hv;
use crate::mem::GuestMemory;

pub const VIRTIO_ID_VSOCK: u32 = 19;

pub const VMADDR_CID_HOST: u64 = 2;
pub const GUEST_CID: u64 = 3;

const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976;
const VIRTIO_MMIO_VERSION: u32 = 2;
const VIRTIO_MMIO_VENDOR: u32 = 0x4456_4d31;

// VirtIO-vsock packet types & operations (VirtIO 1.2 spec §5.10.6)
pub const VIRTIO_VSOCK_TYPE_STREAM: u16 = 1;

#[allow(dead_code)]
pub const VIRTIO_VSOCK_OP_INVALID: u16 = 0;
pub const VIRTIO_VSOCK_OP_REQUEST: u16 = 1;
pub const VIRTIO_VSOCK_OP_RESPONSE: u16 = 2;
pub const VIRTIO_VSOCK_OP_RST: u16 = 3;
pub const VIRTIO_VSOCK_OP_SHUTDOWN: u16 = 4;
pub const VIRTIO_VSOCK_OP_RW: u16 = 5;
pub const VIRTIO_VSOCK_OP_CREDIT_UPDATE: u16 = 6;
pub const VIRTIO_VSOCK_OP_CREDIT_REQUEST: u16 = 7;

pub const VSOCK_HDR_LEN: usize = 44;
const HOST_BUF_ALLOC: u32 = 256 * 1024;
const MAX_CHUNK_SIZE: usize = 32 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct VsockHdr {
    pub src_cid: u64,
    pub dst_cid: u64,
    pub src_port: u32,
    pub dst_port: u32,
    pub len: u32,
    pub sock_type: u16,
    pub op: u16,
    pub flags: u32,
    pub buf_alloc: u32,
    pub fwd_cnt: u32,
}

impl VsockHdr {
    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        if b.len() < VSOCK_HDR_LEN {
            return None;
        }
        Some(Self {
            src_cid: u64::from_le_bytes(b[0..8].try_into().ok()?),
            dst_cid: u64::from_le_bytes(b[8..16].try_into().ok()?),
            src_port: u32::from_le_bytes(b[16..20].try_into().ok()?),
            dst_port: u32::from_le_bytes(b[20..24].try_into().ok()?),
            len: u32::from_le_bytes(b[24..28].try_into().ok()?),
            sock_type: u16::from_le_bytes(b[28..30].try_into().ok()?),
            op: u16::from_le_bytes(b[30..32].try_into().ok()?),
            flags: u32::from_le_bytes(b[32..36].try_into().ok()?),
            buf_alloc: u32::from_le_bytes(b[36..40].try_into().ok()?),
            fwd_cnt: u32::from_le_bytes(b[40..44].try_into().ok()?),
        })
    }

    pub fn to_bytes(&self) -> [u8; VSOCK_HDR_LEN] {
        let mut b = [0u8; VSOCK_HDR_LEN];
        b[0..8].copy_from_slice(&self.src_cid.to_le_bytes());
        b[8..16].copy_from_slice(&self.dst_cid.to_le_bytes());
        b[16..20].copy_from_slice(&self.src_port.to_le_bytes());
        b[20..24].copy_from_slice(&self.dst_port.to_le_bytes());
        b[24..28].copy_from_slice(&self.len.to_le_bytes());
        b[28..30].copy_from_slice(&self.sock_type.to_le_bytes());
        b[30..32].copy_from_slice(&self.op.to_le_bytes());
        b[32..36].copy_from_slice(&self.flags.to_le_bytes());
        b[36..40].copy_from_slice(&self.buf_alloc.to_le_bytes());
        b[40..44].copy_from_slice(&self.fwd_cnt.to_le_bytes());
        b
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConnKey {
    pub host_port: u32,
    pub guest_port: u32,
}

/// Callback interface for a single vsock stream connection (guest- or host-initiated).
pub trait VsockConnectionHandler: Send + Sync {
    fn on_connected(&self, _key: ConnKey, _tx: &VsockSender) {}
    fn on_data(&self, key: ConnKey, data: &[u8], tx: &VsockSender);
    fn on_close(&self, key: ConnKey);
}

/// Listener for guest-initiated connections to a host vsock port (e.g., port 5000).
pub trait VsockHostListener: Send + Sync {
    fn on_accept(&self, key: ConnKey) -> Option<Arc<dyn VsockConnectionHandler>>;
}

struct PendingPacket {
    hdr: VsockHdr,
    payload: Vec<u8>,
}

struct ConnState {
    handler: Arc<dyn VsockConnectionHandler>,
    /// Bytes received from guest and consumed by host (sent back as `fwd_cnt`).
    fwd_cnt: u32,
    /// Bytes sent to guest so far (for peer flow control).
    tx_cnt: u32,
    peer_buf_alloc: u32,
    peer_fwd_cnt: u32,
    /// Buffered outbound bytes waiting for peer credit.
    pending_out: VecDeque<u8>,
    closed: bool,
}

struct VsockInner {
    // VirtIO-MMIO transport registers
    dev_feat_sel: u32,
    drv_feat_sel: u32,
    drv_features: u64,
    queue_sel: usize,
    queues: [VirtQueue; 3], // 0=RX, 1=TX, 2=Event
    interrupt_status: u32,
    status: u32,
    irq_asserted: bool,

    // Pending packets to deliver to guest RX queue (queue 0)
    rx_queue: VecDeque<PendingPacket>,

    // Active connections & host port listeners
    conns: HashMap<ConnKey, ConnState>,
    listeners: HashMap<u32, Arc<dyn VsockHostListener>>,
}

/// Handle passed to connection handlers & host TCP bridges to send data/connect/close.
#[derive(Clone)]
pub struct VsockSender {
    dev: Arc<VirtioVsock>,
}

impl VsockSender {
    /// Send payload bytes on an established vsock stream.
    pub fn send(&self, key: ConnKey, data: &[u8]) {
        self.dev.send_data(key, data);
    }

    /// Gracefully shut down / reset a vsock stream.
    pub fn close(&self, key: ConnKey) {
        self.dev.close_conn(key);
    }

    /// Host-initiated connection to a guest vsock port (e.g. guest `adbd` on port 5555).
    pub fn connect_guest(
        &self,
        guest_port: u32,
        handler: Arc<dyn VsockConnectionHandler>,
    ) -> ConnKey {
        self.dev.connect_guest(guest_port, handler)
    }
}

pub struct VirtioVsock {
    guest_cid: u64,
    mem: Arc<GuestMemory>,
    spi_intid: u32,
    debug: AtomicBool,
    next_ephemeral_port: AtomicU32,
    inner: Mutex<VsockInner>,
}

impl VirtioVsock {
    pub fn new(guest_cid: u64, mem: Arc<GuestMemory>, spi_intid: u32, debug: bool) -> Arc<Self> {
        Arc::new(Self {
            guest_cid,
            mem,
            spi_intid,
            debug: AtomicBool::new(debug),
            next_ephemeral_port: AtomicU32::new(40_000),
            inner: Mutex::new(VsockInner {
                dev_feat_sel: 0,
                drv_feat_sel: 0,
                drv_features: 0,
                queue_sel: 0,
                queues: [VirtQueue::new(256), VirtQueue::new(256), VirtQueue::new(64)],
                interrupt_status: 0,
                status: 0,
                irq_asserted: false,
                rx_queue: VecDeque::new(),
                conns: HashMap::new(),
                listeners: HashMap::new(),
            }),
        })
    }

    pub fn sender(self: &Arc<Self>) -> VsockSender {
        VsockSender { dev: self.clone() }
    }

    pub fn register_listener(&self, host_port: u32, listener: Arc<dyn VsockHostListener>) {
        self.inner.lock().unwrap().listeners.insert(host_port, listener);
    }

    pub fn connect_guest(
        self: &Arc<Self>,
        guest_port: u32,
        handler: Arc<dyn VsockConnectionHandler>,
    ) -> ConnKey {
        let host_port = self.next_ephemeral_port.fetch_add(1, Ordering::Relaxed);
        let key = ConnKey {
            host_port,
            guest_port,
        };
        let mut st = self.inner.lock().unwrap();
        st.conns.insert(
            key,
            ConnState {
                handler,
                fwd_cnt: 0,
                tx_cnt: 0,
                peer_buf_alloc: 65536,
                peer_fwd_cnt: 0,
                pending_out: VecDeque::new(),
                closed: false,
            },
        );
        let req = VsockHdr {
            src_cid: VMADDR_CID_HOST,
            dst_cid: self.guest_cid,
            src_port: host_port,
            dst_port: guest_port,
            len: 0,
            sock_type: VIRTIO_VSOCK_TYPE_STREAM,
            op: VIRTIO_VSOCK_OP_REQUEST,
            flags: 0,
            buf_alloc: HOST_BUF_ALLOC,
            fwd_cnt: 0,
        };
        st.rx_queue.push_back(PendingPacket {
            hdr: req,
            payload: Vec::new(),
        });
        self.flush_rx_locked(&mut st);
        key
    }

    pub fn send_data(&self, key: ConnKey, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let mut st = self.inner.lock().unwrap();
        if let Some(conn) = st.conns.get_mut(&key) {
            if conn.closed {
                return;
            }
            conn.pending_out.extend(data);
        } else {
            return;
        }
        self.drain_conn_outbound_locked(&mut st, key);
        self.flush_rx_locked(&mut st);
    }

    pub fn close_conn(&self, key: ConnKey) {
        let mut st = self.inner.lock().unwrap();
        let fwd_cnt = match st.conns.get_mut(&key) {
            Some(c) if !c.closed => {
                c.closed = true;
                c.fwd_cnt
            }
            _ => return,
        };
        let hdr = VsockHdr {
            src_cid: VMADDR_CID_HOST,
            dst_cid: self.guest_cid,
            src_port: key.host_port,
            dst_port: key.guest_port,
            len: 0,
            sock_type: VIRTIO_VSOCK_TYPE_STREAM,
            op: VIRTIO_VSOCK_OP_SHUTDOWN,
            flags: 3, // RCV | SEND
            buf_alloc: HOST_BUF_ALLOC,
            fwd_cnt,
        };
        st.rx_queue.push_back(PendingPacket {
            hdr,
            payload: Vec::new(),
        });
        self.flush_rx_locked(&mut st);
    }

    fn drain_conn_outbound_locked(&self, st: &mut VsockInner, key: ConnKey) {
        let mut packets = Vec::new();
        if let Some(conn) = st.conns.get_mut(&key) {
            while !conn.pending_out.is_empty() {
                let in_flight = conn.tx_cnt.wrapping_sub(conn.peer_fwd_cnt);
                let avail = conn.peer_buf_alloc.saturating_sub(in_flight) as usize;
                if avail == 0 {
                    // Ask guest for a credit update
                    packets.push(PendingPacket {
                        hdr: VsockHdr {
                            src_cid: VMADDR_CID_HOST,
                            dst_cid: self.guest_cid,
                            src_port: key.host_port,
                            dst_port: key.guest_port,
                            len: 0,
                            sock_type: VIRTIO_VSOCK_TYPE_STREAM,
                            op: VIRTIO_VSOCK_OP_CREDIT_REQUEST,
                            flags: 0,
                            buf_alloc: HOST_BUF_ALLOC,
                            fwd_cnt: conn.fwd_cnt,
                        },
                        payload: Vec::new(),
                    });
                    break;
                }
                let take = conn.pending_out.len().min(avail).min(MAX_CHUNK_SIZE);
                let payload: Vec<u8> = conn.pending_out.drain(..take).collect();
                conn.tx_cnt = conn.tx_cnt.wrapping_add(take as u32);
                packets.push(PendingPacket {
                    hdr: VsockHdr {
                        src_cid: VMADDR_CID_HOST,
                        dst_cid: self.guest_cid,
                        src_port: key.host_port,
                        dst_port: key.guest_port,
                        len: take as u32,
                        sock_type: VIRTIO_VSOCK_TYPE_STREAM,
                        op: VIRTIO_VSOCK_OP_RW,
                        flags: 0,
                        buf_alloc: HOST_BUF_ALLOC,
                        fwd_cnt: conn.fwd_cnt,
                    },
                    payload,
                });
            }
        }
        for pkt in packets {
            st.rx_queue.push_back(pkt);
        }
    }

    fn update_irq_locked(&self, st: &mut VsockInner) {
        let level = st.interrupt_status != 0;
        if level != st.irq_asserted {
            st.irq_asserted = level;
            let _ = hv::gic_set_spi(self.spi_intid, level);
        }
    }

    /// Push queued host->guest packets into VirtIO RX queue 0 and raise SPI if needed.
    fn flush_rx_locked(&self, st: &mut VsockInner) {
        let mut pushed_any = false;
        while !st.rx_queue.is_empty() {
            let Some(head) = st.queues[0].pop_avail(&self.mem) else {
                break;
            };
            let Some(chain) = st.queues[0].read_chain(&self.mem, head) else {
                break;
            };
            let pkt = st.rx_queue.pop_front().unwrap();
            let hdr_bytes = pkt.hdr.to_bytes();

            // Write 44-byte header + payload across the guest's write-only descriptor chain
            let mut src_off = 0usize;
            let total_len = VSOCK_HDR_LEN + pkt.payload.len();
            for d in &chain {
                if !d.is_write_only() || src_off >= total_len {
                    continue;
                }
                let cap = d.len as usize;
                let mut written_here = 0usize;
                if src_off < VSOCK_HDR_LEN {
                    let n = (VSOCK_HDR_LEN - src_off).min(cap);
                    let _ = self
                        .mem
                        .write_slice(d.addr, &hdr_bytes[src_off..src_off + n]);
                    src_off += n;
                    written_here += n;
                }
                if src_off >= VSOCK_HDR_LEN && written_here < cap && src_off < total_len {
                    let p_off = src_off - VSOCK_HDR_LEN;
                    let n = (pkt.payload.len() - p_off).min(cap - written_here);
                    let _ = self.mem.write_slice(
                        d.addr + written_here as u64,
                        &pkt.payload[p_off..p_off + n],
                    );
                    src_off += n;
                }
            }

            let _ = st.queues[0].push_used(&self.mem, head, src_off as u32);
            pushed_any = true;
        }

        if pushed_any {
            st.interrupt_status |= 1;
            self.update_irq_locked(st);
        }
    }

    fn process_tx(self: &Arc<Self>) {
        // Collect events while holding lock, then invoke handlers outside the lock to prevent deadlocks
        enum Event {
            Connected(ConnKey, Arc<dyn VsockConnectionHandler>),
            Data(ConnKey, Arc<dyn VsockConnectionHandler>, Vec<u8>),
            Closed(ConnKey, Arc<dyn VsockConnectionHandler>),
        }

        let mut events = Vec::new();
        {
            let mut st = self.inner.lock().unwrap();
            let mut tx_pushed = false;
            while let Some(head) = st.queues[1].pop_avail(&self.mem) {
                let Some(chain) = st.queues[1].read_chain(&self.mem, head) else {
                    break;
                };
                // Gather bytes from read-only descriptors
                let mut raw = Vec::new();
                for d in &chain {
                    if !d.is_write_only() {
                        let mut buf = vec![0u8; d.len as usize];
                        if self.mem.read_slice(d.addr, &mut buf).is_some() {
                            raw.extend_from_slice(&buf);
                        }
                    }
                }
                let _ = st.queues[1].push_used(&self.mem, head, 0);
                tx_pushed = true;

                let Some(hdr) = VsockHdr::from_bytes(&raw) else {
                    continue;
                };
                let payload_len = (hdr.len as usize).min(raw.len().saturating_sub(VSOCK_HDR_LEN));
                let payload = &raw[VSOCK_HDR_LEN..VSOCK_HDR_LEN + payload_len];

                let key = ConnKey {
                    host_port: hdr.dst_port,
                    guest_port: hdr.src_port,
                };

                if self.debug.load(Ordering::Relaxed) {
                    eprintln!(
                        "[vsock] TX op={} src={}:{} dst={}:{} len={} alloc={} fwd={}",
                        hdr.op,
                        hdr.src_cid,
                        hdr.src_port,
                        hdr.dst_cid,
                        hdr.dst_port,
                        payload_len,
                        hdr.buf_alloc,
                        hdr.fwd_cnt
                    );
                }

                match hdr.op {
                    VIRTIO_VSOCK_OP_REQUEST => {
                        let handler_opt = st
                            .listeners
                            .get(&hdr.dst_port)
                            .and_then(|l| l.on_accept(key));
                        if let Some(handler) = handler_opt {
                            st.conns.insert(
                                key,
                                ConnState {
                                    handler: handler.clone(),
                                    fwd_cnt: 0,
                                    tx_cnt: 0,
                                    peer_buf_alloc: hdr.buf_alloc.max(4096),
                                    peer_fwd_cnt: hdr.fwd_cnt,
                                    pending_out: VecDeque::new(),
                                    closed: false,
                                },
                            );
                            st.rx_queue.push_back(PendingPacket {
                                hdr: VsockHdr {
                                    src_cid: VMADDR_CID_HOST,
                                    dst_cid: self.guest_cid,
                                    src_port: key.host_port,
                                    dst_port: key.guest_port,
                                    len: 0,
                                    sock_type: VIRTIO_VSOCK_TYPE_STREAM,
                                    op: VIRTIO_VSOCK_OP_RESPONSE,
                                    flags: 0,
                                    buf_alloc: HOST_BUF_ALLOC,
                                    fwd_cnt: 0,
                                },
                                payload: Vec::new(),
                            });
                            events.push(Event::Connected(key, handler));
                        } else {
                            // Refuse connection (e.g. kVsockPingPort expects RST!)
                            st.rx_queue.push_back(PendingPacket {
                                hdr: VsockHdr {
                                    src_cid: VMADDR_CID_HOST,
                                    dst_cid: self.guest_cid,
                                    src_port: key.host_port,
                                    dst_port: key.guest_port,
                                    len: 0,
                                    sock_type: VIRTIO_VSOCK_TYPE_STREAM,
                                    op: VIRTIO_VSOCK_OP_RST,
                                    flags: 0,
                                    buf_alloc: HOST_BUF_ALLOC,
                                    fwd_cnt: 0,
                                },
                                payload: Vec::new(),
                            });
                        }
                    }
                    VIRTIO_VSOCK_OP_RESPONSE => {
                        let mut connected_handler = None;
                        if let Some(conn) = st.conns.get_mut(&key) {
                            conn.peer_buf_alloc = hdr.buf_alloc.max(4096);
                            conn.peer_fwd_cnt = hdr.fwd_cnt;
                            connected_handler = Some(conn.handler.clone());
                        }
                        if let Some(h) = connected_handler {
                            self.drain_conn_outbound_locked(&mut st, key);
                            events.push(Event::Connected(key, h));
                        }
                    }
                    VIRTIO_VSOCK_OP_RW => {
                        let mut data_handler = None;
                        let mut credit_pkt = None;
                        if let Some(conn) = st.conns.get_mut(&key) {
                            conn.peer_buf_alloc = hdr.buf_alloc.max(4096);
                            conn.peer_fwd_cnt = hdr.fwd_cnt;
                            conn.fwd_cnt = conn.fwd_cnt.wrapping_add(payload_len as u32);
                            data_handler = Some(conn.handler.clone());
                            // Proactively replenish guest's send credit
                            credit_pkt = Some(PendingPacket {
                                hdr: VsockHdr {
                                    src_cid: VMADDR_CID_HOST,
                                    dst_cid: self.guest_cid,
                                    src_port: key.host_port,
                                    dst_port: key.guest_port,
                                    len: 0,
                                    sock_type: VIRTIO_VSOCK_TYPE_STREAM,
                                    op: VIRTIO_VSOCK_OP_CREDIT_UPDATE,
                                    flags: 0,
                                    buf_alloc: HOST_BUF_ALLOC,
                                    fwd_cnt: conn.fwd_cnt,
                                },
                                payload: Vec::new(),
                            });
                        }
                        if let Some(pkt) = credit_pkt {
                            st.rx_queue.push_back(pkt);
                        }
                        if let Some(h) = data_handler {
                            events.push(Event::Data(key, h, payload.to_vec()));
                        }
                    }
                    VIRTIO_VSOCK_OP_CREDIT_UPDATE => {
                        if let Some(conn) = st.conns.get_mut(&key) {
                            conn.peer_buf_alloc = hdr.buf_alloc.max(4096);
                            conn.peer_fwd_cnt = hdr.fwd_cnt;
                        }
                        self.drain_conn_outbound_locked(&mut st, key);
                    }
                    VIRTIO_VSOCK_OP_CREDIT_REQUEST => {
                        if let Some(conn) = st.conns.get(&key) {
                            let fwd = conn.fwd_cnt;
                            st.rx_queue.push_back(PendingPacket {
                                hdr: VsockHdr {
                                    src_cid: VMADDR_CID_HOST,
                                    dst_cid: self.guest_cid,
                                    src_port: key.host_port,
                                    dst_port: key.guest_port,
                                    len: 0,
                                    sock_type: VIRTIO_VSOCK_TYPE_STREAM,
                                    op: VIRTIO_VSOCK_OP_CREDIT_UPDATE,
                                    flags: 0,
                                    buf_alloc: HOST_BUF_ALLOC,
                                    fwd_cnt: fwd,
                                },
                                payload: Vec::new(),
                            });
                        }
                    }
                    VIRTIO_VSOCK_OP_SHUTDOWN => {
                        if let Some(conn) = st.conns.remove(&key) {
                            st.rx_queue.push_back(PendingPacket {
                                hdr: VsockHdr {
                                    src_cid: VMADDR_CID_HOST,
                                    dst_cid: self.guest_cid,
                                    src_port: key.host_port,
                                    dst_port: key.guest_port,
                                    len: 0,
                                    sock_type: VIRTIO_VSOCK_TYPE_STREAM,
                                    op: VIRTIO_VSOCK_OP_RST,
                                    flags: 0,
                                    buf_alloc: HOST_BUF_ALLOC,
                                    fwd_cnt: conn.fwd_cnt,
                                },
                                payload: Vec::new(),
                            });
                            events.push(Event::Closed(key, conn.handler));
                        }
                    }
                    VIRTIO_VSOCK_OP_RST => {
                        if let Some(conn) = st.conns.remove(&key) {
                            events.push(Event::Closed(key, conn.handler));
                        }
                    }
                    _ => {}
                }
            }

            if tx_pushed {
                st.interrupt_status |= 1;
                self.update_irq_locked(&mut st);
            }
            self.flush_rx_locked(&mut st);
        }

        // Dispatch callbacks outside mutex
        let tx = self.sender();
        for ev in events {
            match ev {
                Event::Connected(k, h) => h.on_connected(k, &tx),
                Event::Data(k, h, data) => h.on_data(k, &data, &tx),
                Event::Closed(k, h) => h.on_close(k),
            }
        }
    }
}

/// Wrapper implementing `MmioDevice` on `Arc<VirtioVsock>`.
pub struct VirtioVsockMmio {
    dev: Arc<VirtioVsock>,
}

impl VirtioVsockMmio {
    pub fn new(dev: Arc<VirtioVsock>) -> Self {
        Self { dev }
    }
}

impl MmioDevice for VirtioVsockMmio {
    fn read(&self, offset: u64, size: usize) -> u64 {
        if offset >= 0x100 {
            // Config space: 8-byte little-endian guest_cid
            let cfg = self.dev.guest_cid.to_le_bytes();
            let off = (offset - 0x100) as usize;
            if off + size <= cfg.len() {
                let mut tmp = [0u8; 8];
                tmp[..size].copy_from_slice(&cfg[off..off + size]);
                return u64::from_le_bytes(tmp);
            }
            return 0;
        }
        let st = self.dev.inner.lock().unwrap();
        let val: u32 = match offset {
            0x000 => VIRTIO_MMIO_MAGIC,
            0x004 => VIRTIO_MMIO_VERSION,
            0x008 => VIRTIO_ID_VSOCK,
            0x00c => VIRTIO_MMIO_VENDOR,
            0x010 => match st.dev_feat_sel {
                0 => 0,
                1 => (VIRTIO_F_VERSION_1 >> 32) as u32,
                _ => 0,
            },
            0x034 => st
                .queues
                .get(st.queue_sel)
                .map(|q| q.max_size as u32)
                .unwrap_or(0),
            0x044 => st
                .queues
                .get(st.queue_sel)
                .map(|q| if q.ready { 1 } else { 0 })
                .unwrap_or(0),
            0x060 => st.interrupt_status,
            0x070 => st.status,
            0x0b0 | 0x0b4 | 0x0b8 | 0x0bc => u32::MAX, // SHMLen/SHMBase: no SHM region
            0x0fc => 0,
            _ => 0,
        };
        val as u64
    }

    fn write(&self, offset: u64, _size: usize, value: u64) {
        if offset >= 0x100 {
            return;
        }
        let v = value as u32;
        if offset == 0x050 {
            // QueueNotify
            match v {
                0 => {
                    let mut st = self.dev.inner.lock().unwrap();
                    self.dev.flush_rx_locked(&mut st);
                }
                1 => {
                    self.dev.process_tx();
                }
                _ => {}
            }
            return;
        }

        let mut st = self.dev.inner.lock().unwrap();
        let qsel = st.queue_sel;
        match offset {
            0x014 => st.dev_feat_sel = v,
            0x020 => {
                if st.drv_feat_sel == 0 {
                    st.drv_features = (st.drv_features & !0xffff_ffff) | (v as u64);
                } else if st.drv_feat_sel == 1 {
                    st.drv_features = (st.drv_features & 0xffff_ffff) | ((v as u64) << 32);
                }
            }
            0x024 => st.drv_feat_sel = v,
            0x030 => st.queue_sel = v as usize,
            0x038 => {
                if let Some(q) = st.queues.get_mut(qsel) {
                    q.size = (v as u16).min(q.max_size);
                }
            }
            0x044 => {
                if let Some(q) = st.queues.get_mut(qsel) {
                    q.ready = v != 0;
                }
            }
            0x064 => {
                st.interrupt_status &= !v;
                self.dev.update_irq_locked(&mut st);
            }
            0x070 => {
                st.status = v;
                if v == 0 {
                    st.interrupt_status = 0;
                    for q in &mut st.queues {
                        q.reset();
                    }
                    st.rx_queue.clear();
                    st.conns.clear();
                    self.dev.update_irq_locked(&mut st);
                }
            }
            0x080 => {
                if let Some(q) = st.queues.get_mut(qsel) {
                    q.desc_addr = (q.desc_addr & !0xffff_ffff) | (v as u64);
                }
            }
            0x084 => {
                if let Some(q) = st.queues.get_mut(qsel) {
                    q.desc_addr = (q.desc_addr & 0xffff_ffff) | ((v as u64) << 32);
                }
            }
            0x090 => {
                if let Some(q) = st.queues.get_mut(qsel) {
                    q.avail_addr = (q.avail_addr & !0xffff_ffff) | (v as u64);
                }
            }
            0x094 => {
                if let Some(q) = st.queues.get_mut(qsel) {
                    q.avail_addr = (q.avail_addr & 0xffff_ffff) | ((v as u64) << 32);
                }
            }
            0x0a0 => {
                if let Some(q) = st.queues.get_mut(qsel) {
                    q.used_addr = (q.used_addr & !0xffff_ffff) | (v as u64);
                }
            }
            0x0a4 => {
                if let Some(q) = st.queues.get_mut(qsel) {
                    q.used_addr = (q.used_addr & 0xffff_ffff) | ((v as u64) << 32);
                }
            }
            _ => {}
        }
    }
}
