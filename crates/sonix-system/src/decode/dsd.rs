//! `src/system/decode/dsd.c`: DSD from .dsf and .dff, up to DSD256.
//!
//! DSD is a one-bit stream at 2.8224 MHz (DSD64) or two or four times that.
//! It leaves here one of two ways:
//!
//! * **DoP** (DSD over PCM): sixteen bits at a time in 24-bit PCM frames with
//!   a marker byte on top, at a sixteenth of the DSD rate. The R1's codec
//!   switches itself into DSD on the markers (the sound card's DOP_EN control).
//!   Nothing may touch the samples on the way: a volume change or an EQ band
//!   destroys the markers and the DAC plays white noise.
//! * **PCM** at 176.4 kHz, 24 bits, for outputs with no DSD mode (Bluetooth):
//!   [`DsdFile::to_pcm`], a table-driven FIR with lookups and adds and no
//!   multiplications.

use super::wavpackdec::WavpackDec;
use std::fs::File;
use std::sync::OnceLock;

const MAX_CHANNELS: usize = 2;
const DSD64_RATE: u32 = 2_822_400;

/// How much of one channel's bitstream a read pulls in. At DSD256 a .dsf
/// asked for one block at a time is two reads at two places for every 4 KB,
/// several hundred times a second -- the worst shape a card can be asked for.
/// This much per channel is one sequential read across every channel's block.
const READ_BYTES: usize = 32768;

/// Output frames produced per round.
const PCM_CAPACITY: usize = 4096;

pub const PCM_RATE: u32 = 176_400;
const CIC_ORDER: usize = 4;

/// An open .dsf/.dff, or DSD sourced from a WavPack container.
pub struct DsdFile {
    file: Option<File>,
    wv: Option<WavpackDec>, // when bytes come from DSD inside a .wv
    channels: usize,
    rate: u32,       // the DSD rate
    multiple: u32,   // 64 / 128 / 256
    lsb_first: bool, // .dsf writes the earliest bit in bit 0
    planar: bool,    // .dsf: blocks per channel; .dff: byte-interleaved
    block: u64,      // .dsf block size per channel
    data_offset: u64,
    bytes_per_ch: u64, // audio bytes per channel, padding excluded

    pos_bytes: u64, // per channel, where the next read starts
    out_rate: u32,
    total_out: u64,

    // The bitstream, de-interleaved: one buffer per channel, the data at
    // `hist` (the filter's history in front of it in PCM mode, else 0).
    chan: [Vec<u8>; MAX_CHANNELS],
    hist: usize,
    raw: Vec<u8>, // a slab as it comes off the card, before splitting
    chan_len: usize,
    chan_read: usize,

    // Finished output frames waiting to be handed over.
    pcm: Vec<i32>,
    pcm_frames: usize,
    pcm_read: usize,

    dop_phase: bool, // DoP alternates its marker every frame

    pcm_mode: bool,
    step: usize,     // stream bytes per channel per output frame
    sum_bits: u32,   // the coefficients sum to 1 << sum_bits
    table: &'static [[i32; 256]],
}

fn le32(p: &[u8]) -> u32 {
    u32::from_le_bytes(p[..4].try_into().unwrap())
}
fn le64(p: &[u8]) -> u64 {
    u64::from_le_bytes(p[..8].try_into().unwrap())
}
fn be32(p: &[u8]) -> u32 {
    u32::from_be_bytes(p[..4].try_into().unwrap())
}
fn be64(p: &[u8]) -> u64 {
    u64::from_be_bytes(p[..8].try_into().unwrap())
}

/// `pread` until full; false on a short file or an error.
fn read_at(f: &File, off: u64, buf: &mut [u8]) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        f.read_exact_at(buf, off).is_ok()
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut done = 0;
        while done < buf.len() {
            match f.seek_read(&mut buf[done..], off + done as u64) {
                Ok(0) | Err(_) => return false,
                Ok(n) => done += n,
            }
        }
        true
    }
}

