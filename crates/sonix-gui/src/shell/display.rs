//! The display and the touch panel, as main.c sets them up: the panel size,
//! the double-buffered framebuffer with page flipping, the 180-degree
//! rotation, the touch node, the pointer tuning, the wake kick and the screen
//! copy for screenshots. A memory display stands in on a host without a
//! framebuffer.

use crate::lv::{self, sys::*};
use sonix_system::device::linuxio::{self, fb_fix_screeninfo, fb_var_screeninfo};
use sonix_system::device::{screenshot::Frame, sysinfo};
use sonix_system::{log_err, log_info};
use std::ffi::CString;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering::Relaxed};
use std::sync::Mutex;

/// The panel of the player this binary was first written for, and what an
/// unrecognised device name falls back to.
pub const SCREEN_WIDTH: i32 = 480;
pub const SCREEN_HEIGHT: i32 = 720;

/// The floor under which the arithmetic in the pages stops meaning anything;
/// comfortably under either real panel.
const PANEL_MIN_WIDTH: i32 = 320;
const PANEL_MIN_HEIGHT: i32 = 480;

// Kinetic scroll: with the factory values the glide is barely noticeable on
// this screen. 7 % decay per frame travels about 1.4 times as far as 10; a
// 4 px start limit latches on at once where 10 starts late on 480x720.
const SCROLL_THROW_DECAY_PCT: u8 = 7;
const SCROLL_START_LIMIT_PX: u8 = 4;

/// A drag is not a tap: CLICKED further than this from the press point is
/// dropped (RELEASED still arrives, for the handlers that drive a drag).
const TAP_SLOP_PX: i32 = 12;

/// How long the touch controller may take to appear among the event nodes.
const TOUCH_PROBE_WAIT_MS: u32 = 2000;

/// The panel size for GuiConfig, in this order: SONIX_PANEL ("480x800"); the
/// model named in system-info.json; the model whose panel matches the
/// framebuffer (0 where there is none); 480x720. A framebuffer size that
/// matches no model is never used: an unexpected size breaks the pages'
/// arithmetic.
pub fn panel_size(fb_w: i32, fb_h: i32) -> (i32, i32) {
    let mut model = sysinfo::model();
    if model.is_none() && fb_w > 0 && fb_h > 0 {
        model = sysinfo::model_by_panel(fb_w, fb_h);
        if let Some(m) = model {
            log_info!("panel: system-info.json names no known model; the framebuffer is {fb_w}x{fb_h}, the {}'s panel", m.name);
        }
    }
    let (mut w, mut h) = model.map_or((SCREEN_WIDTH, SCREEN_HEIGHT), |m| (m.panel_width, m.panel_height));
    if let Some((ew, eh)) = std::env::var("SONIX_PANEL").ok().as_deref().and_then(parse_panel) {
        (w, h) = (ew, eh);
    }
    // Whatever it came from, it has to be a panel the interface can be laid
    // out on: shorter than a title row and a bar, the layout does not crowd,
    // it breaks.
    if w < PANEL_MIN_WIDTH || h < PANEL_MIN_HEIGHT {
        log_info!("panel: {w}x{h} is too small to lay out, using {SCREEN_WIDTH}x{SCREEN_HEIGHT}");
        (w, h) = (SCREEN_WIDTH, SCREEN_HEIGHT);
    }
    (w, h)
}

