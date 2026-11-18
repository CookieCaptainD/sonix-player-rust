//! `src/system/decode/sndfile.c`: AIFF and CAF through the firmware's own
//! libsndfile, opened at run time and simply absent where it is missing.
//!
//! Only `.aif .aiff .aifc .caf` are claimed: libsndfile reads Wave64, RF64
//! and Sun/NeXT too, but every extra extension costs a scan in every folder.
//! WAV is played by the audio code itself; ALAC inside an .m4a by alacdec
//! (libsndfile decodes ALAC only in a CAF and exports no symbol for it).

use crate::core::dynlib::DynLib;
use crate::core::utils::has_extension;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::{Mutex, OnceLock};

// The slice of libsndfile's interface used here, restated so nothing has to be
// installed to build. SF_INFO is described in full because libsndfile writes
// into it; its six fields have been these, in this order, since 1.0.0 (the
// device carries 1.2.2).
#[repr(C)]
#[derive(Default)]
struct SfInfo {
    frames: i64,
    samplerate: c_int,
    channels: c_int,
    format: c_int,
    sections: c_int,
    seekable: c_int,
}

const SFM_READ: c_int = 0x10;
const SF_FORMAT_SUBMASK: c_int = 0xFFFF;
const SEEK_SET: c_int = 0;

struct Api {
    open: unsafe extern "C" fn(*const c_char, c_int, *mut SfInfo) -> *mut c_void,
    close: unsafe extern "C" fn(*mut c_void) -> c_int,
    readf_short: unsafe extern "C" fn(*mut c_void, *mut i16, i64) -> i64,
    readf_int: unsafe extern "C" fn(*mut c_void, *mut i32, i64) -> i64,
    seek: unsafe extern "C" fn(*mut c_void, i64, c_int) -> i64,
    strerror: unsafe extern "C" fn(*mut c_void) -> *const c_char,
}

static API: OnceLock<Option<Api>> = OnceLock::new();
static LAST_ERROR: Mutex<String> = Mutex::new(String::new());

fn set_error(msg: String) {
    *LAST_ERROR.lock().unwrap_or_else(|e| e.into_inner()) = msg;
}

fn load() -> Result<Api, String> {
    let lib = DynLib::open(&["libsndfile.so.1", "libsndfile.so"]).map_err(|e| format!("libsndfile not found: {e}"))?;
    unsafe {
        Ok(Api {
            open: lib.sym("sf_open")?,
            close: lib.sym("sf_close")?,
            readf_short: lib.sym("sf_readf_short")?,
            readf_int: lib.sym("sf_readf_int")?,
            seek: lib.sym("sf_seek")?,
            strerror: lib.sym("sf_strerror")?,
        })
    }
}

fn api() -> Option<&'static Api> {
    API.get_or_init(|| match load() {
        Ok(api) => {
            crate::log_info!("sndfile: libsndfile available (AIFF, CAF)");
            Some(api)
        }
        Err(e) => {
            set_error(e);
            None
        }
    })
    .as_ref()
}

/// True when the library was found. The first call loads it.
pub fn available() -> bool {
    api().is_some()
}

/// Why it is not available, for the log.
pub fn last_error() -> String {
    let e = LAST_ERROR.lock().unwrap_or_else(|e| e.into_inner());
    if e.is_empty() {
        "no error".into()
    } else {
        e.clone()
    }
}

/// Whether this extension is one handed to libsndfile.
pub fn handles(path: &str) -> bool {
    [".aif", ".aiff", ".aifc", ".caf"].iter().any(|e| has_extension(path, e))
}

/// What the file really holds, so a 24-bit AIFF plays as hi-res rather than
/// squeezed into sixteen. Floating point counts as 32; a compressed subformat
/// (ALAC in a CAF, ADPCM, GSM) decodes cleanly to 16.
fn bits_of(format: c_int) -> u32 {
    match format & SF_FORMAT_SUBMASK {
        0x0001 | 0x0005 | 0x0002 => 16, // PCM_S8, PCM_U8, PCM_16
        0x0003 => 24,                   // PCM_24
        0x0004 | 0x0006 | 0x0007 => 32, // PCM_32, FLOAT, DOUBLE
        _ => 16,
    }
}

