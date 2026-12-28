use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use crate::devices::MmioDevice;
use crate::devices::virtio::{ChainWriter, VirtQueue, VIRTIO_F_VERSION_1};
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
/// `send_blocking` waits while a stream has more than this queued for the guest.
const MAX_QUEUED: usize = 1024 * 1024;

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
    fn on_accept(&self, key: ConnKey, tx: &VsockSender) -> Option<Arc<dyn VsockConnectionHandler>>;
}


struct ConnState {
    handler: Arc<dyn VsockConnectionHandler>,
    /// Bytes received from guest and consumed by host (sent back as `fwd_cnt`).
    fwd_cnt: u32,
    /// Bytes sent to guest so far (for peer flow control).
    tx_cnt: u32,
    peer_buf_alloc: u32,
    peer_fwd_cnt: u32,
    /// Outbound bytes waiting for guest credit and guest buffers.
    pending_out: VecDeque<u8>,
    /// Both ends have agreed to the connection, so data may flow.
    established: bool,
    /// A credit request is on its way; one is enough until the guest answers.
    credit_asked: bool,
    /// The host is done sending. The guest is told once `pending_out` is empty.
    closed: bool,
    shutdown_sent: bool,
}

impl ConnState {
    fn new(handler: Arc<dyn VsockConnectionHandler>, established: bool) -> Self {
        Self {
            handler,
            fwd_cnt: 0,
            tx_cnt: 0,
            peer_buf_alloc: 65536,
            peer_fwd_cnt: 0,
            pending_out: VecDeque::new(),
            established,
            credit_asked: false,
            closed: false,
            shutdown_sent: false,
        }
    }

    fn update_credit(&mut self, hdr: &VsockHdr) {
        self.peer_buf_alloc = hdr.buf_alloc.max(4096);
        self.peer_fwd_cnt = hdr.fwd_cnt;
        self.credit_asked = false;
    }

    fn in_flight(&self) -> u32 {
        self.tx_cnt.wrapping_sub(self.peer_fwd_cnt)
    }

    /// How many bytes may be sent right now.
    fn sendable(&self) -> usize {
        if !self.established {
            return 0;
        }
        let credit = self.peer_buf_alloc.saturating_sub(self.in_flight()) as usize;
        self.pending_out.len().min(credit)
    }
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

    // Packets without payload for the guest's RX queue (queue 0). They go ahead of stream data.
    rx_queue: VecDeque<VsockHdr>,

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

    /// Like `send`, but drops the data and returns false if more than `most` bytes are still waiting for the guest.
    pub fn send_unless_behind(&self, key: ConnKey, data: &[u8], most: usize) -> bool {
        let behind = self.dev.inner.lock().unwrap().conns.get(&key).is_none_or(|c| c.pending_out.len() > most);
        if !behind {
            self.dev.send_data(key, data);
        }
        !behind
    }

    /// Like `send`, but waits while the guest is far behind. Never call it from a connection handler: those run on
    /// the vCPU thread that has to make the room.
    pub fn send_blocking(&self, key: ConnKey, data: &[u8]) {
        self.dev.wait_for_room(key);
        self.dev.send_data(key, data);
    }

