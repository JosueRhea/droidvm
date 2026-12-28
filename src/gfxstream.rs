#![allow(non_camel_case_types, dead_code)]

use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::cell::Cell;
use std::path::PathBuf;
use std::ptr;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::thread;

use tokio::sync::watch;

use crate::devices::goldfish::pipe::{Error as PipeError, HostEnd, Waker};
use crate::window::{self, NativeWindowHandle};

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
type FnSetupSubWindow = unsafe extern "C" fn(
    *mut c_void, // FrameBuffer*
    *mut c_void, // NSWindow*
    c_int,       // x, y, width, height of the subview, in points
    c_int,
    c_int,
    c_int,
    c_int, // framebuffer width, height, in points
    c_int,
    f32, // device pixel ratio
    f32, // rotation
    bool, // delete existing
    bool, // hide
) -> bool;
type FnGetScreenshot = unsafe extern "C" fn(
    *mut c_void, // FrameBuffer*
    c_uint,      // channels
    *mut c_uint, // width, height of the result
    *mut c_uint,
    *mut u8,
    *mut usize, // room, then the size of the result
    c_int,      // display
    c_int,      // desired width, height
    c_int,
    c_int, // quarter turns
    GfxstreamRect,
) -> c_int;
type PostCallback = unsafe extern "C" fn(*mut c_void, u32, c_int, c_int, c_int, c_int, c_int, *mut u8);
type FnSetPostCallback = unsafe extern "C" fn(*mut c_void, Option<PostCallback>, *mut c_void, u32, bool);
type FnSetVsyncHz = unsafe extern "C" fn(i32);

type FnLastReference = unsafe extern "C" fn(*mut c_void, u32);

// objc/render_channel.cpp
extern "C" {
    fn droidvm_channel_setup(library: *mut c_void) -> bool;
    fn droidvm_process_started(id: u64);
    fn droidvm_process_ended(id: u64);
    fn droidvm_channel_open(
        wake: unsafe extern "C" fn(*mut c_void),
        drop: unsafe extern "C" fn(*mut c_void),
        context: *mut c_void,
    ) -> *mut c_void;
    fn droidvm_channel_close(channel: *mut c_void);
    fn droidvm_channel_state(channel: *mut c_void) -> c_int;
    fn droidvm_channel_want(channel: *mut c_void, events: c_int);
    fn droidvm_channel_send(channel: *mut c_void, from: *const libc::iovec, count: c_int) -> c_int;
    fn droidvm_channel_recv(channel: *mut c_void, to: *const libc::iovec, count: c_int) -> c_int;
}

// ---------------------------------------------------------------------------
// gfxstream "UI thread"
//
// On macOS gfxstream's PostWorker never composites on its own thread: it hands every host
// composition (HWC `DEVICE` layers) to `gfxstream_window_ops::run_on_ui_thread`. The built-in
// default for that hook is an empty function, so an embedder that doesn't register one silently
// loses every host-composited frame and the scanout buffer stays all-zero (black window).
//
// Drawing into the Metal layer of gfxstream's subview doesn't need AppKit's main thread. A dedicated
// serial thread keeps rendering clear of UI stalls and also works in `--headless` mode.
// ---------------------------------------------------------------------------

extern "C" {
    fn droidvm_shader_cache_install(dir: *const c_char);
    fn droidvm_fix_buffer_storage(inside: *const c_void) -> bool;
    fn droidvm_making_buffer(on: bool);
}

type UiUpdateFn = unsafe extern "C" fn(*mut c_void);

/// Mirrors `struct gfxstream_window_ops` (five function pointers).
#[repr(C)]
#[derive(Clone, Copy)]
struct GfxstreamWindowOps {
    is_current_thread_ui_thread: extern "C" fn() -> bool,
    run_on_ui_thread: extern "C" fn(UiUpdateFn, *mut c_void, bool),
    paint_multi_display_window: *const c_void,
    is_folded: *const c_void,
    get_folded_area: *const c_void,
}

type FnGetWindowOps = unsafe extern "C" fn() -> *const GfxstreamWindowOps;
type FnSetWindowOps = unsafe extern "C" fn(*const GfxstreamWindowOps);

struct UiTask {
    func: UiUpdateFn,
    data: *mut c_void,
    done: Option<Sender<()>>,
}
unsafe impl Send for UiTask {}

/// Counts what the guest shows on its screen.
static FRAMES: LazyLock<watch::Sender<u64>> = LazyLock::new(|| watch::Sender::new(0));

/// Notes that the guest put something new on its screen.
pub fn new_frame() {
    FRAMES.send_modify(|n| *n += 1);
}

static UI_QUEUE: OnceLock<Sender<UiTask>> = OnceLock::new();

