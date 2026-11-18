//! `src/system/decode/aacdec.c`: AAC through the device's own libfdk-aac.
//!
//! Not linked in: the firmware carries /usr/lib/libfdk-aac.so.2 (bluealsa uses
//! it for Bluetooth AAC), so it is opened at run time. Without it everything
//! here declines, and only .m4b books and AAC radio stop playing.

use crate::core::dynlib::DynLib;
use std::ffi::{c_int, c_uint, c_void};
use std::sync::{Mutex, OnceLock};

// The slice of libfdk-aac's interface used here. Only the handle and the error
// code cross as opaque values; CStreamInfo is read through its first three
// fields, which have led that structure since the library was released.
#[repr(C)]
struct StreamInfoHead {
    sample_rate: c_int,
    frame_size: c_int,
    channels: c_int,
}

const AAC_DEC_OK: c_int = 0x0000;
const TT_MP4_RAW: c_int = 0;
// Raw AAC with ADTS headers, as inside a radio's HLS: the configuration
// travels in the stream.
const TT_MP4_ADTS: c_int = 2;

const AAC_PCM_LIMITER_ENABLE: c_int = 0x0004;
const AAC_PCM_MIN_OUTPUT_CHANNELS: c_int = 0x0011;
const AAC_PCM_MAX_OUTPUT_CHANNELS: c_int = 0x0012;
const AAC_CONCEAL_METHOD: c_int = 0x0100;
const AAC_TPDEC_CLEAR_BUFFER: c_int = 0x0603;

type Handle = *mut c_void;

struct Api {
    open: unsafe extern "C" fn(c_int, c_uint) -> Handle,
    close: unsafe extern "C" fn(Handle),
    config_raw: unsafe extern "C" fn(Handle, *mut *mut u8, *const c_uint) -> c_int,
    fill: unsafe extern "C" fn(Handle, *mut *mut u8, *const c_uint, *mut c_uint) -> c_int,
    decode: unsafe extern "C" fn(Handle, *mut i16, c_int, c_uint) -> c_int,
    set_param: unsafe extern "C" fn(Handle, c_int, c_int) -> c_int,
    stream_info: unsafe extern "C" fn(Handle) -> *mut StreamInfoHead,
}

static API: OnceLock<Option<Api>> = OnceLock::new();
static LAST_ERROR: Mutex<String> = Mutex::new(String::new());

fn set_error(msg: impl Into<String>) {
    *LAST_ERROR.lock().unwrap_or_else(|e| e.into_inner()) = msg.into();
}

fn load() -> Result<Api, String> {
    // The device carries .so.2; the other two are for a build machine.
    let lib = DynLib::open(&["libfdk-aac.so.2", "libfdk-aac.so.1", "libfdk-aac.so"])
        .map_err(|_| "libfdk-aac not found on the device".to_string())?;
    unsafe {
        Ok(Api {
            open: lib.sym("aacDecoder_Open")?,
            close: lib.sym("aacDecoder_Close")?,
            config_raw: lib.sym("aacDecoder_ConfigRaw")?,
            fill: lib.sym("aacDecoder_Fill")?,
            decode: lib.sym("aacDecoder_DecodeFrame")?,
            set_param: lib.sym("aacDecoder_SetParam")?,
            stream_info: lib.sym("aacDecoder_GetStreamInfo")?,
        })
    }
}

fn api() -> Option<&'static Api> {
    API.get_or_init(|| match load() {
        Ok(api) => {
            crate::log_info!("aac: libfdk-aac loaded");
            Some(api)
        }
        Err(e) => {
            set_error(e);
            None
        }
    })
    .as_ref()
}

/// Whether the library could be loaded. Cheap after the first call.
pub fn available() -> bool {
    api().is_some()
}

