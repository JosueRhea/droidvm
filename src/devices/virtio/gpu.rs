use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use crate::devices::virtio::{VirtQueue, VIRTIO_F_VERSION_1};
use crate::devices::MmioDevice;
use crate::gfxstream::{
    Gfxstream, Iovec, StreamRendererBox, StreamRendererCreateBlob, StreamRendererFence,
    StreamRendererResourceCreateArgs,
};
use crate::hv;
use crate::hv::sys;
use crate::mem::GuestMemory;
use crate::window::NativeWindowHandle;

pub const VIRTIO_ID_GPU: u32 = 16;

const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976;
const VIRTIO_MMIO_VERSION: u32 = 2;
const VIRTIO_MMIO_VENDOR: u32 = 0x4456_4d31;

// VirtIO-GPU feature bits
const VIRTIO_GPU_F_VIRGL: u64 = 1 << 0;
const VIRTIO_GPU_F_RESOURCE_UUID: u64 = 1 << 2;
const VIRTIO_GPU_F_RESOURCE_BLOB: u64 = 1 << 3;
const VIRTIO_GPU_F_CONTEXT_INIT: u64 = 1 << 4;

// VirtIO-GPU SHM IDs
const VIRTIO_GPU_SHM_ID_HOST_VISIBLE: u32 = 1;
pub const GPU_SHM_BASE: u64 = 0x2_0000_0000; // 8 GiB IPA mark (disjoint from RAM)
pub const GPU_SHM_LEN: u64 = 0x2000_0000; // 512 MiB host-visible GPU blob window

// Capsets supported by libgfxstream_backend.dylib
const CAPSET_IDS: [u32; 3] = [3, 8, 9]; // GFXSTREAM_VULKAN, GFXSTREAM_GLES, GFXSTREAM_COMPOSER

// Control commands
const CMD_GET_DISPLAY_INFO: u32 = 0x0100;
const CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
const CMD_RESOURCE_UNREF: u32 = 0x0102;
const CMD_SET_SCANOUT: u32 = 0x0103;
const CMD_RESOURCE_FLUSH: u32 = 0x0104;
const CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
const CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
const CMD_GET_CAPSET_INFO: u32 = 0x0108;
const CMD_GET_CAPSET: u32 = 0x0109;
const CMD_RESOURCE_ASSIGN_UUID: u32 = 0x010b;
const CMD_RESOURCE_CREATE_BLOB: u32 = 0x010c;
const CMD_SET_SCANOUT_BLOB: u32 = 0x010d;

// 3D & blob mapping commands
const CMD_CTX_CREATE: u32 = 0x0200;
const CMD_CTX_DESTROY: u32 = 0x0201;
const CMD_CTX_ATTACH_RESOURCE: u32 = 0x0202;
const CMD_CTX_DETACH_RESOURCE: u32 = 0x0203;
const CMD_RESOURCE_CREATE_3D: u32 = 0x0204;
const CMD_TRANSFER_TO_HOST_3D: u32 = 0x0205;
const CMD_TRANSFER_FROM_HOST_3D: u32 = 0x0206;
const CMD_SUBMIT_3D: u32 = 0x0207;
const CMD_RESOURCE_MAP_BLOB: u32 = 0x0208;
const CMD_RESOURCE_UNMAP_BLOB: u32 = 0x0209;

// Cursor commands
const CMD_UPDATE_CURSOR: u32 = 0x0300;
const CMD_MOVE_CURSOR: u32 = 0x0301;

// Responses
const RESP_OK_NODATA: u32 = 0x1100;
const RESP_OK_DISPLAY_INFO: u32 = 0x1101;
const RESP_OK_CAPSET_INFO: u32 = 0x1102;
const RESP_OK_CAPSET: u32 = 0x1103;
const RESP_OK_RESOURCE_UUID: u32 = 0x1104;
const RESP_OK_MAP_INFO: u32 = 0x1105;
const RESP_ERR_UNSPEC: u32 = 0x1200;

const FLAG_FENCE: u32 = 1 << 0;
const FLAG_INFO_RING_IDX: u32 = 1 << 1;
const CTRL_HDR_LEN: usize = 24;
const MAX_SCANOUTS: usize = 16;

struct PendingFence {
    head: u16,
    written: u32,
    fence_id: u64,
    ctx_id: u32,
    ring_idx: u8,
    has_ring_idx: bool,
}

struct MappedBlob {
    ipa: u64,
    size: usize,
}

