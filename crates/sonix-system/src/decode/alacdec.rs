//! `src/system/decode/alacdec.c`: ALAC (Apple Lossless) inside a .m4a.
//!
//! The container is the one audiobooks use and mp4 already reads; only the
//! sample entry says AAC or ALAC. So there is no demuxer here, only the
//! decoder (David Hammerton's, C, in sonix-ffi), fed one access unit at a time.
//!
//! 16 and 24 bit, mono and stereo. A 20- or 32-bit file, or more than two
//! channels, is rejected at open with a log line instead of producing silence.

use sonix_ffi::alac;
use std::ffi::{c_char, c_int};

/// Exact length of ALACSpecificConfig, big-endian.
pub const COOKIE_SIZE: usize = 24;

/// alac.c reads bits without knowing where the access unit ends, so the unit
/// is copied into a buffer with this much zero padding behind it: an overrun
/// reads zeros instead of someone else's memory.
const INPUT_SLACK: usize = 4096;

pub struct AlacDec {
    alac: *mut alac::alac_file,
    channels: u32,
    sample_rate: u32,
    bits: u32,
    frame_samples: u32, // frameLength: maximum samples per access unit
    input: Vec<u8>,     // access unit + zero padding
    raw: Vec<u8>,       // raw decoder output, packed 16 or 24 bit
}

unsafe impl Send for AlacDec {}

fn be32(p: &[u8]) -> u32 {
    u32::from_be_bytes(p[..4].try_into().unwrap())
}

impl AlacDec {
    /// `cookie` is the body of the sample entry's `alac` box without its four
    /// version and flag bytes: the ALACSpecificConfig. `None` when unusable.
    pub fn open(cookie: &[u8]) -> Option<AlacDec> {
        if cookie.len() < COOKIE_SIZE {
            crate::log_err!("alac: configuration missing or too short ({} bytes)", cookie.len());
            return None;
        }
        // ALACSpecificConfig, big-endian:
        //   0..3  frameLength      8      kb
        //   4     compatVersion    9      numChannels
        //   5     bitDepth        10..11  maxRun
        //   6     pb              12..15  maxFrameBytes
        //   7     mb              16..19  avgBitRate      20..23 sampleRate
        let frame_length = be32(cookie);
        let bits = cookie[5] as u32;
        let channels = cookie[9] as u32;
        let sample_rate = be32(&cookie[20..]);

        if bits != 16 && bits != 24 {
            crate::log_err!("alac: {bits} bit not supported (16 and 24 only)");
            return None;
        }
        if !(1..=2).contains(&channels) {
            crate::log_err!("alac: {channels} channels not supported (mono and stereo only)");
            return None;
        }
        if frame_length == 0 || frame_length > 65536 || sample_rate == 0 {
            crate::log_err!("alac: implausible configuration (frameLength {frame_length}, {sample_rate} Hz)");
            return None;
        }

        let a = unsafe { alac::create_alac(bits as c_int, channels as c_int) };
        if a.is_null() {
            return None;
        }
        // alac_set_info() expects 24 bytes of QuickTime headers it skips without
        // looking, then the config. A u32 array: it reads 32- and 16-bit
        // integers straight off the pointer, and on MIPS an unaligned read is
        // not merely slow.
        let mut buf = [0u32; (24 + COOKIE_SIZE) / 4];
        unsafe {
            let bytes = buf.as_mut_ptr() as *mut u8;
            std::ptr::copy_nonoverlapping(cookie.as_ptr(), bytes.add(24), COOKIE_SIZE);
            alac::alac_set_info(a, bytes as *mut c_char);
        }

        // (bits/8) bytes per sample per channel, at most one frameLength. A
        // compressed unit is only marginally larger than that; maxFrameBytes
        // would be the measure but not every tagger writes it, so start there
        // and grow when needed.
        let raw_capacity = frame_length as usize * channels as usize * (bits as usize / 8);
        crate::log_info!("alac: {sample_rate} Hz, {channels} ch, {bits} bit, {frame_length} samples per frame");
        Some(AlacDec {
            alac: a,
            channels,
            sample_rate,
            bits,
            frame_samples: frame_length,
            input: vec![0; raw_capacity + INPUT_SLACK],
            raw: vec![0; raw_capacity],
        })
    }

    pub fn channels(&self) -> u32 {
        self.channels
    }
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
    /// 16 or 24.
    pub fn bits(&self) -> u32 {
        self.bits
    }
    /// PCM frames per access unit, at most.
    pub fn frame_samples(&self) -> u32 {
        self.frame_samples
    }