/// The earliest bit at the top, the order DoP expects.
fn to_msb_first(v: u8, lsb_first: bool) -> u8 {
    if lsb_first {
        v.reverse_bits()
    } else {
        v
    }
}

impl DsdFile {
    fn parse_dsf(&mut self) -> bool {
        let Some(f) = self.file.as_ref() else { return false; };
        let mut head = [0u8; 28];
        if !read_at(f, 0, &mut head) || &head[..4] != b"DSD " {
            return false;
        }
        let mut fmt = [0u8; 52];
        if !read_at(f, 28, &mut fmt) || &fmt[..4] != b"fmt " {
            return false;
        }
        self.channels = le32(&fmt[24..]) as usize;
        self.rate = le32(&fmt[28..]);
        let bits = le32(&fmt[32..]);
        let sample_count = le64(&fmt[36..]); // per channel, in bits
        self.block = le32(&fmt[44..]) as u64;
        self.lsb_first = bits == 1;
        self.planar = true;
        if self.block == 0 || self.block > 65536 {
            return false;
        }
        let data_at = 28 + le64(&fmt[4..]);
        let mut dh = [0u8; 12];
        if !read_at(f, data_at, &mut dh) || &dh[..4] != b"data" {
            return false;
        }
        self.data_offset = data_at + 12;
        // The header's count is what is really there; the last block of each
        // channel is padded, and the padding is not audio.
        self.bytes_per_ch = sample_count / 8;
        true
    }

    fn parse_dff(&mut self) -> bool {
        let Some(f) = self.file.as_ref() else { return false; };
        let mut head = [0u8; 16];
        if !read_at(f, 0, &mut head) || &head[..4] != b"FRM8" || &head[12..16] != b"DSD " {
            return false;
        }
        self.lsb_first = false;
        self.planar = false;
        self.channels = 2; // until CHNL says otherwise
        self.rate = 0;

        let mut pos = 16u64;
        let mut end = 12 + be64(&head[4..]);
        // PROP is a container and DSD comes after it: one saved level of
        // position is all DSDIFF needs.
        let (mut outer_pos, mut outer_end, mut inside) = (0u64, 0u64, false);

        loop {
            if pos + 12 > end {
                if inside {
                    inside = false;
                    pos = outer_pos;
                    end = outer_end;
                    continue;
                }
                return false;
            }
            // Sixteen: PROP carries a four-byte type after its header.
            let mut ch = [0u8; 16];
            if !read_at(f, pos, &mut ch[..12]) {
                return false;
            }
            let size = be64(&ch[4..]);
            let body = pos + 12;
            let id = &ch[..4];
            if id == b"PROP" && size >= 4 {
                let _ = read_at(f, body, &mut ch[12..16]);
            }
            if !inside && &ch[..4] == b"PROP" && &ch[12..16] == b"SND " {
                // FS, CHNL and the rest live one level down.
                outer_pos = body + size + (size & 1);
                outer_end = end;
                inside = true;
                pos = body + 4;
                end = body + size;
                continue;
            }
            match &ch[..4] {
                b"FS  " if size >= 4 => {
                    let mut v = [0u8; 4];
                    if read_at(f, body, &mut v) {
                        self.rate = be32(&v);
                    }
                }
                b"CHNL" if size >= 2 => {
                    let mut v = [0u8; 2];
                    if read_at(f, body, &mut v) {
                        self.channels = u16::from_be_bytes(v) as usize;
                    }
                }
                b"DSD " => {
                    self.data_offset = body;
                    if self.channels > 0 {
                        self.bytes_per_ch = size / self.channels as u64;
                    }
                    return self.rate != 0;
                }
                b"DST " => return false, // compressed DSD, not unpacked here
                _ => {}
            }
            // Every chunk is padded to an even length, and the size does not say so.
            pos = body + size + (size & 1);
        }
    }