struct TransportInner {
    dev_feat_sel: u32,
    drv_feat_sel: u32,
    drv_features: u64,
    queue_sel: usize,
    shm_sel: u32,
    queues: [VirtQueue; 2], // 0 = controlq, 1 = cursorq
    interrupt_status: u32,
    status: u32,
    irq_asserted: bool,
}

struct GpuResources {
    /// Keep guest backing iovecs alive while attached to gfxstream
    iovs: HashMap<u32, Box<[Iovec]>>,
    /// Track zero-copy hv_vm_map host-visible blobs so we unmap cleanly
    mapped_blobs: HashMap<u32, MappedBlob>,
}

pub struct VirtioGpu {
    width: u32,
    height: u32,
    mem: Arc<GuestMemory>,
    spi_intid: u32,
    config: [u8; 16],
    gfx: Gfxstream,
    worker_notify: (Mutex<bool>, Condvar),
    worker_stop: AtomicBool,
    transport: Mutex<TransportInner>,
    resources: Mutex<GpuResources>,
    pending_fences: Mutex<Vec<PendingFence>>,
    frames_flushed: AtomicU64,
    frames_presented: AtomicU64,
    has_window: bool,
    present_notify: (Mutex<Option<u32>>, Condvar),
}

unsafe impl Send for VirtioGpu {}
unsafe impl Sync for VirtioGpu {}

extern "C" fn gfxstream_fence_cb(user_data: *mut c_void, fence: *const StreamRendererFence) {
    if user_data.is_null() || fence.is_null() {
        return;
    }
    let gpu = unsafe { &*(user_data as *const VirtioGpu) };
    let f = unsafe { *fence };
    gpu.complete_fences(f);
}

impl VirtioGpu {
    pub fn new(
        width: u32,
        height: u32,
        mem: Arc<GuestMemory>,
        spi_intid: u32,
        use_kosmickrisp: bool,
        native_window: Option<(NativeWindowHandle, i32, i32)>,
    ) -> Result<Arc<Self>, String> {
        let gfx = Gfxstream::load(use_kosmickrisp)?;

        let mut config = [0u8; 16];
        // events_read=0, events_clear=0, num_scanouts=1, num_capsets=3
        config[8..12].copy_from_slice(&1u32.to_le_bytes());
        config[12..16].copy_from_slice(&(CAPSET_IDS.len() as u32).to_le_bytes());

        let gpu = Arc::new(Self {
            width,
            height,
            mem,
            spi_intid,
            config,
            gfx,
            worker_notify: (Mutex::new(false), Condvar::new()),
            worker_stop: AtomicBool::new(false),
            transport: Mutex::new(TransportInner {
                dev_feat_sel: 0,
                drv_feat_sel: 0,
                drv_features: 0,
                queue_sel: 0,
                shm_sel: 0,
                queues: [VirtQueue::new(256), VirtQueue::new(64)],
                interrupt_status: 0,
                status: 0,
                irq_asserted: false,
            }),
            resources: Mutex::new(GpuResources {
                iovs: HashMap::new(),
                mapped_blobs: HashMap::new(),
            }),
            pending_fences: Mutex::new(Vec::new()),
            frames_flushed: AtomicU64::new(0),
            frames_presented: AtomicU64::new(0),
            has_window: native_window.is_some(),
            present_notify: (Mutex::new(None), Condvar::new()),
        });

        let user_data = Arc::as_ptr(&gpu) as *mut c_void;
        gpu.gfx.init(width, height, user_data, gfxstream_fence_cb)?;
        gpu.gfx.set_vsync_hz(60);

        if let Some((_win, win_w, win_h)) = native_window {
            eprintln!(
                "[droidvm] Attached native macOS Metal IOSurface display ({win_w}x{win_h} pt -> {width}x{height} px)"
            );
            // Dedicated off-critical-path presenter thread so Vulkan->GL ColorBuffer readback
            // NEVER stalls virtio-gpu controlq or fence signaling!
            let gpu_pres = gpu.clone();
            thread::Builder::new()
                .name("display-present".to_string())
                .spawn(move || {
                    let mut buf = Vec::new();
                    while !gpu_pres.worker_stop.load(Ordering::Relaxed) {
                        let res_id = {
                            let (lock, cv) = &gpu_pres.present_notify;
                            let mut pending = lock.lock().unwrap();
                            while pending.is_none()
                                && !gpu_pres.worker_stop.load(Ordering::Relaxed)
                            {
                                pending = cv.wait(pending).unwrap();
                            }
                            pending.take()
                        };
                        let Some(res_id) = res_id else {
                            continue;
                        };
                        if let Some((_cb, w, h)) = gpu_pres.gfx.read_display_rgba(
                            res_id,
                            gpu_pres.width,
                            gpu_pres.height,
                            &mut buf,
                        ) {
                            crate::window::present_rgba(w as i32, h as i32, &buf);
                            let pseq =
                                gpu_pres.frames_presented.fetch_add(1, Ordering::Relaxed) + 1;
                            if pseq == 1 {
                                eprintln!(
                                    "[droidvm] *** First live Metal IOSurface frame presented ({w}x{h})! ***"
                                );
                            }
                        }
                    }
                })
                .map_err(|e| format!("Failed to spawn display-present thread: {e}"))?;
        }

        // Dedicated FIFO GPU controlq worker thread so MMIO QueueNotify returns to the
        // guest vCPU in <1us and gfxstream/Metal work never stalls a guest vCPU!
        let gpu_worker = gpu.clone();
        thread::Builder::new()
            .name("virtio-gpu-worker".to_string())
            .spawn(move || {
                while !gpu_worker.worker_stop.load(Ordering::Relaxed) {
                    {
                        let (lock, cv) = &gpu_worker.worker_notify;
                        let mut pending = lock.lock().unwrap();
                        while !*pending && !gpu_worker.worker_stop.load(Ordering::Relaxed) {
                            pending = cv.wait(pending).unwrap();
                        }
                        *pending = false;
                    }
                    if gpu_worker.worker_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    gpu_worker.process_controlq();
                }
            })
            .map_err(|e| format!("Failed to spawn virtio-gpu-worker: {e}"))?;

        Ok(gpu)
    }

