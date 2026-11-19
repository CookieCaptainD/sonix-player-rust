//! radio.c, the directory: radio-browser.info's languages, countries, genres
//! and stations, fetched on a worker (the page polls). Its answers are
//! arrays of flat objects, read by a small lenient reader that also takes
//! the complete objects of a cut-off body.

use super::{Browse, JobState, Station, Term, PAGE_SIZE};
use crate::core::config;
use crate::net::http;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Condvar, Mutex};

const API_HOSTS: [&str; 3] = ["de2.api.radio-browser.info", "de1.api.radio-browser.info", "all.api.radio-browser.info"];
const API_TIMEOUT_SECS: u32 = 12;
const API_MAX_BYTES: usize = 1024 * 1024;
const MAX_TERMS: usize = 300;

/// Which mirror answered last: tried first next time.
static API_HOST_INDEX: AtomicUsize = AtomicUsize::new(0);

// ---------------------------------------------------------------------------
// a very small JSON reader
// ---------------------------------------------------------------------------

/// Past the closing quote of the string opening at `p`.
fn skip_string(s: &[u8], mut p: usize) -> usize {
    p += 1;
    while p < s.len() {
        if s[p] == b'\\' && p + 1 < s.len() {
            p += 2;
            continue;
        }
        if s[p] == b'"' {
            return p + 1;
        }
        p += 1;
    }
    p
}

/// The next top-level object from `p`: (start, end past its brace).
fn next_object(s: &[u8], mut p: usize) -> Option<(usize, usize)> {
    while p < s.len() && s[p] != b'{' {
        p = if s[p] == b'"' { skip_string(s, p) } else { p + 1 };
    }
    if p >= s.len() {
        return None;
    }
    let start = p;
    let mut depth = 0;
    while p < s.len() {
        match s[p] {
            b'"' => {
                p = skip_string(s, p);
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((start, p + 1));
                }
            }
            _ => {}
        }
        p += 1;
    }
    None
}

fn hex4(s: &[u8]) -> u32 {
    if s.len() < 4 {
        return 0;
    }
    let mut v = 0;
    for &c in &s[..4] {
        let Some(d) = (c as char).to_digit(16) else { return 0 };
        v = v << 4 | d;
    }
    v
}