fn parse_panel(s: &str) -> Option<(i32, i32)> {
    let (a, b) = s.split_once('x')?;
    let (w, h) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

// ---------------------------------------------------------------------------
// The pointer: kinetic scroll and the tap guard
// ---------------------------------------------------------------------------

static PRESS_AT: lv::Ui<(i32, i32)> = lv::Ui::new((0, 0));

unsafe extern "C" fn tap_guard_cb(e: *mut lv_event_t) {
    let indev = lv_indev_active();
    if indev.is_null() || lv_indev_get_type(indev) != LV_INDEV_TYPE_POINTER {
        return;
    }
    // One point for all pointers: there is only ever one pressed.
    let mut p = lv_point_t::default();
    lv_indev_get_point(indev, &mut p);
    let code = lv_event_get_code(e);
    if code == LV_EVENT_PRESSED {
        PRESS_AT.set((p.x, p.y));
        return;
    }
    if code != LV_EVENT_SHORT_CLICKED && code != LV_EVENT_CLICKED {
        return;
    }
    let (x, y) = PRESS_AT.get();
    let (dx, dy) = (p.x - x, p.y - y);
    if dx * dx + dy * dy > TAP_SLOP_PX * TAP_SLOP_PX {
        lv_indev_stop_processing(indev);
    }
}

/// Kinetic scrolling and the tap guard, for the touch panel (and any other
/// pointer), so they all feel the same.
pub fn tune_pointer(indev: *mut lv_indev_t) {
    if indev.is_null() {
        return;
    }
    unsafe {
        lv_indev_set_scroll_throw(indev, SCROLL_THROW_DECAY_PCT as _);
        lv_indev_set_scroll_limit(indev, SCROLL_START_LIMIT_PX as _);
        lv_indev_add_event_cb(indev, Some(tap_guard_cb), LV_EVENT_ALL, ptr::null_mut());
    }
}

// ---------------------------------------------------------------------------
// The framebuffer
//
// LVGL's stock fbdev driver memcpy()s every dirty area into the one visible
// buffer, so the panel scans out half-updated frames and the interface tears.
// Here LVGL draws straight into the off-screen half of a double-height
// framebuffer (direct mode keeps the two pages coherent) and the last flush
// pans with FBIOPAN_DISPLAY, latched on vsync. A framebuffer that cannot give
// two pages falls back to LVGL's plain driver.
//
// Rotation by 180 degrees: the panel cannot scan out upside down, so while it
// is on LVGL draws into ONE full-screen RAM page and the frame is copied into
// the framebuffer turned round. One page, not two: with two, direct mode
// re-draws the previous frame's areas into the other buffer without flushing
// them, and the framebuffer page behind the copy would never get them. The
// bookkeeping of what each framebuffer page still owes is kept here.
// ---------------------------------------------------------------------------

/// x1 > x2 is empty.
#[derive(Clone, Copy)]
struct Area {
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
}

impl Area {
    const EMPTY: Area = Area { x1: 1, y1: 1, x2: 0, y2: 0 };
    fn is_empty(&self) -> bool {
        self.x1 > self.x2 || self.y1 > self.y2
    }
    fn merge(&mut self, add: &Area) {
        if add.is_empty() {
            return;
        }
        if self.is_empty() {
            *self = *add;
            return;
        }
        self.x1 = self.x1.min(add.x1);
        self.y1 = self.y1.min(add.y1);
        self.x2 = self.x2.max(add.x2);
        self.y2 = self.y2.max(add.y2);
    }
}

struct Fb {
    fd: i32,
    mem: *mut u8,
    page_size: usize,
    var: fb_var_screeninfo,
    /// The RAM page LVGL draws into while rotated.
    rot_page: Option<Box<[u8]>>,
    /// What this frame touched, and what each framebuffer page still owes.
    frame_dirty: Area,
    page_pending: [Area; 2],
    pan_warned: bool,
}

// The pointers are the mapping of /dev/fb0, valid for the process's life;
// everything here runs on the UI thread except the lock itself.
unsafe impl Send for Fb {}

static FB: Mutex<Option<Fb>> = Mutex::new(None);
/// The display in use (page-flipping or not); null before one is made.
static DISPLAY: AtomicPtr<lv_display_t> = AtomicPtr::new(ptr::null_mut());
/// The page-flipping display; null on the plain fbdev fallback and the host.
static FB_DISPLAY: AtomicPtr<lv_display_t> = AtomicPtr::new(ptr::null_mut());
static TOUCH: AtomicPtr<lv_indev_t> = AtomicPtr::new(ptr::null_mut());
static TOUCH_NODE: Mutex<String> = Mutex::new(String::new());
static ROTATED: AtomicBool = AtomicBool::new(false);

fn fb() -> std::sync::MutexGuard<'static, Option<Fb>> {
    FB.lock().unwrap_or_else(|e| e.into_inner())
}

