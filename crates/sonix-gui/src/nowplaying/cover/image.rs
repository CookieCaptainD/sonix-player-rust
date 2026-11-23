//! The pixel work behind the covers (first half of cover.c): decoding under a
//! memory budget, resampling by area, the blurred backdrop, RGB565 packing and
//! the colour that stands for a sleeve. No LVGL calls; any thread.

use crate::lv::{sys::*, Image};
use sonix_system::image::{jpeg_scaled, png_scaled};
use sonix_system::log_err;
use std::sync::atomic::{AtomicBool, Ordering};

/// Blurred at half resolution and stretched back up; blurring the small copy
/// keeps a plain upscale's facets from showing.
const BACKDROP_SCALE_DIVISOR: i32 = 2;
/// Box blur radius in pixels of the half-size image; repeated passes approach
/// a gaussian.
const BACKDROP_BLUR_RADIUS: i32 = 9;
const BACKDROP_BLUR_PASSES: usize = 3;
/// How far the backdrop is pushed towards black (dark) or white (light).
const BACKDROP_BRIGHTNESS_PCT: u32 = 42;

static BACKDROP_LIGHT: AtomicBool = AtomicBool::new(false);
static BACKDROP_UPRIGHT: AtomicBool = AtomicBool::new(false);

/// A dark UI darkens the backdrop, a light one washes it towards white. Takes
/// effect at the next backdrop.
pub fn set_backdrop_light(light: bool) {
    BACKDROP_LIGHT.store(light, Ordering::Relaxed);
}

/// Behind the controls it is turned over (a reflection); filling the screen
/// under the sleeve it faces the same way.
pub fn set_backdrop_upright(upright: bool) {
    BACKDROP_UPRIGHT.store(upright, Ordering::Relaxed);
}

/// How bright a sleeve has to be for a page in its colour to be a light one.
pub const PAGE_LIGHT_FROM: i32 = 150;

/// A picture decoded and scaled to the size it is drawn at, in RGB565, so
/// drawing it is a blit. Carries the sleeve's colour when it is known.
pub struct CoverImage {
    pixels: Box<[u16]>,
    dsc: Image,
    pub has_tone: bool,
    /// page_tone() at PAGE_LIGHT_FROM: the sleeve's colour,
    pub tone: u32,
    /// its brightness as a whole,
    pub tone_luma: i16,
    /// and whether a page in it is a light one.
    pub tone_light: bool,
}

// The descriptor points into the boxed pixels, which move with the struct.
unsafe impl Send for CoverImage {}

impl CoverImage {
    pub fn from_rgb565(pixels: Box<[u16]>, w: i32, h: i32) -> CoverImage {
        let hdr = Image::header(LV_COLOR_FORMAT_RGB565, w as u32, h as u32, w as u32 * 2);
        let dsc = Image::new(hdr, pixels.as_ptr().cast(), (pixels.len() * 2) as u32);
        CoverImage { pixels, dsc, has_tone: false, tone: 0, tone_luma: 0, tone_light: false }
    }
    /// What lv_image_set_src takes.
    pub fn image(&self) -> &Image {
        &self.dsc
    }
    pub fn w(&self) -> i32 {
        self.dsc.width()
    }
    pub fn h(&self) -> i32 {
        self.dsc.height()
    }
    pub fn pixels(&self) -> &[u16] {
        &self.pixels
    }
    /// The bytes as they go into the thumbnail database.
    pub fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.pixels.as_ptr().cast(), self.pixels.len() * 2) }
    }
    pub fn set_tone(&mut self, tone: u32, luma: i32, light: bool) {
        self.has_tone = true;
        self.tone = tone;
        self.tone_luma = luma as i16;
        self.tone_light = light;
    }
    /// A copy with its own pixels (for a worker thread to blur).
    pub fn duplicate(&self) -> CoverImage {
        let mut c = CoverImage::from_rgb565(self.pixels.clone(), self.w(), self.h());
        c.has_tone = self.has_tone;
        c.tone = self.tone;
        c.tone_luma = self.tone_luma;
        c.tone_light = self.tone_light;
        c
    }
    /// The sleeve's colour worked out now, when it is not known yet.
    pub fn ensure_tone(&mut self) {
        if !self.has_tone {
            if let Some((t, l, light)) = page_tone(self, PAGE_LIGHT_FROM) {
                self.set_tone(t, l, light);
            }
        }
    }
}

/// Decoded RGB888, w*h*3 bytes.
pub struct Raw {
    pub px: Vec<u8>,
    pub w: i32,
    pub h: i32,
}