    fn kick_worker(&self) {
        let (lock, cv) = &self.worker_notify;
        let mut pending = lock.lock().unwrap();
        *pending = true;
        cv.notify_one();
    }

    #[allow(dead_code)]
    pub fn teardown(&self) {
        self.worker_stop.store(true, Ordering::SeqCst);
        self.kick_worker();
        self.gfx.teardown();
    }

    fn update_irq_locked(&self, st: &mut TransportInner) {
        let level = st.interrupt_status != 0;
        if level != st.irq_asserted {
            st.irq_asserted = level;
            let _ = hv::gic_set_spi(self.spi_intid, level);
        }
    }

    fn complete_fences(&self, completed: StreamRendererFence) {
        let completed_has_ring = (completed.flags & FLAG_INFO_RING_IDX) != 0;
        let ready: Vec<PendingFence> = {
            let mut pf = self.pending_fences.lock().unwrap();
            let mut done = Vec::new();
            let mut i = 0;
            while i < pf.len() {
                let p = &pf[i];
                let same_timeline = if completed_has_ring && p.has_ring_idx {
                    p.ctx_id == completed.ctx_id && p.ring_idx == completed.ring_idx
                } else {
                    !completed_has_ring && !p.has_ring_idx
                };
                if same_timeline && p.fence_id <= completed.fence_id {
                    done.push(pf.remove(i));
                } else {
                    i += 1;
                }
            }
            done
        };

        if ready.is_empty() {
            return;
        }
        let mut st = self.transport.lock().unwrap();
        for p in ready {
            let _ = st.queues[0].push_used(&self.mem, p.head, p.written);
        }
        st.interrupt_status |= 1;
        self.update_irq_locked(&mut st);
    }

    fn write_resp_hdr(
        buf: &mut [u8],
        resp_type: u32,
        req_flags: u32,
        fence_id: u64,
        ctx_id: u32,
        ring_idx: u8,
    ) {
        buf[0..4].copy_from_slice(&resp_type.to_le_bytes());
        buf[4..8].copy_from_slice(&req_flags.to_le_bytes());
        buf[8..16].copy_from_slice(&fence_id.to_le_bytes());
        buf[16..20].copy_from_slice(&ctx_id.to_le_bytes());
        buf[20] = ring_idx;
        buf[21..24].fill(0);
    }

