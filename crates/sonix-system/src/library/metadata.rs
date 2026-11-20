//! `metadata.c`: a track's tags, whatever the format -- ID3v2 (2.2-2.4,
//! unsynchronised, compressed), ID3v1, APEv2, Vorbis comments (FLAC, Ogg,
//! Opus), MP4 atoms, RIFF INFO and id3 chunks, AIFF, CAF, DSF/DFF, CUE
//! tracks, and the ".tags" sidecar of cached streams. Fields are gathered as
//! bytes with the C's sizes, then cleaned to one-line UTF-8; text that only
//! claims Latin-1 is checked for UTF-8 and Windows-1251.

use crate::core::config;
use crate::decode::format::{self, Format};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicI8, Ordering::Relaxed};

const TITLE_SIZE: usize = 256;
const GENRE_SIZE: usize = 128;
const SERIES_SIZE: usize = 128;
const SERIES_PART_SIZE: usize = 32;
const LYRICS_MAX_BYTES: usize = 256 * 1024;
const DESCRIPTION_MAX_BYTES: usize = 8 * 1024;
const OGG_TEXT_MAX: usize = 64 * 1024;
const OGG_TEXT_LONG_MAX: u32 = 1024 * 1024;
const ID3_MAX_TEXT_FRAME: u32 = 512 * 1024;
const ID3_MAX_FRAMES: usize = 1024;
const ID3_MAX_TAGS: usize = 4;
const FLAC_MAX_BLOCKS: usize = 1024;
const FLAC_TEXT_MAX: u32 = 64 * 1024;
const FLAC_TEXT_LONG_MAX: u32 = 1024 * 1024;
const FLAC_KEY_MAX: usize = 64;
const CAF_INFO_MAX: u64 = 64 * 1024;

/// A track's tags, clean UTF-8 on one line each.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Metadata {
    pub title: String,
    /// The performer credited on this track.
    pub artist: String,
    /// TPE2 / ALBUMARTIST.
    pub album_artist: String,
    pub album: String,
    pub genre: String,
    pub track_number: i32,
    /// 0 when absent, read as disc one by whoever orders by it.
    pub disc_number: i32,
    pub year: i32,
    pub has_tags: bool,
    pub compilation: bool,
    pub series: String,
    /// As the tag holds it ("3", "2.5", "3/12").
    pub series_part: String,
    pub has_track_gain: bool,
    pub has_album_gain: bool,
    pub track_gain_db: f32,
    pub album_gain_db: f32,
    pub track_peak: f32,
    pub album_peak: f32,
}

/// The fields while being gathered: bytes, maybe not UTF-8 yet.
#[derive(Clone, Default)]
struct Raw {
    title: Vec<u8>,
    artist: Vec<u8>,
    album_artist: Vec<u8>,
    album: Vec<u8>,
    genre: Vec<u8>,
    series: Vec<u8>,
    series_part: Vec<u8>,
    track: i32,
    disc: i32,
    year: i32,
    compilation: bool,
    has_track_gain: bool,
    has_album_gain: bool,
    track_gain: f32,
    album_gain: f32,
    track_peak: f32,
    album_peak: f32,
}

/// Lyrics and the audiobook description, gathered only when asked for.
#[derive(Default)]
struct Extras {
    want_lyrics: bool,
    lyrics: Option<Vec<u8>>,
    want_desc: bool,
    desc: Option<String>,
    desc_rank: i32,
}

/// The standard ID3v1 list, Winamp's additions included.
const GENRES: &[&str] = &[
    "Blues", "Classic Rock", "Country", "Dance", "Disco", "Funk", "Grunge", "Hip-Hop", "Jazz", "Metal", "New Age", "Oldies", "Other", "Pop", "R&B", "Rap", "Reggae", "Rock", "Techno", "Industrial", "Alternative", "Ska", "Death Metal", "Pranks", "Soundtrack", "Euro-Techno", "Ambient", "Trip-Hop", "Vocal", "Jazz+Funk", "Fusion", "Trance", "Classical", "Instrumental", "Acid", "House", "Game", "Sound Clip", "Gospel", "Noise", "AlternRock", "Bass", "Soul", "Punk", "Space", "Meditative", "Instrumental Pop", "Instrumental Rock", "Ethnic", "Gothic", "Darkwave", "Techno-Industrial", "Electronic", "Pop-Folk", "Eurodance", "Dream", "Southern Rock", "Comedy", "Cult", "Gangsta", "Top 40", "Christian Rap", "Pop/Funk", "Jungle", "Native American", "Cabaret", "New Wave", "Psychedelic", "Rave", "Showtunes", "Trailer", "Lo-Fi", "Tribal", "Acid Punk", "Acid Jazz", "Polka", "Retro", "Musical", "Rock & Roll", "Hard Rock", "Folk", "Folk-Rock", "National Folk", "Swing", "Fast Fusion", "Bebop", "Latin", "Revival", "Celtic", "Bluegrass", "Avantgarde", "Gothic Rock", "Progressive Rock", "Psychedelic Rock", "Symphonic Rock", "Slow Rock", "Big Band", "Chorus", "Easy Listening", "Acoustic", "Humour", "Speech", "Chanson", "Opera", "Chamber Music", "Sonata", "Symphony", "Booty Bass", "Primus", "Porn Groove", "Satire", "Slow Jam", "Club", "Tango", "Samba", "Folklore", "Ballad", "Power Ballad", "Rhythmic Soul", "Freestyle", "Duet", "Punk Rock", "Drum Solo", "A Cappella", "Euro-House", "Dance Hall", "Goa", "Drum & Bass", "Club-House", "Hardcore", "Terror", "Indie", "BritPop", "Negerpunk", "Polsk Punk", "Beat", "Christian Gangsta Rap", "Heavy Metal", "Black Metal", "Crossover", "Contemporary Christian", "Christian Rock", "Merengue", "Salsa", "Thrash Metal", "Anime", "JPop", "Synthpop", "Abstract", "Art Rock", "Baroque", "Bhangra", "Big Beat", "Breakbeat", "Chillout", "Downtempo", "Dub", "EBM", "Eclectic", "Electro", "Electroclash", "Emo", "Experimental", "Garage", "Global", "IDM", "Illbient", "Industro-Goth", "Jam Band", "Krautrock", "Leftfield", "Lounge", "Math Rock", "New Romantic", "Nu-Breakz", "Post-Punk", "Post-Rock", "Psytrance", "Shoegaze", "Space Rock", "Trop Rock", "World Music", "Neoclassical", "Audiobook", "Audio Theatre", "Neue Deutsche Welle", "Podcast", "Indie Rock", "G-Funk", "Dubstep", "Garage Rock", "Psybient",
];

// ---------------------------------------------------------------------------
// small helpers
// ---------------------------------------------------------------------------

fn bounded(src: &[u8], size: usize) -> Vec<u8> {
    src[..src.len().min(size - 1)].to_vec()
}

/// strtol's reading of leading digits (sign allowed), 0 for none.
pub fn strtol(s: &[u8]) -> i32 {
    let mut i = 0;
    while i < s.len() && matches!(s[i], b' ' | b'\t' | b'\n' | b'\r') {
        i += 1;
    }
    let neg = s.get(i) == Some(&b'-');
    if matches!(s.get(i), Some(b'-') | Some(b'+')) {
        i += 1;
    }
    let mut v: i64 = 0;
    while i < s.len() && s[i].is_ascii_digit() {
        v = (v * 10 + (s[i] - b'0') as i64).min(i32::MAX as i64);
        i += 1;
    }
    (if neg { -v } else { v }) as i32
}

/// strtod's reading of a leading number; None when there is none.
fn strtod(s: &[u8]) -> Option<f64> {
    let t = String::from_utf8_lossy(s);
    let t = t.trim_start();
    let mut end = 0;
    let b = t.as_bytes();
    let mut seen_digit = false;
    if matches!(b.first(), Some(b'+') | Some(b'-')) {
        end = 1;
    }
    while end < b.len() && b[end].is_ascii_digit() {
        end += 1;
        seen_digit = true;
    }
    if end < b.len() && b[end] == b'.' {
        end += 1;
        while end < b.len() && b[end].is_ascii_digit() {
            end += 1;
            seen_digit = true;
        }
    }
    if !seen_digit {
        return None;
    }
    if end < b.len() && matches!(b[end], b'e' | b'E') {
        let mut e = end + 1;
        if matches!(b.get(e), Some(b'+') | Some(b'-')) {
            e += 1;
        }
        if b.get(e).is_some_and(u8::is_ascii_digit) {
            while e < b.len() && b[e].is_ascii_digit() {
                e += 1;
            }
            end = e;
        }
    }
    t[..end].parse().ok()
}

/// One more value of a multi-valued tag, joined with "; "; a duplicate (by
/// case) or one that does not fit whole is left out.
fn append_value(dst: &mut Vec<u8>, size: usize, value: &[u8]) {
    let mut len = value.len();
    while len > 0 && (value[len - 1] == b' ' || value[len - 1] == 0) {
        len -= 1;
    }
    let value = &value[..len];
    if value.is_empty() {
        return;
    }
    if dst.is_empty() {
        *dst = bounded(value, size);
        return;
    }
    let s = dst.clone();
    let mut rest: &[u8] = &s;
    loop {
        let end = rest.windows(2).position(|w| w == b"; ");
        let item = &rest[..end.unwrap_or(rest.len())];
        if item.eq_ignore_ascii_case(value) {
            return;
        }
        match end {
            Some(e) => rest = &rest[e + 2..],
            None => break,
        }
    }
    if dst.len() + 2 + value.len() >= size {
        return;
    }
    dst.extend_from_slice(b"; ");
    dst.extend_from_slice(value);
}