/// A rectangle of a source image, in source pixels.
#[derive(Clone, Copy)]
struct Crop {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

fn rgb565(r: u32, g: u32, b: u32) -> u16 {
    (((r & 0xF8) << 8) | ((g & 0xFC) << 3) | (b >> 3)) as u16
}

/// Rounded to the nearest 5- and 6-bit level: half the cut's error, the
/// difference between grey and a faint tint.
fn rgb565_rounded(r: u32, g: u32, b: u32) -> u16 {
    let r5 = (r * 249 + 1014) >> 11;
    let g6 = (g * 253 + 505) >> 10;
    let b5 = (b * 249 + 1014) >> 11;
    ((r5 << 11) | (g6 << 5) | b5) as u16
}

/// A 565 pixel opened out with the top bits replicated: white is 255, and no
/// channel is preferred on a grey.
fn open565(c: u16) -> (u32, u32, u32) {
    let (r5, g6, b5) = ((c >> 11) as u32 & 0x1F, (c >> 5) as u32 & 0x3F, c as u32 & 0x1F);
    ((r5 << 3) | (r5 >> 2), (g6 << 2) | (g6 >> 4), (b5 << 3) | (b5 >> 2))
}

// How much memory one decode may take: on the device a quarter of what is
// free now, capped at 8 MB (MemAvailable is mostly page cache, and the kernel
// evicting it for a cover makes every glyph a page fault). The host keeps a
// large budget so a PC library loses no artwork.
const BUDGET_MIN: usize = 2 << 20;
#[cfg(target_arch = "mips")]
const BUDGET: (usize, usize, usize) = (8 << 20, 4, 0);
#[cfg(not(target_arch = "mips"))]
const BUDGET: (usize, usize, usize) = (64 << 20, 1, 3 << 20);

fn mem_available() -> usize {
    let s = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    s.lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<usize>().ok())
        .unwrap_or(0)
        * 1024
}

/// Recomputed on every call: what was free at boot says nothing an hour on.
pub fn decode_budget() -> usize {
    let (max, div, reserve) = BUDGET;
    let mut b = mem_available() / div;
    if b > reserve {
        b -= reserve;
    }
    b.clamp(BUDGET_MIN, max)
}

/// Peak bytes per source pixel while stb decodes a PNG.
const PNG_DECODE_BYTES_PER_PIXEL: usize = 8;

/// JPEG/PNG bytes to RGB888, alpha dropped. `max_box` is the largest output
/// anybody wants: baseline JPEGs go through TJpgDec's 1/2..1/8 scaling,
/// progressive ones through the plane decoder, PNGs through the streaming
/// decoder; only what is left falls to stb under the budget.
pub fn decode_raw(data: &[u8], max_box: i32) -> Option<Raw> {
    if data.is_empty() {
        return None;
    }
    if data.len() >= 2 && data[0] == 0xFF && data[1] == 0xD8 && max_box > 0 {
        if let Some((px, w, h, sw, sh)) = jpeg_scaled::decode(data, max_box) {
            log_err!("cover: decoded jpeg {sw}x{sh} -> {w}x{h}");
            return Some(Raw { px, w, h });
        }
        // Progressive: the plane decoder averages down to what is wanted and
        // picks the best scale the budget allows.
        let (mut w, mut h, mut peak) = (0, 0, 0usize);
        let p = unsafe {
            sonix_ffi::stb::jpeg_planes_decode(data.as_ptr(), data.len(), max_box * 2, decode_budget(), &mut w, &mut h, &mut peak)
        };
        if !p.is_null() {
            let px = unsafe { std::slice::from_raw_parts(p, (w * h * 3) as usize) }.to_vec();
            unsafe { libc::free(p.cast()) };
            log_err!("cover: decoded progressive jpeg to {w}x{h} (planes, peak about {} KB)", peak / 1024);
            return Some(Raw { px, w, h });
        }
        if peak > 0 {
            log_err!(
                "cover: skipping jpeg artwork, decoding it would need about {} KB (budget {} KB)",
                peak / 1024,
                decode_budget() / 1024
            );
        }
        return None;
    }
    if data.len() >= 4 && data[0] == 0x89 && data[1] == b'P' && max_box > 0 {
        if let Some((px, w, h)) = png_scaled::decode(data, max_box * 2) {
            log_err!("cover: decoded png to {w}x{h} (scaled)");
            return Some(Raw { px, w, h });
        }
        // Interlaced or 16-bit: stb, under the budget.
    }
    let (mut w, mut h, mut comp) = (0, 0, 0);
    if unsafe { sonix_ffi::stb::stbi_info_from_memory(data.as_ptr(), data.len() as i32, &mut w, &mut h, &mut comp) } == 0
        || w <= 0
        || h <= 0
    {
        return None;
    }
    let needed = w as usize * h as usize * PNG_DECODE_BYTES_PER_PIXEL;
    let budget = decode_budget();
    if needed > budget {
        // Better no artwork than an allocation that wedges the player.
        log_err!(
            "cover: skipping {w}x{h} artwork, decoding it would need about {} KB (budget {} KB)",
            needed / 1024,
            budget / 1024
        );
        return None;
    }
    let p = unsafe { sonix_ffi::stb::stbi_load_from_memory(data.as_ptr(), data.len() as i32, &mut w, &mut h, &mut comp, 3) };
    if p.is_null() {
        log_err!("cover: decode of {w}x{h} artwork failed");
        return None;
    }
    let px = unsafe { std::slice::from_raw_parts(p, (w * h * 3) as usize) }.to_vec();
    unsafe { sonix_ffi::stb::stbi_image_free(p.cast()) };
    log_err!("cover: decoded {w}x{h} ({PNG_DECODE_BYTES_PER_PIXEL} bytes/px)");
    Some(Raw { px, w, h })
}