    fn parse_backing_iovs(&self, data: &[u8], nr_entries: usize) -> Box<[Iovec]> {
        let mut out = Vec::with_capacity(nr_entries);
        for i in 0..nr_entries {
            let off = i * 16;
            if off + 16 > data.len() {
                break;
            }
            let addr = u64::from_le_bytes(data[off..off + 8].try_into().unwrap());
            let len = u32::from_le_bytes(data[off + 8..off + 12].try_into().unwrap()) as usize;
            if let Some(hva) = self.mem.gpa_to_host(addr, len) {
                out.push(Iovec {
                    iov_base: hva as *mut c_void,
                    iov_len: len,
                });
            }
        }
        out.into_boxed_slice()
    }

    fn handle_control(&self, req: &[u8]) -> (Vec<u8>, Option<StreamRendererFence>) {
        if req.len() < CTRL_HDR_LEN {
            let mut r = vec![0u8; CTRL_HDR_LEN];
            Self::write_resp_hdr(&mut r, RESP_ERR_UNSPEC, 0, 0, 0, 0);
            return (r, None);
        }

        let cmd_type = u32::from_le_bytes(req[0..4].try_into().unwrap());
        let flags = u32::from_le_bytes(req[4..8].try_into().unwrap());
        let fence_id = u64::from_le_bytes(req[8..16].try_into().unwrap());
        let ctx_id = u32::from_le_bytes(req[16..20].try_into().unwrap());
        let ring_idx = req[20];

        let mut resp = vec![0u8; CTRL_HDR_LEN];
        let mut resp_type = RESP_OK_NODATA;

        match cmd_type {
            CMD_GET_DISPLAY_INFO => {
                resp.resize(CTRL_HDR_LEN + MAX_SCANOUTS * 24, 0);
                resp_type = RESP_OK_DISPLAY_INFO;
                let p0 = &mut resp[CTRL_HDR_LEN..CTRL_HDR_LEN + 24];
                p0[8..12].copy_from_slice(&self.width.to_le_bytes());
                p0[12..16].copy_from_slice(&self.height.to_le_bytes());
                p0[16..20].copy_from_slice(&1u32.to_le_bytes()); // enabled
            }
            CMD_GET_CAPSET_INFO if req.len() >= 32 => {
                let idx = u32::from_le_bytes(req[24..28].try_into().unwrap()) as usize;
                resp.resize(40, 0);
                if let Some(&cap_id) = CAPSET_IDS.get(idx) {
                    let (max_ver, max_size) = self.gfx.get_cap_set(cap_id);
                    resp_type = RESP_OK_CAPSET_INFO;
                    resp[24..28].copy_from_slice(&cap_id.to_le_bytes());
                    resp[28..32].copy_from_slice(&max_ver.to_le_bytes());
                    resp[32..36].copy_from_slice(&max_size.to_le_bytes());
                } else {
                    resp_type = RESP_ERR_UNSPEC;
                }
            }
            CMD_GET_CAPSET if req.len() >= 32 => {
                let cap_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let cap_ver = u32::from_le_bytes(req[28..32].try_into().unwrap());
                let (_max_ver, max_size) = self.gfx.get_cap_set(cap_id);
                if max_size > 0 {
                    resp.resize(CTRL_HDR_LEN + max_size as usize, 0);
                    self.gfx
                        .fill_caps(cap_id, cap_ver, &mut resp[CTRL_HDR_LEN..]);
                    resp_type = RESP_OK_CAPSET;
                } else {
                    resp_type = RESP_ERR_UNSPEC;
                }
            }
            CMD_CTX_CREATE if req.len() >= 96 => {
                let nlen = (u32::from_le_bytes(req[24..28].try_into().unwrap()) as usize).min(64);
                let context_init = u32::from_le_bytes(req[28..32].try_into().unwrap());
                let name = &req[32..32 + nlen];
                let rc = self.gfx.context_create(ctx_id, name, context_init);
                if rc != 0 {
                    eprintln!(
                        "[gpu] context_create FAILED rc={rc} ctx={ctx_id} init={context_init} name={:?}",
                        String::from_utf8_lossy(name)
                    );
                    resp_type = RESP_ERR_UNSPEC;
                }
            }
            CMD_CTX_DESTROY => {
                self.gfx.context_destroy(ctx_id);
            }
            CMD_CTX_ATTACH_RESOURCE if req.len() >= 28 => {
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                self.gfx.ctx_attach_resource(ctx_id, res_id);
            }
            CMD_CTX_DETACH_RESOURCE if req.len() >= 28 => {
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                self.gfx.ctx_detach_resource(ctx_id, res_id);
            }
            CMD_RESOURCE_CREATE_2D if req.len() >= 40 => {
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let format = u32::from_le_bytes(req[28..32].try_into().unwrap());
                let width = u32::from_le_bytes(req[32..36].try_into().unwrap());
                let height = u32::from_le_bytes(req[36..40].try_into().unwrap());
                let args = StreamRendererResourceCreateArgs {
                    handle: res_id,
                    target: 2, // PIPE_TEXTURE_2D
                    format,
                    bind: 1 << 1, // VIRGL_BIND_RENDER_TARGET
                    width,
                    height,
                    depth: 1,
                    array_size: 1,
                    last_level: 0,
                    nr_samples: 0,
                    flags: 0,
                };
                if self.gfx.resource_create(args) != 0 {
                    resp_type = RESP_ERR_UNSPEC;
                }
            }
            CMD_RESOURCE_CREATE_3D if req.len() >= 72 => {
                let mut args = StreamRendererResourceCreateArgs {
                    handle: u32::from_le_bytes(req[24..28].try_into().unwrap()),
                    target: u32::from_le_bytes(req[28..32].try_into().unwrap()),
                    format: u32::from_le_bytes(req[32..36].try_into().unwrap()),
                    bind: u32::from_le_bytes(req[36..40].try_into().unwrap()),
                    width: u32::from_le_bytes(req[40..44].try_into().unwrap()),
                    height: u32::from_le_bytes(req[44..48].try_into().unwrap()),
                    depth: u32::from_le_bytes(req[48..52].try_into().unwrap()),
                    array_size: u32::from_le_bytes(req[52..56].try_into().unwrap()),
                    last_level: u32::from_le_bytes(req[56..60].try_into().unwrap()),
                    nr_samples: u32::from_le_bytes(req[60..64].try_into().unwrap()),
                    flags: u32::from_le_bytes(req[64..68].try_into().unwrap()),
                };
                if args.width == self.width && args.height == self.height {
                    args.bind |= 0x5000_0000;
                }
                if self.gfx.resource_create(args) != 0 {
                    resp_type = RESP_ERR_UNSPEC;
                }
            }
            CMD_RESOURCE_UNREF if req.len() >= 28 => {
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let mapped = {
                    let mut r = self.resources.lock().unwrap();
                    r.iovs.remove(&res_id);
                    r.mapped_blobs.remove(&res_id)
                };
                if let Some(m) = mapped {
                    unsafe {
                        let _ = hv::vm_unmap(m.ipa, m.size);
                    }
                    let _ = self.gfx.resource_unmap(res_id);
                }
                self.gfx.resource_unref(res_id);
            }
            CMD_RESOURCE_ATTACH_BACKING if req.len() >= 32 => {
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let nr_entries = u32::from_le_bytes(req[28..32].try_into().unwrap()) as usize;
                let mut iovs = self.parse_backing_iovs(&req[32..], nr_entries);
                let rc = self.gfx.resource_attach_iov(res_id, &mut iovs);
                if rc == 0 {
                    self.resources.lock().unwrap().iovs.insert(res_id, iovs);
                } else {
                    resp_type = RESP_ERR_UNSPEC;
                }
            }
            CMD_RESOURCE_DETACH_BACKING if req.len() >= 28 => {
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                self.gfx.resource_detach_iov(res_id);
                self.resources.lock().unwrap().iovs.remove(&res_id);
            }
            CMD_RESOURCE_ASSIGN_UUID if req.len() >= 28 => {
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                resp.resize(40, 0);
                resp_type = RESP_OK_RESOURCE_UUID;
                resp[24..28].copy_from_slice(&res_id.to_be_bytes());
                resp[28..40].copy_from_slice(b"DROIDVM-UUID");
            }
            CMD_RESOURCE_CREATE_BLOB if req.len() >= 56 => {
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let blob_mem = u32::from_le_bytes(req[28..32].try_into().unwrap());
                let blob_flags = u32::from_le_bytes(req[32..36].try_into().unwrap());
                let nr_entries = u32::from_le_bytes(req[36..40].try_into().unwrap()) as usize;
                let blob_id = u64::from_le_bytes(req[40..48].try_into().unwrap());
                let size = u64::from_le_bytes(req[48..56].try_into().unwrap());

                let iovs = if nr_entries > 0 {
                    self.parse_backing_iovs(&req[56..], nr_entries)
                } else {
                    Vec::new().into_boxed_slice()
                };

                let create_blob = StreamRendererCreateBlob {
                    blob_mem,
                    blob_flags,
                    blob_id,
                    size,
                };
                let rc = self.gfx.create_blob(ctx_id, res_id, &create_blob, &iovs);
                if rc == 0 {
                    if !iovs.is_empty() {
                        self.resources.lock().unwrap().iovs.insert(res_id, iovs);
                    }
                } else {
                    eprintln!(
                        "[gpu] create_blob FAILED rc={rc} ctx={ctx_id} res={res_id} mem={blob_mem} flags={blob_flags} blob_id={blob_id} size={size} iovs={}",
                        iovs.len()
                    );
                    resp_type = RESP_ERR_UNSPEC;
                }
            }
            CMD_RESOURCE_MAP_BLOB if req.len() >= 40 => {
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let offset = u64::from_le_bytes(req[32..40].try_into().unwrap());
                resp.resize(32, 0);

                match self.gfx.resource_map(res_id) {
                    Ok((hva, size)) => {
                        let page = 16 * 1024usize; // Apple Silicon 16 KiB page alignment
                        let aligned_size = ((size as usize) + page - 1) & !(page - 1);
                        let ipa = GPU_SHM_BASE + offset;
                        if offset + (aligned_size as u64) <= GPU_SHM_LEN {
                            let map_res = unsafe {
                                hv::vm_map(
                                    hva,
                                    ipa,
                                    aligned_size,
                                    sys::HV_MEMORY_READ | sys::HV_MEMORY_WRITE,
                                )
                            };
                            match map_res {
                                Ok(()) => {
                                    self.resources.lock().unwrap().mapped_blobs.insert(
                                        res_id,
                                        MappedBlob {
                                            ipa,
                                            size: aligned_size,
                                        },
                                    );
                                    let map_info = self.gfx.resource_map_info(res_id);
                                    resp_type = RESP_OK_MAP_INFO;
                                    resp[24..28].copy_from_slice(&map_info.to_le_bytes());
                                }
                                Err(e) => {
                                    eprintln!("[gpu] hv_vm_map blob res={res_id} ipa=0x{ipa:x} len=0x{aligned_size:x} failed: {e}");
                                    let _ = self.gfx.resource_unmap(res_id);
                                    resp_type = RESP_ERR_UNSPEC;
                                }
                            }
                        } else {
                            let _ = self.gfx.resource_unmap(res_id);
                            resp_type = RESP_ERR_UNSPEC;
                        }
                    }
                    Err(_) => {
                        resp_type = RESP_ERR_UNSPEC;
                    }
                }
            }
            CMD_RESOURCE_UNMAP_BLOB if req.len() >= 28 => {
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let mapped = self.resources.lock().unwrap().mapped_blobs.remove(&res_id);
                if let Some(m) = mapped {
                    unsafe {
                        let _ = hv::vm_unmap(m.ipa, m.size);
                    }
                }
                let _ = self.gfx.resource_unmap(res_id);
            }
            CMD_TRANSFER_TO_HOST_2D if req.len() >= 52 => {
                let rx = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let ry = u32::from_le_bytes(req[28..32].try_into().unwrap());
                let rw = u32::from_le_bytes(req[32..36].try_into().unwrap());
                let rh = u32::from_le_bytes(req[36..40].try_into().unwrap());
                let offset = u64::from_le_bytes(req[40..48].try_into().unwrap());
                let res_id = u32::from_le_bytes(req[48..52].try_into().unwrap());
                let b = StreamRendererBox {
                    x: rx,
                    y: ry,
                    z: 0,
                    w: rw,
                    h: rh,
                    d: 1,
                };
                if self.gfx.transfer_write_iov(res_id, ctx_id, 0, 0, 0, b, offset) != 0 {
                    resp_type = RESP_ERR_UNSPEC;
                }
            }
            CMD_TRANSFER_TO_HOST_3D if req.len() >= 72 => {
                let b = StreamRendererBox {
                    x: u32::from_le_bytes(req[24..28].try_into().unwrap()),
                    y: u32::from_le_bytes(req[28..32].try_into().unwrap()),
                    z: u32::from_le_bytes(req[32..36].try_into().unwrap()),
                    w: u32::from_le_bytes(req[36..40].try_into().unwrap()),
                    h: u32::from_le_bytes(req[40..44].try_into().unwrap()),
                    d: u32::from_le_bytes(req[44..48].try_into().unwrap()),
                };
                let offset = u64::from_le_bytes(req[48..56].try_into().unwrap());
                let res_id = u32::from_le_bytes(req[56..60].try_into().unwrap());
                let level = u32::from_le_bytes(req[60..64].try_into().unwrap());
                let stride = u32::from_le_bytes(req[64..68].try_into().unwrap());
                let layer_stride = u32::from_le_bytes(req[68..72].try_into().unwrap());
                if self
                    .gfx
                    .transfer_write_iov(res_id, ctx_id, level, stride, layer_stride, b, offset)
                    != 0
                {
                    resp_type = RESP_ERR_UNSPEC;
                }
            }
            CMD_TRANSFER_FROM_HOST_3D if req.len() >= 72 => {
                let b = StreamRendererBox {
                    x: u32::from_le_bytes(req[24..28].try_into().unwrap()),
                    y: u32::from_le_bytes(req[28..32].try_into().unwrap()),
                    z: u32::from_le_bytes(req[32..36].try_into().unwrap()),
                    w: u32::from_le_bytes(req[36..40].try_into().unwrap()),
                    h: u32::from_le_bytes(req[40..44].try_into().unwrap()),
                    d: u32::from_le_bytes(req[44..48].try_into().unwrap()),
                };
                let offset = u64::from_le_bytes(req[48..56].try_into().unwrap());
                let res_id = u32::from_le_bytes(req[56..60].try_into().unwrap());
                let level = u32::from_le_bytes(req[60..64].try_into().unwrap());
                let stride = u32::from_le_bytes(req[64..68].try_into().unwrap());
                let layer_stride = u32::from_le_bytes(req[68..72].try_into().unwrap());
                if self
                    .gfx
                    .transfer_read_iov(res_id, ctx_id, level, stride, layer_stride, b, offset)
                    != 0
                {
                    resp_type = RESP_ERR_UNSPEC;
                }
            }
            CMD_SUBMIT_3D if req.len() >= 32 => {
                // struct virtio_gpu_cmd_submit: hdr(24) + size(4) + padding(4) + cmd[size]
                let size = u32::from_le_bytes(req[24..28].try_into().unwrap()) as usize;
                let end = (32 + size).min(req.len());
                if self.gfx.submit_cmd(ctx_id, &req[32..end]) != 0 {
                    resp_type = RESP_ERR_UNSPEC;
                }
            }
            CMD_SET_SCANOUT | CMD_SET_SCANOUT_BLOB | CMD_UPDATE_CURSOR | CMD_MOVE_CURSOR => {}
            CMD_RESOURCE_FLUSH if req.len() >= 44 => {
                let res_id = u32::from_le_bytes(req[40..44].try_into().unwrap());
                self.gfx.flush(res_id);
                let seq = self.frames_flushed.fetch_add(1, Ordering::Relaxed) + 1;
                if seq == 1 {
                    eprintln!(
                        "[droidvm] *** First hardware-accelerated Apple M5 frame flushed (res={res_id}, {}x{})! ***",
                        self.width, self.height
                    );
                }
                if self.has_window {
                    let (lock, cv) = &self.present_notify;
                    *lock.lock().unwrap() = Some(res_id);
                    cv.notify_one();
                }
            }
            _ => {
                resp_type = RESP_ERR_UNSPEC;
            }
        }

        Self::write_resp_hdr(&mut resp, resp_type, flags, fence_id, ctx_id, ring_idx);

        let async_fence = if (flags & FLAG_FENCE) != 0 {
            Some(StreamRendererFence {
                flags,
                fence_id,
                ctx_id,
                ring_idx,
            })
        } else {
            None
        };

        (resp, async_fence)
    }

