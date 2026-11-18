//! `src/system/decode/wavpackdec.c`: WavPack (.wv), through the static
//! libwavpack in sonix-ffi (the device does not ship it).
//!
//! Lossless up to 32-bit integer and float; hybrid files with their .wvc
//! correction file picked up automatically; DSD inside WavPack decimated to
//! 24 bit by the library. Samples come out right-justified at the file's depth
//! and are shifted left for the player's 32-bit path, as dr_flac and
//! libsndfile deliver them.

use sonix_ffi::wavpack as wv;
use std::ffi::{c_char, CStr, CString};

// OPEN_WVC: a .wvc beside the .wv makes a hybrid file lossless again unasked.
// OPEN_DSD_AS_PCM: DSD decimated to 24 bit, the only form this path plays.
// OPEN_NORMALIZE: float files to +/-1.0, so the conversion is one multiply.
// No OPEN_TAGS: apedec reads tags and cover from the file, and with the flag
// the library holds the whole tag, cover included, while the file plays.
// No OPEN_2CH_MAX: it keeps reasoning in the file's channel count while
// writing fewer, and the buffer size stops being obvious.
const OPEN_FLAGS: i32 = wv::OPEN_WVC | wv::OPEN_DSD_AS_PCM | wv::OPEN_NORMALIZE;

pub struct WavpackDec {
    wpc: *mut wv::WavpackContext,
    channels: u32,
    sample_rate: u32,
    bits: u32,
    is_float: bool,
    frames: u64,
    // Only the 16-bit read needs it: the library writes int32 and nothing else.
    scratch: Vec<i32>,
}

unsafe impl Send for WavpackDec {}

/// A float sample's bit pattern in a 32-bit word, already normalised to
/// +/-1.0, to 24-bit integer: scaled and clipped, since a float can exceed
/// unity and an integer cannot.
fn float_word_to_q24(word: i32) -> i32 {
    let scaled = f32::from_bits(word as u32) * 8_388_608.0; // 2^23
    scaled.clamp(-8_388_608.0, 8_388_607.0) as i32
}

/// Right-justified at the file's depth to left-justified in 32 bits.
fn widen_in_place(buf: &mut [i32], bits: u32, is_float: bool) {
    if is_float {
        for s in buf {
            *s = float_word_to_q24(*s) << 8;
        }
        return;
    }
    if bits >= 32 {
        return;
    }
    let shift = 32 - bits;
    for s in buf {
        *s = ((*s as u32) << shift) as i32;
    }
}

/// To 16 bit from right-justified at `bits`.
fn narrow(src: &[i32], out: &mut [i16], bits: u32, is_float: bool) {
    if is_float {
        for (o, &s) in out.iter_mut().zip(src) {
            *o = (float_word_to_q24(s) >> 8) as i16;
        }
    } else if bits >= 16 {
        let shift = bits - 16;
        for (o, &s) in out.iter_mut().zip(src) {
            *o = (s >> shift) as i16;
        }
    } else {
        let shift = 16 - bits;
        for (o, &s) in out.iter_mut().zip(src) {
            *o = (s << shift) as i16;
        }
    }
}

impl WavpackDec {
    /// `None` when the file cannot be opened; the reason goes to the log.
    pub fn open(path: &str) -> Option<WavpackDec> {
        let c = CString::new(path).ok()?;
        let mut err = [0 as c_char; 80];
        let wpc = unsafe { wv::WavpackOpenFileInput(c.as_ptr(), err.as_mut_ptr(), OPEN_FLAGS, 0) };
        if wpc.is_null() {
            let why = unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy();
            let why = if why.is_empty() { "no reason given".into() } else { why };
            crate::log_err!("wavpack: {path} does not open: {why}");
            return None;
        }
        let (channels, rate, bits, mode, total) = unsafe {
            (
                wv::WavpackGetNumChannels(wpc),
                wv::WavpackGetSampleRate(wpc),
                wv::WavpackGetBitsPerSample(wpc),
                wv::WavpackGetMode(wpc),
                wv::WavpackGetNumSamples64(wpc),
            )
        };
        if !(1..=8).contains(&channels) || rate == 0 || !(1..=32).contains(&bits) {
            crate::log_err!("wavpack: {path} declares {channels} channels, {rate} Hz, {bits} bit -- no good");
            unsafe { wv::WavpackCloseFile(wpc) };
            return None;
        }
        let is_float = mode & wv::MODE_FLOAT != 0;
        let w = WavpackDec {
            wpc,
            channels: channels as u32,
            sample_rate: rate,
            // A float file has no integer depth; 24 is what it becomes.
            bits: if is_float { 24 } else { bits as u32 },
            is_float,
            frames: total.max(0) as u64,
            scratch: Vec::new(),
        };
        crate::log_info!(
            "wavpack: {path} -- {} Hz, {} ch, {} bit{}, {} frame",
            w.sample_rate,
            w.channels,
            w.bits,
            if is_float { " (float)" } else { "" },
            w.frames
        );
        Some(w)
    }