/// The display made by one of the `init_*` functions.
pub fn display() -> *mut lv_display_t {
    DISPLAY.load(Relaxed)
}

/// Copies one dirty rectangle into `dst` (a whole page) turned by 180
/// degrees: (x, y) lands at (W-1-x, H-1-y).
fn blit_rotated_180(dst: *mut u16, src: *const u16, area: &Area, width: i32, height: i32) {
    let x1 = area.x1.max(0);
    let y1 = area.y1.max(0);
    let x2 = area.x2.min(width - 1);
    let y2 = area.y2.min(height - 1);
    for y in y1..=y2 {
        unsafe {
            let src_row = src.add(y as usize * width as usize);
            let dst_row = dst.add((height - 1 - y) as usize * width as usize);
            for x in x1..=x2 {
                *dst_row.add((width - 1 - x) as usize) = *src_row.add(x as usize);
            }
        }
    }
}

unsafe extern "C" fn fb_pan_flush_cb(disp: *mut lv_display_t, area: *const lv_area_t, px: *mut u8) {
    let last = lv_display_flush_is_last(disp);
    {
        let mut g = fb();
        let Some(f) = g.as_mut() else {
            drop(g);
            lv_display_flush_ready(disp);
            return;
        };
        let a = &*area;
        let a = Area { x1: a.x1, y1: a.y1, x2: a.x2, y2: a.y2 };
        let second_page;
        if ROTATED.load(Relaxed) {
            // Collect the frame's damage; the copy happens once, on the last
            // area, into the page that is NOT on screen.
            f.frame_dirty.merge(&a);
            if !last {
                drop(g);
                lv_display_flush_ready(disp);
                return;
            }
            second_page = f.var.yoffset == 0;
            let target = second_page as usize;
            let mut redraw = f.page_pending[target];
            redraw.merge(&f.frame_dirty);
            if !redraw.is_empty() {
                let dst = f.mem.add(if second_page { f.page_size } else { 0 }).cast::<u16>();
                blit_rotated_180(dst, px as *const u16, &redraw, f.var.xres as i32, f.var.yres as i32);
            }
            f.page_pending[target] = Area::EMPTY;
            let dirty = f.frame_dirty;
            f.page_pending[1 - target].merge(&dirty); // the other page still owes it
            f.frame_dirty = Area::EMPTY;
        } else {
            second_page = px >= f.mem.add(f.page_size);
        }
        if last {
            f.var.yoffset = if second_page { f.var.yres } else { 0 };
            if linuxio::ioctl_ptr(f.fd, linuxio::FBIOPAN_DISPLAY, &mut f.var) < 0 && !f.pan_warned {
                // One warning, not one per frame.
                log_err!("fb: FBIOPAN_DISPLAY: {}", std::io::Error::last_os_error());
                f.pan_warned = true;
            }
        }
    }
    lv_display_flush_ready(disp);
}

