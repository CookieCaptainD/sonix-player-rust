//! `src/system/lastfm/lastfm.c`: scrobbling. The GUI thread reports what
//! plays once a second; a play counts at half its length or four minutes
//! (for 30 s or more). A worker sends "now playing" when online and keeps
//! scrobbles in <card>/.local/lastfm.queue, sent in batches when Wi-Fi is up.
//! Only the session key is kept (lastfm.session beside device_config.ini).

use crate::core::{config, md5};
use crate::net::{http, wifi};
use crate::streaming::streamkeys;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

const API_URL: &str = "https://ws.audioscrobbler.com/2.0/";
const API_TIMEOUT_SECS: u32 = 15;
const BODY_LIMIT: usize = 64 * 1024;
/// track.scrobble takes at most 50 plays.
const BATCH_MAX: usize = 50;
const QUEUE_MAX: usize = 5000;
const PENDING_MAX: usize = 256;
const FIELD_MAX: usize = 256;
/// 2020-01-01: a clock before it has not been set since power-off.
const CLOCK_VALID_AFTER: i64 = 1_577_836_800;
const RETRY_FIRST_SECS: f64 = 30.0;
const RETRY_MAX_SECS: f64 = 600.0;
const WAIT_POLL_SECS: u64 = 10;
/// "Invalid session key" this many times in a row before the session is lost.
const SESSION_REFUSALS_MAX: i32 = 3;
const SCROBBLE_MIN_LENGTH: f64 = 30.0;
const SCROBBLE_ENOUGH: f64 = 240.0;
const QUEUE_HEADER: &str = "#lastfm\t";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum State {
    #[default]
    Unavailable,
    Off,
    SignedOut,
    SigningIn,
    Connected,
    SessionExpired,
    Refused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum LoginResult {
    #[default]
    Ok,
    WrongCredentials,
    NoReply,
    Refused,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub state: State,
    pub enabled: bool,
    pub user: String,
    /// Last.fm's message or the transport error, in English.
    pub detail: String,
    pub queued: usize,
    pub login_serial: u32,
    pub login_result: LoginResult,
}

/// What the GUI reports once a second.
#[derive(Clone, Debug, Default)]
pub struct Playback<'a> {
    pub playing: bool,
    pub file: &'a str,
    pub position: f64,
    pub duration: f64,
    pub artist: &'a str,
    pub title: &'a str,
    pub album: &'a str,
    /// Radio, audiobooks and podcasts are never scrobbled.
    pub skip: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Play {
    /// UTC seconds of the start, 0 while not known.
    when: i64,
    /// CLOCK_BOOTTIME of the start, to work `when` out later.
    boot_start: f64,
    duration: i32,
    artist: String,
    title: String,
    album: String,
}

/// system.c is not ported: whether the card can take the queue now.
static CARD: Mutex<Option<fn() -> bool>> = Mutex::new(None);

pub fn set_card_writable_query(f: Option<fn() -> bool>) {
    *CARD.lock().unwrap_or_else(|e| e.into_inner()) = f;
}

fn card_writable() -> bool {
    match *CARD.lock().unwrap_or_else(|e| e.into_inner()) {
        Some(f) => f(),
        None => crate::device::sd_root().is_some() && !crate::device::usb::storage_active(),
    }
}

// ---------------------------------------------------------------------------
// shared state
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Shared {
    api_key: String,
    api_secret: String,
    enabled: bool,
    session_key: String,
    user: String,
    session_expired: bool,
    session_refusals: i32,
    refused: bool,
    detail: String,
    login_requested: bool,
    logout_requested: bool,
    logging_in: bool,
    login_user: String,
    login_password: String,
    login_serial: u32,
    login_result: LoginResult,
    pending: Vec<Play>,
    file_count: usize,
    now_playing_waiting: bool,
    now_playing: Play,
    now_playing_generation: u32,
    current_generation: u32,
    current_playing: bool,
    requests_in_flight: i32,
    session_path: String,
}

static S: Mutex<Option<Shared>> = Mutex::new(None);
static WAKE: Condvar = Condvar::new();
static STARTED: AtomicBool = AtomicBool::new(false);

fn st() -> MutexGuard<'static, Option<Shared>> {
    S.lock().unwrap_or_else(|e| e.into_inner())
}

