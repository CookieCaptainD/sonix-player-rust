//! `src/system/image/png_scaled.c`: a PNG decoded straight to a small RGB888
//! image, one scanline at a time through miniz's streaming inflate and box
//! averaged as it goes -- never the full-size picture. 8-bit, non-interlaced
//! only; anything else is rare enough to leave to stb.

use sonix_ffi::tinfl_stream::*;

struct Info<'a> {
    width: usize,
    height: usize,
    color_type: u8,
    /// Bytes per pixel in the raw scanline (a palette index is 1).
    channels: usize,
    palette: &'a [u8],
}

fn be32(p: &[u8]) -> usize {
    u32::from_be_bytes([p[0], p[1], p[2], p[3]]) as usize
}

fn paeth(a: i32, b: i32, c: i32) -> i32 {
    let p = a + b - c;
    let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// The row consumer: unfilters, expands to RGB, folds into the box
/// accumulators, and emits one output row per k source rows.
struct Stream<'a> {
    info: Info<'a>,
    k: usize,
    out_w: usize,
    out_h: usize,
    prev: Vec<u8>,
    acc: Vec<u32>,
    rows_in_acc: usize,
    src_row: usize,
    out_row: usize,
    out: Vec<u8>,
}

impl Stream<'_> {
    fn accumulate(&mut self, line: &[u8]) {
        let pal = self.info.palette;
        for x in 0..self.info.width {
            let ox = x / self.k;
            if ox >= self.out_w {
                break;
            }
            let (r, g, b) = match self.info.color_type {
                0 => (line[x], line[x], line[x]),
                2 => (line[x * 3], line[x * 3 + 1], line[x * 3 + 2]),
                3 => {
                    let i = if (line[x] as usize) < pal.len() / 3 { line[x] as usize } else { 0 };
                    (pal[i * 3], pal[i * 3 + 1], pal[i * 3 + 2])
                }
                4 => (line[x * 2], line[x * 2], line[x * 2]), // alpha dropped: covers are opaque
                _ => (line[x * 4], line[x * 4 + 1], line[x * 4 + 2]),
            };
            let a = &mut self.acc[ox * 3..ox * 3 + 3];
            a[0] += r as u32;
            a[1] += g as u32;
            a[2] += b as u32;
        }
    }

    fn flush_band(&mut self) {
        if self.out_row >= self.out_h || self.rows_in_acc == 0 {
            return;
        }
        let row = self.out_row * self.out_w * 3;
        for ox in 0..self.out_w {
            // The right edge may cover fewer than k columns: counted for real.
            let cols = if (ox + 1) * self.k > self.info.width { self.info.width - ox * self.k } else { self.k };
            let div = (cols * self.rows_in_acc) as u32;
            for c in 0..3 {
                self.out[row + ox * 3 + c] = (self.acc[ox * 3 + c] / div) as u8;
            }
        }
        self.acc.fill(0);
        self.rows_in_acc = 0;
        self.out_row += 1;
    }

    fn scanline(&mut self, filter: u8, data: &mut [u8]) {
        let bpp = self.info.channels;
        let n = data.len();
        match filter {
            1 => (bpp..n).for_each(|i| data[i] = data[i].wrapping_add(data[i - bpp])),
            2 => (0..n).for_each(|i| data[i] = data[i].wrapping_add(self.prev[i])),
            3 => (0..n).for_each(|i| {
                let left = if i >= bpp { data[i - bpp] as u32 } else { 0 };
                data[i] = data[i].wrapping_add(((left + self.prev[i] as u32) >> 1) as u8);
            }),
            4 => (0..n).for_each(|i| {
                let left = if i >= bpp { data[i - bpp] as i32 } else { 0 };
                let up_left = if i >= bpp { self.prev[i - bpp] as i32 } else { 0 };
                data[i] = data[i].wrapping_add(paeth(left, self.prev[i] as i32, up_left) as u8);
            }),
            _ => {} // 0, or corrupt: the row just looks wrong
        }
        self.accumulate(data);
        self.prev.copy_from_slice(data);
        self.rows_in_acc += 1;
        self.src_row += 1;
        if self.rows_in_acc == self.k || self.src_row == self.info.height {
            self.flush_band();
        }
    }
}

struct Inflator(*mut std::ffi::c_void);

impl Drop for Inflator {
    fn drop(&mut self) {
        unsafe { sonix_tinfl_free(self.0) };
    }
}

