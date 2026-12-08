//! `src/system/library/cue.c`: a CD ripped as one long file plus a .cue
//! sheet saying where each track starts.
//!
//! ```text
//!   REM GENRE Rock
//!   REM DATE 1973
//!   PERFORMER "Some Band"
//!   TITLE "Some Album"
//!   FILE "album.flac" WAVE
//!     TRACK 01 AUDIO
//!       TITLE "First Song"
//!       INDEX 01 00:00:00
//! ```
//!
//! Sheets come off a card anyone can write to, so nothing here trusts the
//! file: oversized fields truncate (to the C field sizes), absurd counts and
//! timestamps are dropped, and an unreadable sheet is simply "not a sheet".
//! A WAV with RIFF markers stands in for a sheet of its own.
//!
//! Text is taken as UTF-8; a non-UTF-8 sheet is tried as GBK/CP936 and kept as
//! raw bytes only when neither decoding fits.

use crate::core::utils::has_extension;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};

pub const MAX_TRACKS: usize = 99;

/// fgets' buffer: a longer line keeps its first chunk, the rest is dropped.
const LINE_MAX: usize = 1024;
/// A file that never stops giving lines stops being read.
const MAX_LINES: usize = 20000;
/// ~69 days of audio: past this a timestamp is not one.
const MAX_MINUTES: u64 = 100_000;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CueTrack {
    /// The TRACK number as written.
    pub number: u32,
    pub title: String,
    pub performer: String,
    /// From INDEX 01 (INDEX 00 is the pre-gap).
    pub begin_ms: u64,
    /// Where the next track starts; 0 on the last.
    pub end_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CueSheet {
    /// Absolute path of the file FILE points at.
    pub audio_path: String,
    /// The sheet's TITLE.
    pub album: String,
    /// The sheet's PERFORMER.
    pub performer: String,
    /// REM GENRE, empty when absent.
    pub genre: String,
    /// REM DATE, 0 when absent.
    pub year: u32,
    /// REM DISCNUMBER, 0 when absent.
    pub disc: u32,
    /// A sheet over a disc already split one file per track: only the first
    /// file's track is here, and the library leaves such a sheet alone.
    pub split: bool,
    pub tracks: Vec<CueTrack>,
}

/// At most `size - 1` bytes (the C field), cut on a character boundary.
fn bounded(s: &[u8], size: usize) -> String {
    let mut s = &s[..s.len().min(size - 1)];
    if let Err(e) = std::str::from_utf8(s) {
        if e.error_len().is_none() {
            s = &s[..e.valid_up_to()];
        }
    }
    String::from_utf8_lossy(s).into_owned()
}

fn skip_ws(s: &[u8]) -> &[u8] {
    let n = s.iter().take_while(|&&c| c == b' ' || c == b'\t').count();
    &s[n..]
}

/// The next whitespace-delimited word, upper-cased (at most `size - 1`
/// bytes kept), and what follows it. Sheets are written by hand as often as
/// by a ripper.
fn next_keyword(s: &[u8], size: usize) -> (String, &[u8]) {
    let s = skip_ws(s);
    let n = s.iter().take_while(|&&c| c != b' ' && c != b'\t').count();
    let word: Vec<u8> = s[..n].iter().take(size - 1).map(|c| c.to_ascii_uppercase()).collect();
    (String::from_utf8_lossy(&word).into_owned(), &s[n..])
}

/// The type token after a bare FILE name ("FILE album.wav WAVE"); only a
/// known keyword is dropped.
fn is_file_type_word(w: &[u8]) -> bool {
    const TYPES: [&str; 14] =
        ["WAVE", "MP3", "AIFF", "BINARY", "MOTOROLA", "FLAC", "APE", "WV", "OGG", "VORBIS", "AAC", "MP4", "M4A", "OPUS"];
    TYPES.iter().any(|t| t.as_bytes().eq_ignore_ascii_case(w))
}

/// A command's argument: `TITLE "Some Song"` and `TITLE Some Song` both work.
/// `drop_type_word` is for FILE, where a bare name is followed by the format.
fn read_value(s: &[u8], size: usize, drop_type_word: bool) -> String {
    let s = skip_ws(s);
    if let Some(rest) = s.strip_prefix(b"\"") {
        let n = rest.iter().position(|&c| c == b'"').unwrap_or(rest.len());
        return bounded(&rest[..n], size);
    }
    let trim = |v: &[u8]| -> usize { v.len() - v.iter().rev().take_while(|&&c| c == b' ' || c == b'\t').count() };
    let mut v = &s[..s.len().min(size - 1)];
    v = &v[..trim(v)];
    if drop_type_word {
        if let Some(sp) = v.iter().rposition(|&c| c == b' ') {
            if is_file_type_word(&v[sp + 1..]) {
                v = &v[..sp];
                v = &v[..trim(v)];
            }
        }
    }
    bounded(v, size)
}

/// mm:ss:ff at 75 frames a second, or mm:ss. Out of range is refused, not
/// clamped: a wrong offset sends the decoder into another track.
fn parse_msf(s: &[u8]) -> Option<u64> {
    let mut s = skip_ws(s);
    let mut field = [0u64; 3];
    let mut count = 0;
    while count < 3 {
        let digits = s.iter().take_while(|c| c.is_ascii_digit()).count();
        if digits == 0 {
            return None;
        }
        // No overflow, and nothing sane is this long.
        field[count] = s[..digits.min(9)].iter().fold(0, |v, &c| v * 10 + (c - b'0') as u64);
        count += 1;
        s = &s[digits..];
        match s.strip_prefix(b":") {
            Some(rest) => s = rest,
            None => break,
        }
    }
    if count < 2 || field[0] > MAX_MINUTES || field[1] > 59 || field[2] > 74 {
        return None;
    }
    Some((field[0] * 60 + field[1]) * 1000 + field[2] * 1000 / 75)
}

/// strtol(s, NULL, 10) as the C code uses it: leading digits after an
/// optional sign, 0 when there are none.
fn strtol(s: &str) -> i64 {
    crate::core::utils::strtoll(s).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Locating the audio file
// ---------------------------------------------------------------------------

fn file_exists(p: &str) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file())
}

