//! `src/system/net/hls.c`: an HLS radio read like a socket. The manifest is
//! reread, new segments fetched and unwrapped (MPEG-TS demuxed, bare MP3/ADTS
//! with an ID3 tag stripped); `read` returns the bare audio stream. fMP4 is
//! detected and refused. No encryption, no adaptive bitrate, no byte ranges.

use super::http;
use crate::core::lang::tr;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;

/// No honest manifest comes near this.
const MANIFEST_MAX: usize = 256 * 1024;
/// Ten seconds at 320 kbps is 400 KB.
const SEGMENT_MAX: usize = 4 * 1024 * 1024;
const FETCH_TIMEOUT_SECS: u32 = 12;
/// A pocket player on Wi-Fi: above this the variants are for televisions.
const VARIANT_MAX_KBPS: i64 = 320;
const PREFETCH_SEGMENTS: usize = 2;
/// Empty rounds (half a segment each) before a silent live stream is over.
const HLS_IDLE_GIVE_UP: u32 = 15;
const SEEN_MAX: usize = 32;
const TS_PACKET: usize = 188;
const TS_SYNC: u8 = 0x47;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Codec {
    #[default]
    Unknown,
    Mp3,
    /// ADTS.
    Aac,
}

// ---------------------------------------------------------------------------
// URLs
// ---------------------------------------------------------------------------

