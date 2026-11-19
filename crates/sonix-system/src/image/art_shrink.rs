//! `src/system/image/art_shrink.c`: a large cover made small enough to send
//! on (re-encoded as JPEG at most `max_side` on its longest edge), and the
//! plain RGB -> JPEG encoder, both through stb_image_write into memory.

use super::{jpeg_scaled, png_scaled};
use std::ffi::{c_int, c_void};

/// Below this the original goes as it is.
const SMALL_ENOUGH_BYTES: usize = 160 * 1024;
/// The most a progressive JPEG's plane decode may take.
const PLANES_BUDGET_BYTES: usize = 12 * 1024 * 1024;

/// RGB888 shrunk by area averaging: each output pixel the mean of the source
/// pixels it covers.
pub fn shrink_rgb(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    let mut dst = vec![0u8; dw * dh * 3];
    let mut acc = vec![0u32; dw * 3];
    let mut cnt = vec![0u32; dw];
    let mut row = 0;
    let flush = |row: usize, acc: &mut [u32], cnt: &mut [u32], dst: &mut [u8]| {
        for x in 0..dw {
            let n = cnt[x].max(1);
            for c in 0..3 {
                dst[(row * dw + x) * 3 + c] = (acc[x * 3 + c] / n) as u8;
            }
        }
        acc.fill(0);
        cnt.fill(0);
    };
    for y in 0..sh {
        let dy = y * dh / sh;
        if dy != row {
            flush(row, &mut acc, &mut cnt, &mut dst);
            row = dy;
        }
        let line = &src[y * sw * 3..(y + 1) * sw * 3];
        for x in 0..sw {
            let dx = x * dw / sw;
            for c in 0..3 {
                acc[dx * 3 + c] += line[x * 3 + c] as u32;
            }
            cnt[dx] += 1;
        }
    }
    flush(row, &mut acc, &mut cnt, &mut dst);
    dst
}

unsafe extern "C" fn sink(ctx: *mut c_void, data: *mut c_void, size: c_int) {
    if size > 0 {
        let v = &mut *(ctx as *mut Vec<u8>);
        v.extend_from_slice(std::slice::from_raw_parts(data as *const u8, size as usize));
    }
}

/// RGB888 as a baseline JPEG in memory.
pub fn encode_jpeg(rgb: &[u8], w: i32, h: i32, quality: i32) -> Option<Vec<u8>> {
    if w <= 0 || h <= 0 || rgb.len() < (w * h * 3) as usize {
        return None;
    }
    let mut out = Vec::new();
    let ok = unsafe {
        sonix_ffi::stb::stbi_write_jpg_to_func(
            sink,
            &mut out as *mut Vec<u8> as *mut c_void,
            w,
            h,
            3,
            rgb.as_ptr().cast(),
            quality,
        )
    };
    (ok != 0 && !out.is_empty()).then_some(out)
}

/// The progressive-JPEG decode that stays C (stb's internals).
pub fn jpeg_planes_decode(data: &[u8], box_: i32, budget: usize) -> Option<(Vec<u8>, i32, i32)> {
    let (mut w, mut h) = (0, 0);
    let p = unsafe {
        sonix_ffi::stb::jpeg_planes_decode(data.as_ptr(), data.len(), box_, budget, &mut w, &mut h, std::ptr::null_mut())
    };
    if p.is_null() {
        return None;
    }
    let v = unsafe { std::slice::from_raw_parts(p, (w * h * 3) as usize) }.to_vec();
    unsafe { libc::free(p.cast()) };
    Some((v, w, h))
}

/// A JPEG or PNG decoded small: TJpgDec, else the plane decode, else the PNG
/// streamer. (rgb, w, h).
pub fn decode_small(data: &[u8], box_: i32) -> Option<(Vec<u8>, i32, i32)> {
    if data.len() < 4 {
        return None;
    }
    if data[0] == 0xFF && data[1] == 0xD8 {
        // Half the wanted side: TJpgDec keeps the short side at twice it.
        jpeg_scaled::decode(data, box_ / 2)
            .map(|(v, w, h, _, _)| (v, w, h))
            .or_else(|| jpeg_planes_decode(data, box_, PLANES_BUDGET_BYTES))
    } else if data[0] == 0x89 && data[1] == b'P' {
        png_scaled::decode(data, box_)
    } else {
        None
    }
}

/// A cover above 160 KB re-encoded at most `max_side` long; None when the
/// original should go as it is (small, unreadable, or not made smaller).
pub fn shrink_to_jpeg(data: &[u8], max_side: i32, quality: i32) -> Option<Vec<u8>> {
    if data.len() < 4 || max_side < 16 || data.len() <= SMALL_ENOUGH_BYTES {
        return None;
    }
    let (mut rgb, mut w, mut h) = decode_small(data, max_side)?;
    if w <= 0 || h <= 0 {
        return None;
    }
    let longest = w.max(h);
    if longest > max_side {
        let dw = ((w as i64 * max_side as i64 / longest as i64) as i32).max(1);
        let dh = ((h as i64 * max_side as i64 / longest as i64) as i32).max(1);
        rgb = shrink_rgb(&rgb, w as usize, h as usize, dw as usize, dh as usize);
        (w, h) = (dw, dh);
    }
    encode_jpeg(&rgb, w, h, quality).filter(|out| out.len() < data.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shrink_averages() {
        // 2x2 -> 1x1
        let src = [0, 0, 0, 100, 100, 100, 200, 200, 200, 100, 100, 100];
        assert_eq!(shrink_rgb(&src, 2, 2, 1, 1), [100, 100, 100]);
        let jpg = encode_jpeg(&[255u8; 16 * 16 * 3], 16, 16, 90).unwrap();
        assert_eq!(&jpg[..2], &[0xFF, 0xD8]);
        let (rgb, w, h, sw, sh) = jpeg_scaled::decode(&jpg, 8).unwrap();
        assert_eq!((w, h, sw, sh), (16, 16, 16, 16));
        // A box of 4 still leaves two source pixels per pixel at half size.
        assert_eq!(jpeg_scaled::decode(&jpg, 4).unwrap().1, 8);
        assert!(rgb.iter().all(|&b| b > 245));
    }
}
