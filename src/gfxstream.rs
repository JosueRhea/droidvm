#![allow(non_camel_case_types, dead_code)]

use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::path::PathBuf;
use std::ptr;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct StreamRendererParam {
    pub key: u64,
    pub value: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct StreamRendererFence {
    pub flags: u32,
    pub fence_id: u64,
    pub ctx_id: u32,
    pub ring_idx: u8,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct StreamRendererResourceCreateArgs {
    pub handle: u32,
    pub target: u32,
    pub format: u32,
    pub bind: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub array_size: u32,
    pub last_level: u32,
    pub nr_samples: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct StreamRendererBox {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub w: u32,
    pub h: u32,
    pub d: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct StreamRendererCreateBlob {
    pub blob_mem: u32,
    pub blob_flags: u32,
    pub blob_id: u64,
    pub size: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct StreamRendererHandle {
    pub os_handle: i64,
    pub handle_type: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct StreamRendererCommand {
    pub ctx_id: u32,
    pub cmd_size: u32,
    pub cmd: *const u8,
    pub num_in_fences: u32,
    pub in_fence_descriptors: *const u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Iovec {
    pub iov_base: *mut c_void,
    pub iov_len: usize,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GfxstreamRect {
    pub pos_x: u32,
    pub pos_y: u32,
    pub width: u32,
    pub height: u32,
}

pub type FenceCallback = extern "C" fn(user_data: *mut c_void, fence: *const StreamRendererFence);

// STREAM_RENDERER_PARAM_* keys
pub const PARAM_USER_DATA: u64 = 1;
pub const PARAM_RENDERER_FLAGS: u64 = 2;
pub const PARAM_FENCE_CALLBACK: u64 = 3;
pub const PARAM_WIN0_WIDTH: u64 = 4;
pub const PARAM_WIN0_HEIGHT: u64 = 5;
pub const PARAM_RENDERER_FEATURES: u64 = 11;

// STREAM_RENDERER_FLAGS_* bits
pub const FLAGS_USE_EGL: u64 = 1 << 0;
pub const FLAGS_USE_SURFACELESS: u64 = 1 << 3;
pub const FLAGS_USE_GLES: u64 = 1 << 4;
pub const FLAGS_USE_VK: u64 = 1 << 5;

type FnInit = unsafe extern "C" fn(*mut StreamRendererParam, u64) -> c_int;
type FnTeardown = unsafe extern "C" fn();
type FnGetCapSet = unsafe extern "C" fn(u32, *mut u32, *mut u32);
type FnFillCaps = unsafe extern "C" fn(u32, u32, *mut c_void);
type FnContextCreate = unsafe extern "C" fn(u32, u32, *const c_char, u32) -> c_int;
type FnContextDestroy = unsafe extern "C" fn(u32);
type FnResourceCreate =
    unsafe extern "C" fn(*mut StreamRendererResourceCreateArgs, *mut Iovec, u32) -> c_int;
type FnResourceUnref = unsafe extern "C" fn(u32);
type FnResourceAttachIov = unsafe extern "C" fn(c_int, *mut Iovec, c_int) -> c_int;
type FnResourceDetachIov = unsafe extern "C" fn(c_int, *mut *mut Iovec, *mut c_int);
type FnCtxAttachResource = unsafe extern "C" fn(c_int, c_int);
type FnCtxDetachResource = unsafe extern "C" fn(c_int, c_int);
type FnSubmitCmd = unsafe extern "C" fn(*mut StreamRendererCommand) -> c_int;
type FnTransferReadIov = unsafe extern "C" fn(
    u32,
    u32,
    u32,
    u32,
    u32,
    *mut StreamRendererBox,
    u64,
    *mut Iovec,
    c_int,
) -> c_int;
type FnTransferWriteIov = unsafe extern "C" fn(
    u32,
    u32,
    c_int,
    u32,
    u32,
    *mut StreamRendererBox,
    u64,
    *mut Iovec,
    c_uint,
) -> c_int;
type FnCreateBlob = unsafe extern "C" fn(
    u32,
    u32,
    *const StreamRendererCreateBlob,
    *const Iovec,
    u32,
    *const StreamRendererHandle,
) -> c_int;
type FnResourceMap = unsafe extern "C" fn(u32, *mut *mut c_void, *mut u64) -> c_int;
type FnResourceUnmap = unsafe extern "C" fn(u32) -> c_int;
type FnResourceMapInfo = unsafe extern "C" fn(u32, *mut u32) -> c_int;
type FnCreateFence = unsafe extern "C" fn(*const StreamRendererFence) -> c_int;
type FnFlush = unsafe extern "C" fn(u32);
type FnGetFb = unsafe extern "C" fn() -> *mut c_void;
type FnGetLastPostedCb = unsafe extern "C" fn(*mut c_void) -> u32;
type FnReadColorBufferFmt = unsafe extern "C" fn(
    *mut c_void,
    u32,
    c_int,
    c_int,
    c_int,
    c_int,
    u32,
    *mut c_void,
    u64,
);
type FnSetVsyncHz = unsafe extern "C" fn(i32);

pub struct Gfxstream {
    _handle: *mut c_void,
    init_fn: FnInit,
    teardown_fn: FnTeardown,
    pub get_cap_set_fn: FnGetCapSet,
    pub fill_caps_fn: FnFillCaps,
    pub context_create_fn: FnContextCreate,
    pub context_destroy_fn: FnContextDestroy,
    pub resource_create_fn: FnResourceCreate,
    pub resource_unref_fn: FnResourceUnref,
    pub resource_attach_iov_fn: FnResourceAttachIov,
    pub resource_detach_iov_fn: FnResourceDetachIov,
    pub ctx_attach_resource_fn: FnCtxAttachResource,
    pub ctx_detach_resource_fn: FnCtxDetachResource,
    pub submit_cmd_fn: FnSubmitCmd,
    pub transfer_read_iov_fn: FnTransferReadIov,
    pub transfer_write_iov_fn: FnTransferWriteIov,
    pub create_blob_fn: FnCreateBlob,
    pub resource_map_fn: FnResourceMap,
    pub resource_unmap_fn: FnResourceUnmap,
    pub resource_map_info_fn: FnResourceMapInfo,
    pub create_fence_fn: FnCreateFence,
    pub flush_fn: FnFlush,
    pub get_fb_fn: Option<FnGetFb>,
    pub get_last_posted_cb_fn: Option<FnGetLastPostedCb>,
    pub read_color_buffer_fmt_fn: Option<FnReadColorBufferFmt>,
    pub set_vsync_hz_fn: Option<FnSetVsyncHz>,
}

unsafe impl Send for Gfxstream {}
unsafe impl Sync for Gfxstream {}

unsafe fn load_sym<T>(handle: *mut c_void, name: &str) -> Result<T, String> {
    let cname = CString::new(name).unwrap();
    let sym = libc::dlsym(handle, cname.as_ptr());
    if sym.is_null() {
        return Err(format!("Missing symbol `{name}` in libgfxstream_backend.dylib"));
    }
    Ok(std::mem::transmute_copy(&sym))
}

impl Gfxstream {
    /// Dynamically loads `libgfxstream_backend.dylib` and configures Mesa KosmicKrisp
    /// (native Vulkan 1.4-on-Metal for Apple Silicon).
    pub fn load(use_kosmickrisp: bool) -> Result<Self, String> {
        // Point Vulkan loader at KosmicKrisp (or MoltenVK fallback) before init
        if std::env::var_os("VK_ICD_FILENAMES").is_none() {
            if let Ok(home) = std::env::var("HOME") {
                let vk_dir = PathBuf::from(home).join("Library/Android/sdk/emulator/lib64/vulkan");
                let icd = if use_kosmickrisp {
                    vk_dir.join("libkosmickrisp_icd.json")
                } else {
                    vk_dir.join("MoltenVK_icd.json")
                };
                if icd.exists() {
                    std::env::set_var("VK_ICD_FILENAMES", &icd);
                }
            }
        }

        // Prefer ANGLE-on-Metal for OpenGL ES 3.x translation instead of deprecated macOS OpenGL 2.1/4.1
        if std::env::var_os("ANGLE_DEFAULT_PLATFORM").is_none() {
            std::env::set_var("ANGLE_DEFAULT_PLATFORM", "metal");
        }

        let lib_name = CString::new("libgfxstream_backend.dylib").unwrap();
        let handle = unsafe { libc::dlopen(lib_name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            let err = unsafe {
                let p = libc::dlerror();
                if p.is_null() {
                    "unknown dlopen error".to_string()
                } else {
                    CStr::from_ptr(p).to_string_lossy().into_owned()
                }
            };
            return Err(format!("Failed to dlopen libgfxstream_backend.dylib: {err}"));
        }

        unsafe {
            Ok(Self {
                _handle: handle,
                init_fn: load_sym(handle, "stream_renderer_init")?,
                teardown_fn: load_sym(handle, "stream_renderer_teardown")?,
                get_cap_set_fn: load_sym(handle, "stream_renderer_get_cap_set")?,
                fill_caps_fn: load_sym(handle, "stream_renderer_fill_caps")?,
                context_create_fn: load_sym(handle, "stream_renderer_context_create")?,
                context_destroy_fn: load_sym(handle, "stream_renderer_context_destroy")?,
                resource_create_fn: load_sym(handle, "stream_renderer_resource_create")?,
                resource_unref_fn: load_sym(handle, "stream_renderer_resource_unref")?,
                resource_attach_iov_fn: load_sym(handle, "stream_renderer_resource_attach_iov")?,
                resource_detach_iov_fn: load_sym(handle, "stream_renderer_resource_detach_iov")?,
                ctx_attach_resource_fn: load_sym(handle, "stream_renderer_ctx_attach_resource")?,
                ctx_detach_resource_fn: load_sym(handle, "stream_renderer_ctx_detach_resource")?,
                submit_cmd_fn: load_sym(handle, "stream_renderer_submit_cmd")?,
                transfer_read_iov_fn: load_sym(handle, "stream_renderer_transfer_read_iov")?,
                transfer_write_iov_fn: load_sym(handle, "stream_renderer_transfer_write_iov")?,
                create_blob_fn: load_sym(handle, "stream_renderer_create_blob")?,
                resource_map_fn: load_sym(handle, "stream_renderer_resource_map")?,
                resource_unmap_fn: load_sym(handle, "stream_renderer_resource_unmap")?,
                resource_map_info_fn: load_sym(handle, "stream_renderer_resource_map_info")?,
                create_fence_fn: load_sym(handle, "stream_renderer_create_fence")?,
                flush_fn: load_sym(handle, "stream_renderer_flush")?,
                get_fb_fn: load_sym(handle, "_ZN9gfxstream4host11FrameBuffer5getFBEv").ok(),
                get_last_posted_cb_fn: load_sym(
                    handle,
                    "_ZN9gfxstream4host11FrameBuffer24getLastPostedColorBufferEv",
                )
                .ok(),
                read_color_buffer_fmt_fn: load_sym(
                    handle,
                    "_ZN9gfxstream4host11FrameBuffer15readColorBufferEjiiiiNS0_15GfxstreamFormatEPvy",
                )
                .ok(),
                set_vsync_hz_fn: load_sym(handle, "android_setVsyncHz").ok(),
            })
        }
    }

    pub fn init(
        &self,
        width: u32,
        height: u32,
        user_data: *mut c_void,
        fence_cb: FenceCallback,
    ) -> Result<(), String> {
        // Pure ANGLE-on-Metal with GL HostComposition (matching macOS advancedFeatures.ini):
        // CompositorGl composites all Android layers directly on Apple M5 Metal into the display ColorBuffer!
        let feats = CString::new(
            "VirtioGpuNext:enabled,\
             VirtioGpuFenceContexts:enabled,\
             VirtioGpuNativeSync:enabled,\
             HasSharedSlotsHostMemoryAllocator:enabled,\
             Vulkan:disabled,\
             HostComposition:enabled,\
             AsyncComposeSupport:enabled,\
             GlAsyncSwap:enabled,\
             Minigbm:enabled,\
             HwcMultiConfigs:enabled,\
             NoDelayCloseColorBuffer:enabled,\
             GlPipeChecksum:disabled,\
             MinimalLogging:enabled",
        )
        .unwrap();

        let flags = FLAGS_USE_EGL | FLAGS_USE_SURFACELESS | FLAGS_USE_GLES;
        let mut params = [
            StreamRendererParam {
                key: PARAM_USER_DATA,
                value: user_data as usize as u64,
            },
            StreamRendererParam {
                key: PARAM_RENDERER_FLAGS,
                value: flags,
            },
            StreamRendererParam {
                key: PARAM_FENCE_CALLBACK,
                value: fence_cb as usize as u64,
            },
            StreamRendererParam {
                key: PARAM_WIN0_WIDTH,
                value: width as u64,
            },
            StreamRendererParam {
                key: PARAM_WIN0_HEIGHT,
                value: height as u64,
            },
            StreamRendererParam {
                key: PARAM_RENDERER_FEATURES,
                value: feats.as_ptr() as usize as u64,
            },
        ];

        let rc = unsafe { (self.init_fn)(params.as_mut_ptr(), params.len() as u64) };
        if rc != 0 {
            return Err(format!("stream_renderer_init failed with rc={rc}"));
        }
        Ok(())
    }

    pub fn teardown(&self) {
        unsafe { (self.teardown_fn)() }
    }

    pub fn get_cap_set(&self, capset_id: u32) -> (u32, u32) {
        let mut ver = 0u32;
        let mut size = 0u32;
        unsafe { (self.get_cap_set_fn)(capset_id, &mut ver, &mut size) };
        (ver, size)
    }

    pub fn fill_caps(&self, capset_id: u32, version: u32, out: &mut [u8]) {
        unsafe {
            (self.fill_caps_fn)(capset_id, version, out.as_mut_ptr() as *mut c_void);
        }
    }

    pub fn context_create(&self, ctx_id: u32, name: &[u8], context_init: u32) -> i32 {
        unsafe {
            (self.context_create_fn)(
                ctx_id,
                name.len() as u32,
                name.as_ptr() as *const c_char,
                context_init,
            )
        }
    }

    pub fn context_destroy(&self, ctx_id: u32) {
        unsafe { (self.context_destroy_fn)(ctx_id) }
    }

    pub fn resource_create(&self, mut args: StreamRendererResourceCreateArgs) -> i32 {
        unsafe { (self.resource_create_fn)(&mut args, ptr::null_mut(), 0) }
    }

    pub fn resource_unref(&self, res_id: u32) {
        unsafe { (self.resource_unref_fn)(res_id) }
    }

    pub fn resource_attach_iov(&self, res_id: u32, iovs: &mut [Iovec]) -> i32 {
        unsafe {
            (self.resource_attach_iov_fn)(res_id as c_int, iovs.as_mut_ptr(), iovs.len() as c_int)
        }
    }

    pub fn resource_detach_iov(&self, res_id: u32) {
        let mut iov_ptr: *mut Iovec = ptr::null_mut();
        let mut num: c_int = 0;
        unsafe { (self.resource_detach_iov_fn)(res_id as c_int, &mut iov_ptr, &mut num) }
    }

    pub fn ctx_attach_resource(&self, ctx_id: u32, res_id: u32) {
        unsafe { (self.ctx_attach_resource_fn)(ctx_id as c_int, res_id as c_int) }
    }

    pub fn ctx_detach_resource(&self, ctx_id: u32, res_id: u32) {
        unsafe { (self.ctx_detach_resource_fn)(ctx_id as c_int, res_id as c_int) }
    }

    pub fn submit_cmd(&self, ctx_id: u32, cmd: &[u8]) -> i32 {
        let mut c = StreamRendererCommand {
            ctx_id,
            cmd_size: cmd.len() as u32,
            cmd: cmd.as_ptr(),
            num_in_fences: 0,
            in_fence_descriptors: ptr::null(),
        };
        unsafe { (self.submit_cmd_fn)(&mut c) }
    }

    pub fn transfer_write_iov(
        &self,
        res_id: u32,
        ctx_id: u32,
        level: u32,
        stride: u32,
        layer_stride: u32,
        mut b: StreamRendererBox,
        offset: u64,
    ) -> i32 {
        unsafe {
            (self.transfer_write_iov_fn)(
                res_id,
                ctx_id,
                level as c_int,
                stride,
                layer_stride,
                &mut b,
                offset,
                ptr::null_mut(),
                0,
            )
        }
    }

    pub fn transfer_read_iov(
        &self,
        res_id: u32,
        ctx_id: u32,
        level: u32,
        stride: u32,
        layer_stride: u32,
        mut b: StreamRendererBox,
        offset: u64,
    ) -> i32 {
        unsafe {
            (self.transfer_read_iov_fn)(
                res_id,
                ctx_id,
                level,
                stride,
                layer_stride,
                &mut b,
                offset,
                ptr::null_mut(),
                0,
            )
        }
    }

    pub fn create_blob(
        &self,
        ctx_id: u32,
        res_id: u32,
        blob: &StreamRendererCreateBlob,
        iovs: &[Iovec],
    ) -> i32 {
        unsafe {
            let ptr = if iovs.is_empty() {
                ptr::null()
            } else {
                iovs.as_ptr()
            };
            (self.create_blob_fn)(ctx_id, res_id, blob, ptr, iovs.len() as u32, ptr::null())
        }
    }

    pub fn resource_map(&self, res_id: u32) -> Result<(*mut c_void, u64), i32> {
        let mut hva: *mut c_void = ptr::null_mut();
        let mut size: u64 = 0;
        let rc = unsafe { (self.resource_map_fn)(res_id, &mut hva, &mut size) };
        if rc == 0 {
            Ok((hva, size))
        } else {
            Err(rc)
        }
    }

    pub fn resource_unmap(&self, res_id: u32) -> i32 {
        unsafe { (self.resource_unmap_fn)(res_id) }
    }

    pub fn resource_map_info(&self, res_id: u32) -> u32 {
        let mut info = 0u32;
        let rc = unsafe { (self.resource_map_info_fn)(res_id, &mut info) };
        if rc == 0 {
            info
        } else {
            1 // VIRTIO_GPU_MAP_CACHE_CACHED
        }
    }

    pub fn create_fence(&self, fence: &StreamRendererFence) -> i32 {
        unsafe { (self.create_fence_fn)(fence) }
    }

    pub fn flush(&self, res_id: u32) {
        unsafe { (self.flush_fn)(res_id) }
    }

    /// Read back a specific ColorBuffer (`cb_handle`) directly as RGBA8888 pixels.
    pub fn read_color_buffer_rgba(
        &self,
        cb_handle: u32,
        w: u32,
        h: u32,
        out: &mut Vec<u8>,
    ) -> bool {
        let (Some(get_fb), Some(read_cb)) = (self.get_fb_fn, self.read_color_buffer_fmt_fn) else {
            return false;
        };
        let fb = unsafe { get_fb() };
        if fb.is_null() || cb_handle == 0 {
            return false;
        }
        let needed = (w as usize) * (h as usize) * 4;
        if out.len() < needed {
            out.resize(needed, 0);
        }
        unsafe {
            read_cb(
                fb,
                cb_handle,
                0,
                0,
                w as c_int,
                h as c_int,
                1, // GfxstreamFormat::R8G8B8A8_UNORM
                out.as_mut_ptr() as *mut c_void,
                needed as u64,
            );
        }
        true
    }

    pub fn read_display_rgba(
        &self,
        res_id: u32,
        w: u32,
        h: u32,
        out: &mut Vec<u8>,
    ) -> Option<(u32, u32, u32)> {
        let get_fb = self.get_fb_fn?;
        let fb = unsafe { get_fb() };
        if fb.is_null() {
            return None;
        }
        let posted = self
            .get_last_posted_cb_fn
            .map(|f| unsafe { f(fb) })
            .unwrap_or(0);
        let cb_handle = if posted != 0 { posted } else { res_id };
        if self.read_color_buffer_rgba(cb_handle, w, h, out) {
            Some((cb_handle, w, h))
        } else {
            None
        }
    }

    pub fn set_vsync_hz(&self, hz: i32) {
        if let Some(f) = self.set_vsync_hz_fn {
            unsafe { f(hz) };
        }
    }
}
