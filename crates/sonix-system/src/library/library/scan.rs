//! The scan half of library.c: walking the card, reading tags into the
//! index, Detect changes, and filing the index again under changed rules
//! (split artists/genres, joined albums).

use super::collate;
use super::{lib, Lib, UpdateEvent};
use crate::core::config;
use crate::core::utils::has_extension;
use crate::db::{Step, Stmt};
use crate::library::metadata::Metadata;
use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::SeqCst};
use std::sync::Mutex;

pub const SPLIT_SEMICOLON: u32 = 1 << 0;
pub const SPLIT_SLASH: u32 = 1 << 1;
pub const SPLIT_AMPERSAND: u32 = 1 << 2;
pub const SPLIT_COMMA: u32 = 1 << 3;
/// feat., ft., featuring, as a word.
pub const SPLIT_FEAT: u32 = 1 << 4;
/// vs., versus, as a word.
pub const SPLIT_VS: u32 = 1 << 5;
/// x as a word, lower case, and the multiplication sign.
pub const SPLIT_X: u32 = 1 << 6;
pub const SPLIT_PLUS: u32 = 1 << 7;
pub const SPLIT_WITH: u32 = 1 << 8;
pub const SPLIT_AND: u32 = 1 << 9;

const ARTIST_EXCEPTIONS_FILE: &str = "artist_exceptions.txt";
const ARTIST_EXCEPTIONS_DEFAULT: &str = "AC/DC";
const ARTIST_SEPARATORS_DEFAULT: u32 = SPLIT_SEMICOLON | SPLIT_SLASH | SPLIT_AMPERSAND | SPLIT_FEAT;
const GENRE_SEPARATORS_DEFAULT: u32 = SPLIT_SEMICOLON | SPLIT_SLASH | SPLIT_COMMA;
const SPLIT_MAX: usize = 16;
const SPLIT_NAME_MAX: usize = 256;

// ---------------------------------------------------------------------------
// what a file is
// ---------------------------------------------------------------------------

/// Everything the player plays, but .m4b (audiobooks) and .mp4 (films).
pub fn is_playable(name: &str) -> bool {
    [".wav", ".rf64", ".w64", ".mp3", ".flac", ".ogg", ".dsf", ".dff", ".aif", ".aiff", ".aifc", ".caf", ".opus", ".wv", ".m4a", ".alac", ".aac", ".ape", ".cue"].iter().any(|e| has_extension(name, e))
}

fn le32(p: &[u8]) -> u32 {
    u32::from_le_bytes([p[0], p[1], p[2], p[3]])
}

/// STREAMINFO: 20 bits of rate, 5 of depth.
fn probe_flac(f: &mut std::fs::File) -> Option<(i32, i32)> {
    let mut head = [0u8; 4];
    f.read_exact(&mut head).ok()?;
    if &head[..3] == b"ID3" {
        let mut rest = [0u8; 6];
        f.read_exact(&mut rest).ok()?;
        let skip = ((rest[2] as u64 & 0x7f) << 21) | ((rest[3] as u64 & 0x7f) << 14) | ((rest[4] as u64 & 0x7f) << 7) | (rest[5] as u64 & 0x7f);
        f.seek(SeekFrom::Start(10 + skip)).ok()?;
        f.read_exact(&mut head).ok()?;
    }
    if &head != b"fLaC" {
        return None;
    }
    let mut block = [0u8; 38];
    f.read_exact(&mut block).ok()?;
    if block[0] & 0x7f != 0 {
        return None;
    }
    let si = &block[4..];
    let rate = (si[10] as i32) << 12 | (si[11] as i32) << 4 | (si[12] >> 4) as i32;
    let bits = (((si[12] & 1) << 4) | (si[13] >> 4)) as i32 + 1;
    Some((rate, bits))
}

fn probe_wav(f: &mut std::fs::File) -> Option<(i32, i32)> {
    let mut head = [0u8; 16];
    f.read_exact(&mut head).ok()?;
    let riff_like = (&head[..4] == b"RIFF" || &head[..4] == b"RF64") && &head[8..12] == b"WAVE";
    let w64 = &head[..16]
        == &[
            0x72, 0x69, 0x66, 0x66, 0x2e, 0x91, 0xcf, 0x11, 0xa5, 0xd6, 0x28, 0xdb, 0x04, 0xc1, 0x00, 0x00u8,
        ];
    if riff_like {
        // RIFF/RF64: 8-byte chunk headers; ds64 may appear before fmt.
        f.seek(SeekFrom::Start(12)).ok()?;
        for _ in 0..64 {
            let mut ch = [0u8; 8];
            f.read_exact(&mut ch).ok()?;
            let size = le32(&ch[4..]);
            if &ch[..4] == b"fmt " {
                let mut fmt = [0u8; 16];
                if size < 16 {
                    return None;
                }
                f.read_exact(&mut fmt).ok()?;
                return Some((le32(&fmt[4..]) as i32, u16::from_le_bytes([fmt[14], fmt[15]]) as i32));
            }
            f.seek(SeekFrom::Current(size as i64 + (size & 1) as i64)).ok()?;
        }
        return None;
    }
    if w64 {
        // Wave64: 16-byte GUID + 8-byte size (includes header), 8-byte padded.
        f.seek(SeekFrom::Start(48)).ok()?;
        for _ in 0..64 {
            let mut ch = [0u8; 24];
            if f.read_exact(&mut ch).is_err() {
                return None;
            }
            let size = u64::from_le_bytes(ch[16..24].try_into().ok()?);
            if size < 24 {
                return None;
            }
            let payload = size - 24;
            if &ch[..4] == b"fmt " {
                let mut fmt = [0u8; 16];
                if payload < 16 {
                    return None;
                }
                f.read_exact(&mut fmt).ok()?;
                return Some((le32(&fmt[4..]) as i32, u16::from_le_bytes([fmt[14], fmt[15]]) as i32));
            }
            let next = (f.stream_position().ok()? - 24) + size;
            let next = (next + 7) & !7;
            f.seek(SeekFrom::Start(next)).ok()?;
        }
    }
    None
}

fn probe_dsf(f: &mut std::fs::File) -> Option<(i32, i32)> {
    let mut head = [0u8; 80];
    f.read_exact(&mut head).ok()?;
    (&head[..4] == b"DSD " && &head[28..32] == b"fmt ").then(|| (le32(&head[56..]) as i32, 1))
}

/// (rate, bits, alac) read cheaply from the header; zeros when not.
pub fn probe_stream_format(path: &str, name: &str) -> (i32, i32, bool) {
    if has_extension(name, ".ape") {
        #[cfg(unix)]
        return crate::decode::apedec::probe(path).map_or((0, 0, false), |(r, b)| (r as i32, b as i32, false));
        #[cfg(not(unix))]
        return (0, 0, false);
    }
    if has_extension(name, ".m4a") || has_extension(name, ".alac") || has_extension(name, ".mp4") {
        let Some(m) = crate::decode::mp4::Mp4::open(path) else { return (0, 0, false) };
        let rate = m.sample_rate() as i32;
        if m.codec() == crate::decode::mp4::Codec::Alac {
            // ALACSpecificConfig: frameLength(4), compatibleVersion(1), depth.
            let bits = m.audio_config().get(5).map_or(0, |&b| b as i32);
            return (rate, bits, true);
        }
        return (rate, 0, false);
    }
    let Ok(mut f) = std::fs::File::open(path) else { return (0, 0, false) };
    let r = if has_extension(name, ".flac") {
        probe_flac(&mut f)
    } else if has_extension(name, ".wav") || has_extension(name, ".rf64") || has_extension(name, ".w64") {
        probe_wav(&mut f)
    } else if has_extension(name, ".dsf") {
        probe_dsf(&mut f)
    } else {
        None
    };
    r.map_or((0, 0, false), |(a, b)| (a, b, false))
}

/// The row's format code, the stock numbering where it has one.
pub fn format_of(name: &str) -> i32 {
    use super::*;
    let e = |x| has_extension(name, x);
    if e(".flac") {
        FORMAT_FLAC
    } else if e(".mp3") {
        FORMAT_MP3
    } else if e(".ogg") {
        FORMAT_OGG
    } else if e(".dsf") || e(".dff") {
        FORMAT_DSD
    } else if e(".m4a") || e(".alac") {
        FORMAT_AAC
    } else if e(".opus") {
        FORMAT_OPUS
    } else if e(".wv") {
        FORMAT_WAVPACK
    } else if e(".ape") {
        FORMAT_APE
    } else {
        FORMAT_WAV
    }
}

// ---------------------------------------------------------------------------
// lists kept as text files beside device_config.ini
// ---------------------------------------------------------------------------

fn lines_path(file: &str) -> String {
    let dir = config::main().path().and_then(|p| p.parent()).map(|p| p.to_path_buf());
    match dir {
        Some(d) if !d.as_os_str().is_empty() => d.join(file).to_string_lossy().into_owned(),
        _ => file.to_string(),
    }
}

/// The non-empty lines; None when the file does not exist.
fn lines_read(file: &str) -> Option<Vec<String>> {
    let t = std::fs::read_to_string(lines_path(file)).ok()?;
    Some(t.lines().map(|l| l.trim_end_matches('\r').to_string()).filter(|l| !l.is_empty()).collect())
}

/// Through a temporary file and a rename: either list stays whole.
fn lines_write(file: &str, names: &[String]) -> bool {
    use std::io::Write;
    let path = lines_path(file);
    let tmp = format!("{path}.tmp");
    let r = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        for n in names.iter().filter(|n| !n.is_empty()) {
            writeln!(f, "{n}")?;
        }
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &path)
    })();
    if let Err(e) = r {
        crate::log_err!("library: cannot write {path}: {e}");
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    true
}

/// The folders at the root of the card the scan reads; empty for all.
/// Without the file, the older '/'-separated [library] scan_folders key.
pub fn scan_folders() -> Vec<String> {
    if let Some(v) = lines_read(SCAN_FOLDERS_FILE) {
        return v;
    }
    let c = config::main();
    c.get_or("library", "scan_folders", "").split('/').filter(|s| !s.is_empty()).map(str::to_string).collect()
}

/// An empty list is the whole card, as no file is, and the key is cleared.
pub fn set_scan_folders(names: &[String]) {
    if !lines_write(SCAN_FOLDERS_FILE, names) {
        return;
    }
    let mut c = config::main();
    if !c.get_or("library", "scan_folders", "").is_empty() {
        c.set("library", "scan_folders", "");
        c.save();
    }
}

const SCAN_FOLDERS_FILE: &str = "scan_folders.txt";

// ---------------------------------------------------------------------------
// how the index is organised
// ---------------------------------------------------------------------------

fn cfg_bool(k: &str, d: bool) -> bool {
    config::main().get_bool("library", k, d)
}

fn cfg_set_bool(k: &str, v: bool) {
    let mut c = config::main();
    c.set_bool("library", k, v);
    c.save();
}

fn cfg_set_int(k: &str, v: i64) {
    let mut c = config::main();
    c.set("library", k, &v.to_string());
    c.save();
}