/// The largest centred rectangle with the target's aspect ratio.
fn crop_to_aspect(sw: i32, sh: i32, dw: i32, dh: i32) -> Crop {
    let (mut w, mut h) = if sw as i64 * dh as i64 > sh as i64 * dw as i64 {
        ((sh as i64 * dw as i64 / dh as i64) as i32, sh)
    } else {
        (sw, (sw as i64 * dh as i64 / dw as i64) as i32)
    };
    w = w.max(1);
    h = h.max(1);
    Crop { x: (sw - w) / 2, y: (sh - h) / 2, w, h }
}

// Shrinking by area: each output pixel the average of the area it covers,
// edge pixels counted for the part inside. A whole-pixel box alternates one
// and two source pixels at a non-integer ratio, and thin strokes come out
// uneven. Weights in 1/AREA_ONE per axis, summing to AREA_ONE exactly.
const AREA_SHIFT: u32 = 12;
const AREA_ONE: i64 = 1 << AREA_SHIFT;

#[derive(Clone, Copy, Default)]
struct Span {
    first: usize,
    count: usize,
    weight_at: usize,
}

/// One axis's spans and weights; None when a ratio is so large the weights
/// cannot add up (the caller then shrinks the old way).
fn area_axis(src_len: i32, dst_len: i32) -> Option<(Vec<Span>, Vec<u16>)> {
    let (src, dst) = (src_len as i64, dst_len as i64);
    let mut spans = Vec::with_capacity(dst_len as usize);
    let mut weights: Vec<u16> = Vec::with_capacity((src_len + dst_len) as usize);
    for d in 0..dst {
        let lo = d * src;
        let hi = lo + src;
        let first = lo / dst;
        let last = ((hi - 1) / dst).min(src - 1);
        let at = weights.len();
        spans.push(Span { first: first as usize, count: (last - first + 1) as usize, weight_at: at });
        let (mut sum, mut biggest) = (0i64, at);
        for s in first..=last {
            let (s_lo, s_hi) = (s * dst, s * dst + dst);
            let overlap = hi.min(s_hi) - lo.max(s_lo);
            let w = (overlap * AREA_ONE + src / 2) / src;
            weights.push(w as u16);
            if w > weights[biggest] as i64 {
                biggest = weights.len() - 1;
            }
            sum += w;
        }
        // Rounding leaves the sum off AREA_ONE; the largest weight takes it.
        let fixed = weights[biggest] as i64 + (AREA_ONE - sum);
        if !(0..=AREA_ONE).contains(&fixed) {
            return None;
        }
        weights[biggest] = fixed as u16;
    }
    Some((spans, weights))
}

fn resample_area(src: &Raw, c: Crop, dw: i32, dh: i32, flip: bool) -> Option<Vec<u8>> {
    if dw > c.w || dh > c.h {
        return None;
    }
    let (xs, xw) = area_axis(c.w, dw)?;
    let (ys, yw) = area_axis(c.h, dh)?;
    let row_len = dw as usize * 3;
    let mut acc = vec![0u32; row_len];
    let mut line = vec![0u32; row_len];
    let mut dst = vec![0u8; dh as usize * row_len];
    let mut cached = usize::MAX; // the source row `line` holds
    for y in 0..dh as usize {
        acc.iter_mut().for_each(|a| *a = 0);
        for k in 0..ys[y].count {
            let s = ys[y].first + k;
            let wy = yw[ys[y].weight_at + k] as u32;
            if s != cached {
                let base = ((c.y as usize + s) * src.w as usize + c.x as usize) * 3;
                for x in 0..dw as usize {
                    let sp = xs[x];
                    let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
                    for i in 0..sp.count {
                        let p = base + (sp.first + i) * 3;
                        let w = xw[sp.weight_at + i] as u32;
                        r += w * src.px[p] as u32;
                        g += w * src.px[p + 1] as u32;
                        b += w * src.px[p + 2] as u32;
                    }
                    line[x * 3] = r;
                    line[x * 3 + 1] = g;
                    line[x * 3 + 2] = b;
                }
                cached = s;
            }
            for i in 0..row_len {
                acc[i] = acc[i].wrapping_add(wy.wrapping_mul(line[i]));
            }
        }
        let out_row = if flip { dh as usize - 1 - y } else { y };
        let out = &mut dst[out_row * row_len..(out_row + 1) * row_len];
        for i in 0..row_len {
            out[i] = ((acc[i] as u64 + (1u64 << (2 * AREA_SHIFT - 1))) >> (2 * AREA_SHIFT)) as u8;
        }
    }
    Some(dst)
}