fn dir_names(dir: &str) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default()
}

fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// FAT is case-insensitive but the sheet and the directory rarely agree on
/// case, and the vfat mount is not always forgiving: the directory is scanned
/// for a name that differs only in case.
fn match_in_dir(dir: &str, name: &str) -> Option<String> {
    dir_names(dir)
        .into_iter()
        .filter(|n| n.eq_ignore_ascii_case(name))
        .map(|n| join(dir, &n))
        .find(|p| p.len() < 512 && file_exists(p))
}

/// The audio under another extension: a disc ripped to WAV and converted
/// afterwards, the sheet still naming the .wav. The earlier extensions first.
fn match_other_extension(dir: &str, name: &str) -> Option<String> {
    const EXTS: [&str; 13] =
        [".flac", ".wav", ".wv", ".ape", ".m4a", ".alac", ".aif", ".aiff", ".mp3", ".ogg", ".opus", ".dsf", ".dff"];
    let stem = name.rfind('.').unwrap_or(name.len());
    if stem == 0 {
        return None;
    }
    let mut best: Option<(usize, String)> = None;
    for n in dir_names(dir) {
        let b = n.as_bytes();
        if b.len() <= stem || !b[..stem].eq_ignore_ascii_case(&name.as_bytes()[..stem]) || b[stem] != b'.' {
            continue;
        }
        if let Some(i) = EXTS.iter().position(|e| e.as_bytes().eq_ignore_ascii_case(&b[stem..])) {
            if best.as_ref().is_none_or(|(bi, _)| i < *bi) && n.len() < 256 {
                best = Some((i, n));
            }
        }
    }
    let p = join(dir, &best?.1);
    (p.len() < 512 && file_exists(&p)).then_some(p)
}

