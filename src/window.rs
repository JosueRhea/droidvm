use std::ffi::{c_char, c_void, CString};
use std::sync::{Arc, OnceLock};

use crate::devices::virtio::input::{Keyboard, Touchscreen};

type TouchCb = extern "C" fn(bool, i32, i32);
type KeyCb = extern "C" fn(u16, bool);
type CloseCb = extern "C" fn();
type ResizeCb = extern "C" fn(i32, i32, f32);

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
    fn droidvm_window_get_size(w: *mut i32, h: *mut i32, scale: *mut f32);
    fn droidvm_max_fps() -> i32;
    fn droidvm_run_on_main_thread(f: extern "C" fn(*mut c_void), ctx: *mut c_void);
}

struct WindowHooks {
    touch: Option<Arc<Touchscreen>>,
    keyboard: Option<Arc<Keyboard>>,
    on_close: Option<Box<dyn Fn() + Send + Sync>>,
    on_resize: Option<Box<dyn Fn(i32, i32, f32) + Send + Sync>>,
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

extern "C" fn on_resize_trampoline(w: i32, h_pt: i32, scale: f32) {
    if let Ok(h) = hooks().lock() {
        if let Some(ref cb) = h.on_resize {
            cb(w, h_pt, scale);
        }
    }
}

/// The display's `NSWindow*`, safe to hand to the VM thread.
#[derive(Clone, Copy)]
pub struct NativeWindowHandle(pub *mut c_void);

unsafe impl Send for NativeWindowHandle {}
unsafe impl Sync for NativeWindowHandle {}

impl NativeWindowHandle {
    /// Content size in points, and the backing scale (2.0 on Retina).
    pub fn size(&self) -> (i32, i32, f32) {
        let (mut w, mut h, mut scale) = (0, 0, 1.0);
        run_on_main_thread(|| unsafe { droidvm_window_get_size(&mut w, &mut h, &mut scale) });
        (w, h, scale)
    }
}

/// Highest refresh rate of the main screen.
pub fn max_fps() -> u32 {
    let mut fps = 0;
    run_on_main_thread(|| fps = unsafe { droidvm_max_fps() });
    if fps > 0 { fps as u32 } else { 60 }
}

/// Runs `f` on AppKit's main thread and waits for it.
pub fn run_on_main_thread<F: FnMut()>(mut f: F) {
    extern "C" fn call<F: FnMut()>(ctx: *mut c_void) {
        unsafe { (*(ctx as *mut F))() }
    }
    unsafe { droidvm_run_on_main_thread(call::<F>, &mut f as *mut F as *mut c_void) };
}

/// Create the native macOS Cocoa window on the main thread and return its `NSWindow*`.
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

pub fn attach_input(touch: Arc<Touchscreen>, keyboard: Arc<Keyboard>) {
    let mut h = hooks().lock().unwrap();
    h.touch = Some(touch);
    h.keyboard = Some(keyboard);
}

pub fn set_on_close<F: Fn() + Send + Sync + 'static>(f: F) {
    hooks().lock().unwrap().on_close = Some(Box::new(f));
}

pub fn set_on_resize<F: Fn(i32, i32, f32) + Send + Sync + 'static>(f: F) {
    hooks().lock().unwrap().on_resize = Some(Box::new(f));
}

pub fn run_event_loop() {
    unsafe { droidvm_window_run_loop() };
}

pub fn stop_event_loop() {
    unsafe { droidvm_window_stop() };
}
