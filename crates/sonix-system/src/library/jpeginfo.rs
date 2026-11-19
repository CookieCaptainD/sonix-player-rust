//! `src/system/library/jpeginfo.c`: a JPEG's size and whether it is
//! progressive, from the frame header alone -- near the front of every file,
//! so the first 8 KB are read and nothing is decoded.

use std::io::Read;

const JPEG_HEAD_BYTES: u64 = 8192;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JpegInfo {
    pub width: i32,
    pub height: i32,
    /// SOF2 and relatives: the scaled decoder refuses these.
    pub progressive: bool,
}

/// SOFn, except DHT (C4), JPG (C8) and DAC (CC).
fn is_frame_marker(m: u8) -> bool {
    (0xC0..=0xCF).contains(&m) && !matches!(m, 0xC4 | 0xC8 | 0xCC)
}

pub fn parse(data: &[u8]) -> Option<JpegInfo> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None; // no SOI
    }
    let mut i = 2;
    while i + 1 < data.len() {
        if data[i] != 0xFF {
            return None; // out of step with the segments
        }
        // Any number of fill bytes may precede the marker.
        while i < data.len() && data[i] == 0xFF {
            i += 1;
        }
        let marker = *data.get(i)?;
        i += 1;
        // Standalone markers carry no length.
        if marker == 0x01 || (0xD0..=0xD9).contains(&marker) {
            continue;
        }
        if marker == 0xDA {
            return None; // the scan begins without a frame header
        }
        if i + 1 >= data.len() {
            return None;
        }
        let length = (data[i] as usize) << 8 | data[i + 1] as usize;
        if length < 2 {
            return None;
        }
        if is_frame_marker(marker) {
            // length(2), precision(1), height(2), width(2)
            if length < 7 || i + 6 >= data.len() {
                return None;
            }
            let info = JpegInfo {
                height: (data[i + 3] as i32) << 8 | data[i + 4] as i32,
                width: (data[i + 5] as i32) << 8 | data[i + 6] as i32,
                progressive: matches!(marker, 0xC2 | 0xC6 | 0xCA | 0xCE),
            };
            return (info.width > 0 && info.height > 0).then_some(info);
        }
        i += length; // the length counts itself
    }
    None
}

pub fn read(path: &str) -> Option<JpegInfo> {
    if path.is_empty() {
        return None;
    }
    let mut head = Vec::with_capacity(JPEG_HEAD_BYTES as usize);
    std::fs::File::open(path).ok()?.take(JPEG_HEAD_BYTES).read_to_end(&mut head).ok()?;
    parse(&head)
}

/// .jpg or .jpeg, any case.
pub fn has_extension(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, e)| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers() {
        // SOI, an APP0 of 4 bytes, fill bytes, SOF2 640x480.
        let jpg = [
            0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, 0xFF, 0xFF, 0xC2, 0x00, 0x0B, 0x08, 0x01, 0xE0, 0x02, 0x80,
            0x03,
        ];
        assert_eq!(parse(&jpg), Some(JpegInfo { width: 640, height: 480, progressive: true }));
        let mut base = jpg;
        base[10] = 0xC0;
        assert!(!parse(&base).unwrap().progressive);
        assert_eq!(parse(&[0xFF, 0xD8, 0xFF, 0xDA, 0, 2]), None);
        assert!(has_extension("A.JPEG") && has_extension("b.jpg") && !has_extension("c.png") && !has_extension("jpg"));
    }
}