    /// Ends a vsock stream after everything queued on it has been delivered.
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
    /// Signalled when queued stream data shrinks or a connection goes away.
    room: Condvar,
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
            room: Condvar::new(),
        })
    }

    fn header(&self, key: ConnKey, op: u16, len: u32, fwd_cnt: u32) -> VsockHdr {
        VsockHdr {
            src_cid: VMADDR_CID_HOST,
            dst_cid: self.guest_cid,
            src_port: key.host_port,
            dst_port: key.guest_port,
            len,
            sock_type: VIRTIO_VSOCK_TYPE_STREAM,
            op,
            flags: if op == VIRTIO_VSOCK_OP_SHUTDOWN { 3 } else { 0 }, // RCV | SEND
            buf_alloc: HOST_BUF_ALLOC,
            fwd_cnt,
        }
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
        st.conns.insert(key, ConnState::new(handler, false));
        st.rx_queue.push_back(self.header(key, VIRTIO_VSOCK_OP_REQUEST, 0, 0));
        self.flush_rx_locked(&mut st);
        key
    }

    pub fn send_data(&self, key: ConnKey, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let mut st = self.inner.lock().unwrap();
        match st.conns.get_mut(&key) {
            Some(conn) if !conn.closed => conn.pending_out.extend(data),
            _ => return,
        }
        self.flush_rx_locked(&mut st);
    }

    fn wait_for_room(&self, key: ConnKey) {
        let st = self.inner.lock().unwrap();
        let full = |st: &mut VsockInner| {
            st.conns.get(&key).is_some_and(|c| !c.closed && c.pending_out.len() > MAX_QUEUED)
        };
        drop(self.room.wait_while(st, full).unwrap());
    }

    pub fn close_conn(&self, key: ConnKey) {
        let mut st = self.inner.lock().unwrap();
        match st.conns.get_mut(&key) {
            Some(c) if c.established => c.closed = true,
            Some(_) => {
                // The guest never answered the request; take it back.
                st.conns.remove(&key);
                st.rx_queue.push_back(self.header(key, VIRTIO_VSOCK_OP_RST, 0, 0));
            }
            None => return,
        }
        self.flush_rx_locked(&mut st);
    }

    /// Queues what each connection needs besides data: a request for credit when it is stuck, and the shutdown once
    /// everything has been sent.
    fn queue_control_locked(&self, st: &mut VsockInner) {
        for (key, conn) in st.conns.iter_mut().filter(|(_, c)| c.established) {
            let op = if conn.pending_out.is_empty() && conn.closed && !conn.shutdown_sent {
                conn.shutdown_sent = true;
                VIRTIO_VSOCK_OP_SHUTDOWN
            } else if !conn.pending_out.is_empty() && conn.sendable() == 0 && !conn.credit_asked {
                conn.credit_asked = true;
                VIRTIO_VSOCK_OP_CREDIT_REQUEST
            } else {
                continue;
            };
            st.rx_queue.push_back(self.header(*key, op, 0, conn.fwd_cnt));
        }
    }

    fn update_irq_locked(&self, st: &mut VsockInner) {
        let level = st.interrupt_status != 0;
        if level != st.irq_asserted {
            st.irq_asserted = level;
            let _ = hv::gic_set_spi(self.spi_intid, level);
        }
    }

    /// Moves queued packets and stream data into the guest's RX buffers and raises the interrupt if any were used.
    ///
    /// Each packet has to fit the buffer it lands in. Linux posts buffers of about 4 KB, so the size of a data
    /// packet is decided here, by the buffer, and not when the data is queued.
    fn flush_rx_locked(&self, st: &mut VsockInner) {
        let mut pushed_any = false;
        let mut moved_data = false;
        loop {
            self.queue_control_locked(st);
            let stream = if st.rx_queue.is_empty() {
                // The stream with the least on its way goes first, so a big transfer cannot starve the others.
                let ready = st.conns.iter().filter(|(_, c)| c.sendable() > 0);
                match ready.min_by_key(|(_, c)| c.in_flight()) {
                    Some((key, _)) => Some(*key),
                    None => break,
                }
            } else {
                None
            };

            let Some(head) = st.queues[0].pop_avail(&self.mem) else {
                break;
            };
            let chain = st.queues[0].read_chain(&self.mem, head).unwrap_or_default();
            let mut out = ChainWriter::new(&self.mem, &chain);
            pushed_any = true;
            if out.capacity() <= VSOCK_HDR_LEN {
                // Useless buffer: hand it back empty.
                let _ = st.queues[0].push_used(&self.mem, head, 0);
                continue;
            }

            match stream {
                None => {
                    let hdr = st.rx_queue.pop_front().expect("checked above");
                    out.write(&hdr.to_bytes());
                }
                Some(key) => {
                    let conn = st.conns.get_mut(&key).expect("picked above");
                    let len = conn.sendable().min(out.capacity() - VSOCK_HDR_LEN);
                    out.write(&self.header(key, VIRTIO_VSOCK_OP_RW, len as u32, conn.fwd_cnt).to_bytes());
                    let (a, b) = conn.pending_out.as_slices();
                    let from_a = len.min(a.len());
                    out.write(&a[..from_a]);
                    out.write(&b[..len - from_a]);
                    conn.pending_out.drain(..len);
                    conn.tx_cnt = conn.tx_cnt.wrapping_add(len as u32);
                    moved_data = true;
                }
            }
            let written = out.written as u32;
            let _ = st.queues[0].push_used(&self.mem, head, written);
        }

        if moved_data {
            self.room.notify_all();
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
                            .and_then(|l| l.on_accept(key, &self.sender()));
                        if let Some(handler) = handler_opt {
                            let mut conn = ConnState::new(handler.clone(), true);
                            conn.update_credit(&hdr);
                            st.conns.insert(key, conn);
                            st.rx_queue.push_back(self.header(key, VIRTIO_VSOCK_OP_RESPONSE, 0, 0));
                            events.push(Event::Connected(key, handler));
                        } else {
                            // Refuse connection (e.g. kVsockPingPort expects RST!)
                            st.rx_queue.push_back(self.header(key, VIRTIO_VSOCK_OP_RST, 0, 0));
                        }
                    }
                    VIRTIO_VSOCK_OP_RESPONSE => {
                        let mut connected_handler = None;
                        if let Some(conn) = st.conns.get_mut(&key) {
                            conn.update_credit(&hdr);
                            conn.established = true;
                            connected_handler = Some(conn.handler.clone());
                        }
                        if let Some(h) = connected_handler {
                            events.push(Event::Connected(key, h));
                        }
                    }
                    VIRTIO_VSOCK_OP_RW => {
                        let mut data_handler = None;
                        let mut credit_pkt = None;
                        if let Some(conn) = st.conns.get_mut(&key) {
                            conn.update_credit(&hdr);
                            conn.fwd_cnt = conn.fwd_cnt.wrapping_add(payload_len as u32);
                            data_handler = Some(conn.handler.clone());
                            // Proactively replenish guest's send credit
                            credit_pkt = Some(self.header(key, VIRTIO_VSOCK_OP_CREDIT_UPDATE, 0, conn.fwd_cnt));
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
                            conn.update_credit(&hdr);
                        }
                    }
                    VIRTIO_VSOCK_OP_CREDIT_REQUEST => {
                        if let Some(conn) = st.conns.get(&key) {
                            let fwd = conn.fwd_cnt;
                            st.rx_queue.push_back(self.header(key, VIRTIO_VSOCK_OP_CREDIT_UPDATE, 0, fwd));
                        }
                    }
                    VIRTIO_VSOCK_OP_SHUTDOWN => {
                        if let Some(conn) = st.conns.remove(&key) {
                            st.rx_queue.push_back(self.header(key, VIRTIO_VSOCK_OP_RST, 0, conn.fwd_cnt));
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
            if events.iter().any(|e| matches!(e, Event::Closed(..))) {
                self.room.notify_all();
            }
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
                    self.dev.update_irq_locked(&mut st);
                    // The guest went away, so tell the host side of every connection.
                    let conns = std::mem::take(&mut st.conns);
                    drop(st);
                    self.dev.room.notify_all();
                    for (key, conn) in conns {
                        conn.handler.on_close(key);
                    }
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

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 0x4000_0000;
    const BUF: usize = 4096;
    const RING: u16 = 8;

    struct Quiet;
    impl VsockConnectionHandler for Quiet {
        fn on_data(&self, _: ConnKey, _: &[u8], _: &VsockSender) {}
        fn on_close(&self, _: ConnKey) {}
    }

    /// A guest that posts 4 KB receive buffers, like Linux.
    struct Guest {
        dev: Arc<VirtioVsock>,
        avail: u16,
        used: u16,
    }

    impl Guest {
        fn new() -> Self {
            let mem = Arc::new(GuestMemory::allocate(BASE, 1 << 20).unwrap());
            let dev = VirtioVsock::new(GUEST_CID, mem.clone(), 0, false);
            for i in 0..RING as u64 {
                mem.write_slice(BASE + i * 16, &(BASE + 0x10000 + i * BUF as u64).to_le_bytes()).unwrap();
                mem.write_u32_le(BASE + i * 16 + 8, BUF as u32).unwrap();
                mem.write_u16_le(BASE + i * 16 + 12, 2).unwrap(); // device-writable
                mem.write_u16_le(BASE + 0x1004 + i * 2, i as u16).unwrap();
            }
            let q = &mut dev.inner.lock().unwrap().queues[0];
            (q.size, q.ready) = (RING, true);
            (q.desc_addr, q.avail_addr, q.used_addr) = (BASE, BASE + 0x1000, BASE + 0x2000);
            Self { dev: dev.clone(), avail: 0, used: 0 }
        }

        /// Gives the device all buffers and returns the packets it fills them with.
        fn receive(&mut self) -> Vec<(VsockHdr, Vec<u8>)> {
            let mem = &self.dev.mem;
            self.avail = self.used.wrapping_add(RING);
            mem.write_u16_le(BASE + 0x1002, self.avail).unwrap();
            self.dev.flush_rx_locked(&mut self.dev.inner.lock().unwrap());
            let mut packets = Vec::new();
            while self.used != mem.read_u16_le(BASE + 0x2002).unwrap() {
                let elem = BASE + 0x2004 + (self.used % RING) as u64 * 8;
                let id = mem.read_u32_le(elem).unwrap() as u64;
                let mut raw = vec![0; mem.read_u32_le(elem + 4).unwrap() as usize];
                mem.read_slice(BASE + 0x10000 + id * BUF as u64, &mut raw).unwrap();
                let hdr = VsockHdr::from_bytes(&raw).unwrap();
                assert_eq!(hdr.len as usize, raw.len() - VSOCK_HDR_LEN, "a packet was cut short");
                packets.push((hdr, raw.split_off(VSOCK_HDR_LEN)));
                self.used = self.used.wrapping_add(1);
            }
            packets
        }

        /// What the guest's answer to a request does.
        fn accept(&self, key: ConnKey, buf_alloc: u32) {
            let mut st = self.dev.inner.lock().unwrap();
            let conn = st.conns.get_mut(&key).unwrap();
            conn.peer_buf_alloc = buf_alloc;
            conn.established = true;
        }

        fn credit(&self, key: ConnKey, read: u32) {
            let mut st = self.dev.inner.lock().unwrap();
            let conn = st.conns.get_mut(&key).unwrap();
            conn.peer_fwd_cnt = read;
            conn.credit_asked = false;
        }
    }

    #[test]
    fn large_sends_arrive_whole_and_before_the_shutdown() {
        let mut guest = Guest::new();
        let tx = guest.dev.sender();
        let key = tx.connect_guest(5555, Arc::new(Quiet));
        assert_eq!(guest.receive()[0].0.op, VIRTIO_VSOCK_OP_REQUEST);

        let sent: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        guest.accept(key, 64 * 1024);
        tx.send(key, &sent);
        tx.close(key);

        let (mut got, mut asked, mut ended) = (Vec::new(), 0, false);
        for _ in 0..200 {
            for (hdr, data) in guest.receive() {
                match hdr.op {
                    VIRTIO_VSOCK_OP_RW => {
                        assert!(!ended);
                        got.extend(data);
                    }
                    VIRTIO_VSOCK_OP_CREDIT_REQUEST => {
                        asked += 1;
                        assert_eq!(got.len() % (64 * 1024), 0, "asked while credit was left");
                        guest.credit(key, got.len() as u32);
                    }
                    VIRTIO_VSOCK_OP_SHUTDOWN => ended = true,
                    op => panic!("unexpected op {op}"),
                }
            }
        }
        assert!(got == sent, "got {} of {} bytes", got.len(), sent.len());
        assert!(ended);
        assert_eq!(asked, 4);
    }

    #[test]
    fn an_unanswered_connection_is_taken_back() {
        let mut guest = Guest::new();
        let tx = guest.dev.sender();
        let key = tx.connect_guest(5555, Arc::new(Quiet));
        tx.send(key, b"early");
        tx.close(key);
        let ops: Vec<u16> = guest.receive().iter().map(|(h, _)| h.op).collect();
        assert_eq!(ops, [VIRTIO_VSOCK_OP_REQUEST, VIRTIO_VSOCK_OP_RST]);
        assert!(guest.dev.inner.lock().unwrap().conns.is_empty());
    }
}
