//! `src/system/device/bootlogo.c`: the picture S11jpeg_display_shell draws
//! at boot. The choice lives in raw NAND (13 bytes at 0x20000 of /dev/mtd5,
//! "theme:T,aA,cC"), written with the stock flash_erase/nandwrite on a
//! worker and only when it differs (NAND has finite erase cycles). The
//! user's own logo is a baseline JPEG on userdata.

use std::sync::Mutex;

pub const CUSTOM_FILE: &str = "/usr/data/bootlogo.jpeg";
const CUSTOM_TMP_FILE: &str = "/usr/data/bootlogo.jpeg.tmp";
const MTD_DEVICE: &str = "/dev/mtd5";
const MARKER_OFFSET: &str = "0x20000";
const MARKER_LENGTH: usize = 13;
const ACCENT_COUNT: i32 = 6;
const MARKER_READ_FILE: &str = "/tmp/.bootlogo_marker";
const MARKER_WRITE_FILE: &str = "/tmp/.bootlogo_marker_new";
const LOGO_DIR: &str = "/etc/boot-logo";
const STOCK_LOGO_FILE: &str = "/etc/logo.jpeg";
const JPEG_DISPLAY_BIN: &str = "/usr/bin/cmd_jpeg_display";
const SOURCE_MAX_BYTES: u64 = 32 * 1024 * 1024;
#[cfg(unix)]
const PLANES_BUDGET_BYTES: usize = 12 * 1024 * 1024;
/// Above 90 the colour stays at full resolution: logos are sharp edges.
#[cfg(unix)]
const CUSTOM_JPEG_QUALITY: i32 = 92;
/// The colour names in the theme logos' file names, in ACCENT_COLORS order.
const ACCENT_NAMES: [&str; 6] = ["blue", "orange", "yellow", "green", "purple", "pink"];

struct Want {
    running: bool,
    have_state: bool,
    dark: bool,
    accent: i32,
    generation: u32,
}

static WANT: Mutex<Want> = Mutex::new(Want { running: false, have_state: false, dark: false, accent: 0, generation: 0 });

fn want() -> std::sync::MutexGuard<'static, Want> {
    WANT.lock().unwrap_or_else(|e| e.into_inner())
}

fn sh(cmd: &str) -> bool {
    std::process::Command::new("/bin/sh").args(["-c", cmd]).status().is_ok_and(|s| s.success())
}

pub fn has_custom() -> bool {
    std::fs::File::open(CUSTOM_FILE).is_ok()
}

pub fn marker(dark: bool, accent: i32, custom: bool) -> String {
    format!("theme:{},a{accent},c{}", if dark { 2 } else { 1 }, custom as i32)
}

/// The marker on the flash (an erased page reads 0xFF, never a match).
fn read_marker() -> Option<Vec<u8>> {
    if !sh(&format!(
        "nanddump -q -s {MARKER_OFFSET} -l {MARKER_LENGTH} {MTD_DEVICE} -a > {MARKER_READ_FILE} 2>/dev/null"
    )) {
        return None;
    }
    let mut got = std::fs::read(MARKER_READ_FILE).ok();
    let _ = std::fs::remove_file(MARKER_READ_FILE);
    if let Some(g) = got.as_mut() {
        g.truncate(MARKER_LENGTH);
    }
    got
}

/// Erases the block and writes the marker into its first page (padded 0xFF).
fn write_marker(m: &str) -> bool {
    if std::fs::write(MARKER_WRITE_FILE, m).is_err() {
        let _ = std::fs::remove_file(MARKER_WRITE_FILE);
        return false;
    }
    let ok = if !sh(&format!("flash_erase -q {MTD_DEVICE} {MARKER_OFFSET} 1")) {
        crate::log_err!("bootlogo: flash_erase failed");
        false
    } else if !sh(&format!("nandwrite -q -s {MARKER_OFFSET} -p {MTD_DEVICE} {MARKER_WRITE_FILE}")) {
        crate::log_err!("bootlogo: nandwrite failed");
        false
    } else {
        true
    };
    let _ = std::fs::remove_file(MARKER_WRITE_FILE);
    ok
}

