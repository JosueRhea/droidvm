use std::ffi::{c_char, c_void, CString};
use std::sync::{Arc, OnceLock};

use crate::devices::virtio::input::{VirtioKeyboard, VirtioTouchscreen};

type TouchCb = extern "C" fn(bool, i32, i32);
type KeyCb = extern "C" fn(u16, bool);
type CloseCb = extern "C" fn();
type ResizeCb = extern "C" fn(i32, i32);

extern "C" {
    fn droidvm_window_create(
        win_w: i32,
        win_h: i32,
        title_utf8: *const c_char,
        touch_cb: TouchCb,
        key_cb: KeyCb,
        close_cb: CloseCb,
        resize_cb: ResizeCb,
    ) -> *mut c_void;
    fn droidvm_window_run_loop();
    fn droidvm_window_stop();
    fn droidvm_window_present_bgra(w: i32, h: i32, ydir: i32, pixels: *const u8);
}

struct WindowHooks {
    touch: Option<Arc<VirtioTouchscreen>>,
    keyboard: Option<Arc<VirtioKeyboard>>,
    on_close: Option<Box<dyn Fn() + Send + Sync>>,
    on_resize: Option<Box<dyn Fn(i32, i32) + Send + Sync>>,
}

static HOOKS: OnceLock<std::sync::Mutex<WindowHooks>> = OnceLock::new();

fn hooks() -> &'static std::sync::Mutex<WindowHooks> {
    HOOKS.get_or_init(|| {
        std::sync::Mutex::new(WindowHooks {
            touch: None,
            keyboard: None,
            on_close: None,
            on_resize: None,
        })
    })
}

extern "C" fn on_touch_trampoline(down: bool, x: i32, y: i32) {
    if let Ok(h) = hooks().lock() {
        if let Some(ref ts) = h.touch {
            ts.send_touch(down, x, y);
        }
    }
}

extern "C" fn on_key_trampoline(keycode: u16, pressed: bool) {
    if let Ok(h) = hooks().lock() {
        if let Some(ref kb) = h.keyboard {
            kb.send_key(keycode, pressed);
        }
    }
}

extern "C" fn on_close_trampoline() {
    if let Ok(h) = hooks().lock() {
        if let Some(ref cb) = h.on_close {
            cb();
        }
    }
}

extern "C" fn on_resize_trampoline(w: i32, h_px: i32) {
    if let Ok(h) = hooks().lock() {
        if let Some(ref cb) = h.on_resize {
            cb(w, h_px);
        }
    }
}

/// Wrapper around an opaque macOS `NSView*` handle safe to send to the VM thread
/// for `gfxstream_backend_setup_window`.
#[derive(Clone, Copy)]
#[allow(dead_code)]
pub struct NativeWindowHandle(pub *mut c_void);

unsafe impl Send for NativeWindowHandle {}
unsafe impl Sync for NativeWindowHandle {}

/// Create the native macOS Cocoa window on the main thread and return its `NSView*`.
pub fn create_window(win_w: i32, win_h: i32, title: &str) -> NativeWindowHandle {
    let c_title = CString::new(title).unwrap();
    let ptr = unsafe {
        droidvm_window_create(
            win_w,
            win_h,
            c_title.as_ptr(),
            on_touch_trampoline,
            on_key_trampoline,
            on_close_trampoline,
            on_resize_trampoline,
        )
    };
    NativeWindowHandle(ptr)
}

pub fn attach_input(touch: Arc<VirtioTouchscreen>, keyboard: Arc<VirtioKeyboard>) {
    let mut h = hooks().lock().unwrap();
    h.touch = Some(touch);
    h.keyboard = Some(keyboard);
}

pub fn set_on_close<F: Fn() + Send + Sync + 'static>(f: F) {
    hooks().lock().unwrap().on_close = Some(Box::new(f));
}

#[allow(dead_code)]
pub fn set_on_resize<F: Fn(i32, i32) + Send + Sync + 'static>(f: F) {
    hooks().lock().unwrap().on_resize = Some(Box::new(f));
}

pub fn run_event_loop() {
    unsafe { droidvm_window_run_loop() };
}

pub fn stop_event_loop() {
    unsafe { droidvm_window_stop() };
}

/// Present a freshly rendered BGRA8888 frame from gfxstream into the double-buffered
/// Metal-backed `IOSurface` layer.
pub fn present_bgra(w: i32, h: i32, ydir: i32, pixels: *const u8) {
    unsafe { droidvm_window_present_bgra(w, h, ydir, pixels) };
}