    /// Opens a .wv carrying DSD. Takes ownership of an already-open WavPack
    /// context (the probe that decided PCM vs DSD) so the file is not opened
    /// twice. Returns `None` for PCM or unsupported DSD rates; the context is
    /// dropped in that case.
    pub fn open_wavpack_owned(wv: WavpackDec) -> Option<DsdFile> {
        if !wv.is_dsd() {
            return None;
        }
        let channels = wv.channels() as usize;
        let rate = wv.dsd_rate();
        let multiple = rate / (DSD64_RATE / 64);
        let bytes_per_ch = wv.total_frames();
        if !(1..=MAX_CHANNELS).contains(&channels) || bytes_per_ch == 0 || ![64, 128, 256].contains(&multiple) {
            crate::log_err!("dsd: .wv is DSD at {rate} Hz with {channels} ch, not DSD64/128/256");
            return None;
        }
        let mut d = DsdFile {
            file: None,
            wv: Some(wv),
            channels,
            rate,
            multiple,
            lsb_first: false, // libwavpack returns DSD bytes MSB first
            planar: false,    // interleaved samples, split like .dff
            block: 0,
            data_offset: 0,
            bytes_per_ch,
            pos_bytes: 0,
            out_rate: rate / 16,
            total_out: bytes_per_ch / 2,
            chan: [Vec::new(), Vec::new()],
            hist: 0,
            raw: Vec::new(),
            chan_len: 0,
            chan_read: 0,
            pcm: vec![0; PCM_CAPACITY * channels],
            pcm_frames: 0,
            pcm_read: 0,
            dop_phase: false,
            pcm_mode: false,
            step: 0,
            sum_bits: 0,
            table: &[],
        };
        d.raw = vec![0; READ_BYTES * d.channels];
        for c in 0..d.channels {
            d.chan[c] = vec![0; READ_BYTES];
        }
        crate::log_info!("dsd: wv DSD{} {} Hz {} ch -> DoP {} Hz", d.multiple, d.rate, d.channels, d.out_rate);
        Some(d)
    }

    /// Opens a .dsf or .dff. `None` when it is neither, the rate is not
    /// DSD64/128/256, or it has more channels than can be played.
    pub fn open(path: &str) -> Option<DsdFile> {
        let file = File::open(path).ok()?;
        let mut d = DsdFile {
            file: Some(file),
            wv: None,
            channels: 0,
            rate: 0,
            multiple: 0,
            lsb_first: false,
            planar: false,
            block: 0,
            data_offset: 0,
            bytes_per_ch: 0,
            pos_bytes: 0,
            out_rate: 0,
            total_out: 0,
            chan: [Vec::new(), Vec::new()],
            hist: 0,
            raw: Vec::new(),
            chan_len: 0,
            chan_read: 0,
            pcm: Vec::new(),
            pcm_frames: 0,
            pcm_read: 0,
            dop_phase: false,
            pcm_mode: false,
            step: 0,
            sum_bits: 0,
            table: &[],
        };
        let ok = d.parse_dsf() || d.parse_dff();
        if !ok || !(1..=MAX_CHANNELS).contains(&d.channels) || d.bytes_per_ch == 0 {
            return None;
        }
        // 44.1 kHz times 64, 128 or 256 and nothing else: any other rate is not
        // a file this decoder can time.
        d.multiple = d.rate / (DSD64_RATE / 64);
        if ![64, 128, 256].contains(&d.multiple) {
            crate::log_err!("dsd: {} Hz is not DSD64/128/256", d.rate);
            return None;
        }
        d.out_rate = d.rate / 16;
        d.total_out = d.bytes_per_ch * 8 / 16;
        d.pcm = vec![0; PCM_CAPACITY * d.channels];
        for c in 0..d.channels {
            d.chan[c] = vec![0; READ_BYTES];
        }
        // Both containers need it: .dff to split the round-robin bytes, .dsf
        // to hold a block group before it is split.
        d.raw = vec![0; READ_BYTES * d.channels];
        crate::log_info!(
            "dsd: {} DSD{} {} Hz {} ch -> DoP {} Hz",
            if d.planar { "dsf" } else { "dff" },
            d.multiple,
            d.rate,
            d.channels,
            d.out_rate
        );
        Some(d)
    }

