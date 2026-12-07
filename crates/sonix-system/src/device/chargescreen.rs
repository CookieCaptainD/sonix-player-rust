//! `src/system/device/chargescreen.c`: the battery on a dark screen when the
//! player was started by the charging cable. Runs before anything else; a
//! long press of the power key starts the player, the cable pulled out
//! powers the device off.

pub const MARK_NONE: i32 = 0;
pub const MARK_STARTED: i32 = 1;
pub const MARK_REQUESTED: i32 = 2;

// ---------------------------------------------------------------------------
// drawing: plain geometry on a canvas, testable anywhere
// ---------------------------------------------------------------------------

pub struct Canvas<'a> {
    pub mem: &'a mut [u8],
    pub w: i32,
    pub h: i32,
    /// Bytes per line.
    pub stride: usize,
    /// 16 or 32.
    pub bpp: i32,
}

#[derive(Clone, Copy)]
struct Rgb(i32, i32, i32);

const OUTLINE: Rgb = Rgb(255, 255, 255);
const FILL: Rgb = Rgb(1, 219, 17);
const BOLT: Rgb = Rgb(255, 204, 0);
const TEXT: Rgb = Rgb(255, 255, 255);
/// Pixels per icon unit on a 480-pixel-wide screen.
const BATTERY_UNIT_PX: f32 = 14.0;
/// The bolt's height as a share of the body's.
const BOLT_SCALE: f32 = 0.42;

/// The bolt's outline (tools/charge_zap.py), stroked 2 units wide.
const ZAP: [[f32; 2]; 42] = [
    [15.914, 4.000], [15.990, 3.336], [15.771, 2.705], [15.300, 2.232], [14.670, 2.011], [14.006, 2.084], [13.440, 2.439], [4.440, 11.439], [4.115, 11.926], [4.000, 12.500], [4.114, 13.074], [4.439, 13.560], [4.926, 13.886], [5.500, 14.000], [9.502, 14.000], [9.658, 14.025], [9.799, 14.098], [9.910, 14.211], [9.979, 14.353], [10.001, 14.510], [9.973, 14.666], [8.086, 20.000], [8.010, 20.664], [8.229, 21.295], [8.701, 21.768], [9.331, 21.990], [9.995, 21.915], [10.561, 21.560], [19.561, 12.560], [19.886, 12.073], [20.000, 11.499], [19.885, 10.926], [19.560, 10.439], [19.074, 10.114], [18.500, 10.000], [14.503, 10.000], [14.346, 9.975], [14.205, 9.902], [14.094, 9.789], [14.024, 9.646], [14.002, 9.489], [14.031, 9.333],
];

impl Canvas<'_> {
    /// Paints `c` over what is there, `a` of 255 of it.
    fn blend(&mut self, x: i32, y: i32, c: Rgb, a: i32) {
        if a <= 0 || x < 0 || y < 0 || x >= self.w || y >= self.h {
            return;
        }
        let a = a.min(255);
        let at = y as usize * self.stride + x as usize * (self.bpp / 8) as usize;
        let p = &mut self.mem[at..];
        let (mut r, mut g, mut b);
        if self.bpp == 16 {
            let v = u16::from_le_bytes([p[0], p[1]]) as i32;
            r = (v >> 8) & 0xF8;
            g = (v >> 3) & 0xFC;
            b = (v << 3) & 0xF8;
        } else {
            b = p[0] as i32;
            g = p[1] as i32;
            r = p[2] as i32;
        }
        r += (c.0 - r) * a / 255;
        g += (c.1 - g) * a / 255;
        b += (c.2 - b) * a / 255;
        if self.bpp == 16 {
            let v = (((r & 0xF8) << 8) | ((g & 0xFC) << 3) | (b >> 3)) as u16;
            p[..2].copy_from_slice(&v.to_le_bytes());
        } else {
            p[0] = b as u8;
            p[1] = g as u8;
            p[2] = r as u8;
            p[3] = 0xFF;
        }
    }
}

#[derive(Clone, Copy)]
struct RRect {
    cx: f32,
    cy: f32,
    hw: f32,
    hh: f32,
    r: f32,
}