thread_local! {
    static IS_UI_THREAD: Cell<bool> = const { Cell::new(false) };
}

extern "C" fn is_current_thread_ui_thread() -> bool {
    IS_UI_THREAD.with(|f| f.get())
}

extern "C" fn run_on_ui_thread(func: UiUpdateFn, data: *mut c_void, wait: bool) {
    if is_current_thread_ui_thread() {
        unsafe { func(data) };
        return;
    }
    let (done, ack) = if wait {
        let (tx, rx) = mpsc::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let queue = UI_QUEUE.get().expect("window ops registered before the UI queue");
    if queue.send(UiTask { func, data, done }).is_err() {
        eprintln!("[gfxstream] UI thread is gone; dropping a composition task");
        return;
    }
    if let Some(ack) = ack {
        let _ = ack.recv();
    }
}

fn start_ui_thread() -> Result<(), String> {
    if UI_QUEUE.get().is_some() {
        return Ok(());
    }
    let (tx, rx) = mpsc::channel::<UiTask>();
    thread::Builder::new()
        .name("gfxstream-ui".to_string())
        .spawn(move || {
            IS_UI_THREAD.with(|f| f.set(true));
            for task in rx {
                unsafe { (task.func)(task.data) };
                if let Some(done) = task.done {
                    let _ = done.send(());
                }
            }
        })
        .map_err(|e| format!("Failed to spawn gfxstream-ui thread: {e}"))?;
    let _ = UI_QUEUE.set(tx);
    Ok(())
}

pub struct Gfxstream {
    _handle: *mut c_void,
    init_fn: FnInit,
    get_window_ops_fn: FnGetWindowOps,
    set_window_ops_fn: FnSetWindowOps,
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
    get_fb_fn: FnGetFb,
    setup_sub_window_fn: FnSetupSubWindow,
    screenshot_fn: Option<FnGetScreenshot>,
    set_post_callback_fn: Option<FnSetPostCallback>,
    /// How many want to know of new frames, where only the renderer can tell. None where the guest tells.
    watchers: Mutex<Option<u32>>,
    pub set_vsync_hz_fn: Option<FnSetVsyncHz>,
    /// For guests that use the goldfish pipe.
    last_reference_fn: Option<FnLastReference>,
    has_channels: bool,
}

pub struct Frames {
    gfx: Arc<Gfxstream>,
    count: watch::Receiver<u64>,
}

impl Frames {
    /// Waits for a frame that is newer than the last call of this or of `skip`.
    pub async fn next(&mut self) {
        // The sender is never dropped.
        let _ = self.count.changed().await;
    }

    /// Frames up to now are of no interest.
    pub fn skip(&mut self) {
        self.count.borrow_and_update();
    }
}

impl Drop for Frames {
    fn drop(&mut self) {
        self.gfx.watch(false);
    }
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
                // Required: without these, host composition is silently dropped (black window).
                get_window_ops_fn: load_sym(
                    handle,
                    "_ZN9gfxstream4host31get_gfxstream_window_operationsEv",
                )?,
                set_window_ops_fn: load_sym(
                    handle,
                    "_ZN9gfxstream4host31set_gfxstream_window_operationsERK20gfxstream_window_ops",
                )?,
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
                get_fb_fn: load_sym(handle, "_ZN9gfxstream4host11FrameBuffer5getFBEv")?,
                setup_sub_window_fn: load_sym(
                    handle,
                    "_ZN9gfxstream4host11FrameBuffer14setupSubWindowEPviiiiiiffbb",
                )?,
                watchers: Mutex::new(None),
                set_post_callback_fn: load_sym(
                    handle,
                    "_ZN9gfxstream4host11FrameBuffer15setPostCallbackEPFvPvjiiiiiPhES2_jb",
                )
                .ok(),
                screenshot_fn: load_sym(
                    handle,
                    "_ZN9gfxstream4host11FrameBuffer13getScreenshotEjPjS2_PhPmiiiiNS_4RectE",
                )
                .ok(),
                set_vsync_hz_fn: load_sym(handle, "android_setVsyncHz").ok(),
                last_reference_fn: load_sym(handle, "_ZN9gfxstream4host11FrameBuffer20onLastColorBufferRefEj").ok(),
                has_channels: droidvm_channel_setup(handle),
            })
        }
    }

    /// Starts a thread of the renderer for one of the guest's, which sends its OpenGL calls to it.
    pub fn open_channel(&self, waker: Waker) -> Option<Channel> {
        unsafe extern "C" fn wake(waker: *mut c_void) {
            (*(waker as *const Waker)).wake();
        }
        unsafe extern "C" fn drop(waker: *mut c_void) {
            std::mem::drop(Box::from_raw(waker as *mut Waker));
        }
        // SAFETY: the renderer is running. The channel owns the waker from here on.
        let raw = unsafe { droidvm_channel_open(wake, drop, Box::into_raw(Box::new(waker)).cast()) };
        (!raw.is_null()).then(|| Channel(raw))
    }

    /// A process of the guest starts to use the renderer. It will name itself `id` to it.
    pub fn process_started(&self, id: u64) {
        // SAFETY: the renderer is running.
        unsafe { droidvm_process_started(id) };
    }

    /// Frees everything the guest's process left behind.
    pub fn process_ended(&self, id: u64) {
        // SAFETY: the renderer is running.
        unsafe { droidvm_process_ended(id) };
    }

    /// No process of the guest has this buffer open any more.
    pub fn free_color_buffer(&self, handle: u32) {
        if let Some(last_reference) = self.last_reference_fn {
            // SAFETY: the renderer is running.
            unsafe { last_reference((self.get_fb_fn)(), handle) };
        }
    }

    /// Shows what the guest draws in `win`, also after it changes size.
    pub fn open_display(self: &Arc<Self>, win: NativeWindowHandle, width: u32, height: u32, fps: u32) -> Result<(), String> {
        let attach = move |gfx: &Self, w, h, scale| {
            let NativeWindowHandle(ns_window) = { win };
            gfx.attach_window(ns_window, w, h, scale)
        };
        let (w, h, scale) = win.size();
        let mut attached = false;
        window::run_on_main_thread(|| attached = attach(self, w, h, scale));
        if !attached {
            return Err("gfxstream could not attach to the display window".into());
        }
        let weak = Arc::downgrade(self);
        window::set_on_resize(move |w, h, scale| {
            if let Some(gfx) = weak.upgrade() {
                attach(&gfx, w, h, scale);
            }
        });
        eprintln!("[droidvm] Display attached: {width}x{height} px -> {w}x{h} pt @{scale}x, {fps} Hz (Metal, zero-copy)");
        Ok(())
    }

    pub fn init(
        &self,
        guest: GuestGraphics,
        width: u32,
        height: u32,
        user_data: *mut c_void,
        fence_cb: FenceCallback,
    ) -> Result<(), String> {
        // Must happen before stream_renderer_init, which compiles the first shaders.
        if let Ok(dir) = crate::storage::cache_dir("shaders") {
            if let Ok(dir) = CString::new(dir.into_os_string().into_encoded_bytes()) {
                unsafe { droidvm_shader_cache_install(dir.as_ptr()) };
            }
        }

        // Must happen before stream_renderer_init, which loads ANGLE.
        if !unsafe { droidvm_fix_buffer_storage(self.init_fn as *const c_void) } {
            eprintln!("[gpu] this SDK's renderer is unfamiliar; screenshots may miss parts of the screen");
        }

        if guest == GuestGraphics::GoldfishPipe && !self.has_channels {
            return Err("this version of the SDK's emulator cannot draw for older Android versions".into());
        }

        // Must happen before stream_renderer_init, which creates the PostWorker.
        start_ui_thread()?;
        unsafe {
            let mut ops = *(self.get_window_ops_fn)();
            ops.is_current_thread_ui_thread = is_current_thread_ui_thread;
            ops.run_on_ui_thread = run_on_ui_thread;
            (self.set_window_ops_fn)(&ops);
        }

        // Pure ANGLE-on-Metal with GL HostComposition (matching macOS advancedFeatures.ini):
        // CompositorGl composites all Android layers directly on Apple M5 Metal into the display ColorBuffer!
        let feats = CString::new(match guest {
            GuestGraphics::VirtioGpu => {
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
                 MinimalLogging:enabled"
            }
            // Nothing that needs a device this machine lacks: the guest believes what the renderer offers.
            GuestGraphics::GoldfishPipe => {
                "Vulkan:disabled,\
                 HostComposition:enabled,\
                 GlAsyncSwap:disabled,\
                 GlDma:disabled,\
                 GlDirectMem:disabled,\
                 GrallocSync:disabled,\
                 RefCountPipe:enabled,\
                 GlPipeChecksum:disabled,\
                 MinimalLogging:enabled"
            }
        })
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
        if guest == GuestGraphics::GoldfishPipe {
            *self.watchers.lock().unwrap() = Some(0);
        }
        Ok(())
    }

    /// Tells when the picture changes, until it is dropped.
    pub fn frames(self: &Arc<Self>) -> Frames {
        self.watch(true);
        Frames { gfx: self.clone(), count: FRAMES.subscribe() }
    }

    /// The renderer hands over every frame it is asked to report, which costs a copy, so it only does while needed.
    fn watch(&self, more: bool) {
        unsafe extern "C" fn posted(_: *mut c_void, _: u32, _: c_int, _: c_int, _: c_int, _: c_int, _: c_int, _: *mut u8) {
            new_frame();
        }
        let mut watchers = self.watchers.lock().unwrap();
        let (Some(count), Some(set)) = (watchers.as_mut(), self.set_post_callback_fn) else { return };
        *count = if more { *count + 1 } else { *count - 1 };
        if *count == u32::from(more) {
            // SAFETY: the renderer is running.
            unsafe { set((self.get_fb_fn)(), more.then_some(posted as PostCallback), ptr::null_mut(), 0, false) };
        }
    }

    /// What the screen shows now, after `turn` quarter turns to the size `width` x `height`, as rows of `channels` bytes
    /// per pixel.
    pub fn screenshot(&self, channels: u32, width: u32, height: u32, turn: u32) -> Option<Vec<u8>> {
        let take = self.screenshot_fn?;
        let mut pixels = vec![0u8; channels as usize * width as usize * height as usize];
        let (mut w, mut h, mut size) = (0, 0, pixels.len());
        let everything = GfxstreamRect { pos_x: 0, pos_y: 0, width: 0, height: 0 };
        // It turns the other way, and wants the size before the turn.
        let (across, down) = if turn % 2 == 0 { (width, height) } else { (height, width) };
        // SAFETY: the renderer is running, and `size` is the room there is.
        let rc = unsafe {
            let fb = (self.get_fb_fn)();
            take(fb, channels, &mut w, &mut h, pixels.as_mut_ptr(), &mut size, 0, across as c_int, down as c_int, ((4 - turn) % 4) as c_int, everything)
        };
        (rc == 0 && (w, h) == (width, height) && size == pixels.len()).then_some(pixels)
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
        unsafe {
            droidvm_making_buffer(true);
            let rc = (self.resource_create_fn)(&mut args, ptr::null_mut(), 0);
            droidvm_making_buffer(false);
            rc
        }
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

    /// Shows the display in `window` (an `NSWindow*`), scaled to `w`x`h` points. gfxstream adds a
    /// Metal subview and draws each posted frame straight into it. Call again when the size or
    /// `scale` changes. Must run on the main thread.
    pub fn attach_window(&self, window: *mut c_void, w: i32, h: i32, scale: f32) -> bool {
        unsafe {
            let fb = (self.get_fb_fn)();
            !fb.is_null()
                && (self.setup_sub_window_fn)(fb, window, 0, 0, w, h, w, h, scale, 0.0, false, false)
        }
    }

    pub fn set_vsync_hz(&self, hz: i32) {
        if let Some(f) = self.set_vsync_hz_fn {
            unsafe { f(hz) };
        }
    }
}