pub fn split_artists() -> bool {
    cfg_bool("split_artists", false)
}
pub fn set_split_artists(on: bool) {
    cfg_set_bool("split_artists", on)
}
pub fn artist_separators() -> u32 {
    config::main().get_int("library", "artist_separators", ARTIST_SEPARATORS_DEFAULT as i64) as u32
}
pub fn set_artist_separators(s: u32) {
    cfg_set_int("artist_separators", s as i64)
}
pub fn split_genres() -> bool {
    cfg_bool("split_genres", false)
}
pub fn set_split_genres(on: bool) {
    cfg_set_bool("split_genres", on)
}
pub fn genre_separators() -> u32 {
    config::main().get_int("library", "genre_separators", GENRE_SEPARATORS_DEFAULT as i64) as u32
}
pub fn set_genre_separators(s: u32) {
    cfg_set_int("genre_separators", s as i64)
}
pub fn split_album_artists() -> bool {
    cfg_bool("split_album_artists", false)
}
pub fn set_split_album_artists(on: bool) {
    cfg_set_bool("split_album_artists", on)
}
pub fn join_albums() -> bool {
    cfg_bool("join_albums", false)
}
pub fn set_join_albums(on: bool) {
    cfg_set_bool("join_albums", on)
}
pub fn detect_retagged() -> bool {
    cfg_bool("detect_retagged", true)
}
pub fn set_detect_retagged(on: bool) {
    cfg_set_bool("detect_retagged", on)
}

/// Never split ("AC/DC" until the list is first saved).
pub fn artist_exceptions() -> Vec<String> {
    lines_read(ARTIST_EXCEPTIONS_FILE).unwrap_or_else(|| vec![ARTIST_EXCEPTIONS_DEFAULT.into()])
}

pub fn set_artist_exceptions(names: &[String]) {
    lines_write(ARTIST_EXCEPTIONS_FILE, names);
}

/// The copy of the settings a scan works from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rules {
    pub artist_separators: u32,
    pub album_artist_separators: u32,
    pub genre_separators: u32,
    pub exceptions: Vec<String>,
    pub join_albums: bool,
    pub retagged: bool,
}

impl Rules {
    /// On the thread that writes the settings, never on the scan thread.
    pub fn load() -> Rules {
        let a = if split_artists() { artist_separators() } else { 0 };
        Rules {
            artist_separators: a,
            album_artist_separators: if a != 0 && split_album_artists() { a } else { 0 },
            genre_separators: if split_genres() { genre_separators() } else { 0 },
            exceptions: if a != 0 { artist_exceptions() } else { Vec::new() },
            join_albums: join_albums(),
            retagged: detect_retagged(),
        }
    }

    /// The settings that decide the filing, as a short string.
    pub fn signature(&self) -> String {
        let mut h: u32 = 2166136261;
        if self.artist_separators != 0 {
            for e in &self.exceptions {
                for b in e.bytes() {
                    h = (h ^ b.to_ascii_lowercase() as u32).wrapping_mul(16777619);
                }
                h = (h ^ b'\n' as u32).wrapping_mul(16777619);
            }
        }
        let aa = if self.album_artist_separators != 0 { format!("/b{}", self.album_artist_separators) } else { String::new() };
        format!("a{}/g{}/j{}/x{:08x}{aa}", self.artist_separators, self.genre_separators, self.join_albums as i32, if self.artist_separators != 0 { h } else { 0 })
    }
}

/// The copy the scan thread uses, and the one waiting when settings changed.
pub(crate) static RULES: Mutex<Option<Rules>> = Mutex::new(None);
pub(crate) static PENDING_RULES: Mutex<Option<Rules>> = Mutex::new(None);

/// The settings the running (or last) scan files the index under.
pub fn rules() -> Rules {
    RULES.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

/// Lock held.
pub(crate) fn organize_state_put(l: &Lib, r: &Rules) {
    if let Some(mut s) = l.prepare("INSERT OR REPLACE INTO ORGANIZE_STATE(id, rules) VALUES(0, ?1)") {
        s.bind_text(1, &r.signature());
        s.step();
    };
}

/// Whether the index is filed under the settings as they are now.
pub(crate) fn organized_as_set() -> bool {
    let want = Rules::load().signature();
    let have = {
        let l = lib();
        l.prepare("SELECT rules FROM ORGANIZE_STATE WHERE id = 0").and_then(|mut s| (s.step() == Step::Row).then(|| s.text(0)).flatten())
    };
    want == have.unwrap_or_else(|| Rules::default().signature())
}

/// A word separator at byte `p`: after a space or an opening bracket, then a
/// space (or the full stop of an abbreviation). Its length, or 0.
fn split_word_at(t: &[u8], p: usize, separators: u32, in_brackets: bool) -> usize {
    const WORDS: [(u32, &[u8], bool, bool, bool); 8] = [
        (SPLIT_FEAT, b"featuring", true, false, false),
        (SPLIT_FEAT, b"feat", true, false, false),
        (SPLIT_FEAT, b"ft", true, false, false),
        (SPLIT_VS, b"versus", true, false, false),
        (SPLIT_VS, b"vs", true, false, false),
        (SPLIT_X, b"x", false, true, true),
        (SPLIT_WITH, b"with", false, false, true),
        (SPLIT_AND, b"and", false, false, true),
    ];
    if p == 0 || !matches!(t[p - 1], b' ' | b'(' | b'[') {
        return 0;
    }
    for (bit, word, stop, exact, outside) in WORDS {
        if separators & bit == 0 || (outside && in_brackets) {
            continue;
        }
        let n = word.len();
        let Some(here) = t.get(p..p + n) else { continue };
        let same = if exact { here == word } else { here.eq_ignore_ascii_case(word) };
        if !same {
            continue;
        }
        match t.get(p + n) {
            Some(b'.') if stop => return n + 1,
            Some(b' ') => return n,
            _ => {}
        }
    }
    0
}

/// A symbol separator, ASCII or full-width; its length, or 0.
fn split_symbol_at(t: &[u8], p: usize, separators: u32) -> usize {
    const SYMBOLS: [(u32, &[u8]); 12] = [
        (SPLIT_SEMICOLON, b";"),
        (SPLIT_SEMICOLON, "\u{FF1B}".as_bytes()),
        (SPLIT_SLASH, b"/"),
        (SPLIT_SLASH, "\u{FF0F}".as_bytes()),
        (SPLIT_AMPERSAND, b"&"),
        (SPLIT_AMPERSAND, "\u{FF06}".as_bytes()),
        (SPLIT_COMMA, b","),
        (SPLIT_COMMA, "\u{FF0C}".as_bytes()),
        (SPLIT_COMMA, "\u{3001}".as_bytes()),
        (SPLIT_PLUS, b"+"),
        (SPLIT_PLUS, "\u{FF0B}".as_bytes()),
        (SPLIT_X, "\u{00D7}".as_bytes()),
    ];
    SYMBOLS.iter().find(|(bit, s)| separators & bit != 0 && t[p..].starts_with(s)).map_or(0, |(_, s)| s.len())
}

/// Spaces off the ends; a bracket left open at the end; the closing bracket
/// of a name that began inside them.
fn split_trim(mut s: &[u8], mut in_brackets: bool) -> Vec<u8> {
    loop {
        while let [b' ' | b'\t', rest @ ..] = s {
            s = rest;
        }
        while let [rest @ .., b' ' | b'\t'] = s {
            s = rest;
        }
        if let [rest @ .., b'(' | b'[' | b'-'] = s {
            s = rest;
            continue;
        }
        if in_brackets {
            if let [rest @ .., b')' | b']'] = s {
                s = rest;
                in_brackets = false;
                continue;
            }
        }
        return s.to_vec();
    }
}

/// A multi-name tag split at the chosen separators, exceptions kept whole;
/// inside brackets a symbol splits only after a word separator there. The
/// names, trimmed, without repeats; empty when it is one name.
pub fn split_names(text: &str, separators: u32, exceptions: &[String]) -> Vec<String> {
    let t = text.as_bytes();
    if t.is_empty() || separators == 0 {
        return Vec::new();
    }
    let mut parts: Vec<(Vec<u8>, bool)> = vec![(Vec::new(), false)];
    let mut depth = 0;
    let mut word_in_brackets = false;
    let mut p = 0;
    while p < t.len() {
        let keep = exceptions.iter().map(|e| e.as_bytes()).find(|e| !e.is_empty() && t.len() - p >= e.len() && t[p..p + e.len()].eq_ignore_ascii_case(e)).map_or(0, <[u8]>::len);
        let mut cut = 0;
        if keep == 0 {
            let sym = split_symbol_at(t, p, separators);
            if sym > 0 {
                cut = if depth == 0 || word_in_brackets { sym } else { 0 };
            } else {
                cut = split_word_at(t, p, separators, depth > 0);
                word_in_brackets |= cut > 0 && depth > 0;
            }
        }
        if cut > 0 {
            p += cut;
            if parts.len() < SPLIT_MAX {
                parts.push((Vec::new(), depth > 0));
            }
            continue;
        }
        let n = if keep > 0 { keep } else { 1 };
        if keep == 0 {
            match t[p] {
                b'(' | b'[' => depth += 1,
                b')' | b']' if depth > 0 => {
                    depth -= 1;
                    word_in_brackets = word_in_brackets && depth > 0;
                }
                _ => {}
            }
        }
        let cur = parts.last_mut().unwrap();
        if cur.0.len() + n < SPLIT_NAME_MAX {
            cur.0.extend_from_slice(&t[p..p + n]);
        }
        p += n;
    }
    let mut out: Vec<String> = Vec::new();
    for (text, inb) in parts {
        let s = String::from_utf8_lossy(&split_trim(&text, inb)).into_owned();
        if !s.is_empty() && !out.iter().any(|o| o.eq_ignore_ascii_case(&s)) {
            out.push(s);
        }
    }
    if out.len() > 1 {
        out
    } else {
        Vec::new()
    }
}

// ---------------------------------------------------------------------------
// writing rows
// ---------------------------------------------------------------------------

const ARTIST_LOOKUP: &str = "INSERT OR IGNORE INTO ARTIST_TABLE(id,artist,character,cn,sortkey) VALUES(0,?,?,?,?)";
const GENRE_LOOKUP: &str = "INSERT OR IGNORE INTO GENRE_TABLE(id,genre,character,cn,sortkey) VALUES(0,?,?,?,?)";
const ALBUM_ARTIST_LOOKUP: &str = "INSERT OR IGNORE INTO ALBUM_ARTIST_TABLE(id,album_artist,character,cn,ctime,mtime,mqa,pinyin_charater,sortkey) VALUES(0,?,?,?,0,0,0,'',?)";

/// The statements a batch of the scan runs over and over.
pub(crate) struct Stmts<'a> {
    track: Stmt<'a>,
    album: Stmt<'a>,
    artist: Stmt<'a>,
    genre: Stmt<'a>,
    album_artist: Stmt<'a>,
    album_group: Stmt<'a>,
    artist_link: Stmt<'a>,
    album_artist_link: Stmt<'a>,
    genre_link: Stmt<'a>,
}