    pub fn channels(&self) -> u32 {
        self.channels
    }
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
    /// The file's depth, 24 for float.
    pub fn bits(&self) -> u32 {
        self.bits
    }
    pub fn total_frames(&self) -> u64 {
        self.frames
    }

    /// Interleaved frames, left-justified in 32 bits: decoded straight into
    /// `out` (the library writes channels * frames words) and widened there.
    pub fn read_s32(&mut self, out: &mut [i32]) -> u64 {
        let frames = out.len() / self.channels as usize;
        if frames == 0 {
            return 0;
        }
        let got = unsafe { wv::WavpackUnpackSamples(self.wpc, out.as_mut_ptr(), frames as u32) } as usize;
        widen_in_place(&mut out[..got * self.channels as usize], self.bits, self.is_float);
        got as u64
    }

    /// Interleaved 16-bit frames.
    pub fn read_s16(&mut self, out: &mut [i16]) -> u64 {
        let frames = out.len() / self.channels as usize;
        if frames == 0 {
            return 0;
        }
        let words = frames * self.channels as usize;
        if self.scratch.len() < words {
            self.scratch.resize(words, 0);
        }
        let got = unsafe { wv::WavpackUnpackSamples(self.wpc, self.scratch.as_mut_ptr(), frames as u32) } as usize;
        let count = got * self.channels as usize;
        narrow(&self.scratch[..count], &mut out[..count], self.bits, self.is_float);
        got as u64
    }

    pub fn seek(&mut self, frame: u64) -> bool {
        unsafe { wv::WavpackSeekSample64(self.wpc, frame as i64) != 0 }
    }
}

impl Drop for WavpackDec {
    fn drop(&mut self) {
        unsafe { wv::WavpackCloseFile(self.wpc) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_conversion_scales_and_clips() {
        let w = |f: f32| f.to_bits() as i32;
        assert_eq!(float_word_to_q24(w(0.5)), 4_194_304);
        assert_eq!(float_word_to_q24(w(-1.0)), -8_388_608);
        assert_eq!(float_word_to_q24(w(1.0)), 8_388_607);
        assert_eq!(float_word_to_q24(w(3.0)), 8_388_607);
    }

    #[test]
    fn widening_and_narrowing() {
        let mut b = [-1, 0x7FFFFF, 1];
        widen_in_place(&mut b, 24, false);
        assert_eq!(b, [-256, 0x7FFFFF00, 256]);
        let mut b = [5];
        widen_in_place(&mut b, 32, false);
        assert_eq!(b, [5]);

        let mut o = [0i16; 2];
        narrow(&[0x123456, -0x123456], &mut o, 24, false);
        assert_eq!(o, [0x1234, -0x1235]);
        narrow(&[0x12, -1], &mut o, 8, false);
        assert_eq!(o, [0x1200, -256]);
        narrow(&[0.5f32.to_bits() as i32, 0], &mut o, 24, true);
        assert_eq!(o, [0x4000, 0]);
    }

    #[test]
    fn garbage_does_not_open() {
        let p = std::env::temp_dir().join(format!("sonix-wv-{}.wv", std::process::id()));
        std::fs::write(&p, b"definitely not wavpack").unwrap();
        assert!(WavpackDec::open(p.to_str().unwrap()).is_none());
        std::fs::remove_file(&p).unwrap();
        assert!(WavpackDec::open("/nonexistent/x.wv").is_none());
    }
}