fn try_panned_display() -> Option<*mut lv_display_t> {
    let fd = unsafe { libc::open(c"/dev/fb0".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if fd < 0 {
        log_err!("fb: /dev/fb0: {}", std::io::Error::last_os_error());
        return None;
    }
    let give_up = |why: &str| {
        if !why.is_empty() {
            log_info!("{why}");
        }
        unsafe { libc::close(fd) };
        None
    };
    let mut var = fb_var_screeninfo::default();
    let mut fix = fb_fix_screeninfo::default();
    if linuxio::ioctl_ptr(fd, linuxio::FBIOGET_VSCREENINFO, &mut var) < 0 || linuxio::ioctl_ptr(fd, linuxio::FBIOGET_FSCREENINFO, &mut fix) < 0 {
        return give_up("fb: cannot read the screen info");
    }
    // Said out loud before anything is decided from it: the panel is what the
    // whole interface is laid out against, and the first thing anyone needs
    // when the interface does not appear.
    log_info!(
        "fb: {}x{} (virtual {}x{}), {} bpp, stride {}, {} bytes of memory",
        var.xres,
        var.yres,
        var.xres_virtual,
        var.yres_virtual,
        var.bits_per_pixel,
        fix.line_length,
        fix.smem_len
    );
    // LVGL renders with a stride of xres * bytespp; a padded line would shear
    // the picture.
    let bytespp = var.bits_per_pixel / 8;
    if bytespp != 2 || fix.line_length != var.xres * bytespp {
        return give_up("fb: not 16 bits with a tight stride, so no page flipping");
    }
    // Two pages.
    var.yres_virtual = var.yres * 2;
    var.xres_virtual = var.xres;
    var.yoffset = 0;
    if linuxio::ioctl_ptr(fd, linuxio::FBIOPUT_VSCREENINFO, &mut var) < 0 {
        return give_up("");
    }
    linuxio::ioctl_ptr(fd, linuxio::FBIOGET_FSCREENINFO, &mut fix); // smem_len may have changed
    let page_size = fix.line_length as usize * var.yres as usize;
    if (fix.smem_len as usize) < page_size * 2 {
        return give_up(&format!("fb: {} bytes of memory is under the {} two pages need, so no page flipping", fix.smem_len, page_size * 2));
    }
    let mem = unsafe { libc::mmap(ptr::null_mut(), page_size * 2, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0) };
    if mem == libc::MAP_FAILED {
        return give_up("");
    }
    let mem = mem.cast::<u8>();
    let disp = unsafe { lv_display_create(var.xres as i32, var.yres as i32) };
    if disp.is_null() {
        unsafe { libc::munmap(mem.cast(), page_size * 2) };
        return give_up("");
    }
    let (xres, yres) = (var.xres, var.yres);
    *fb() = Some(Fb { fd, mem, page_size, var, rot_page: None, frame_dirty: Area::EMPTY, page_pending: [Area::EMPTY; 2], pan_warned: false });
    unsafe {
        lv_display_set_color_format(disp, LV_COLOR_FORMAT_RGB565);
        lv_display_set_buffers(disp, mem.cast(), mem.add(page_size).cast(), page_size as u32, LV_DISPLAY_RENDER_MODE_DIRECT);
        lv_display_set_flush_cb(disp, Some(fb_pan_flush_cb));
    }
    FB_DISPLAY.store(disp, Relaxed);
    log_info!("fb: double-buffered, page flip on FBIOPAN_DISPLAY ({xres}x{yres})");
    Some(disp)
}

fn input_bit(bits: &[libc::c_ulong], bit: usize) -> bool {
    let w = 8 * std::mem::size_of::<libc::c_ulong>();
    bits.get(bit / w).is_some_and(|v| (v >> (bit % w)) & 1 != 0)
}

/// EVIOCGPROP(len): the same encoding as EVIOCGNAME, number 0x09.
fn eviocgprop(len: u32) -> u32 {
    (linuxio::eviocgname(len) & !0xff) | 0x09
}

const EV_ABS: usize = 3;
const INPUT_PROP_DIRECT: usize = 1;

/// The touch panel among /dev/input/event*. Its number is the order the
/// drivers probed in, and a controller that comes up late lands on a later
/// one while event1 goes to a key device -- opened as the pointer, that
/// leaves a screen that looks frozen. So it is recognised by what it reports:
/// absolute axes, preferably the "direct" property a touchscreen sets. The
/// cable remote, which also lives here, is never it. Waits for one to appear.
fn find_touch_node() -> Option<String> {
    let mut waited = 0;
    while waited <= TOUCH_PROBE_WAIT_MS {
        let mut fallback = None;
        for n in 0..16 {
            let node = format!("/dev/input/event{n}");
            let Ok(c) = CString::new(node.as_str()) else { continue };
            let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) };
            if fd < 0 {
                continue;
            }
            let mut types = [0 as libc::c_ulong; 1];
            let mut props = [0 as libc::c_ulong; 1];
            let size = std::mem::size_of_val(&types) as u32;
            let abs = linuxio::ioctl_ptr(fd, linuxio::eviocgbit(0, size), types.as_mut_ptr()) >= 0 && input_bit(&types, EV_ABS);
            let direct = linuxio::ioctl_ptr(fd, eviocgprop(size), props.as_mut_ptr()) >= 0 && input_bit(&props, INPUT_PROP_DIRECT);
            let name = linuxio::input_name(fd);
            unsafe { libc::close(fd) };
            if !abs || name.starts_with("earpods_") {
                continue;
            }
            if direct {
                log_info!("input: {node} is the touch panel ({name})");
                return Some(node);
            }
            fallback.get_or_insert(node);
        }
        if let Some(node) = fallback {
            log_info!("input: {node} is the touch panel (absolute axes, no direct property)");
            return Some(node);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        waited += 100;
    }
    log_err!("input: no touch panel among the event devices");
    None
}

/// The touch panel's read period while it is in use (LVGL's default, one
/// frame), and once nothing has touched it for [`TOUCH_IDLE_AFTER_MS`]: a
/// finger then waits at most two frames to be seen, and the CPU is woken
/// ~30 times a second instead of ~60 while the screen just shows something.
const TOUCH_ACTIVE_READ_MS: u32 = 16;
const TOUCH_IDLE_READ_MS: u32 = 33;
const TOUCH_IDLE_AFTER_MS: u32 = 1000;
static TOUCH_READ_MS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(TOUCH_ACTIVE_READ_MS);

/// The read period for `inactive_ms` since the last input.
fn touch_read_period(inactive_ms: u32) -> u32 {
    if inactive_ms >= TOUCH_IDLE_AFTER_MS {
        TOUCH_IDLE_READ_MS
    } else {
        TOUCH_ACTIVE_READ_MS
    }
}

/// From the main loop after each pass: the pointer's read timer follows
/// whether the panel is being used. A press seen at the slow pace makes the
/// display active, and the next pass is back at full speed.
pub fn pace_touch() {
    let d = display();
    if d.is_null() {
        return;
    }
    let want = touch_read_period(unsafe { lv_display_get_inactive_time(d) });
    if TOUCH_READ_MS.swap(want, Relaxed) == want {
        return;
    }
    let mut i = ptr::null_mut();
    loop {
        i = unsafe { lv_indev_get_next(i) };
        if i.is_null() {
            break;
        }
        unsafe {
            if lv_indev_get_type(i) == LV_INDEV_TYPE_POINTER {
                let t = lv_indev_get_read_timer(i);
                if !t.is_null() {
                    lv_timer_set_period(t, want);
                }
            }
        }
    }
}

fn evdev(node: &str) -> *mut lv_indev_t {
    let Ok(c) = CString::new(node) else { return ptr::null_mut() };
    let t = unsafe { lv_evdev_create(LV_INDEV_TYPE_POINTER, c.as_ptr()) };
    if !t.is_null() {
        *TOUCH_NODE.lock().unwrap_or_else(|e| e.into_inner()) = node.to_owned();
    }
    t
}

/// The device's display: page flipping when the framebuffer allows it, LVGL's
/// plain driver when not; and the touch panel. None without a framebuffer.
pub fn init_target() -> Option<*mut lv_display_t> {
    let disp = match try_panned_display() {
        Some(d) => d,
        None => {
            log_err!("fb: page flipping unavailable, falling back to the plain fbdev driver");
            let d = unsafe { lv_linux_fbdev_create() };
            if d.is_null() {
                log_err!("Error: Failed to create Linux framebuffer display");
                return None;
            }
            unsafe { lv_linux_fbdev_set_file(d, c"/dev/fb0".as_ptr()) };
            d
        }
    };
    DISPLAY.store(disp, Relaxed);

    // The panel as the kernel describes it; event1 and then event0, as
    // before, only when nothing answers to that description.
    let mut touch = find_touch_node().map_or(ptr::null_mut(), |n| evdev(&n));
    if touch.is_null() {
        touch = evdev("/dev/input/event1");
    }
    if touch.is_null() {
        log_err!("Warning: Failed to open /dev/input/event1. Trying event0...");
        touch = evdev("/dev/input/event0");
    }
    if touch.is_null() {
        log_err!("Warning: No touch input device found.");
    } else {
        unsafe { lv_indev_set_display(touch, disp) };
        tune_pointer(touch);
        TOUCH.store(touch, Relaxed);
        log_info!("Touch screen input driver successfully registered.");
    }
    Some(disp)
}

// ---------------------------------------------------------------------------
// The memory display: a host without a framebuffer (tests, CI, a headless
// run). LVGL draws in bands; the bands are kept in one RGB565 frame so the
// screenshot path works the same.
// ---------------------------------------------------------------------------

struct Mem {
    frame: Vec<u16>,
    w: usize,
    h: usize,
}

static MEM: Mutex<Option<Mem>> = Mutex::new(None);

unsafe extern "C" fn mem_flush_cb(disp: *mut lv_display_t, area: *const lv_area_t, px: *mut u8) {
    {
        let mut g = MEM.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(m) = g.as_mut() {
            let a = &*area;
            let aw = (a.x2 - a.x1 + 1).max(0) as usize;
            let src = px as *const u16;
            for (row, y) in (a.y1..=a.y2).enumerate() {
                if y < 0 || y as usize >= m.h {
                    continue;
                }
                for (col, x) in (a.x1..=a.x2).enumerate() {
                    if x >= 0 && (x as usize) < m.w {
                        m.frame[y as usize * m.w + x as usize] = *src.add(row * aw + col);
                    }
                }
            }
        }
    }
    lv_display_flush_ready(disp);
}

/// A display that draws into memory, `w` x `h`.
pub fn init_memory(w: i32, h: i32) -> Option<*mut lv_display_t> {
    let disp = unsafe { lv_display_create(w, h) };
    if disp.is_null() {
        return None;
    }
    // A tenth of the screen at a time, like a small partial buffer on the
    // device would be; leaked, as the display lives as long as the process.
    let size = (w * (h / 10).max(1) * 2) as usize;
    let buf = Box::leak(vec![0u8; size].into_boxed_slice());
    *MEM.lock().unwrap_or_else(|e| e.into_inner()) = Some(Mem { frame: vec![0; (w * h) as usize], w: w as usize, h: h as usize });
    unsafe {
        lv_display_set_color_format(disp, LV_COLOR_FORMAT_RGB565);
        lv_display_set_buffers(disp, buf.as_mut_ptr().cast(), ptr::null_mut(), size as u32, LV_DISPLAY_RENDER_MODE_PARTIAL);
        lv_display_set_flush_cb(disp, Some(mem_flush_cb));
    }
    DISPLAY.store(disp, Relaxed);
    log_info!("display: {w}x{h} in memory (no framebuffer)");
    Some(disp)
}

// ---------------------------------------------------------------------------
// What the rest of the player asks of the display
// ---------------------------------------------------------------------------

/// A copy of what the panel shows, RGB565. One block for the life of the
/// process instead of one per shot: nearly 700 KB contiguous is what malloc
/// refuses on this device while Qobuz downloads and a decoder is open. The
/// caller must not keep it past the next capture.
pub fn capture_frame() -> Option<Frame> {
    // The block's address and length in u16s.
    static COPY: Mutex<(usize, usize)> = Mutex::new((0, 0));
    let mut c = COPY.lock().unwrap_or_else(|e| e.into_inner());
    let mut fill = |src: &[u16]| -> &'static [u16] {
        if c.0 == 0 || c.1 != src.len() {
            // Sized once: the panel does not change size while the player
            // runs.
            c.0 = Box::leak(vec![0u16; src.len()].into_boxed_slice()).as_mut_ptr() as usize;
            c.1 = src.len();
        }
        let dst = unsafe { std::slice::from_raw_parts_mut(c.0 as *mut u16, c.1) };
        dst.copy_from_slice(src);
        dst
    };
    if let Some(f) = fb().as_ref() {
        // yoffset says which page is on screen; while rotated the framebuffer
        // already holds the turned image, which is what is visible.
        let page = unsafe { f.mem.add(if f.var.yoffset != 0 { f.page_size } else { 0 }) } as *const u16;
        let src = unsafe { std::slice::from_raw_parts(page, f.page_size / 2) };
        return Some(Frame { pixels: fill(src), width: f.var.xres as usize, height: f.var.yres as usize });
    }
    if let Some(m) = MEM.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        return Some(Frame { pixels: fill(&m.frame), width: m.w, height: m.h });
    }
    None // plain fbdev fallback: no second page to read
}