impl RRect {
    /// How much of the pixel lies inside, 0 to 1, from the signed distance.
    fn cover(&self, x: i32, y: i32) -> f32 {
        let qx = (x as f32 + 0.5 - self.cx).abs() - (self.hw - self.r);
        let qy = (y as f32 + 0.5 - self.cy).abs() - (self.hh - self.r);
        let (ox, oy) = (qx.max(0.0), qy.max(0.0));
        let inside = qx.max(qy);
        let d = (ox * ox + oy * oy).sqrt() + inside.min(0.0) - self.r;
        (0.5 - d).clamp(0.0, 1.0)
    }

    fn bounds(&self) -> (i32, i32, i32, i32) {
        ((self.cx - self.hw).floor() as i32 - 1, (self.cy - self.hh).floor() as i32 - 1, (self.cx + self.hw).ceil() as i32 + 1, (self.cy + self.hh).ceil() as i32 + 1)
    }
}

fn fill_rrect(cv: &mut Canvas, rr: &RRect, c: Rgb) {
    let (x0, y0, x1, y1) = rr.bounds();
    for y in y0..=y1 {
        for x in x0..=x1 {
            cv.blend(x, y, c, (rr.cover(x, y) * 255.0 + 0.5) as i32);
        }
    }
}

/// The ring between `outer` and `inner`.
fn stroke_rrect(cv: &mut Canvas, outer: &RRect, inner: &RRect, c: Rgb) {
    let (x0, y0, x1, y1) = outer.bounds();
    for y in y0..=y1 {
        for x in x0..=x1 {
            cv.blend(x, y, c, ((outer.cover(x, y) - inner.cover(x, y)) * 255.0 + 0.5) as i32);
        }
    }
}

/// `rr` from `top` down.
fn fill_rrect_below(cv: &mut Canvas, rr: &RRect, top: f32, c: Rgb) {
    let (x0, y0, x1, y1) = rr.bounds();
    for y in y0..=y1 {
        let rows = (y as f32 + 1.0 - top).clamp(0.0, 1.0);
        if rows <= 0.0 {
            continue;
        }
        for x in x0..=x1 {
            cv.blend(x, y, c, (rr.cover(x, y) * rows * 255.0 + 0.5) as i32);
        }
    }
}

/// Distance from the bolt's outline in units, negative inside.
fn zap_distance(x: f32, y: f32) -> f32 {
    let mut best = 1e9f32;
    let mut inside = false;
    let mut j = ZAP.len() - 1;
    for i in 0..ZAP.len() {
        let [ax, ay] = ZAP[j];
        let [bx, by] = ZAP[i];
        let (ex, ey) = (bx - ax, by - ay);
        let t = (((x - ax) * ex + (y - ay) * ey) / (ex * ex + ey * ey)).clamp(0.0, 1.0);
        let (dx, dy) = (x - ax - ex * t, y - ay - ey * t);
        best = best.min(dx * dx + dy * dy);
        if (ay > y) != (by > y) && x < ax + (y - ay) * ex / ey {
            inside = !inside;
        }
        j = i;
    }
    let d = best.sqrt();
    if inside {
        -d
    } else {
        d
    }
}

/// The bolt, its 24-unit box `k` pixels a unit with its corner at (ox, oy).
fn draw_zap(cv: &mut Canvas, ox: f32, oy: f32, k: f32, c: Rgb) {
    let (x0, x1) = ((ox + 2.0 * k).floor() as i32, (ox + 22.0 * k).ceil() as i32);
    let (y0, y1) = (oy.floor() as i32, (oy + 24.0 * k).ceil() as i32);
    for y in y0..=y1 {
        for x in x0..=x1 {
            let d = zap_distance((x as f32 + 0.5 - ox) / k, (y as f32 + 0.5 - oy) / k) - 1.0;
            let cover = (0.5 - d * k).clamp(0.0, 1.0);
            cv.blend(x, y, c, (cover * 255.0 + 0.5) as i32);
        }
    }
}

/// Text centred on `cx`, its baseline at `baseline`.
pub trait Font {
    /// (advance, left, top, width, rows, coverage row by row) of one glyph at `px`.
    fn glyph(&mut self, ch: char, px: i32) -> Option<(i32, i32, i32, i32, i32, Vec<u8>)>;
}