    pub fn channels(&self) -> u32 {
        self.channels as u32
    }
    /// The DSD rate itself (2822400, ...).
    pub fn rate(&self) -> u32 {
        self.rate
    }
    /// 64, 128 or 256.
    pub fn multiple(&self) -> u32 {
        self.multiple
    }
    /// What [`read`](Self::read) delivers: the DSD rate over 16, or 176.4 kHz.
    pub fn output_rate(&self) -> u32 {
        self.out_rate
    }
    /// In output frames.
    pub fn total_frames(&self) -> u64 {
        self.total_out
    }
    pub fn is_pcm(&self) -> bool {
        self.pcm_mode
    }

    /// Pulls the next slab of bitstream and de-interleaves it.
    fn fill_channels(&mut self) -> bool {
        self.chan_read = 0;
        self.chan_len = 0;
        if self.pos_bytes >= self.bytes_per_ch {
            return false;
        }
        let mut want = (self.bytes_per_ch - self.pos_bytes).min(READ_BYTES as u64) as usize;
        let (h, nch) = (self.hist, self.channels);

        // WavPack hands back interleaved bytes, MSB first, one per channel per
        // sample. De-interleave them the same way as the .dff round robin.
        if let Some(wv) = self.wv.as_mut() {
            let got = wv.read_dsd(want as u64, &mut self.raw[..want * nch]) as usize;
            if got == 0 {
                return false;
            }
            for i in 0..got {
                for c in 0..nch {
                    self.chan[c][h + i] = self.raw[i * nch + c];
                }
            }
            self.pos_bytes += got as u64;
            self.chan_len = got;
            return true;
        }

        let Some(f) = self.file.as_ref() else { return false; };
        if self.planar {
            // .dsf: a group of whole blocks starting on a block boundary is
            // contiguous across every channel, one read; anything short of that
            // (after a seek, the tail) is a read per channel.
            let in_block = self.pos_bytes % self.block;
            let block_index = self.pos_bytes / self.block;
            let bsz = self.block as usize;
            let blocks = if in_block == 0 { want / bsz } else { 0 };
            if blocks > 0 {
                let span = blocks * bsz;
                let off = self.data_offset + block_index * nch as u64 * self.block;
                if !read_at(f, off, &mut self.raw[..span * nch]) {
                    return false;
                }
                for b in 0..blocks {
                    for c in 0..nch {
                        let src = (b * nch + c) * bsz;
                        self.chan[c][h + b * bsz..h + (b + 1) * bsz].copy_from_slice(&self.raw[src..src + bsz]);
                    }
                }
                want = span;
            } else {
                want = want.min((self.block - in_block) as usize);
                for c in 0..nch {
                    let off = self.data_offset + (block_index * nch as u64 + c as u64) * self.block + in_block;
                    if !read_at(f, off, &mut self.chan[c][h..h + want]) {
                        return false;
                    }
                }
            }
        } else {
            // .dff: one byte per channel, round and round.
            let bytes = want * nch;
            if !read_at(f, self.data_offset + self.pos_bytes * nch as u64, &mut self.raw[..bytes]) {
                return false;
            }
            for i in 0..want {
                for c in 0..nch {
                    self.chan[c][h + i] = self.raw[i * nch + c];
                }
            }
        }
        self.pos_bytes += want as u64;
        self.chan_len = want;
        true
    }