/// Before the wake repaint. The sysfs blank tears down the scan-out, and some
/// drivers reset the mode too -- losing the double-height virtual size, after
/// which every pan to the second page fails and the panel stays black. So the
/// mode is put back (ACTIVATE_NOW | FORCE re-arms even when nothing changed)
/// and the current page re-panned. The plain fbdev driver gets its own
/// force_refresh instead -- never on the page-flipping display, whose driver
/// data it would read as fbdev's.
pub fn wake_begin() {
    let mut g = fb();
    if let Some(f) = g.as_mut() {
        f.var.activate = linuxio::FB_ACTIVATE_NOW | linuxio::FB_ACTIVATE_FORCE;
        if linuxio::ioctl_ptr(f.fd, linuxio::FBIOPUT_VSCREENINFO, &mut f.var) < 0 {
            log_err!("fb: FBIOPUT_VSCREENINFO (wake): {}", std::io::Error::last_os_error());
        }
        if linuxio::ioctl_ptr(f.fd, linuxio::FBIOPAN_DISPLAY, &mut f.var) < 0 {
            log_err!("fb: FBIOPAN_DISPLAY (wake): {}", std::io::Error::last_os_error());
        }
        return;
    }
    drop(g);
    let d = display();
    if !d.is_null() && MEM.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
        unsafe { lv_linux_fbdev_set_force_refresh(d, true) };
    }
}

