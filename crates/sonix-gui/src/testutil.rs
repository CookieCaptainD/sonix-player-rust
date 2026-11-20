//! LVGL for the tests: initialised once per test binary with a 480x720
//! display that draws into memory, the theme built and the real fonts loaded
//! from the C repo's assets/fonts. LVGL takes no locks, so the tests that use
//! it run one at a time under `with_lvgl`.

use crate::lv::sys::*;
use std::sync::{Mutex, Once};

static LOCK: Mutex<()> = Mutex::new(());
static INIT: Once = Once::new();

pub const W: i32 = 480;
pub const H: i32 = 720;

unsafe extern "C" fn flush(disp: *mut lv_display_t, _area: *const lv_area_t, _px: *mut u8) {
    lv_display_flush_ready(disp);
}

fn c_root() -> std::path::PathBuf {
    match std::env::var_os("SONIX_C_ROOT") {
        Some(d) => d.into(),
        None => std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../sonix-player/sonix-player"),
    }
}

fn init() {
    // The fonts' host fallback is assets/fonts under the working directory.
    std::env::set_current_dir(c_root()).expect("C repo (SONIX_C_ROOT)");
    unsafe {
        lv_init();
        let d = lv_display_create(W, H);
        let size = (W * 40 * 4) as usize;
        let buf = Box::leak(vec![0u8; size].into_boxed_slice());
        lv_display_set_buffers(d, buf.as_mut_ptr().cast(), std::ptr::null_mut(), size as u32, LV_DISPLAY_RENDER_MODE_PARTIAL);
        lv_display_set_flush_cb(d, Some(flush));
    }
    assert!(crate::fonts::init(), "fonts from assets/fonts");
    crate::shell::theme::init();
}

/// `f` with LVGL up, alone.
pub fn with_lvgl<R>(f: impl FnOnce() -> R) -> R {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    INIT.call_once(init);
    let r = f();
    // Let LVGL lay out and draw what the test built.
    crate::lv::tick_inc(50);
    crate::lv::timer_handler();
    r
}