fn draw_text(cv: &mut Canvas, font: Option<&mut dyn Font>, text: &str, px: i32, cx: i32, baseline: i32, c: Rgb) {
    let Some(font) = font else { return };
    let glyphs: Vec<_> = text.chars().filter_map(|ch| font.glyph(ch, px)).collect();
    let width: i32 = glyphs.iter().map(|g| g.0).sum();
    let mut pen = cx - width / 2;
    for (advance, left, top, w, rows, cov) in glyphs {
        for row in 0..rows {
            for col in 0..w {
                cv.blend(pen + left + col, baseline - top + row, c, cov[(row * w + col) as usize] as i32);
            }
        }
        pen += advance;
    }
}

/// assets/icons/battery-device-off.svg with the level in green, the bolt of
/// zap-device-off.svg over it, the percentage under it.
pub fn draw_page(cv: &mut Canvas, percent: i32, font: Option<&mut dyn Font>) {
    let line = (cv.w * cv.bpp / 8) as usize;
    for y in 0..cv.h as usize {
        let row = &mut cv.mem[y * cv.stride..y * cv.stride + line];
        row.fill(0);
        if cv.bpp == 32 {
            row.chunks_mut(4).for_each(|p| p[3] = 0xFF);
        }
    }
    let u = cv.w as f32 / 480.0;
    let k = BATTERY_UNIT_PX * u;
    let cx = cv.w as f32 / 2.0;
    let cy = cv.h as f32 * 0.42;
    // A 24-unit box with the body's centre at (12, 14).
    let (ox, oy) = (cx - 12.0 * k, cy - 14.0 * k);
    let body = RRect { cx: ox + 12.0 * k, cy: oy + 14.0 * k, hw: 7.0 * k, hh: 9.0 * k, r: 3.0 * k };
    let hollow = RRect { hw: 5.0 * k, hh: 7.0 * k, r: k, ..body };
    let cap = RRect { cx: ox + 12.0 * k, cy: oy + 2.0 * k, hw: 3.0 * k, hh: k, r: k };
    let inside = RRect { hw: hollow.hw - 0.9 * k, hh: hollow.hh - 0.9 * k, r: 0.4 * k, ..body };
    fill_rrect(cv, &cap, OUTLINE);
    stroke_rrect(cv, &body, &hollow, OUTLINE);
    if percent > 0 {
        let level = (inside.hh * 2.0 * percent as f32 / 100.0).max(3.0 * u);
        fill_rrect_below(cv, &inside, inside.cy + inside.hh - level, FILL);
    }
    let kz = body.hh * 2.0 * BOLT_SCALE / 22.0;
    draw_zap(cv, body.cx - 12.0 * kz, body.cy - 12.0 * kz, kz, BOLT);
    let px = (56.0 * u) as i32;
    draw_text(cv, font, &format!("{percent}%"), px, cx as i32, (body.cy + body.hh + 34.0 * u + px as f32 * 0.75) as i32, TEXT);
}

