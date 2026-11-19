//! `src/system/image`: the player's own image code around the vendored
//! decoders (TJpgDec, miniz's inflate, stb), which stay C in sonix-ffi.

#[cfg(unix)]
pub mod art_shrink;
#[cfg(unix)]
pub mod jpeg_scaled;
#[cfg(unix)]
pub mod png_scaled;
pub mod png_write;
