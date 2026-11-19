//! `src/system/image/jpeg_scaled.c`: a baseline JPEG decoded by TJpgDec at
//! 1/1, 1/2, 1/4 or 1/8 straight into RGB888 -- the reduction chosen so the
//! caller's resampler still has two source pixels per destination pixel,
//! and the output's short side stays at or below 1024 where that allows.

use sonix_ffi::tjpgd::*;

/// The strongest reduction that keeps the short side at least 2*min_box,
/// then more while above the 1024 ceiling and still at least min_box.
pub fn scale_for(short_side: i32, min_box: i32) -> u32 {
    let min_box = min_box.max(1);
    let mut scale = 0;
    while scale < 3 && short_side >> (scale + 1) >= min_box * 2 {
        scale += 1;
    }
    while scale < 3 && short_side >> scale > 1024 && short_side >> (scale + 1) >= min_box {
        scale += 1;
    }
    scale
}

/// (rgb, out_w, out_h, src_w, src_h), or None for a progressive, broken or
/// non-JPEG file (the caller falls back).
pub fn decode(data: &[u8], min_box: i32) -> Option<(Vec<u8>, i32, i32, i32, i32)> {
    if data.is_empty() {
        return None;
    }
    let (mut w, mut h) = (0, 0);
    let handle = unsafe { sonix_jpeg_open(data.as_ptr(), data.len(), &mut w, &mut h) };
    if handle.is_null() {
        return None;
    }
    let scale = scale_for(w.min(h), min_box);
    let (ow, oh) = (w >> scale, h >> scale);
    let mut out = vec![0u8; (ow.max(0) * oh.max(0) * 3) as usize];
    let ok = ow >= 1 && oh >= 1 && unsafe { sonix_jpeg_decode(handle, scale as i32, out.as_mut_ptr(), ow, oh) } != 0;
    unsafe { sonix_jpeg_close(handle) };
    ok.then_some((out, ow, oh, w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reductions() {
        assert_eq!(scale_for(3000, 240), 2); // 750 >= 480, 375 < 480
        assert_eq!(scale_for(600, 300), 0);
        assert_eq!(scale_for(8000, 100), 3);
        // The ceiling: 4000/2 = 2000 > 1024 and 1000 >= 900 -> one more.
        assert_eq!(scale_for(4000, 900), 2);
    }
}