// ---------------------------------------------------------------------------
// the device
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use crate::core::{config, respath};
    use crate::device::linuxio::*;
    use crate::device::{axpcharge, bootlogo};
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::time::{Duration, Instant};

    const AXP_REG_STATUS1: u8 = 0x00;
    const AXP_STATUS1_VBUS_GOOD: u8 = 0x20;
    const AXP_REG_MARK: u8 = 0x07;
    const AXP_REG_PWRON_STATUS: u8 = 0x20;
    const AXP_PWRON_KEY: u8 = 0x01;
    const AXP_REG_IRQ_STATUS0: u8 = 0x48;
    const FB_DEV: &str = "/dev/fb0";
    const BLANK_NODE: &str = "/sys/class/graphics/fb0/blank";
    const BACKLIGHT_NODE: &str = "/sys/class/backlight/backlight_pwm0/brightness";
    const BACKLIGHT_MAX_NODE: &str = "/sys/class/backlight/backlight_pwm0/max_brightness";
    const SUPPLY_DIR: &str = "/sys/class/power_supply";
    const LED_PATTERN_NODE: &str = "/sys/class/leds/sgm31324-leds/led_pattern";
    const LED_RED_TRIGGER_NODE: &str = "/sys/class/leds/red/trigger";
    const LED_BLUE_NODE: &str = "/sys/class/leds/blue/brightness";
    const KEYS_NAME: &str = "md-gpio-keys";
    const KEYS_FALLBACK: &str = "/dev/input/event0";
    const SHOWN_MS: u64 = 10000;
    const LONG_PRESS_MS: u64 = 1000;
    const RELEASE_WAIT_MS: u64 = 8000;
    const POLL_MS: u64 = 500;
    const CABLE_GONE_MS: u64 = 6000;
    /// From the boot: the supplies are not trusted sooner.
    const CABLE_GRACE_MS: u64 = 20000;
    const SETTLE_US: u64 = 60000;
    const BRIGHTNESS_DEFAULT: i64 = 60;
    const BRIGHTNESS_FLOOR: i64 = 20;

    fn write_str(path: &str, v: &str) {
        let _ = std::fs::write(path, v);
    }

    fn read_int(path: &str, fallback: i64) -> i64 {
        std::fs::read_to_string(path).ok().and_then(|t| t.split_whitespace().next().and_then(|w| w.parse().ok())).unwrap_or(fallback)
    }

    fn read_line(path: &str) -> Option<String> {
        std::fs::read_to_string(path).ok().map(|t| t.lines().next().unwrap_or("").to_string())
    }

    fn supplies() -> Vec<String> {
        std::fs::read_dir(SUPPLY_DIR).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| !n.starts_with('.')).collect()).unwrap_or_default()
    }

    /// The first battery reporting above zero, as the status bar takes it.
    fn battery_percent(fallback: i32) -> i32 {
        if std::fs::read_dir(SUPPLY_DIR).is_err() {
            return fallback;
        }
        let mut percent = -1i64;
        for s in supplies() {
            if read_line(&format!("{SUPPLY_DIR}/{s}/type")).as_deref() != Some("Battery") {
                continue;
            }
            let v = read_int(&format!("{SUPPLY_DIR}/{s}/capacity"), -1);
            if v > 0 && percent <= 0 {
                percent = v;
            } else if v == 0 && percent < 0 {
                percent = 0;
            }
        }
        if percent < 0 {
            fallback
        } else {
            percent.min(100) as i32
        }
    }

    /// The PMIC's VBUS-good bit, or any online supply.
    fn cable_in() -> bool {
        if axpcharge::reg_read(AXP_REG_STATUS1).is_some_and(|s| s & AXP_STATUS1_VBUS_GOOD != 0) {
            return true;
        }
        if std::fs::read_dir(SUPPLY_DIR).is_err() {
            return true; // cannot tell: not a reason to power off
        }
        supplies().iter().any(|s| read_int(&format!("{SUPPLY_DIR}/{s}/online"), 0) == 1)
    }

    enum Led {
        Red,
        Start,
        Off,
    }

    fn led(state: Led) {
        let (pattern, trigger, blue) = match state {
            Led::Red => ("6", "breathing", "0"),
            Led::Start => ("1", "none", "50"),
            Led::Off => ("5", "none", "0"),
        };
        write_str(LED_PATTERN_NODE, pattern);
        write_str(LED_RED_TRIGGER_NODE, trigger);
        write_str(LED_BLUE_NODE, blue);
    }

    /// Milliseconds since boot (CLOCK_MONOTONIC).
    fn boot_ms() -> u64 {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000
    }

    struct Fb {
        fd: OwnedFd,
        mem: *mut u8,
        map_size: usize,
        var: fb_var_screeninfo,
        stride: usize,
        pages: usize,
    }

    impl Drop for Fb {
        fn drop(&mut self) {
            unsafe { libc::munmap(self.mem.cast(), self.map_size) };
        }
    }

    fn fb_open() -> Option<Fb> {
        use std::os::fd::FromRawFd;
        let path = std::ffi::CString::new(FB_DEV).ok()?;
        let raw = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if raw < 0 {
            return None;
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut var = fb_var_screeninfo::default();
        if ioctl_ptr(raw, FBIOGET_VSCREENINFO, &mut var) < 0 || (var.bits_per_pixel != 16 && var.bits_per_pixel != 32) {
            return None;
        }
        // Two pages, as the player asks for them.
        let mut two = var;
        two.yres_virtual = two.yres * 2;
        two.xres_virtual = two.xres;
        two.yoffset = 0;
        if ioctl_ptr(raw, FBIOPUT_VSCREENINFO, &mut two) == 0 {
            ioctl_ptr(raw, FBIOGET_VSCREENINFO, &mut var);
        }
        let mut fix = fb_fix_screeninfo::default();
        if ioctl_ptr(raw, FBIOGET_FSCREENINFO, &mut fix) < 0 {
            return None;
        }
        let stride = fix.line_length as usize;
        let page = stride * var.yres as usize;
        let pages = if var.yres_virtual >= var.yres * 2 && fix.smem_len as usize >= page * 2 { 2 } else { 1 };
        let map_size = page * pages;
        if (fix.smem_len as usize) < map_size {
            return None;
        }
        let mem = unsafe { libc::mmap(std::ptr::null_mut(), map_size, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, raw, 0) };
        if mem == libc::MAP_FAILED {
            return None;
        }
        Some(Fb { fd, mem: mem.cast(), map_size, var, stride, pages })
    }

    struct FtFont(*mut std::ffi::c_void);

    impl Font for FtFont {
        fn glyph(&mut self, ch: char, px: i32) -> Option<(i32, i32, i32, i32, i32, Vec<u8>)> {
            use sonix_ffi::freetype::*;
            unsafe {
                if sonix_ft_size(self.0, px) == 0 {
                    return None;
                }
                let mut g: sonix_ft_glyph_t = std::mem::zeroed();
                if sonix_ft_glyph(self.0, ch as u32, 1, &mut g) == 0 {
                    return None;
                }
                let mut cov = Vec::with_capacity((g.width * g.rows).max(0) as usize);
                if g.gray != 0 && !g.buffer.is_null() {
                    for row in 0..g.rows {
                        let src = g.buffer.offset((row * g.pitch) as isize);
                        cov.extend_from_slice(std::slice::from_raw_parts(src, g.width as usize));
                    }
                    Some((g.advance, g.left, g.top, g.width, g.rows, cov))
                } else {
                    Some((g.advance, 0, 0, 0, 0, cov))
                }
            }
        }
    }

    impl Drop for FtFont {
        fn drop(&mut self) {
            unsafe { sonix_ffi::freetype::sonix_ft_close(self.0) };
        }
    }

    /// MiSans Bold, under either name fonts.c takes.
    fn font_open() -> Option<FtFont> {
        for f in ["bold.ttf", "bold.otf"] {
            let path = format!("{}/fonts/{f}", respath::SONIX_RESOURCE_DIR);
            let Ok(c) = std::ffi::CString::new(path) else { continue };
            let face = unsafe { sonix_ffi::freetype::sonix_ft_open(c.as_ptr()) };
            if !face.is_null() {
                return Some(FtFont(face));
            }
        }
        None
    }

    struct Screen {
        fb: Option<Fb>,
        font: Option<FtFont>,
        on: bool,
        brightness: i64,
    }

    impl Screen {
        fn paint(&mut self, percent: i32) {
            let Some(fb) = &self.fb else { return };
            let page = fb.stride * fb.var.yres as usize;
            let mem = unsafe { std::slice::from_raw_parts_mut(fb.mem, fb.map_size) };
            let mut cv = Canvas { mem: &mut mem[..page], w: fb.var.xres as i32, h: fb.var.yres as i32, stride: fb.stride, bpp: fb.var.bits_per_pixel as i32 };
            draw_page(&mut cv, percent, self.font.as_mut().map(|f| f as &mut dyn Font));
            if fb.pages == 2 {
                mem.copy_within(..page, page);
            }
        }

        /// Back from a blank, dark until backlight_on().
        fn unblank(&mut self) {
            write_str(BLANK_NODE, "0");
            std::thread::sleep(Duration::from_micros(SETTLE_US));
            // The unblank can reset the mode: put it back.
            if let Some(fb) = &mut self.fb {
                fb.var.activate = FB_ACTIVATE_NOW | FB_ACTIVATE_FORCE;
                ioctl_ptr(fb.fd.as_raw_fd(), FBIOPUT_VSCREENINFO, &mut fb.var);
            }
        }

        fn backlight_on(&mut self) {
            write_str(BACKLIGHT_NODE, &self.brightness.to_string());
            self.on = true;
        }

        fn show_battery(&mut self, percent: i32) {
            if self.fb.is_some() {
                self.paint(percent);
                let fb = self.fb.as_mut().unwrap();
                fb.var.yoffset = 0;
                ioctl_ptr(fb.fd.as_raw_fd(), FBIOPAN_DISPLAY, &mut fb.var);
            }
        }

        fn light(&mut self, percent: i32) {
            let was_on = self.on;
            if !was_on {
                self.unblank();
            }
            self.show_battery(percent);
            if !was_on {
                self.backlight_on();
            }
        }

        /// The boot logo in place of the battery: the player draws over it.
        fn show_boot_logo(&mut self, percent: i32) {
            let was_on = self.on;
            if !was_on {
                self.unblank();
            }
            let (dark, accent) = {
                let c = config::main();
                (c.get_bool("ui", "dark_theme", true), c.get_int("ui", "accent", 0) as i32)
            };
            if !bootlogo::show_now(dark, accent) {
                self.show_battery(percent);
            }
            if !was_on {
                self.backlight_on();
            }
        }

        fn dark(&mut self) {
            write_str(BACKLIGHT_NODE, "1");
            write_str(BLANK_NODE, "4"); // FB_BLANK_POWERDOWN
            self.on = false;
        }
    }

    /// [screen] brightness, clamped to what the panel takes.
    fn configured_brightness() -> i64 {
        let max = read_int(BACKLIGHT_MAX_NODE, 100);
        let v = config::main().get_int("screen", "brightness", -1);
        let v = if v < 0 { BRIGHTNESS_DEFAULT } else { v.max(BRIGHTNESS_FLOOR) };
        v.min(max)
    }

    fn open_keys() -> Option<OwnedFd> {
        use std::os::fd::FromRawFd;
        open_input_named(KEYS_NAME).or_else(|| {
            let p = std::ffi::CString::new(KEYS_FALLBACK).ok()?;
            let fd = unsafe { libc::open(p.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) };
            (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
        })
    }

    fn poll_in(fd: &OwnedFd, ms: u64) -> bool {
        let mut p = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        unsafe { libc::poll(&mut p, 1, ms as i32) > 0 }
    }

    /// Waits for the power key to come up: held through the restart it would
    /// reach the PMIC's own power-off.
    fn wait_release(keys: &Option<OwnedFd>, ms: u64) {
        let Some(keys) = keys else { return };
        let until = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < until {
            if !poll_in(keys, until.saturating_duration_since(Instant::now()).as_millis() as u64) {
                return;
            }
            if read_events(keys.as_raw_fd()).iter().any(|e| e.type_ == EV_KEY && e.code == KEY_POWER && e.value == 0) {
                return;
            }
        }
    }

    pub fn mark(m: i32) -> bool {
        axpcharge::reg_write(AXP_REG_MARK, m as u8)
    }

    /// The limit the settings ask for: the drivers start every boot without it.
    fn apply_charge_limit() {
        let c = config::main();
        if axpcharge::applies() {
            let (v, i) = (c.get_bool("power", "charge_limit_80", false), c.get_bool("power", "charge_500ma", false));
            drop(c);
            axpcharge::set(v, i);
        } else {
            let limit = c.get_int("power", "charge_limit", 100) as i32;
            drop(c);
            crate::device::power::set_charge_limit(limit);
        }
    }

    fn power_key_down() -> bool {
        open_keys().is_some_and(|k| key_down(k.as_raw_fd(), KEY_POWER))
    }

    /// The R3 Pro II: a charge is a start with the cable in and the key up.
    fn wanted_mp2731(source: u8, cable: bool) -> bool {
        let irq: Vec<u8> = (0..3).map(|i| axpcharge::reg_read(AXP_REG_IRQ_STATUS0 + i).unwrap_or(0)).collect();
        let key = power_key_down();
        let by_cable = cable && !key;
        crate::log_info!(
            "charge: power-on status 0x{source:02x}, irq status {:02x} {:02x} {:02x}, cable {}, key {}, {}",
            irq[0],
            irq[1],
            irq[2],
            if cable { "in" } else { "out" },
            if key { "down" } else { "up" },
            if by_cable { "a charge" } else { "not a charge" }
        );
        by_cable
    }

    fn wanted() -> bool {
        let Some(m) = axpcharge::reg_read(AXP_REG_MARK) else { return false };
        // A request outlives a restart that never came: only with the cable in.
        if m as i32 == MARK_REQUESTED {
            let cable = cable_in();
            crate::log_info!("charge: powered off with the cable in, {}", if cable { "still in" } else { "now out" });
            if !cable {
                mark(MARK_NONE);
            }
            return cable;
        }
        if m as i32 != MARK_NONE {
            return false;
        }
        let Some(source) = axpcharge::reg_read(AXP_REG_PWRON_STATUS) else { return false };
        let cable = cable_in();
        if !axpcharge::applies() {
            return wanted_mp2731(source, cable);
        }
        let by_cable = source & AXP_PWRON_KEY == 0 && cable;
        crate::log_info!("charge: power-on status 0x{source:02x}, cable {}, {}", if cable { "in" } else { "out" }, if by_cable { "lit by the cable" } else { "not a charge" });
        by_cable
    }

    pub fn run_if_wanted() {
        if !wanted() {
            return;
        }
        let fb = fb_open();
        if fb.is_none() {
            crate::log_err!("charge: no usable framebuffer");
        }
        let mut sc = Screen { fb, font: font_open(), on: false, brightness: configured_brightness() };
        led(Led::Red);
        apply_charge_limit();
        let keys = open_keys();
        let mut percent = battery_percent(0);
        let mut shown = percent;
        sc.light(percent);
        let mut shown_until = Instant::now() + Duration::from_millis(SHOWN_MS);
        let mut held_since: Option<Instant> = None;
        let mut gone_since: Option<u64> = None;
        loop {
            let wait = held_since.map_or(POLL_MS, |h| (LONG_PRESS_MS.saturating_sub(h.elapsed().as_millis() as u64)).min(POLL_MS));
            match &keys {
                Some(k) => {
                    if poll_in(k, wait) {
                        for ev in read_events(k.as_raw_fd()) {
                            if ev.type_ != EV_KEY || ev.code != KEY_POWER {
                                continue;
                            }
                            if ev.value == 1 {
                                held_since = Some(Instant::now());
                            } else if ev.value == 0 && held_since.is_some() {
                                // A short press: dark if lit, the battery if not.
                                held_since = None;
                                if sc.on {
                                    sc.dark();
                                } else {
                                    percent = battery_percent(percent);
                                    shown = percent;
                                    sc.light(percent);
                                    shown_until = Instant::now() + Duration::from_millis(SHOWN_MS);
                                }
                            }
                        }
                    }
                }
                None => std::thread::sleep(Duration::from_millis(wait)),
            }
            if held_since.is_some_and(|h| h.elapsed() >= Duration::from_millis(LONG_PRESS_MS)) {
                crate::log_info!("charge: power key held, starting the player");
                led(Led::Start);
                sc.show_boot_logo(battery_percent(percent));
                wait_release(&keys, RELEASE_WAIT_MS);
                return;
            }
            axpcharge::tick(true); // the charge screen: on a charger
            percent = battery_percent(percent);
            if sc.on && percent != shown {
                shown = percent;
                sc.paint(percent);
            }
            if sc.on && Instant::now() >= shown_until {
                sc.dark();
            }
            // Out for a while, not for one read: the supply can blink.
            let now = boot_ms();
            if cable_in() || now < CABLE_GRACE_MS {
                gone_since = None;
            } else if gone_since.is_none() {
                gone_since = Some(now);
            } else if now - gone_since.unwrap() >= CABLE_GONE_MS {
                crate::log_info!("charge: the cable is out, powering off");
                mark(MARK_NONE);
                led(Led::Off);
                sc.dark();
                unsafe { libc::sync() };
                let _ = std::process::Command::new("sh").args(["-c", "poweroff"]).status();
                std::thread::sleep(Duration::from_secs(8));
                unsafe { libc::reboot(libc::RB_POWER_OFF) };
            }
        }
    }
}

/// The charge screen when the cable started the device; returns when the
/// player is to start.
pub fn run_if_wanted() {
    #[cfg(target_os = "linux")]
    imp::run_if_wanted();
}

/// Writes the PMIC's mark register (MARK_*).
pub fn mark(m: i32) -> bool {
    #[cfg(target_os = "linux")]
    return imp::mark(m);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = m;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_draws_battery_and_bolt() {
        let (w, h) = (240, 200);
        let mut mem = vec![7u8; w * h * 2];
        let mut cv = Canvas { mem: &mut mem, w: w as i32, h: h as i32, stride: w * 2, bpp: 16 };
        draw_page(&mut cv, 50, None);
        let px = |x: usize, y: usize| u16::from_le_bytes([mem[(y * w + x) * 2], mem[(y * w + x) * 2 + 1]]);
        assert_eq!(px(0, 0), 0);
        // The bolt's yellow in the middle of the body.
        let cy = (h as f32 * 0.42) as usize;
        assert_eq!(px(w / 2, cy), 0xFE60);
        assert!(zap_distance(12.0, 12.0) < 0.0 && zap_distance(1.0, 1.0) > 0.0);
    }
}