impl<'a> Stmts<'a> {
    pub fn prepare(l: &'a Lib) -> Option<Stmts<'a>> {
        let p = |sql: &str| {
            let s = l.prepare(sql);
            if s.is_none() {
                crate::log_err!("library: prepare failed: {}", l.db.as_ref().map(|d| d.errmsg()).unwrap_or_default());
            }
            s
        };
        Some(Stmts {
            album: p("INSERT OR IGNORE INTO ALBUM_TABLE(id,album,character,cn,sortkey) VALUES(0,?,?,?,?)")?,
            artist: p(ARTIST_LOOKUP)?,
            genre: p(GENRE_LOOKUP)?,
            album_artist: p(ALBUM_ARTIST_LOOKUP)?,
            album_group: p("INSERT OR IGNORE INTO ALBUM_GROUP_TABLE(album,album_key,sortkey) VALUES(?,?,?)")?,
            artist_link: p("INSERT INTO ARTIST_LINK(path,artist) VALUES(?,?)")?,
            album_artist_link: p("INSERT INTO ALBUM_ARTIST_LINK(path,album_artist) VALUES(?,?)")?,
            genre_link: p("INSERT INTO GENRE_LINK(path,genre) VALUES(?,?)")?,
            track: p("INSERT OR REPLACE INTO MEDIA_TABLE(id,path,name,album,artist,genre,year,dis_id,ck_id,has_child_file,begin_time,end_time,cue_id,character,size,sample_rate,bit_rate,bit,channel,format,quality,album_pic_path,lrc_path,track_gain,track_peak,album_artist,ctime,mtime,sortkey,disc,album_key) VALUES(?,?,?,?,?,?,?,?,0,0,0,0,0,?,?,?,0,?,0,?,'',NULL,NULL,0,0,?,?,?,?,?,?)")?,
        })
    }
}

/// A name into a lookup table, if not there yet.
fn run_lookup(s: &mut Stmt, value: &str) {
    if value.is_empty() {
        return;
    }
    let (character, group) = collate::index_character(value);
    s.reset();
    s.clear_bindings();
    s.bind_text(1, value).bind_text(2, &character).bind_int(3, group as i32).bind_text(4, &collate::sort_key(value));
    s.step();
    s.reset();
}

fn link_insert(s: &mut Stmt, path: &str, name: &str) {
    s.reset();
    s.bind_text(1, path).bind_text(2, name);
    s.step();
    s.reset();
}

/// The lookup row for a tag, or for each name it splits into with a link.
fn lookup_names(lookup: &mut Stmt, link: &mut Stmt, path: &str, value: &str, separators: u32, exceptions: &[String]) {
    let names = split_names(value, separators, exceptions);
    if names.is_empty() {
        return run_lookup(lookup, value);
    }
    for n in names {
        run_lookup(lookup, &n);
        link_insert(link, path, &n);
    }
}

/// File facts the row keeps.
pub(crate) struct FileStat {
    pub size: i64,
    pub ctime: i64,
    pub mtime: i64,
}

pub(crate) fn file_stat(path: &str) -> Option<FileStat> {
    let m = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(FileStat { size: m.size() as i64, ctime: m.ctime(), mtime: m.mtime() })
    }
    #[cfg(not(unix))]
    {
        let t = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
        Some(FileStat { size: m.len() as i64, ctime: t, mtime: t })
    }
}

/// One track row with its lookups and links. `id` is the row's id column.
pub(crate) fn insert_track(l: &Lib, st: &mut Stmts, id: i32, path: &str, filename: &str, tags: &Metadata, fs: &FileStat, rules: &Rules) {
    // Untitled: filed under its own name, minus the extension.
    let title = if !tags.title.is_empty() {
        tags.title.clone()
    } else {
        filename.rfind('.').map_or(filename, |d| &filename[..d]).to_string()
    };
    let album_artist = if tags.album_artist.is_empty() { &tags.artist } else { &tags.album_artist };
    let (character, _) = collate::index_character(&title);
    let (rate, bits, alac) = probe_stream_format(path, filename);
    let akey = collate::album_key(Some(album_artist), path);
    let t = &mut st.track;
    t.reset();
    t.clear_bindings();
    t.bind_int(1, id)
        .bind_text(2, path)
        .bind_text(3, &title)
        .bind_text(4, &tags.album)
        .bind_text(5, &tags.artist)
        .bind_text(6, &tags.genre)
        .bind_int(7, tags.year)
        .bind_int(8, tags.track_number)
        .bind_text(9, &character)
        .bind_i64(10, fs.size)
        .bind_int(11, rate)
        .bind_int(12, bits)
        .bind_int(13, if alac { super::FORMAT_ALAC } else { format_of(filename) })
        .bind_text(14, album_artist)
        .bind_i64(15, fs.ctime)
        .bind_i64(16, fs.mtime)
        .bind_text(17, &collate::sort_key(&title))
        // No disc tag: disc one, not a shelf of its own.
        .bind_int(18, if tags.disc_number > 0 { tags.disc_number } else { 1 })
        .bind_text(19, &akey);
    if t.step() != Step::Done {
        let db = l.db.as_ref();
        super::note_damage(db.map_or(0, |d| d.errcode()));
        crate::log_err!("library: insert failed: {}", db.map(|d| d.errmsg()).unwrap_or_default());
    }
    t.reset();
    run_lookup(&mut st.album, &tags.album);
    lookup_names(&mut st.artist, &mut st.artist_link, path, &tags.artist, rules.artist_separators, &rules.exceptions);
    lookup_names(&mut st.genre, &mut st.genre_link, path, &tags.genre, rules.genre_separators, &[]);
    lookup_names(&mut st.album_artist, &mut st.album_artist_link, path, album_artist, rules.album_artist_separators, &rules.exceptions);
    if !tags.album.is_empty() {
        let g = &mut st.album_group;
        g.reset();
        g.clear_bindings();
        g.bind_text(1, &tags.album).bind_text(2, &akey).bind_text(3, &collate::sort_key(&tags.album));
        g.step();
        g.reset();
    }
}

// ---------------------------------------------------------------------------
// the scan thread
// ---------------------------------------------------------------------------

const SCAN_COMMIT_EVERY: i32 = 50;
const SCAN_MAX_DEPTH: i32 = 12;
/// Subfolders held per batch, and files a Detect changes walk collects.
const SCAN_MAX_SUBDIRS: usize = 4096;
const SCAN_LOG_EVERY: i32 = 200;
const PATH_MAX: usize = 512;
const CUE_CLAIMED_MAX: usize = 16;
/// Raised whenever what a sheet is taken to cut up changes. Version 1: a
/// sheet over files split one per track claims none of them.
const CUE_STATE_VERSION: i32 = 1;
const RETAG_SLICE: i64 = 64;
/// audiobookdb's folder at the root of the card.
pub const AUDIOBOOKS_FOLDER: &str = "Audiobooks";
/// The media sync's folder at the root of the card: always walked (its Music
/// part), whatever folders were chosen.
pub const SYNC_FOLDER: &str = "Sync";
/// Below the Sync folder: the books and episodes, indexed by their own pages.
pub const SYNC_NOT_MUSIC: [&str; 2] = ["Audiobooks", "Podcasts"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Full,
    Update,
    Reorganize,
}

pub type Listener = fn(UpdateEvent, i32, i32, i32);

static RUNNING: AtomicBool = AtomicBool::new(false);
static CANCEL: AtomicBool = AtomicBool::new(false);
static STOP_ASKED: AtomicBool = AtomicBool::new(false);
static DB_FAILED: AtomicBool = AtomicBool::new(false);
static LOG_FILES: AtomicBool = AtomicBool::new(false);
static CUE_CLAIMED_ROWS: AtomicBool = AtomicBool::new(false);
static FOUND: AtomicI32 = AtomicI32::new(0);
static ID_BASE: AtomicI32 = AtomicI32::new(0);
static FOLDER: Mutex<String> = Mutex::new(String::new());
static ROOT: Mutex<String> = Mutex::new(String::new());
static MODE: Mutex<Mode> = Mutex::new(Mode::Full);
static LISTENER: Mutex<Option<Listener>> = Mutex::new(None);

fn cancel() -> bool {
    CANCEL.load(SeqCst)
}

fn fail() {
    DB_FAILED.store(true, SeqCst);
    CANCEL.store(true, SeqCst);
}

fn mode() -> Mode {
    *MODE.lock().unwrap_or_else(|e| e.into_inner())
}

fn notify(ev: UpdateEvent, a: i32, b: i32, c: i32) {
    let f = *LISTENER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(f) = f {
        f(ev, a, b, c);
    }
}

pub fn set_update_listener(l: Option<Listener>) {
    *LISTENER.lock().unwrap_or_else(|e| e.into_inner()) = l;
}

pub fn running() -> bool {
    RUNNING.load(SeqCst)
}

pub fn found() -> i32 {
    FOUND.load(SeqCst)
}

pub fn current_folder() -> String {
    FOLDER.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub(crate) fn set_folder(path: &str) {
    *FOLDER.lock().unwrap_or_else(|e| e.into_inner()) = path.to_string();
}

fn mem_available_kb() -> i64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix("MemAvailable:").map(|v| v.trim().trim_end_matches("kB").trim().parse().unwrap_or(-1))))
        .unwrap_or(-1)
}

fn mtime_of(m: &std::fs::Metadata) -> i64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        m.mtime()
    }
    #[cfg(not(unix))]
    {
        m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64)
    }
}

