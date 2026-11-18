//! `src/system/decode/mp4.c`: an MP4/M4A/M4B reader, the container
//! audiobooks and ALAC albums come in.
//!
//! Written here rather than pulled in: a book needs the AAC frames and the
//! chapter marks, a small part of a general MP4 library, and none of the small
//! public-domain ones carry chapters at all.
//!
//! Memory is why this is not the usual "read the whole moov" parser. A
//! ten-hour book is about a million and a half AAC frames and its sample-size
//! table alone six megabytes. So the big tables (sample sizes, chunk offsets)
//! stay in the file and are read a slice at a time; only the small ones (chunk
//! map, time map, chapters, tags) are loaded.

use std::fs::File;

const MAX_TRACKS: usize = 8;
const MAX_CHAPTERS: usize = 2000;
const MAX_RUNS: u32 = 200_000; // ceiling on stsc/stts entries held in memory
const SIZE_WINDOW: u32 = 1024; // sample sizes cached at a time
const MAX_SMALL_BOX: u64 = 4 * 1024 * 1024;
const MAX_DEPTH: u32 = 12;
const MAX_FREEFORM: usize = 8;
/// ALACSpecificConfig: four bytes of version and flags in the `alac` box,
/// then these.
const ALAC_CONFIG_SIZE: usize = 24;

const fn fourcc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

/// Which of the two playable codecs the file holds. The extension does not
/// tell them apart; only the sample entry does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Codec {
    #[default]
    None,
    /// Sample entry `mp4a`, config in the esds.
    Aac,
    /// Sample entry `alac`, config in the `alac` box.
    Alac,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Chapter {
    /// Seconds from the start of the book.
    pub start: f64,
    pub title: String,
}

#[derive(Clone, Copy)]
struct ChunkRun {
    first_chunk: u32, // 1-based, as the file writes it
    samples_per_chunk: u32,
}

#[derive(Clone, Copy)]
struct TimeRun {
    count: u32,
    delta: u32,
}

#[derive(Default)]
struct Track {
    id: u32,
    handler: u32,
    timescale: u32,
    duration: u64,
    sample_count: u32,

    // The first non-empty edit: where the presentation starts in the media
    // (track timescale) and how long it runs (movie timescale).
    has_edit: bool,
    edit_media_time: i64,
    edit_duration: u64,

    // Sample sizes: one number for all, or a table left in the file.
    uniform_size: u32,
    size_table_off: u64,
    size_field_bits: u32,

    // Chunk offsets, likewise left in the file.
    chunk_table_off: u64,
    chunk_count: u32,
    chunk_64: bool,

    stsc: Vec<ChunkRun>,
    stts: Vec<TimeRun>,

    // The esds AudioSpecificConfig for AAC, the ALACSpecificConfig for ALAC:
    // what the decoder must know before the first frame.
    config: Vec<u8>,
    sr: u32,
    ch: u32,
    codec: Codec,

    // The declared bitrates in bits per second (0 when the file does not say,
    // which is legal). For the now-playing display: AAC has no bit depth.
    avg_bitrate: u32,
    max_bitrate: u32,

    chap_id: u32, // the text track this one takes its chapters from
}

#[derive(Default)]
struct SizeCache {
    sizes: Vec<u32>,
    first: u32,
    track: Option<usize>,
}

/// Where the next sample begins when it is the one after the last: see
/// `frame_location` for why this decides whether a book plays at all.
#[derive(Default)]
struct Seq {
    track: Option<usize>,
    index: u32,
    offset: u64,
    chunk_end: u32,
}

struct BoxHead {
    kind: u32,
    content: u64,   // where the payload starts
    next: u64,      // where the following box starts
    body_size: u64, // payload length
}

/// An open MP4 file.
pub struct Mp4 {
    file: File,
    file_size: u64,
    tracks: Vec<Track>,
    audio: usize,
    movie_timescale: u32,
    itunsmpb: String,

    chapters: Vec<Chapter>,

    title: String,
    artist: String,
    album_artist: String,
    compilation: bool,
    album: String,
    genre: String,
    year: i32,
    track_number: u32,
    disc_number: u32,
    series: String,
    series_part: String,
    lyrics: Option<String>,
    description: Option<String>,
    description_rank: u8,

    cover: Option<(u64, u32, bool)>,
    freeform: Vec<(String, String)>,

    cache: SizeCache,
    seq: Seq,
}

fn be16(p: &[u8]) -> u16 {
    u16::from_be_bytes([p[0], p[1]])
}
fn be32(p: &[u8]) -> u32 {
    u32::from_be_bytes(p[..4].try_into().unwrap())
}
fn be64(p: &[u8]) -> u64 {
    u64::from_be_bytes(p[..8].try_into().unwrap())
}