/// A crop of the source into dw x dh RGB888, optionally upside down: by area
/// when shrinking, bilinear when growing.
fn resample(src: &Raw, c: Crop, dw: i32, dh: i32, flip: bool) -> Option<Vec<u8>> {
    if dw < 1 || dh < 1 {
        return None;
    }
    let magnify = dw >= c.w;
    if !magnify {
        if let Some(v) = resample_area(src, c, dw, dh, flip) {
            return Some(v);
        }
    }
    let mut dst = vec![0u8; dw as usize * dh as usize * 3];
    let at = |x: i32, y: i32| (((c.y + y) as usize * src.w as usize) + (c.x + x) as usize) * 3;
    for y in 0..dh {
        let out_row = if flip { dh - 1 - y } else { y };
        for x in 0..dw {
            let (r, g, b);
            if magnify {
                let fx = (((x as f32 + 0.5) * c.w as f32 / dw as f32) - 0.5).max(0.0);
                let fy = (((y as f32 + 0.5) * c.h as f32 / dh as f32) - 0.5).max(0.0);
                let (x0, y0) = (fx as i32, fy as i32);
                let x1 = if x0 + 1 < c.w { x0 + 1 } else { x0 };
                let y1 = if y0 + 1 < c.h { y0 + 1 } else { y0 };
                let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
                let (p00, p10, p01, p11) = (at(x0, y0), at(x1, y0), at(x0, y1), at(x1, y1));
                let (w00, w10, w01, w11) = ((1. - tx) * (1. - ty), tx * (1. - ty), (1. - tx) * ty, tx * ty);
                let ch = |i: usize| {
                    (src.px[p00 + i] as f32 * w00
                        + src.px[p10 + i] as f32 * w10
                        + src.px[p01 + i] as f32 * w01
                        + src.px[p11 + i] as f32 * w11) as u32
                };
                (r, g, b) = (ch(0), ch(1), ch(2));
            } else {
                let sy0 = c.y + (y as i64 * c.h as i64 / dh as i64) as i32;
                let mut sy1 = c.y + ((y + 1) as i64 * c.h as i64 / dh as i64) as i32;
                let sx0 = c.x + (x as i64 * c.w as i64 / dw as i64) as i32;
                let mut sx1 = c.x + ((x + 1) as i64 * c.w as i64 / dw as i64) as i32;
                sy1 = sy1.max(sy0 + 1);
                sx1 = sx1.max(sx0 + 1);
                let (mut sr, mut sg, mut sb, mut n) = (0u32, 0u32, 0u32, 0u32);
                for sy in sy0..sy1 {
                    for sx in sx0..sx1 {
                        let p = (sy as usize * src.w as usize + sx as usize) * 3;
                        sr += src.px[p] as u32;
                        sg += src.px[p + 1] as u32;
                        sb += src.px[p + 2] as u32;
                        n += 1;
                    }
                }
                (r, g, b) = (sr / n, sg / n, sb / n);
            }
            let o = (out_row as usize * dw as usize + x as usize) * 3;
            dst[o] = r as u8;
            dst[o + 1] = g as u8;
            dst[o + 2] = b as u8;
        }
    }
    Some(dst)
}