/// How the guest reaches the renderer.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum GuestGraphics {
    VirtioGpu,
    GoldfishPipe,
}

/// The guest's end of a render thread.
pub struct Channel(*mut c_void);

// SAFETY: the renderer allows calls from any thread as long as reads and writes do not overlap, which `&mut` ensures.
unsafe impl Send for Channel {}

fn channel_result(n: c_int) -> Result<usize, PipeError> {
    match n {
        0.. => Ok(n as usize),
        -2 => Err(PipeError::Again),
        _ => Err(PipeError::Io),
    }
}

impl HostEnd for Channel {
    fn send(&mut self, data: &[&[u8]]) -> Result<usize, PipeError> {
        let list: Vec<_> = data.iter().map(|d| libc::iovec { iov_base: d.as_ptr() as *mut c_void, iov_len: d.len() }).collect();
        // SAFETY: open until dropped. Only reads from the buffers and keeps none.
        channel_result(unsafe { droidvm_channel_send(self.0, list.as_ptr(), list.len() as c_int) })
    }

    fn recv(&mut self, space: &mut [&mut [u8]]) -> Result<usize, PipeError> {
        let list: Vec<_> = space.iter_mut().map(|d| libc::iovec { iov_base: d.as_mut_ptr().cast(), iov_len: d.len() }).collect();
        // SAFETY: as above, except that it writes.
        channel_result(unsafe { droidvm_channel_recv(self.0, list.as_ptr(), list.len() as c_int) })
    }

    // The renderer's flags have the same values as the pipe's.
    fn poll(&self) -> u32 {
        // SAFETY: open until dropped.
        unsafe { droidvm_channel_state(self.0) as u32 }
    }

    fn want(&self, events: u32) {
        // SAFETY: open until dropped.
        unsafe { droidvm_channel_want(self.0, events as c_int) }
    }

    fn quick(&self) -> bool {
        true
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        // SAFETY: nothing uses it after this.
        unsafe { droidvm_channel_close(self.0) }
    }
}
