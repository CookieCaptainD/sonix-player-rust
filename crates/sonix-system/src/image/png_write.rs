//! `src/system/image/png_write.c`: an RGB565 frame (a screenshot) written as
//! a PNG, one row at a time with a 32 KB IDAT buffer, so the peak stays at
//! tens of kilobytes. Compressed by the device's libz when it has one
//! (opened at run time), otherwise "stored" deflate blocks.

use crate::core::dynlib::DynLib;
use std::ffi::{c_char, c_int, c_uint, c_ulong, c_void};
use std::fs::File;
use std::io::Write;
use std::sync::OnceLock;

const IDAT_BUF: usize = 32768;

fn crc_table() -> &'static [u32; 256] {
    static T: OnceLock<[u32; 256]> = OnceLock::new();
    T.get_or_init(|| {
        std::array::from_fn(|n| {
            let mut c = n as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            c
        })
    })
}

pub fn crc32(data: &[u8], start: u32) -> u32 {
    let t = crc_table();
    !data.iter().fold(!start, |c, &b| t[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8))
}

/// zlib's z_stream, copied out (deflateInit_ checks the size).
#[repr(C)]
struct ZStream {
    next_in: *const u8,
    avail_in: c_uint,
    total_in: c_ulong,
    next_out: *mut u8,
    avail_out: c_uint,
    total_out: c_ulong,
    msg: *const c_char,
    state: *mut c_void,
    zalloc: *const c_void,
    zfree: *const c_void,
    opaque: *mut c_void,
    data_type: c_int,
    adler: c_ulong,
    reserved: c_ulong,
}

struct Zlib {
    init: unsafe extern "C" fn(*mut ZStream, c_int, *const c_char, c_int) -> c_int,
    deflate: unsafe extern "C" fn(*mut ZStream, c_int) -> c_int,
    end: unsafe extern "C" fn(*mut ZStream) -> c_int,
    _lib: DynLib,
}

// Function pointers into a library that stays loaded.
unsafe impl Send for Zlib {}
unsafe impl Sync for Zlib {}

fn zlib() -> Option<&'static Zlib> {
    static Z: OnceLock<Option<Zlib>> = OnceLock::new();
    Z.get_or_init(|| {
        let z = (|| {
            let lib = DynLib::open(&["libz.so.1", "libz.so"]).ok()?;
            Some(Zlib {
                init: unsafe { lib.sym("deflateInit_").ok()? },
                deflate: unsafe { lib.sym("deflate").ok()? },
                end: unsafe { lib.sym("deflateEnd").ok()? },
                _lib: lib,
            })
        })();
        crate::log_info!("png: compression {}", if z.is_some() { "with libz" } else { "none (uncompressed blocks)" });
        z
    })
    .as_ref()
}

fn write_chunk(f: &mut impl Write, ty: &[u8; 4], data: &[u8]) -> std::io::Result<()> {
    f.write_all(&(data.len() as u32).to_be_bytes())?;
    f.write_all(ty)?;
    f.write_all(data)?;
    f.write_all(&crc32(data, crc32(ty, 0)).to_be_bytes())
}

/// The IDAT stream: a buffer written out as a chunk every time it fills.
struct Idat<W: Write> {
    f: W,
    buf: Vec<u8>,
    ok: bool,
}

impl<W: Write> Idat<W> {
    fn put(&mut self, mut data: &[u8]) {
        while !data.is_empty() && self.ok {
            let take = data.len().min(IDAT_BUF - self.buf.len());
            self.buf.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buf.len() == IDAT_BUF {
                self.flush();
            }
        }
    }

    fn flush(&mut self) {
        if !self.buf.is_empty() && self.ok {
            self.ok = write_chunk(&mut self.f, b"IDAT", &self.buf).is_ok();
        }
        self.buf.clear();
    }
}

/// Deflate with stored blocks only (BFINAL+BTYPE 00, LEN, NLEN, bytes): no
/// compression, a valid zlib stream.
struct Stored {
    a: u32,
    b: u32,
    left: usize,
}

impl Stored {
    fn begin<W: Write>(st: &mut Idat<W>) -> Stored {
        st.put(&[0x78, 0x01]);
        Stored { a: 1, b: 0, left: 0 }
    }

    /// `remaining`: what is still to come after this piece.
    fn put<W: Write>(&mut self, st: &mut Idat<W>, mut data: &[u8], remaining: usize) {
        for &x in data {
            self.a = (self.a + x as u32) % 65521;
            self.b = (self.b + self.a) % 65521;
        }
        while !data.is_empty() {
            if self.left == 0 {
                let total = data.len() + remaining;
                let block = total.min(65535);
                let n = block as u16;
                st.put(&[(block == total) as u8, n as u8, (n >> 8) as u8, !n as u8, (!n >> 8) as u8]);
                self.left = block;
            }
            let take = data.len().min(self.left);
            st.put(&data[..take]);
            self.left -= take;
            data = &data[take..];
        }
    }

    fn end<W: Write>(&self, st: &mut Idat<W>) {
        st.put(&((self.b << 16) | self.a).to_be_bytes());
    }
}