fn worker() {
    crate::core::thread::be_background(Some("boot logo"));
    loop {
        let (seen, dark, accent) = {
            let w = want();
            (w.generation, w.dark, w.accent)
        };
        let wanted = marker(dark, accent, has_custom());
        if read_marker().as_deref() != Some(wanted.as_bytes()) && write_marker(&wanted) {
            crate::log_info!("bootlogo: {wanted} written to {MTD_DEVICE}");
        }
        let mut w = want();
        if w.generation == seen {
            w.running = false;
            return;
        }
    }
}

/// Starts the worker, or leaves the running one to pick the request up.
fn kick() {
    if std::fs::OpenOptions::new().write(true).open(MTD_DEVICE).is_err() {
        return; // the host, or a device without the partition
    }
    {
        let mut w = want();
        if !w.have_state {
            return;
        }
        w.generation += 1;
        if w.running {
            return;
        }
        w.running = true;
    }
    if std::thread::Builder::new().name("bootlogo".into()).spawn(worker).is_err() {
        want().running = false;
    }
}

/// The marker brought in line with the theme, the accent and the custom
/// logo; returns at once.
pub fn follow(dark: bool, accent: i32) {
    {
        let mut w = want();
        w.have_state = true;
        w.dark = dark;
        w.accent = if (0..ACCENT_COUNT).contains(&accent) { accent } else { 0 };
    }
    kick();
}

fn show_file(path: &str) -> bool {
    std::fs::File::open(path).is_ok() && sh(&format!("{JPEG_DISPLAY_BIN} '{path}' >/dev/null 2>&1"))
}

/// Draws what S11jpeg_display_shell would pick now; blocks while it runs.
pub fn show_now(dark: bool, accent: i32) -> bool {
    let accent = if (0..ACCENT_COUNT).contains(&accent) { accent } else { 0 };
    if has_custom() && show_file(CUSTOM_FILE) {
        return true;
    }
    let path = format!("{LOGO_DIR}/{}-theme-{}.jpeg", if dark { "dark" } else { "light" }, ACCENT_NAMES[accent as usize]);
    show_file(&path) || show_file(STOCK_LOGO_FILE)
}

pub fn clear_custom() {
    if std::fs::remove_file(CUSTOM_FILE).is_ok() {
        kick();
    }
}

/// `src` scaled to cover dw x dh and cropped around the centre: averaged
/// when shrinking, bilinear when enlarging.
pub fn cover_resample(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    let mut dst = vec![0u8; dw * dh * 3];
    let scale = (dw as f64 / sw as f64).max(dh as f64 / sh as f64);
    let step = 1.0 / scale;
    let left = (sw as f64 - dw as f64 * step) / 2.0;
    let top = (sh as f64 - dh as f64 * step) / 2.0;
    for y in 0..dh {
        for x in 0..dw {
            let out = &mut dst[(y * dw + x) * 3..(y * dw + x) * 3 + 3];
            if step >= 1.0 {
                let x0 = (left + x as f64 * step) as usize;
                let y0 = (top + y as f64 * step) as usize;
                let x1 = ((left + (x + 1) as f64 * step) as usize).max(x0 + 1).min(sw);
                let y1 = ((top + (y + 1) as f64 * step) as usize).max(y0 + 1).min(sh);
                let (mut sum, mut n) = ([0u32; 3], 0u32);
                for sy in y0..y1 {
                    for sx in x0..x1 {
                        let p = &src[(sy * sw + sx) * 3..];
                        (0..3).for_each(|c| sum[c] += p[c] as u32);
                        n += 1;
                    }
                }
                let n = n.max(1);
                (0..3).for_each(|c| out[c] = (sum[c] / n) as u8);
            } else {
                let fx = (left + (x as f64 + 0.5) * step - 0.5).clamp(0.0, (sw - 1) as f64);
                let fy = (top + (y as f64 + 0.5) * step - 0.5).clamp(0.0, (sh - 1) as f64);
                let (ix, iy) = (fx as usize, fy as usize);
                let (nx, ny) = ((ix + 1).min(sw - 1), (iy + 1).min(sh - 1));
                let (ax, ay) = (fx - ix as f64, fy - iy as f64);
                let px = |xx: usize, yy: usize, c: usize| src[(yy * sw + xx) * 3 + c] as f64;
                for c in 0..3 {
                    let t = px(ix, iy, c) + (px(nx, iy, c) - px(ix, iy, c)) * ax;
                    let b = px(ix, ny, c) + (px(nx, ny, c) - px(ix, ny, c)) * ax;
                    out[c] = (t + (b - t) * ay + 0.5) as u8;
                }
            }
        }
    }
    dst
}