/// One separable box-blur pass with a running sum (cost independent of the
/// radius).
fn box_blur_pass(img: &mut [u8], scratch: &mut [u8], w: i32, h: i32, radius: i32) {
    if radius < 1 {
        return;
    }
    let (w, h, r) = (w as usize, h as usize, radius as usize);
    for y in 0..h {
        let row = &img[y * w * 3..(y + 1) * w * 3];
        let out = &mut scratch[y * w * 3..(y + 1) * w * 3];
        let mut sum = [0i32; 3];
        let mut count = 0i32;
        for x in 0..=r.min(w - 1) {
            for c in 0..3 {
                sum[c] += row[x * 3 + c] as i32;
            }
            count += 1;
        }
        for x in 0..w {
            for c in 0..3 {
                out[x * 3 + c] = (sum[c] / count) as u8;
            }
            let add = x + r + 1;
            if add < w {
                for c in 0..3 {
                    sum[c] += row[add * 3 + c] as i32;
                }
                count += 1;
            }
            if x >= r {
                let drop = x - r;
                for c in 0..3 {
                    sum[c] -= row[drop * 3 + c] as i32;
                }
                count -= 1;
            }
        }
    }
    for x in 0..w {
        let mut sum = [0i32; 3];
        let mut count = 0i32;
        for y in 0..=r.min(h - 1) {
            for c in 0..3 {
                sum[c] += scratch[(y * w + x) * 3 + c] as i32;
            }
            count += 1;
        }
        for y in 0..h {
            for c in 0..3 {
                img[(y * w + x) * 3 + c] = (sum[c] / count) as u8;
            }
            let add = y + r + 1;
            if add < h {
                for c in 0..3 {
                    sum[c] += scratch[(add * w + x) * 3 + c] as i32;
                }
                count += 1;
            }
            if y >= r {
                let drop = y - r;
                for c in 0..3 {
                    sum[c] -= scratch[(drop * w + x) * 3 + c] as i32;
                }
                count -= 1;
            }
        }
    }
}

/// Ordered-dither offsets on a 4x4 tile, +-half a 5-bit step: the backdrop's
/// soft gradients are where 16-bit banding shows.
const BAYER4: [[i32; 4]; 4] = [[-4, 2, -3, 3], [4, -2, 5, -1], [-3, 3, -4, 2], [5, -1, 4, -2]];

fn pack_dithered(rgb: &[u8], w: i32, h: i32) -> CoverImage {
    let mut buf = vec![0u16; (w * h) as usize].into_boxed_slice();
    for y in 0..h as usize {
        for x in 0..w as usize {
            let p = (y * w as usize + x) * 3;
            let o = BAYER4[y & 3][x & 3];
            let d = |v: u8| (v as i32 + o).clamp(0, 255) as u32;
            buf[y * w as usize + x] = rgb565(d(rgb[p]), d(rgb[p + 1]), d(rgb[p + 2]));
        }
    }
    CoverImage::from_rgb565(buf, w, h)
}

pub(super) fn pack(rgb: &[u8], w: i32, h: i32) -> CoverImage {
    let buf: Box<[u16]> = rgb.chunks_exact(3).map(|p| rgb565_rounded(p[0] as u32, p[1] as u32, p[2] as u32)).collect();
    CoverImage::from_rgb565(buf, w, h)
}

/// How a picture is mapped onto its box.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fit {
    /// Whole picture visible, letterboxed, never upscaled.
    Contain,
    /// Fills the box edge to edge, centre-cropping the rest.
    Cover,
}

/// The visible picture.
pub fn make_scaled(src: &Raw, bw: i32, bh: i32, fit: Fit) -> Option<CoverImage> {
    if bw < 1 || bh < 1 {
        return None;
    }
    let (crop, dw, dh) = match fit {
        Fit::Cover => (crop_to_aspect(src.w, src.h, bw, bh), bw, bh),
        Fit::Contain => {
            // Never blown up: a small cover looks better small than stretched.
            let (mut w, mut h) = (src.w, src.h);
            if w > bw {
                h = (h as i64 * bw as i64 / w as i64) as i32;
                w = bw;
            }
            if h > bh {
                w = (w as i64 * bh as i64 / h as i64) as i32;
                h = bh;
            }
            (Crop { x: 0, y: 0, w: src.w, h: src.h }, w.max(1), h.max(1))
        }
    };
    let rgb = resample(src, crop, dw, dh, false)?;
    Some(pack(&rgb, dw, dh))
}

/// Shrink, blur, stretch back, pushed away from the text colour.
fn blur_dim(src: &Raw, crop: Crop, bw: i32, bh: i32, flip: bool) -> Option<CoverImage> {
    let sw = (bw / BACKDROP_SCALE_DIVISOR).max(2);
    let sh = (bh / BACKDROP_SCALE_DIVISOR).max(2);
    // Flipped while shrinking, so the stretch back only interpolates.
    let mut small = resample(src, crop, sw, sh, flip)?;
    let mut scratch = vec![0u8; small.len()];
    for _ in 0..BACKDROP_BLUR_PASSES {
        box_blur_pass(&mut small, &mut scratch, sw, sh, BACKDROP_BLUR_RADIUS);
    }
    let tiny = Raw { px: small, w: sw, h: sh };
    let mut rgb = resample(&tiny, Crop { x: 0, y: 0, w: sw, h: sh }, bw, bh, false)?;
    let light = BACKDROP_LIGHT.load(Ordering::Relaxed);
    for v in rgb.iter_mut() {
        let p = *v as u32;
        *v = if light {
            (255 - ((255 - p) * BACKDROP_BRIGHTNESS_PCT) / 100) as u8
        } else {
            (p * BACKDROP_BRIGHTNESS_PCT / 100) as u8
        };
    }
    Some(pack_dithered(&rgb, bw, bh))
}