    /// One buffer of DoP frames.
    fn produce(&mut self) -> bool {
        self.pcm_frames = 0;
        self.pcm_read = 0;
        while self.pcm_frames == 0 {
            if self.chan_read >= self.chan_len && !self.fill_channels() {
                return false;
            }
            // Two bytes of stream per frame, the marker on top, the earliest bit first.
            let pairs = ((self.chan_len - self.chan_read) / 2).min(PCM_CAPACITY);
            for i in 0..pairs {
                let marker: u32 = if self.dop_phase { 0xFA } else { 0x05 };
                self.dop_phase = !self.dop_phase;
                for c in 0..self.channels {
                    let at = self.chan_read + i * 2;
                    let hi = to_msb_first(self.chan[c][at], self.lsb_first) as u32;
                    let lo = to_msb_first(self.chan[c][at + 1], self.lsb_first) as u32;
                    // Left-justified in 32 bits, like every other 24-bit source.
                    self.pcm[i * self.channels + c] = ((marker << 16 | hi << 8 | lo) << 8) as i32;
                }
            }
            self.chan_read += pairs * 2;
            self.pcm_frames = pairs;
        }
        true
    }

    // -----------------------------------------------------------------------
    // To PCM
    //
    // A linear-phase FIR over the one-bit stream, decimating straight to
    // PCM_RATE. Every bit is +1 or -1, so the filter's work on one byte is one
    // of 256 sums, worked out once per byte position: an output sample is one
    // lookup and one add per byte of the filter's span. The table is built for
    // the file's bit order, so the stream is read where it lies.
    //
    // The filter is a fourth-order CIC (four moving averages of one output
    // period). Its zeros sit on the multiples of 176.4 kHz, the only bands that
    // fold back under 20 kHz, rejecting them by 77 dB or more over 8, 16 or 32
    // bytes. Its droop (1.6 dB at 20 kHz) and what it passes between those
    // bands are the half-band decimator's to deal with. The coefficients are
    // integers summing to a power of two, so the tables are exact.
    //
    // Gain +6 dB: full-scale DSD is 50 % modulation; without it DSD plays 6 dB
    // quieter than PCM. What goes past full scale is clamped.
    // -----------------------------------------------------------------------

    /// Clears the history in front of each channel to DSD's idle pattern,
    /// which the filter reads as silence.
    fn history_clear(&mut self) {
        for c in 0..self.channels {
            self.chan[c][..self.hist].fill(0x69);
        }
    }

    fn produce_pcm(&mut self) -> bool {
        self.pcm_frames = 0;
        self.pcm_read = 0;
        // The coefficients sum to 1 << sum_bits (100 % modulation); with the
        // gain of two, full scale is half of that.
        let shift = 32 - self.sum_bits;
        let top: i32 = (1 << (self.sum_bits - 1)) - 1;
        let (taps, step, nch) = (self.hist, self.step, self.channels);

        while self.pcm_frames == 0 {
            if self.chan_read >= self.chan_len {
                // The last `taps` bytes become the history of the next slab.
                for c in 0..nch {
                    let len = self.chan_len;
                    self.chan[c].copy_within(len..len + taps, 0);
                }
                if !self.fill_channels() {
                    return false;
                }
            }
            let frames = ((self.chan_len - self.chan_read) / step).min(PCM_CAPACITY);
            if frames == 0 {
                self.chan_read = self.chan_len; // a tail shorter than one frame
                continue;
            }
            let t = self.table;
            for c in 0..nch {
                // The window of an output frame ends with the last byte it takes
                // in: with the history in front, it starts at chan_read + step.
                let line = &self.chan[c];
                let mut p = self.chan_read + step;
                for i in 0..frames {
                    let w = &line[p..p + taps];
                    let mut acc: i32 = 0;
                    for k in (0..taps).step_by(4) {
                        acc += t[k][w[k] as usize]
                            + t[k + 1][w[k + 1] as usize]
                            + t[k + 2][w[k + 2] as usize]
                            + t[k + 3][w[k + 3] as usize];
                    }
                    let acc = acc.clamp(-top, top);
                    self.pcm[i * nch + c] = ((acc as u32) << shift) as i32;
                    p += step;
                }
            }
            self.chan_read += frames * step;
            self.pcm_frames = frames;
        }
        true
    }