/// strcasecmp over ASCII.
fn cmp_ci(a: &str, b: &str) -> std::cmp::Ordering {
    a.bytes().map(|c| c.to_ascii_lowercase()).cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

/// What one run works from.
struct Run {
    root: String,
    folders: Vec<String>,
    rules: Rules,
    /// The audio the sheets of the directory being walked claim.
    claimed: Vec<String>,
}

impl Run {
    fn chosen(&self, name: &str) -> bool {
        self.folders.iter().any(|f| f.eq_ignore_ascii_case(name))
    }

    /// The audiobooks and downloaded podcasts have indexes of their own.
    fn walked_at_root(&self, name: &str) -> bool {
        !name.eq_ignore_ascii_case(AUDIOBOOKS_FOLDER)
            && !name.eq_ignore_ascii_case(crate::streaming::podcastdl::FOLDER)
            && (self.folders.is_empty() || self.chosen(name) || name.eq_ignore_ascii_case(SYNC_FOLDER))
    }

    /// Whether the folder `name` in `parent` (`depth` below the root) is walked.
    fn walks(&self, depth: i32, parent: &str, name: &str) -> bool {
        match depth {
            0 => self.walked_at_root(name),
            1 => !(SYNC_NOT_MUSIC.iter().any(|n| n.eq_ignore_ascii_case(name)) && is_sync_folder(&self.root, parent)),
            _ => true,
        }
    }

    /// Whether a track's path lies in what the walk covered.
    fn in_walked_folders(&self, path: &str) -> bool {
        let Some(rest) = path.strip_prefix(self.root.as_str()).and_then(|r| r.strip_prefix('/')) else { return false };
        let under = |f: &str| rest.len() > f.len() && rest.as_bytes()[f.len()] == b'/' && rest[..f.len()].eq_ignore_ascii_case(f);
        self.folders.is_empty() || self.folders.iter().any(|f| under(f)) || under(SYNC_FOLDER)
    }
}

/// `<root>/Sync`, in any letter case (FAT).
fn is_sync_folder(root: &str, path: &str) -> bool {
    path.strip_prefix(root).and_then(|r| r.strip_prefix('/')).is_some_and(|r| r.eq_ignore_ascii_case(SYNC_FOLDER))
}

fn is_junk(name: &str) -> bool {
    name.starts_with('.') || crate::playback::playlist::is_junk_name(name)
}

/// A .m4a is the container a film comes in too: only what is inside decides.
fn is_video(path: &str, name: &str) -> bool {
    (has_extension(name, ".m4a") || has_extension(name, ".alac")) && crate::decode::mp4::file_has_video(path)
}

/// (is_dir, is_file) as lstat says, a link to a file counting as the file.
fn classify(e: &std::fs::DirEntry, child: &str) -> (bool, bool) {
    let Ok(ft) = e.file_type() else { return (false, false) };
    if ft.is_symlink() {
        return (false, std::fs::metadata(child).is_ok_and(|m| m.is_file()));
    }
    (ft.is_dir(), ft.is_file())
}

/// One file indexed under the lock, committing every so often.
fn scan_indexed(run: &Run, path: &str, name: &str, tags: &Metadata, fs: &FileStat) {
    let l = lib();
    if l.db.is_none() {
        return;
    }
    let id = ID_BASE.load(SeqCst) + FOUND.load(SeqCst) + 1;
    match Stmts::prepare(&l) {
        Some(mut st) => insert_track(&l, &mut st, id, path, name, tags, fs, &run.rules),
        None => {
            fail();
            return;
        }
    }
    let found = FOUND.fetch_add(1, SeqCst) + 1;
    if found % SCAN_COMMIT_EVERY == 0 {
        let mut ok = l.exec("COMMIT");
        l.exec_quiet("PRAGMA shrink_memory");
        ok = l.exec("BEGIN") && ok;
        // A card that stopped taking writes will not start again on the
        // next thousand files; the transaction must not be left open.
        if !ok {
            l.exec("ROLLBACK");
            crate::log_err!("library: database write failed, stopping the scan");
            fail();
        }
    }
    if found % SCAN_LOG_EVERY == 0 {
        crate::log_info!("library: {found} tracks, {path} ({} kB free)", mem_available_kb());
    }
}

/// The sheet took this file: it is not a track, and a row already
/// written for it goes.
fn cue_claim(run: &mut Run, audio: &str) {
    if run.claimed.len() >= CUE_CLAIMED_MAX {
        return;
    }
    run.claimed.push(audio.to_string());
    let mut l = lib();
    let gone = match l.prepare("DELETE FROM MEDIA_TABLE WHERE path = ?1") {
        Some(mut s) => {
            s.bind_text(1, audio);
            s.step();
            drop(s);
            l.changes()
        }
        None => return,
    };
    FOUND.fetch_sub(gone, SeqCst);
    if gone > 0 {
        CUE_CLAIMED_ROWS.store(true, SeqCst);
    }
    l.bump(super::Gen::Media);
}

fn cue_state_get(l: &Lib, path: &str, fs: &FileStat) -> Option<String> {
    let mut s = l.prepare("SELECT audio FROM CUE_STATE WHERE path = ?1 AND mtime = ?2 AND size = ?3 AND version = ?4")?;
    s.bind_text(1, path).bind_i64(2, fs.mtime).bind_i64(3, fs.size).bind_int(4, CUE_STATE_VERSION);
    (s.step() == Step::Row).then(|| s.text_or_empty(0))
}

fn cue_state_put(l: &Lib, path: &str, fs: &FileStat, audio: &str) {
    if let Some(mut s) = l.prepare("INSERT OR REPLACE INTO CUE_STATE(path, mtime, size, audio, version) VALUES(?1, ?2, ?3, ?4, ?5)") {
        s.bind_text(1, path).bind_i64(2, fs.mtime).bind_i64(3, fs.size).bind_text(4, audio).bind_int(5, CUE_STATE_VERSION);
        s.step();
    };
}

/// What a folder holds: entries and the sum of a hash of each name, so the
/// order readdir gives them in does not matter.
#[derive(Clone, Copy, Default, Debug)]
struct Sig {
    entries: i32,
    names: u64,
}

impl Sig {
    fn add(&mut self, name: &str, is_dir: bool) {
        let mut h: u64 = 14695981039346656037;
        for b in name.bytes() {
            h = (h ^ b.to_ascii_lowercase() as u64).wrapping_mul(1099511628211);
        }
        if is_dir {
            h = (h ^ b'/' as u64).wrapping_mul(1099511628211);
        }
        self.names = self.names.wrapping_add(h);
        self.entries += 1;
    }
}

fn folder_mark(l: &Lib, path: &str, mtime: i64, sig: &Sig) {
    if let Some(mut s) = l.prepare("INSERT OR REPLACE INTO FOLDER_TABLE(path, mtime, files, names) VALUES(?1, ?2, ?3, ?4)") {
        s.bind_text(1, path).bind_i64(2, mtime).bind_int(3, sig.entries).bind_i64(4, sig.names as i64);
        s.step();
    };
}

/// Whether FOLDER_TABLE has `path` holding the same names.
fn folder_unchanged(path: &str, sig: &Sig) -> bool {
    let l = lib();
    let Some(mut s) = l.prepare("SELECT files, names FROM FOLDER_TABLE WHERE path = ?1") else { return false };
    s.bind_text(1, path);
    s.step() == Step::Row && s.int(0) == sig.entries && s.i64(1) as u64 == sig.names
}

/// A whole disc in one file: each TRACK a row at a virtual path. False when
/// the sheet is unusable.
fn scan_cue_sheet(run: &mut Run, path: &str, fs: &FileStat) -> bool {
    let Some(cue) = crate::library::cue::parse(path) else { return false };
    if cue.split {
        return false;
    }
    for t in &cue.tracks {
        let vpath = crate::library::cue::virtual_path(path, t.number);
        let mut tags = Metadata { title: t.title.clone(), artist: if t.performer.is_empty() { cue.performer.clone() } else { t.performer.clone() }, album: cue.album.clone(), album_artist: cue.performer.clone(), genre: cue.genre.clone(), year: cue.year as i32, track_number: t.number as i32, ..Default::default() };
        tags.has_tags = !tags.title.is_empty() || !tags.artist.is_empty() || !tags.album.is_empty();
        // Better a track number than the sheet's name on every entry.
        if tags.title.is_empty() {
            tags.title = format!("{:02}", t.number);
        }
        let shown = tags.title.clone();
        scan_indexed(run, &vpath, &shown, &tags, fs);
    }
    if !cue.tracks.is_empty() {
        cue_claim(run, &cue.audio_path);
        if crate::library::cue::is_sheet(path) {
            cue_state_put(&lib(), path, fs, &cue.audio_path);
        }
    }
    crate::log_info!("library: {path} holds {} tracks", cue.tracks.len());
    !cue.tracks.is_empty()
}

fn scan_one_file(run: &mut Run, child: &str, name: &str, fs: &FileStat) {
    // Before the file is touched: the name of the file the player died on.
    crate::core::crumb::SCAN.set(Some(child));
    if LOG_FILES.load(SeqCst) {
        crate::log_info!("library: reading {child}");
    }
    if crate::library::cue::is_sheet(name) {
        scan_cue_sheet(run, child, fs);
        return;
    }
    if run.claimed.iter().any(|c| c == child) {
        return;
    }
    // A WAV's own markers, read as a sheet; a .cue beside it already won.
    if crate::library::cue::wav_has_markers(name) && scan_cue_sheet(run, child, fs) {
        return;
    }
    let tags = crate::library::metadata::read(child);
    scan_indexed(run, child, name, &tags, fs);
}

/// The next batch of subfolders past the first `skip`; true when more.
fn collect_subdirs(run: &Run, path: &str, depth: i32, skip: usize) -> (Vec<String>, bool) {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(path) else { return (out, false) };
    let mut seen = 0;
    for e in rd.flatten() {
        if cancel() {
            break;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        if is_junk(&name) {
            continue;
        }
        let child = format!("{path}/{name}");
        if child.len() >= PATH_MAX {
            continue;
        }
        if !classify(&e, &child).0 || !run.walks(depth, path, &name) {
            continue;
        }
        seen += 1;
        if seen <= skip {
            continue;
        }
        if out.len() >= SCAN_MAX_SUBDIRS {
            return (out, true);
        }
        out.push(name);
    }
    (out, false)
}

/// One directory open at a time: its files first, then its subfolders.
fn scan_directory(run: &mut Run, path: &str, depth: i32) {
    if cancel() {
        return;
    }
    if depth > SCAN_MAX_DEPTH {
        crate::log_info!("library: {path} is more than {SCAN_MAX_DEPTH} folders deep, skipped");
        return;
    }
    let Ok(dir_meta) = std::fs::metadata(path) else { return };
    let Ok(rd) = std::fs::read_dir(path) else { return };
    set_folder(path);
    run.claimed.clear();
    let mut sig = Sig::default();
    let mut subdirs = Vec::new();
    let mut more = false;
    // WAVs wait for a second pass: a .cue beside one overrules its markers,
    // and readdir usually returns the sheet after the audio.
    let mut wavs = Vec::new();
    for e in rd {
        if cancel() {
            break;
        }
        let Ok(e) = e else { continue };
        let name = e.file_name().to_string_lossy().into_owned();
        if is_junk(&name) {
            continue;
        }
        let child = format!("{path}/{name}");
        if child.len() >= PATH_MAX {
            if !e.file_type().is_ok_and(|t| t.is_file()) || is_playable(&name) {
                crate::log_info!("library: {child} is a path too long to keep, skipped");
            }
            continue;
        }
        let (is_dir, is_file) = classify(&e, &child);
        if is_dir {
            sig.add(&name, true);
            if !run.walks(depth, path, &name) {
                continue;
            }
            if !more {
                if subdirs.len() < SCAN_MAX_SUBDIRS {
                    subdirs.push(name);
                } else {
                    more = true;
                }
            }
            continue;
        }
        if !is_file || !is_playable(&name) {
            continue;
        }
        sig.add(&name, false);
        if depth == 0 && !run.folders.is_empty() {
            continue; // loose files at the root belong to no chosen folder
        }
        if is_video(&child, &name) {
            crate::log_info!("library: {child} is a video; it does not go into the music library");
            continue;
        }
        if crate::library::cue::wav_has_markers(&name) && wavs.len() < SCAN_MAX_SUBDIRS {
            wavs.push(name);
            continue;
        }
        if let Some(fs) = file_stat(&child) {
            scan_one_file(run, &child, &name, &fs);
        }
    }
    for name in wavs {
        if cancel() {
            break;
        }
        let child = format!("{path}/{name}");
        if let Some(fs) = std::fs::metadata(&child).ok().filter(|m| m.is_file()).and_then(|_| file_stat(&child)) {
            scan_one_file(run, &child, &name, &fs);
        }
    }
    if !cancel() {
        folder_mark(&lib(), path, mtime_of(&dir_meta), &sig);
    }
    let mut walked = 0;
    loop {
        for name in &subdirs {
            if cancel() {
                break;
            }
            let child = format!("{path}/{name}");
            if child.len() < PATH_MAX {
                scan_directory(run, &child, depth + 1);
                set_folder(path);
            }
        }
        walked += subdirs.len();
        if !more || cancel() {
            break;
        }
        (subdirs, more) = collect_subdirs(run, path, depth, walked);
        if subdirs.is_empty() {
            break;
        }
    }
}

/// Link rows whose track is gone.
fn prune_links(l: &Lib) {
    l.exec("DELETE FROM ARTIST_LINK WHERE NOT EXISTS (SELECT 1 FROM MEDIA_TABLE m WHERE m.path = ARTIST_LINK.path)");
    l.exec("DELETE FROM ALBUM_ARTIST_LINK WHERE NOT EXISTS (SELECT 1 FROM MEDIA_TABLE m WHERE m.path = ALBUM_ARTIST_LINK.path)");
    l.exec("DELETE FROM GENRE_LINK WHERE NOT EXISTS (SELECT 1 FROM MEDIA_TABLE m WHERE m.path = GENRE_LINK.path)");
}

/// The names nothing is filed under any more.
fn prune_names(l: &Lib) {
    l.exec("DELETE FROM ARTIST_TABLE WHERE NOT EXISTS (SELECT 1 FROM MEDIA_TABLE m WHERE m.artist = ARTIST_TABLE.artist) AND NOT EXISTS (SELECT 1 FROM ARTIST_LINK l WHERE l.artist = ARTIST_TABLE.artist)");
    l.exec("DELETE FROM ALBUM_ARTIST_TABLE WHERE NOT EXISTS (SELECT 1 FROM MEDIA_TABLE m WHERE m.album_artist = ALBUM_ARTIST_TABLE.album_artist) AND NOT EXISTS (SELECT 1 FROM ALBUM_ARTIST_LINK l WHERE l.album_artist = ALBUM_ARTIST_TABLE.album_artist)");
    l.exec("DELETE FROM GENRE_TABLE WHERE NOT EXISTS (SELECT 1 FROM MEDIA_TABLE m WHERE m.genre = GENRE_TABLE.genre) AND NOT EXISTS (SELECT 1 FROM GENRE_LINK l WHERE l.genre = GENRE_TABLE.genre)");
    l.exec("DELETE FROM ALBUM_TABLE WHERE NOT EXISTS (SELECT 1 FROM MEDIA_TABLE m WHERE m.album = ALBUM_TABLE.album)");
    l.exec("DELETE FROM ALBUM_GROUP_TABLE WHERE NOT EXISTS (SELECT 1 FROM MEDIA_TABLE m WHERE m.album = ALBUM_GROUP_TABLE.album AND m.album_key = ALBUM_GROUP_TABLE.album_key)");
}

fn count_table_refresh(l: &Lib, n: i64) {
    l.exec("DELETE FROM COUNT_TABLE");
    l.exec(&format!("INSERT INTO COUNT_TABLE(cn) VALUES({n})"));
}

// ---------------------------------------------------------------------------
// Join albums: the keys of one album name that meet in a folder are one
// record, re-keyed to whichever key holds the most tracks (the smaller key
// on a tie). Off, every track keeps the key of its own tags.
// ---------------------------------------------------------------------------

fn join_find(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
        parent[i] = parent[parent[i]];
        i = parent[i];
    }
    i
}

/// The folder of `path` as album_key() hashes it.
fn join_folder_hash(path: &str) -> u32 {
    let dir = path.rfind('/').map_or(path, |s| &path[..s]);
    dir.bytes().fold(2166136261u32, |h, b| (h ^ b.to_ascii_lowercase() as u32).wrapping_mul(16777619))
}

/// Re-keys the tracks of one album name, lock held; how many changed.
fn album_join_one(l: &Lib, album: &str, join: bool) -> i32 {
    let mut keys: Vec<String> = Vec::new();
    let mut tracks: Vec<i32> = Vec::new();
    let mut rows: Vec<(i64, u32, usize, String)> = Vec::new();
    {
        let Some(mut s) = l.prepare("SELECT rowid, album_artist, path, album_key FROM MEDIA_TABLE WHERE album = ?1") else { return 0 };
        s.bind_text(1, album);
        while s.step() == Step::Row {
            let path = s.text_or_empty(2);
            let key = collate::album_key(s.text(1).as_deref(), &path);
            let node = match keys.iter().position(|k| *k == key) {
                Some(n) => n,
                None => {
                    keys.push(key);
                    tracks.push(0);
                    keys.len() - 1
                }
            };
            tracks[node] += 1;
            rows.push((s.i64(0), join_folder_hash(&path), node, s.text_or_empty(3)));
        }
    }
    if rows.is_empty() {
        return 0;
    }
    if join && keys.len() > 1 {
        let mut parent: Vec<usize> = (0..keys.len()).collect();
        rows.sort_by_key(|r| r.1);
        for i in 1..rows.len() {
            if rows[i].1 == rows[i - 1].1 {
                let a = join_find(&mut parent, rows[i].2);
                let b = join_find(&mut parent, rows[i - 1].2);
                if a != b {
                    parent[b] = a;
                }
            }
        }
        let mut best: Vec<Option<usize>> = vec![None; keys.len()];
        for i in 0..keys.len() {
            let root = join_find(&mut parent, i);
            let better = match best[root] {
                None => true,
                Some(b) => tracks[i] > tracks[b] || (tracks[i] == tracks[b] && keys[i] < keys[b]),
            };
            if better {
                best[root] = Some(i);
            }
        }
        for r in &mut rows {
            r.2 = best[join_find(&mut parent, r.2)].unwrap_or(r.2);
        }
    }
    let mut changed = 0;
    if let Some(mut w) = l.prepare("UPDATE MEDIA_TABLE SET album_key = ?1 WHERE rowid = ?2") {
        for r in &rows {
            let key = &keys[r.2];
            if *key == r.3 {
                continue;
            }
            w.bind_text(1, key).bind_i64(2, r.0);
            w.step();
            w.reset();
            changed += 1;
        }
    }
    if changed > 0 {
        if let Some(mut s) = l.prepare("DELETE FROM ALBUM_GROUP_TABLE WHERE album = ?1") {
            s.bind_text(1, album);
            s.step();
        }
        if let Some(mut s) = l.prepare("INSERT OR IGNORE INTO ALBUM_GROUP_TABLE(album, album_key, sortkey) SELECT album, album_key, sortkey(album) FROM MEDIA_TABLE WHERE album = ?1 GROUP BY album_key") {
            s.bind_text(1, album);
            s.step();
        }
    }
    changed
}

/// The first column of `sql`'s rows, non-empty ones.
fn album_names(sql: &str) -> Vec<String> {
    let l = lib();
    let mut out = Vec::new();
    if let Some(mut s) = l.prepare(sql) {
        while s.step() == Step::Row {
            if let Some(t) = s.text(0).filter(|t| !t.is_empty()) {
                out.push(t);
            }
        }
    };
    out
}

/// A few albums at a time under the lock; how many tracks took a new key.
fn album_join(albums: &[String], join: bool) -> i32 {
    let mut changed = 0;
    for chunk in albums.chunks(20) {
        if cancel() {
            break;
        }
        let l = lib();
        if l.db.is_some() && l.exec("BEGIN") {
            for a in chunk {
                changed += album_join_one(&l, a, join).max(0);
            }
            if !l.exec("COMMIT") {
                l.exec("ROLLBACK");
            }
        }
    }
    changed
}

// ---------------------------------------------------------------------------
// a scan
// ---------------------------------------------------------------------------

fn full_scan_run(run: &mut Run) {
    if run.folders.is_empty() {
        crate::log_info!("library: scanning {}", run.root);
    } else {
        crate::log_info!("library: scanning {}, {} chosen folder(s)", run.root, run.folders.len());
    }
    {
        let mut l = lib();
        for t in ["MEDIA_TABLE", "ALBUM_TABLE", "ALBUM_GROUP_TABLE", "ARTIST_TABLE", "ALBUM_ARTIST_TABLE", "GENRE_TABLE", "ARTIST_LINK", "ALBUM_ARTIST_LINK", "GENRE_LINK", "FOLDER_TABLE", "CUE_STATE"] {
            l.exec(&format!("DELETE FROM {t}"));
        }
        // The row ids restart at one: anything holding them is stale.
        l.bump(super::Gen::Media);
        if Stmts::prepare(&l).is_none() || !l.exec("BEGIN") {
            crate::log_err!("library: cannot start the scan, the database is not writable");
            fail();
        }
    }
    if !cancel() {
        let root = run.root.clone();
        scan_directory(run, &root, 0);
    }
    let failed = DB_FAILED.load(SeqCst);
    {
        let l = lib();
        l.exec(if failed { "ROLLBACK" } else { "COMMIT" });
        if CUE_CLAIMED_ROWS.load(SeqCst) && !failed {
            prune_links(&l);
            prune_names(&l);
        }
        CUE_CLAIMED_ROWS.store(false, SeqCst);
        count_table_refresh(&l, FOUND.load(SeqCst) as i64);
        l.exec_quiet("PRAGMA shrink_memory");
    }
    if run.rules.join_albums && !failed {
        let albums = album_names("SELECT DISTINCT album FROM MEDIA_TABLE WHERE album <> ''");
        let joined = album_join(&albums, true);
        crate::log_info!("library: {joined} tracks joined into the album of their folder");
    }
    {
        let mut l = lib();
        l.links_check();
        if !cancel() && !failed {
            organize_state_put(&l, &run.rules);
        }
        l.bump(super::Gen::Media);
    }
    // Every row a scan writes carries its sort key.
    if !failed {
        super::build_sort_indexes();
        super::SORTKEYS_READY.store(true, SeqCst);
    }
    crate::log_info!("library: scan finished, {} tracks{}", FOUND.load(SeqCst), if failed { " (database error)" } else if cancel() { " (stopped early)" } else { "" });
}

// ---------------------------------------------------------------------------
// Detect changes: the walked folders compared with what FOLDER_TABLE says
// they held; only a folder that no longer matches is looked into.
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Walk {
    /// Files the index has no rows for.
    found: Vec<String>,
    /// Indexed files changed since: rows replaced when read.
    reread: Vec<String>,
    /// Rows whose file is not in its folder any more.
    gone: Vec<i64>,
    /// Folders no longer there, with every row under them.
    gone_folders: Vec<String>,
    /// The folders to write into FOLDER_TABLE afterwards.
    notes: Vec<(String, i64, Sig)>,
    full: bool,
    root_failed: bool,
    lists_failed: bool,
}

impl Walk {
    fn pending(&self) -> usize {
        self.found.len() + self.reread.len()
    }
}

/// Everything under a folder as a range of the path index.
fn bind_under(s: &mut Stmt, folder: &str) {
    s.reset();
    s.bind_text(1, &format!("{folder}/")).bind_text(2, &format!("{folder}0"));
}

/// The audio a sheet cuts up (CUE_STATE when it is the sheet remembered),
/// and whether it is unusable for being over files split one per track.
fn sheet_audio(sheet: &str) -> (String, bool) {
    let Some(fs) = file_stat(sheet) else { return (String::new(), false) };
    let known = cue_state_get(&lib(), sheet, &fs);
    if let Some(a) = known.filter(|a| std::path::Path::new(a).exists()) {
        return (a, false);
    }
    let Some(cue) = crate::library::cue::parse(sheet) else { return (String::new(), false) };
    if !cue.tracks.is_empty() && !cue.split {
        cue_state_put(&lib(), sheet, &fs, &cue.audio_path);
        return (cue.audio_path, false);
    }
    (String::new(), cue.split)
}

/// One folder that no longer matches its FOLDER_TABLE row. True when it
/// was compared in full.
fn update_compare(path: &str, own_files: bool, files: &[String], dirs: &[String], dirs_listed: bool, w: &mut Walk) -> bool {
    let plen = path.len();
    let mut rows: Vec<(i64, String, bool)> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let mut last_dir = String::new();
    let mut dirs_complete = true;
    let mut sorted = dirs.to_vec();
    sorted.sort_by(|a, b| cmp_ci(a, b));
    let has = |n: &str| sorted.binary_search_by(|x| cmp_ci(x, n)).is_ok();

    {
        let l = lib();
        if let Some(mut s) = l.prepare("SELECT rowid, path FROM MEDIA_TABLE WHERE path >= ?1 AND path < ?2") {
            bind_under(&mut s, path);
            while s.step() == Step::Row {
                let rp = s.text_or_empty(1);
                let Some(rest) = rp.get(plen + 1..).filter(|r| !r.is_empty()) else { continue };
                if let Some(sl) = rest.find('/') {
                    let d = &rest[..sl];
                    if sl >= PATH_MAX {
                        dirs_complete = false;
                    } else if !last_dir.eq_ignore_ascii_case(d) {
                        last_dir = d.to_string();
                        if dirs_complete && !has(d) {
                            missing.push(d.to_string());
                        }
                    }
                    continue;
                }
                if own_files {
                    let file = rest.find("?track=").map_or(rest, |t| &rest[..t]);
                    rows.push((s.i64(0), file.to_string(), false));
                }
            }
        };
    }
    rows.sort_by(|a, b| cmp_ci(&a.1, &b.1));

    // What the sheets here claim; the sheets over files split per track.
    let mut claimed = Vec::new();
    let mut split_sheets = Vec::new();
    for name in files {
        if cancel() {
            break;
        }
        if !crate::library::cue::is_sheet(name) {
            continue;
        }
        let (audio, split) = sheet_audio(&format!("{path}/{name}"));
        if !audio.is_empty() {
            claimed.push(audio);
        }
        if split {
            split_sheets.push(name.clone());
        }
    }

    for name in files {
        if cancel() {
            break;
        }
        let first = rows.partition_point(|r| cmp_ci(&r.1, name) == std::cmp::Ordering::Less);
        if rows.get(first).is_some_and(|r| r.1.eq_ignore_ascii_case(name)) {
            if !split_sheets.iter().any(|s| s.eq_ignore_ascii_case(name)) {
                for r in rows[first..].iter_mut().take_while(|r| r.1.eq_ignore_ascii_case(name)) {
                    r.2 = true;
                }
            }
            continue;
        }
        let child = format!("{path}/{name}");
        if child.len() >= 600 {
            continue;
        }
        if crate::library::cue::is_sheet(name) {
            if sheet_audio(&child).0.is_empty() {
                continue;
            }
        } else if claimed.iter().any(|c| c.eq_ignore_ascii_case(&child)) || is_video(&child, name) {
            continue;
        }
        if w.pending() >= SCAN_MAX_SUBDIRS || w.found.len() >= SCAN_MAX_SUBDIRS {
            w.full = true;
        } else {
            w.found.push(child);
        }
    }

    // A full list leaves names unread, and an unread name is not missing.
    let judged = !w.full && !cancel();
    if judged {
        w.gone.extend(rows.iter().filter(|r| !r.2).map(|r| r.0));
    }
    if judged && dirs_complete {
        let l = lib();
        if let Some(mut s) = l.prepare("SELECT path FROM FOLDER_TABLE WHERE path >= ?1 AND path < ?2") {
            bind_under(&mut s, path);
            while s.step() == Step::Row {
                let f = s.text_or_empty(0);
                if let Some(rest) = f.get(plen + 1..).filter(|r| !r.is_empty() && !r.contains('/')) {
                    if !has(rest) {
                        missing.push(rest.to_string());
                    }
                }
            }
        };
    }
    if judged && dirs_complete {
        // Only a name the card says is not there is gone.
        missing.sort_by(|a, b| cmp_ci(a, b));
        missing.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        for m in missing {
            let gone = format!("{path}/{m}");
            if !dirs_listed {
                match std::fs::symlink_metadata(&gone) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    _ => continue,
                }
            }
            w.gone_folders.push(gone);
        }
    }
    dirs_complete
}

