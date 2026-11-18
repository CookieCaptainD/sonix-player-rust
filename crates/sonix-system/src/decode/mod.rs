//! `src/system/decode`. The third-party decoders (dr_flac, dr_mp3, stb_vorbis,
//! ALAC, APE, opusfile, wavpack) stay C in sonix-ffi; the code around them is
//! ported here. The modules over sonix-ffi are Linux-only (`cfg(unix)`).

pub mod aacdec;
#[cfg(unix)]
pub mod adts;
#[cfg(unix)]
pub mod alacdec;
#[cfg(unix)]
pub mod apedec;
#[cfg(unix)]
pub mod decoder;
pub mod dsd;
pub mod format;
pub mod growfile;
#[cfg(unix)]
mod mp3index;
pub mod mp4;
#[cfg(unix)]
pub mod opusdec;
pub mod sndfile;
#[cfg(unix)]
pub mod wavpackdec;

#[cfg(unix)]
pub use decoder::Decoder;
pub use format::{detect, Format};