/// The blurred, dimmed copy behind the controls (upside down, a reflection),
/// or with `from_bottom` the bottom band, the right way up, for a block laid
/// over the picture itself (the screensaver).
pub fn make_backdrop(src: &Raw, bw: i32, bh: i32, from_bottom: bool) -> Option<CoverImage> {
    if bw < 1 || bh < 1 {
        return None;
    }
    let mut crop = crop_to_aspect(src.w, src.h, bw, bh);
    if from_bottom {
        crop.y = (src.h - crop.h).max(0);
    }
    let flip = !from_bottom && !BACKDROP_UPRIGHT.load(Ordering::Relaxed);
    blur_dim(src, crop, bw, bh, flip)
}

/// A packed cover opened back out to RGB888.
fn raw_from_cover(src: &CoverImage) -> Option<Raw> {
    let (w, h) = (src.w(), src.h());
    let stride = src.dsc.0.header.stride() as i32 / 2;
    if w < 2 || h < 2 || stride < w {
        return None;
    }
    let mut px = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h as usize {
        for &c in &src.pixels[y * stride as usize..y * stride as usize + w as usize] {
            let (r, g, b) = open565(c);
            px.extend_from_slice(&[r as u8, g as u8, b as u8]);
        }
    }
    Some(Raw { px, w, h })
}

/// A blurred, dimmed copy of a picture already packed, its own size: the
/// sleeve under the VU meters, treated as the block behind the controls.
pub fn blur_copy(src: &CoverImage) -> Option<CoverImage> {
    blur_fill(src, src.w(), src.h())
}

/// The same at another size, centre-cropped to its shape: what the lyrics put
/// behind the whole screen.
pub fn blur_fill(src: &CoverImage, ow: i32, oh: i32) -> Option<CoverImage> {
    let raw = raw_from_cover(src)?;
    if ow < 2 || oh < 2 {
        return None;
    }
    blur_dim(&raw, crop_to_aspect(raw.w, raw.h, ow, oh), ow, oh, false)
}

/// A copy scaled to fill a square of `size`, its colour kept.
pub fn scaled_copy(src: &CoverImage, size: i32) -> Option<CoverImage> {
    let raw = raw_from_cover(src)?;
    let mut out = make_scaled(&raw, size, size, Fit::Cover)?;
    if src.has_tone {
        out.set_tone(src.tone, src.tone_luma as i32, src.tone_light);
    }
    Some(out)
}

/// What one decode makes.
#[derive(Clone, Copy)]
pub struct Request {
    pub w: i32,
    pub h: i32,
    pub fit: Fit,
    /// The blurred, flipped copy instead of a plain scale,
    pub backdrop: bool,
    /// from the bottom band, unflipped (see make_backdrop).
    pub from_bottom: bool,
}

/// Decodes once for every requested image: the JPEG is the expensive part.
/// The first request's success is the answer.
pub fn build_images(data: &[u8], reqs: &[Request]) -> Option<Vec<Option<CoverImage>>> {
    // Nobody asked: a zero box would send the picture down the unbounded path.
    if reqs.is_empty() {
        return None;
    }
    let max_box = reqs.iter().map(|r| r.w.max(r.h)).max().unwrap_or(0);
    let raw = decode_raw(data, max_box)?;
    let outs: Vec<Option<CoverImage>> = reqs
        .iter()
        .map(|r| {
            if r.backdrop {
                make_backdrop(&raw, r.w, r.h, r.from_bottom)
            } else {
                make_scaled(&raw, r.w, r.h, r.fit)
            }
        })
        .collect();
    outs[0].as_ref()?;
    Some(outs)
}

// ---------------------------------------------------------------------------
// The colour that stands for a sleeve. A plain average is mud: each pixel is
// weighted by its distance from grey, then the result pushed towards full
// strength (a glow is light, not paint). Every fourth pixel each way.
// ---------------------------------------------------------------------------

/// Two units of rounding noise in a grey average is still a hue: below this
/// the sleeve is grey and lights the screen a warm white.
const TONE_CHROMA_FLOOR: u32 = 14;
const TONE_MONO: u32 = 0xF2EEE8;

fn samples(c: &CoverImage) -> impl Iterator<Item = (u32, u32, u32)> + '_ {
    let (w, h) = (c.w().max(0) as usize, c.h().max(0) as usize);
    let stride = c.dsc.0.header.stride() as usize / 2;
    (0..h).step_by(4).flat_map(move |y| (0..w).step_by(4).map(move |x| open565(c.pixels[y * stride + x])))
}