pub fn wake_end() {
    if fb().is_some() {
        return; // the wake repaint's own flush pans to the fresh page
    }
    let d = display();
    if !d.is_null() && MEM.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
        unsafe { lv_linux_fbdev_set_force_refresh(d, false) };
    }
}

/// The node the touch panel was opened from: the emulator must open exactly
/// that one instead of guessing.
pub fn touch_device() -> Option<String> {
    Some(TOUCH_NODE.lock().unwrap_or_else(|e| e.into_inner()).clone()).filter(|s| !s.is_empty())
}

/// Hands the touch panel over and takes it back. While disabled the indev
/// is not read and events pile up in the kernel queue: whatever re-enables it
/// waits a moment before trusting the first touch.
pub fn touch_enable(enabled: bool) {
    let t = TOUCH.load(Relaxed);
    if !t.is_null() {
        unsafe { lv_indev_enable(t, enabled) };
    }
}

pub fn rotation_supported() -> bool {
    !FB_DISPLAY.load(Relaxed).is_null()
}

pub fn rotated() -> bool {
    ROTATED.load(Relaxed)
}

/// Frees the RAM page once the refresh that may still read it is over: an
/// async call runs at the top of the next timer pass.
fn free_rot_page() {
    if ROTATED.load(Relaxed) {
        return; // turned back on in the meantime
    }
    if let Some(f) = fb().as_mut() {
        f.rot_page = None;
    }
}

