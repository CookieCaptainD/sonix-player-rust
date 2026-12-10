//! `src/system/decode/decode.c`: the one decoder above all formats.
//!
//! Opens a file by format, reads interleaved 16- or 32-bit frames (32 bits
//! left-justified, so a 24-bit source reaches the DAC bit-perfect), seeks, and
//! answers about the stream. A track of a CUE sheet is a window onto its file,
//! applied at this boundary so everything above sees an ordinary track that
//! starts at zero. A file still downloading is read through growfile, which
//! waits at the end instead of reporting it.

use super::aacdec::AacDec;
use super::adts::Adts;
use super::alacdec::AlacDec;
use super::apedec::ApeDec;
use super::dsd::DsdFile;
use super::format::{past_id3, Format};
use super::growfile::{self, GrowFile};
use super::mp3index::{GrowUser, Mp3};
use super::mp4::{Codec, Mp4};
use super::opusdec::OpusDec;
use super::sndfile::SndFile;
use super::wavpackdec::WavpackDec;
use crate::library::cue;
use sonix_ffi::dr;
use std::ffi::{c_int, c_void, CString};
use std::fs::File;

/// Enough for any AAC-family frame (4096 for USAC) at up to eight channels.
const AAC_PCM_CAPACITY: usize = 4096 * 8;

/// AAC in an MP4: one access unit in, one frame of PCM out.
struct AacMp4 {
    mp4: Mp4,
    aac: AacDec,
    frame_index: u32, // the next access unit
    frame_total: u32,
    au: Vec<u8>,
    pcm: Vec<i16>,
    pcm_frames: usize,
    pcm_read: usize,
    // After a seek playback restarts a couple of units early (a cleared
    // decoder's first frames are not yet right) and drops the PCM before the
    // requested point.
    skip_frames: u64,
    // Gapless: the encoder's priming is never handed out, nothing past `limit`
    // frames of music (0: no limit known); `pos` is the next frame's place.
    priming: u64,
    limit: u64,
    pos: u64,
}

/// ALAC in an MP4: the same shape, 32-bit samples, and every unit decodes on
/// its own, so a seek needs no run-up.
struct AlacMp4 {
    mp4: Mp4,
    alac: AlacDec,
    frame_index: u32,
    frame_total: u32,
    au: Vec<u8>,
    pcm: Vec<i32>,
    pcm_frames: usize,
    pcm_read: usize,
    skip_frames: u64,
}

enum Impl {
    Mp3(Mp3),
    Flac(*mut dr::drflac, u32),
    Vorbis(*mut dr::stb_vorbis),
    Aac(Box<AacMp4>),
    Alac(Box<AlacMp4>),
    Adts(Box<Adts>),
    Dsd(DsdFile),
    Snd(SndFile),
    Opus(OpusDec),
    Wv(WavpackDec),
    Ape(ApeDec),
}

pub struct Decoder {
    format: Format,
    channels: u32,
    sample_rate: u32,
    total_pcm_frames: u64,
    /// The path the caller opened (a CUE track's virtual one).
    path: String,
    /// The file the frames come from: the audio file a sheet points at.
    file: String,
    bitrate_kbps: u32,
    imp: Option<Impl>,
    /// Set when the file was still being written at open. Dropped after the
    /// decoder, which reads through it to the end.
    growing: Option<Box<GrowFile<'static>>>,
    // One track of a CUE sheet: cue_frames 0 when the file plays whole.
    cue_begin: u64,
    cue_frames: u64,
    cue_read: u64,
}

unsafe impl Send for Decoder {}

// ---------------------------------------------------------------------------
// Files still downloading: dr_flac and dr_mp3 read through these.
// ---------------------------------------------------------------------------