    /// From the next read on, PCM at 176.4 kHz instead of DoP;
    /// [`output_rate`](Self::output_rate) and
    /// [`total_frames`](Self::total_frames) change to match. Call before the
    /// first read.
    pub fn to_pcm(&mut self) -> bool {
        if self.pcm_mode {
            return true;
        }
        let step = (self.multiple / 32) as usize; // 2, 4 or 8 bytes
        let period = step * 8; // 16, 32 or 64 bits
        let taps = (CIC_ORDER * (period - 1) + 1).div_ceil(8); // 8, 16 or 32 bytes
        self.table = table_for(self.multiple, period, taps, self.lsb_first);
        // Each channel's buffer grows a history of `taps` bytes in front.
        for c in 0..self.channels {
            self.chan[c] = vec![0; READ_BYTES + taps];
        }
        self.hist = taps;
        self.step = step;
        self.sum_bits = (CIC_ORDER * period.trailing_zeros() as usize) as u32;
        self.pcm_mode = true;
        self.out_rate = PCM_RATE;
        self.total_out = self.bytes_per_ch / step as u64;
        self.chan_len = 0;
        self.chan_read = 0;
        self.pcm_frames = 0;
        self.pcm_read = 0;
        self.history_clear();
        crate::log_info!("dsd: DSD{} filtered to PCM {PCM_RATE} Hz ({taps}-byte filter)", self.multiple);
        true
    }

    /// Interleaved 32-bit frames into `out` -- DoP words, or PCM left-justified
    /// in 32 bits. Returns frames read, 0 at the end.
    pub fn read(&mut self, out: &mut [i32]) -> usize {
        let nch = self.channels;
        let frames = out.len() / nch;
        let mut written = 0;
        while written < frames {
            if self.pcm_read >= self.pcm_frames {
                let ok = if self.pcm_mode { self.produce_pcm() } else { self.produce() };
                if !ok {
                    break;
                }
            }
            let take = (self.pcm_frames - self.pcm_read).min(frames - written);
            out[written * nch..(written + take) * nch]
                .copy_from_slice(&self.pcm[self.pcm_read * nch..(self.pcm_read + take) * nch]);
            self.pcm_read += take;
            written += take;
        }
        written
    }

    /// Seeks to an output frame. A DoP frame is exactly two bytes, so the
    /// target lands on an even byte (an odd one would swap the halves of every
    /// word from there on); a PCM frame is `step` bytes.
    pub fn seek(&mut self, frame: u64) -> bool {
        let frame = frame.min(self.total_out);
        let step = if self.pcm_mode { self.step as u64 } else { 2 };
        let mut target = (frame * step).min(self.bytes_per_ch);
        target -= target % step;
        if let Some(wv) = self.wv.as_mut() {
            if !wv.seek_dsd(target) {
                return false;
            }
        }
        // Only once the seek has landed: a failed one leaves the stream where
        // it was, and its filter history is still what belongs in front of it.
        if self.pcm_mode {
            self.history_clear();
        }
        self.pos_bytes = target;
        self.chan_len = 0;
        self.chan_read = 0;
        self.pcm_frames = 0;
        self.pcm_read = 0;
        self.dop_phase = false;
        true
    }
}

/// The filter tables, built once per rate and bit order and kept: DSD64, 128,
/// 256, each in the two bit orders.
static TABLES: [[OnceLock<Vec<[i32; 256]>>; 2]; 3] = [const { [const { OnceLock::new() }; 2] }; 3];