/// A string literal from its opening quote, unescaped (CR, \b, \f dropped).
fn unescape(s: &[u8], mut p: usize) -> String {
    let mut out: Vec<u8> = Vec::new();
    p += 1;
    while p < s.len() && s[p] != b'"' {
        if s[p] != b'\\' {
            out.push(s[p]);
            p += 1;
            continue;
        }
        p += 1;
        match s.get(p) {
            Some(b'n') => {
                out.push(b'\n');
                p += 1;
            }
            Some(b't') => {
                out.push(b'\t');
                p += 1;
            }
            Some(b'r' | b'b' | b'f') => p += 1,
            Some(b'u') => {
                let mut cp = hex4(&s[p + 1..]);
                p += 5;
                if (0xD800..=0xDBFF).contains(&cp) && s.get(p) == Some(&b'\\') && s.get(p + 1) == Some(&b'u') {
                    let low = hex4(&s[(p + 2).min(s.len())..]);
                    if (0xDC00..=0xDFFF).contains(&low) {
                        cp = 0x10000 + ((cp - 0xD800) << 10) + (low - 0xDC00);
                        p += 6;
                    }
                }
                let ch = char::from_u32(cp).unwrap_or('\u{FFFD}');
                out.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
            }
            None => break,
            Some(&c) => {
                out.push(c);
                p += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_ws(c: u8) -> bool {
    c == b' ' || c == b'\t' || c == b'\n'
}

/// Where the value of `"key":` starts inside the object [obj, end).
fn find_value(s: &[u8], obj: usize, end: usize, key: &str) -> Option<usize> {
    let mut p = obj + 1;
    while p < end {
        if s[p] != b'"' {
            p += 1;
            continue;
        }
        let name = p;
        let after = skip_string(s, p);
        let mut colon = after;
        while colon < end && is_ws(s[colon]) {
            colon += 1;
        }
        if colon < end && s[colon] == b':' {
            let mut v = colon + 1;
            while v < end && is_ws(s[v]) {
                v += 1;
            }
            if after >= name + 2 && &s[name + 1..after - 1] == key.as_bytes() {
                return Some(v);
            }
            // Skip the value so its contents are not taken for keys.
            p = if v < end && s[v] == b'"' { skip_string(s, v) } else { v };
            continue;
        }
        p = after;
    }
    None
}

/// A string value, or a number's text verbatim.
fn string_of(s: &[u8], obj: usize, end: usize, key: &str) -> String {
    let Some(v) = find_value(s, obj, end, key) else { return String::new() };
    if s[v] == b'"' {
        return unescape(s, v);
    }
    let n = s[v..].iter().position(|&c| c == b',' || c == b'}' || c == b' ').unwrap_or(s.len() - v);
    String::from_utf8_lossy(&s[v..v + n]).into_owned()
}

fn int_of(s: &[u8], obj: usize, end: usize, key: &str) -> i32 {
    let t = string_of(s, obj, end, key);
    let t = t.trim_start();
    let digits = t.char_indices().find(|&(i, c)| !(c.is_ascii_digit() || (i == 0 && (c == '-' || c == '+')))).map_or(t.len(), |x| x.0);
    t[..digits].parse().unwrap_or(0)
}

// ---------------------------------------------------------------------------
// countries: the everyday name where the ISO one is not what anybody looks for
// ---------------------------------------------------------------------------

const COUNTRY_NAMES: [(&str, &str); 46] = [
    ("AE", "United Arab Emirates"),
    ("BN", "Brunei"),
    ("BO", "Bolivia"),
    ("BQ", "Caribbean Netherlands"),
    ("BS", "Bahamas"),
    ("CD", "DR Congo"),
    ("CF", "Central African Republic"),
    ("CG", "Congo"),
    ("CV", "Cape Verde"),
    ("CZ", "Czechia"),
    ("DO", "Dominican Republic"),
    ("FK", "Falkland Islands"),
    ("FM", "Micronesia"),
    ("FO", "Faroe Islands"),
    ("GB", "United Kingdom"),
    ("GM", "Gambia"),
    ("HK", "Hong Kong"),
    ("IR", "Iran"),
    ("KM", "Comoros"),
    ("KP", "North Korea"),
    ("KR", "South Korea"),
    ("KY", "Cayman Islands"),
    ("LA", "Laos"),
    ("MD", "Moldova"),
    ("MF", "Saint Martin"),
    ("MH", "Marshall Islands"),
    ("MK", "North Macedonia"),
    ("MO", "Macao"),
    ("MV", "Maldives"),
    ("NE", "Niger"),
    ("NL", "Netherlands"),
    ("PH", "Philippines"),
    ("PS", "Palestine"),
    ("RU", "Russia"),
    ("SD", "Sudan"),
    ("SY", "Syria"),
    ("SZ", "Eswatini"),
    ("TC", "Turks and Caicos Islands"),
    ("TL", "Timor-Leste"),
    ("TW", "Taiwan"),
    ("TZ", "Tanzania"),
    ("US", "United States"),
    ("VA", "Vatican City"),
    ("VE", "Venezuela"),
    ("VG", "British Virgin Islands"),
    ("VI", "US Virgin Islands"),
];

fn country_label(name: &str, code: &str) -> String {
    if let Some((_, n)) = COUNTRY_NAMES.iter().find(|(c, _)| c.eq_ignore_ascii_case(code)) {
        return n.to_string();
    }
    let name = if name.len() >= 4 && name[..4].eq_ignore_ascii_case("the ") { &name[4..] } else { name };
    match name.find([',', '(']) {
        Some(cut) if cut > 0 => name[..cut].trim_end_matches(' ').to_string(),
        _ => name.to_string(),
    }
}

fn capitalised(mut s: String) -> String {
    if let Some(c) = s.chars().next().filter(char::is_ascii_lowercase) {
        s.replace_range(..1, &c.to_ascii_uppercase().to_string());
    }
    s
}

pub(super) fn parse_terms(json: &[u8], kind: Browse, max: usize) -> Vec<Term> {
    let mut out = Vec::new();
    let mut p = 0;
    while out.len() < max {
        let Some((obj, end)) = next_object(json, p) else { break };
        p = end;
        let name = string_of(json, obj, end, "name");
        if name.is_empty() {
            continue;
        }
        let label = if kind == Browse::Countries {
            country_label(&name, &string_of(json, obj, end, "iso_3166_1"))
        } else {
            name.clone()
        };
        out.push(Term { label: capitalised(label), stationcount: int_of(json, obj, end, "stationcount"), name });
    }
    out
}

/// The kept stations and how many objects the server sent (the page needs
/// the raw count to tell a full page).
pub(super) fn parse_stations(json: &[u8], max: usize) -> (Vec<Station>, usize) {
    let mut out = Vec::new();
    let mut raw = 0;
    let mut p = 0;
    while let Some((obj, end)) = next_object(json, p) {
        p = end;
        raw += 1;
        if out.len() >= max {
            continue; // still counted
        }
        let s = |k: &str| string_of(json, obj, end, k);
        // url_resolved: what the directory plays itself.
        let mut url = s("url_resolved");
        if url.is_empty() {
            url = s("url");
        }
        let station = Station {
            uuid: s("stationuuid"),
            name: s("name").trim_end_matches([' ', '\t']).to_string(),
            url,
            favicon: s("favicon"),
            country: s("countrycode"),
            tags: s("tags"),
            codec: s("codec"),
            bitrate: int_of(json, obj, end, "bitrate"),
        };
        // Only the nameless and the address-less go.
        if station.name.is_empty() || station.url.is_empty() {
            continue;
        }
        out.push(station);
    }
    (out, raw)
}

/// Languages and countries alphabetically; genres keep popularity order.
fn sort_terms(kind: Browse, terms: &mut [Term]) {
    if matches!(kind, Browse::Languages | Browse::Countries) {
        terms.sort_by(|a, b| a.label.to_lowercase().cmp(&b.label.to_lowercase()).then_with(|| a.name.cmp(&b.name)));
    }
}

/// From whichever mirror answers; [radio] api_host first when set.
fn api_get(path: &str) -> Option<Vec<u8>> {
    let custom = config::main().get_or("radio", "api_host", "").to_string();
    if !custom.is_empty() {
        if let Some(b) = http::get(&format!("http://{custom}{path}"), API_MAX_BYTES, API_TIMEOUT_SECS) {
            return Some(b);
        }
        crate::log_err!("radio: {custom} (from the config) did not answer");
    }
    let first = API_HOST_INDEX.load(Relaxed);
    for i in 0..API_HOSTS.len() {
        let index = (first + i) % API_HOSTS.len();
        if let Some(b) = http::get(&format!("http://{}{path}", API_HOSTS[index]), API_MAX_BYTES, API_TIMEOUT_SECS) {
            API_HOST_INDEX.store(index, Relaxed);
            return Some(b);
        }
        crate::log_err!("radio: {} did not answer", API_HOSTS[index]);
    }
    None
}

/// The play counter the directory keeps; the answer is not wanted.
pub(super) fn click(path: &str) {
    let _ = api_get(path);
}

// ---------------------------------------------------------------------------
// the worker
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Job {
    Terms(Browse),
    Stations(Browse, String, usize),
    Search(String, usize),
}

struct Results {
    pending: Option<Job>,
    started: bool,
    state: JobState,
    serial: u32,
    terms: Vec<Term>,
    stations: Vec<Station>,
    raw: usize,
}

static R: Mutex<Results> = Mutex::new(Results {
    pending: None,
    started: false,
    state: JobState::Idle,
    serial: 0,
    terms: Vec::new(),
    stations: Vec::new(),
    raw: 0,
});
static WAKE: Condvar = Condvar::new();

fn r() -> std::sync::MutexGuard<'static, Results> {
    R.lock().unwrap_or_else(|e| e.into_inner())
}

fn failed() {
    let mut r = r();
    r.state = JobState::Failed;
    r.serial = r.serial.wrapping_add(1);
}

fn run_terms(kind: Browse) {
    let path = match kind {
        Browse::Languages => "/json/languages?order=stationcount&reverse=true&limit=250",
        // Names, not codes: the same vocabulary as languages and genres.
        Browse::Countries => "/json/countries?order=stationcount&reverse=true&limit=250",
        Browse::Genres => "/json/tags?order=stationcount&reverse=true&limit=250",
    };
    let Some(body) = api_get(path) else { return failed() };
    let mut terms = parse_terms(&body, kind, MAX_TERMS);
    sort_terms(kind, &mut terms);
    let mut r = r();
    r.terms = terms;
    r.stations.clear();
    r.state = JobState::Ok;
    r.serial = r.serial.wrapping_add(1);
}

fn publish_stations(body: Option<Vec<u8>>) {
    let Some(body) = body else { return failed() };
    let (stations, raw) = parse_stations(&body, PAGE_SIZE);
    let mut r = r();
    r.raw = raw;
    r.stations = stations;
    r.terms.clear();
    r.state = JobState::Ok;
    r.serial = r.serial.wrapping_add(1);
}

fn run_search(text: &str, offset: usize) {
    let q = http::url_encode(text);
    // No hidebroken: it drops many stations that play perfectly well.
    let body = api_get(&format!("/json/stations/search?name={q}&order=clickcount&reverse=true&limit={PAGE_SIZE}&offset={offset}"))
        .or_else(|| api_get(&format!("/json/stations/byname/{q}?order=clickcount&reverse=true&limit={PAGE_SIZE}&offset={offset}")));
    publish_stations(body);
}

fn run_stations(browse: Browse, value: &str, offset: usize) {
    let q = http::url_encode(value);
    let (field, simple) = match browse {
        Browse::Languages => ("language", "bylanguageexact"),
        Browse::Countries => ("country", "bycountryexact"),
        Browse::Genres => ("tag", "bytagexact"),
    };
    // `<field>Exact` is a flag; the value goes in `<field>`.
    let mut body = api_get(&format!(
        "/json/stations/search?{field}={q}&{field}Exact=true&order=clickcount&reverse=true&limit={PAGE_SIZE}&offset={offset}"
    ));
    if body.is_none() {
        crate::log_err!("radio: the search endpoint did not answer; trying /{simple}");
        body = api_get(&format!("/json/stations/{simple}/{q}?order=clickcount&reverse=true&limit={PAGE_SIZE}&offset={offset}"));
    }
    publish_stations(body);
}

fn worker() {
    crate::core::thread::be_background(Some("radio directory"));
    loop {
        let job = {
            let mut r = r();
            while r.pending.is_none() {
                r = WAKE.wait(r).unwrap_or_else(|e| e.into_inner());
            }
            r.state = JobState::Busy;
            r.pending.take().unwrap()
        };
        match job {
            Job::Terms(k) => run_terms(k),
            Job::Search(t, o) => run_search(&t, o),
            Job::Stations(b, v, o) => run_stations(b, &v, o),
        }
    }
}

pub fn init() {
    let mut r = r();
    if !r.started && std::thread::Builder::new().name("radio directory".into()).spawn(worker).is_ok() {
        r.started = true;
    }
}

/// Replaces whatever was in flight.
fn queue(job: Job) {
    init();
    let mut r = r();
    r.pending = Some(job);
    r.state = JobState::Busy;
    WAKE.notify_one();
}

pub fn request_terms(kind: Browse) {
    queue(Job::Terms(kind));
}

pub fn request_stations(kind: Browse, value: &str, offset: usize) {
    queue(Job::Stations(kind, truncate(value, 127), offset));
}

pub fn request_search(text: &str, offset: usize) {
    queue(Job::Search(truncate(text, 127), offset));
}

fn truncate(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

pub fn job_state() -> JobState {
    r().state
}

pub fn job_serial() -> u32 {
    r().serial
}

pub fn terms() -> Vec<Term> {
    r().terms.clone()
}

pub fn stations() -> Vec<Station> {
    r().stations.clone()
}

pub fn last_raw_count() -> usize {
    r().raw
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stations_and_terms() {
        let text = [
            r#"[{"stationuuid":"u1","name":"Caf"#,
            "\\u00e9 Radio \\ud83c\\udfb5  ",
            r#"","url":"http://a","url_resolved":"http://b","bitrate":128,"tags":"x,{y}"},"#,
            r#"{"stationuuid":"u2","name":"","url":"http://c"},{"stationuuid":"u3","name":"N","url":"http://d","bitrate":"64"},{"cut":"#,
        ]
        .concat();
        let (s, raw) = parse_stations(text.as_bytes(), 10);
        assert_eq!(raw, 3);
        assert_eq!(s.len(), 2);
        assert_eq!((s[0].name.as_str(), s[0].url.as_str(), s[0].bitrate), ("Café Radio 🎵", "http://b", 128));
        assert_eq!((s[1].url.as_str(), s[1].bitrate), ("http://d", 64));
        let t = parse_terms(br#"[{"name":"the russian federation","iso_3166_1":"RU","stationcount":"5"},{"name":"korea, republic of","iso_3166_1":"XX","stationcount":3}]"#, Browse::Countries, 10);
        assert_eq!((t[0].label.as_str(), t[0].stationcount), ("Russia", 5));
        assert_eq!(t[1].label, "Korea");
    }
}