fn with<T>(f: impl FnOnce(&mut Shared) -> T) -> T {
    let mut g = st();
    f(g.get_or_insert_with(Shared::default))
}

fn wipe(s: &mut String) {
    let v = unsafe { s.as_bytes_mut() };
    for b in v.iter_mut() {
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    s.clear();
}

fn boot_seconds() -> f64 {
    #[cfg(target_os = "linux")]
    {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) } == 0 {
            return ts.tv_sec as f64 + ts.tv_nsec as f64 / 1e9;
        }
    }
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_secs_f64()
}

fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn clock_valid() -> bool {
    now_secs() >= CLOCK_VALID_AFTER
}

fn clip(s: &str) -> String {
    let mut end = s.len().min(FIELD_MAX - 1);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Signed in, or with a session waiting to be renewed: plays are kept.
fn counting(s: &Shared) -> bool {
    s.enabled && !s.user.is_empty() && (!s.session_key.is_empty() || s.session_expired)
}

fn online() -> bool {
    let w = wifi::status();
    w.state == wifi::State::Connected && !w.ip.is_empty()
}

// ---------------------------------------------------------------------------
// the session file: the key, then the user
// ---------------------------------------------------------------------------

fn session_path() -> String {
    let dir = config::main()
        .path()
        .map(|p| match p.parent() {
            Some(d) if !d.as_os_str().is_empty() => d.to_string_lossy().into_owned(),
            _ => ".".to_string(),
        })
        .unwrap_or_else(|| "/tmp".to_string());
    format!("{dir}/lastfm.session")
}

fn load_session(path: &str) -> (String, String) {
    let Ok(mut text) = std::fs::read_to_string(path) else { return Default::default() };
    let mut lines = text.lines();
    let key: String = lines.next().unwrap_or("").chars().take(63).collect();
    let user: String = lines.next().unwrap_or("").chars().take(127).collect();
    wipe(&mut text);
    (key, user)
}

/// An empty key with a user is a session that expired.
fn save_session(path: &str, key: &str, name: &str) {
    if key.is_empty() && name.is_empty() {
        let _ = std::fs::remove_file(path);
        return;
    }
    let tmp = format!("{path}.tmp");
    let write = || -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        f.write_all(format!("{key}\n{name}\n").as_bytes())?;
        f.sync_all()
    };
    if write().is_err() || std::fs::rename(&tmp, path).is_err() {
        crate::log_err!("lastfm: cannot write {path}");
        let _ = std::fs::remove_file(&tmp);
    }
}

// ---------------------------------------------------------------------------
// the queue file: a header naming the account, then
// when \t duration \t artist \t title \t album  (%, tab, CR, LF as %XX)
// ---------------------------------------------------------------------------

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '%' | '\t' | '\r' | '\n') {
            out.push_str(&format!("%{:02X}", c as u8));
        } else {
            out.push(c);
        }
    }
    out
}

fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() && out.len() + 1 < FIELD_MAX {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn queue_line(p: &Play) -> String {
    format!("{}\t{}\t{}\t{}\t{}\n", p.when, p.duration, escape(&p.artist), escape(&p.title), escape(&p.album))
}

fn queue_parse(line: &str) -> Option<Play> {
    let line = line.trim_end_matches(['\r', '\n']);
    let f: Vec<&str> = line.splitn(5, '\t').collect();
    if f.len() < 5 {
        return None;
    }
    let when: i64 = f[0].parse().ok()?;
    if when < CLOCK_VALID_AFTER {
        return None;
    }
    let duration = f[1].parse::<i32>().ok().filter(|d| *d >= 0).unwrap_or(0);
    let p = Play { when, boot_start: 0.0, duration, artist: unescape(f[2]), title: unescape(f[3]), album: unescape(f[4]) };
    (!p.artist.is_empty() && !p.title.is_empty()).then_some(p)
}

fn header_is(line: &str, name: &str) -> bool {
    line.strip_prefix(QUEUE_HEADER).is_some_and(|who| who.trim_end_matches(['\r', '\n']).eq_ignore_ascii_case(name))
}

/// Worker-only: where the queue lives on the card in the slot.
struct Queue {
    path: String,
}

impl Queue {
    /// Checks the queue against the account and counts it; None with no card.
    fn attach(name: &str) -> Option<Queue> {
        if !card_writable() {
            return None;
        }
        let dir = format!("{}/.local", crate::device::sd_root()?);
        let _ = std::fs::create_dir(&dir);
        let q = Queue { path: format!("{dir}/lastfm.queue") };
        let mut plays = 0;
        if let Ok(text) = std::fs::read_to_string(&q.path) {
            let mut lines = text.lines();
            if lines.next().is_some_and(|h| header_is(h, name)) {
                plays = lines.count();
            } else {
                crate::log_info!("lastfm: {} is not {name}'s; discarding it", q.path);
                let _ = std::fs::remove_file(&q.path);
            }
        }
        with(|s| s.file_count = plays);
        Some(q)
    }

    fn append(&self, plays: &[Play], name: &str) -> bool {
        let fresh = std::fs::metadata(&self.path).map_or(true, |m| m.len() == 0);
        let mut text = String::new();
        if fresh {
            text.push_str(&format!("{QUEUE_HEADER}{name}\n"));
        }
        for p in plays {
            text.push_str(&queue_line(p));
        }
        let res = std::fs::OpenOptions::new().append(true).create(true).open(&self.path).and_then(|mut f| {
            f.write_all(text.as_bytes())?;
            f.sync_all()
        });
        if let Err(e) = &res {
            crate::log_err!("lastfm: cannot open {}: {e}", self.path);
        }
        res.is_ok()
    }

    /// Up to `max` plays from the head; the lines read, unreadable included.
    fn read_head(&self, max: usize) -> (Vec<Play>, usize) {
        let Ok(text) = std::fs::read_to_string(&self.path) else { return (Vec::new(), 0) };
        let mut out = Vec::new();
        let mut lines = 0;
        for line in text.lines().skip(1) {
            if out.len() >= max {
                break;
            }
            lines += 1;
            if let Some(p) = queue_parse(line) {
                out.push(p);
            }
        }
        (out, lines)
    }

    /// The first `lines` plays go; the file goes when none is left.
    fn drop_head(&self, lines: usize) {
        let Ok(text) = std::fs::read_to_string(&self.path) else { return };
        let mut all = text.split_inclusive('\n');
        let header = all.next().unwrap_or("").to_string();
        let rest: String = all.skip(lines).collect();
        if rest.is_empty() {
            let _ = std::fs::remove_file(&self.path);
            return;
        }
        let tmp = format!("{}.tmp", self.path);
        let ok = std::fs::File::create(&tmp).and_then(|mut f| {
            f.write_all(header.as_bytes())?;
            f.write_all(rest.as_bytes())?;
            f.sync_all()
        });
        if ok.is_err() || std::fs::rename(&tmp, &self.path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

// ---------------------------------------------------------------------------
// a signed request
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Ok,
    /// No answer, or Last.fm busy.
    Retry,
    /// The session key is no longer valid.
    Session,
    /// The parameters were refused.
    BadRequest,
    Refused,
}

fn form_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// api_sig: every parameter by name, name then value, then the secret.
fn signature(params: &[(String, String)], secret: &str) -> String {
    let mut sig = String::new();
    for (k, v) in params {
        sig.push_str(k);
        sig.push_str(v);
    }
    sig.push_str(secret);
    let out = md5::md5_hex(sig.as_bytes());
    wipe(&mut sig);
    out
}

fn xml_text(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

fn xml_tag(body: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let start = body.find(&open)? + open.len();
    let end = start + body[start..].find(&format!("</{tag}>"))?;
    Some(xml_text(&body[start..end])).filter(|t| !t.is_empty())
}

/// Sorts an answer: (outcome, why, Last.fm's code).
fn classify(body: Option<&str>, status: i32, transport: &str) -> (Outcome, String, i32) {
    let Some(lfm) = body.and_then(|b| b.find("<lfm").map(|i| &b[i..])) else {
        return (Outcome::Retry, if transport.is_empty() { format!("HTTP {status}") } else { transport.to_string() }, 0);
    };
    if lfm.contains("status=\"ok\"") {
        return (Outcome::Ok, String::new(), 0);
    }
    let (mut code, mut why) = (0, String::new());
    if let Some(i) = lfm.find("<error") {
        let err = &lfm[i..];
        if let Some(a) = err.find("code=\"") {
            code = err[a + 6..].chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap_or(0);
        }
        if let Some(gt) = err.find('>') {
            if let Some(lt) = err[gt + 1..].find('<') {
                why = xml_text(&err[gt + 1..gt + 1 + lt]);
            }
        }
    }
    if why.is_empty() {
        why = format!("error {code}");
    }
    let outcome = match code {
        9 => Outcome::Session,
        8 | 11 | 16 | 29 => Outcome::Retry,
        6 | 7 => Outcome::BadRequest,
        _ => Outcome::Refused,
    };
    (outcome, why, code)
}

/// Sends `params` signed; the body on success.
fn call(mut params: Vec<(String, String)>) -> (Outcome, String, i32, String) {
    let (key, secret) = with(|s| (s.api_key.clone(), s.api_secret.clone()));
    params.push(("api_key".into(), key));
    params.sort_by(|a, b| a.0.cmp(&b.0));
    let sig = signature(&params, &secret);
    params.push(("api_sig".into(), sig));
    let mut form: String = params.iter().map(|(k, v)| format!("{k}={}", form_encode(v))).collect::<Vec<_>>().join("&");
    for (_, v) in params.iter_mut() {
        wipe(v);
    }
    let req = http::Request {
        method: Some("POST"),
        body: Some(form.as_bytes()),
        content_type: Some("application/x-www-form-urlencoded"),
        want_error_body: true,
        allow_empty_body: true,
        ..Default::default()
    };
    with(|s| s.requests_in_flight += 1);
    let (body, status) = http::request(API_URL, &req, BODY_LIMIT, API_TIMEOUT_SECS);
    with(|s| s.requests_in_flight -= 1);
    wipe(&mut form);
    let body = body.map(|b| String::from_utf8_lossy(&b).into_owned());
    let (outcome, why, code) = classify(body.as_deref(), status, &http::last_error().unwrap_or_default());
    (outcome, why, code, if outcome == Outcome::Ok { body.unwrap_or_default() } else { String::new() })
}

fn p(k: &str, v: &str) -> (String, String) {
    (k.to_string(), v.to_string())
}

// ---------------------------------------------------------------------------
// the worker
// ---------------------------------------------------------------------------

fn do_login(name: &str, mut password: String) {
    let (mut result, mut why, code, body) =
        call(vec![p("method", "auth.getMobileSession"), p("username", name), p("password", &password)]);
    wipe(&mut password);
    let (mut key, mut name_out) = (String::new(), String::new());
    if result == Outcome::Ok {
        match (xml_tag(&body, "key"), xml_tag(&body, "name")) {
            (Some(k), Some(n)) => (key, name_out) = (k, n),
            _ => {
                why = "no session in the answer".into();
                result = Outcome::Refused;
            }
        }
    }
    let outcome = match result {
        Outcome::Ok => LoginResult::Ok,
        Outcome::Retry => LoginResult::NoReply,
        _ if code == 4 => LoginResult::WrongCredentials,
        _ => LoginResult::Refused,
    };
    let path = with(|s| s.session_path.clone());
    if outcome == LoginResult::Ok {
        save_session(&path, &key, &name_out);
        crate::log_info!("lastfm: signed in as {name_out}");
    } else {
        crate::log_err!("lastfm: sign-in failed: {why}");
    }
    with(|s| {
        s.logging_in = false;
        s.login_result = outcome;
        s.login_serial = s.login_serial.wrapping_add(1);
        if outcome == LoginResult::Ok {
            s.session_key = key.clone();
            s.user = name_out;
            s.session_expired = false;
            s.session_refusals = 0;
            s.refused = false;
            s.detail.clear();
        } else {
            s.detail = why;
        }
    });
    wipe(&mut key);
}

fn do_logout(queue: &mut Option<Queue>) {
    let path = with(|s| s.session_path.clone());
    save_session(&path, "", "");
    if let Some(q) = queue.take() {
        let _ = std::fs::remove_file(&q.path);
    }
    with(|s| {
        s.session_key.clear();
        s.user.clear();
        s.session_expired = false;
        s.refused = false;
        s.detail.clear();
        s.file_count = 0;
        s.pending.clear();
        s.now_playing_waiting = false;
    });
    crate::log_info!("lastfm: signed out");
}

/// An "invalid session key": lost after SESSION_REFUSALS_MAX in a row.
fn session_refused(why: &str) -> bool {
    let count = with(|s| {
        s.session_refusals += 1;
        s.session_refusals
    });
    if count < SESSION_REFUSALS_MAX {
        crate::log_err!("lastfm: the session was refused ({why}), {count} of {SESSION_REFUSALS_MAX}; keeping it for now");
        return false;
    }
    crate::log_err!("lastfm: the session was refused ({why}); sign in again");
    let (path, name) = with(|s| {
        s.session_key.clear();
        s.session_expired = true;
        s.session_refusals = 0;
        (s.session_path.clone(), s.user.clone())
    });
    save_session(&path, "", &name);
    true
}

/// Plays whose time is known to the card; a play before the clock was set
/// gets its time counted back on CLOCK_BOOTTIME.
fn flush_pending(queue: &Option<Queue>, name: &str) {
    let (valid, now_real, now_boot) = (clock_valid(), now_secs(), boot_seconds());
    let (ready, room) = with(|s| {
        for p in s.pending.iter_mut().filter(|p| p.when == 0) {
            if valid {
                p.when = now_real - (now_boot - p.boot_start) as i64;
            }
        }
        (s.pending.iter().filter(|p| p.when != 0).cloned().collect::<Vec<_>>(), QUEUE_MAX.saturating_sub(s.file_count))
    });
    let Some(q) = queue else { return };
    if ready.is_empty() {
        return;
    }
    let kept = ready.len().min(room);
    if kept < ready.len() {
        crate::log_err!("lastfm: the queue is full; {} plays not kept", ready.len() - kept);
    }
    if kept > 0 && !q.append(&ready[..kept], name) {
        return; // still pending, for the next pass
    }
    with(|s| {
        s.file_count += kept;
        s.pending.retain(|p| p.when == 0);
    });
}

fn send_now_playing(track: &Play, sk: &str) {
    let mut params = vec![p("method", "track.updateNowPlaying"), p("sk", sk), p("artist", &track.artist), p("track", &track.title)];
    if !track.album.is_empty() {
        params.push(p("album", &track.album));
    }
    if track.duration > 0 {
        params.push(p("duration", &track.duration.to_string()));
    }
    let (result, why, ..) = call(params);
    // A refused session is left to the scrobbles to count.
    if result == Outcome::Ok {
        with(|s| s.session_refusals = 0);
    } else {
        crate::log_err!("lastfm: now playing not sent: {why}");
    }
}

fn batch_params(plays: &[Play], sk: &str) -> Vec<(String, String)> {
    let mut params = vec![p("method", "track.scrobble"), p("sk", sk)];
    for (i, pl) in plays.iter().enumerate() {
        params.push((format!("artist[{i}]"), pl.artist.clone()));
        params.push((format!("track[{i}]"), pl.title.clone()));
        params.push((format!("timestamp[{i}]"), pl.when.to_string()));
        if !pl.album.is_empty() {
            params.push((format!("album[{i}]"), pl.album.clone()));
        }
        if pl.duration > 0 {
            params.push((format!("duration[{i}]"), pl.duration.to_string()));
        }
    }
    params
}

struct Sender {
    batch: usize,
    backoff: f64,
    retry_at: f64,
    was_online: bool,
}

impl Sender {
    fn back_off(&mut self) {
        self.retry_at = boot_seconds() + self.backoff;
        self.backoff = (self.backoff * 2.0).min(RETRY_MAX_SECS);
    }
}

/// One batch off the queue, and what to do after it.
fn send_queue(sender: &mut Sender, q: &Queue, sk: &str) {
    let (plays, lines) = q.read_head(sender.batch);
    let (result, why) = if plays.is_empty() {
        (Outcome::Ok, String::new())
    } else {
        let (r, w, ..) = call(batch_params(&plays, sk));
        if r == Outcome::Ok {
            crate::log_info!("lastfm: {} scrobbles sent", plays.len());
        }
        (r, w)
    };
    let mut drop = false;
    match result {
        Outcome::Ok => {
            drop = true;
            sender.backoff = RETRY_FIRST_SECS;
            with(|s| {
                s.session_refusals = 0;
                s.refused = false;
                s.detail.clear();
            });
        }
        // One play is the problem: one at a time until it is the one, then let go.
        Outcome::BadRequest if sender.batch > 1 => sender.batch = 1,
        Outcome::BadRequest => {
            crate::log_err!("lastfm: a queued play was refused ({why}); dropping it");
            drop = true;
        }
        Outcome::Session => {
            if !session_refused(&why) {
                sender.back_off();
            }
        }
        Outcome::Refused => {
            crate::log_err!("lastfm: scrobbles refused: {why}");
            with(|s| {
                s.refused = true;
                s.detail = why.clone();
            });
            sender.retry_at = boot_seconds() + RETRY_MAX_SECS;
        }
        Outcome::Retry => {
            crate::log_err!("lastfm: scrobbles not sent ({why}); again in {:.0} s", sender.backoff);
            sender.back_off();
        }
    }
    let empty = with(|s| {
        if lines == 0 {
            s.file_count = 0;
        } else if drop {
            s.file_count = s.file_count.saturating_sub(lines);
        }
        s.file_count == 0
    });
    if empty {
        sender.batch = BATCH_MAX;
    }
    if drop && lines > 0 {
        q.drop_head(lines);
    }
}

fn worker() {
    let mut sender = Sender { batch: BATCH_MAX, backoff: RETRY_FIRST_SECS, retry_at: 0.0, was_online: false };
    let mut queue: Option<Queue> = None;
    loop {
        let (out, login) = with(|s| {
            let login = s.login_requested.then(|| (s.login_user.clone(), std::mem::take(&mut s.login_password)));
            let out = s.logout_requested;
            s.logout_requested = false;
            s.login_requested = false;
            (out, login)
        });
        if out {
            do_logout(&mut queue);
        }
        if let Some((name, password)) = login {
            do_login(&name, password);
            queue = None; // checked again against the account now signed in
            sender.retry_at = 0.0;
            sender.backoff = RETRY_FIRST_SECS;
        }
        let (active, is_counting, sk, account) =
            with(|s| (s.enabled && !s.session_key.is_empty(), counting(s), s.session_key.clone(), s.user.clone()));
        let mut up = false;
        if is_counting {
            // The card comes and goes.
            if !card_writable() {
                if queue.take().is_some() {
                    with(|s| s.file_count = 0);
                }
            } else if queue.is_none() {
                queue = Queue::attach(&account);
            }
            flush_pending(&queue, &account);
        }
        if active {
            up = online();
            if up && !sender.was_online {
                sender.retry_at = 0.0;
                sender.backoff = RETRY_FIRST_SECS;
            }
            sender.was_online = up;
            if up && boot_seconds() >= sender.retry_at {
                // "Now playing" once per track, for the track still playing.
                let (announce, queued) = with(|s| {
                    let a = if s.now_playing_waiting {
                        s.now_playing_waiting = false;
                        (s.now_playing_generation == s.current_generation && s.current_playing).then(|| s.now_playing.clone())
                    } else {
                        None
                    };
                    (a, s.file_count > 0)
                });
                if let Some(track) = announce {
                    send_now_playing(&track, &sk);
                }
                if queued {
                    if let Some(q) = &queue {
                        send_queue(&mut sender, q, &sk);
                    }
                }
            }
        }
        // Asleep until there is work; polling while something waits.
        let mut g = st();
        let s = g.get_or_insert_with(Shared::default);
        let active = s.enabled && !s.session_key.is_empty();
        let more_now = active && up && s.file_count > 0 && boot_seconds() >= sender.retry_at;
        let waiting = (counting(s) && (queue.is_none() || !s.pending.is_empty())) || (active && (s.file_count > 0 || s.now_playing_waiting));
        if !s.logout_requested && !s.login_requested && !more_now {
            if waiting {
                drop(WAKE.wait_timeout(g, Duration::from_secs(WAIT_POLL_SECS)));
            } else {
                drop(WAKE.wait(g));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// public
// ---------------------------------------------------------------------------

pub fn init() {
    if STARTED.load(Relaxed) {
        return;
    }
    let path = session_path();
    let (key, user) = load_session(&path);
    let enabled = config::main().get_bool("lastfm", "enabled", false);
    let (api_key, api_secret) = (streamkeys::lastfm_key(), streamkeys::lastfm_secret());
    with(|s| {
        s.enabled = enabled;
        s.session_expired = key.is_empty() && !user.is_empty();
        s.session_key = key;
        s.user = user;
        s.session_path = path;
        s.api_key = api_key.clone().unwrap_or_default();
        s.api_secret = api_secret.clone().unwrap_or_default();
    });
    if api_key.is_none() || api_secret.is_none() {
        crate::log_info!("lastfm: no API keys; Last.fm stays off");
        return;
    }
    if std::thread::Builder::new().name("lastfm".into()).spawn(worker).is_err() {
        crate::log_err!("lastfm: cannot start the worker");
        return;
    }
    STARTED.store(true, Relaxed);
    let (on, signed) = with(|s| (s.enabled, !s.session_key.is_empty()));
    crate::log_info!("lastfm: {}, {}", if on { "on" } else { "off" }, if signed { "signed in" } else { "signed out" });
}

pub fn available() -> bool {
    STARTED.load(Relaxed)
}

pub fn set_enabled(on: bool) {
    {
        let mut c = config::main();
        c.set_bool("lastfm", "enabled", on);
        c.save();
    }
    with(|s| s.enabled = on);
    WAKE.notify_one();
}

pub fn active() -> bool {
    available() && with(|s| counting(s))
}

/// Returns at once; the password is wiped once the request is built.
pub fn login(user: &str, password: &str) {
    if !available() || user.is_empty() || password.is_empty() {
        return;
    }
    with(|s| {
        if !s.logging_in {
            s.login_user = user.to_string();
            s.login_password = password.to_string();
            s.logging_in = true;
            s.login_requested = true;
        }
    });
    WAKE.notify_one();
}

pub fn logout() {
    if !available() {
        return;
    }
    with(|s| {
        s.logout_requested = true;
        s.session_key.clear();
        s.session_expired = false;
    });
    WAKE.notify_one();
}

pub fn status() -> Status {
    let started = available();
    with(|s| Status {
        enabled: s.enabled,
        user: if s.session_key.is_empty() { String::new() } else { s.user.clone() },
        detail: s.detail.clone(),
        queued: s.file_count + s.pending.len(),
        login_serial: s.login_serial,
        login_result: s.login_result,
        state: if !started {
            State::Unavailable
        } else if s.logging_in {
            State::SigningIn
        } else if !s.enabled {
            State::Off
        } else if s.session_expired {
            State::SessionExpired
        } else if s.session_key.is_empty() {
            State::SignedOut
        } else if s.refused {
            State::Refused
        } else {
            State::Connected
        },
    })
}

/// While a request is on the wire: Wi-Fi is not parked under it.
pub fn network_wanted() -> bool {
    with(|s| s.requests_in_flight > 0)
}

/// Last.fm's rule: 30 s or more, half its length or four minutes.
pub fn play_counts(length: f64, listened: f64) -> bool {
    length >= SCROBBLE_MIN_LENGTH && listened >= (length / 2.0).min(SCROBBLE_ENOUGH)
}

// ---------------------------------------------------------------------------
// counting plays: GUI thread
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Counter {
    file: String,
    generation: u32,
    skip: bool,
    scrobbled: bool,
    was_playing: bool,
    listened: f64,
    last_tick: f64,
    last_position: f64,
    boot_start: f64,
    real_start: i64,
    track: Play,
}

static COUNTER: Mutex<Option<Counter>> = Mutex::new(None);

impl Counter {
    fn take_tags(&mut self, now: &Playback) {
        self.track.artist = clip(now.artist);
        self.track.title = clip(now.title);
        self.track.album = clip(now.album);
    }

    fn start(&mut self, now: &Playback, t: f64) {
        self.file = now.file.to_string();
        self.generation = self.generation.wrapping_add(1);
        self.skip = now.skip;
        self.scrobbled = false;
        self.was_playing = true;
        self.listened = 0.0;
        self.last_tick = t;
        self.last_position = now.position;
        self.boot_start = t;
        self.real_start = if clock_valid() { now_secs() } else { 0 };
        self.track = Play::default();
        self.take_tags(now);
    }

    fn qualify(&mut self) {
        if self.scrobbled
            || self.skip
            || self.track.artist.is_empty()
            || self.track.title.is_empty()
            || !play_counts(self.track.duration as f64, self.listened)
        {
            return;
        }
        self.scrobbled = true;
        let mut p = self.track.clone();
        p.when = self.real_start;
        p.boot_start = self.boot_start;
        with(|s| {
            if s.pending.len() < PENDING_MAX {
                s.pending.push(p);
            }
        });
        WAKE.notify_one();
    }
}

/// About once a second from the GUI thread.
pub fn note_playback(now: &Playback) {
    let mut g = COUNTER.lock().unwrap_or_else(|e| e.into_inner());
    let c = g.get_or_insert_with(Counter::default);
    if !active() {
        c.file.clear();
        return;
    }
    let t = boot_seconds();
    let same = !c.file.is_empty() && c.file == now.file;
    // Back at the start after being well into it: played again.
    let again = same && now.position < 5.0 && now.position + 10.0 < c.last_position;
    let mut announce = false;
    if now.playing && !now.file.is_empty() && (!same || again) {
        c.start(now, t);
        announce = true;
    } else if !same {
        c.file.clear();
        return;
    } else if c.track.title.is_empty() && !now.title.is_empty() {
        c.take_tags(now); // the tags came after the file started
        announce = true;
    }
    if now.playing && c.was_playing {
        let step = t - c.last_tick;
        // A longer gap is sleep, not listening.
        if step > 0.0 && step < 5.0 {
            c.listened += step;
        }
    }
    c.was_playing = now.playing;
    c.last_tick = t;
    c.last_position = now.position;
    if now.duration > 0.0 {
        c.track.duration = (now.duration + 0.5) as i32;
    }
    let notify = with(|s| {
        s.current_generation = c.generation;
        s.current_playing = now.playing;
        let go = announce && !s.session_key.is_empty() && !c.skip && !c.track.artist.is_empty() && !c.track.title.is_empty();
        if go {
            s.now_playing = c.track.clone();
            s.now_playing_generation = c.generation;
            s.now_playing_waiting = true;
        }
        go
    });
    if notify {
        WAKE.notify_one();
    }
    c.qualify();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rule() {
        assert!(!play_counts(29.0, 29.0));
        assert!(play_counts(60.0, 30.0) && !play_counts(60.0, 29.9));
        assert!(play_counts(3600.0, 240.0));
    }

    #[test]
    fn queue_lines() {
        let p = Play { when: 1_700_000_000, duration: 200, artist: "A%B\tC".into(), title: "T\nU".into(), album: String::new(), boot_start: 0.0 };
        let line = queue_line(&p);
        assert_eq!(line, "1700000000\t200\tA%25B%09C\tT%0AU\t\n");
        assert_eq!(queue_parse(&line).unwrap(), p);
        assert!(queue_parse("5\t1\ta\tb\tc").is_none()); // before the clock was ever set
        assert!(header_is("#lastfm\tAnn\r\n", "ann"));
    }

    #[test]
    fn answers() {
        let ok = r#"<?xml version="1.0"?><lfm status="ok"><session><name>ann</name><key>k&amp;1</key></session></lfm>"#;
        assert_eq!(classify(Some(ok), 200, "").0, Outcome::Ok);
        assert_eq!(xml_tag(ok, "key").as_deref(), Some("k&1"));
        let bad = r#"<lfm status="failed"><error code="9">Invalid session key</error></lfm>"#;
        assert_eq!(classify(Some(bad), 403, ""), (Outcome::Session, "Invalid session key".into(), 9));
        assert_eq!(classify(None, 0, "timed out").0, Outcome::Retry);
        assert_eq!(form_encode("a b~"), "a%20b~");
        let sig = signature(&[p("api_key", "k"), p("method", "m")], "s");
        assert_eq!(sig, md5::md5_hex(b"api_keykmethodms"));
    }
}