/// The FILE field as an absolute path on the card, or `None`.
fn resolve_audio(cue_path: &str, field: &str) -> Option<String> {
    if field.is_empty() {
        return None;
    }
    // Backslashes only come from a PC-written sheet, where they separate.
    let rel = field.replace('\\', "/");
    let dir = match cue_path.rfind('/') {
        Some(0) => "/".to_owned(), // the sheet sits in the root
        Some(i) => cue_path[..i].to_owned(),
        None => ".".to_owned(),
    };
    // As written, relative to the sheet unless absolute.
    let direct = if rel.starts_with('/') { rel.clone() } else { join(&dir, &rel) };
    let fits = direct.len() < 512;
    if fits && file_exists(&direct) {
        return Some(direct);
    }
    let base = rel.rsplit('/').next().unwrap_or(&rel);
    // The same folder as the name asked for, ignoring case.
    if fits {
        if let Some(i) = direct.rfind('/') {
            let sub = if i == 0 { "/" } else { &direct[..i] };
            if let Some(p) = match_in_dir(sub, &direct[i + 1..]) {
                return Some(p);
            }
        }
    }
    // Last resort: the bare name next to the sheet (a stale PC path, a
    // sub-folder that no longer exists), then other case, then other extension.
    let next_to = join(&dir, base);
    if next_to.len() < 512 && file_exists(&next_to) {
        return Some(next_to);
    }
    match_in_dir(&dir, base).or_else(|| match_other_extension(&dir, base))
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

fn parse_rem(args: &[u8], out: &mut CueSheet) {
    let (key, rest) = next_keyword(args, 16);
    match key.as_str() {
        "GENRE" => out.genre = read_value(rest, 96, false),
        "DISCNUMBER" => {
            let disc = strtol(&read_value(rest, 32, false));
            if (1..=999).contains(&disc) {
                out.disc = disc as u32;
            }
        }
        "DATE" | "YEAR" => {
            // "1973", "1973-05-01", "May 1973": the first run of digits, if it
            // is a year.
            let v = read_value(rest, 32, false);
            if let Some(i) = v.find(|c: char| c.is_ascii_digit()) {
                let year = strtol(&v[i..]);
                if (1000..=9999).contains(&year) {
                    out.year = year as u32;
                }
            }
        }
        _ => {}
    }
}

/// fgets: up to LINE_MAX - 1 bytes or through the newline. `None` at the end.
fn fgets(r: &mut impl BufRead, line: &mut Vec<u8>) -> Option<bool> {
    line.clear();
    loop {
        let buf = r.fill_buf().ok()?;
        if buf.is_empty() {
            return (!line.is_empty()).then_some(false);
        }
        let room = LINE_MAX - 1 - line.len();
        let take = buf.iter().take(room).position(|&c| c == b'\n').map(|i| i + 1);
        match take {
            Some(n) => {
                line.extend_from_slice(&buf[..n]);
                r.consume(n);
                return Some(true);
            }
            None => {
                let n = buf.len().min(room);
                line.extend_from_slice(&buf[..n]);
                r.consume(n);
                if line.len() == LINE_MAX - 1 {
                    return Some(false);
                }
            }
        }
    }
}

#[cfg(unix)]
fn iconv_all(from: &[u8], input: &[u8]) -> Option<Vec<u8>> {
    unsafe {
        let cd = libc::iconv_open(b"UTF-8\0".as_ptr() as *const _, from.as_ptr() as *const _);
        if cd as isize == -1 {
            return None;
        }
        let mut out = vec![0u8; input.len().saturating_mul(4).saturating_add(1)];
        let mut inbuf = input.as_ptr() as *mut libc::c_char;
        let mut inleft = input.len();
        let mut outbuf = out.as_mut_ptr() as *mut libc::c_char;
        let mut outleft = out.len().saturating_sub(1);
        let r = libc::iconv(cd, &mut inbuf, &mut inleft, &mut outbuf, &mut outleft);
        libc::iconv_close(cd);
        if r == usize::MAX || inleft != 0 {
            return None;
        }
        let written = out.len().saturating_sub(1).saturating_sub(outleft);
        out.truncate(written);
        Some(out)
    }
}

#[cfg(unix)]
fn gbk_roundtrip(original: &[u8], converted: &[u8]) -> bool {
    unsafe {
        let cd = libc::iconv_open(b"GBK\0".as_ptr() as *const _, b"UTF-8\0".as_ptr() as *const _);
        if cd as isize == -1 {
            return false;
        }
        let mut back = vec![0u8; original.len().saturating_add(1)];
        let mut inbuf = converted.as_ptr() as *mut libc::c_char;
        let mut inleft = converted.len();
        let mut outbuf = back.as_mut_ptr() as *mut libc::c_char;
        let mut outleft = back.len();
        let r = libc::iconv(cd, &mut inbuf, &mut inleft, &mut outbuf, &mut outleft);
        libc::iconv_close(cd);
        if r == usize::MAX || inleft != 0 {
            return false;
        }
        let written = back.len().saturating_sub(outleft);
        written == original.len() && &back[..written] == original
    }
}

fn decode_cue_bytes(mut input: &[u8]) -> Vec<u8> {
    // A UTF-8 BOM at the start is not content.
    if input.starts_with(b"\xEF\xBB\xBF") {
        input = &input[3..];
    }
    if std::str::from_utf8(input).is_ok() {
        return input.to_vec();
    }
    #[cfg(unix)]
    {
        if let Some(out) = iconv_all(b"GBK\0", input) {
            if gbk_roundtrip(input, &out) {
                return out;
            }
        }
    }
    // Fall back to raw bytes when neither transcoding succeeds.
    input.to_vec()
}

/// Parses the sheet at `cue_path` (or a WAV with markers). `None` when it is
/// not a usable sheet: no FILE, no track with an INDEX, or the audio file it
/// names is not there.
pub fn parse(cue_path: &str) -> Option<CueSheet> {
    if cue_path.is_empty() {
        return None;
    }
    if wav_has_markers(cue_path) {
        return parse_wav(cue_path);
    }
    let mut raw = Vec::new();
    File::open(cue_path).ok()?.read_to_end(&mut raw).ok()?;
    let text = decode_cue_bytes(&raw);
    let mut r = BufReader::new(std::io::Cursor::new(text));
    let mut out = CueSheet::default();
    let mut file_field: Option<String> = None;
    // A track counts only once an INDEX 01 places it.
    let mut placed: Vec<bool> = Vec::new();
    let mut current: Option<usize> = None;
    // TITLE and PERFORMER mean the album before the first TRACK; a skipped
    // track (data, over the cap) still opens a track scope.
    let mut in_track = false;
    let mut line = Vec::with_capacity(LINE_MAX);
    let mut discard_rest = false;

    for _ in 0..MAX_LINES {
        let Some(complete) = fgets(&mut r, &mut line) else { break };
        // The rest of an over-long line is thrown away, so its tail is never
        // mistaken for a command.
        if discard_rest {
            discard_rest = !complete;
            continue;
        }
        discard_rest = !complete;
        while line.last().is_some_and(|&c| c == b'\n' || c == b'\r') {
            line.pop();
        }
        let p = &line[..];
        let (command, args) = next_keyword(p, 16);
        match command.as_str() {
            "" => {}
            "REM" => parse_rem(args, &mut out),
            "FILE" => {
                // A second FILE measures every later offset from another zero:
                // stop and keep what is right. At most one track placed in the
                // first file makes this a sheet over split files.
                if file_field.is_some() {
                    out.split = placed.iter().filter(|&&p| p).count() <= 1;
                    break;
                }
                file_field = Some(read_value(args, LINE_MAX, true));
            }
            "TITLE" => match current {
                Some(c) => out.tracks[c].title = read_value(args, 160, false),
                None if !in_track => out.album = read_value(args, 160, false),
                None => {}
            },
            "PERFORMER" => match current {
                Some(c) => out.tracks[c].performer = read_value(args, 160, false),
                None if !in_track => out.performer = read_value(args, 160, false),
                None => {}
            },
            "TRACK" => {
                current = None;
                in_track = true;
                let (number, rest) = next_keyword(args, 16);
                let (kind, _) = next_keyword(rest, 16);
                // A data track is not in the audio file; a missing type is audio.
                if !kind.is_empty() && kind != "AUDIO" {
                    continue;
                }
                let value = crate::core::utils::strtoll(&number);
                let Some(value) = value.filter(|v| (1..=9999).contains(v)) else { continue };
                if out.tracks.len() >= MAX_TRACKS {
                    continue; // claiming hundreds: keep the first 99
                }
                out.tracks.push(CueTrack { number: value as u32, ..Default::default() });
                placed.push(false);
                current = Some(out.tracks.len() - 1);
            }
            "INDEX" => {
                let Some(c) = current else { continue };
                let (number, rest) = next_keyword(args, 16);
                if strtol(&number) != 1 {
                    continue; // INDEX 00 is the pre-gap, higher ones sub-cues
                }
                if let Some(begin) = parse_msf(rest) {
                    out.tracks[c].begin_ms = begin;
                    placed[c] = true;
                }
            }
            // FLAGS, ISRC, SONGWRITER, CATALOG, PREGAP, POSTGAP, ...
            _ => {}
        }
    }

    let file_field = file_field?;
    // Drop the headings that never got an INDEX 01; numbers stay as written.
    let mut i = 0;
    out.tracks.retain(|_| {
        i += 1;
        placed[i - 1]
    });
    if out.tracks.is_empty() {
        return None;
    }
    let n = out.tracks.len();
    for i in 0..n {
        if out.tracks[i].performer.is_empty() {
            out.tracks[i].performer = out.performer.clone();
        }
        // The last track runs to the end of the file, and so does a track a
        // scrambled sheet placed after the one that follows it.
        out.tracks[i].end_ms = 0;
        if i + 1 < n && out.tracks[i + 1].begin_ms > out.tracks[i].begin_ms {
            out.tracks[i].end_ms = out.tracks[i + 1].begin_ms;
        }
    }
    out.audio_path = resolve_audio(cue_path, &file_field)?;
    Some(out)
}

// ---------------------------------------------------------------------------
// Markers inside a WAV
//
// A WAV can carry its own track list: the RIFF "cue " chunk is a list of
// points into the audio, and the "LIST"/"adtl" chunk gives each a label. It is
// what a vinyl rip made in Audition or Audacity looks like. The markers become
// the same sheet a .cue produces, with the WAV standing in for the sheet.
// ---------------------------------------------------------------------------

/// Chunks to look at before calling it a loop.
const WAV_MAX_CHUNK_WALK: usize = 4096;
/// The shortest stretch between markers that is still a track (the Red Book
/// minimum): editors leave stray points behind.
const WAV_MIN_TRACK_MS: u64 = 4000;

struct Marker {
    id: u32,    // the cue point's own name, which the labels refer to
    frame: u64, // frames from the start of the audio
    label: String,
}

fn le32(p: &[u8]) -> u32 {
    u32::from_le_bytes(p[..4].try_into().unwrap())
}
fn le16(p: &[u8]) -> u16 {
    u16::from_le_bytes([p[0], p[1]])
}

/// The "cue " points and their labels, with the rate and the length in
/// frames. Empty without a format chunk.
fn wav_read_markers(f: &mut File) -> (Vec<Marker>, u32, u64) {
    let none = (Vec::new(), 0, 0);
    let mut header = [0u8; 12];
    if f.read_exact(&mut header).is_err() || &header[..4] != b"RIFF" || &header[8..] != b"WAVE" {
        return none;
    }
    let mut marks: Vec<Marker> = Vec::new();
    let (mut rate, mut channels, mut bits, mut data_bytes) = (0u32, 0u16, 0u16, 0u64);
    for _ in 0..WAV_MAX_CHUNK_WALK {
        let mut head = [0u8; 8];
        if f.read_exact(&mut head).is_err() {
            break;
        }
        let size = le32(&head[4..]);
        let Ok(body) = f.stream_position() else { break };
        // u64: a two-gigabyte side (24/192 is one) must not turn negative.
        // Chunks are padded to an even length, and the pad is not counted.
        let next = body + size as u64 + (size & 1) as u64;
        match &head[..4] {
            b"fmt " if size >= 16 => {
                let mut fmt = [0u8; 16];
                if f.read_exact(&mut fmt).is_ok() {
                    channels = le16(&fmt[2..]);
                    rate = le32(&fmt[4..]);
                    bits = le16(&fmt[14..]);
                }
            }
            b"data" => data_bytes = size as u64,
            b"cue " if size >= 4 => {
                let mut points = [0u8; 4];
                if f.read_exact(&mut points).is_ok() {
                    // The file's count against the chunk's own length: the smaller.
                    let declared = le32(&points).min((size - 4) / 24);
                    for _ in 0..declared {
                        if marks.len() >= MAX_TRACKS {
                            break;
                        }
                        let mut point = [0u8; 24];
                        if f.read_exact(&mut point).is_err() {
                            break;
                        }
                        // Byte 20 is the sample offset in the data chunk, what every
                        // writer fills in; dwPosition (byte 4) is often zero.
                        marks.push(Marker { id: le32(&point), frame: le32(&point[20..]) as u64, label: String::new() });
                    }
                }
            }
            b"LIST" if size >= 4 => {
                let mut kind = [0u8; 4];
                if f.read_exact(&mut kind).is_ok() && &kind == b"adtl" {
                    let list_end = body + size as u64;
                    for _ in 0..WAV_MAX_CHUNK_WALK {
                        let Ok(at) = f.stream_position() else { break };
                        if at + 8 > list_end {
                            break;
                        }
                        let mut sub = [0u8; 8];
                        if f.read_exact(&mut sub).is_err() {
                            break;
                        }
                        let sub_size = le32(&sub[4..]);
                        let sub_body = at + 8;
                        let sub_next = sub_body + sub_size as u64 + (sub_size & 1) as u64;
                        // "labl" is the marker's name, what a track list wants.
                        if &sub[..4] == b"labl" && (5..4096).contains(&sub_size) {
                            let mut id = [0u8; 4];
                            let mut text = vec![0u8; ((sub_size - 4) as usize).min(159)];
                            if f.read_exact(&mut id).is_ok() && f.read_exact(&mut text).is_ok() {
                                let end = text.iter().position(|&c| c == 0 || c == b'\r' || c == b'\n');
                                let label = bounded(&text[..end.unwrap_or(text.len())], 160);
                                if let Some(m) = marks.iter_mut().find(|m| m.id == le32(&id)) {
                                    m.label = label;
                                }
                            }
                        }
                        // A zero-size sub-chunk is legal; past the list is not.
                        if sub_next > list_end || f.seek(SeekFrom::Start(sub_next)).is_err() {
                            break;
                        }
                    }
                }
            }
            _ => {}
        }
        // A zero-size chunk ("fact", an empty "LIST") still advances by its header.
        if f.seek(SeekFrom::Start(next)).is_err() {
            break;
        }
    }
    if rate == 0 || channels == 0 || bits == 0 {
        return none; // nothing to turn frames into time with
    }
    let frame_bytes = channels as u64 * (bits / 8) as u64;
    (marks, rate, if frame_bytes != 0 { data_bytes / frame_bytes } else { 0 })
}

fn parse_wav(path: &str) -> Option<CueSheet> {
    let (mut marks, rate, total) = wav_read_markers(&mut File::open(path).ok()?);
    if marks.is_empty() || rate == 0 {
        return None;
    }
    marks.sort_by_key(|m| m.frame);
    // Markers past the end describe another file, and one just before it
    // would open an empty track.
    let min_frames = rate as u64 * WAV_MIN_TRACK_MS / 1000;
    let last_usable = total.saturating_sub(min_frames);
    while total > 0 && marks.last().is_some_and(|m| m.frame >= last_usable) {
        marks.pop();
    }
    // Markers closer together than a track can be are one boundary.
    let mut kept: Vec<Marker> = Vec::new();
    for m in marks {
        if kept.last().is_some_and(|k| m.frame < k.frame + min_frames) {
            continue;
        }
        kept.push(m);
    }
    // One marker is a loop point or a note, not a track list.
    if kept.len() < 2 {
        return None;
    }
    // Markers that begin further in leave a first track before them.
    let implicit_first = kept[0].frame * 1000 / rate as u64 >= WAV_MIN_TRACK_MS;
    let count = (kept.len() + implicit_first as usize).min(MAX_TRACKS);
    let mut tracks: Vec<CueTrack> = (0..count)
        .map(|i| {
            let mark = if implicit_first { i.checked_sub(1) } else { Some(i) };
            let mut t = CueTrack { number: i as u32 + 1, ..Default::default() };
            if let Some(m) = mark.map(|m| &kept[m]) {
                t.begin_ms = m.frame * 1000 / rate as u64;
                t.title = m.label.clone();
            }
            t
        })
        .collect();
    for i in 0..count - 1 {
        tracks[i].end_ms = tracks[i + 1].begin_ms;
    }
    Some(CueSheet { audio_path: bounded(path.as_bytes(), 512), tracks, ..Default::default() })
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

/// True for a .wav/.wave, which may carry its own track list in RIFF markers
/// and then goes to [`parse`] like a sheet. Only the name is looked at.
pub fn wav_has_markers(path: &str) -> bool {
    has_extension(path, ".wav") && path.len() > 4 || has_extension(path, ".wave") && path.len() > 5
}

/// True when the name ends in ".cue" (case-insensitive).
pub fn is_sheet(path: &str) -> bool {
    path.len() > 4 && has_extension(path, ".cue")
}

/// The virtual path of one track of a sheet, 1-based:
/// `/mnt/sd/Music/Album/album.cue?track=3`.
pub fn virtual_path(cue_path: &str, track_number: u32) -> String {
    if track_number < 1 {
        return String::new();
    }
    format!("{cue_path}?track={track_number}")
}

/// Splits a virtual path into the sheet and the 1-based track number; 0 for
/// an ordinary path. A real name may contain '?', so only a last
/// "?track=<digits>" tail counts.
pub fn split_path(path: &str) -> (&str, u32) {
    if let Some(mark) = path.rfind('?') {
        if let Some(digits) = path[mark..].strip_prefix("?track=") {
            if !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit()) {
                if let Ok(n) = digits.parse::<u32>() {
                    if (1..=MAX_TRACKS as u32).contains(&n) {
                        return (&path[..mark], n);
                    }
                }
            }
        }
    }
    (path, 0)
}

/// Orders two tracks of the same sheet by number (alphabetically, ten comes
/// before two). `None` when they are not tracks of one sheet.
pub fn order_tracks(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    let (sa, ta) = split_path(a);
    let (sb, tb) = split_path(b);
    (ta > 0 && tb > 0 && sa == sb).then(|| ta.cmp(&tb))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> String {
        let d = std::env::temp_dir().join(format!("sonix-cue-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.to_string_lossy().replace('\\', "/")
    }

    #[test]
    fn a_sheet() {
        let d = dir("a");
        std::fs::write(format!("{d}/Album.FLAC"), b"x").unwrap();
        let sheet = "\u{feff}REM GENRE Rock\r\nREM DATE \"May 1973\"\nREM DISCNUMBER 2\nPERFORMER \"Some Band\"\n\
                     TITLE Some Album  \nFILE \"D:\\rips\\album.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"First\"\n\
                     \x20   INDEX 00 00:00:00\n    INDEX 01 00:02:00\n  TRACK 02 MODE1/2352\n    TITLE \"Data\"\n\
                     \x20   INDEX 01 04:00:00\n  TRACK 03 AUDIO\n    TITLE \"Third\"\n    PERFORMER \"Guest\"\n\
                     \x20   INDEX 01 05:23:40\n  TRACK 04 AUDIO\n    TITLE \"No index\"\n";
        let p = format!("{d}/album.cue");
        std::fs::write(&p, sheet).unwrap();
        let s = parse(&p).unwrap();
        // Found despite the case (Windows finds it directly, Linux by the scan).
        assert!(s.audio_path.eq_ignore_ascii_case(&format!("{d}/Album.FLAC")), "{}", s.audio_path);
        assert_eq!((s.album.as_str(), s.performer.as_str(), s.genre.as_str()), ("Some Album", "Some Band", "Rock"));
        assert_eq!((s.year, s.disc, s.split), (1973, 2, false));
        assert_eq!(s.tracks.len(), 2);
        assert_eq!(s.tracks[0], CueTrack {
            number: 1,
            title: "First".into(),
            performer: "Some Band".into(),
            begin_ms: 2000,
            end_ms: 323_533
        });
        assert_eq!((s.tracks[1].number, s.tracks[1].performer.as_str(), s.tracks[1].end_ms), (3, "Guest", 0));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn missing_audio_and_other_extension() {
        let d = dir("b");
        let p = format!("{d}/x.cue");
        std::fs::write(&p, "FILE x.wav WAVE\nTRACK 1 AUDIO\nINDEX 01 0:00\n").unwrap();
        assert!(parse(&p).is_none());
        std::fs::write(format!("{d}/X.mp3"), b"x").unwrap();
        std::fs::write(format!("{d}/x.flac"), b"x").unwrap();
        assert_eq!(parse(&p).unwrap().audio_path, format!("{d}/x.flac"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn split_sheet_and_long_lines() {
        let d = dir("c");
        std::fs::write(format!("{d}/01.flac"), b"x").unwrap();
        let long = "x".repeat(3000);
        let p = format!("{d}/s.cue");
        std::fs::write(
            &p,
            format!("TITLE \"{long}\nTRACK 99 AUDIO\nFILE 01.flac WAVE\nTRACK 1 AUDIO\nINDEX 01 00:00:00\nFILE 02.flac WAVE\n"),
        )
        .unwrap();
        let s = parse(&p).unwrap();
        assert!(s.split);
        assert_eq!(s.album.len(), 159);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn msf() {
        assert_eq!(parse_msf(b" 05:23:40"), Some(323_533));
        assert_eq!(parse_msf(b"1:02"), Some(62_000));
        assert_eq!(parse_msf(b"1:60:00"), None);
        assert_eq!(parse_msf(b"1:00:75"), None);
        assert_eq!(parse_msf(b"12"), None);
    }

    #[test]
    fn paths() {
        assert_eq!(virtual_path("/a/b.cue", 3), "/a/b.cue?track=3");
        assert_eq!(split_path("/a/b.cue?track=3"), ("/a/b.cue", 3));
        assert_eq!(split_path("/a/what?.flac"), ("/a/what?.flac", 0));
        assert_eq!(split_path("/a/b.cue?track=100"), ("/a/b.cue?track=100", 0));
        assert_eq!(split_path("/a/b.cue?track=3x"), ("/a/b.cue?track=3x", 0));
        assert_eq!(order_tracks("/a.cue?track=10", "/a.cue?track=2"), Some(std::cmp::Ordering::Greater));
        assert_eq!(order_tracks("/a.cue?track=1", "/b.cue?track=2"), None);
        assert!(is_sheet("/x/A.CUE") && !is_sheet(".cue"));
        assert!(wav_has_markers("a.WAVE") && !wav_has_markers("a.flac"));
    }

    #[test]
    fn wav_markers() {
        let d = dir("d");
        let rate = 1000u32; // tiny: 1 frame per ms, mono 8-bit
        let mut riff = b"WAVE".to_vec();
        let mut fmt = vec![1, 0, 1, 0];
        fmt.extend_from_slice(&rate.to_le_bytes());
        fmt.extend_from_slice(&rate.to_le_bytes());
        fmt.extend_from_slice(&[1, 0, 8, 0]);
        let chunk = |id: &[u8], body: &[u8]| {
            let mut c = id.to_vec();
            c.extend_from_slice(&(body.len() as u32).to_le_bytes());
            c.extend_from_slice(body);
            if body.len() % 2 == 1 {
                c.push(0);
            }
            c
        };
        riff.extend(chunk(b"fmt ", &fmt));
        riff.extend(chunk(b"data", &vec![0x80; 60_000])); // 60 s
        let mut cue = 4u32.to_le_bytes().to_vec();
        for (id, frame) in [(1u32, 10_000u32), (2, 30_000), (3, 31_000), (4, 58_000)] {
            let mut p = [0u8; 24];
            p[..4].copy_from_slice(&id.to_le_bytes());
            p[20..].copy_from_slice(&frame.to_le_bytes());
            cue.extend_from_slice(&p);
        }
        riff.extend(chunk(b"cue ", &cue));
        let mut adtl = b"adtl".to_vec();
        let mut labl = 2u32.to_le_bytes().to_vec();
        labl.extend_from_slice(b"Side B\0");
        adtl.extend(chunk(b"labl", &labl));
        riff.extend(chunk(b"LIST", &adtl));
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&(riff.len() as u32).to_le_bytes());
        wav.extend(riff);
        let p = format!("{d}/side.wav");
        std::fs::write(&p, wav).unwrap();

        let s = parse(&p).unwrap();
        assert_eq!(s.audio_path, p);
        // An implicit first track; 31 s is too close to 30 s; 58 s too near the end.
        let got: Vec<_> = s.tracks.iter().map(|t| (t.number, t.begin_ms, t.end_ms, t.title.as_str())).collect();
        assert_eq!(got, [(1, 0, 10_000, ""), (2, 10_000, 30_000, ""), (3, 30_000, 0, "Side B")]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn gbk_sheet_is_transcoded() {
        let d = dir("gbk");
        let wav_name = "专辑.wav";
        std::fs::write(format!("{d}/{wav_name}"), b"x").unwrap();
        // GBK/CP936-encoded sheet (not valid UTF-8).
        let mut cue: Vec<u8> = Vec::new();
        cue.extend_from_slice(b"REM GENRE \"\xB8\xE8\xC7\xFA\"\n");
        cue.extend_from_slice(b"PERFORMER \"\xB8\xE8\xCA\xD6\"\n");
        cue.extend_from_slice(b"TITLE \"\xD7\xA8\xBC\xAD\"\n");
        cue.extend_from_slice(b"FILE \"\xD7\xA8\xBC\xAD.wav\" WAVE\n");
        cue.extend_from_slice(b"  TRACK 01 AUDIO\n");
        cue.extend_from_slice(b"    TITLE \"\xB5\xDA\xD2\xBB\xCA\xD7\"\n");
        cue.extend_from_slice(b"    INDEX 01 00:00:00\n");
        cue.extend_from_slice(b"  TRACK 02 AUDIO\n");
        cue.extend_from_slice(b"    TITLE \"\xB5\xDA\xB6\xFE\xCA\xD7\"\n");
        cue.extend_from_slice(b"    INDEX 01 03:00:00\n");
        let p = format!("{d}/专辑.cue");
        std::fs::write(&p, cue).unwrap();

        let s = parse(&p).unwrap();
        assert_eq!(s.tracks.len(), 2);
        assert_eq!(s.album, "专辑");
        assert_eq!(s.performer, "歌手");
        assert_eq!(s.genre, "歌曲");
        assert_eq!(s.audio_path, format!("{d}/{wav_name}"));
        assert_eq!(s.tracks[0].title, "第一首");
        assert_eq!(s.tracks[1].title, "第二首");
        assert_eq!((s.tracks[0].begin_ms, s.tracks[1].begin_ms), (0, 180_000));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