/// Through a temporary file: a cut write never leaves half a picture.
fn save_custom(jpeg: &[u8]) -> bool {
    use std::io::Write;
    let ok = std::fs::File::create(CUSTOM_TMP_FILE).and_then(|mut f| {
        f.write_all(jpeg)?;
        f.sync_all()
    });
    if ok.is_err() || std::fs::rename(CUSTOM_TMP_FILE, CUSTOM_FILE).is_err() {
        let _ = std::fs::remove_file(CUSTOM_TMP_FILE);
        return false;
    }
    true
}

/// `image_path` (JPEG or PNG) scaled to cover width x height, cropped, and
/// saved as the boot logo. Blocks for the decode and encode.
#[cfg(unix)]
pub fn make_custom(image_path: &str, width: i32, height: i32) -> bool {
    use crate::image::{art_shrink, jpeg_scaled, png_scaled};
    if width <= 0 || height <= 0 {
        return false;
    }
    let data = std::fs::metadata(image_path)
        .ok()
        .filter(|m| m.len() > 16 && m.len() <= SOURCE_MAX_BYTES)
        .and_then(|_| std::fs::read(image_path).ok());
    let Some(data) = data else {
        crate::log_err!("bootlogo: cannot read {image_path}");
        return false;
    };
    let box_ = width.max(height);
    let decoded = if data.starts_with(&[0xFF, 0xD8]) {
        jpeg_scaled::decode(&data, box_ / 2)
            .map(|(v, w, h, _, _)| (v, w, h))
            .or_else(|| art_shrink::jpeg_planes_decode(&data, box_ * 2, PLANES_BUDGET_BYTES))
    } else if data.starts_with(&[0x89, b'P', b'N', b'G']) {
        png_scaled::decode(&data, box_)
    } else {
        None
    };
    drop(data);
    let Some((rgb, sw, sh)) = decoded.filter(|(_, w, h)| *w > 0 && *h > 0) else {
        crate::log_err!("bootlogo: {image_path} is not a picture that can be decoded");
        return false;
    };
    let logo = cover_resample(&rgb, sw as usize, sh as usize, width as usize, height as usize);
    let Some(jpeg) = art_shrink::encode_jpeg(&logo, width, height, CUSTOM_JPEG_QUALITY) else { return false };
    if !save_custom(&jpeg) {
        crate::log_err!("bootlogo: cannot write {CUSTOM_FILE}");
        return false;
    }
    crate::log_info!("bootlogo: {image_path} ({sw}x{sh}) saved as the boot logo, {} bytes", jpeg.len());
    kick();
    true
}

#[cfg(not(unix))]
pub fn make_custom(_: &str, _: i32, _: i32) -> bool {
    let _ = (SOURCE_MAX_BYTES, save_custom as fn(&[u8]) -> bool);
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_and_cover() {
        assert_eq!(marker(true, 3, false), "theme:2,a3,c0");
        assert_eq!(marker(false, 0, true).len(), MARKER_LENGTH);
        // 4x2 -> 2x2 covers: the centre 2x2 of the source.
        let src: Vec<u8> = (0..8u8).flat_map(|i| [i * 10, 0, 0]).collect();
        let out = cover_resample(&src, 4, 2, 2, 2);
        assert_eq!([out[0], out[3], out[6], out[9]], [10, 20, 50, 60]);
        // Enlarging interpolates.
        let up = cover_resample(&[0, 0, 0, 100, 100, 100], 2, 1, 4, 2);
        assert!(up[3] > 0 && up[3] < 100);
    }
}