/// "1", "true", "yes".
fn flag_is_set(value: &[u8]) -> bool {
    let v: &[u8] = &value[value.iter().position(|&c| c != b' ' && c != 0).unwrap_or(value.len())..];
    match v.first() {
        None => false,
        Some(b'1') => true,
        _ => (v.len() >= 4 && v[..4].eq_ignore_ascii_case(b"true")) || (v.len() >= 3 && v[..3].eq_ignore_ascii_case(b"yes")),
    }
}

fn various_artists(name: &str) -> bool {
    ["Various Artists", "Various", "VA", "V.A."].iter().any(|v| v.eq_ignore_ascii_case(name))
}

/// -1 until the configuration is first asked.
static TRACK_ARTIST: AtomicI8 = AtomicI8::new(-1);

/// "Use track artist", [music] track_artist.
pub fn track_artist() -> bool {
    let v = TRACK_ARTIST.load(Relaxed);
    if v >= 0 {
        return v != 0;
    }
    let on = config::main().get_bool("music", "track_artist", false);
    TRACK_ARTIST.store(on as i8, Relaxed);
    on
}

pub fn set_track_artist(on: bool) {
    TRACK_ARTIST.store(on as i8, Relaxed);
    let mut c = config::main();
    c.set_bool("music", "track_artist", on);
    c.save();
}

/// The artist to show: the album's, except on a compilation; with "Use
/// track artist" the track's own.
pub fn shown_artist(m: &Metadata) -> &str {
    if track_artist() {
        return if m.artist.is_empty() { &m.album_artist } else { &m.artist };
    }
    if m.album_artist.is_empty() || (!m.artist.is_empty() && (m.compilation || various_artists(&m.album_artist))) {
        &m.artist
    } else {
        &m.album_artist
    }
}

// ---------------------------------------------------------------------------
// lyrics and description, when asked for
// ---------------------------------------------------------------------------

/// "[mm:ss" at the start of a line.
fn have_times(t: &[u8]) -> bool {
    (0..t.len().saturating_sub(5)).any(|i| {
        if !((i == 0 || t[i - 1] == b'\n') && t[i] == b'[' && t[i + 1].is_ascii_digit()) {
            return false;
        }
        let mut j = i + 1;
        while j < t.len() && t[j].is_ascii_digit() {
            j += 1;
        }
        j + 2 < t.len() && t[j] == b':' && t[j + 1].is_ascii_digit()
    })
}

impl Extras {
    /// The first found is kept, except that timed replaces untimed.
    fn lyrics_offer(&mut self, text: &[u8]) {
        if !self.want_lyrics || text.is_empty() {
            return;
        }
        let text = &text[..text.len().min(LYRICS_MAX_BYTES)];
        if let Some(have) = &self.lyrics {
            if have_times(have) || !have_times(text) {
                return;
            }
        }
        // As a C string: up to the first NUL.
        let end = text.iter().position(|&b| b == 0).unwrap_or(text.len());
        self.lyrics = Some(text[..end].to_vec());
    }

    /// Kept as plain text: HTML dropped, entities back, blank runs folded.
    fn desc_offer(&mut self, text: &[u8], rank: i32) {
        if !self.want_desc || text.is_empty() || (self.desc.is_some() && rank <= self.desc_rank) {
            return;
        }
        let text = &text[..text.len().min(DESCRIPTION_MAX_BYTES)];
        const ENT: &[(&[u8], u8)] = &[(b"&amp;", b'&'), (b"&quot;", b'"'), (b"&#39;", b'\''), (b"&apos;", b'\''), (b"&lt;", b'<'), (b"&gt;", b'>'), (b"&nbsp;", b' ')];
        let mut plain: Vec<u8> = Vec::with_capacity(text.len());
        let mut i = 0;
        'outer: while i < text.len() && text[i] != 0 {
            if text[i] == b'<' {
                if let Some(e) = text[i + 1..].iter().position(|&c| c == b'>') {
                    if tag_breaks(&text[i + 1..i + 1 + e]) && plain.last().is_some_and(|&c| c != b'\n') {
                        plain.push(b'\n');
                    }
                    i += e + 2;
                    continue;
                }
            }
            for (ent, v) in ENT {
                if text[i..].starts_with(ent) {
                    plain.push(*v);
                    i += ent.len();
                    continue 'outer;
                }
            }
            let mut c = text[i];
            i += 1;
            if c == b'\r' {
                c = b'\n';
            }
            if c == b'\n' && plain.last().is_none_or(|&l| l == b'\n') {
                continue;
            }
            if c == b'\t' {
                c = b' ';
            }
            if c == b' ' && plain.last().is_none_or(|&l| l == b'\n') {
                continue;
            }
            plain.push(c);
        }
        while plain.last().is_some_and(|c| c.is_ascii_whitespace()) {
            plain.pop();
        }
        if plain.is_empty() {
            return;
        }
        self.desc = Some(String::from_utf8_lossy(&plain).into_owned());
        self.desc_rank = rank;
    }
}

/// <p>, </p>, <br>, <li>, <div>: a paragraph or a line ends.
fn tag_breaks(tag: &[u8]) -> bool {
    let mut t = &tag[tag.iter().position(|c| !c.is_ascii_whitespace()).unwrap_or(tag.len())..];
    if t.first() == Some(&b'/') {
        t = &t[1..];
    }
    let lc = |i: usize| t.get(i).map(|c| c.to_ascii_lowercase());
    (lc(0) == Some(b'p') && t.get(1).is_none_or(|c| !c.is_ascii_alphabetic()))
        || (lc(0) == Some(b'b') && lc(1) == Some(b'r'))
        || (lc(0) == Some(b'l') && lc(1) == Some(b'i'))
        || (t.len() >= 3 && t[..3].eq_ignore_ascii_case(b"div"))
}

// ---------------------------------------------------------------------------
// Vorbis comments (FLAC, Ogg, Opus, and APE through renaming)
// ---------------------------------------------------------------------------

fn replaygain_field(out: &mut Raw, key: &str, value: &[u8]) -> bool {
    let Some(n) = strtod(&value[..value.len().min(31)]) else { return false };
    let n = n as f32;
    match key {
        "REPLAYGAIN_TRACK_GAIN" => {
            out.track_gain = n;
            out.has_track_gain = true;
        }
        "REPLAYGAIN_ALBUM_GAIN" => {
            out.album_gain = n;
            out.has_album_gain = true;
        }
        "REPLAYGAIN_TRACK_PEAK" => out.track_peak = n,
        "REPLAYGAIN_ALBUM_PEAK" => out.album_peak = n,
        _ => return false,
    }
    true
}

fn apply_vorbis_comment(out: &mut Raw, ex: &mut Extras, comment: &[u8]) {
    let Some(eq) = comment.iter().position(|&c| c == b'=') else { return };
    if eq >= 32 {
        return;
    }
    let key = String::from_utf8_lossy(&comment[..eq]).to_ascii_uppercase();
    let value = &comment[eq + 1..];
    let num = |v: &[u8]| strtol(&v[..v.len().min(15)]);
    match key.as_str() {
        "LYRICS" | "UNSYNCEDLYRICS" | "UNSYNCED LYRICS" | "SYNCEDLYRICS" => ex.lyrics_offer(value),
        "COMPILATION" | "ITUNESCOMPILATION" => out.compilation = flag_is_set(value),
        "DESCRIPTION" | "SUMMARY" => ex.desc_offer(value, 3),
        "COMMENT" => ex.desc_offer(value, 1),
        // A repeated ARTIST or GENRE is another value of the same tag.
        "ARTIST" => append_value(&mut out.artist, TITLE_SIZE, value),
        "GENRE" => append_value(&mut out.genre, GENRE_SIZE, value),
        "TITLE" => out.title = bounded(value, TITLE_SIZE),
        "ALBUMARTIST" | "ALBUM ARTIST" | "ALBUM_ARTIST" => out.album_artist = bounded(value, TITLE_SIZE),
        "ALBUM" => out.album = bounded(value, TITLE_SIZE),
        // TRACK and YEAR only where the proper name is absent.
        "TRACKNUMBER" => out.track = num(value),
        "TRACK" if out.track == 0 => out.track = num(value),
        "DISCNUMBER" | "DISC" => out.disc = num(value),
        "DATE" => out.year = num(value),
        "YEAR" if out.year == 0 => out.year = num(value),
        k if k.starts_with("REPLAYGAIN_") => {
            replaygain_field(out, k, value);
        }
        "SERIES" => out.series = bounded(value, SERIES_SIZE),
        "MOVEMENTNAME" if out.series.is_empty() => out.series = bounded(value, SERIES_SIZE),
        "SERIES-PART" | "SERIES_PART" | "SERIESPART" => out.series_part = bounded(value, SERIES_PART_SIZE),
        "MOVEMENT" | "MOVEMENTNUMBER" if out.series_part.is_empty() => out.series_part = bounded(value, SERIES_PART_SIZE),
        _ => {}
    }
}