/// From 5/6 bits to 8 by replicating the high bits: white stays 255.
fn expand_row(src: &[u16], row: &mut Vec<u8>) {
    row.clear();
    row.push(0); // filter: none (a flat screenshot gains nothing from the others)
    for &v in src {
        let (r, g, b) = ((v >> 11) & 0x1F, (v >> 5) & 0x3F, v & 0x1F);
        row.extend_from_slice(&[(r << 3 | r >> 2) as u8, (g << 2 | g >> 4) as u8, (b << 3 | b >> 2) as u8]);
    }
}

fn encode<W: Write>(f: W, pixels: &[u16], width: usize, height: usize, use_zlib: bool) -> Option<W> {
    let mut st = Idat { f, buf: Vec::with_capacity(IDAT_BUF), ok: true };
    let mut ihdr = [0u8; 13];
    ihdr[..4].copy_from_slice(&(width as u32).to_be_bytes());
    ihdr[4..8].copy_from_slice(&(height as u32).to_be_bytes());
    ihdr[8] = 8; // bits per channel
    ihdr[9] = 2; // truecolour, no alpha
    st.ok = st.f.write_all(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]).is_ok()
        && write_chunk(&mut st.f, b"IHDR", &ihdr).is_ok();
    let stride = 1 + width * 3;
    let raw_len = stride * height;
    let mut row = Vec::with_capacity(stride);
    let z = if use_zlib { zlib() } else { None };
    let mut zs: ZStream = unsafe { std::mem::zeroed() };
    // Level 6: on flat interface tints a few per cent; 9 costs seconds more.
    let z = z.filter(|z| {
        let ok = unsafe { (z.init)(&mut zs, 6, c"1.2.11".as_ptr(), std::mem::size_of::<ZStream>() as c_int) } == 0;
        if !ok {
            crate::log_err!("png: deflateInit failed; falling back to uncompressed blocks");
        }
        ok
    });
    let mut stored = z.is_none().then(|| Stored::begin(&mut st));
    let mut packed = vec![0u8; IDAT_BUF];
    for y in 0..height {
        if !st.ok {
            break;
        }
        expand_row(&pixels[y * width..(y + 1) * width], &mut row);
        if let Some(s) = stored.as_mut() {
            s.put(&mut st, &row, raw_len - (y + 1) * stride);
            continue;
        }
        let z = z.unwrap();
        zs.next_in = row.as_ptr();
        zs.avail_in = row.len() as c_uint;
        while zs.avail_in > 0 && st.ok {
            zs.next_out = packed.as_mut_ptr();
            zs.avail_out = IDAT_BUF as c_uint;
            if unsafe { (z.deflate)(&mut zs, 0) } != 0 {
                st.ok = false;
                break;
            }
            st.put(&packed[..IDAT_BUF - zs.avail_out as usize]);
        }
    }
    match (&stored, z) {
        (Some(s), _) => s.end(&mut st),
        (None, Some(z)) => {
            // Keep asking until zlib says it has finished.
            let mut rc = 0;
            while rc != 1 && st.ok {
                zs.next_in = std::ptr::null();
                zs.avail_in = 0;
                zs.next_out = packed.as_mut_ptr();
                zs.avail_out = IDAT_BUF as c_uint;
                rc = unsafe { (z.deflate)(&mut zs, 4) };
                if rc != 0 && rc != 1 {
                    st.ok = false;
                }
                st.put(&packed[..IDAT_BUF - zs.avail_out as usize]);
            }
            unsafe { (z.end)(&mut zs) };
        }
        _ => {}
    }
    st.flush();
    (st.ok && write_chunk(&mut st.f, b"IEND", &[]).is_ok()).then_some(st.f)
}

/// Writes `pixels` (RGB565, width x height) to `path`; a failed file is
/// removed.
pub fn write_rgb565(path: &str, pixels: &[u16], width: usize, height: usize) -> bool {
    if width == 0 || height == 0 || pixels.len() < width * height {
        return false;
    }
    let f = match File::create(path) {
        Ok(f) => f,
        Err(e) => {
            crate::log_err!("png: {path} does not open for writing: {e}");
            return false;
        }
    };
    let ok = encode(std::io::BufWriter::new(f), pixels, width, height, true)
        .is_some_and(|mut w| w.flush().is_ok() && w.into_inner().is_ok_and(|f| f.sync_all().is_ok() || true));
    if !ok {
        crate::log_err!("png: writing {path} failed");
        let _ = std::fs::remove_file(path);
    }
    ok
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn stored_png_round_trip() {
        let (w, h) = (40usize, 30usize);
        let px: Vec<u16> = (0..w * h).map(|i| if i % 2 == 0 { 0xFFFF } else { 0xF800 }).collect();
        let png = encode(Vec::new(), &px, w, h, false).unwrap();
        assert_eq!(crc32(b"IEND", 0), 0xAE42_6082);
        // The box is the short side: factor 1, every pixel back as written.
        let (rgb, ow, oh) = super::super::png_scaled::decode(&png, 30).unwrap();
        assert_eq!((ow, oh), (40, 30));
        assert_eq!(&rgb[..6], &[255, 255, 255, 255, 0, 0]);
        // A box of 15: 2x2 averages of white and red.
        let (rgb, ow, _) = super::super::png_scaled::decode(&png, 15).unwrap();
        assert_eq!((ow, &rgb[..3]), (20, &[255u8, 127, 127][..]));
    }
}