/// Walks `path` with a scan's rules, comparing the folders that changed.
fn update_folder(run: &Run, path: &str, depth: i32, w: &mut Walk) {
    if cancel() || depth > SCAN_MAX_DEPTH {
        return;
    }
    if w.pending() >= SCAN_MAX_SUBDIRS {
        w.full = true;
        return;
    }
    let meta = std::fs::metadata(path);
    let rd = meta.as_ref().ok().and_then(|_| std::fs::read_dir(path).ok());
    let (Ok(dir_meta), Some(rd)) = (meta, rd) else {
        if depth == 0 {
            w.root_failed = true;
        }
        return;
    };
    set_folder(path);
    let mut subdirs = Vec::new();
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut sig = Sig::default();
    let mut overflow = false;
    let mut dirs_listed = true;
    let mut more = false;
    let mut read_failed = false;
    for e in rd {
        if cancel() {
            break;
        }
        let Ok(e) = e else {
            read_failed = true;
            break;
        };
        let name = e.file_name().to_string_lossy().into_owned();
        if is_junk(&name) {
            continue;
        }
        let child = format!("{path}/{name}");
        if child.len() >= PATH_MAX {
            continue;
        }
        let (is_dir, is_file) = classify(&e, &child);
        if is_dir {
            sig.add(&name, true);
            if dirs_listed {
                if dirs.len() < SCAN_MAX_SUBDIRS {
                    dirs.push(name.clone());
                } else {
                    dirs_listed = false;
                }
            }
            if !run.walks(depth, path, &name) {
                continue;
            }
            if !more {
                if subdirs.len() < SCAN_MAX_SUBDIRS {
                    subdirs.push(name);
                } else {
                    more = true;
                }
            }
            continue;
        }
        if !is_file || !is_playable(&name) {
            continue;
        }
        sig.add(&name, false);
        if depth == 0 && !run.folders.is_empty() {
            continue;
        }
        if files.len() < SCAN_MAX_SUBDIRS {
            files.push(name);
        } else {
            overflow = true;
        }
    }
    if overflow {
        crate::log_info!("library: {path} holds more than {SCAN_MAX_SUBDIRS} tracks; Detect changes leaves it to a scan");
    }
    // A read that failed partway is not the folder.
    if !read_failed && !overflow && !cancel() && !folder_unchanged(path, &sig) {
        let complete = update_compare(path, !(depth == 0 && !run.folders.is_empty()), &files, &dirs, dirs_listed, w);
        if complete && !w.full {
            w.notes.push((path.to_string(), mtime_of(&dir_meta), sig));
        }
    }
    drop(files);
    drop(dirs);
    let mut walked = 0;
    loop {
        for name in &subdirs {
            if cancel() || w.full {
                break;
            }
            let child = format!("{path}/{name}");
            if child.len() < PATH_MAX {
                update_folder(run, &child, depth + 1, w);
                set_folder(path);
            }
        }
        walked += subdirs.len();
        if !more || cancel() || w.full {
            break;
        }
        (subdirs, more) = collect_subdirs(run, path, depth, walked);
        if subdirs.is_empty() {
            break;
        }
    }
}