    /// Decodes one access unit into `out` (interleaved, left-justified in 32
    /// bits like dr_flac and libsndfile, so 24-bit ALAC reaches the DAC with
    /// all its bits). Returns the frames produced, 0 when it yielded nothing.
    pub fn decode(&mut self, au: &[u8], out: &mut [i32]) -> usize {
        if au.is_empty() || out.is_empty() {
            return 0;
        }
        if au.len() + INPUT_SLACK > self.input.len() {
            self.input.resize(au.len() + INPUT_SLACK, 0);
        }
        self.input[..au.len()].copy_from_slice(au);
        self.input[au.len()..].fill(0);

        let mut raw_bytes: c_int = 0;
        unsafe {
            alac::decode_frame(self.alac, self.input.as_mut_ptr(), self.raw.as_mut_ptr().cast(), &mut raw_bytes);
        }
        let bytes_per_frame = (self.channels * self.bits / 8) as usize;
        if raw_bytes <= 0 {
            return 0;
        }
        let raw_bytes = raw_bytes as usize;
        if raw_bytes > self.raw.len() {
            // The frameLength clamp in alac.c should prevent this; if it happened
            // the decoder already wrote past the buffer, and reading would only
            // compound it.
            crate::log_err!("alac: {raw_bytes} byte frame beyond the {} expected; skipping it", self.raw.len());
            return 0;
        }
        let frames = (raw_bytes / bytes_per_frame).min(out.len() / self.channels as usize);
        let samples = frames * self.channels as usize;
        if self.bits == 16 {
            // int16 in host byte order.
            for (o, s) in out[..samples].iter_mut().zip(self.raw.chunks_exact(2)) {
                *o = (i16::from_ne_bytes([s[0], s[1]]) as i32) << 16;
            }
        } else {
            // Three bytes per sample, little-endian, as alac.c writes them;
            // shifted to the top, the sign comes along.
            for (o, s) in out[..samples].iter_mut().zip(self.raw.chunks_exact(3)) {
                *o = ((s[0] as u32 | (s[1] as u32) << 8 | (s[2] as u32) << 16) << 8) as i32;
            }
        }
        frames
    }
}

impl Drop for AlacDec {
    fn drop(&mut self) {
        // free_alac() is a local addition to alac.c (see alac/README.md).
        unsafe { alac::free_alac(self.alac) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cookie(frame_length: u32, bits: u8, channels: u8, rate: u32) -> [u8; COOKIE_SIZE] {
        let mut c = [0u8; COOKIE_SIZE];
        c[..4].copy_from_slice(&frame_length.to_be_bytes());
        c[5] = bits;
        c[6] = 40; // pb
        c[7] = 10; // mb
        c[8] = 14; // kb
        c[9] = channels;
        c[10..12].copy_from_slice(&255u16.to_be_bytes());
        c[20..24].copy_from_slice(&rate.to_be_bytes());
        c
    }

    #[test]
    fn validates_the_config() {
        assert!(AlacDec::open(&[0; 10]).is_none());
        assert!(AlacDec::open(&cookie(4096, 20, 2, 44100)).is_none());
        assert!(AlacDec::open(&cookie(4096, 16, 6, 44100)).is_none());
        assert!(AlacDec::open(&cookie(0, 16, 2, 44100)).is_none());
        let a = AlacDec::open(&cookie(4096, 24, 2, 96000)).unwrap();
        assert_eq!((a.channels(), a.sample_rate(), a.bits(), a.frame_samples()), (2, 96000, 24, 4096));
    }

    /// An ALAC frame in the "uncompressed" escape form (one 16-bit stereo
    /// frame of samples written verbatim) decodes to exactly those samples.
    #[test]
    fn decodes_a_verbatim_frame() {
        let mut a = AlacDec::open(&cookie(4, 16, 2, 44100)).unwrap();
        // Bit stream: channels-1 (3 bits) = 1, 4 unused bits, 12 unused,
        // has_size (1) = 1, unused (2) = 0, uncompressed (1) = 1,
        // size (32) = 2, then L/R 16-bit samples, then end tag 7 (3 bits).
        let mut bits = BitWriter::default();
        bits.put(1, 3);
        bits.put(0, 4);
        bits.put(0, 12);
        bits.put(1, 1);
        bits.put(0, 2);
        bits.put(1, 1);
        bits.put(2, 32);
        for s in [1000i16, -1000, 0x1234, -2] {
            bits.put(s as u16 as u32, 16);
        }
        bits.put(7, 3);
        let au = bits.finish();
        let mut out = [0i32; 8];
        let n = a.decode(&au, &mut out);
        assert_eq!(n, 2);
        assert_eq!(&out[..4], &[1000 << 16, -1000 << 16, 0x1234 << 16, -2 << 16]);
    }

    #[derive(Default)]
    struct BitWriter {
        bytes: Vec<u8>,
        used: u32,
    }
    impl BitWriter {
        fn put(&mut self, v: u32, n: u32) {
            for i in (0..n).rev() {
                if self.used % 8 == 0 {
                    self.bytes.push(0);
                }
                let bit = (v >> i) & 1;
                let last = self.bytes.last_mut().unwrap();
                *last |= (bit as u8) << (7 - self.used % 8);
                self.used += 1;
            }
        }
        fn finish(self) -> Vec<u8> {
            self.bytes
        }
    }
}