    fn process_controlq(&self) {
        loop {
            // Pop one descriptor chain under transport lock, then release lock during gfxstream work
            let next_item = {
                let mut st = self.transport.lock().unwrap();
                st.queues[0]
                    .pop_avail(&self.mem)
                    .and_then(|head| st.queues[0].read_chain(&self.mem, head).map(|c| (head, c)))
            };
            let Some((head, chain)) = next_item else {
                break;
            };

            let mut req = Vec::new();
            for d in &chain {
                if !d.is_write_only() {
                    let mut buf = vec![0u8; d.len as usize];
                    if self.mem.read_slice(d.addr, &mut buf).is_some() {
                        req.extend_from_slice(&buf);
                    }
                }
            }

            let (resp, async_fence) = self.handle_control(&req);

            let mut written = 0usize;
            for d in &chain {
                if !d.is_write_only() || written >= resp.len() {
                    continue;
                }
                let take = (d.len as usize).min(resp.len() - written);
                let _ = self.mem.write_slice(d.addr, &resp[written..written + take]);
                written += take;
            }

            if let Some(fence) = async_fence {
                {
                    let mut pf = self.pending_fences.lock().unwrap();
                    pf.push(PendingFence {
                        head,
                        written: written as u32,
                        fence_id: fence.fence_id,
                        ctx_id: fence.ctx_id,
                        ring_idx: fence.ring_idx,
                        has_ring_idx: (fence.flags & FLAG_INFO_RING_IDX) != 0,
                    });
                }
                // Call outside locks! May invoke gfxstream_fence_cb synchronously or asynchronously.
                let rc = self.gfx.create_fence(&fence);
                if rc != 0 {
                    // Fallback: complete immediately if fence creation failed
                    self.complete_fences(fence);
                }
            } else {
                let mut st = self.transport.lock().unwrap();
                let _ = st.queues[0].push_used(&self.mem, head, written as u32);
                st.interrupt_status |= 1;
                self.update_irq_locked(&mut st);
            }
        }
    }