/// Text from a tag value as the C code holds it in a `size`-byte field: up to
/// the first NUL, at most `size - 1` bytes, cut on a character boundary.
fn text(bytes: &[u8], size: usize) -> String {
    let bytes = &bytes[..bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len())];
    let mut bytes = &bytes[..bytes.len().min(size - 1)];
    if let Err(e) = std::str::from_utf8(bytes) {
        if e.error_len().is_none() {
            bytes = &bytes[..e.valid_up_to()];
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

const GENRES: &[&str] = &[
    "Blues", "Classic Rock", "Country", "Dance", "Disco", "Funk", "Grunge", "Hip-Hop", "Jazz", "Metal", "New Age",
    "Oldies", "Other", "Pop", "R&B", "Rap", "Reggae", "Rock", "Techno", "Industrial", "Alternative", "Ska",
    "Death Metal", "Pranks", "Soundtrack", "Euro-Techno", "Ambient", "Trip-Hop", "Vocal", "Jazz+Funk", "Fusion",
    "Trance", "Classical", "Instrumental", "Acid", "House", "Game", "Sound Clip", "Gospel", "Noise", "AlternRock",
    "Bass", "Soul", "Punk", "Space", "Meditative", "Instrumental Pop", "Instrumental Rock", "Ethnic", "Gothic",
    "Darkwave", "Techno-Industrial", "Electronic", "Pop-Folk", "Eurodance", "Dream", "Southern Rock", "Comedy",
    "Cult", "Gangsta", "Top 40", "Christian Rap", "Pop/Funk", "Jungle", "Native American", "Cabaret", "New Wave",
    "Psychadelic", "Rave", "Showtunes", "Trailer", "Lo-Fi", "Tribal", "Acid Punk", "Acid Jazz", "Polka", "Retro",
    "Musical", "Rock & Roll", "Hard Rock", "Audiobook",
];

/// MPEG-4 descriptor lengths: 7-bit groups, the high bit meaning "another
/// byte follows".
fn descriptor_len(b: &[u8], pos: &mut usize) -> u32 {
    let mut value = 0u32;
    for _ in 0..4 {
        let Some(&c) = b.get(*pos) else { break };
        *pos += 1;
        value = (value << 7) | (c & 0x7F) as u32;
        if c & 0x80 == 0 {
            break;
        }
    }
    value
}

fn parse_esds(t: &mut Track, b: &[u8]) {
    let len = b.len();
    let mut pos = 4; // version + flags
    while pos < len {
        let tag = b[pos];
        pos += 1;
        let mut size = descriptor_len(b, &mut pos) as usize;
        if pos + size > len {
            size = len.saturating_sub(pos);
        }
        match tag {
            0x03 => {
                // ES_Descriptor: descend, past its optional fields.
                let mut p = pos;
                if p + 3 > len {
                    return;
                }
                let flags = b[p + 2];
                p += 3;
                if flags & 0x80 != 0 {
                    p += 2; // dependsOn_ES_ID
                }
                if flags & 0x40 != 0 {
                    if p >= len {
                        return;
                    }
                    p += 1 + b[p] as usize; // URL
                }
                if flags & 0x20 != 0 {
                    p += 2; // OCR_ES_Id
                }
                pos = p;
            }
            0x04 => {
                // DecoderConfigDescriptor: objectType (1), streamType (1),
                // bufferSizeDB (3), maxBitrate (4), avgBitrate (4); descend.
                if pos + 13 > len {
                    return;
                }
                t.max_bitrate = be32(&b[pos + 5..]);
                t.avg_bitrate = be32(&b[pos + 9..]);
                pos += 13;
            }
            0x05 => {
                // DecoderSpecificInfo: the AudioSpecificConfig itself.
                if size > 0 && size <= 64 {
                    t.config = b[pos..pos + size].to_vec();
                }
                return;
            }
            _ => pos += size,
        }
    }
}

/// The rate and channel count as the AudioSpecificConfig states them: the
/// sample entry's 16.16 rate cannot hold 88200 and up, and lies about SBR.
fn parse_asc(t: &mut Track) {
    const RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];
    let a = &t.config;
    if a.len() < 2 {
        return;
    }
    let at = |i: usize| a.get(i).copied().unwrap_or(0) as u32;
    let bits = at(0) << 24 | at(1) << 16 | at(2) << 8 | at(3);
    let mut used = 5;
    if bits >> 27 == 31 {
        used = 11; // escaped object type
    }
    let index = (bits >> (32 - used - 4)) & 0x0F;
    used += 4;
    let set_ch = |t: &mut Track, ch: u32| {
        if (1..=7).contains(&ch) {
            t.ch = if ch == 7 { 8 } else { ch };
        }
    };
    if index == 0x0F {
        if a.len() < 5 {
            return;
        }
        // 24 explicit bits, which may straddle the four bytes above.
        let n = a.len().min(8);
        let wide = a[..n].iter().fold(0u64, |w, &b| w << 8 | b as u64);
        let total = n as u32 * 8;
        let rate = ((wide >> (total - used - 24)) & 0xFF_FFFF) as u32;
        used += 24;
        let ch = ((wide >> (total - used - 4)) & 0x0F) as u32;
        if rate != 0 {
            t.sr = rate;
        }
        set_ch(t, ch);
        return;
    }
    if let Some(&r) = RATES.get(index as usize) {
        t.sr = r;
    }
    set_ch(t, (bits >> (32 - used - 4)) & 0x0F);
}

impl Mp4 {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.read_exact_at(buf, off).is_ok()
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            let mut done = 0;
            while done < buf.len() {
                match self.file.seek_read(&mut buf[done..], off + done as u64) {
                    Ok(0) | Err(_) => return false,
                    Ok(n) => done += n,
                }
            }
            true
        }
    }

    fn read_box(&self, off: u64, limit: u64) -> Option<BoxHead> {
        if off + 8 > limit {
            return None;
        }
        let mut head = [0u8; 16];
        if !self.read_at(off, &mut head[..8]) {
            return None;
        }
        let mut size = be32(&head) as u64;
        let kind = be32(&head[4..]);
        let mut content = off + 8;
        if size == 1 {
            if off + 16 > limit || !self.read_at(off + 8, &mut head[8..]) {
                return None;
            }
            size = be64(&head[8..]);
            content = off + 16;
        } else if size == 0 {
            size = limit - off; // "to the end of the enclosing box"
        }
        if size < content - off || off + size > limit {
            return None;
        }
        Some(BoxHead { kind, content, body_size: size - (content - off), next: off + size })
    }

    /// A whole box body; only ever for the small ones.
    fn load_box(&self, b: &BoxHead) -> Option<Vec<u8>> {
        if b.body_size == 0 || b.body_size > MAX_SMALL_BOX {
            return None;
        }
        let mut buf = vec![0u8; b.body_size as usize];
        self.read_at(b.content, &mut buf).then_some(buf)
    }

    /// Loads the configuration box and hands it to the right parser. The same
    /// box can sit in two places -- a child of the sample entry, or in `wave`.
    fn take_codec_config(&self, t: &mut Track, b: &BoxHead, codec: Codec) {
        let Some(body) = self.load_box(b) else { return };
        if codec == Codec::Alac {
            if body.len() >= 4 + ALAC_CONFIG_SIZE {
                t.config = body[4..4 + ALAC_CONFIG_SIZE].to_vec();
            }
        } else {
            parse_esds(t, &body);
        }
    }

    fn parse_stsd(&self, t: &mut Track, stsd: &BoxHead) {
        let mut head = [0u8; 8];
        if stsd.body_size < 8 || !self.read_at(stsd.content, &mut head) {
            return;
        }
        let mut pos = stsd.content + 8;
        let end = stsd.content + stsd.body_size;
        for _ in 0..be32(&head[4..]) {
            let Some(entry) = self.read_box(pos, end) else { return };
            pos = entry.next;
            // The two playable sample entries; a .m4a can hold either.
            let codec = match entry.kind {
                k if k == fourcc(b"mp4a") => Codec::Aac,
                k if k == fourcc(b"alac") => Codec::Alac,
                _ => continue,
            };
            // AudioSampleEntry: 6 reserved + 2 data ref + 8 version block +
            // 2 channels + 2 sample size + 4 reserved + 4 rate (16.16).
            let mut audio = [0u8; 28];
            if entry.body_size < 28 || !self.read_at(entry.content, &mut audio) {
                continue;
            }
            t.ch = be16(&audio[16..]) as u32;
            t.sr = be32(&audio[24..]) >> 16;
            t.codec = codec;
            // `esds` for AAC, `alac` for ALAC (named like the entry holding it,
            // as Apple writes it); directly, or wrapped in QuickTime's `wave`.
            let want = if codec == Codec::Alac { fourcc(b"alac") } else { fourcc(b"esds") };
            let mut child = entry.content + 28;
            let child_end = entry.content + entry.body_size;
            while child < child_end {
                let Some(c) = self.read_box(child, child_end) else { break };
                if c.kind == want {
                    self.take_codec_config(t, &c, codec);
                } else if c.kind == fourcc(b"wave") {
                    let mut g = c.content;
                    let g_end = c.content + c.body_size;
                    while g < g_end {
                        let Some(inner) = self.read_box(g, g_end) else { break };
                        if inner.kind == want {
                            self.take_codec_config(t, &inner, codec);
                        }
                        g = inner.next;
                    }
                }
                child = c.next;
            }
            // The ASC corrects what the sample entry gets wrong (SBR, PS).
            if codec == Codec::Aac {
                parse_asc(t);
            }
            return;
        }
    }

    /// Keeps the summary when it outranks what is held; capped at 8 KB.
    fn set_description(&mut self, value: &[u8], rank: u8) {
        if value.is_empty() || rank <= self.description_rank {
            return;
        }
        let v = &value[..value.len().min(8192)];
        self.description = Some(text(v, v.len() + 1));
        self.description_rank = rank;
    }

    fn parse_ilst(&mut self, ilst: &BoxHead) {
        let mut pos = ilst.content;
        let end = ilst.content + ilst.body_size;
        while pos < end {
            let Some(item) = self.read_box(pos, end) else { return };
            pos = item.next;

            // A freeform tag: `mean`, `name` and `data` boxes, walked rather than
            // read positionally because taggers disagree about the order.
            if item.kind == fourcc(b"----") {
                let (mut name, mut value) = (String::new(), String::new());
                let mut child = item.content;
                let child_end = item.content + item.body_size;
                while child < child_end {
                    let Some(c) = self.read_box(child, child_end) else { break };
                    if c.kind == fourcc(b"name") && c.body_size > 4 {
                        let mut buf = vec![0u8; ((c.body_size - 4) as usize).min(64)];
                        if self.read_at(c.content + 4, &mut buf) {
                            name = text(&buf, 40);
                        }
                    } else if c.kind == fourcc(b"data") && c.body_size > 8 {
                        let mut buf = vec![0u8; ((c.body_size - 8) as usize).min(255)];
                        if self.read_at(c.content + 8, &mut buf) {
                            value = text(&buf, 256);
                        }
                    }
                    child = c.next;
                }
                if name.is_empty() || value.is_empty() {
                    continue;
                }
                if name.eq_ignore_ascii_case("iTunSMPB") {
                    self.itunsmpb = text(value.as_bytes(), 160);
                } else if name.eq_ignore_ascii_case("SERIES") {
                    self.series = value;
                } else if name.eq_ignore_ascii_case("SERIES-PART") || name.eq_ignore_ascii_case("SERIES_PART") {
                    self.series_part = text(value.as_bytes(), 32);
                } else if self.freeform.len() < MAX_FREEFORM {
                    self.freeform.push((name, text(value.as_bytes(), 40)));
                }
                continue;
            }

            // Every other item holds one `data` box: 4 bytes type, 4 locale, payload.
            let Some(data) = self.read_box(item.content, item.content + item.body_size) else { continue };
            if data.kind != fourcc(b"data") || data.body_size < 8 {
                continue;
            }
            if item.kind == fourcc(b"covr") {
                let mut head = [0u8; 8];
                if self.read_at(data.content, &mut head) {
                    let kind = be32(&head) & 0x00FF_FFFF;
                    self.cover = Some((data.content + 8, (data.body_size - 8) as u32, kind == 14));
                }
                continue;
            }
            let Some(body) = self.load_box(&data) else { continue };
            let v = &body[8..];
            match &item.kind.to_be_bytes() {
                b"\xA9nam" => self.title = text(v, 256),
                b"\xA9ART" => self.artist = text(v, 256),
                b"aART" => self.album_artist = text(v, 256),
                // A one-byte integer, 1 on a compilation.
                b"cpil" => self.compilation = v.last().is_some_and(|&b| b != 0),
                b"\xA9alb" => self.album = text(v, 256),
                b"\xA9gen" => self.genre = text(v, 128),
                b"\xA9lyr" => {
                    if self.lyrics.is_none() && !v.is_empty() {
                        self.lyrics = Some(text(v, v.len() + 1));
                    }
                }
                // The long description wins over the short, which wins over a comment.
                b"ldes" => self.set_description(v, 3),
                b"desc" => self.set_description(v, 2),
                b"\xA9cmt" => self.set_description(v, 1),
                // The movement pair, which audiobook taggers use for the series.
                b"\xA9mvn" => {
                    if self.series.is_empty() {
                        self.series = text(v, 256);
                    }
                }
                b"\xA9mvi" => {
                    if self.series_part.is_empty() && v.len() >= 2 {
                        self.series_part = be16(&v[v.len() - 2..]).to_string();
                    }
                }
                b"gnre" => {
                    if v.len() >= 2 {
                        let i = be16(v) as usize;
                        if (1..=GENRES.len()).contains(&i) {
                            self.genre = GENRES[i - 1].to_owned();
                        }
                    }
                }
                // atoi: leading digits, 0 when there are none.
                b"\xA9day" => self.year = crate::core::utils::strtoll(&text(v, 32)).unwrap_or(0) as i32,
                // trkn and disk: a 16-bit pad, the number, then the total.
                b"trkn" => {
                    if v.len() >= 4 {
                        self.track_number = be16(&v[2..]) as u32;
                    }
                }
                b"disk" => {
                    if v.len() >= 4 {
                        self.disc_number = be16(&v[2..]) as u32;
                    }
                }
                _ => {}
            }
        }
    }

    fn add_chapter(&mut self, start: f64, title: String) {
        if self.chapters.len() < MAX_CHAPTERS {
            self.chapters.push(Chapter { start: start.max(0.0), title: text(title.as_bytes(), 192) });
        }
    }

    /// Nero's list, the one most conversion tools write.
    fn parse_chpl(&mut self, b: &BoxHead) {
        let Some(b) = self.load_box(b) else { return };
        if b.len() < 5 {
            return;
        }
        let mut pos = if b[0] != 0 { 8 } else { 4 }; // v1: a word nobody documented
        if pos >= b.len() {
            return;
        }
        let count = b[pos];
        pos += 1;
        for _ in 0..count {
            if pos + 9 > b.len() {
                break;
            }
            let start = be64(&b[pos..]);
            let name_len = b[pos + 8] as usize;
            pos += 9;
            if pos + name_len > b.len() {
                break;
            }
            let title = text(&b[pos..pos + name_len], 192);
            pos += name_len;
            self.add_chapter(start as f64 / 10_000_000.0, title); // 100 ns units
        }
    }

    /// QuickTime's way: a text track the audio track points at, one sample
    /// per chapter, each holding its title.
    fn parse_chapter_track(&mut self, index: usize) {
        let count = (self.tracks[index].sample_count as usize).min(MAX_CHAPTERS) as u32;
        let (mut ticks, mut run, mut in_run) = (0u64, 0usize, 0u32);
        for i in 0..count {
            let Some((offset, size)) = self.frame_location(index, i) else { break };
            let mut title = String::new();
            let mut head = [0u8; 2];
            if size >= 2 && self.read_at(offset, &mut head) {
                let n = (be16(&head) as u32).min(size - 2).min(191) as usize;
                let mut buf = vec![0u8; n];
                if n > 0 && self.read_at(offset + 2, &mut buf) {
                    // A byte-order mark means UTF-16, not carried into the
                    // interface: an empty title beats mojibake.
                    let bom = n >= 2 && matches!((buf[0], buf[1]), (0xFE, 0xFF) | (0xFF, 0xFE));
                    if !bom {
                        title = text(&buf, 192);
                    }
                }
            }
            // An unnamed chapter is handed over unnamed: naming it is the job of
            // whoever shows it, the only place that knows the language.
            let t = &self.tracks[index];
            let when = if t.timescale != 0 { ticks as f64 / t.timescale as f64 } else { 0.0 };
            while run < t.stts.len() && in_run >= t.stts[run].count {
                run += 1;
                in_run = 0;
            }
            if run < t.stts.len() {
                ticks += t.stts[run].delta as u64;
                in_run += 1;
            }
            self.add_chapter(when, title);
        }
    }

    fn parse_boxes(&mut self, start: u64, end: u64, current: Option<usize>, depth: u32) {
        if depth > MAX_DEPTH {
            return;
        }
        let mut pos = start;
        while pos < end {
            let Some(b) = self.read_box(pos, end) else { return };
            let next = b.next;
            let body_end = b.content + b.body_size;
            let kind = b.kind.to_be_bytes();
            match &kind {
                b"moov" | b"mdia" | b"minf" | b"stbl" | b"udta" | b"tref" | b"edts" => {
                    self.parse_boxes(b.content, body_end, current, depth + 1)
                }
                b"trak" => {
                    if self.tracks.len() < MAX_TRACKS {
                        self.tracks.push(Track::default());
                        let i = self.tracks.len() - 1;
                        self.parse_boxes(b.content, body_end, Some(i), depth + 1);
                    }
                }
                b"mvhd" => {
                    let mut h = [0u8; 24];
                    if self.read_at(b.content, &mut h) {
                        self.movie_timescale = if h[0] == 1 { be32(&h[20..]) } else { be32(&h[12..]) };
                    }
                }
                b"meta" => {
                    // A FullBox, except in files QuickTime wrote, where the four
                    // version bytes are absent: told apart by looking for a box
                    // type where the first child should be.
                    let mut probe = [0u8; 8];
                    let mut child = b.content + 4;
                    if b.body_size >= 8 && self.read_at(b.content, &mut probe) {
                        let maybe = &probe[4..8];
                        if maybe == b"hdlr" || maybe == b"ilst" || maybe == b"keys" {
                            child = b.content;
                        }
                    }
                    self.parse_boxes(child, body_end, current, depth + 1);
                }
                b"ilst" => self.parse_ilst(&b),
                b"chpl" => self.parse_chpl(&b),
                _ => {
                    if let Some(i) = current {
                        self.parse_track_box(i, &b);
                    }
                }
            }
            if next <= pos {
                return; // a zero-length box would spin forever
            }
            pos = next;
        }
    }

    /// The boxes that describe the track `i` they sit in.
    fn parse_track_box(&mut self, i: usize, b: &BoxHead) {
        let kind = b.kind.to_be_bytes();
        let mut t = std::mem::take(&mut self.tracks[i]);
        match &kind {
            // Only the first edit that is not an empty one: an encoder writes a
            // single edit whose media time is its priming.
            b"elst" if !t.has_edit => {
                let mut h = [0u8; 20];
                if self.read_at(b.content, &mut h[..8]) {
                    let entries = be32(&h[4..]);
                    let v1 = h[0] == 1;
                    let size = if v1 { 20 } else { 12 };
                    for e in 0..entries.min(4) {
                        if !self.read_at(b.content + 8 + e as u64 * size as u64, &mut h[..size]) {
                            break;
                        }
                        let media_time = if v1 { be64(&h[8..]) as i64 } else { be32(&h[4..]) as i32 as i64 };
                        if media_time < 0 {
                            continue; // an empty edit
                        }
                        t.edit_duration = if v1 { be64(&h) } else { be32(&h) as u64 };
                        t.edit_media_time = media_time;
                        t.has_edit = true;
                        break;
                    }
                }
            }
            b"tkhd" => {
                let mut h = [0u8; 24];
                if self.read_at(b.content, &mut h) {
                    t.id = if h[0] == 1 { be32(&h[20..]) } else { be32(&h[12..]) };
                }
            }
            b"mdhd" => {
                let mut h = [0u8; 32];
                if self.read_at(b.content, &mut h) {
                    if h[0] == 1 {
                        t.timescale = be32(&h[20..]);
                        t.duration = be64(&h[24..]);
                    } else {
                        t.timescale = be32(&h[12..]);
                        t.duration = be32(&h[16..]) as u64;
                    }
                }
            }
            b"hdlr" => {
                let mut h = [0u8; 12];
                if self.read_at(b.content, &mut h) {
                    t.handler = be32(&h[8..]);
                }
            }
            b"chap" if b.body_size >= 4 => {
                let mut h = [0u8; 4];
                if self.read_at(b.content, &mut h) {
                    t.chap_id = be32(&h);
                }
            }
            b"stsd" => self.parse_stsd(&mut t, b),
            b"stts" | b"stsc" => {
                if let Some(body) = self.load_box(b) {
                    let width = if &kind == b"stts" { 8 } else { 12 };
                    if body.len() >= 8 {
                        let mut n = be32(&body[4..]);
                        if n == 0 || n > MAX_RUNS || 8 + n as usize * width > body.len() {
                            n = ((body.len() - 8) / width) as u32;
                        }
                        if n > 0 && n <= MAX_RUNS {
                            let rows = body[8..8 + n as usize * width].chunks_exact(width);
                            if width == 8 {
                                t.stts = rows.map(|r| TimeRun { count: be32(r), delta: be32(&r[4..]) }).collect();
                            } else {
                                t.stsc = rows
                                    .map(|r| ChunkRun { first_chunk: be32(r), samples_per_chunk: be32(&r[4..]) })
                                    .collect();
                            }
                        }
                    }
                }
            }
            b"stsz" | b"stz2" if b.body_size >= 12 => {
                let mut h = [0u8; 12];
                if self.read_at(b.content, &mut h) {
                    if &kind == b"stsz" {
                        t.uniform_size = be32(&h[4..]);
                        t.size_field_bits = 32;
                    } else {
                        t.uniform_size = 0;
                        t.size_field_bits = h[7] as u32; // 4, 8 or 16
                    }
                    t.sample_count = be32(&h[8..]);
                    t.size_table_off = b.content + 12;
                }
            }
            b"stco" | b"co64" if b.body_size >= 8 => {
                let mut h = [0u8; 8];
                if self.read_at(b.content, &mut h) {
                    t.chunk_count = be32(&h[4..]);
                    t.chunk_table_off = b.content + 8;
                    t.chunk_64 = &kind == b"co64";
                }
            }
            _ => {}
        }
        self.tracks[i] = t;
    }

    // -----------------------------------------------------------------------
    // Locating a sample
    // -----------------------------------------------------------------------

    fn size_at(&mut self, ti: usize, index: u32) -> Option<u32> {
        let t = &self.tracks[ti];
        if t.uniform_size != 0 {
            return Some(t.uniform_size);
        }
        if index >= t.sample_count || t.size_field_bits == 0 {
            return None;
        }
        let c = &self.cache;
        if c.track != Some(ti) || index < c.first || index >= c.first + c.sizes.len() as u32 {
            let bits = t.size_field_bits;
            // Four-bit entries come two per byte: start on a byte boundary.
            let first = if bits == 4 { index & !1 } else { index };
            let want = (t.sample_count - first).min(SIZE_WINDOW) as usize;
            let (bytes, off) = match bits {
                32 => (want * 4, t.size_table_off + first as u64 * 4),
                16 => (want * 2, t.size_table_off + first as u64 * 2),
                8 => (want, t.size_table_off + first as u64),
                4 => (want.div_ceil(2), t.size_table_off + first as u64 / 2),
                _ => return None,
            };
            let mut raw = vec![0u8; bytes];
            if !self.read_at(off, &mut raw) {
                return None;
            }
            let sizes = (0..want)
                .map(|i| match bits {
                    32 => be32(&raw[i * 4..]),
                    16 => be16(&raw[i * 2..]) as u32,
                    8 => raw[i] as u32,
                    _ => (if i & 1 != 0 { raw[i / 2] & 0x0F } else { raw[i / 2] >> 4 }) as u32,
                })
                .collect();
            self.cache = SizeCache { sizes, first, track: Some(ti) };
        }
        Some(self.cache.sizes[(index - self.cache.first) as usize])
    }

    fn chunk_offset(&self, t: &Track, chunk: u32) -> Option<u64> {
        if chunk == 0 || chunk > t.chunk_count {
            return None;
        }
        let mut b = [0u8; 8];
        if t.chunk_64 {
            self.read_at(t.chunk_table_off + (chunk - 1) as u64 * 8, &mut b).then(|| be64(&b))
        } else {
            self.read_at(t.chunk_table_off + (chunk - 1) as u64 * 4, &mut b[..4]).then(|| be32(&b) as u64)
        }
    }

    /// Where sample `index` of a track lives, and how long it is.
    ///
    /// The fast path is not a nicety: a sample's offset is its chunk's plus
    /// the sizes of every sample before it in that chunk, ffmpeg writes chunks
    /// of five and a half thousand samples, and working that out afresh for
    /// every frame re-reads about a megabyte a second off the card. Playback
    /// asks for N+1 after N, so the answer is carried forward.
    fn frame_location(&mut self, ti: usize, index: u32) -> Option<(u64, u32)> {
        {
            let t = &self.tracks[ti];
            if index >= t.sample_count || t.stsc.is_empty() || t.chunk_count == 0 {
                return None;
            }
        }
        if self.seq.track == Some(ti) && self.seq.index == index && index < self.seq.chunk_end {
            let size = self.size_at(ti, index)?;
            let offset = self.seq.offset;
            self.seq.index = index + 1;
            self.seq.offset += size as u64;
            return Some((offset, size));
        }

        // The chunk map, run by run: a handful of runs even in a long book.
        let t = &self.tracks[ti];
        let mut seen = 0u64;
        let mut hit = None;
        for (r, run) in t.stsc.iter().enumerate() {
            let (first, spc) = (run.first_chunk, run.samples_per_chunk);
            let last = t.stsc.get(r + 1).map_or(t.chunk_count + 1, |n| n.first_chunk);
            if spc == 0 || last <= first {
                continue;
            }
            let in_run = (last - first) as u64 * spc as u64;
            if (index as u64) < seen + in_run {
                let k = ((index as u64 - seen) / spc as u64) as u32;
                let chunk_first = (seen + k as u64 * spc as u64) as u32;
                hit = Some((first + k, chunk_first, chunk_first + spc));
                break;
            }
            seen += in_run;
        }
        let (chunk, chunk_first, chunk_end) = hit?;
        let mut base = self.chunk_offset(&self.tracks[ti], chunk)?;
        for i in chunk_first..index {
            base += self.size_at(ti, i)? as u64;
        }
        let size = self.size_at(ti, index)?;
        self.seq = Seq { track: Some(ti), index: index + 1, offset: base + size as u64, chunk_end };
        Some((base, size))
    }

    // -----------------------------------------------------------------------
    // Public interface
    // -----------------------------------------------------------------------

    /// Opens and reads the structure. `None` when it is not an MP4, has no
    /// audio track, or that track is neither AAC nor ALAC.
    pub fn open(path: &str) -> Option<Mp4> {
        let file = File::open(path).ok()?;
        let file_size = file.metadata().ok()?.len();
        if file_size == 0 {
            return None;
        }
        let mut m = Mp4 {
            file,
            file_size,
            tracks: Vec::new(),
            audio: 0,
            movie_timescale: 0,
            itunsmpb: String::new(),
            chapters: Vec::new(),
            title: String::new(),
            artist: String::new(),
            album_artist: String::new(),
            compilation: false,
            album: String::new(),
            genre: String::new(),
            year: 0,
            track_number: 0,
            disc_number: 0,
            series: String::new(),
            series_part: String::new(),
            lyrics: None,
            description: None,
            description_rank: 0,
            cover: None,
            freeform: Vec::new(),
            cache: SizeCache::default(),
            seq: Seq::default(),
        };
        m.parse_boxes(0, m.file_size, None, 0);
        m.audio = m.tracks.iter().position(|t| {
            t.handler == fourcc(b"soun") && t.codec != Codec::None && !t.config.is_empty() && t.sample_count > 0
        })?;

        // Chapters: the audio track's own text track if it names one, else
        // whatever `chpl` already put in the list.
        let chap = m.tracks[m.audio].chap_id;
        if chap != 0 && m.chapters.is_empty() {
            if let Some(i) = m.tracks.iter().position(|t| t.id == chap && t.sample_count > 0) {
                m.parse_chapter_track(i);
            }
        }
        m.chapters.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap_or(std::cmp::Ordering::Equal));
        // A mark past the end is not a chapter anybody can reach (a chapter
        // file written for a longer edit of the same book).
        let length = m.duration_seconds();
        if length > 0.0 {
            while m.chapters.last().is_some_and(|c| c.start >= length) {
                m.chapters.pop();
            }
        }
        // A single mark at zero is not a chapter list, it is the whole book.
        if m.chapters.len() == 1 && m.chapters[0].start <= 0.001 {
            m.chapters.clear();
        }
        Some(m)
    }

    fn track(&self) -> &Track {
        &self.tracks[self.audio]
    }

    /// Which decoder this file needs.
    pub fn codec(&self) -> Codec {
        self.track().codec
    }

    /// Whether the file holds real video: a 'vide' track of more than one
    /// frame. One frame is cover art written as a video track, which some
    /// encoders do, and must not disqualify an album.
    pub fn has_video(&self) -> bool {
        self.tracks.iter().any(|t| t.handler == fourcc(b"vide") && t.sample_count > 1)
    }

    /// The decoder config: AudioSpecificConfig for AAC, ALACSpecificConfig
    /// (24 bytes) for ALAC.
    pub fn audio_config(&self) -> &[u8] {
        &self.track().config
    }
    pub fn channels(&self) -> u32 {
        self.track().ch
    }
    /// As declared; SBR may double it.
    pub fn sample_rate(&self) -> u32 {
        self.track().sr
    }

    pub fn duration_seconds(&self) -> f64 {
        let t = self.track();
        if t.timescale == 0 {
            return 0.0;
        }
        let ticks = if t.duration != 0 {
            t.duration
        } else {
            t.stts.iter().map(|r| r.count as u64 * r.delta as u64).sum()
        };
        ticks as f64 / t.timescale as f64
    }

    /// Priming and music length in the track's timescale, from iTunSMPB,
    /// else from the edit list: `(priming, length, timescale)`.
    pub fn gapless(&self) -> Option<(u64, u64, u32)> {
        let t = self.track();
        if t.timescale == 0 {
            return None;
        }
        // " 00000000 00000840 000001CA 00000000003F31F6 ...": zero, priming,
        // padding, then the real length, all in hex.
        let f: Vec<u64> = self.itunsmpb.split_whitespace().take(4).map_while(|w| u64::from_str_radix(w, 16).ok()).collect();
        if f.len() == 4 && f[3] > 0 {
            return Some((f[1], f[3], t.timescale));
        }
        if t.has_edit && self.movie_timescale > 0 && t.edit_duration > 0 {
            return Some((
                t.edit_media_time as u64,
                t.edit_duration * t.timescale as u64 / self.movie_timescale as u64,
                t.timescale,
            ));
        }
        None
    }

    /// The frames ("samples" in the container's language).
    pub fn frame_count(&self) -> u32 {
        self.track().sample_count
    }

    /// The esds bitrate in kbps, rounded; the average, else the maximum (many
    /// encoders fill in only that, and for CBR they are the same). 0 when the
    /// file does not say. Meaningless for ALAC.
    pub fn bitrate_kbps(&self) -> u32 {
        let t = self.track();
        let bps = if t.avg_bitrate != 0 { t.avg_bitrate } else { t.max_bitrate };
        ((bps as u64 + 500) / 1000) as u32
    }

    /// The largest frame when every frame is the same length, else 0: finding
    /// the real maximum means reading the whole size table.
    pub fn max_frame_size(&self) -> u32 {
        self.track().uniform_size
    }

    /// Copies frame `index` into `buf`. `Ok(len)`, `Err(Some(size))` when it
    /// does not fit, `Err(None)` on failure.
    pub fn read_frame(&mut self, index: u32, buf: &mut [u8]) -> Result<usize, Option<u32>> {
        let (offset, size) = self.frame_location(self.audio, index).ok_or(None)?;
        if size == 0 {
            return Err(None);
        }
        if size as usize > buf.len() {
            return Err(Some(size));
        }
        if !self.read_at(offset, &mut buf[..size as usize]) {
            return Err(None);
        }
        Ok(size as usize)
    }

    /// When frame `index` starts, in seconds.
    pub fn frame_time(&self, index: u32) -> f64 {
        let t = self.track();
        if t.timescale == 0 {
            return 0.0;
        }
        let (mut ticks, mut seen) = (0u64, 0u64);
        for r in &t.stts {
            let count = r.count as u64;
            if (index as u64) < seen + count {
                ticks += (index as u64 - seen) * r.delta as u64;
                break;
            }
            seen += count;
            ticks += count * r.delta as u64;
        }
        ticks as f64 / t.timescale as f64
    }

    /// Which frame covers `secs`.
    pub fn frame_at_time(&self, secs: f64) -> u32 {
        let t = self.track();
        if t.timescale == 0 || secs <= 0.0 {
            return 0;
        }
        let want = (secs * t.timescale as f64) as u64;
        let (mut ticks, mut seen) = (0u64, 0u64);
        let last = t.sample_count.saturating_sub(1);
        for r in &t.stts {
            let (count, delta) = (r.count as u64, r.delta as u64);
            if delta == 0 {
                seen += count;
                continue;
            }
            let span = count * delta;
            if want < ticks + span {
                return (seen + (want - ticks) / delta).min(last as u64) as u32;
            }
            ticks += span;
            seen += count;
        }
        last
    }

    /// Chapters from Nero's `chpl` or the QuickTime text track: sorted, and
    /// empty when the file has none.
    pub fn chapters(&self) -> &[Chapter] {
        &self.chapters
    }

    /// Which chapter contains `secs`; `None` without chapters.
    pub fn chapter_at_time(&self, secs: f64) -> Option<usize> {
        if self.chapters.is_empty() {
            return None;
        }
        Some(self.chapters.iter().take_while(|c| c.start <= secs + 0.001).count().saturating_sub(1))
    }

    pub fn title(&self) -> &str {
        &self.title
    }
    pub fn artist(&self) -> &str {
        &self.artist
    }
    pub fn album_artist(&self) -> &str {
        &self.album_artist
    }
    pub fn compilation(&self) -> bool {
        self.compilation
    }
    pub fn album(&self) -> &str {
        &self.album
    }
    pub fn genre(&self) -> &str {
        &self.genre
    }
    pub fn year(&self) -> i32 {
        self.year
    }
    pub fn track_number(&self) -> u32 {
        self.track_number
    }
    /// The `disk` atom's first half; 0 without one.
    pub fn disc_number(&self) -> u32 {
        self.disc_number
    }
    /// ----:SERIES, else the movement name.
    pub fn series(&self) -> &str {
        &self.series
    }
    /// ----:SERIES-PART, else the movement number.
    pub fn series_part(&self) -> &str {
        &self.series_part
    }
    pub fn lyrics(&self) -> Option<&str> {
        self.lyrics.as_deref()
    }
    /// The summary: ldes (rank 3), else desc (2), else ©cmt (1).
    pub fn description(&self) -> Option<(&str, u8)> {
        self.description.as_deref().map(|d| (d, self.description_rank))
    }

    /// An iTunes freeform tag (ReplayGain on an .m4a lives only there);
    /// `name` matched without regard to case.
    pub fn freeform(&self, name: &str) -> Option<&str> {
        self.freeform.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// Cover art: `(offset, size, is_png)`, so the caller reads it itself.
    pub fn cover_art(&self) -> Option<(u64, u32, bool)> {
        self.cover.filter(|c| c.1 > 0)
    }
}

/// The same video judgement from a path, for deciding whether to index a
/// file. False when it is not a readable MP4: no video to keep out then.
pub fn file_has_video(path: &str) -> bool {
    Mp4::open(path).is_some_and(|m| m.has_video())
}

/// True when the file looks like an MP4 at all (reads the first box).
pub fn probe(path: &str) -> bool {
    use std::io::Read;
    let mut head = [0u8; 8];
    File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok()
        && matches!(&head[4..8], b"ftyp" | b"moov" | b"skip" | b"wide" | b"free" | b"mdat")
}

#[cfg(test)]
mod tests;