/// Keeps `present` of the playlists in step with the library: an entry
/// inside the walked folders the library does not have is hidden.
fn playlists_follow_library(run: &Run) {
    let mut hidden = 0;
    for name in super::playlists::names() {
        if cancel() {
            break;
        }
        let Some(q) = super::playlist_table(&name) else { continue };
        let mut l = lib();
        let mut ids = Vec::new();
        if let Some(mut s) = l.prepare(&format!("SELECT p.rowid, p.path FROM {q} p WHERE p.present<>0 AND NOT EXISTS(SELECT 1 FROM MEDIA_TABLE m WHERE m.path = p.path)")) {
            while s.step() == Step::Row {
                if run.in_walked_folders(&s.text_or_empty(1)) {
                    ids.push(s.i64(0));
                }
            }
        }
        if ids.is_empty() || !l.exec("BEGIN") {
            continue;
        }
        let mut ok = false;
        if let Some(mut s) = l.prepare(&format!("UPDATE {q} SET present=0 WHERE rowid=?")) {
            ok = true;
            for id in &ids {
                s.bind_i64(1, *id);
                ok = s.step() == Step::Done;
                s.reset();
                if !ok {
                    break;
                }
            }
        }
        l.exec(if ok { "COMMIT" } else { "ROLLBACK" });
        if ok {
            hidden += ids.len();
            l.bump(super::Gen::Playlists);
        }
    }
    if hidden > 0 {
        crate::log_info!("library: {hidden} playlist entr{} no longer on the card", if hidden == 1 { "y is" } else { "ies are" });
    }
}

fn under_folders(folders: &[String], path: &str) -> bool {
    folders.iter().any(|f| path.len() > f.len() && path.as_bytes()[f.len()] == b'/' && path.as_bytes()[..f.len()].eq_ignore_ascii_case(f.as_bytes()))
}

/// The file a row stands for: a sheet's track is the sheet.
fn row_file(path: &str) -> &str {
    path.find("?track=").map_or(path, |t| &path[..t])
}

/// Every indexed file under the walked folders whose modification time is
/// not the one its rows were written with.
fn update_retagged(run: &Run, w: &mut Walk) {
    w.gone.sort_unstable();
    let mut last_file = String::new();
    let mut after = 0i64;
    let mut changed_files = 0;
    while !cancel() && !w.full {
        let mut slice: Vec<(i64, String, i64)> = Vec::new();
        {
            let l = lib();
            if let Some(mut s) = l.prepare("SELECT rowid, path, mtime FROM MEDIA_TABLE WHERE rowid > ?1 ORDER BY rowid LIMIT ?2") {
                s.bind_i64(1, after).bind_i64(2, RETAG_SLICE);
                while s.step() == Step::Row {
                    slice.push((s.i64(0), s.text_or_empty(1), s.i64(2)));
                }
            };
        }
        let Some(last) = slice.last() else { break };
        after = last.0;
        for (rowid, path, mtime) in &slice {
            if cancel() || w.full {
                break;
            }
            if path.is_empty() || !run.in_walked_folders(path) || under_folders(&w.gone_folders, path) || w.gone.binary_search(rowid).is_ok() {
                continue;
            }
            let file = row_file(path);
            if file == last_file {
                continue;
            }
            last_file = file.to_string();
            let changed = std::fs::metadata(file).is_ok_and(|m| mtime_of(&m) != *mtime);
            if !changed || w.reread.iter().any(|r| r.eq_ignore_ascii_case(file)) {
                continue;
            }
            if w.pending() >= SCAN_MAX_SUBDIRS {
                w.full = true;
                break;
            }
            w.reread.push(file.to_string());
            changed_files += 1;
        }
    }
    if changed_files > 0 {
        crate::log_info!("library: {changed_files} indexed file(s) changed since they were read");
    }
}

/// How many rows `w` would take out; lock held.
fn walk_gone_rows(l: &Lib, w: &Walk) -> i64 {
    let mut rows = w.gone.len() as i64;
    if !w.gone_folders.is_empty() {
        if let Some(mut s) = l.prepare("SELECT COUNT(*) FROM MEDIA_TABLE WHERE path >= ?1 AND path < ?2") {
            for f in &w.gone_folders {
                bind_under(&mut s, f);
                if s.step() == Step::Row {
                    rows += s.i64(0);
                }
            }
        }
    }
    rows
}