/// Why the last open failed, for the interface to show.
pub fn last_error() -> String {
    LAST_ERROR.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// One AAC decoder.
pub struct AacDec {
    api: &'static Api,
    handle: Handle,
    channels: u32,
    sample_rate: u32,
    frame_size: u32,
}

unsafe impl Send for AacDec {}

impl AacDec {
    fn new(transport: c_int) -> Option<AacDec> {
        let api = api()?;
        let handle = unsafe { (api.open)(transport, 1) };
        if handle.is_null() {
            set_error("the AAC decoder did not open");
            return None;
        }
        Some(AacDec { api, handle, channels: 0, sample_rate: 0, frame_size: 0 })
    }

    fn set(&self, param: c_int, value: c_int) {
        unsafe { (self.api.set_param)(self.handle, param, value) };
    }

    /// A decoder configured from an AudioSpecificConfig (the `esds` payload of
    /// an MP4): raw access units, whole frames with no sync word.
    pub fn open(asc: &[u8]) -> Option<AacDec> {
        if asc.is_empty() || !available() {
            return None;
        }
        let d = AacDec::new(TT_MP4_RAW)?;
        let mut config = [0u8; 64];
        let n = asc.len().min(config.len());
        config[..n].copy_from_slice(&asc[..n]);
        let mut conf = [config.as_mut_ptr()];
        let len = [n as c_uint];
        if unsafe { (d.api.config_raw)(d.handle, conf.as_mut_ptr(), len.as_ptr()) } != AAC_DEC_OK {
            set_error("AAC configuration refused by the decoder");
            return None; // Drop closes it
        }
        // A book is spoken word through headphones: the limiter is meant for
        // broadcast material and only costs headroom here; concealment keeps a
        // damaged frame from becoming a click. Channels left alone: a mono book
        // stays mono.
        d.set(AAC_PCM_LIMITER_ENABLE, 0);
        d.set(AAC_CONCEAL_METHOD, 1);
        d.set(AAC_PCM_MIN_OUTPUT_CHANNELS, -1);
        d.set(AAC_PCM_MAX_OUTPUT_CHANNELS, -1);
        Some(d)
    }

    /// A decoder for ADTS AAC, the stream with a header in front of every
    /// frame (radio HLS). No configuration: rate, channels and profile are in
    /// every header and may change between programmes. Used with
    /// [`fill`](Self::fill)/[`pull`](Self::pull).
    pub fn open_adts() -> Option<AacDec> {
        let d = AacDec::new(TT_MP4_ADTS)?;
        // Limiter on, unlike books: radio is already compressed and pushed hard,
        // and its peaks are what the limiter is for.
        d.set(AAC_PCM_LIMITER_ENABLE, 1);
        d.set(AAC_CONCEAL_METHOD, 1);
        d.set(AAC_PCM_MIN_OUTPUT_CHANNELS, -1);
        d.set(AAC_PCM_MAX_OUTPUT_CHANNELS, -1);
        Some(d)
    }

    /// Feeds the decoder. Returns how many bytes it took (the caller drops
    /// those and presents the rest again), `None` when it refused.
    pub fn fill(&mut self, data: &[u8]) -> Option<usize> {
        if data.is_empty() {
            return Some(0);
        }
        let mut buf = [data.as_ptr() as *mut u8];
        let size = [data.len() as c_uint];
        // `valid` comes back holding what was not taken.
        let mut valid = data.len() as c_uint;
        if unsafe { (self.api.fill)(self.handle, buf.as_mut_ptr(), size.as_ptr(), &mut valid) } != AAC_DEC_OK {
            return None;
        }
        Some(data.len() - valid as usize)
    }

    /// One frame out of what is buffered into `out` (interleaved samples).
    /// 0 means "feed me more" (or a damaged frame skipped), not end of stream.
    pub fn pull(&mut self, out: &mut [i16]) -> usize {
        if out.is_empty() {
            return 0;
        }
        let err = unsafe { (self.api.decode)(self.handle, out.as_mut_ptr(), out.len() as c_int, 0) };
        if err != AAC_DEC_OK {
            // Not enough bits yet, or a concealed/dropped frame: neither stops a
            // ten-hour book.
            return 0;
        }
        let info = unsafe { (self.api.stream_info)(self.handle) };
        if info.is_null() {
            return 0;
        }
        let info = unsafe { &*info };
        if info.channels <= 0 || info.frame_size <= 0 {
            return 0;
        }
        self.channels = info.channels as u32;
        self.sample_rate = info.sample_rate.max(0) as u32;
        self.frame_size = info.frame_size as u32;
        (info.frame_size as usize).min(out.len() / info.channels as usize)
    }

    /// Decodes one access unit (empty: only drain what is buffered) into
    /// interleaved 16-bit PCM. Returns the frames written -- 0 is normal for
    /// the first frame or two after a seek -- or `None` on a hard error.
    pub fn decode(&mut self, au: &[u8], out: &mut [i16]) -> Option<usize> {
        if !au.is_empty() {
            let mut buf = [au.as_ptr() as *mut u8];
            let size = [au.len() as c_uint];
            let mut valid = au.len() as c_uint;
            if unsafe { (self.api.fill)(self.handle, buf.as_mut_ptr(), size.as_ptr(), &mut valid) } != AAC_DEC_OK {
                return None;
            }
        }
        Some(self.pull(out))
    }

    /// Drops whatever is buffered: after a seek, before feeding new frames.
    pub fn flush(&mut self) {
        self.set(AAC_TPDEC_CLEAR_BUFFER, 1);
    }

    /// What the decoder actually produces, which is not always what the
    /// container said (HE-AAC doubles the rate, parametric stereo the
    /// channels). Valid once a frame has come out.
    pub fn channels(&self) -> u32 {
        self.channels
    }
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
    /// PCM frames per access unit.
    pub fn frame_size(&self) -> u32 {
        self.frame_size
    }
}

impl Drop for AacDec {
    fn drop(&mut self) {
        unsafe { (self.api.close)(self.handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declines_without_the_library() {
        assert!(AacDec::open(&[]).is_none());
        if !available() {
            assert!(AacDec::open(&[0x12, 0x10]).is_none());
            assert!(AacDec::open_adts().is_none());
            assert!(last_error().contains("libfdk-aac"));
        }
    }
}
