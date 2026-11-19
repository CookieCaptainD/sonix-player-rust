//! The WAV reader of `src/system/audio/audio.c`: PCM streamed straight from
//! the file, no decode step. S16 and U8 go to the device as S16_LE, the rest
//! as S32_LE left-justified -- the format the decoded path uses for 24-bit
//! sources.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sample {
    U8,
    S16,
    /// Packed, three bytes a sample.
    S24,
    S32,
    F32,
    F64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    pub channels: u32,
    pub sample_rate: u32,
    /// As stored, for the format line.
    pub bits_per_sample: u32,
    pub sample: Sample,
    /// One frame as stored in the file.
    pub src_frame_bytes: usize,
    /// 16 or 32: what the device is opened with.
    pub out_bits: u32,
    pub data_offset: u64,
    pub data_size: u64,
}

impl Info {
    /// S16 and S32 are what the device takes already.
    pub fn needs_conversion(&self) -> bool {
        !matches!(self.sample, Sample::S16 | Sample::S32)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// Not a WAV, or a broken one.
    Bad,
    /// A sound WAV in an encoding this path does not read (ADPCM, a-law...):
    /// libsndfile may.
    Unsupported,
}

const WAVE_FORMAT_PCM: u16 = 0x0001;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

fn le16(p: &[u8]) -> u16 {
    u16::from_le_bytes([p[0], p[1]])
}

fn le32(p: &[u8]) -> u32 {
    u32::from_le_bytes([p[0], p[1], p[2], p[3]])
}

/// Parses the header; the file comes back positioned at the data.
pub fn parse(path: &str) -> Result<(Info, File), Error> {
    let Ok(mut f) = File::open(path) else {
        crate::log_err!("Audio: Failed to open file: {path}");
        return Err(Error::Bad);
    };
    let mut riff = [0u8; 12];
    if f.read_exact(&mut riff).is_err() || &riff[..4] != b"RIFF" || &riff[8..] != b"WAVE" {
        return Err(Error::Bad);
    }
    let file_end = f.seek(SeekFrom::End(0)).map_err(|_| Error::Bad)?;
    f.seek(SeekFrom::Start(12)).map_err(|_| Error::Bad)?;

    let (mut tag, mut bits, mut channels, mut rate) = (0u16, 0u32, 0u32, 0u32);
    let mut have_fmt = false;
    let (mut data_offset, mut data_size) = (0u64, 0u64);
    let mut head = [0u8; 8];
    while f.read_exact(&mut head).is_ok() {
        let size = le32(&head[4..]);
        let Ok(body) = f.stream_position() else { break };
        if &head[..4] == b"fmt " {
            // Up to the end of WAVEFORMATEXTENSIBLE, whose sub-format GUID
            // starts with the real format tag.
            let mut fmt = [0u8; 40];
            let want = (size as usize).min(fmt.len());
            if size < 16 || f.read_exact(&mut fmt[..want]).is_err() {
                return Err(Error::Bad);
            }
            tag = le16(&fmt);
            channels = le16(&fmt[2..]) as u32;
            rate = le32(&fmt[4..]);
            bits = le16(&fmt[14..]) as u32;
            if tag == WAVE_FORMAT_EXTENSIBLE {
                tag = if want >= 26 { le16(&fmt[24..]) } else { 0 };
            }
            have_fmt = true;
        } else if &head[..4] == b"data" {
            data_offset = body;
            // 0 and 0xFFFFFFFF are a length never filled in, past the end a
            // truncated copy: the audio runs to the end of the file.
            let mut declared = size as u64;
            if size == 0 || size == u32::MAX || body + declared > file_end {
                declared = file_end - body;
            }
            data_size = declared;
            break;
        }
        // Chunks are padded to an even length.
        if f.seek(SeekFrom::Start(body + size as u64 + (size & 1) as u64)).is_err() {
            break;
        }
    }
    if !have_fmt || data_offset == 0 || channels == 0 || channels > 8 || rate == 0 {
        return Err(Error::Bad);
    }
    let sample = match (tag, bits) {
        (WAVE_FORMAT_PCM, 8) => Sample::U8,
        (WAVE_FORMAT_PCM, 16) => Sample::S16,
        (WAVE_FORMAT_PCM, 24) => Sample::S24,
        (WAVE_FORMAT_PCM, 32) => Sample::S32,
        (WAVE_FORMAT_IEEE_FLOAT, 32) => Sample::F32,
        (WAVE_FORMAT_IEEE_FLOAT, 64) => Sample::F64,
        _ => {
            crate::log_err!("audio: '{path}' is WAV format 0x{tag:04x} at {bits} bits, not read by the WAV path");
            return Err(Error::Unsupported);
        }
    };
    let src_frame_bytes = channels as usize * (bits as usize / 8);
    let info = Info {
        channels,
        sample_rate: rate,
        bits_per_sample: bits,
        sample,
        src_frame_bytes,
        out_bits: if matches!(sample, Sample::U8 | Sample::S16) { 16 } else { 32 },
        data_offset,
        // Whole frames only.
        data_size: data_size - data_size % src_frame_bytes as u64,
    };
    f.seek(SeekFrom::Start(data_offset)).map_err(|_| Error::Bad)?;
    Ok((info, f))
}

/// Frames as stored into the 16-bit samples the device takes (U8, S16).
pub fn convert_s16(info: &Info, raw: &[u8], out: &mut [i16]) {
    match info.sample {
        Sample::U8 => out.iter_mut().zip(raw).for_each(|(o, &b)| *o = ((b as i32 - 128) * 256) as i16),
        _ => out.iter_mut().zip(raw.chunks_exact(2)).for_each(|(o, b)| *o = i16::from_le_bytes([b[0], b[1]])),
    }
}

/// ...and into left-justified 32-bit samples (S24, S32, floats): the low byte
/// of a 24-bit sample is zero, as a 24-bit FLAC arrives.
pub fn convert_s32(info: &Info, raw: &[u8], out: &mut [i32]) {
    match info.sample {
        Sample::S24 => out
            .iter_mut()
            .zip(raw.chunks_exact(3))
            .for_each(|(o, b)| *o = i32::from_le_bytes([0, b[0], b[1], b[2]])),
        Sample::F32 => out.iter_mut().zip(raw.chunks_exact(4)).for_each(|(o, b)| {
            let x = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            *o = if x >= 1.0 {
                i32::MAX
            } else if x < -1.0 {
                i32::MIN
            } else if x.is_nan() {
                0
            } else {
                (x * 2147483648.0f32) as i32
            };
        }),
        Sample::F64 => out.iter_mut().zip(raw.chunks_exact(8)).for_each(|(o, b)| {
            let x = f64::from_le_bytes(b.try_into().unwrap());
            *o = if x >= 1.0 {
                i32::MAX
            } else if x < -1.0 {
                i32::MIN
            } else if x.is_nan() {
                0
            } else {
                (x * 2147483648.0) as i32
            };
        }),
        _ => out
            .iter_mut()
            .zip(raw.chunks_exact(4))
            .for_each(|(o, b)| *o = i32::from_le_bytes([b[0], b[1], b[2], b[3]])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(tag: u16, ch: u16, bits: u16, extensible: bool, data: &[u8], declared: u32) -> Vec<u8> {
        let mut v = b"RIFF\0\0\0\0WAVE".to_vec();
        v.extend(b"LIST\x03\0\0\0abc\0"); // odd size, padded
        let fmt_len: u32 = if extensible { 40 } else { 16 };
        v.extend(b"fmt ");
        v.extend(fmt_len.to_le_bytes());
        v.extend((if extensible { WAVE_FORMAT_EXTENSIBLE } else { tag }).to_le_bytes());
        v.extend(ch.to_le_bytes());
        v.extend(44100u32.to_le_bytes());
        v.extend((44100 * ch as u32 * bits as u32 / 8).to_le_bytes());
        v.extend((ch * bits / 8).to_le_bytes());
        v.extend(bits.to_le_bytes());
        if extensible {
            v.extend(22u16.to_le_bytes());
            v.extend(bits.to_le_bytes());
            v.extend(3u32.to_le_bytes());
            v.extend(tag.to_le_bytes());
            v.extend([0u8; 14]);
        }
        v.extend(b"data");
        v.extend(declared.to_le_bytes());
        v.extend(data);
        v
    }

    fn parse_bytes(name: &str, bytes: &[u8]) -> Result<Info, Error> {
        let p = std::env::temp_dir().join(format!("sonix-wav-{}-{name}.wav", std::process::id()));
        std::fs::write(&p, bytes).unwrap();
        let r = parse(p.to_str().unwrap()).map(|(i, _)| i);
        std::fs::remove_file(&p).ok();
        r
    }

    #[test]
    fn headers() {
        // 24-bit extensible, length never filled in, a stray byte at the end.
        let i = parse_bytes("s24", &wav(WAVE_FORMAT_PCM, 2, 24, true, &[0u8; 13], 0)).unwrap();
        assert_eq!((i.sample, i.out_bits, i.src_frame_bytes, i.data_size), (Sample::S24, 32, 6, 12));
        let i = parse_bytes("u8", &wav(WAVE_FORMAT_PCM, 1, 8, false, &[1, 2, 3], 3)).unwrap();
        assert_eq!((i.sample, i.out_bits, i.data_size), (Sample::U8, 16, 3));
        assert_eq!(parse_bytes("adpcm", &wav(0x11, 1, 4, false, &[0; 4], 4)), Err(Error::Unsupported));
        assert_eq!(parse_bytes("bad", b"RIFX0000WAVE"), Err(Error::Bad));
    }

    #[test]
    fn conversions() {
        let info = |sample| Info {
            channels: 1,
            sample_rate: 44100,
            bits_per_sample: 0,
            sample,
            src_frame_bytes: 0,
            out_bits: 32,
            data_offset: 0,
            data_size: 0,
        };
        let mut o = [0i16; 2];
        convert_s16(&info(Sample::U8), &[0, 255], &mut o);
        assert_eq!(o, [-32768, 32512]);
        let mut o = [0i32; 2];
        convert_s32(&info(Sample::S24), &[0x01, 0x02, 0x83, 0xFF, 0xFF, 0x7F], &mut o);
        assert_eq!(o, [0x8302_0100u32 as i32, 0x7FFF_FF00]);
        let mut raw = Vec::new();
        for x in [0.5f32, -2.0, f32::NAN] {
            raw.extend(x.to_le_bytes());
        }
        let mut o = [0i32; 3];
        convert_s32(&info(Sample::F32), &raw, &mut o);
        assert_eq!(o, [1 << 30, i32::MIN, 0]);
    }
}