/// Rows of deleted files and folders out of the index (the file browser's
/// delete). Only the rows whose file the card says is gone go.
pub fn forget_deleted(paths: &[String]) -> i32 {
    let mut l = lib();
    if l.db.is_none() {
        return 0;
    }
    let in_tx = l.exec("BEGIN");
    let mut removed = 0;
    let mut unfavoured = 0;
    {
        let sel = l.prepare("SELECT rowid, path FROM MEDIA_TABLE WHERE path = ?1 OR (path >= ?1 || '?track=' AND path < ?1 || '?track>') OR (path >= ?1 || '/' AND path < ?1 || '0')");
        let del = l.prepare("DELETE FROM MEDIA_TABLE WHERE rowid = ?1");
        let mut fav = l.prepare("DELETE FROM FAVOURITES WHERE path = ?1");
        let mut plays = l.prepare("DELETE FROM PLAY_COUNTS WHERE path = ?1");
        if let (Some(mut sel), Some(mut del)) = (sel, del) {
            for p in paths.iter().filter(|p| !p.is_empty()) {
                sel.reset();
                sel.bind_text(1, p);
                while sel.step() == Step::Row {
                    let path = sel.text_or_empty(1);
                    let file = row_file(&path);
                    if file.is_empty() || std::fs::metadata(file).is_ok() {
                        continue;
                    }
                    del.reset();
                    del.bind_i64(1, sel.i64(0));
                    del.step();
                    removed += l.changes();
                    if let Some(f) = fav.as_mut() {
                        f.reset();
                        f.bind_text(1, &path);
                        f.step();
                        unfavoured += l.changes();
                    }
                    if let Some(pl) = plays.as_mut() {
                        pl.reset();
                        pl.bind_text(1, &path);
                        pl.step();
                    }
                }
            }
        }
    }
    // A folder gone takes what the walk wrote down about it.
    for p in paths.iter().filter(|p| !p.is_empty() && std::fs::metadata(p.as_str()).is_err()) {
        for sql in ["DELETE FROM FOLDER_TABLE WHERE path = ?3 OR (path >= ?1 AND path < ?2)", "DELETE FROM CUE_STATE WHERE path = ?3 OR (path >= ?1 AND path < ?2)"] {
            if let Some(mut s) = l.prepare(sql) {
                bind_under(&mut s, p);
                s.bind_text(3, p);
                s.step();
            }
        }
    }
    if removed > 0 {
        prune_links(&l);
        prune_names(&l);
        let n = l.count_rows("SELECT COUNT(*) FROM MEDIA_TABLE");
        count_table_refresh(&l, n);
    }
    if in_tx && !l.exec("COMMIT") {
        l.exec("ROLLBACK");
        removed = 0;
        unfavoured = 0;
    }
    if removed > 0 {
        l.bump(super::Gen::Media);
    }
    if unfavoured > 0 {
        l.bump(super::Gen::Favourites);
    }
    drop(l);
    if removed > 0 {
        crate::log_info!("library: {removed} deleted track(s) taken out of the index");
    }
    removed
}

/// Takes out what the walk found gone; -1 when that would be every track
/// there is (a moved mount point looks like an emptied card).
fn update_take_out(run: &Run, w: &Walk) -> i32 {
    if w.lists_failed || (w.gone.is_empty() && w.gone_folders.is_empty()) {
        return 0;
    }
    let l = lib();
    let total = l.count_rows("SELECT COUNT(*) FROM MEDIA_TABLE");
    let going = walk_gone_rows(&l, w);
    if going > 0 && going >= total {
        crate::log_info!("library: none of the {total} indexed files under {} was found; leaving the index alone", run.root);
        return -1;
    }
    let mut removed = 0;
    if !l.exec("BEGIN") {
        return 0;
    }
    let Some(mut del) = l.prepare("DELETE FROM MEDIA_TABLE WHERE rowid = ?1") else {
        l.exec("ROLLBACK");
        return 0;
    };
    for id in &w.gone {
        del.bind_i64(1, *id);
        del.step();
        removed += l.changes();
        del.reset();
    }
    drop(del);
    for (q, sql) in ["DELETE FROM MEDIA_TABLE WHERE path >= ?1 AND path < ?2", "DELETE FROM FOLDER_TABLE WHERE path >= ?1 AND path < ?2", "DELETE FROM CUE_STATE WHERE path >= ?1 AND path < ?2"].iter().enumerate() {
        let Some(mut s) = l.prepare(sql) else { continue };
        for f in &w.gone_folders {
            bind_under(&mut s, f);
            s.step();
            if q == 0 {
                removed += l.changes();
            }
        }
    }
    if let Some(mut s) = l.prepare("DELETE FROM FOLDER_TABLE WHERE path = ?1") {
        for f in &w.gone_folders {
            s.bind_text(1, f);
            s.step();
            s.reset();
        }
    }
    prune_links(&l);
    if !l.exec("COMMIT") {
        l.exec("ROLLBACK");
        removed = 0;
    }
    drop(l);
    if removed > 0 {
        crate::log_info!("library: {removed} track(s) whose file is gone taken out");
    }
    removed
}

const OF_FILE: &str = "path = ?1 OR (path >= ?1 || '?track=' AND path < ?1 || '?track>')";

/// The rows of one file about to be read again, with their links.
fn forget_file(file: &str) -> i32 {
    let l = lib();
    let mut tracks = 0;
    for (i, t) in ["MEDIA_TABLE", "ARTIST_LINK", "ALBUM_ARTIST_LINK", "GENRE_LINK"].iter().enumerate() {
        if let Some(mut s) = l.prepare(&format!("DELETE FROM {t} WHERE {OF_FILE}")) {
            s.bind_text(1, file);
            s.step();
            drop(s);
            if i == 0 {
                tracks = l.changes();
            }
        }
    }
    tracks
}

fn file_tracks(file: &str) -> i64 {
    let l = lib();
    let Some(mut s) = l.prepare(&format!("SELECT COUNT(*) FROM MEDIA_TABLE WHERE {OF_FILE}")) else { return 0 };
    s.bind_text(1, file);
    if s.step() == Step::Row {
        s.i64(0)
    } else {
        0
    }
}

/// A sheet read again changes its folder without changing a name in it.
fn folder_forget(file: &str) {
    let folder = file.rfind('/').map_or("", |s| &file[..s]);
    let l = lib();
    if let Some(mut s) = l.prepare("DELETE FROM FOLDER_TABLE WHERE path = ?1") {
        s.bind_text(1, folder);
        s.step();
    };
}

fn cue_state_audio(sheet: &str) -> String {
    let l = lib();
    let Some(mut s) = l.prepare("SELECT audio FROM CUE_STATE WHERE path = ?1") else { return String::new() };
    s.bind_text(1, sheet);
    if s.step() == Step::Row {
        s.text_or_empty(0)
    } else {
        String::new()
    }
}

/// Reads files in the way a scan does; with `replace` their rows go first.
/// How many tracks were replaced.
fn update_index(run: &mut Run, files: &[String], replace: bool) -> i32 {
    let mut replaced = 0;
    for path in files {
        if cancel() {
            break;
        }
        let Some(fs) = std::fs::metadata(path).ok().filter(|m| m.is_file()).and_then(|_| file_stat(path)) else { continue };
        let is_sheet = crate::library::cue::is_sheet(path);
        let mut claimed = String::new();
        if replace {
            if is_sheet {
                claimed = cue_state_audio(path);
            }
            replaced += forget_file(path);
        }
        let name = path.rfind('/').map_or(path.as_str(), |s| &path[s + 1..]);
        run.claimed.clear();
        scan_one_file(run, path, name, &fs);
        // A sheet that no longer parses leaves its audio to be read whole.
        if replace && is_sheet {
            folder_forget(path);
            if !claimed.is_empty() && file_tracks(path) == 0 && file_tracks(&claimed) == 0 {
                if let Some(afs) = std::fs::metadata(&claimed).ok().filter(|m| m.is_file()).and_then(|_| file_stat(&claimed)) {
                    let an = claimed.rfind('/').map_or(claimed.as_str(), |s| &claimed[s + 1..]).to_string();
                    run.claimed.clear();
                    scan_one_file(run, &claimed.clone(), &an, &afs);
                }
            }
        }
    }
    replaced
}

/// (outcome, added, removed, replaced).
fn update_run(run: &mut Run) -> (UpdateEvent, i32, i32, i32) {
    let started = std::time::Instant::now();
    crate::log_info!("library: looking for changes in {}{}", run.root, if run.folders.is_empty() { "" } else { " (the chosen folders)" });
    {
        let l = lib();
        if Stmts::prepare(&l).is_none() {
            crate::log_err!("library: cannot look for changes, the database is not answering");
            fail();
        }
        ID_BASE.store(l.count_rows("SELECT MAX(id) FROM MEDIA_TABLE") as i32, SeqCst);
        // Room for the path index every folder looked into is compared with.
        l.exec("PRAGMA cache_size=-2048");
    }
    let before = super::track_count();
    let (mut removed, mut replaced) = (0, 0);
    let mut reading = false;
    let mut folders_noted = 0;
    while !cancel() {
        let mut walk = Walk::default();
        let root = run.root.clone();
        update_folder(run, &root, 0, &mut walk);
        if walk.root_failed {
            crate::log_info!("library: {root} cannot be read; nothing looked at");
            break;
        }
        if run.rules.retagged && !cancel() {
            update_retagged(run, &mut walk);
        }
        // A walk that saw an empty card is not written down either.
        let mut refused = false;
        if !cancel() {
            let went = update_take_out(run, &walk);
            refused = went < 0;
            removed += went.max(0);
        }
        if walk.pending() > 0 && !cancel() {
            crate::log_info!("library: {} new file(s) and {} changed one(s) to read", walk.found.len(), walk.reread.len());
            if !reading {
                notify(UpdateEvent::Adding, walk.found.len() as i32, 0, walk.reread.len() as i32);
            }
            reading = true;
            if !lib().exec("BEGIN") {
                fail();
            }
            if !cancel() {
                replaced += update_index(run, &walk.reread, true);
                update_index(run, &walk.found, false);
            }
            lib().exec(if DB_FAILED.load(SeqCst) { "ROLLBACK" } else { "COMMIT" });
        }
        // The folders are written down only after a walk that went everywhere.
        let more = walk.full && !refused;
        if !more && !refused && !cancel() && !DB_FAILED.load(SeqCst) {
            let l = lib();
            if l.exec("BEGIN") {
                for (p, m, s) in &walk.notes {
                    folder_mark(&l, p, *m, s);
                }
                l.exec("COMMIT");
                folders_noted = walk.notes.len();
            }
        }
        if !more {
            break;
        }
    }
    let failed = DB_FAILED.load(SeqCst);
    let changed = reading || removed > 0;
    if changed && run.rules.join_albums && !failed {
        let albums = album_names(&format!("SELECT DISTINCT album FROM MEDIA_TABLE WHERE id > {} AND album <> ''", ID_BASE.load(SeqCst)));
        album_join(&albums, true);
    }
    {
        let mut l = lib();
        ID_BASE.store(0, SeqCst);
        if changed {
            if CUE_CLAIMED_ROWS.load(SeqCst) {
                prune_links(&l);
            }
            prune_names(&l);
            l.links_check();
            let n = l.count_rows("SELECT COUNT(*) FROM MEDIA_TABLE");
            count_table_refresh(&l, n);
            l.bump(super::Gen::Media);
        }
        CUE_CLAIMED_ROWS.store(false, SeqCst);
        l.exec("PRAGMA cache_size=-256");
        l.exec_quiet("PRAGMA shrink_memory");
    }
    let added = (super::track_count() - (before - removed as i64 - replaced as i64) - replaced as i64).max(0) as i32;
    crate::log_info!(
        "library: {added} new track(s), {removed} removed, {replaced} read again, {folders_noted} folder(s) noted, in {} ms{}",
        started.elapsed().as_millis(),
        if failed { " (database error)" } else if cancel() { " (stopped early)" } else { "" }
    );
    // Stopped with nothing done is not "no changes".
    let stopped = (cancel() || failed) && !changed;
    (if stopped { UpdateEvent::Stopped } else { UpdateEvent::Finished }, added, removed, replaced)
}

// ---------------------------------------------------------------------------
// Filing the index again, from what MEDIA_TABLE already holds.
// ---------------------------------------------------------------------------

fn relink(column: &str, link_table: &str, lookup_sql: &str, separators: u32, exceptions: &[String]) {
    let values = album_names(&format!("SELECT DISTINCT {column} FROM MEDIA_TABLE WHERE {column} <> ''"));
    let insert = format!("INSERT INTO {link_table}(path, {column}) SELECT path, ?2 FROM MEDIA_TABLE WHERE {column} = ?1");
    for chunk in values.chunks(50) {
        if cancel() {
            break;
        }
        let l = lib();
        if l.db.is_none() || !l.exec("BEGIN") {
            continue;
        }
        if let (Some(mut link), Some(mut lookup)) = (l.prepare(&insert), l.prepare(lookup_sql)) {
            for v in chunk {
                let names = split_names(v, separators, exceptions);
                if names.is_empty() {
                    run_lookup(&mut lookup, v);
                    continue;
                }
                for n in &names {
                    run_lookup(&mut lookup, n);
                    link.reset();
                    link.bind_text(1, v).bind_text(2, n);
                    link.step();
                }
            }
        }
        if !l.exec("COMMIT") {
            l.exec("ROLLBACK");
        }
    }
}

