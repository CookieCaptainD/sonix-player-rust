//! `src/system/decode`. The third-party decoders (dr_flac, dr_mp3, stb_vorbis,
//! ALAC, APE, opusfile, wavpack) stay C in sonix-ffi; the code around them is
//! ported here.

pub mod aacdec;
#[cfg(unix)]
pub mod alacdec;
#[cfg(unix)]
pub mod apedec;
pub mod dsd;
pub mod growfile;
pub mod mp4;
#[cfg(unix)]
pub mod opusdec;
pub mod sndfile;
#[cfg(unix)]
pub mod wavpackdec;