/// An open AIFF/CAF file.
pub struct SndFile {
    api: &'static Api,
    handle: *mut c_void,
    channels: u32,
    sample_rate: u32,
    bits: u32,
    frames: u64,
}

// One decoder thread at a time owns it.
unsafe impl Send for SndFile {}

impl SndFile {
    pub fn open(path: &str) -> Option<SndFile> {
        let api = api()?;
        let c = CString::new(path).ok()?;
        let mut info = SfInfo::default();
        let handle = unsafe { (api.open)(c.as_ptr(), SFM_READ, &mut info) };
        if handle.is_null() {
            let why = unsafe { CStr::from_ptr((api.strerror)(std::ptr::null_mut())) };
            crate::log_err!("sndfile: {path} does not open: {}", why.to_string_lossy());
            return None;
        }
        if !(1..=8).contains(&info.channels) || info.samplerate <= 0 {
            unsafe { (api.close)(handle) };
            return None;
        }
        let s = SndFile {
            api,
            handle,
            channels: info.channels as u32,
            sample_rate: info.samplerate as u32,
            bits: bits_of(info.format),
            frames: info.frames.max(0) as u64,
        };
        crate::log_info!(
            "sndfile: {path} -- {} Hz, {} ch, {} bit, {} frame",
            s.sample_rate,
            s.channels,
            s.bits,
            s.frames
        );
        Some(s)
    }

    pub fn channels(&self) -> u32 {
        self.channels
    }
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
    /// 16, 24 or 32: what the file holds.
    pub fn bits(&self) -> u32 {
        self.bits
    }
    pub fn total_frames(&self) -> u64 {
        self.frames
    }

    /// Interleaved frames into `out` (as many as fit); returns frames read.
    pub fn read_s16(&mut self, out: &mut [i16]) -> u64 {
        let frames = (out.len() / self.channels as usize) as i64;
        if frames == 0 {
            return 0;
        }
        let got = unsafe { (self.api.readf_short)(self.handle, out.as_mut_ptr(), frames) };
        got.max(0) as u64
    }

    /// Left-justified 32-bit frames: libsndfile's contract is that the sample
    /// fills the top of the int, so a 24-bit AIFF reaches the DAC with all 24
    /// bits, as every other decoder here delivers.
    pub fn read_s32(&mut self, out: &mut [i32]) -> u64 {
        let frames = (out.len() / self.channels as usize) as i64;
        if frames == 0 {
            return 0;
        }
        let got = unsafe { (self.api.readf_int)(self.handle, out.as_mut_ptr(), frames) };
        got.max(0) as u64
    }

    pub fn seek(&mut self, frame: u64) -> bool {
        unsafe { (self.api.seek)(self.handle, frame as i64, SEEK_SET) >= 0 }
    }
}

impl Drop for SndFile {
    fn drop(&mut self) {
        unsafe { (self.api.close)(self.handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_aiff_and_caf_only() {
        for p in ["a.aif", "b.AIFF", "c.aifc", "d.Caf"] {
            assert!(handles(p), "{p}");
        }
        for p in ["a.wav", "b.w64", "c.aiff.txt", "caf"] {
            assert!(!handles(p), "{p}");
        }
    }

    #[test]
    fn depth_from_the_subformat() {
        assert_eq!(bits_of(0x020002), 16); // AIFF | PCM_16
        assert_eq!(bits_of(0x020003), 24);
        assert_eq!(bits_of(0x180006), 32); // CAF | FLOAT
        assert_eq!(bits_of(0x180020), 16); // ALAC_16 and other codecs
    }

    #[test]
    fn missing_library_or_file_is_no_crash() {
        assert!(SndFile::open("/nonexistent/x.aiff").is_none());
        if !available() {
            assert!(last_error().contains("libsndfile"));
        }
    }
}