/// Whether it went all the way through.
fn reorganize_run(run: &Run) -> bool {
    let started = std::time::Instant::now();
    let ready = {
        let l = lib();
        let mut ok = l.db.is_some() && l.exec("BEGIN");
        if ok {
            for t in ["ARTIST_LINK", "ALBUM_ARTIST_LINK", "GENRE_LINK", "ARTIST_TABLE", "ALBUM_ARTIST_TABLE", "GENRE_TABLE"] {
                l.exec(&format!("DELETE FROM {t}"));
            }
            ok = l.exec("COMMIT");
            if !ok {
                l.exec("ROLLBACK");
            }
        }
        ok
    };
    if ready {
        let r = &run.rules;
        relink("artist", "ARTIST_LINK", ARTIST_LOOKUP, r.artist_separators, &r.exceptions);
        relink("album_artist", "ALBUM_ARTIST_LINK", ALBUM_ARTIST_LOOKUP, r.album_artist_separators, &r.exceptions);
        relink("genre", "GENRE_LINK", GENRE_LOOKUP, r.genre_separators, &[]);
        let albums = album_names("SELECT DISTINCT album FROM MEDIA_TABLE WHERE album <> ''");
        let rekeyed = album_join(&albums, r.join_albums);
        crate::log_info!("library: filed again in {} ms, {rekeyed} album key(s) changed", started.elapsed().as_millis());
    }
    let done = ready && !cancel();
    let mut l = lib();
    if l.db.is_some() {
        prune_names(&l);
        l.links_check();
        if done {
            organize_state_put(&l, &run.rules);
        }
        l.exec_quiet("PRAGMA shrink_memory");
    }
    l.bump(super::Gen::Media);
    done
}

fn thread_main(mut run: Run, mode: Mode) {
    if mode == Mode::Full {
        crate::core::thread::be_background(Some("library scan"));
    } else {
        crate::core::thread::be_low_priority(Some("library update"));
    }
    let mut outcome = (UpdateEvent::Stopped, 0, 0, 0);
    match mode {
        Mode::Full => {
            full_scan_run(&mut run);
            // A run that failed on a damaged file goes again into a new one.
            if DB_FAILED.load(SeqCst) && super::DB_DAMAGED.load(SeqCst) && !STOP_ASKED.load(SeqCst) && super::replace_damaged() {
                DB_FAILED.store(false, SeqCst);
                CANCEL.store(false, SeqCst);
                FOUND.store(0, SeqCst);
                ID_BASE.store(0, SeqCst);
                full_scan_run(&mut run);
            }
            if !cancel() && !DB_FAILED.load(SeqCst) {
                playlists_follow_library(&run);
                notify(UpdateEvent::Scanned, 0, 0, 0);
            }
        }
        Mode::Update => {
            outcome = update_run(&mut run);
            if outcome.0 == UpdateEvent::Finished && !cancel() && !DB_FAILED.load(SeqCst) {
                playlists_follow_library(&run);
            }
        }
        Mode::Reorganize => {}
    }
    set_folder("");
    crate::core::crumb::SCAN.set(None);

    // The run, then the settings that changed meanwhile. The thread is over
    // only under the pending lock, so a change handed over is either taken
    // here or finds the thread gone.
    let mut attempted = false;
    let mut done = false;
    loop {
        let mut pending = PENDING_RULES.lock().unwrap_or_else(|e| e.into_inner());
        let wanted = pending.is_some() || (mode == Mode::Reorganize && !attempted);
        let again = wanted && done == attempted && !cancel() && !DB_FAILED.load(SeqCst);
        if again {
            if let Some(r) = pending.take() {
                run.rules = r;
            }
        }
        if !again {
            if wanted || attempted {
                notify(if done && !wanted { UpdateEvent::Reorganized } else { UpdateEvent::Stopped }, 0, 0, 0);
            }
            if mode == Mode::Update {
                notify(outcome.0, outcome.1, outcome.2, outcome.3);
            }
            RUNNING.store(false, SeqCst);
            break;
        }
        drop(pending);
        *RULES.lock().unwrap_or_else(|e| e.into_inner()) = Some(run.rules.clone());
        attempted = true;
        done = reorganize_run(&run);
    }
}

fn launch(root: Option<&str>, mode: Mode) -> bool {
    let root = root.filter(|r| !r.is_empty());
    if !super::is_open() || running() || (root.is_none() && mode != Mode::Reorganize) {
        return false;
    }
    if let Some(r) = root {
        *ROOT.lock().unwrap_or_else(|e| e.into_inner()) = r.to_string();
    }
    let run = Run { root: ROOT.lock().unwrap_or_else(|e| e.into_inner()).clone(), folders: scan_folders(), rules: Rules::load(), claimed: Vec::new() };
    *RULES.lock().unwrap_or_else(|e| e.into_inner()) = Some(run.rules.clone());
    *MODE.lock().unwrap_or_else(|e| e.into_inner()) = mode;
    ID_BASE.store(0, SeqCst);
    FOUND.store(0, SeqCst);
    CANCEL.store(false, SeqCst);
    STOP_ASKED.store(false, SeqCst);
    DB_FAILED.store(false, SeqCst);
    RUNNING.store(true, SeqCst);
    set_folder(if mode == Mode::Reorganize { "" } else { &run.root });
    // Off by default: a line per file is a write to the card per file.
    LOG_FILES.store(log_database(), SeqCst);
    if LOG_FILES.load(SeqCst) {
        crate::log_info!("library: naming every file (Developer options > Database log)");
    }
    if std::thread::Builder::new().name("library".into()).spawn(move || thread_main(run, mode)).is_err() {
        RUNNING.store(false, SeqCst);
        crate::log_err!("library: could not start the scan thread");
        return false;
    }
    true
}

pub fn scan_start(root: &str) -> bool {
    if running() && mode() != Mode::Full {
        stop_and_wait();
    }
    if super::DB_DAMAGED.load(SeqCst) && !running() {
        super::replace_damaged();
    }
    launch(Some(root), Mode::Full)
}

/// Hands the settings as they are now to a running thread.
fn reorganize_when_done(notify_too: bool) -> bool {
    let mut pending = PENDING_RULES.lock().unwrap_or_else(|e| e.into_inner());
    let waiting = running();
    if waiting {
        *pending = Some(Rules::load());
        if notify_too {
            notify(UpdateEvent::Reorganizing, 0, 0, 0);
        }
    }
    waiting
}

pub fn reorganize() -> bool {
    if !super::is_open() || super::track_count() == 0 {
        return false;
    }
    // Behind a scan, no notice: the scan page is up.
    if reorganize_when_done(mode() != Mode::Full) {
        return true;
    }
    notify(UpdateEvent::Reorganizing, 0, 0, 0);
    if launch(None, Mode::Reorganize) || reorganize_when_done(false) {
        return true;
    }
    notify(UpdateEvent::Stopped, 0, 0, 0);
    false
}

pub fn organize_check() -> bool {
    if !super::is_open() || super::track_count() == 0 || organized_as_set() {
        return false;
    }
    crate::log_info!("library: the index was filed under other settings; filing it again");
    reorganize()
}

pub fn detect_changes() -> bool {
    cfg_bool("detect_changes", false)
}

pub fn detect_changes_chosen() -> bool {
    config::main().get("library", "detect_changes").is_some()
}

pub fn set_detect_changes(on: bool) {
    cfg_set_bool("detect_changes", on)
}

/// The card is back: filed again if its settings changed, and with Detect
/// changes on, compared with the index.
pub fn card_returned(root: &str) -> bool {
    if !super::is_open() || running() {
        return false;
    }
    let unfiled = !organized_as_set();
    if !detect_changes() {
        return unfiled && organize_check();
    }
    if super::track_count() == 0 {
        crate::log_info!("library: detect changes: nothing indexed yet, a scan builds the library");
        return false;
    }
    if unfiled {
        crate::log_info!("library: the index was filed under other settings; filing it again after the check");
        *PENDING_RULES.lock().unwrap_or_else(|e| e.into_inner()) = Some(Rules::load());
    }
    notify(UpdateEvent::Looking, 0, 0, 0);
    if !launch(Some(root), Mode::Update) {
        notify(UpdateEvent::Stopped, 0, 0, 0);
        return false;
    }
    true
}

/// New or gone files at known places (the media sync): compared with the
/// index whether or not Detect changes is on. False when a scan runs.
pub fn update_start(root: &str) -> bool {
    if !super::is_open() || running() || super::track_count() == 0 {
        // Nothing indexed yet: the user's first scan will find the files.
        return false;
    }
    notify(UpdateEvent::Looking, 0, 0, 0);
    if !launch(Some(root), Mode::Update) {
        notify(UpdateEvent::Stopped, 0, 0, 0);
        return false;
    }
    true
}

pub fn log_database() -> bool {
    cfg_bool("log_database", false)
}

/// A scan under way starts naming files at once.
pub fn set_log_database(on: bool) {
    cfg_set_bool("log_database", on);
    LOG_FILES.store(on, SeqCst);
}

pub fn stop() {
    if running() {
        STOP_ASKED.store(true, SeqCst);
        CANCEL.store(true, SeqCst);
    }
}

/// Returns once the thread let go, or after four seconds.
pub fn stop_and_wait() {
    if !running() {
        return;
    }
    stop();
    for _ in 0..400 {
        if !running() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    crate::log_err!("library: the scan did not stop in time; closing anyway");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitting() {
        let all = SPLIT_SEMICOLON | SPLIT_SLASH | SPLIT_AMPERSAND | SPLIT_FEAT | SPLIT_X | SPLIT_AND;
        let ex = vec!["AC/DC".to_string()];
        assert_eq!(split_names("A & B", all, &ex), vec!["A", "B"]);
        assert_eq!(split_names("A feat. B & C", all, &ex), vec!["A", "B", "C"]);
        assert_eq!(split_names("A (feat. B & C)", all, &ex), vec!["A", "B", "C"]);
        assert_eq!(split_names("A (B & C)", all, &ex), Vec::<String>::new());
        assert_eq!(split_names("AC/DC; Ac/dc", all, &ex), Vec::<String>::new());
        assert_eq!(split_names("Malcolm X", all, &ex), Vec::<String>::new());
        assert_eq!(split_names("A x B", all, &ex), vec!["A", "B"]);
        assert_eq!(split_names("A (Live and Acoustic)", all, &ex), Vec::<String>::new());
        assert_eq!(split_names("Rock／Pop", SPLIT_SLASH, &[]), vec!["Rock", "Pop"]);
        assert_eq!(split_names("Rock (Hard/Soft)", SPLIT_SLASH, &[]), Vec::<String>::new());
        let r = Rules { artist_separators: 5, exceptions: ex, ..Default::default() };
        assert!(r.signature().starts_with("a5/g0/j0/x"));
        assert_eq!(Rules::default().signature(), "a0/g0/j0/x00000000");
        assert!(is_playable("x.FLAC") && !is_playable("x.m4b"));
        assert_eq!(format_of("a.wv"), super::super::FORMAT_WAVPACK);
    }
}