/// Decodes `data` shrunk by a whole factor so the short side stays at least
/// `min_box` (and the output's short side at most 1024 where that allows).
/// (rgb, width, height), or None.
pub fn decode(data: &[u8], min_box: i32) -> Option<(Vec<u8>, i32, i32)> {
    const MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if data.len() < 45 || data[..8] != MAGIC {
        return None;
    }
    // IHDR and PLTE; the IDATs are walked lazily during the inflate.
    let (mut ihdr, mut palette, mut have_idat) = (None, None, false);
    let mut pos = 8;
    while pos + 8 <= data.len() {
        let len = be32(&data[pos..]);
        let ty = &data[pos + 4..pos + 8];
        let body = pos + 8;
        if body + len > data.len() {
            break;
        }
        match ty {
            b"IHDR" if len >= 13 => ihdr = Some(&data[body..body + 13]),
            b"PLTE" => palette = Some(&data[body..body + len]),
            b"IDAT" => have_idat = true,
            b"IEND" => break,
            _ => {}
        }
        pos = body + len + 4;
    }
    let h = ihdr?;
    let (width, height, depth, color_type, interlace) = (be32(h), be32(&h[4..]), h[8], h[9], h[12]);
    if !have_idat || width < 1 || height < 1 || depth != 8 || interlace != 0 {
        return None;
    }
    let channels = match color_type {
        0 => 1,
        2 => 3,
        3 if palette.is_some() => 1,
        4 => 2,
        6 => 4,
        _ => return None,
    };
    let min_box = min_box.max(1) as usize;
    let short = width.min(height);
    let mut k = (short / min_box).max(1);
    // The same ceiling as the JPEG path, never below the box asked for.
    while short / k > 1024 && short / (k + 1) >= min_box / 2 {
        k += 1;
    }
    let (out_w, out_h) = (width / k, height / k);
    if out_w < 1 || out_h < 1 {
        return None;
    }
    let row_bytes = width * channels;
    let mut s = Stream {
        info: Info { width, height, color_type, channels, palette: palette.unwrap_or(&[]) },
        k,
        out_w,
        out_h,
        prev: vec![0; row_bytes],
        acc: vec![0; out_w * 3],
        rows_in_acc: 0,
        src_row: 0,
        out_row: 0,
        out: vec![0; out_w * out_h * 3],
    };
    let inflator = Inflator(unsafe { sonix_tinfl_new() });
    if inflator.0.is_null() {
        return None;
    }
    let mut window = vec![0u8; TINFL_LZ_DICT_SIZE];
    let mut row = vec![0u8; row_bytes];
    let (mut chunk_pos, mut input, mut last_chunk) = (8usize, &data[0..0], false);
    let (mut window_pos, mut line_have, mut filter, mut have_filter, mut rows_done) = (0usize, 0usize, 0u8, false, 0);
    let mut ok = true;
    while ok && rows_done < height {
        // The next IDAT when the input is drained.
        if input.is_empty() && !last_chunk {
            let mut found = None;
            while chunk_pos + 8 <= data.len() {
                let len = be32(&data[chunk_pos..]);
                let ty = &data[chunk_pos + 4..chunk_pos + 8];
                let body = chunk_pos + 8;
                if body + len > data.len() {
                    break;
                }
                chunk_pos = body + len + 4;
                if ty == b"IDAT" {
                    found = Some(&data[body..body + len]);
                    break;
                }
                if ty == b"IEND" {
                    break;
                }
            }
            match found {
                Some(c) => input = c,
                None => last_chunk = true,
            }
        }
        let mut in_bytes = input.len();
        let mut out_bytes = TINFL_LZ_DICT_SIZE - window_pos;
        let flags = if last_chunk { 0 } else { TINFL_FLAG_HAS_MORE_INPUT } | TINFL_FLAG_PARSE_ZLIB_HEADER;
        let status = unsafe {
            sonix_tinfl_decompress(
                inflator.0,
                input.as_ptr(),
                &mut in_bytes,
                window.as_mut_ptr(),
                window.as_mut_ptr().add(window_pos),
                &mut out_bytes,
                flags,
            )
        };
        input = &input[in_bytes..];
        // The fresh window bytes into scanlines.
        let mut fresh = &window[window_pos..window_pos + out_bytes];
        while !fresh.is_empty() && rows_done < height {
            if !have_filter {
                filter = fresh[0];
                fresh = &fresh[1..];
                have_filter = true;
                continue;
            }
            let take = fresh.len().min(row_bytes - line_have);
            row[line_have..line_have + take].copy_from_slice(&fresh[..take]);
            line_have += take;
            fresh = &fresh[take..];
            if line_have == row_bytes {
                s.scanline(filter, &mut row);
                line_have = 0;
                have_filter = false;
                rows_done += 1;
            }
        }
        window_pos = (window_pos + out_bytes) & (TINFL_LZ_DICT_SIZE - 1);
        if status == TINFL_STATUS_DONE {
            break;
        }
        if status < TINFL_STATUS_DONE {
            ok = false; // corrupt stream
        } else if status == TINFL_STATUS_NEEDS_MORE_INPUT && last_chunk {
            break; // truncated
        }
    }
    if rows_done < height {
        s.flush_band();
    }
    // A partial image is worse than none.
    (ok && s.out_row == s.out_h).then(|| (s.out, out_w as i32, out_h as i32))
}