/// `period` is the bits per output sample; `taps` the span in bytes, enough
/// for CIC_ORDER * (period - 1) + 1 coefficients.
fn table_for(multiple: u32, period: usize, taps: usize, lsb_first: bool) -> &'static [[i32; 256]] {
    let which = match multiple {
        64 => 0,
        128 => 1,
        _ => 2,
    };
    TABLES[which][lsb_first as usize].get_or_init(|| {
        let n = taps * 8;
        // One moving average, convolved with itself CIC_ORDER - 1 times.
        let mut h = vec![0i32; n];
        h[..period].fill(1);
        let mut len = period;
        for _ in 1..CIC_ORDER {
            let mut next = vec![0i32; n];
            for i in 0..len {
                for j in 0..period {
                    next[i + j] += h[i];
                }
            }
            len += period - 1;
            h = next;
        }
        (0..taps)
            .map(|k| {
                let mut row = [0i32; 256];
                for (v, slot) in row.iter_mut().enumerate() {
                    *slot = (0..8)
                        .map(|b| {
                            // The earliest bit is bit 0 in a .dsf, bit 7 in a .dff.
                            let bit = if lsb_first { (v >> b) & 1 } else { (v >> (7 - b)) & 1 };
                            if bit != 0 {
                                h[k * 8 + b]
                            } else {
                                -h[k * 8 + b]
                            }
                        })
                        .sum();
                }
                row
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> String {
        std::env::temp_dir().join(format!("sonix-dsd-{}-{name}", std::process::id())).to_string_lossy().into_owned()
    }

    /// A stereo DSD64 .dsf: `blocks` blocks of 4096 bytes per channel, left
    /// filled by `left(i)`, right by `right(i)`.
    fn write_dsf(path: &str, blocks: usize, left: impl Fn(usize) -> u8, right: impl Fn(usize) -> u8) {
        let block = 4096usize;
        let per_ch = blocks * block;
        let mut v = Vec::new();
        v.extend_from_slice(b"DSD ");
        v.extend_from_slice(&28u64.to_le_bytes());
        v.extend_from_slice(&0u64.to_le_bytes()); // file size, unused
        v.extend_from_slice(&0u64.to_le_bytes()); // metadata
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&52u64.to_le_bytes());
        for x in [1u32, 0, 2, 2, DSD64_RATE, 1] {
            v.extend_from_slice(&x.to_le_bytes()); // version, id, type, channels, rate, bits (1 = LSB first)
        }
        v.extend_from_slice(&(per_ch as u64 * 8).to_le_bytes());
        v.extend_from_slice(&(block as u32).to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(12 + 2 * per_ch as u64).to_le_bytes());
        for b in 0..blocks {
            v.extend((0..block).map(|i| left(b * block + i)));
            v.extend((0..block).map(|i| right(b * block + i)));
        }
        std::fs::write(path, v).unwrap();
    }

    #[test]
    fn dsf_to_dop() {
        let p = temp("a.dsf");
        // LSB-first bytes: 0x01 has its earliest bit set, i.e. 0x80 MSB-first.
        write_dsf(&p, 2, |i| if i % 2 == 0 { 0x01 } else { 0x02 }, |_| 0x0F);
        let mut d = DsdFile::open(&p).unwrap();
        assert_eq!((d.channels(), d.rate(), d.multiple(), d.output_rate()), (2, DSD64_RATE, 64, 176_400));
        assert_eq!(d.total_frames(), 4096); // 8192 bytes per channel, 2 per frame

        let mut out = vec![0i32; 2 * 3];
        assert_eq!(d.read(&mut out), 3);
        // marker 0x05, then 0xFA, alternating; data reversed to MSB-first.
        assert_eq!(out[0] as u32, 0x05_80_40 << 8);
        assert_eq!(out[1] as u32, 0x05_F0_F0 << 8);
        assert_eq!(out[2] as u32, 0xFA_80_40 << 8);
        assert_eq!(out[4] as u32, 0x05_80_40 << 8);

        assert!(d.seek(4095));
        let mut rest = vec![0i32; 2 * 10];
        assert_eq!(d.read(&mut rest), 1);
        assert_eq!(d.read(&mut rest), 0);
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn pcm_mode_hears_silence_and_full_scale() {
        let p = temp("b.dsf");
        // Left: the idle pattern (silence). Right: all ones (beyond full scale).
        write_dsf(&p, 4, |_| 0x69, |_| 0xFF);
        let mut d = DsdFile::open(&p).unwrap();
        assert!(d.to_pcm());
        assert!(d.is_pcm());
        assert_eq!(d.output_rate(), PCM_RATE);
        assert_eq!(d.total_frames(), 4 * 4096 / 2);
        let mut out = vec![0i32; 2 * 1000];
        assert_eq!(d.read(&mut out), 1000);
        let (l, r) = (out[2 * 500], out[2 * 500 + 1]);
        assert!(l.unsigned_abs() < 1 << 24, "silence came out as {l}");
        let top = ((1i32 << (d.sum_bits - 1)) - 1) << (32 - d.sum_bits);
        assert_eq!(r, top, "all ones clamps to full scale");
        // Read to the end across slabs.
        let mut n = 1000;
        loop {
            let got = d.read(&mut out);
            if got == 0 {
                break;
            }
            n += got;
        }
        assert_eq!(n as u64, d.total_frames());
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn dff_with_prop_chunk() {
        let p = temp("c.dff");
        let mut prop = Vec::new();
        prop.extend_from_slice(b"SND ");
        prop.extend_from_slice(b"FS  ");
        prop.extend_from_slice(&4u64.to_be_bytes());
        prop.extend_from_slice(&(DSD64_RATE * 2).to_be_bytes());
        prop.extend_from_slice(b"CHNL");
        prop.extend_from_slice(&2u64.to_be_bytes());
        prop.extend_from_slice(&1u16.to_be_bytes());
        let data: Vec<u8> = (0..64u8).collect();
        let mut body = Vec::new();
        body.extend_from_slice(b"DSD ");
        body.extend_from_slice(b"PROP");
        body.extend_from_slice(&(prop.len() as u64).to_be_bytes());
        body.extend_from_slice(&prop);
        body.extend_from_slice(b"DSD ");
        body.extend_from_slice(&(data.len() as u64).to_be_bytes());
        body.extend_from_slice(&data);
        let mut v = b"FRM8".to_vec();
        v.extend_from_slice(&(body.len() as u64).to_be_bytes());
        v.extend_from_slice(&body);
        std::fs::write(&p, v).unwrap();

        let mut d = DsdFile::open(&p).unwrap();
        assert_eq!((d.channels(), d.multiple()), (1, 128));
        let mut out = vec![0i32; 4];
        assert_eq!(d.read(&mut out), 4);
        // MSB-first already: bytes 0,1 then 2,3 ...
        assert_eq!(out[0] as u32, 0x05_00_01 << 8);
        assert_eq!(out[1] as u32, 0xFA_02_03 << 8);
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn rejects_what_is_not_dsd() {
        let p = temp("d.dsf");
        std::fs::write(&p, b"RIFF....WAVEfmt ").unwrap();
        assert!(DsdFile::open(&p).is_none());
        std::fs::remove_file(&p).unwrap();
        assert!(DsdFile::open(&temp("missing")).is_none());
    }

    #[test]
    fn table_rows_are_symmetric() {
        // All ones and all zeros give opposite sums; the filter is linear phase.
        let t = table_for(64, 16, 8, true);
        assert_eq!(t.len(), 8);
        for row in t {
            assert_eq!(row[0xFF], -row[0]);
        }
        let total: i32 = t.iter().map(|r| r[0xFF]).sum();
        assert_eq!(total, 1 << (CIC_ORDER * 4));
    }
}
