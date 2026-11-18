//! `src/system/core`.

pub mod base64;
pub mod config;
pub mod crumb;
pub mod dynlib;
pub mod json;
pub mod lang;
pub mod logging;
pub mod md5;
pub mod mem;
pub mod respath;
pub mod sha1;
pub mod sha256;
pub mod thread;
pub mod utils;

/// Lower-case hex, as the C `*_hex` functions write it.
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(DIGITS[(b >> 4) as usize] as char);
        s.push(DIGITS[(b & 15) as usize] as char);
    }
    s
}