fn read_ogg(path: &str, out: &mut Raw, ex: &mut Extras) {
    let mut small = |c: &[u8]| {
        apply_vorbis_comment(out, ex, c);
        true
    };
    // Shared mutable state between the two callbacks: collected, then applied.
    let mut long: Vec<Vec<u8>> = Vec::new();
    let mut large = |key: &[u8], len: u32, v: &mut super::oggtags::Value| {
        if super::oggtags::key_is_picture(key) || len > OGG_TEXT_LONG_MAX {
            return true;
        }
        let mut c = key.to_vec();
        c.push(b'=');
        let at = c.len();
        c.resize(at + len as usize, 0);
        if v.read(&mut c[at..]) == len as usize {
            long.push(c);
        }
        true
    };
    super::oggtags::walk(path, OGG_TEXT_MAX, Some(&mut small), Some(&mut large));
    for c in long {
        apply_vorbis_comment(out, ex, &c);
    }
}

// ---------------------------------------------------------------------------
// text encodings
// ---------------------------------------------------------------------------

fn utf8_seq_len(c: u8) -> usize {
    match c {
        0x00..=0x7F => 1,
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => 0,
    }
}

/// Well-formed UTF-8 up to the first NUL.
fn text_is_utf8(p: &[u8]) -> bool {
    let p = &p[..p.iter().position(|&b| b == 0).unwrap_or(p.len())];
    let mut i = 0;
    while i < p.len() {
        let n = utf8_seq_len(p[i]);
        if n == 0 {
            return false;
        }
        i += 1;
        for _ in 1..n {
            if i >= p.len() || p[i] & 0xC0 != 0x80 {
                return false;
            }
            i += 1;
        }
    }
    true
}

fn text_is_wide_utf8(p: &[u8]) -> bool {
    let p = &p[..p.iter().position(|&b| b == 0).unwrap_or(p.len())];
    p.iter().any(|&b| b >= 0x80) && text_is_utf8(p)
}

const CP1251_HIGH: [u16; 64] = [
    0x0402, 0x0403, 0x201A, 0x0453, 0x201E, 0x2026, 0x2020, 0x2021, 0x20AC, 0x2030, 0x0409, 0x2039, 0x040A, 0x040C, 0x040B, 0x040F, 0x0452, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x0000, 0x2122, 0x0459, 0x203A, 0x045A, 0x045C, 0x045B, 0x045F, 0x00A0, 0x040E, 0x045E, 0x0408, 0x00A4, 0x0490, 0x00A6, 0x00A7, 0x0401, 0x00A9, 0x0404, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x0407, 0x00B0, 0x00B1, 0x0406, 0x0456, 0x0491, 0x00B5, 0x00B6, 0x00B7, 0x0451, 0x2116, 0x0454, 0x00BB, 0x0458, 0x0405, 0x0455, 0x0457,
];

fn cp1251_code(c: u8) -> u32 {
    match c {
        0x00..=0x7F => c as u32,
        0xC0..=0xDF => 0x0410 + (c - 0xC0) as u32,
        0xE0..=0xFF => 0x0430 + (c - 0xE0) as u32,
        _ => match CP1251_HIGH[(c - 0x80) as usize] {
            0 => c as u32,
            m => m as u32,
        },
    }
}

fn cp1251_is_letter(c: u8) -> bool {
    c >= 0xC0 || c == 0xA8 || c == 0xB8
}

/// A run of two or more Cyrillic-range letters with no ASCII letter or digit
/// touching either end: Windows-1251 posing as Latin-1.
fn looks_like_cp1251(d: &[u8]) -> bool {
    let d = &d[..d.iter().position(|&b| b == 0).unwrap_or(d.len())];
    let mut i = 0;
    while i < d.len() {
        if !cp1251_is_letter(d[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < d.len() && cp1251_is_letter(d[i]) {
            i += 1;
        }
        let free_left = start == 0 || !d[start - 1].is_ascii_alphanumeric();
        let free_right = i >= d.len() || !d[i].is_ascii_alphanumeric();
        if i - start >= 2 && free_left && free_right {
            return true;
        }
    }
    false
}

fn push_cp(out: &mut Vec<u8>, cp: u32, size: usize) -> bool {
    let mut b = [0u8; 4];
    let s = char::from_u32(cp).unwrap_or('\u{FFFD}').encode_utf8(&mut b);
    if out.len() + s.len() >= size {
        return false;
    }
    out.extend_from_slice(s.as_bytes());
    true
}

fn utf16_to_utf8(d: &[u8], big: bool, size: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let unit = |i: usize| if big { (d[i] as u32) << 8 | d[i + 1] as u32 } else { (d[i + 1] as u32) << 8 | d[i] as u32 };
    let mut i = 0;
    while i + 1 < d.len() && out.len() + 4 < size {
        let u = unit(i);
        i += 2;
        if u == 0 {
            break;
        }
        let mut cp = u;
        if (0xD800..=0xDBFF).contains(&u) && i + 1 < d.len() {
            let u2 = unit(i);
            if (0xDC00..=0xDFFF).contains(&u2) {
                cp = 0x10000 + ((u - 0xD800) << 10) + (u2 - 0xDC00);
                i += 2;
            }
        }
        push_cp(&mut out, cp, usize::MAX);
    }
    out
}

/// ID3v2 frame text (encodings 0-3) as UTF-8 bytes, under `size`.
fn id3_decode_text(enc: u8, data: &[u8], size: usize) -> Vec<u8> {
    if data.is_empty() || size == 0 {
        return Vec::new();
    }
    match enc {
        0 => {
            let d = &data[..data.iter().position(|&b| b == 0).unwrap_or(data.len())];
            if text_is_wide_utf8(d) {
                return bounded(d, size);
            }
            let mut out = Vec::new();
            if looks_like_cp1251(d) {
                for &c in d {
                    if !push_cp(&mut out, cp1251_code(c), size) {
                        break;
                    }
                }
                return out;
            }
            for &c in d {
                if out.len() + 2 >= size {
                    break;
                }
                push_cp(&mut out, c as u32, usize::MAX);
            }
            out
        }
        1 => {
            let (big, off) = match data {
                [0xFE, 0xFF, ..] => (true, 2),
                [0xFF, 0xFE, ..] => (false, 2),
                _ => (false, 0),
            };
            utf16_to_utf8(&data[off..], big, size)
        }
        2 => utf16_to_utf8(data, true, size),
        _ => {
            let d = &data[..data.len().min(size - 1)];
            d[..d.iter().position(|&b| b == 0).unwrap_or(d.len())].to_vec()
        }
    }
}

/// TCON: text, "(N)", "(N)Text", a bare number, RX, CR.
fn resolve_tcon_genre(raw: &[u8]) -> Vec<u8> {
    let s = String::from_utf8_lossy(raw);
    if s.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        if let Ok(i) = s.parse::<usize>() {
            if let Some(g) = GENRES.get(i) {
                return bounded(g.as_bytes(), GENRE_SIZE);
            }
        }
    }
    match s.as_ref() {
        "RX" | "(RX)" => return b"Remix".to_vec(),
        "CR" | "(CR)" => return b"Cover".to_vec(),
        _ => {}
    }
    if let Some(inner) = s.strip_prefix('(') {
        if let Some(end) = inner.find(')') {
            let num = &inner[..end];
            if !num.is_empty() && num.len() < 8 {
                if let Ok(i) = num.parse::<i64>() {
                    if i >= 0 {
                        let rest = &inner[end + 1..];
                        if !rest.is_empty() {
                            return bounded(rest.as_bytes(), GENRE_SIZE);
                        }
                        if let Some(g) = GENRES.get(i as usize) {
                            return bounded(g.as_bytes(), GENRE_SIZE);
                        }
                    }
                }
            }
        }
    }
    bounded(raw, GENRE_SIZE)
}

/// Every string of a v2.4 text frame, joined with "; ".
fn id3_values(enc: u8, data: &[u8], size: usize, genre: bool) -> Vec<u8> {
    let wide = enc == 1 || enc == 2;
    let mut out = Vec::new();
    let mut start = 0;
    while start < data.len() {
        let mut end = start;
        if wide {
            while end + 1 < data.len() && (data[end] != 0 || data[end + 1] != 0) {
                end += 2;
            }
            if end + 1 >= data.len() {
                end = data.len();
            }
        } else {
            while end < data.len() && data[end] != 0 {
                end += 1;
            }
        }
        if end > start {
            let v = id3_decode_text(enc, &data[start..end], 512);
            let v = if genre { resolve_tcon_genre(&v) } else { v };
            append_value(&mut out, size, &v);
        }
        start = end + if wide { 2 } else { 1 };
    }
    out
}

/// Past the terminated string at the start of `data`.
fn id3_skip_string(enc: u8, data: &[u8]) -> usize {
    if enc == 1 || enc == 2 {
        let mut i = 0;
        while i + 1 < data.len() {
            if data[i] == 0 && data[i + 1] == 0 {
                return i + 2;
            }
            i += 2;
        }
        return data.len();
    }
    data.iter().position(|&b| b == 0).map_or(data.len(), |z| z + 1)
}

// ---------------------------------------------------------------------------
// ID3v2
// ---------------------------------------------------------------------------

type Reader = BufReader<File>;

fn id3_lyrics_uslt(ex: &mut Extras, buf: &[u8]) {
    if buf.len() < 5 {
        return;
    }
    let enc = buf[0];
    let pos = 4 + id3_skip_string(enc, &buf[4..]);
    if pos < buf.len() {
        let t = id3_decode_text(enc, &buf[pos..], (buf.len() - pos) * 2 + 16);
        ex.lyrics_offer(&t);
    }
}

fn id3_description_comm(ex: &mut Extras, buf: &[u8]) {
    if buf.len() < 5 {
        return;
    }
    let enc = buf[0];
    let pos = 4 + id3_skip_string(enc, &buf[4..]);
    if pos < buf.len() {
        let t = id3_decode_text(enc, &buf[pos..], (buf.len() - pos) * 2 + 16);
        ex.desc_offer(&t, 2);
    }
}

/// SYLT in milliseconds, written out as LRC.
fn id3_lyrics_sylt(ex: &mut Extras, buf: &[u8]) {
    if buf.len() < 7 || buf[4] != 2 {
        return; // MPEG-frame stamps are not supported
    }
    let enc = buf[0];
    let mut pos = 6 + id3_skip_string(enc, &buf[6..]);
    let mut lrc = String::new();
    while pos < buf.len() {
        let tl = id3_skip_string(enc, &buf[pos..]);
        if pos + tl + 4 > buf.len() {
            break;
        }
        let line = id3_decode_text(enc, &buf[pos..pos + tl], buf.len() * 2 + 16);
        let t = &buf[pos + tl..];
        let ms = u32::from_be_bytes([t[0], t[1], t[2], t[3]]);
        pos += tl + 4;
        let line = String::from_utf8_lossy(&line);
        let line = line.trim_start_matches(['\n', '\r']);
        lrc.push_str(&format!("[{:02}:{:02}.{:02}]{line}\n", ms / 60000, (ms / 1000) % 60, (ms % 1000) / 10));
    }
    ex.lyrics_offer(lrc.as_bytes());
}

fn id3_txxx(out: &mut Raw, ex: &mut Extras, enc: u8, data: &[u8]) {
    let wide = enc == 1 || enc == 2;
    let at = id3_skip_string(enc, data);
    if at >= data.len() {
        return;
    }
    let key_len = at - if wide { 2 } else { 1 };
    let value = &data[at..];
    let key = String::from_utf8_lossy(&id3_decode_text(enc, &data[..key_len], 48)).to_ascii_uppercase();
    if ex.want_desc && matches!(key.as_str(), "DESCRIPTION" | "SUMMARY" | "COMMENT") {
        let t = id3_decode_text(enc, value, value.len() * 2 + 16);
        ex.desc_offer(&t, if key == "COMMENT" { 1 } else { 3 });
        return;
    }
    let text = id3_decode_text(enc, value, 256);
    match key.as_str() {
        "SERIES" => out.series = bounded(&text, SERIES_SIZE),
        "SERIES-PART" | "SERIES_PART" | "SERIESPART" => out.series_part = bounded(&text, SERIES_PART_SIZE),
        k if k.starts_with("REPLAYGAIN_") => {
            replaygain_field(out, k, &text);
        }
        "COMPILATION" => out.compilation = flag_is_set(&text),
        // TPE2 overwrites this wherever it comes.
        "ALBUM ARTIST" | "ALBUMARTIST" | "ALBUM_ARTIST" if out.album_artist.is_empty() => out.album_artist = bounded(&text, TITLE_SIZE),
        _ => {}
    }
}

fn syncsafe(b: &[u8]) -> u32 {
    ((b[0] as u32 & 0x7F) << 21) | ((b[1] as u32 & 0x7F) << 14) | ((b[2] as u32 & 0x7F) << 7) | (b[3] as u32 & 0x7F)
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn be64(b: &[u8]) -> u64 {
    (be32(b) as u64) << 32 | be32(&b[4..]) as u64
}

/// A tag read where it lies; an unsynchronised v2.2/2.3 tag a byte at a
/// time with the stuffing dropped.
struct Id3Stream<'a> {
    f: &'a mut Reader,
    pos: u64,
    end: u64,
    unsync: bool,
    after_ff: bool,
}

impl Id3Stream<'_> {
    fn read(&mut self, mut buf: Option<&mut [u8]>, n: usize) -> bool {
        if !self.unsync {
            if n as u64 > self.end.saturating_sub(self.pos) {
                return false;
            }
            let ok = match buf {
                Some(b) => self.f.read_exact(&mut b[..n]).is_ok(),
                None => self.f.seek_relative(n as i64).is_ok(),
            };
            self.pos += n as u64;
            return ok;
        }
        let mut got = 0;
        while got < n {
            if self.pos >= self.end {
                return false;
            }
            let mut c = [0u8; 1];
            if self.f.read_exact(&mut c).is_err() {
                return false;
            }
            self.pos += 1;
            if self.after_ff && c[0] == 0 {
                self.after_ff = false;
                continue;
            }
            self.after_ff = c[0] == 0xFF;
            if let Some(b) = buf.as_deref_mut() {
                b[got] = c[0];
            }
            got += 1;
        }
        true
    }

    /// The end of the tag, padding, or another frame's header at `at`.
    fn frame_ends_at(&mut self, at: u64) -> bool {
        if at == self.end {
            return true;
        }
        if at > self.end {
            return false;
        }
        let mut id = [0u8; 4];
        let ok = self.end - at < 4 || (self.f.seek(SeekFrom::Start(at)).is_ok() && self.f.read_exact(&mut id).is_ok() && (id[0] == 0 || frame_id_ok(&id)));
        let _ = self.f.seek(SeekFrom::Start(self.pos));
        ok
    }
}