fn starts_with_ci(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

/// Absolute, site-root relative, or alongside the manifest.
pub fn resolve_url(base: &str, reference: &str) -> String {
    if reference.is_empty() {
        return String::new();
    }
    if starts_with_ci(reference, "http://") || starts_with_ci(reference, "https://") {
        return reference.to_string();
    }
    // Where "scheme://host[:port]" ends.
    let root = base.find("://").and_then(|i| base[i + 3..].find('/').map(|j| i + 3 + j));
    if reference.starts_with('/') {
        return match root {
            Some(r) => format!("{}{reference}", &base[..r]),
            None => format!("{base}{reference}"),
        };
    }
    // Cut the file name, and with it anything after ? or #.
    let dir = &base[..base.find(['?', '#']).unwrap_or(base.len())];
    match dir.rfind('/') {
        Some(slash) if root.is_none_or(|r| slash >= r) => format!("{}{reference}", &dir[..=slash]),
        _ => format!("{base}/{reference}"),
    }
}

// ---------------------------------------------------------------------------
// the manifest
// ---------------------------------------------------------------------------

/// By the name: a true answer is always right, a false one is not.
pub fn url_looks_like(url: &str) -> bool {
    let path = &url[..url.find(['?', '#']).unwrap_or(url.len())];
    path.len() >= 5 && path.as_bytes()[path.len() - 5..].eq_ignore_ascii_case(b".m3u8")
}

/// By the content: #EXTM3U first, and at least one #EXT-X- tag.
pub fn text_looks_like(text: &[u8]) -> bool {
    let mut t = text.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(text);
    while let [b'\r' | b'\n' | b' ', rest @ ..] = t {
        t = rest;
    }
    t.starts_with(b"#EXTM3U") && t.windows(7).any(|w| w == b"#EXT-X-")
}

/// One integer attribute of an #EXT-X-STREAM-INF line, as strtol reads it.
fn attr_int(line: &str, name: &str) -> i64 {
    let Some(i) = line.find(name) else { return -1 };
    let Some(rest) = line[i + name.len()..].strip_prefix('=') else { return -1 };
    let rest = rest.trim_start();
    let end = rest.char_indices().find(|(k, c)| !(c.is_ascii_digit() || (*k == 0 && *c == '-'))).map_or(rest.len(), |x| x.0);
    rest[..end].parse().unwrap_or(0)
}

fn trim_line(line: &str) -> &str {
    line.trim_end_matches(['\r', ' '])
}

/// From a master manifest: the highest-bitrate variant not above
/// `max_kbps`, or the lowest when all exceed it; None when not a master.
pub fn pick_variant(text: &str, base: &str, max_kbps: i64) -> Option<String> {
    let lines: Vec<&str> = text.split('\n').map(trim_line).collect();
    let (mut best_rate, mut best) = (-1i64, String::new());
    let (mut fallback_rate, mut fallback) = (-1i64, String::new());
    let mut any = false;
    for (i, line) in lines.iter().enumerate() {
        if !line.starts_with("#EXT-X-STREAM-INF") {
            continue;
        }
        let mut rate = attr_int(line, "BANDWIDTH");
        let avg = attr_int(line, "AVERAGE-BANDWIDTH");
        if avg > 0 {
            rate = avg; // more honest than the peak
        }
        let kbps = if rate > 0 { rate / 1000 } else { 0 };
        // The URL is the next line that is not empty or a comment.
        let Some(uri) = lines[i + 1..].iter().find(|l| !l.is_empty() && !l.starts_with('#')) else { continue };
        any = true;
        let abs = resolve_url(base, uri);
        if kbps <= max_kbps && kbps > best_rate {
            best_rate = kbps;
            best = abs.clone();
        }
        if fallback_rate < 0 || kbps < fallback_rate {
            fallback_rate = kbps;
            fallback = abs;
        }
    }
    if !any {
        return None;
    }
    let out = if best.is_empty() { fallback } else { best };
    (!out.is_empty()).then_some(out)
}

// ---------------------------------------------------------------------------
// MPEG-TS: PAT -> PMT -> the audio PID's PES payloads
// ---------------------------------------------------------------------------

fn ts_type_supported(stream_type: i32) -> bool {
    matches!(stream_type, 0x03 | 0x04 | 0x0F | 0x11) // MP3, AAC ADTS/LATM
}

/// The PID of the first real program's map.
fn parse_pat(payload: &[u8]) -> Option<i32> {
    if payload.len() < 12 {
        return None;
    }
    let pointer = payload[0] as usize;
    let sec = payload.get(1 + pointer..)?;
    if sec.len() < 12 || sec[0] != 0x00 {
        return None;
    }
    let mut section_len = (((sec[1] & 0x0F) as usize) << 8) | sec[2] as usize;
    if section_len + 3 > sec.len() {
        section_len = sec.len() - 3;
    }
    let mut i = 8;
    while i + 4 + 4 <= section_len + 3 {
        let program = ((sec[i] as i32) << 8) | sec[i + 1] as i32;
        let pid = (((sec[i + 2] & 0x1F) as i32) << 8) | sec[i + 3] as i32;
        if program != 0 {
            return Some(pid);
        }
        i += 4;
    }
    None
}

/// The audio PID and its stream type.
fn parse_pmt(payload: &[u8]) -> Option<(i32, i32)> {
    if payload.len() < 16 {
        return None;
    }
    let pointer = payload[0] as usize;
    let sec = payload.get(1 + pointer..)?;
    if sec.len() < 16 || sec[0] != 0x02 {
        return None;
    }
    let mut section_len = (((sec[1] & 0x0F) as usize) << 8) | sec[2] as usize;
    if section_len + 3 > sec.len() {
        section_len = sec.len() - 3;
    }
    let info_len = (((sec[10] & 0x0F) as usize) << 8) | sec[11] as usize;
    let mut i = 12 + info_len;
    let end = (section_len + 3).saturating_sub(4);
    while i + 5 <= end {
        let stream_type = sec[i] as i32;
        let pid = (((sec[i + 1] & 0x1F) as i32) << 8) | sec[i + 2] as i32;
        let es_info = (((sec[i + 3] & 0x0F) as usize) << 8) | sec[i + 4] as usize;
        if ts_type_supported(stream_type) {
            return Some((pid, stream_type));
        }
        i += 5 + es_info;
    }
    None
}

/// The audio elementary stream of a TS segment, or None when it is not a
/// TS. `pid` and `stream_type` carry the demux across segments (-1/0 first).
pub fn ts_extract(seg: &[u8], pid: &mut i32, stream_type: &mut i32) -> Option<Vec<u8>> {
    if seg.len() < TS_PACKET {
        return None;
    }
    // Three sync bytes 188 apart: a single one turns up by chance.
    let start = (0..TS_PACKET)
        .take_while(|i| i + 2 * TS_PACKET < seg.len())
        .find(|&i| seg[i] == TS_SYNC && seg[i + TS_PACKET] == TS_SYNC && seg[i + 2 * TS_PACKET] == TS_SYNC)?;
    let mut pmt_pid = -1;
    let mut out = Vec::with_capacity(seg.len());
    for pkt in seg[start..].chunks_exact(TS_PACKET) {
        if pkt[0] != TS_SYNC {
            continue; // one bent packet is no reason to give up
        }
        let payload_start = pkt[1] & 0x40 != 0;
        let this_pid = (((pkt[1] & 0x1F) as i32) << 8) | pkt[2] as i32;
        let adaptation = (pkt[3] >> 4) & 0x03;
        if adaptation & 0x01 == 0 {
            continue;
        }
        let mut body = 4;
        if adaptation & 0x02 != 0 {
            body += 1 + pkt[4] as usize;
            if body >= TS_PACKET {
                continue;
            }
        }
        let mut data = &pkt[body..];
        if this_pid == 0 {
            if let Some(found) = parse_pat(data).filter(|p| *p > 0) {
                pmt_pid = found;
            }
            continue;
        }
        if pmt_pid > 0 && this_pid == pmt_pid {
            if let Some((p, t)) = parse_pmt(data) {
                *pid = p;
                *stream_type = t;
            }
            continue;
        }
        if *pid < 0 || this_pid != *pid {
            continue;
        }
        // 00 00 01 <id>, then a header length to skip.
        if payload_start {
            if data.len() < 9 || data[..3] != [0, 0, 1] {
                continue;
            }
            let skip = 9 + data[8] as usize;
            if skip >= data.len() {
                continue;
            }
            data = &data[skip..];
        }
        out.extend_from_slice(data);
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// what is inside a segment
// ---------------------------------------------------------------------------

/// Past any leading ID3v2 tags (syncsafe sizes).
fn skip_id3(data: &[u8]) -> usize {
    let mut off = 0;
    while off + 10 <= data.len() && &data[off..off + 3] == b"ID3" {
        let size = ((data[off + 6] as usize & 0x7F) << 21)
            | ((data[off + 7] as usize & 0x7F) << 14)
            | ((data[off + 8] as usize & 0x7F) << 7)
            | (data[off + 9] as usize & 0x7F);
        let step = 10 + size;
        if off + step > data.len() {
            break;
        }
        off += step;
    }
    off
}

/// ADTS has the layer bits at zero; MP3 does not.
fn sniff_codec(data: &[u8]) -> Codec {
    let off = skip_id3(data);
    if off + 2 > data.len() {
        return Codec::Unknown;
    }
    match (data[off], data[off + 1]) {
        (0xFF, b) if b & 0xF6 == 0xF0 => Codec::Aac,
        (0xFF, b) if b & 0xE0 == 0xE0 => Codec::Mp3,
        _ => Codec::Unknown,
    }
}

// ---------------------------------------------------------------------------
// the stream
// ---------------------------------------------------------------------------

pub struct Hls {
    /// The manifest listing the segments (after redirects).
    media_url: String,
    codec: Codec,
    /// The segments already fetched: a live manifest repeats them.
    seen: Vec<String>,
    seen_next: usize,
    pending: Vec<u8>,
    pending_read: usize,
    ts_pid: i32,
    ts_stream_type: i32,
    target_duration: f64,
    ended: bool,
    idle_rounds: u32,
    aborted: Arc<AtomicBool>,
}

enum Fetch {
    Taken(usize),
    Failed,
    /// fMP4, which cannot be unwrapped.
    Mp4,
}

impl Hls {
    fn already_seen(&self, url: &str) -> bool {
        self.seen.iter().any(|s| s == url)
    }

    fn remember(&mut self, url: String) {
        if self.seen.len() < SEEN_MAX {
            self.seen.push(url);
        } else {
            self.seen[self.seen_next] = url;
        }
        self.seen_next = (self.seen_next + 1) % SEEN_MAX;
    }

    /// The segments not yet seen, unwrapped and appended to `pending`.
    fn fetch_new_segments(&mut self, max_segments: usize) -> Fetch {
        let Some(text) = http::get(&self.media_url, MANIFEST_MAX, FETCH_TIMEOUT_SECS) else { return Fetch::Failed };
        // The final URL: segment names resolve against the session edge.
        self.media_url = http::last_final_url();
        let text = String::from_utf8_lossy(&text).into_owned();
        if text.contains("#EXT-X-ENDLIST") {
            self.ended = true;
        }
        if let Some(i) = text.find("#EXT-X-TARGETDURATION:") {
            let rest = &text[i + 22..];
            let end = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(rest.len());
            if let Ok(d) = rest[..end].parse::<f64>() {
                if d > 0.5 && d < 60.0 {
                    self.target_duration = d;
                }
            }
        }

        let mut taken = 0;
        for line in text.split('\n').map(trim_line) {
            if taken >= max_segments || self.aborted.load(Relaxed) {
                break;
            }
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let abs = resolve_url(&self.media_url, line);
            if abs.is_empty() || self.already_seen(&abs) {
                continue;
            }
            self.remember(abs.clone());
            let Some(raw) = http::get(&abs, SEGMENT_MAX, FETCH_TIMEOUT_SECS) else {
                crate::log_err!("hls: segment did not arrive: {}", http::last_error().unwrap_or_default());
                continue;
            };
            if raw.is_empty() {
                continue;
            }
            if raw.len() >= 8 && matches!(&raw[4..8], b"ftyp" | b"styp" | b"moof") {
                crate::log_err!("hls: this segment is fMP4, which we cannot unwrap");
                return if taken > 0 { Fetch::Taken(taken) } else { Fetch::Mp4 };
            }
            let elementary: Vec<u8> = if raw[0] == TS_SYNC || (raw.len() > TS_PACKET && raw[TS_PACKET] == TS_SYNC) {
                match ts_extract(&raw, &mut self.ts_pid, &mut self.ts_stream_type) {
                    Some(e) if !e.is_empty() => e,
                    _ => continue,
                }
            } else {
                raw[skip_id3(&raw)..].to_vec()
            };
            if self.codec == Codec::Unknown && elementary.len() > 4 {
                self.codec = sniff_codec(&elementary);
            }
            if !elementary.is_empty() {
                // Compact what is unread, then append.
                self.pending.drain(..self.pending_read);
                self.pending_read = 0;
                self.pending.extend_from_slice(&elementary);
                taken += 1;
            }
        }
        Fetch::Taken(taken)
    }

    /// Downloads the manifest (following a master down to the segment list)
    /// and the first segments. Err carries a message to show; Ok(None) means
    /// it is not a manifest and the ordinary path handles it.
    pub fn open(url: &str) -> Result<Option<Hls>, String> {
        if url.is_empty() {
            return Ok(None);
        }
        let err = || http::last_error().unwrap_or_default();
        let Some(mut text) = http::get(url, MANIFEST_MAX, FETCH_TIMEOUT_SECS) else { return Err(err()) };
        // At once: the next request on this thread overwrites it.
        let final_url = http::last_final_url();
        if !text_looks_like(&text) {
            return Ok(None);
        }
        let mut h = Hls {
            media_url: final_url,
            codec: Codec::Unknown,
            seen: Vec::new(),
            seen_next: 0,
            pending: Vec::new(),
            pending_read: 0,
            ts_pid: -1,
            ts_stream_type: 0,
            target_duration: 6.0,
            ended: false,
            idle_rounds: 0,
            aborted: Arc::new(AtomicBool::new(false)),
        };
        // Two hops at most: deeper is a loop on a misconfigured server.
        for _ in 0..2 {
            let Some(variant) = pick_variant(&String::from_utf8_lossy(&text), &h.media_url, VARIANT_MAX_KBPS) else {
                break;
            };
            crate::log_err!("hls: picking variant {variant}");
            let Some(t) = http::get(&variant, MANIFEST_MAX, FETCH_TIMEOUT_SECS) else { return Err(err()) };
            text = t;
            h.media_url = http::last_final_url();
        }
        // The first segments now, so the first note does not wait.
        match h.fetch_new_segments(PREFETCH_SEGMENTS) {
            Fetch::Mp4 => Err(tr("hls_mp4_unsupported")),
            Fetch::Failed | Fetch::Taken(0) => {
                let why = err();
                Err(if why.is_empty() { tr("hls_nothing_playable") } else { why })
            }
            Fetch::Taken(_) if h.codec == Codec::Unknown => Err(tr("hls_unknown_format")),
            Fetch::Taken(_) => Ok(Some(h)),
        }
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    /// For another thread: makes the read in progress give up.
    pub fn abort_handle(&self) -> Arc<AtomicBool> {
        self.aborted.clone()
    }

    pub fn abort(&self) {
        self.aborted.store(true, Relaxed);
    }

    /// Up to `out.len()` bytes of bare audio. Blocks while a segment
    /// downloads; 0 when the stream ended or was abandoned, -1 on an
    /// unrecoverable error.
    pub fn read(&mut self, out: &mut [u8]) -> i32 {
        if out.is_empty() {
            return -1;
        }
        while self.pending_read >= self.pending.len() {
            if self.aborted.load(Relaxed) {
                return 0;
            }
            match self.fetch_new_segments(PREFETCH_SEGMENTS) {
                Fetch::Mp4 => return -1,
                Fetch::Failed => return 0,
                Fetch::Taken(n) if n > 0 => {
                    self.idle_rounds = 0;
                    continue;
                }
                Fetch::Taken(_) => {}
            }
            if self.ended {
                return 0;
            }
            // A live stream that stops producing never says so.
            self.idle_rounds += 1;
            if self.idle_rounds > HLS_IDLE_GIVE_UP {
                crate::log_err!("hls: no new segments for a while, giving up");
                return 0;
            }
            // Half a segment, as the specification advises, in short sleeps.
            let wait_ms = ((self.target_duration * 500.0) as u32).clamp(200, 5000);
            let mut slept = 0;
            while slept < wait_ms && !self.aborted.load(Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
                slept += 100;
            }
        }
        let give = (self.pending.len() - self.pending_read).min(out.len());
        out[..give].copy_from_slice(&self.pending[self.pending_read..self.pending_read + give]);
        self.pending_read += give;
        give as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        assert!(url_looks_like("http://x/live.M3U8?token=1"));
        assert!(!url_looks_like("http://x/live.mp3"));
        let base = "https://cdn.example/radio/hls/index.m3u8?s=1";
        assert_eq!(resolve_url(base, "seg1.ts"), "https://cdn.example/radio/hls/seg1.ts");
        assert_eq!(resolve_url(base, "/other/seg.ts"), "https://cdn.example/other/seg.ts");
        assert_eq!(resolve_url(base, "http://b/x.ts"), "http://b/x.ts");
    }

    #[test]
    fn manifests() {
        assert!(text_looks_like(b"\xEF\xBB\xBF\r\n#EXTM3U\n#EXT-X-VERSION:3\n"));
        assert!(!text_looks_like(b"#EXTM3U\n#EXTINF:-1,Radio\nhttp://x\n"));
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nlow.m3u8\n\
                      #EXT-X-STREAM-INF:BANDWIDTH=900000,AVERAGE-BANDWIDTH=256000\r\n# c\nmid.m3u8\n\
                      #EXT-X-STREAM-INF:BANDWIDTH=2000000\nhigh.m3u8\n";
        assert_eq!(pick_variant(master, "http://h/a/m.m3u8", 320).as_deref(), Some("http://h/a/mid.m3u8"));
        assert_eq!(pick_variant(master, "http://h/a/m.m3u8", 10).as_deref(), Some("http://h/a/low.m3u8"));
        assert_eq!(pick_variant("#EXTM3U\n#EXTINF:6,\nseg.ts\n", "http://h/", 320), None);
    }

    fn packet(pid: u16, start: bool, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![TS_SYNC, ((pid >> 8) as u8 & 0x1F) | if start { 0x40 } else { 0 }, pid as u8, 0x10];
        p.extend_from_slice(payload);
        p.resize(TS_PACKET, 0xFF);
        p
    }

    #[test]
    fn ts_demux() {
        // PAT: program 1 on PID 0x100.
        let pat = [0, 0x00, 0xB0, 0x0D, 0, 1, 0xC1, 0, 0, 0, 1, 0xE1, 0x00, 0, 0, 0, 0];
        // PMT: AAC (0x0F) on PID 0x101.
        let pmt = [0, 0x02, 0xB0, 0x12, 0, 1, 0xC1, 0, 0, 0xE1, 0x01, 0xF0, 0, 0x0F, 0xE1, 0x01, 0xF0, 0, 0, 0, 0, 0];
        let mut pes = vec![0, 0, 1, 0xC0, 0, 0, 0x80, 0x80, 2, 9, 9];
        pes.extend_from_slice(&[0xFF, 0xF1, 0xAA]);
        let mut seg = packet(0, true, &pat);
        seg.extend(packet(0x100, true, &pmt));
        let mut first = packet(0x101, true, &pes);
        first.truncate(4 + pes.len());
        first.resize(TS_PACKET, 0); // payload padded with zeros, kept as data
        seg.extend(first);
        let (mut pid, mut st) = (-1, 0);
        let out = ts_extract(&seg, &mut pid, &mut st).unwrap();
        assert_eq!((pid, st), (0x101, 0x0F));
        assert_eq!(&out[..3], &[0xFF, 0xF1, 0xAA]);
        assert_eq!(sniff_codec(&out), Codec::Aac);
        assert!(ts_extract(&[0u8; 600], &mut pid, &mut st).is_none());
    }

    #[test]
    fn codecs_behind_id3() {
        let mut d = b"ID3\x04\0\0\0\0\0\x02xx".to_vec();
        d.extend_from_slice(&[0xFF, 0xFB, 0x90]);
        assert_eq!(sniff_codec(&d), Codec::Mp3);
        assert_eq!(sniff_codec(&[1, 2, 3]), Codec::Unknown);
    }

    #[test]
    fn attributes() {
        assert_eq!(attr_int("#EXT-X-STREAM-INF:BANDWIDTH=128000,CODECS=\"mp4a\"", "BANDWIDTH"), 128000);
        assert_eq!(attr_int("#EXT-X-STREAM-INF:X=1", "BANDWIDTH"), -1);
    }
}