/// "Rotate screen". No-op where rotation is not supported (plain fbdev,
/// host). UI thread.
pub fn set_rotated(rotated: bool) {
    let disp = FB_DISPLAY.load(Relaxed);
    if disp.is_null() || rotated == ROTATED.load(Relaxed) {
        return;
    }
    let (mem, page_size, xres, yres) = {
        let mut g = fb();
        let Some(f) = g.as_mut() else { return };
        if rotated {
            let page = f.rot_page.get_or_insert_with(|| vec![0u8; f.page_size].into_boxed_slice());
            page.fill(0);
            // Both framebuffer pages still hold the picture the right way up:
            // each owes a full frame.
            let full = Area { x1: 0, y1: 0, x2: f.var.xres as i32 - 1, y2: f.var.yres as i32 - 1 };
            f.frame_dirty = Area::EMPTY;
            f.page_pending = [full, full];
            (page.as_mut_ptr(), f.page_size, f.var.xres, f.var.yres)
        } else {
            (f.mem, f.page_size, f.var.xres, f.var.yres)
        }
    };
    unsafe {
        if rotated {
            lv_display_set_buffers(disp, mem.cast(), ptr::null_mut(), page_size as u32, LV_DISPLAY_RENDER_MODE_DIRECT);
            ROTATED.store(true, Relaxed);
        } else {
            lv_display_set_buffers(disp, mem.cast(), mem.add(page_size).cast(), page_size as u32, LV_DISPLAY_RENDER_MODE_DIRECT);
            ROTATED.store(false, Relaxed);
            lv::async_call(free_rot_page);
        }
        // The touch panel turns with the picture: an inverted calibration maps
        // the top-left of the glass to the bottom-right of the screen.
        let t = TOUCH.load(Relaxed);
        if !t.is_null() {
            let (w, h) = (xres as i32 - 1, yres as i32 - 1);
            if rotated {
                lv_evdev_set_calibration(t, w, h, 0, 0);
            } else {
                lv_evdev_set_calibration(t, 0, 0, w, h);
            }
        }
    }
    // One invalidation: the page bookkeeping already has each page owing a
    // full frame. No lv_refr_now(): this runs inside a settings event handler.
    lv::screen_active().invalidate();
    lv::layer_top().invalidate();
    lv::layer_sys().invalidate();
    log_info!("fb: rotation {}", if rotated { "on (180 degrees)" } else { "off" });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touch_pace() {
        assert_eq!(touch_read_period(0), TOUCH_ACTIVE_READ_MS);
        assert_eq!(touch_read_period(999), TOUCH_ACTIVE_READ_MS);
        assert_eq!(touch_read_period(1000), TOUCH_IDLE_READ_MS);
        assert!(TOUCH_IDLE_READ_MS <= 2 * TOUCH_ACTIVE_READ_MS + 1);
    }

    #[test]
    fn panel_env_parses() {
        assert_eq!(parse_panel("480x800"), Some((480, 800)));
        assert_eq!(parse_panel("x800"), None);
        assert_eq!(parse_panel("0x800"), None);
    }

    #[test]
    fn rotation_maps_corners() {
        let src: Vec<u16> = (0..12).collect(); // 4 x 3
        let mut dst = vec![0u16; 12];
        blit_rotated_180(dst.as_mut_ptr(), src.as_ptr(), &Area { x1: 0, y1: 0, x2: 3, y2: 2 }, 4, 3);
        assert_eq!(dst, (0..12).rev().collect::<Vec<u16>>());
    }

    #[test]
    fn areas_merge() {
        let mut a = Area::EMPTY;
        a.merge(&Area { x1: 5, y1: 5, x2: 6, y2: 6 });
        a.merge(&Area { x1: 1, y1: 7, x2: 2, y2: 9 });
        assert_eq!((a.x1, a.y1, a.x2, a.y2), (1, 5, 6, 9));
        a.merge(&Area::EMPTY);
        assert_eq!((a.x1, a.y2), (1, 9));
    }
}