    fn process_cursorq(&self) {
        let mut st = self.transport.lock().unwrap();
        let mut any = false;
        while let Some(head) = st.queues[1].pop_avail(&self.mem) {
            let _ = st.queues[1].push_used(&self.mem, head, 0);
            any = true;
        }
        if any {
            st.interrupt_status |= 1;
            self.update_irq_locked(&mut st);
        }
    }
}

pub struct VirtioGpuMmio {
    dev: Arc<VirtioGpu>,
}

impl VirtioGpuMmio {
    pub fn new(dev: Arc<VirtioGpu>) -> Self {
        Self { dev }
    }
}

impl MmioDevice for VirtioGpuMmio {
    fn read(&self, offset: u64, size: usize) -> u64 {
        if offset >= 0x100 {
            let off = (offset - 0x100) as usize;
            if off + size <= self.dev.config.len() {
                let mut tmp = [0u8; 8];
                tmp[..size].copy_from_slice(&self.dev.config[off..off + size]);
                return u64::from_le_bytes(tmp);
            }
            return 0;
        }
        let st = self.dev.transport.lock().unwrap();
        let val: u32 = match offset {
            0x000 => VIRTIO_MMIO_MAGIC,
            0x004 => VIRTIO_MMIO_VERSION,
            0x008 => VIRTIO_ID_GPU,
            0x00c => VIRTIO_MMIO_VENDOR,
            0x010 => {
                let feats = VIRTIO_GPU_F_VIRGL
                    | VIRTIO_GPU_F_RESOURCE_UUID
                    | VIRTIO_GPU_F_RESOURCE_BLOB
                    | VIRTIO_GPU_F_CONTEXT_INIT
                    | VIRTIO_F_VERSION_1;
                match st.dev_feat_sel {
                    0 => feats as u32,
                    1 => (feats >> 32) as u32,
                    _ => 0,
                }
            }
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
            // SHMLen / SHMBase for VIRTIO_GPU_SHM_ID_HOST_VISIBLE (id = 1)
            0x0b0 => {
                if st.shm_sel == VIRTIO_GPU_SHM_ID_HOST_VISIBLE {
                    GPU_SHM_LEN as u32
                } else {
                    u32::MAX
                }
            }
            0x0b4 => {
                if st.shm_sel == VIRTIO_GPU_SHM_ID_HOST_VISIBLE {
                    (GPU_SHM_LEN >> 32) as u32
                } else {
                    u32::MAX
                }
            }
            0x0b8 => {
                if st.shm_sel == VIRTIO_GPU_SHM_ID_HOST_VISIBLE {
                    GPU_SHM_BASE as u32
                } else {
                    u32::MAX
                }
            }
            0x0bc => {
                if st.shm_sel == VIRTIO_GPU_SHM_ID_HOST_VISIBLE {
                    (GPU_SHM_BASE >> 32) as u32
                } else {
                    u32::MAX
                }
            }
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
            match v {
                0 => self.dev.kick_worker(),
                1 => self.dev.process_cursorq(),
                _ => {}
            }
            return;
        }

        let mut st = self.dev.transport.lock().unwrap();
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
            0x0ac => st.shm_sel = v,
            _ => {}
        }
    }
}