unsafe extern "C" fn grow_read(user: *mut c_void, out: *mut c_void, bytes: usize) -> usize {
    let g = &mut *(user as *mut GrowFile<'static>);
    g.read(std::slice::from_raw_parts_mut(out as *mut u8, bytes))
}

unsafe extern "C" fn grow_seek(user: *mut c_void, offset: c_int, origin: c_int) -> u32 {
    // SEEK_END never arrives on a growing file (the end is not written yet),
    // and refusing it is right: the library falls back on what it knows.
    if origin == dr::SEEK_END {
        return 0;
    }
    let g = &mut *(user as *mut GrowFile<'static>);
    g.seek(offset as i64, origin == dr::SEEK_CUR) as u32
}

unsafe extern "C" fn grow_tell(user: *mut c_void, cursor: *mut i64) -> u32 {
    if cursor.is_null() {
        return 0;
    }
    *cursor = (*(user as *mut GrowFile<'static>)).tell();
    1
}

impl AacMp4 {
    /// The next access unit through the decoder; false at the end (or on a
    /// container error, which for a book means the same: stop).
    fn fill(&mut self, ch: &mut u32, rate: &mut u32) -> bool {
        while self.frame_index < self.frame_total {
            let len = match self.mp4.read_frame(self.frame_index, &mut self.au) {
                Ok(n) => n,
                // Too small: the container said how small; grow and retry.
                Err(Some(size)) => {
                    self.au.resize(size as usize + 256, 0);
                    continue;
                }
                Err(None) => return false,
            };
            self.frame_index += 1;
            let Some(frames) = self.aac.decode(&self.au[..len], &mut self.pcm) else { return false };
            if frames == 0 {
                continue; // still priming
            }
            if *ch == 0 {
                *ch = self.aac.channels();
                *rate = self.aac.sample_rate();
            }
            self.pcm_frames = frames;
            self.pcm_read = 0;
            if self.skip_frames > 0 {
                let drop = (self.skip_frames as usize).min(frames);
                self.pcm_read = drop;
                self.skip_frames -= drop as u64;
                if self.pcm_read >= self.pcm_frames {
                    continue;
                }
            }
            return true;
        }
        false
    }
}

impl AlacMp4 {
    /// As AacMp4::fill without the priming.
    fn fill(&mut self) -> bool {
        while self.frame_index < self.frame_total {
            let len = match self.mp4.read_frame(self.frame_index, &mut self.au) {
                Ok(n) => n,
                Err(Some(size)) => {
                    self.au.resize(size as usize + 256, 0);
                    continue;
                }
                Err(None) => return false,
            };
            self.frame_index += 1;
            let frames = self.alac.decode(&self.au[..len], &mut self.pcm);
            if frames == 0 {
                continue; // empty or unreadable: carry on
            }
            self.pcm_frames = frames;
            self.pcm_read = 0;
            if self.skip_frames > 0 {
                let drop = (self.skip_frames as usize).min(frames);
                self.pcm_read = drop;
                self.skip_frames -= drop as u64;
                if self.pcm_read >= self.pcm_frames {
                    continue;
                }
            }
            return true;
        }
        false
    }
}

impl Decoder {
    /// Opens a decoder; a CUE track is moved to its start, ready to read.
    pub fn open(path: &str, format: Format) -> Option<Decoder> {
        let (sheet, track) = cue::split_path(path);
        if track > 0 {
            return Self::open_cue(sheet, track, format, true);
        }
        Self::open_file(path, format)
    }

    /// The same for a caller that only asks about the stream and never reads:
    /// a CUE track is not moved to its start (on a long VBR MP3 that is a read
    /// of the headers up to the track).
    pub fn open_info(path: &str, format: Format) -> Option<Decoder> {
        let (sheet, track) = cue::split_path(path);
        if track > 0 {
            return Self::open_cue(sheet, track, format, false);
        }
        Self::open_file(path, format)
    }

    fn open_cue(sheet: &str, track: u32, format: Format, position: bool) -> Option<Decoder> {
        let c = cue::parse(sheet)?;
        let t = c.tracks.get(track as usize - 1)?;
        let (begin_ms, end_ms) = (t.begin_ms, t.end_ms);
        let mut dec = Self::open_file(&c.audio_path, format)?;
        let rate = dec.sample_rate as u64;
        let whole = dec.total_pcm_frames;
        let begin = begin_ms * rate / 1000;
        let mut end = if end_ms != 0 { end_ms * rate / 1000 } else { whole };
        if whole > 0 && begin >= whole {
            return None; // the sheet points past the end of the file
        }
        if whole > 0 && (end == 0 || end > whole) {
            end = whole;
        }
        if end <= begin {
            return None;
        }
        dec.cue_begin = begin;
        dec.cue_frames = end - begin;
        dec.cue_read = 0;
        // The path stays the virtual one: what the caller asked for.
        dec.path = cue::virtual_path(sheet, track);
        if !position {
            return Some(dec);
        }
        if dec.format == Format::Mp3 {
            let avail = dec.available_bytes();
            let (rate, total) = (dec.sample_rate, dec.total_pcm_frames);
            if let Some(Impl::Mp3(m)) = &mut dec.imp {
                m.cue_prepare(begin, rate, total, avail);
            }
        }
        if begin > 0 {
            dec.seek(0); // to cue_begin, see seek()
        }
        Some(dec)
    }

    fn grow_procs(&mut self) -> Option<(dr::read_proc, dr::seek_proc, dr::tell_proc, GrowUser)> {
        let g = self.growing.as_mut()?;
        let user = &mut **g as *mut GrowFile<'static> as *mut c_void;
        Some((grow_read as dr::read_proc, grow_seek as dr::seek_proc, grow_tell as dr::tell_proc, user))
    }

    fn open_file(path: &str, format: Format) -> Option<Decoder> {
        let mut dec = Decoder {
            format,
            channels: 0,
            sample_rate: 0,
            total_pcm_frames: 0,
            path: path.to_owned(),
            file: path.to_owned(),
            bitrate_kbps: 0,
            imp: None,
            growing: None,
            cue_begin: 0,
            cue_frames: 0,
            cue_read: 0,
        };
        if matches!(format, Format::Mp3 | Format::Flac) && growfile::is_growing(path) {
            dec.growing = Some(Box::new(GrowFile::open(path)?));
        }
        let cpath = CString::new(path).ok()?;

        match format {
            Format::Mp3 => {
                let m = Mp3::open(path, dec.grow_procs())?;
                dec.channels = m.info.channels;
                dec.sample_rate = m.info.sample_rate;
                dec.imp = Some(Impl::Mp3(m));
                let Some(Impl::Mp3(m)) = &mut dec.imp else { unreachable!() };
                // A total other than "unknown" means a Xing/Info header. Only
                // without one and still downloading is it estimated; a constant
                // stream with no header is measured by its size.
                dec.total_pcm_frames = match m.header_total() {
                    Some(t) => t,
                    None if dec.growing.is_some() => {
                        let bytes = match dec.growing.as_ref().and_then(|g| g.span()) {
                            Some((_, total)) if total > 0 => total as u64,
                            Some((done, _)) => done as u64,
                            None => 0,
                        };
                        m.growing_estimate(dec.sample_rate, bytes)
                    }
                    None => match m.cbr_estimate(dec.sample_rate) {
                        0 => m.count_frames(),
                        t => t,
                    },
                };
                dec.bitrate_kbps = m.probe_bitrate();
            }
            Format::Flac => {
                let f = match dec.grow_procs() {
                    Some((r, s, t, u)) => unsafe { dr::drflac_open(r, s, t, u, std::ptr::null()) },
                    None => unsafe { dr::drflac_open_file(cpath.as_ptr(), std::ptr::null()) },
                };
                if f.is_null() {
                    return None;
                }
                let mut info = dr::sonix_flac_info::default();
                unsafe { dr::sonix_drflac_info(f, &mut info) };
                dec.channels = info.channels;
                dec.sample_rate = info.sample_rate;
                dec.total_pcm_frames = info.total_pcm_frames;
                dec.imp = Some(Impl::Flac(f, info.bits));
            }
            Format::OggVorbis => {
                // From the first page: an ID3v2 tag in front is not the stream.
                let first_page = past_id3(&mut File::open(path).ok()?);
                let (mut ch, mut rate, mut frames) = (0, 0, 0);
                let v = unsafe { dr::sonix_vorbis_open(cpath.as_ptr(), first_page as i64, &mut ch, &mut rate, &mut frames) };
                if v.is_null() {
                    return None;
                }
                dec.imp = Some(Impl::Vorbis(v));
                dec.channels = ch.max(0) as u32;
                dec.sample_rate = rate;
                dec.total_pcm_frames = frames as u64;
            }
            Format::AacAdts => {
                let s = Adts::open(path)?; // no ADTS header, or no libfdk
                // What the header says, until the first decoded frame.
                dec.sample_rate = s.header_rate();
                dec.channels = if s.header_channels() > 0 { s.header_channels() } else { 2 };
                dec.total_pcm_frames = s.frame_total() as u64 * 1024;
                // ADTS declares no bitrate: the stream's bytes over its duration.
                let seconds = dec.total_pcm_frames as f64 / dec.sample_rate.max(1) as f64;
                if let Some(end) = s.file_len() {
                    if seconds > 0.5 && end > s.first_frame_at() {
                        dec.bitrate_kbps = ((end - s.first_frame_at()) as f64 * 8.0 / seconds / 1000.0) as u32;
                    }
                }
                dec.imp = Some(Impl::Adts(Box::new(s)));
            }
            Format::Sndfile => {
                let s = SndFile::open(path)?;
                (dec.channels, dec.sample_rate, dec.total_pcm_frames) = (s.channels(), s.sample_rate(), s.total_frames());
                dec.imp = Some(Impl::Snd(s));
            }
            Format::Dsd => {
                let d = DsdFile::open(path)?;
                (dec.channels, dec.sample_rate, dec.total_pcm_frames) = (d.channels(), d.output_rate(), d.total_frames());
                dec.imp = Some(Impl::Dsd(d));
            }
            Format::Opus => {
                let o = OpusDec::open(path)?;
                (dec.channels, dec.sample_rate, dec.total_pcm_frames) = (o.channels(), o.sample_rate(), o.total_frames());
                dec.imp = Some(Impl::Opus(o));
            }
            Format::WavPack => {
                // A .wv can hold PCM or DSD. The name says neither, so the file
                // decides: DSD goes to the same DoP stage as .dsf/.dff, PCM
                // stays on this decoder's 32-bit path.
                let w = WavpackDec::open(path)?;
                if w.is_dsd() {
                    // Hand the already-open context over instead of reopening.
                    dec.format = Format::Dsd;
                    let d = DsdFile::open_wavpack_owned(w)?;
                    (dec.channels, dec.sample_rate, dec.total_pcm_frames) = (d.channels(), d.output_rate(), d.total_frames());
                    dec.imp = Some(Impl::Dsd(d));
                } else {
                    (dec.channels, dec.sample_rate, dec.total_pcm_frames) = (w.channels(), w.sample_rate(), w.total_frames());
                    dec.imp = Some(Impl::Wv(w));
                }
            }
            Format::Ape => {
                let a = ApeDec::open(path)?;
                (dec.channels, dec.sample_rate, dec.total_pcm_frames) = (a.channels(), a.sample_rate(), a.total_frames());
                dec.imp = Some(Impl::Ape(a));
            }
            Format::AacMp4 => dec.open_mp4(path)?,
            Format::AlacMp4 | Format::Unknown => return None,
        }
        (dec.channels > 0 && dec.sample_rate > 0).then_some(dec)
    }

    /// .m4a and .m4b hold AAC or ALAC; the sample entry says which.
    fn open_mp4(&mut self, path: &str) -> Option<()> {
        let Some(mp4) = Mp4::open(path) else {
            crate::log_err!("decode: {path} is not an MP4 with audio we know how to play");
            return None;
        };
        if mp4.codec() == Codec::Alac {
            // From here on this is no longer an AAC file.
            self.format = Format::AlacMp4;
            let alac = AlacDec::open(mp4.audio_config())?;
            self.channels = alac.channels();
            self.sample_rate = alac.sample_rate();
            // ALAC does not misreport its rate: the container's duration stands.
            self.total_pcm_frames = (mp4.duration_seconds() * self.sample_rate as f64) as u64;
            let cap = alac.frame_samples() as usize * self.channels as usize;
            self.imp = Some(Impl::Alac(Box::new(AlacMp4 {
                frame_total: mp4.frame_count(),
                mp4,
                alac,
                frame_index: 0,
                au: vec![0; 8192],
                pcm: vec![0; cap],
                pcm_frames: 0,
                pcm_read: 0,
                skip_frames: 0,
            })));
            return Some(());
        }
        let Some(aac) = AacDec::open(mp4.audio_config()) else {
            crate::log_err!("decode: AAC not available ({})", super::aacdec::last_error());
            return None;
        };
        let mut s = Box::new(AacMp4 {
            frame_total: mp4.frame_count(),
            mp4,
            aac,
            frame_index: 0,
            au: vec![0; 8192],
            pcm: vec![0; AAC_PCM_CAPACITY],
            pcm_frames: 0,
            pcm_read: 0,
            skip_frames: 0,
            priming: 0,
            limit: 0,
            pos: 0,
        });
        // The first frame now: HE-AAC declares half its real rate, parametric
        // stereo makes two channels of a mono core. What comes back is kept --
        // it is the start of the book.
        if !s.fill(&mut self.channels, &mut self.sample_rate) {
            crate::log_err!("decode: no decodable audio in {path}");
            return None;
        }
        if self.sample_rate == 0 {
            self.sample_rate = s.mp4.sample_rate();
        }
        if self.channels == 0 {
            self.channels = s.mp4.channels();
        }
        // Counted in the decoder's own output rate.
        self.total_pcm_frames = (s.mp4.duration_seconds() * self.sample_rate as f64) as u64;
        self.bitrate_kbps = s.mp4.bitrate_kbps();
        // The encoder's priming and padding, when the file says, and only at the
        // track's own rate (HE-AAC would need rescaling by encoder rules).
        if let Some((priming, length, timescale)) = s.mp4.gapless() {
            let rate = self.sample_rate as u64;
            if timescale as u64 == rate && priming < rate && length > 0 && priming + length <= self.total_pcm_frames + 4096 {
                s.priming = priming;
                s.limit = length;
                let queued = (s.pcm_frames - s.pcm_read) as u64;
                let drop = priming.min(queued);
                s.pcm_read += drop as usize;
                s.skip_frames = priming - drop;
                self.total_pcm_frames = length;
            }
        }
        self.imp = Some(Impl::Aac(s));
        Some(())
    }

    pub fn format(&self) -> Format {
        self.format
    }
    pub fn channels(&self) -> u32 {
        self.channels
    }
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
    pub fn path(&self) -> &str {
        &self.path
    }

    /// 16 for MP3/Vorbis/AAC/Opus, the real depth for the lossless formats,
    /// 24 for DSD (DoP is sixteen bits of stream plus the marker byte).
    pub fn source_bits(&self) -> u32 {
        match &self.imp {
            Some(Impl::Flac(_, bits)) => *bits,
            Some(Impl::Dsd(_)) => 24,
            Some(Impl::Snd(s)) => s.bits(),
            Some(Impl::Alac(a)) => a.alac.bits(),
            Some(Impl::Wv(w)) => w.bits(),
            Some(Impl::Ape(a)) => a.bits(),
            _ => 16,
        }
    }

    /// For whoever writes the format line: a lossy format has no depth of its
    /// own, its figure is the bitrate.
    pub fn is_lossy(&self) -> bool {
        matches!(self.format, Format::Mp3 | Format::OggVorbis | Format::AacMp4 | Format::AacAdts | Format::Opus)
    }

    /// The nominal bitrate written in the file, 0 when unknown (lossless, VBR
    /// MP3, an AAC that declares nothing).
    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps
    }

    /// The codec, not the extension (an .m4a is AAC or ALAC). Empty for DSD
    /// (a line of its own) and the libsndfile formats (the container's name).
    pub fn codec_name(&self) -> &'static str {
        match self.format {
            Format::Mp3 => "MP3",
            Format::Flac => "FLAC",
            Format::OggVorbis => "Vorbis",
            Format::AacMp4 | Format::AacAdts => "AAC",
            Format::AlacMp4 => "ALAC",
            Format::Opus => "Opus",
            Format::WavPack => "WavPack",
            Format::Ape => "APE",
            _ => "",
        }
    }

    /// True when the frames are not audio anyone may touch: DoP, whose marker
    /// bytes a gain change or an EQ band would scramble into noise.
    pub fn passthrough(&self) -> bool {
        matches!(&self.imp, Some(Impl::Dsd(d)) if !d.is_pcm())
    }

    /// 64, 128 or 256 for DSD, 0 otherwise.
    pub fn dsd_multiple(&self) -> u32 {
        match &self.imp {
            Some(Impl::Dsd(d)) => d.multiple(),
            _ => 0,
        }
    }

    /// DSD as PCM for an output with no DSD mode (Bluetooth). Before the first read.
    pub fn dsd_to_pcm(&mut self) -> bool {
        let Some(Impl::Dsd(d)) = &mut self.imp else { return false };
        if !d.to_pcm() {
            return false;
        }
        self.sample_rate = d.output_rate();
        self.total_pcm_frames = d.total_frames();
        true
    }

    /// The file the frames come from and where the track lies in it, as
    /// fractions of the file: 0..1, or a CUE track's stretch. `None` for a
    /// download still being written.
    pub fn source_span(&self) -> Option<(&str, f64, f64)> {
        if self.growing.is_some() || self.file.is_empty() {
            return None;
        }
        if self.cue_frames > 0 && self.total_pcm_frames > 0 {
            let whole = self.total_pcm_frames as f64;
            return Some((&self.file, self.cue_begin as f64 / whole, (self.cue_begin + self.cue_frames) as f64 / whole));
        }
        Some((&self.file, 0.0, 1.0))
    }

    /// Total frames of the track, 0 when unknown.
    pub fn total_pcm_frames(&self) -> u64 {
        if self.cue_frames > 0 {
            self.cue_frames
        } else {
            self.total_pcm_frames
        }
    }

    /// How many frames a CUE window still owes (all of `n` outside one).
    fn cue_clamp(&self, n: u64) -> u64 {
        if self.cue_frames == 0 {
            n
        } else {
            n.min(self.cue_frames.saturating_sub(self.cue_read))
        }
    }

    fn cue_took(&mut self, got: u64) -> u64 {
        if self.cue_frames > 0 {
            self.cue_read += got;
        }
        got
    }

    /// Interleaved 16-bit frames into `out`; 0 at the end of the stream (or
    /// of the track, though the file goes on).
    pub fn read_s16(&mut self, out: &mut [i16]) -> u64 {
        let n = self.cue_clamp((out.len() / self.channels as usize) as u64);
        if n == 0 {
            return 0;
        }
        let got = self.read_s16_inner(out, n);
        self.cue_took(got)
    }

    fn read_s16_inner(&mut self, out: &mut [i16], n: u64) -> u64 {
        let ch = self.channels as usize;
        let (mut ch_now, mut rate_now) = (self.channels, self.sample_rate);
        let got = match self.imp.as_mut() {
            Some(Impl::Mp3(m)) => m.read_s16(out, n),
            Some(Impl::Flac(f, _)) => unsafe { dr::drflac_read_pcm_frames_s16(*f, n, out.as_mut_ptr()) },
            Some(Impl::Vorbis(v)) => {
                let r = unsafe {
                    dr::stb_vorbis_get_samples_short_interleaved(*v, ch as c_int, out.as_mut_ptr(), (n as usize * ch) as c_int)
                };
                r.max(0) as u64
            }
            Some(Impl::Snd(s)) => s.read_s16(&mut out[..n as usize * ch]),
            Some(Impl::Opus(o)) => o.read_s16(&mut out[..n as usize * ch]),
            Some(Impl::Wv(w)) => w.read_s16(&mut out[..n as usize * ch]),
            Some(Impl::Ape(a)) => a.read_s16(&mut out[..n as usize * ch]),
            Some(Impl::Alac(s)) => {
                // Left-justified in 32 bits: narrowed here.
                let mut written = 0usize;
                while (written as u64) < n {
                    if s.pcm_read >= s.pcm_frames && !s.fill() {
                        break;
                    }
                    let take = (s.pcm_frames - s.pcm_read).min(n as usize - written);
                    let src = &s.pcm[s.pcm_read * ch..(s.pcm_read + take) * ch];
                    for (d, &v) in out[written * ch..(written + take) * ch].iter_mut().zip(src) {
                        *d = (v >> 16) as i16;
                    }
                    s.pcm_read += take;
                    written += take;
                }
                written as u64
            }
            Some(Impl::Adts(s)) => {
                let mut written = 0usize;
                while (written as u64) < n {
                    if s.pcm_read >= s.pcm_frames && !s.fill() {
                        break;
                    }
                    let take = (s.pcm_frames - s.pcm_read).min(n as usize - written);
                    out[written * ch..(written + take) * ch].copy_from_slice(&s.pcm[s.pcm_read * ch..(s.pcm_read + take) * ch]);
                    s.pcm_read += take;
                    written += take;
                }
                written as u64
            }
            Some(Impl::Aac(s)) => {
                let n = if s.limit > 0 { n.min(s.limit.saturating_sub(s.pos)) } else { n };
                let mut written = 0usize;
                while (written as u64) < n {
                    if s.pcm_read >= s.pcm_frames && !s.fill(&mut ch_now, &mut rate_now) {
                        break;
                    }
                    let take = (s.pcm_frames - s.pcm_read).min(n as usize - written);
                    out[written * ch..(written + take) * ch].copy_from_slice(&s.pcm[s.pcm_read * ch..(s.pcm_read + take) * ch]);
                    s.pcm_read += take;
                    written += take;
                }
                s.pos += written as u64;
                written as u64
            }
            Some(Impl::Dsd(_)) | None => 0,
        };
        // The AAC decoder may have spoken first here (C: dec->channels <= 0).
        (self.channels, self.sample_rate) = (ch_now, rate_now);
        self.after_adts_fill();
        got
    }

    /// The ADTS duration, rescaled once to what the decoder really produces
    /// (HE-AAC: 2048 samples per frame at twice the declared rate).
    fn after_adts_fill(&mut self) {
        if let Some(Impl::Adts(s)) = &mut self.imp {
            if !s.sized && s.pcm_frames > 0 {
                let per_frame = s.aac.frame_size();
                if per_frame > 0 {
                    self.total_pcm_frames = s.frame_total() as u64 * per_frame as u64;
                }
                s.sized = true;
            }
        }
    }

    /// Interleaved 32-bit frames, left-justified (a 24-bit FLAC arrives in the
    /// top 24 bits); 16-bit sources are widened.
    pub fn read_s32(&mut self, out: &mut [i32]) -> u64 {
        let n = self.cue_clamp((out.len() / self.channels as usize) as u64);
        if n == 0 {
            return 0;
        }
        let got = self.read_s32_inner(out, n);
        self.cue_took(got)
    }

    fn read_s32_inner(&mut self, out: &mut [i32], n: u64) -> u64 {
        let ch = self.channels as usize;
        let len = n as usize * ch;
        let native = matches!(
            self.imp,
            Some(Impl::Dsd(_) | Impl::Snd(_) | Impl::Flac(..) | Impl::Wv(_) | Impl::Ape(_) | Impl::Alac(_))
        );
        if !native {
            // 16-bit sources (MP3, Vorbis, AAC, Opus), widened.
            let mut narrow = vec![0i16; len];
            let got = self.read_s16_inner(&mut narrow, n);
            for (o, &s) in out.iter_mut().zip(&narrow[..got as usize * ch]) {
                *o = (s as i32) << 16;
            }
            return got;
        }
        match self.imp.as_mut() {
            Some(Impl::Dsd(d)) => d.read(&mut out[..len]) as u64,
            Some(Impl::Snd(s)) => s.read_s32(&mut out[..len]),
            Some(Impl::Flac(f, _)) => unsafe { dr::drflac_read_pcm_frames_s32(*f, n, out.as_mut_ptr()) },
            Some(Impl::Wv(w)) => w.read_s32(&mut out[..len]),
            Some(Impl::Ape(a)) => a.read_s32(&mut out[..len]),
            Some(Impl::Alac(s)) => {
                // The decoder already produces what is wanted: a plain copy.
                let mut written = 0usize;
                while (written as u64) < n {
                    if s.pcm_read >= s.pcm_frames && !s.fill() {
                        break;
                    }
                    let take = (s.pcm_frames - s.pcm_read).min(n as usize - written);
                    out[written * ch..(written + take) * ch].copy_from_slice(&s.pcm[s.pcm_read * ch..(s.pcm_read + take) * ch]);
                    s.pcm_read += take;
                    written += take;
                }
                written as u64
            }
            _ => 0,
        }
    }

    /// How many bytes can be read right now: the file's size, or for one still
    /// downloading how far it has got.
    fn available_bytes(&self) -> u64 {
        if let Some((done, total)) = self.growing.as_ref().and_then(|g| g.span()) {
            if total > 0 {
                return done.max(0) as u64;
            }
        }
        std::fs::metadata(&self.file).map(|m| m.len()).unwrap_or(0)
    }

    /// The furthest frame that can be seeked to now: the end, or for a file
    /// still downloading how far it has got, less a margin (the byte-to-time
    /// ratio of a FLAC is not exact). Callers clamp to this first.
    pub fn seekable_limit(&self) -> u64 {
        if self.total_pcm_frames == 0 {
            return 0;
        }
        match self.growing.as_ref().and_then(|g| g.span()) {
            Some((done, total)) if total > 0 => {
                (self.total_pcm_frames as f64 * (done as f64 / total as f64) * 0.90) as u64
            }
            _ => self.total_pcm_frames, // not growing (any more): all there
        }
    }

    /// True while the file is still growing (the attachment stays after the
    /// download finishes; what matters is now).
    pub fn is_growing(&self) -> bool {
        self.growing.as_ref().is_some_and(|g| g.span().is_some_and(|(_, t)| t > 0))
    }

    /// Bytes downloaded and in total, for a growing file.
    pub fn grow_span(&self) -> Option<(i64, i64)> {
        self.growing.as_ref()?.span()
    }

    /// True once if a read had to wait at the download's edge: the signal on
    /// which playback pauses to rebuild its reserve.
    pub fn take_starved(&mut self) -> bool {
        self.growing.as_mut().is_some_and(|g| g.take_starved())
    }

    /// Seeks to `frame`, counted from the start of the track.
    pub fn seek(&mut self, frame: u64) -> bool {
        let mut frame = frame;
        // Inside a CUE track the caller counts from the track, the decoder
        // from the file.
        if self.cue_frames > 0 {
            frame = frame.min(self.cue_frames);
            self.cue_read = frame;
            frame += self.cue_begin;
        }
        // A downloading file cannot be seeked past where it has got: the
        // decoders' binary search would park the audio thread for minutes.
        let limit = self.seekable_limit();
        if limit > 0 && frame > limit {
            frame = limit;
        }
        let rate = self.sample_rate;
        let total = self.total_pcm_frames;
        // Only the MP3 index asks how much of the file can be read.
        let avail_now = if self.format == Format::Mp3 { self.available_bytes() } else { 0 };
        match self.imp.as_mut() {
            Some(Impl::Mp3(m)) => m.seek(frame, rate, total, || avail_now),
            Some(Impl::Flac(f, _)) => unsafe { dr::drflac_seek_to_pcm_frame(*f, frame) != 0 },
            Some(Impl::Vorbis(v)) => unsafe { dr::stb_vorbis_seek(*v, frame as u32) != 0 },
            Some(Impl::Dsd(d)) => d.seek(frame),
            Some(Impl::Snd(s)) => s.seek(frame),
            Some(Impl::Opus(o)) => o.seek(frame),
            Some(Impl::Wv(w)) => w.seek(frame),
            Some(Impl::Ape(a)) => a.seek(frame),
            Some(Impl::Alac(s)) => {
                if rate == 0 {
                    return false;
                }
                // Straight to the right unit, dropping what sits before the point.
                let at = s.mp4.frame_at_time(frame as f64 / rate as f64);
                s.frame_index = at;
                s.pcm_frames = 0;
                s.pcm_read = 0;
                // In samples, rounded: a difference of two truncated times lands
                // one sample short half the time -- a sample played twice at
                // every CUE join.
                let from = (s.mp4.frame_time(at) * rate as f64).round() as u64;
                s.skip_frames = frame.saturating_sub(from);
                true
            }
            Some(Impl::Adts(s)) => {
                if rate == 0 {
                    return false;
                }
                // The real samples per frame once the decoder has spoken.
                let per_frame = if s.sized { s.aac.frame_size() } else { 1024 };
                s.seek(frame, per_frame)
            }
            Some(Impl::Aac(s)) => {
                if rate == 0 {
                    return false;
                }
                // The container's clock includes the priming. Two units of
                // run-up: a cleared decoder needs a frame or two, and the overlap
                // window of the one before matters too.
                s.pos = frame;
                let at = s.mp4.frame_at_time((frame + s.priming) as f64 / rate as f64);
                let from = at.saturating_sub(2);
                s.aac.flush();
                s.frame_index = from;
                s.pcm_frames = 0;
                s.pcm_read = 0;
                let from_frame = (s.mp4.frame_time(from) * rate as f64).round() as u64;
                s.skip_frames = (frame + s.priming).saturating_sub(from_frame);
                true
            }
            None => false,
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // The decoder first, the growing file after: the decoder reads through it.
        match self.imp.take() {
            Some(Impl::Flac(f, _)) => unsafe { dr::drflac_close(f) },
            Some(Impl::Vorbis(v)) => unsafe { dr::stb_vorbis_close(v) },
            other => drop(other),
        }
        self.growing = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str, data: &[u8]) -> String {
        let p = std::env::temp_dir().join(format!("sonix-dec-{}-{name}", std::process::id()));
        std::fs::write(&p, data).unwrap();
        p.to_string_lossy().into_owned()
    }

    /// `n` frames of a 128 kbps 44.1 kHz stereo MPEG-1 Layer III stream of
    /// silence (all-zero side info and data decode to silence).
    fn mp3(n: usize) -> Vec<u8> {
        let mut v = Vec::new();
        for _ in 0..n {
            v.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
            v.extend(std::iter::repeat(0u8).take(417 - 4));
        }
        v
    }

    #[test]
    fn mp3_plays_seeks_and_measures() {
        let p = temp("a.mp3", &mp3(400));
        assert_eq!(super::super::format::detect(&p), Format::Mp3);
        let mut d = Decoder::open(&p, Format::Mp3).unwrap();
        assert_eq!((d.channels(), d.sample_rate(), d.codec_name(), d.is_lossy()), (2, 44100, "MP3", true));
        // A constant stream with no Xing header: measured from its size.
        let total = d.total_pcm_frames();
        assert!((total as i64 - 400 * 1152).abs() < 2000, "{total}");
        assert_eq!(d.bitrate_kbps(), 128);
        let mut buf = vec![0i16; 2 * 4096];
        assert_eq!(d.read_s16(&mut buf), 4096);
        assert!(d.seek(300_000));
        let mut wide = vec![0i32; 2 * 1000];
        assert_eq!(d.read_s32(&mut wide), 1000);
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn cue_window_on_an_mp3() {
        let dir = std::env::temp_dir().join(format!("sonix-dec-cue-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("disc.mp3"), mp3(400)).unwrap();
        // Two tracks: 0-4 s and 4 s to the end (~10.4 s).
        std::fs::write(
            dir.join("disc.cue"),
            "FILE \"disc.mp3\" MP3\nTRACK 01 AUDIO\nINDEX 01 00:00:00\nTRACK 02 AUDIO\nINDEX 01 00:04:00\n",
        )
        .unwrap();
        let sheet = dir.join("disc.cue").to_string_lossy().replace('\\', "/");
        let t2 = cue::virtual_path(&sheet, 2);
        assert_eq!(super::super::format::detect(&t2), Format::Mp3);
        let mut d = Decoder::open(&t2, Format::Mp3).unwrap();
        assert_eq!(d.path(), t2);
        let whole = d.total_pcm_frames;
        assert_eq!(d.total_pcm_frames(), whole - 4 * 44100);
        let (_, begin, end) = d.source_span().unwrap();
        assert!((begin - 4.0 * 44100.0 / whole as f64).abs() < 1e-9 && end == 1.0);
        let mut buf = vec![0i16; 2 * 8192];
        let mut n = 0;
        loop {
            let got = d.read_s16(&mut buf);
            if got == 0 {
                break;
            }
            n += got;
        }
        assert!(n <= d.total_pcm_frames() && n + 2000 > d.total_pcm_frames(), "{n}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unknown_formats_do_not_open() {
        let p = temp("b.flac", b"not a flac at all, not even close");
        assert!(Decoder::open(&p, Format::Flac).is_none());
        assert!(Decoder::open(&p, Format::Unknown).is_none());
        std::fs::remove_file(&p).unwrap();
    }
}