fn frame_id_ok(id: &[u8]) -> bool {
    id.iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

/// Every 0xFF 0x00 back to 0xFF.
fn resync(buf: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(buf.len());
    let mut i = 0;
    while i < buf.len() {
        out.push(buf[i]);
        if buf[i] == 0xFF && i + 1 < buf.len() && buf[i + 1] == 0 {
            i += 1;
        }
        i += 1;
    }
    out
}

#[cfg(unix)]
fn inflate_zlib(data: &[u8], size: u32) -> Option<Vec<u8>> {
    use sonix_ffi::tinfl::*;
    if size == 0 || size > ID3_MAX_TEXT_FRAME {
        return None;
    }
    let mut out = vec![0u8; size as usize];
    let n = unsafe { tinfl_decompress_mem_to_mem(out.as_mut_ptr().cast(), out.len(), data.as_ptr().cast(), data.len(), TINFL_FLAG_PARSE_ZLIB_HEADER | TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF) };
    (n != TINFL_DECOMPRESS_MEM_TO_MEM_FAILED && n != 0).then(|| {
        out.truncate(n);
        out
    })
}

#[cfg(not(unix))]
fn inflate_zlib(_: &[u8], _: u32) -> Option<Vec<u8>> {
    None
}

fn fill_missing(out: &mut Raw, from: &Raw) {
    for (d, s) in [(&mut out.title, &from.title), (&mut out.artist, &from.artist), (&mut out.album_artist, &from.album_artist), (&mut out.album, &from.album), (&mut out.genre, &from.genre), (&mut out.series, &from.series), (&mut out.series_part, &from.series_part)] {
        if d.is_empty() {
            *d = s.clone();
        }
    }
    if out.track == 0 {
        out.track = from.track;
    }
    if out.disc == 0 {
        out.disc = from.disc;
    }
    if out.year == 0 {
        out.year = from.year;
    }
    out.compilation |= from.compilation;
    if !out.has_track_gain && from.has_track_gain {
        out.has_track_gain = true;
        out.track_gain = from.track_gain;
    }
    if !out.has_album_gain && from.has_album_gain {
        out.has_album_gain = true;
        out.album_gain = from.album_gain;
    }
    if out.track_peak == 0.0 {
        out.track_peak = from.track_peak;
    }
    if out.album_peak == 0.0 {
        out.album_peak = from.album_peak;
    }
}

/// An ID3v2 tag at the reader's position; true when one was there, and the
/// reader left after it.
fn read_id3v2(f: &mut Reader, out: &mut Raw, ex: &mut Extras) -> bool {
    let mut header = [0u8; 10];
    if f.read_exact(&mut header).is_err() || &header[..3] != b"ID3" {
        return false;
    }
    let major = header[3];
    let flags = header[5];
    let size = syncsafe(&header[6..]) as u64;
    let Ok(start) = f.stream_position() else { return true };
    let end = start + size;
    let after = end + if major >= 4 && flags & 0x10 != 0 { 10 } else { 0 };
    let v22 = major == 2;
    let v24 = major >= 4;
    if (v22 && flags & 0x40 != 0) || !(2..=4).contains(&major) {
        let _ = f.seek(SeekFrom::Start(after));
        return true;
    }
    let mut s = Id3Stream { f, pos: start, end, unsync: !v24 && flags & 0x80 != 0, after_ff: false };
    if !v22 && flags & 0x40 != 0 {
        let mut b = [0u8; 4];
        if !s.read(Some(&mut b), 4) {
            let _ = s.f.seek(SeekFrom::Start(after));
            return true;
        }
        let ext = if v24 { syncsafe(&b) } else { be32(&b) };
        let remaining = if v24 { ext.saturating_sub(4) } else { ext };
        if remaining > 0 && !s.read(None, remaining as usize) {
            let _ = s.f.seek(SeekFrom::Start(after));
            return true;
        }
    }
    let header_size = if v22 { 6 } else { 10 };
    let mut original_year = 0;
    for _ in 0..ID3_MAX_FRAMES {
        if s.end.saturating_sub(s.pos) <= header_size as u64 {
            break;
        }
        let mut fh = [0u8; 10];
        if !s.read(Some(&mut fh), header_size) || fh[0] == 0 {
            break;
        }
        let mut id: String;
        let mut fsize: u32;
        let mut fflags = 0u16;
        if v22 {
            id = String::from_utf8_lossy(&fh[..3]).into_owned();
            fsize = (fh[3] as u32) << 16 | (fh[4] as u32) << 8 | fh[5] as u32;
        } else {
            id = String::from_utf8_lossy(&fh[..4]).into_owned();
            fflags = (fh[8] as u16) << 8 | fh[9] as u16;
            let plain = be32(&fh[4..]);
            fsize = if v24 { syncsafe(&fh[4..]) } else { plain };
            // Old iTunes wrote v2.4 sizes as plain numbers.
            if v24 && plain != fsize {
                let high = (fh[4] | fh[5] | fh[6] | fh[7]) & 0x80 != 0;
                let pos = s.pos;
                if high || (!s.frame_ends_at(pos + fsize as u64) && s.frame_ends_at(pos + plain as u64)) {
                    fsize = plain;
                }
            }
        }
        if fsize == 0 {
            continue; // an empty frame, not the end
        }
        if fsize as u64 > s.end - s.pos {
            break;
        }
        let (mut compressed, mut encrypted, mut frame_unsync, mut dli, mut group) = (false, false, false, false, 0usize);
        if major == 3 {
            compressed = fflags & 0x0080 != 0;
            encrypted = fflags & 0x0040 != 0;
            group = (fflags & 0x0020 != 0) as usize;
        } else if v24 {
            group = (fflags & 0x0040 != 0) as usize;
            compressed = fflags & 0x0008 != 0;
            encrypted = fflags & 0x0004 != 0;
            frame_unsync = fflags & 0x0002 != 0 || flags & 0x80 != 0;
            dli = fflags & 0x0001 != 0;
        }
        if fsize > ID3_MAX_TEXT_FRAME || encrypted {
            if !s.read(None, fsize as usize) {
                break;
            }
            continue;
        }
        if v22 {
            const MAP: &[(&str, &str)] = &[("TT2", "TIT2"), ("TP1", "TPE1"), ("TP2", "TPE2"), ("TAL", "TALB"), ("TCO", "TCON"), ("TRK", "TRCK"), ("TPA", "TPOS"), ("TYE", "TYER"), ("TXX", "TXXX"), ("ULT", "USLT"), ("SLT", "SYLT"), ("TCP", "TCMP"), ("COM", "COMM"), ("TOR", "TORY")];
            if let Some((_, n)) = MAP.iter().find(|(o, _)| *o == id) {
                id = n.to_string();
            }
        }
        let wanted = ["MVNM", "MVIN", "TIT2", "TPE1", "TPE2", "TALB", "TCON", "TRCK", "TPOS", "TYER", "TDRC", "TORY", "TDOR", "TXXX", "TCMP"].contains(&id.as_str());
        let lyrics_frame = ex.want_lyrics && (id == "USLT" || id == "SYLT");
        let comment_frame = ex.want_desc && id == "COMM";
        if !wanted && !lyrics_frame && !comment_frame {
            if !s.read(None, fsize as usize) {
                break;
            }
            continue;
        }
        let mut buf = vec![0u8; fsize as usize];
        if !s.read(Some(&mut buf), fsize as usize) {
            break;
        }
        let mut data: &[u8] = &buf;
        let mut inflated_size = 0;
        if major == 3 && compressed && data.len() >= 4 {
            inflated_size = be32(data);
            data = &data[4..];
        }
        if group > data.len() {
            continue;
        }
        data = &data[group..];
        if dli {
            if data.len() < 4 {
                continue;
            }
            inflated_size = syncsafe(data);
            data = &data[4..];
        }
        let resynced;
        if frame_unsync {
            resynced = resync(data);
            data = &resynced;
        }
        let inflated;
        if compressed {
            match inflate_zlib(data, inflated_size) {
                Some(v) => {
                    inflated = v;
                    data = &inflated;
                }
                None => continue,
            }
        }
        if data.is_empty() {
            continue;
        }
        if comment_frame {
            id3_description_comm(ex, data);
        } else if lyrics_frame {
            if id == "USLT" {
                id3_lyrics_uslt(ex, data);
            } else {
                id3_lyrics_sylt(ex, data);
            }
        } else if id == "TXXX" {
            id3_txxx(out, ex, data[0], &data[1..]);
        } else if v24 && (id == "TPE1" || id == "TCON") {
            let genre = id == "TCON";
            let v = id3_values(data[0], &data[1..], if genre { GENRE_SIZE } else { TITLE_SIZE }, genre);
            if genre {
                out.genre = v;
            } else {
                out.artist = v;
            }
        } else {
            let d = id3_decode_text(data[0], &data[1..], 512);
            match id.as_str() {
                "TIT2" => out.title = bounded(&d, TITLE_SIZE),
                "TPE1" => out.artist = bounded(&d, TITLE_SIZE),
                "TPE2" => out.album_artist = bounded(&d, TITLE_SIZE),
                "TCMP" => out.compilation = flag_is_set(&d),
                "TALB" => out.album = bounded(&d, TITLE_SIZE),
                "TCON" => out.genre = resolve_tcon_genre(&d),
                "TRCK" => out.track = strtol(&d),
                "TPOS" => out.disc = strtol(&d),
                "TYER" | "TDRC" if out.year == 0 => out.year = strtol(&d),
                "TORY" | "TDOR" => original_year = strtol(&d),
                "MVNM" if out.series.is_empty() => out.series = bounded(&d, SERIES_SIZE),
                "MVIN" if out.series_part.is_empty() => out.series_part = bounded(&d, SERIES_PART_SIZE),
                _ => {}
            }
        }
    }
    if out.year == 0 {
        out.year = original_year;
    }
    let _ = s.f.seek(SeekFrom::Start(after));
    true
}

/// Every ID3v2 tag in a row: the first's fields win, later ones fill gaps.
/// Leaves the reader after the last (and any zero padding). How many.
fn read_id3v2_chain(f: &mut Reader, out: &mut Raw, ex: &mut Extras) -> usize {
    let mut tags = 0;
    while tags < ID3_MAX_TAGS {
        let Ok(at) = f.stream_position() else { break };
        let ok = if tags == 0 {
            read_id3v2(f, out, ex)
        } else {
            let mut more = Raw::default();
            let ok = read_id3v2(f, &mut more, ex);
            if ok {
                fill_missing(out, &more);
            }
            ok
        };
        if !ok {
            let _ = f.seek(SeekFrom::Start(at));
            break;
        }
        tags += 1;
        // Padding left outside a tag's size.
        for _ in 0..4096 {
            let mut c = [0u8; 1];
            if f.read_exact(&mut c).is_err() {
                break;
            }
            if c[0] != 0 {
                let _ = f.seek_relative(-1);
                break;
            }
        }
    }
    tags
}

/// The trailing ID3v1 tag, filling only what is empty.
fn read_id3v1(f: &mut Reader, out: &mut Raw) {
    let mut tag = [0u8; 128];
    if f.seek(SeekFrom::End(-128)).is_err() || f.read_exact(&mut tag).is_err() || &tag[..3] != b"TAG" {
        return;
    }
    let field = |b: &[u8]| {
        let mut l = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        while l > 0 && b[l - 1] == b' ' {
            l -= 1;
        }
        id3_decode_text(0, &b[..l], TITLE_SIZE)
    };
    if out.title.is_empty() {
        out.title = field(&tag[3..33]);
    }
    if out.artist.is_empty() {
        out.artist = field(&tag[33..63]);
    }
    if out.album.is_empty() {
        out.album = field(&tag[63..93]);
    }
    if out.year == 0 {
        out.year = strtol(&tag[93..97]);
    }
    if out.track == 0 && tag[125] == 0 && tag[126] != 0 {
        out.track = tag[126] as i32;
    }
    if out.genre.is_empty() {
        if let Some(g) = GENRES.get(tag[127] as usize) {
            out.genre = g.as_bytes().to_vec();
        }
    }
}

fn open(path: &str) -> Option<Reader> {
    File::open(path).ok().map(BufReader::new)
}

/// APEv2 items under their Vorbis names.
#[cfg_attr(not(unix), allow(dead_code))]
fn apev2_item(out: &mut Raw, ex: &mut Extras, key: &str, value: &str) {
    let k = key.to_ascii_lowercase();
    match k.as_str() {
        "lyrics" | "unsyncedlyrics" => return ex.lyrics_offer(value.as_bytes()),
        "description" | "summary" | "comment" => return ex.desc_offer(value.as_bytes(), if k == "comment" { 1 } else { 3 }),
        _ => {}
    }
    let vorbis = match k.as_str() {
        "track" => "TRACKNUMBER",
        "year" | "date" => "DATE",
        "album artist" | "albumartist" | "album_artist" => "ALBUMARTIST",
        _ => key,
    };
    let mut line = format!("{vorbis}={value}").into_bytes();
    line.truncate(319);
    apply_vorbis_comment(out, ex, &line);
}

fn fill_from_ape(path: &str, out: &mut Raw, ex: &mut Extras) {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut ape = Raw::default();
    #[cfg(unix)]
    crate::decode::apedec::tags(path, |k, v| apev2_item(&mut ape, ex, k, v));
    #[cfg(not(unix))]
    let _ = (path, &ex);
    fill_missing(out, &ape);
}

/// ID3v2 in front, then APEv2 and ID3v1 at the end, each filling gaps.
fn read_mp3(path: &str, out: &mut Raw, ex: &mut Extras) {
    let Some(mut f) = open(path) else { return };
    read_id3v2_chain(&mut f, out, ex);
    fill_from_ape(path, out, ex);
    read_id3v1(&mut f, out);
}

// ---------------------------------------------------------------------------
// FLAC: the blocks walked here; a damaged one ends the walk, keeps the rest
// ---------------------------------------------------------------------------

fn flac_read_comments(f: &mut Reader, size: u32, out: &mut Raw, ex: &mut Extras) {
    let mut b = [0u8; 4];
    let mut left = size;
    if left < 8 || f.read_exact(&mut b).is_err() {
        return;
    }
    left -= 4;
    let vendor = le32(&b);
    if vendor > left - 4 || f.seek_relative(vendor as i64).is_err() || f.read_exact(&mut b).is_err() {
        return;
    }
    left -= vendor + 4;
    let count = le32(&b);
    for _ in 0..count {
        if left < 4 || f.read_exact(&mut b).is_err() {
            return;
        }
        left -= 4;
        let len = le32(&b);
        if len > left {
            return;
        }
        left -= len;
        if len <= FLAC_TEXT_MAX {
            let mut t = vec![0u8; len as usize];
            if f.read_exact(&mut t).is_err() {
                return;
            }
            apply_vorbis_comment(out, ex, &t);
            continue;
        }
        let mut key = Vec::new();
        let mut read = 0u32;
        let mut has_key = false;
        while read < len && key.len() < FLAC_KEY_MAX {
            let mut c = [0u8; 1];
            if f.read_exact(&mut c).is_err() {
                return;
            }
            read += 1;
            if c[0] == b'=' {
                has_key = true;
                break;
            }
            key.push(c[0]);
        }
        let rest = len - read;
        if has_key && (ex.want_lyrics || ex.want_desc) && !super::oggtags::key_is_picture(&key) && rest <= FLAC_TEXT_LONG_MAX {
            let mut c = key;
            c.push(b'=');
            let at = c.len();
            c.resize(at + rest as usize, 0);
            if f.read_exact(&mut c[at..]).is_err() {
                return;
            }
            apply_vorbis_comment(out, ex, &c);
        } else if f.seek_relative(rest as i64).is_err() {
            return;
        }
    }
}

fn read_flac(path: &str, out: &mut Raw, ex: &mut Extras) {
    let Some(mut f) = open(path) else { return };
    let file_end = f.get_ref().metadata().map_or(0, |m| m.len());
    let mut id3 = Raw::default();
    read_id3v2_chain(&mut f, &mut id3, ex);
    let mut magic = [0u8; 4];
    if f.read_exact(&mut magic).is_ok() && &magic == b"fLaC" {
        for _ in 0..FLAC_MAX_BLOCKS {
            let mut h = [0u8; 4];
            if f.read_exact(&mut h).is_err() {
                break;
            }
            let ty = h[0] & 0x7F;
            let mut size = (h[1] as u32) << 16 | (h[2] as u32) << 8 | h[3] as u32;
            let Ok(body) = f.stream_position() else { break };
            if ty == 127 {
                break;
            }
            // A file cut short keeps the comments that made it.
            if size as u64 > file_end.saturating_sub(body) {
                size = file_end.saturating_sub(body) as u32;
            }
            if ty == super::flacmeta::BLOCK_VORBIS_COMMENT {
                flac_read_comments(&mut f, size, out, ex);
            }
            if h[0] & 0x80 != 0 || f.seek(SeekFrom::Start(body + size as u64)).is_err() {
                break;
            }
        }
    }
    fill_missing(out, &id3);
    read_id3v1(&mut f, out);
}

// ---------------------------------------------------------------------------
// text with no declared encoding; RIFF, IFF, CAF, DSD
// ---------------------------------------------------------------------------

/// UTF-8 when well-formed, else the single-byte text of an ID3v1 tag.
fn info_text(raw: &[u8], size: usize) -> Vec<u8> {
    let mut l = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
    while l > 0 && raw[l - 1] == b' ' {
        l -= 1;
    }
    let r = &raw[..l];
    if text_is_utf8(r) {
        bounded(r, size)
    } else {
        id3_decode_text(0, r, size)
    }
}

fn chunk_fits(f: &mut Reader, at: u64, limit: u64, big: bool) -> bool {
    let mut h = [0u8; 8];
    if at + 8 > limit || f.seek(SeekFrom::Start(at)).is_err() || f.read_exact(&mut h).is_err() {
        return false;
    }
    if !h[..4].iter().all(|&c| c.is_ascii_alphanumeric() || c == b' ') {
        return false;
    }
    let size = if big { be32(&h[4..]) } else { le32(&h[4..]) } as u64;
    size <= limit - (at + 8)
}

/// After a chunk: padded to even, unless the pad byte was never written.
fn chunk_next(f: &mut Reader, body: u64, size: u64, limit: u64, big: bool) -> u64 {
    let mut next = body + size + (size & 1);
    if size & 1 != 0 && next + 8 <= limit && !chunk_fits(f, next, limit, big) && chunk_fits(f, next - 1, limit, big) {
        next -= 1;
    }
    next
}

fn file_len(f: &Reader) -> u64 {
    f.get_ref().metadata().map_or(0, |m| m.len())
}

fn read_wav_info(f: &mut Reader, mut pos: u64, list_end: u64, info: &mut Raw) {
    for _ in 0..256 {
        if pos + 8 > list_end {
            break;
        }
        let mut h = [0u8; 8];
        if f.seek(SeekFrom::Start(pos)).is_err() || f.read_exact(&mut h).is_err() {
            break;
        }
        let body = pos + 8;
        let size = (le32(&h[4..]) as u64).min(list_end - body);
        let n = size.min(1023) as usize;
        let mut v = vec![0u8; n];
        if f.read_exact(&mut v).is_err() {
            break;
        }
        match &h[..4] {
            b"INAM" => info.title = info_text(&v, TITLE_SIZE),
            b"IART" => info.artist = info_text(&v, TITLE_SIZE),
            b"IPRD" => info.album = info_text(&v, TITLE_SIZE),
            b"IGNR" => info.genre = info_text(&v, GENRE_SIZE),
            b"ICRD" => info.year = strtol(&v),
            b"ITRK" | b"IPRT" if info.track == 0 => info.track = strtol(&v),
            _ => {}
        }
        pos = chunk_next(f, body, size, list_end, false);
    }
}

/// The "id3 " chunk first, INFO filling gaps, then an ID3v2 after the RIFF
/// and ID3v1 at the end.
fn read_wav(path: &str, out: &mut Raw, ex: &mut Extras) {
    let Some(mut f) = open(path) else { return };
    let mut h = [0u8; 12];
    if f.read_exact(&mut h).is_err() || &h[..4] != b"RIFF" || &h[8..] != b"WAVE" {
        return;
    }
    let file_end = file_len(&f);
    let riff_end = 8 + le32(&h[4..]) as u64;
    let mut info = Raw::default();
    let mut id3_at = None;
    let mut pos = 12u64;
    for _ in 0..1024 {
        if pos + 8 > file_end {
            break;
        }
        let mut ch = [0u8; 8];
        if f.seek(SeekFrom::Start(pos)).is_err() || f.read_exact(&mut ch).is_err() {
            break;
        }
        let size = le32(&ch[4..]) as u64;
        let body = pos + 8;
        if size > file_end - body {
            break;
        }
        if &ch[..4] == b"LIST" && size >= 4 {
            let mut lt = [0u8; 4];
            if f.read_exact(&mut lt).is_ok() && &lt == b"INFO" {
                read_wav_info(&mut f, body + 4, body + size, &mut info);
            }
        } else if (&ch[..4] == b"id3 " || &ch[..4] == b"ID3 ") && id3_at.is_none() {
            id3_at = Some(body);
        }
        pos = chunk_next(&mut f, body, size, file_end, false);
    }
    if let Some(at) = id3_at {
        if f.seek(SeekFrom::Start(at)).is_ok() {
            read_id3v2(&mut f, out, ex);
        }
    }
    if riff_end >= 12 && riff_end + 10 <= file_end && f.seek(SeekFrom::Start(riff_end + (riff_end & 1))).is_ok() {
        let mut after = Raw::default();
        if read_id3v2(&mut f, &mut after, ex) {
            fill_missing(out, &after);
        }
    }
    fill_missing(out, &info);
    read_id3v1(&mut f, out);
}

fn read_aiff(path: &str, out: &mut Raw, ex: &mut Extras) {
    let Some(mut f) = open(path) else { return };
    let mut form = [0u8; 12];
    if f.read_exact(&mut form).is_err() || &form[..4] != b"FORM" {
        return;
    }
    let file_end = file_len(&f);
    let mut native = Raw::default();
    let mut pos = 12u64;
    let mut id3_read = false;
    for _ in 0..256 {
        if pos + 8 > file_end {
            break;
        }
        let mut ch = [0u8; 8];
        if f.seek(SeekFrom::Start(pos)).is_err() || f.read_exact(&mut ch).is_err() {
            break;
        }
        let size = be32(&ch[4..]) as u64;
        let body = pos + 8;
        if size > file_end - body {
            break;
        }
        if (&ch[..4] == b"ID3 " || &ch[..4] == b"id3 ") && !id3_read {
            id3_read = read_id3v2(&mut f, out, ex);
        } else if &ch[..4] == b"NAME" || &ch[..4] == b"AUTH" {
            let mut t = vec![0u8; size.min(255) as usize];
            if f.read_exact(&mut t).is_ok() {
                let v = info_text(&t, TITLE_SIZE);
                if ch[0] == b'N' {
                    native.title = v;
                } else {
                    native.artist = v;
                }
            }
        }
        pos = chunk_next(&mut f, body, size, file_end, true);
    }
    fill_missing(out, &native);
}

fn caf_info_entry(out: &mut Raw, key: &[u8], value: &[u8]) {
    let k = String::from_utf8_lossy(key).to_ascii_lowercase();
    match k.as_str() {
        "title" => out.title = info_text(value, TITLE_SIZE),
        "artist" => out.artist = info_text(value, TITLE_SIZE),
        "album" => out.album = info_text(value, TITLE_SIZE),
        "album artist" | "album_artist" => out.album_artist = info_text(value, TITLE_SIZE),
        "genre" => out.genre = info_text(value, GENRE_SIZE),
        "track number" | "track" => out.track = strtol(value),
        "year" => out.year = strtol(value),
        "recorded date" if out.year == 0 => out.year = strtol(value),
        _ => {}
    }
}

fn read_caf(path: &str, out: &mut Raw) {
    let Some(mut f) = open(path) else { return };
    let mut h = [0u8; 8];
    if f.read_exact(&mut h).is_err() || &h[..4] != b"caff" {
        return;
    }
    let file_end = file_len(&f);
    let mut pos = 8u64;
    for _ in 0..256 {
        if pos + 12 > file_end {
            break;
        }
        let mut ch = [0u8; 12];
        if f.seek(SeekFrom::Start(pos)).is_err() || f.read_exact(&mut ch).is_err() {
            break;
        }
        let size = be64(&ch[4..]);
        let body = pos + 12;
        if size > file_end - body {
            break;
        }
        if &ch[..4] == b"info" && (4..=CAF_INFO_MAX).contains(&size) {
            let mut buf = vec![0u8; size as usize];
            if f.read_exact(&mut buf).is_ok() {
                let count = be32(&buf);
                let mut p = 4usize;
                for _ in 0..count {
                    if p >= buf.len() {
                        break;
                    }
                    let kl = buf[p..].iter().position(|&c| c == 0).unwrap_or(buf.len() - p);
                    let key = buf[p..p + kl].to_vec();
                    p += kl + 1;
                    if p >= buf.len() {
                        break;
                    }
                    let vl = buf[p..].iter().position(|&c| c == 0).unwrap_or(buf.len() - p);
                    let value = buf[p..p + vl].to_vec();
                    p += vl + 1;
                    caf_info_entry(out, &key, &value);
                }
            }
        }
        pos = body + size;
    }
}

fn read_dsf(f: &mut Reader, out: &mut Raw, ex: &mut Extras) {
    let mut head = [0u8; 28];
    if f.read_exact(&mut head).is_err() || &head[..4] != b"DSD " {
        return;
    }
    let tag_at = u64::from_le_bytes(head[20..28].try_into().unwrap_or([0; 8]));
    if tag_at == 0 || tag_at >= file_len(f) || f.seek(SeekFrom::Start(tag_at)).is_err() {
        return;
    }
    read_id3v2(f, out, ex);
}

fn read_dff_diin(f: &mut Reader, mut sub: u64, end: u64, out: &mut Raw) {
    for _ in 0..64 {
        if sub + 12 > end {
            return;
        }
        let mut sh = [0u8; 12];
        if f.seek(SeekFrom::Start(sub)).is_err() || f.read_exact(&mut sh).is_err() {
            return;
        }
        let ss = be64(&sh[4..]);
        if ss > end - (sub + 12) {
            return;
        }
        let artist = &sh[..4] == b"DIAR";
        let title = &sh[..4] == b"DITI";
        if (artist || title) && (4..4096).contains(&ss) {
            let mut lb = [0u8; 4];
            if f.read_exact(&mut lb).is_ok() {
                let len = (be32(&lb) as u64).min(ss - 4).min(255) as usize;
                let mut t = vec![0u8; len];
                if f.read_exact(&mut t).is_ok() {
                    let v = info_text(&t, TITLE_SIZE);
                    if artist {
                        out.artist = v;
                    } else {
                        out.title = v;
                    }
                }
            }
        }
        sub += 12 + ss + (ss & 1);
    }
}

fn read_dff(f: &mut Reader, out: &mut Raw, ex: &mut Extras) {
    let mut head = [0u8; 16];
    if f.read_exact(&mut head).is_err() || &head[..4] != b"FRM8" {
        return;
    }
    let file_end = file_len(f);
    if file_end < 16 {
        return;
    }
    let mut diin = Raw::default();
    let mut pos = 16u64;
    let mut id3_read = false;
    for _ in 0..64 {
        let mut ch = [0u8; 12];
        if f.seek(SeekFrom::Start(pos)).is_err() || f.read_exact(&mut ch).is_err() {
            break;
        }
        let size = be64(&ch[4..]);
        let body = pos + 12;
        if size > file_end.saturating_sub(body) {
            break;
        }
        if &ch[..4] == b"DIIN" {
            read_dff_diin(f, body, body + size, &mut diin);
        } else if &ch[..4] == b"ID3 " && !id3_read && f.seek(SeekFrom::Start(body)).is_ok() {
            id3_read = read_id3v2(f, out, ex);
        }
        pos = body + size + (size & 1);
    }
    fill_missing(out, &diin);
}

/// The container by its first bytes, not its name.
fn read_dsd(path: &str, out: &mut Raw, ex: &mut Extras) {
    let Some(mut f) = open(path) else { return };
    let mut magic = [0u8; 4];
    if f.read_exact(&mut magic).is_err() || f.seek(SeekFrom::Start(0)).is_err() {
        return;
    }
    match &magic {
        b"DSD " => read_dsf(&mut f, out, ex),
        b"FRM8" => read_dff(&mut f, out, ex),
        _ => {}
    }
}

fn read_mp4(path: &str, out: &mut Raw, ex: &mut Extras) {
    let Some(m) = crate::decode::mp4::Mp4::open(path) else { return };
    out.title = bounded(m.title().as_bytes(), TITLE_SIZE);
    out.artist = bounded(m.artist().as_bytes(), TITLE_SIZE);
    out.album_artist = bounded(m.album_artist().as_bytes(), TITLE_SIZE);
    out.compilation = m.compilation();
    out.album = bounded(m.album().as_bytes(), TITLE_SIZE);
    out.genre = bounded(m.genre().as_bytes(), GENRE_SIZE);
    out.year = m.year();
    out.series = bounded(m.series().as_bytes(), SERIES_SIZE);
    out.series_part = bounded(m.series_part().as_bytes(), SERIES_PART_SIZE);
    if let Some(l) = m.lyrics() {
        ex.lyrics_offer(l.as_bytes());
    }
    if let Some((d, rank)) = m.description() {
        ex.desc_offer(d.as_bytes(), rank as i32);
    }
    out.track = m.track_number() as i32;
    out.disc = m.disc_number() as i32;
    // iTunes-style ReplayGain in the freeform atoms.
    for (name, key) in [("replaygain_track_gain", "REPLAYGAIN_TRACK_GAIN"), ("replaygain_album_gain", "REPLAYGAIN_ALBUM_GAIN"), ("replaygain_track_peak", "REPLAYGAIN_TRACK_PEAK"), ("replaygain_album_peak", "REPLAYGAIN_ALBUM_PEAK")] {
        if let Some(v) = m.freeform(name).filter(|v| !v.is_empty()) {
            replaygain_field(out, key, v.as_bytes());
        }
    }
}

/// .ape and .wv: APEv2 at the end, ID3v2 in front and ID3v1 filling gaps.
fn read_ape(path: &str, out: &mut Raw, ex: &mut Extras) {
    #[cfg(unix)]
    crate::decode::apedec::tags(path, |k, v| apev2_item(out, ex, k, v));
    let Some(mut f) = open(path) else { return };
    let mut id3 = Raw::default();
    if read_id3v2_chain(&mut f, &mut id3, ex) > 0 {
        fill_missing(out, &id3);
    }
    read_id3v1(&mut f, out);
}

/// "<file>.tags" beside a cached stream: it wins over the file's own tags.
fn read_sidecar(path: &str, out: &mut Raw) {
    let side = format!("{}.tags", &path[..floor_boundary(path, 560)]);
    let Ok(text) = std::fs::read(&side) else { return };
    for line in text.split(|&c| c == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(eq) = line.iter().position(|&c| c == b'=') else { continue };
        let (k, v) = (&line[..eq], &line[eq + 1..]);
        if v.is_empty() {
            continue;
        }
        match k {
            b"title" => out.title = bounded(v, TITLE_SIZE),
            b"artist" => out.artist = bounded(v, TITLE_SIZE),
            b"album" => out.album = bounded(v, TITLE_SIZE),
            b"album_artist" => out.album_artist = bounded(v, TITLE_SIZE),
            b"track" => out.track = strtol(v),
            b"disc" => out.disc = strtol(v),
            b"year" => out.year = strtol(v),
            _ => {}
        }
    }
}

fn floor_boundary(s: &str, max: usize) -> usize {
    let mut n = s.len().min(max);
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    n
}

/// A CUE track: the tags are in the sheet.
fn read_cue(path: &str, out: &mut Raw) -> bool {
    let (sheet, track) = super::cue::split_path(path);
    if track == 0 {
        return false;
    }
    let Some(cue) = super::cue::parse(sheet) else { return false };
    let Some(t) = cue.tracks.get(track as usize - 1) else { return false };
    out.title = bounded(t.title.as_bytes(), TITLE_SIZE);
    out.artist = bounded(if t.performer.is_empty() { &cue.performer } else { &t.performer }.as_bytes(), TITLE_SIZE);
    out.album = bounded(cue.album.as_bytes(), TITLE_SIZE);
    out.album_artist = bounded(cue.performer.as_bytes(), TITLE_SIZE);
    out.genre = bounded(cue.genre.as_bytes(), GENRE_SIZE);
    out.year = cue.year as i32;
    out.track = t.number as i32;
    out.disc = cue.disc as i32;
    true
}

/// Clean one-line UTF-8: non-UTF-8 read as ID3v1 text, a sequence cut at the
/// brim dropped, control characters as spaces, the ends trimmed.
fn clean_text(s: &[u8], size: usize) -> String {
    let mut s = s.to_vec();
    let mut bad = false;
    let mut i = 0;
    while i < s.len() {
        let n = utf8_seq_len(s[i]);
        if n == 0 {
            bad = true;
            break;
        }
        let have = n.min(s.len() - i);
        if (1..have).any(|k| s[i + k] & 0xC0 != 0x80) {
            bad = true;
            break;
        }
        if have < n {
            // Cut short only when the field was filled to the brim.
            if s.len() + 4 < size {
                bad = true;
                break;
            }
            s.truncate(i);
            break;
        }
        i += have;
    }
    if bad {
        let raw = bounded(&s, 512);
        s = id3_decode_text(0, &raw, size);
    }
    let mut out = String::from_utf8_lossy(&s).into_owned();
    out = out.chars().map(|c| if (c as u32) < 0x20 || c as u32 == 0x7F { ' ' } else { c }).collect();
    out.trim_matches(' ').to_string()
}

fn finish(r: Raw, cue: bool) -> Metadata {
    let mut m = Metadata {
        title: clean_text(&r.title, TITLE_SIZE),
        artist: clean_text(&r.artist, TITLE_SIZE),
        album_artist: clean_text(&r.album_artist, TITLE_SIZE),
        album: clean_text(&r.album, TITLE_SIZE),
        genre: clean_text(&r.genre, GENRE_SIZE),
        track_number: r.track,
        disc_number: r.disc,
        year: r.year,
        has_tags: false,
        compilation: r.compilation,
        series: clean_text(&r.series, SERIES_SIZE),
        series_part: clean_text(&r.series_part, SERIES_PART_SIZE),
        has_track_gain: r.has_track_gain,
        has_album_gain: r.has_album_gain,
        track_gain_db: r.track_gain,
        album_gain_db: r.album_gain,
        track_peak: r.track_peak,
        album_peak: r.album_peak,
    };
    let _ = cue;
    m.has_tags = !m.title.is_empty() || !m.artist.is_empty() || !m.album.is_empty() || !m.genre.is_empty();
    m
}

fn read_with(path: &str, ex: &mut Extras) -> Metadata {
    let mut r = Raw::default();
    if read_cue(path, &mut r) {
        return finish(r, true);
    }
    match format::detect(path) {
        // A raw .aac carries its tags up front, as an MP3 does.
        Format::Mp3 | Format::AacAdts => read_mp3(path, &mut r, ex),
        Format::Flac => read_flac(path, &mut r, ex),
        Format::OggVorbis | Format::Opus => read_ogg(path, &mut r, ex),
        Format::AacMp4 | Format::AlacMp4 => read_mp4(path, &mut r, ex),
        Format::Dsd => read_dsd(path, &mut r, ex),
        Format::WavPack | Format::Ape => read_ape(path, &mut r, ex),
        _ => {
            let mut magic = [0u8; 4];
            if let Ok(mut f) = File::open(path) {
                let _ = f.read_exact(&mut magic);
            }
            match &magic {
                b"RIFF" => read_wav(path, &mut r, ex),
                b"FORM" => read_aiff(path, &mut r, ex),
                b"caff" => read_caf(path, &mut r),
                _ => {}
            }
        }
    }
    read_sidecar(path, &mut r);
    finish(r, false)
}

/// Whatever tags the file has; every field filled (empty or 0 when absent).
pub fn read(path: &str) -> Metadata {
    read_with(path, &mut Extras::default())
}

/// The lyrics the file carries; timed text wins over plain.
pub fn read_lyrics(path: &str) -> Option<String> {
    let mut ex = Extras { want_lyrics: true, ..Default::default() };
    read_with(path, &mut ex);
    ex.lyrics.map(|l| String::from_utf8_lossy(&l).into_owned())
}

/// The tags, and the description as plain text (8 KB at most).
pub fn read_with_description(path: &str) -> (Metadata, Option<String>) {
    let mut ex = Extras { want_desc: true, ..Default::default() };
    let m = read_with(path, &mut ex);
    (m, ex.desc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{flacmeta, id3chap, oggtags};

    fn tmp(name: &str, data: &[u8]) -> String {
        let p = std::env::temp_dir().join(format!("sonix-meta-{}-{name}", std::process::id()));
        std::fs::write(&p, data).unwrap();
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn encodings() {
        assert_eq!(id3_decode_text(0, b"Caf\xe9", 256), "Café".as_bytes());
        assert_eq!(id3_decode_text(0, "Café".as_bytes(), 256), "Café".as_bytes());
        assert_eq!(String::from_utf8(id3_decode_text(0, b"\xc0\xeb\xe8\xf1\xe0", 256)).unwrap(), "Алиса");
        assert_eq!(String::from_utf8(id3_decode_text(0, b"M\xfcller \xc4\xd6\xdcX", 256)).unwrap(), "Müller ÄÖÜX");
        assert_eq!(String::from_utf8(id3_decode_text(1, b"\xff\xfeH\0i\0\0\0", 256)).unwrap(), "Hi");
        assert_eq!(resolve_tcon_genre(b"(17)"), b"Rock");
        assert_eq!(resolve_tcon_genre(b"(17)Indie"), b"Indie");
        assert_eq!(resolve_tcon_genre(b"8"), b"Jazz");
        let mut a = b"A".to_vec();
        append_value(&mut a, 256, b"B ");
        append_value(&mut a, 256, b"a");
        assert_eq!(a, b"A; B");
        assert_eq!(clean_text(b"  x\ty\n ", 256), "x y");
        assert_eq!(clean_text(b"caf\xe9", 256), "café");
        assert_eq!(strtod(b" -7.50 dB"), Some(-7.5));
    }

    #[test]
    fn mp3_with_v23_and_v1() {
        let mut tag = id3chap::build_tag(3, &[(b"TIT2", b"\0Song".to_vec()), (b"TPE1", b"\x01\xff\xfeA\0\0\0".to_vec()), (b"TRCK", b"\x003/12".to_vec()), (b"TCON", b"\x00(13)".to_vec()), (b"TXXX", b"\x00replaygain_track_gain\0-6.5 dB".to_vec()), (b"USLT", b"\x00eng\0[00:01.00]la".to_vec())]);
        tag.extend_from_slice(&[0; 20]);
        tag.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
        let mut v1 = [0u8; 128];
        v1[..3].copy_from_slice(b"TAG");
        v1[63..68].copy_from_slice(b"Album");
        v1[93..97].copy_from_slice(b"1999");
        tag.extend_from_slice(&v1);
        let p = tmp("a.mp3", &tag);
        let m = read(&p);
        assert_eq!((m.title.as_str(), m.artist.as_str(), m.album.as_str(), m.genre.as_str()), ("Song", "A", "Album", "Pop"));
        assert_eq!((m.track_number, m.year, m.has_track_gain, m.track_gain_db), (3, 1999, true, -6.5));
        assert_eq!(read_lyrics(&p).as_deref(), Some("[00:01.00]la"));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn flac_and_ogg_and_sidecar() {
        let body = flacmeta::comment_body(&[b"TITLE=T", b"ARTIST=A", b"artist=B", b"ALBUMARTIST=Various Artists", b"COMPILATION=1", b"DISCNUMBER=2/3", b"DESCRIPTION=<p>One</p><p>Two &amp; more</p>"]);
        let p = tmp("b.flac", &flacmeta::build(&[(0, vec![0; 34]), (4, body)]));
        let (m, desc) = read_with_description(&p);
        assert_eq!((m.artist.as_str(), m.disc_number, m.compilation), ("A; B", 2, true));
        assert_eq!(shown_artist(&m), "A; B");
        assert_eq!(desc.as_deref(), Some("One\nTwo & more"));
        std::fs::write(format!("{p}.tags"), "title=From API\ntrack=7\n").unwrap();
        let m = read(&p);
        assert_eq!((m.title.as_str(), m.track_number), ("From API", 7));
        let _ = std::fs::remove_file(format!("{p}.tags"));
        let _ = std::fs::remove_file(p);
        let o = tmp("c.ogg", &oggtags::build_vorbis(&[b"TITLE=Ogg", b"TRACKNUMBER=4"]));
        let m = read(&o);
        assert_eq!((m.title.as_str(), m.track_number, m.has_tags), ("Ogg", 4, true));
        let _ = std::fs::remove_file(o);
    }

    #[test]
    fn wav_info() {
        let mut list = b"INFO".to_vec();
        list.extend_from_slice(b"INAM\x05\0\0\0Title\0");
        list.extend_from_slice(b"IART\x03\0\0\0Bob\0");
        let mut riff = b"WAVE".to_vec();
        riff.extend_from_slice(b"fmt \x10\0\0\0");
        riff.extend_from_slice(&[0; 16]);
        riff.extend_from_slice(b"LIST");
        riff.extend_from_slice(&(list.len() as u32).to_le_bytes());
        riff.extend(list);
        let mut file = b"RIFF".to_vec();
        file.extend_from_slice(&(riff.len() as u32).to_le_bytes());
        file.extend(riff);
        let p = tmp("d.wav", &file);
        let m = read(&p);
        assert_eq!((m.title.as_str(), m.artist.as_str()), ("Title", "Bob"));
        let _ = std::fs::remove_file(p);
    }
}