fn weighted_average(c: &CoverImage) -> Option<(u32, u32, u32)> {
    let (mut ar, mut ag, mut ab, mut wt) = (0u64, 0u64, 0u64, 0u64);
    for (r, g, b) in samples(c) {
        let (hi, lo) = (r.max(g).max(b), r.min(g).min(b));
        // Distance from grey, and a little for being bright at all.
        let k = ((hi - lo) * 4 + hi / 8 + 1) as u64;
        ar += r as u64 * k;
        ag += g as u64 * k;
        ab += b as u64 * k;
        wt += k;
    }
    (wt > 0).then(|| ((ar / wt) as u32, (ag / wt) as u32, (ab / wt) as u32))
}

/// Pulls a colour away from grey, the hue kept; a still-dark result is lifted
/// so a black sleeve throws a faint light of its own colour.
fn tone_stretch(mut r: u32, mut g: u32, mut b: u32) -> u32 {
    let (hi, lo) = (r.max(g).max(b), r.min(g).min(b));
    if hi - lo < TONE_CHROMA_FLOOR {
        return TONE_MONO;
    }
    let reach = hi.min(200); // a dark average is not stretched to full
    let s = |v: u32| (lo + (v - lo) * 255 / (hi - lo) * reach / 200).min(255);
    (r, g, b) = (s(r), s(g), s(b));
    let hi = r.max(g).max(b);
    if hi > 0 && hi < 180 {
        r = r * 180 / hi;
        g = g * 180 / hi;
        b = b * 180 / hi;
    }
    (r << 16) | (g << 8) | b
}

/// 0xRRGGBB at full strength (Cover Flow's glow, the Waveform layout's
/// tint); 0 with nothing to look at.
pub fn dominant_tone(c: &CoverImage) -> u32 {
    weighted_average(c).map_or(0, |(r, g, b)| tone_stretch(r, g, b))
}

/// A page_tone() colour at full strength, for a mark on a dark backdrop.
pub fn tone_stretched(t: u32) -> u32 {
    tone_stretch((t >> 16) & 0xFF, (t >> 8) & 0xFF, t & 0xFF)
}

fn luma(r: u32, g: u32, b: u32) -> i32 {
    ((r * 299 + g * 587 + b * 114) / 1000) as i32
}

/// How bright the sleeve looks as a whole (Rec. 601 luma), -1 when empty.
pub fn mean_luma(c: &CoverImage) -> i32 {
    let (mut sum, mut n) = (0u64, 0u64);
    for (r, g, b) in samples(c) {
        sum += luma(r, g, b) as u64;
        n += 1;
    }
    if n > 0 {
        (sum / n) as i32
    } else {
        -1
    }
}

// The colour of a page painted in the sleeve's colours: one family of hue
// rather than the mud between two. Bins of 15 degrees, a family three of
// them, scored by saturation measured against the pixel's own brightness
// (a deep navy has a hue too). A dark page takes the darkest strong family,
// a light page the lightest.
const TONE_BINS: usize = 24;
const TONE_FAMILY_SAT: u32 = 64;
const TONE_FAMILY_DARK: u32 = 24;
const TONE_FAMILY_SPREAD: u32 = 10;
const TONE_FAMILIES: usize = TONE_BINS / 3;
/// A bright yellow family covering this many tenths makes a light page even
/// on a darker sleeve: darkened, it would only be olive.
const TONE_YELLOW_SHARE: u32 = 3;
const TONE_YELLOW_LUMA: i32 = 150;
const TONE_YELLOW: std::ops::RangeInclusive<i32> = 40..=75;

#[derive(Clone, Copy, Default)]
struct Bin {
    r: u64,
    g: u64,
    b: u64,
    weight: u64,
    score: u64,
    count: u32,
}

/// Degrees 0..359, -1 for a grey.
fn hue(r: u32, g: u32, b: u32) -> i32 {
    let (hi, lo) = (r.max(g).max(b), r.min(g).min(b));
    let d = (hi - lo) as i32;
    if d == 0 {
        return -1;
    }
    let (r, g, b) = (r as i32, g as i32, b as i32);
    let h = if hi as i32 == r {
        (g - b) * 60 / d
    } else if hi as i32 == g {
        120 + (b - r) * 60 / d
    } else {
        240 + (r - g) * 60 / d
    };
    (h % 360 + 360) % 360
}

fn bin_distance(a: usize, b: usize) -> usize {
    let d = a.abs_diff(b);
    d.min(TONE_BINS - d)
}

