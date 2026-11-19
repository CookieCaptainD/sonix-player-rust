//! `src/system/device/screenshot.c`: the screenshot -- requested on the key
//! thread, copied on the GUI thread (the one that swaps the framebuffer
//! pages), compressed and written on a thread of its own. The GUI half (the
//! post to the GUI thread, the frame copy, the white flash, the popups)
//! comes in through hooks until the GUI is ported.

use crate::core::config;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Mutex;

const SCREENSHOT_DIR: &str = "Screenshots";

/// The frame as copied: borrowed, the same block reused every shot.
pub struct Frame {
    pub pixels: &'static [u16],
    pub width: usize,
    pub height: usize,
}

#[derive(Clone, Copy, Default)]
pub struct Hooks {
    /// gui_post: runs the function on the GUI thread.
    pub gui_post: Option<fn(fn())>,
    /// display_capture_frame, on the GUI thread.
    pub capture: Option<fn() -> Option<Frame>>,
    /// The white flash, after the copy (or it would be in the picture).
    pub flash: Option<fn()>,
    /// gui_notify_popup.
    pub notify: Option<fn(&str)>,
}

static HOOKS: Mutex<Hooks> = Mutex::new(Hooks { gui_post: None, capture: None, flash: None, notify: None });

pub fn set_hooks(h: Hooks) {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner()) = h;
}

fn hooks() -> Hooks {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner())
}

fn notify(what: &str) {
    if let Some(f) = hooks().notify {
        f(what);
    }
}

pub fn enabled() -> bool {
    config::main().get_bool("system", "screenshots", false)
}

pub fn set_enabled(enabled: bool) {
    let mut c = config::main();
    c.set_bool("system", "screenshots", enabled);
    c.save();
}

pub fn folder_name() -> &'static str {
    SCREENSHOT_DIR
}

/// One at a time: held keys must not queue a frame per repeat.
static BUSY: AtomicBool = AtomicBool::new(false);

/// "screenshot-20260822-195631.png", a counter appended when that second is
/// taken (an overwrite would be worse).
pub fn build_path(dir: &str, stamp: &str, exists: impl Fn(&str) -> bool) -> Option<String> {
    (0..100).map(|extra| {
        if extra == 0 {
            format!("{dir}/screenshot-{stamp}.png")
        } else {
            format!("{dir}/screenshot-{stamp}-{extra}.png")
        }
    })
    .find(|p| !exists(p))
}

#[cfg(unix)]
fn stamp() -> String {
    let t = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

#[cfg(not(unix))]
fn stamp() -> String {
    let s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    format!("{s}")
}

fn write(frame: Frame) {
    let Some(root) = super::sd_root() else {
        crate::log_info!("screenshot: no card to write to");
        return notify("screenshot_failed_no_card");
    };
    let dir = format!("{root}/{SCREENSHOT_DIR}");
    if let Err(e) = std::fs::create_dir(&dir) {
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            crate::log_info!("screenshot: cannot create {dir}: {e}");
            return notify("screenshot_failed");
        }
    }
    let Some(path) = build_path(&dir, &stamp(), |p| std::path::Path::new(p).exists()) else {
        return notify("screenshot_failed");
    };
    if !crate::image::png_write::write_rgb565(&path, frame.pixels, frame.width, frame.height) {
        return notify("screenshot_failed");
    }
    // No popup on success: the flash already said it.
    crate::log_info!("screenshot: {path}");
}

/// On the GUI thread: copies the frame and hands it on.
fn capture_on_gui() {
    let h = hooks();
    let Some(frame) = h.capture.and_then(|c| c()).filter(|f| f.width > 0 && f.height > 0) else {
        crate::log_info!("screenshot: this display will not let itself be copied");
        notify("screenshot_unavailable");
        BUSY.store(false, Relaxed);
        return;
    };
    if let Some(f) = h.flash {
        f();
    }
    let spawned = std::thread::Builder::new().name("screenshot".into()).spawn(move || {
        write(frame);
        BUSY.store(false, Relaxed);
    });
    if spawned.is_err() {
        crate::log_info!("screenshot: cannot start the writer thread");
        BUSY.store(false, Relaxed);
    }
}

/// From the key thread: only the request.
pub fn request() {
    if BUSY.swap(true, Relaxed) {
        // Logged: a shot that leaves no trace looks like a key that failed.
        crate::log_info!("screenshot: one is already in progress, skipping this one");
        return;
    }
    match hooks().gui_post {
        Some(post) => post(capture_on_gui),
        None => BUSY.store(false, Relaxed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_count_up() {
        let taken = ["/sd/Screenshots/screenshot-20260822-195631.png".to_string()];
        assert_eq!(
            build_path("/sd/Screenshots", "20260822-195631", |p| taken.contains(&p.to_string())).as_deref(),
            Some("/sd/Screenshots/screenshot-20260822-195631-1.png")
        );
    }
}