/// (tone 0xRRGGBB, mean luma, light page?), None with nothing to look at.
pub fn page_tone(c: &CoverImage, light_from: i32) -> Option<(u32, i32, bool)> {
    let mean = mean_luma(c);
    if mean < 0 {
        return None;
    }
    let mut bins = [Bin::default(); TONE_BINS];
    let (mut n, mut colour) = (0u32, 0u64);
    for (r, g, b) in samples(c) {
        let (hi, lo) = (r.max(g).max(b), r.min(g).min(b));
        n += 1;
        if hi < TONE_FAMILY_DARK || hi - lo < TONE_FAMILY_SPREAD {
            continue;
        }
        let sat = (hi - lo) * 256 / hi;
        if sat < TONE_FAMILY_SAT {
            continue;
        }
        let bin = &mut bins[hue(r, g, b) as usize * TONE_BINS / 360];
        let k = ((hi - lo) * 4 + hi / 8 + 1) as u64;
        bin.r += r as u64 * k;
        bin.g += g as u64 * k;
        bin.b += b as u64 * k;
        bin.weight += k;
        bin.score += sat as u64;
        bin.count += 1;
        colour += sat as u64;
    }
    let mut light = mean >= light_from;
    let (r, g, b);
    // Less than an eighth of the floor per sample: grey with a few specks,
    // which the plain average describes better.
    if colour * 8 < n as u64 * TONE_FAMILY_SAT as u64 {
        (r, g, b) = weighted_average(c)?;
    } else {
        let score: Vec<u64> = (0..TONE_BINS)
            .map(|i| bins[(i + TONE_BINS - 1) % TONE_BINS].score + bins[i].score + bins[(i + 1) % TONE_BINS].score)
            .collect();
        let mut best = 0;
        for i in 0..TONE_BINS {
            if score[i] > score[best] {
                best = i;
            }
        }
        // Candidates, strongest first, none overlapping another.
        let mut picks = vec![best];
        loop {
            let mut next: Option<usize> = None;
            for i in 0..TONE_BINS {
                if score[i] * 2 < score[best] || picks.iter().any(|&p| bin_distance(i, p) < 3) {
                    continue;
                }
                if next.is_none_or(|nx| score[i] > score[nx]) {
                    next = Some(i);
                }
            }
            match next {
                Some(nx) if picks.len() < TONE_FAMILIES => picks.push(nx),
                _ => break,
            }
        }
        let mut chosen: Option<(u32, u32, u32, i32, u32)> = None;
        for &p in &picks {
            let mut f = Bin::default();
            for d in [TONE_BINS - 1, 0, 1] {
                let bn = &bins[(p + d) % TONE_BINS];
                f.r += bn.r;
                f.g += bn.g;
                f.b += bn.b;
                f.weight += bn.weight;
                f.count += bn.count;
            }
            if f.weight == 0 {
                continue;
            }
            let (fr, fg, fb) = ((f.r / f.weight) as u32, (f.g / f.weight) as u32, (f.b / f.weight) as u32);
            let fl = luma(fr, fg, fb);
            if chosen.is_none_or(|c| if light { fl > c.3 } else { fl < c.3 }) {
                chosen = Some((fr, fg, fb, fl, f.count));
            }
        }
        let (cr, cg, cb, cl, count) = chosen?;
        (r, g, b) = (cr, cg, cb);
        if !light && TONE_YELLOW.contains(&hue(r, g, b)) && cl >= TONE_YELLOW_LUMA && count * 10 >= n * TONE_YELLOW_SHARE {
            light = true;
        }
    }
    // Never 0, which says "no sleeve": a black one comes back one step above.
    let packed = (r << 16) | (g << 8) | b;
    Some((if packed != 0 { packed } else { 0x010101 }, mean, light))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(r: u8, g: u8, b: u8, w: i32, h: i32) -> Raw {
        Raw { px: [r, g, b].repeat((w * h) as usize), w, h }
    }

    #[test]
    fn area_shrink_keeps_a_flat_colour() {
        let src = flat(200, 100, 50, 600, 600);
        let out = resample(&src, Crop { x: 0, y: 0, w: 600, h: 600 }, 480, 480, false).unwrap();
        assert!(out.chunks(3).all(|p| p == [200, 100, 50]));
    }

    #[test]
    fn contain_never_upscales_and_tone_reads_colour() {
        let src = flat(255, 255, 255, 100, 50);
        let c = make_scaled(&src, 400, 400, Fit::Contain).unwrap();
        assert_eq!((c.w(), c.h()), (100, 50));
        assert_eq!(dominant_tone(&c), TONE_MONO);
        assert_eq!(mean_luma(&c), 255);
        let red = make_scaled(&flat(200, 20, 20, 64, 64), 32, 32, Fit::Cover).unwrap();
        let (tone, _, light) = page_tone(&red, PAGE_LIGHT_FROM).unwrap();
        assert!(tone >> 16 > 150 && !light);
        let back = make_backdrop(&flat(90, 90, 90, 64, 64), 40, 40, false).unwrap();
        assert_eq!((back.w(), back.h()), (40, 40));
    }
}
