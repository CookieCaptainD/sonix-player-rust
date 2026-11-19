//! `src/system/device/clock.c`: the wall clock, kept the way the stock
//! firmware keeps it -- read the RTC, write the RTC (on the way out, and when
//! set), and ask the network (`ntpdate`) when there is one. No rate
//! correction: a rate error cannot be told apart from a user rounding to the
//! minute. A real time zone (by hand: offset + DST switch; automatic: the
//! IANA zone located by the network, as a POSIX rule) so the system holds UTC.
//! Across suspend CLOCK_REALTIME stops; CLOCK_BOOTTIME does not, and
//! resync() reconstructs the time from it.

use super::tzrules;
use crate::core::{config, json};
use std::sync::Mutex;

/// Earlier than this nothing ever set the clock (2025-01-01 UTC).
const PLAUSIBLE_FROM: i64 = 1_735_689_600;
const RTC_DEVICES: [&str; 3] = ["/dev/rtc0", "/dev/rtc", "/dev/misc/rtc"];
const NTPDATE_BIN: &str = "/usr/bin/ntpdate";
const NTP_MIN_INTERVAL_SECONDS: i64 = 1800;
/// No real time zone is further out.
const TZ_MAX_OFFSET_MINUTES: i64 = 14 * 60;
const DST_MINUTES: i32 = 60;
/// A second either way is the reading, not drift.
const RESYNC_THRESHOLD_SECONDS: i64 = 2;
/// Below this a rewrite of last_seen buys nothing but flash wear.
const REMEMBER_MIN_STEP_SECONDS: i64 = 300;

struct Clock {
    /// By hand; None until chosen.
    offset: Option<i32>,
    dst: bool,
    /// The zone the network located ([clock] zone / zone_rule).
    zone_name: String,
    zone_rule: String,
    auto_on: bool,
    set: bool,
    /// The last instant the wall clock was known right, and CLOCK_BOOTTIME then.
    ref_wall: i64,
    ref_boot: i64,
    last_written: i64,
    use_24h: Option<bool>,
}

static CLOCK: Mutex<Clock> = Mutex::new(Clock {
    offset: None,
    dst: false,
    zone_name: String::new(),
    zone_rule: String::new(),
    auto_on: true,
    set: false,
    ref_wall: 0,
    ref_boot: 0,
    last_written: 0,
    use_24h: None,
});

fn clock() -> std::sync::MutexGuard<'static, Clock> {
    CLOCK.lock().unwrap_or_else(|e| e.into_inner())
}

impl Clock {
    fn zone_active(&self) -> bool {
        self.auto_on && !self.zone_rule.is_empty()
    }

    fn effective(&self) -> i32 {
        self.offset.unwrap_or(0) + if self.dst { DST_MINUTES } else { 0 }
    }

    /// TZ as the mode says; with neither known it is left alone.
    fn refresh_tz(&self) {
        if self.zone_active() {
            set_tz(&self.zone_rule);
            crate::log_info!("clock: time zone {} (TZ={})", self.zone_name, self.zone_rule);
        } else if self.offset.is_some() {
            apply_offset(self.effective());
        }
    }
}

/// The POSIX sign is reversed: "UTC-2" is two hours east. Flipped once, here.
pub fn posix_tz(minutes: i32) -> String {
    let posix = -minutes;
    let sign = if posix < 0 { '-' } else { '+' };
    let a = posix.abs();
    format!("UTC{sign}{}:{:02}", a / 60, a % 60)
}

fn apply_offset(minutes: i32) {
    let tz = posix_tz(minutes);
    set_tz(&tz);
    crate::log_info!(
        "clock: time zone UTC{}{}:{:02} (TZ={tz})",
        if minutes < 0 { '-' } else { '+' },
        minutes.abs() / 60,
        minutes.abs() % 60
    );
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

// ---------------------------------------------------------------------------
// libc: TZ, local time, the system clock, the RTC
// ---------------------------------------------------------------------------

#[cfg(unix)]
mod sys {
    extern "C" {
        fn tzset();
    }

    pub fn set_tz(rule: &str) {
        std::env::set_var("TZ", rule);
        unsafe { tzset() };
    }

    /// The offset the C library applies at `when`, in minutes.
    pub fn offset_at(when: i64) -> i32 {
        let t = when as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe { libc::localtime_r(&t, &mut tm) };
        (tm.tm_gmtoff / 60) as i32
    }

    /// (year since 1900) of `when` in UTC.
    pub fn utc_year(when: i64) -> i32 {
        let t = when as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe { libc::gmtime_r(&t, &mut tm) };
        tm.tm_year
    }

    pub fn timegm(year: i32, mon: i32, mday: i32, hour: i32, min: i32, sec: i32) -> i64 {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        (tm.tm_year, tm.tm_mon, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec) = (year, mon, mday, hour, min, sec);
        unsafe { libc::timegm(&mut tm) as i64 }
    }

    /// A local date and time, DST worked out by the C library.
    pub fn mktime_local(year: i32, month: i32, day: i32, hour: i32, minute: i32) -> Option<i64> {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        (tm.tm_year, tm.tm_mon, tm.tm_mday, tm.tm_hour, tm.tm_min) = (year - 1900, month - 1, day, hour, minute);
        tm.tm_isdst = -1;
        let t = unsafe { libc::mktime(&mut tm) };
        (t != -1).then_some(t as i64)
    }

    pub fn settimeofday(when: i64) -> bool {
        let tv = libc::timeval { tv_sec: when as libc::time_t, tv_usec: 0 };
        unsafe { libc::settimeofday(&tv, std::ptr::null()) == 0 }
    }

    pub fn boottime() -> i64 {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) } == 0
            || unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } == 0
        {
            ts.tv_sec as i64
        } else {
            0
        }
    }

    /// linux/rtc.h's struct rtc_time.
    #[repr(C)]
    #[derive(Default)]
    pub struct RtcTime {
        pub sec: i32,
        pub min: i32,
        pub hour: i32,
        pub mday: i32,
        pub mon: i32,
        pub year: i32,
        pub wday: i32,
        pub yday: i32,
        pub isdst: i32,
    }

    // _IOR/_IOW('p', 9/10, struct rtc_time): MIPS encodes the direction in
    // three bits from bit 29, with read and write the other way round.
    #[cfg(target_arch = "mips")]
    const RTC_RD_TIME: u32 = 0x4024_7009;
    #[cfg(target_arch = "mips")]
    const RTC_SET_TIME: u32 = 0x8024_700a;
    #[cfg(not(target_arch = "mips"))]
    const RTC_RD_TIME: u32 = 0x8024_7009;
    #[cfg(not(target_arch = "mips"))]
    const RTC_SET_TIME: u32 = 0x4024_700a;

    pub fn rtc(path: &str, rtc: &mut RtcTime, write: bool) -> bool {
        use std::os::fd::AsRawFd;
        let f = if write {
            std::fs::OpenOptions::new().write(true).open(path)
        } else {
            std::fs::File::open(path)
        };
        let Ok(f) = f else { return false };
        let req = if write { RTC_SET_TIME } else { RTC_RD_TIME };
        unsafe { libc::ioctl(f.as_raw_fd(), req as _, rtc as *mut RtcTime) == 0 }
    }
}

#[cfg(not(unix))]
mod sys {
    pub fn set_tz(_: &str) {}
    pub fn offset_at(_: i64) -> i32 {
        0
    }
    pub fn utc_year(when: i64) -> i32 {
        (when / 31_556_952) as i32 + 70
    }
    pub fn timegm(year: i32, mon: i32, mday: i32, hour: i32, min: i32, sec: i32) -> i64 {
        // Days from civil (proleptic Gregorian).
        let (y, m) = (year as i64 + 1900, mon as i64 + 1);
        let y = if m <= 2 { y - 1 } else { y };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + mday as i64 - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        let days = era * 146097 + doe - 719468;
        days * 86400 + hour as i64 * 3600 + min as i64 * 60 + sec as i64
    }
    pub fn mktime_local(year: i32, month: i32, day: i32, hour: i32, minute: i32) -> Option<i64> {
        Some(timegm(year - 1900, month - 1, day, hour, minute, 0))
    }
    pub fn settimeofday(_: i64) -> bool {
        false
    }
    pub fn boottime() -> i64 {
        0
    }
    #[derive(Default)]
    pub struct RtcTime {
        pub sec: i32,
        pub min: i32,
        pub hour: i32,
        pub mday: i32,
        pub mon: i32,
        pub year: i32,
    }
    pub fn rtc(_: &str, _: &mut RtcTime, _: bool) -> bool {
        false
    }
}

use sys::set_tz;

/// The located zone's standard time: the lower of its January and July
/// offsets, right on both sides of the equator (and for Europe/Dublin).
fn zone_standard_minutes() -> i32 {
    let year = sys::utc_year(now());
    let january = sys::offset_at(sys::timegm(year, 0, 1, 12, 0, 0));
    let july = sys::offset_at(sys::timegm(year, 6, 1, 12, 0, 0));
    january.min(july)
}

fn mark_reference(c: &mut Clock, wall: i64) {
    c.ref_wall = wall;
    c.ref_boot = sys::boottime();
}

/// A UTC time into the RTC; failing only means it will not survive a power-off.
fn write_rtc(when: i64) -> bool {
    let year = sys::utc_year(when);
    let (mon, mday, hour, min, sec) = utc_parts(when);
    let mut rtc = sys::RtcTime { sec, min, hour, mday, mon, year, ..Default::default() };
    for dev in RTC_DEVICES {
        if sys::rtc(dev, &mut rtc, true) {
            crate::log_info!("clock: written through to {dev}");
            let mut c = config::main();
            c.set_int("clock", "last_seen", when);
            c.save();
            return true;
        }
    }
    crate::log_err!("clock: no writable RTC; the time will be lost when the device powers off");
    false
}

/// (month 0-11, day, hour, minute, second) of `when` in UTC.
fn utc_parts(when: i64) -> (i32, i32, i32, i32, i32) {
    let days = when.div_euclid(86400);
    let secs = when.rem_euclid(86400);
    // Civil from days (proleptic Gregorian).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    ((m - 1) as i32, d as i32, (secs / 3600) as i32, (secs % 3600 / 60) as i32, (secs % 60) as i32)
}

/// The RTC back, read as UTC; 0 without a readable, plausible one.
fn read_rtc() -> i64 {
    for dev in RTC_DEVICES {
        let mut r = sys::RtcTime::default();
        if sys::rtc(dev, &mut r, false) {
            let when = sys::timegm(r.year, r.mon, r.mday, r.hour, r.min, r.sec);
            if when >= PLAUSIBLE_FROM {
                return when;
            }
        }
    }
    0
}

// ---------------------------------------------------------------------------
// The time zone
// ---------------------------------------------------------------------------

pub fn utc_offset_known() -> bool {
    let c = clock();
    c.zone_active() || c.offset.is_some()
}

/// The standard time of the zone in use, daylight saving left out (the list
/// compares against it to know which row to tick).
pub fn utc_offset_minutes() -> i32 {
    let c = clock();
    if c.zone_active() {
        drop(c);
        return zone_standard_minutes();
    }
    c.offset.unwrap_or(0)
}

pub fn dst_enabled() -> bool {
    let c = clock();
    if c.zone_active() {
        drop(c);
        return sys::offset_at(now()) > zone_standard_minutes();
    }
    c.dst
}

/// One hour on top of the chosen zone, kept apart from it.
pub fn set_dst(on: bool) {
    let mut c = clock();
    if c.dst == on {
        return;
    }
    c.dst = on;
    {
        let mut cfg = config::main();
        cfg.set_int("clock", "dst", on as i64);
        cfg.save();
    }
    if !c.zone_active() && c.offset.is_some() {
        apply_offset(c.effective());
    }
}

pub fn set_utc_offset_minutes(minutes: i32) {
    if (minutes as i64).abs() > TZ_MAX_OFFSET_MINUTES {
        return;
    }
    let mut c = clock();
    c.offset = Some(minutes);
    if !c.zone_active() {
        apply_offset(c.effective());
    }
    let mut cfg = config::main();
    cfg.set_int("clock", "utc_offset_minutes", minutes as i64);
    cfg.save();
}

pub fn zone_automatic() -> bool {
    clock().zone_active()
}

pub fn zone_name() -> String {
    let c = clock();
    if c.zone_active() {
        c.zone_name.clone()
    } else {
        String::new()
    }
}

pub fn is_set() -> bool {
    clock().set
}

// ---------------------------------------------------------------------------
// Asking the network
// ---------------------------------------------------------------------------

/// The HTTP GET of the unported net module: the body, or None.
pub type HttpGet = fn(&str) -> Option<String>;

struct Ntp {
    running: bool,
    last_attempt: i64,
    finished: u32,
    last_ok: bool,
    /// A zone located by the worker, for poll() on the interface thread
    /// (setenv and tzset are not for two threads at once).
    pending: Option<(String, String)>,
    http_get: Option<HttpGet>,
    change_hook: Option<fn()>,
}

static NTP: Mutex<Ntp> = Mutex::new(Ntp {
    running: false,
    last_attempt: 0,
    finished: 0,
    last_ok: false,
    pending: None,
    http_get: None,
    change_hook: None,
});

fn ntp() -> std::sync::MutexGuard<'static, Ntp> {
    NTP.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn set_http_get(get: Option<HttpGet>) {
    ntp().http_get = get;
}

/// Called from an attempt's thread each time it learns something.
pub fn set_change_hook(hook: Option<fn()>) {
    ntp().change_hook = hook;
}

fn notify_change() {
    if let Some(h) = ntp().change_hook {
        h();
    }
}

pub fn auto_enabled() -> bool {
    clock().auto_on
}

/// Leaving automatic, the zone becomes the hand-set one as it stands, so the
/// clock does not jump.
pub fn set_auto(on: bool) {
    let mut c = clock();
    if on == c.auto_on {
        return;
    }
    let mut cfg = config::main();
    if !on && c.zone_active() {
        let std = zone_standard_minutes();
        c.offset = Some(std);
        c.dst = sys::offset_at(now()) > std;
        cfg.set_int("clock", "utc_offset_minutes", std as i64);
        cfg.set_int("clock", "dst", c.dst as i64);
    }
    c.auto_on = on;
    cfg.set_bool("clock", "automatic", on);
    cfg.save();
    drop(cfg);
    c.refresh_tz();
}

/// The IANA zone from the public address: two keyless services, plain HTTP
/// first (a TLS handshake is slow on this CPU).
pub fn zone_from_reply(body: &str) -> Option<String> {
    let doc = json::Doc::parse(body)?;
    doc.obj_str(doc.root(), "timezone").filter(|z| !z.is_empty())
}

fn zone_locate() -> Option<String> {
    let get = ntp().http_get?;
    ["http://ip-api.com/json/?fields=status,timezone", "https://get.geojs.io/v1/ip/geo.json"]
        .iter()
        .find_map(|url| get(url).and_then(|b| zone_from_reply(&b)))
}

fn zone_worker() {
    let Some(zone) = zone_locate() else {
        crate::log_info!("clock: no answer about the time zone");
        return;
    };
    let rule = tzrules::lookup(&zone);
    crate::log_info!(
        "clock: the network places the device in {zone}{}",
        if rule.is_some() { "" } else { ", a zone with no known rule" }
    );
    if let Some(rule) = rule {
        ntp().pending = Some((zone, rule.to_string()));
        notify_change();
    }
}

fn ntp_worker() {
    let zone = auto_enabled().then(|| std::thread::spawn(zone_worker));
    let before = now();
    // The firmware's own binary and servers; two samples of two seconds each
    // at most (time.windows.com often does not answer).
    let rc = std::process::Command::new(NTPDATE_BIN)
        .args(["-p", "2", "-t", "2", "0.pool.ntp.org", "time.windows.com"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    let after = now();
    let ok = rc.as_ref().is_ok_and(|s| s.success()) && after >= PLAUSIBLE_FROM;
    if ok {
        crate::log_info!("clock: ntpdate agreed with the network ({:+} s)", after - before);
        // The RTC carries it across the next power-off.
        write_rtc(after);
        let mut c = clock();
        mark_reference(&mut c, after);
        c.set = true;
        drop(c);
        let mut cfg = config::main();
        cfg.set_bool("clock", "configured", true);
        cfg.save();
        drop(cfg);
        notify_change();
    } else {
        crate::log_info!("clock: ntpdate did not answer ({})", rc.map_or(-1, |s| s.code().unwrap_or(-1)));
    }
    if let Some(z) = zone {
        let _ = z.join();
    }
    {
        let mut n = ntp();
        n.running = false;
        n.last_ok = ok;
        n.finished += 1;
    }
    notify_change();
}

/// Starts an attempt unless one runs or (without `force`) one was made in
/// the last half hour; whether one is running now.
fn network_sync_start(force: bool) -> bool {
    if !std::path::Path::new(NTPDATE_BIN).exists() {
        return false; // not this firmware
    }
    let t = now();
    {
        let mut n = ntp();
        if n.running || (!force && n.last_attempt != 0 && t - n.last_attempt < NTP_MIN_INTERVAL_SECONDS) {
            return n.running;
        }
        n.running = true;
        n.last_attempt = t;
    }
    if std::thread::Builder::new().name("ntp".into()).spawn(ntp_worker).is_err() {
        ntp().running = false;
        return false;
    }
    true
}

/// On every Wi-Fi association; rate-limited; nothing when manual.
pub fn network_sync() {
    if auto_enabled() {
        network_sync_start(false);
    }
}

pub fn network_sync_now() -> bool {
    network_sync_start(true)
}

/// (attempts ended, one running, the last one's outcome).
pub fn network_sync_result() -> (u32, bool, bool) {
    let n = ntp();
    (n.finished, n.running, n.last_ok)
}

/// Installs a located zone, on the interface thread; true when the local
/// time may have moved.
pub fn poll() -> bool {
    let Some((zone, rule)) = ntp().pending.take() else { return false };
    let mut c = clock();
    if zone == c.zone_name && rule == c.zone_rule {
        return false;
    }
    c.zone_name = zone;
    c.zone_rule = rule;
    {
        let mut cfg = config::main();
        cfg.set("clock", "zone", &c.zone_name);
        cfg.set("clock", "zone_rule", &c.zone_rule);
        cfg.save();
    }
    if !c.auto_on {
        return false; // kept for when the clock is automatic again
    }
    c.refresh_tz();
    true
}

/// Puts the system clock back where it belongs after a suspend: from
/// CLOCK_BOOTTIME since the last known-good instant (deliberately not the
/// RTC, which may run fast), the RTC only without a reference.
pub fn resync() -> bool {
    let mut c = clock();
    if !c.set {
        return false;
    }
    let t = now();
    let mut truth = 0;
    if c.ref_wall != 0 {
        let boot = sys::boottime();
        if boot > c.ref_boot {
            truth = c.ref_wall + (boot - c.ref_boot);
        }
    }
    if truth == 0 {
        truth = read_rtc();
    }
    if truth == 0 {
        return false;
    }
    let behind = truth - t;
    if behind.abs() < RESYNC_THRESHOLD_SECONDS {
        mark_reference(&mut c, t);
        return false;
    }
    if !sys::settimeofday(truth) {
        crate::log_err!("clock: settimeofday (resync): {}", std::io::Error::last_os_error());
        return false;
    }
    crate::log_info!("clock: resynced by {behind:+} s (time the system clock did not count)");
    mark_reference(&mut c, truth);
    true
}

/// Once at startup, after the config: the time zone first, then the latest
/// plausible of the system clock, the RTC and the last time written down.
pub fn init() {
    let (saved_offset, dst, auto_on, zone, zone_rule, configured, drift) = {
        let cfg = config::main();
        (
            cfg.get("clock", "utc_offset_minutes").and_then(|v| v.trim().parse::<i64>().ok()),
            cfg.get_bool("clock", "dst", false),
            cfg.get_bool("clock", "automatic", true),
            cfg.get_or("clock", "zone", "").to_string(),
            cfg.get_or("clock", "zone_rule", "").to_string(),
            cfg.get_bool("clock", "configured", false),
            cfg.get_int("clock", "rtc_drift_ppm", 0),
        )
    };
    let mut c = clock();
    if let Some(o) = saved_offset.filter(|o| o.abs() <= TZ_MAX_OFFSET_MINUTES) {
        c.offset = Some(o as i32);
        c.dst = dst;
    }
    c.auto_on = auto_on;
    // The rule as this build knows it (maybe newer than the one written down).
    c.zone_rule = match tzrules::lookup(&zone) {
        Some(r) => r.to_string(),
        None if !zone.is_empty() => zone_rule,
        None => String::new(),
    };
    c.zone_name = zone;
    if c.zone_active() || c.offset.is_some() {
        c.refresh_tz();
    } else {
        crate::log_info!("clock: time zone not chosen yet (Settings > Date and time > Time zone)");
    }
    c.set = configured;

    // Older builds applied a learned "drift" that made the clock run fast.
    if drift != 0 {
        crate::log_info!("clock: dropping the stored drift correction; it was making the clock run fast");
        let mut cfg = config::main();
        cfg.set_int("clock", "rtc_drift_ppm", 0);
        cfg.set_int("clock", "rtc_written", 0);
        cfg.save();
    }

    let system_now = now();
    let rtc_now = read_rtc();
    let remembered = config::main().get_int("clock", "last_seen", 0);
    crate::log_info!("clock: at boot system={system_now} rtc={rtc_now} remembered={remembered}");
    let (mut best, source) = [(system_now, "system clock"), (rtc_now, "RTC"), (remembered, "the last time seen")]
        .into_iter()
        .fold((i64::MIN, ""), |acc, x| if x.0 > acc.0 { x } else { acc });
    if best < PLAUSIBLE_FROM {
        c.set = false; // nothing to go on: ask the user
        return;
    }
    if best > system_now + RESYNC_THRESHOLD_SECONDS {
        if sys::settimeofday(best) {
            crate::log_info!("clock: started from {source} ({:+} s on the system clock)", best - system_now);
        } else {
            crate::log_err!("clock: could not set the system clock from {source}");
            best = system_now;
        }
    }
    mark_reference(&mut c, best);
}

/// A user-chosen local date and time: system clock, RTC, and the config's
/// note that the clock is now trustworthy. False without root.
pub fn set(year: i32, month: i32, day: i32, hour: i32, minute: i32) -> bool {
    let Some(when) = sys::mktime_local(year, month, day, hour, minute) else {
        crate::log_err!("clock: {year:04}-{month:02}-{day:02} {hour:02}:{minute:02} is not a valid time");
        return false;
    };
    if !sys::settimeofday(when) {
        crate::log_err!("clock: settimeofday: {}", std::io::Error::last_os_error());
        return false;
    }
    write_rtc(when);
    {
        let mut c = clock();
        mark_reference(&mut c, when);
        c.set = true;
    }
    let mut cfg = config::main();
    cfg.set_bool("clock", "configured", true);
    cfg.set_int("clock", "last_seen", when);
    cfg.save();
    crate::log_info!("clock: set to {year:04}-{month:02}-{day:02} {hour:02}:{minute:02}");
    true
}

/// The RTC written on the way out, as the stock player's `hwclock -w --utc`.
pub fn shutdown() {
    if !is_set() {
        return;
    }
    let t = now();
    if t < PLAUSIBLE_FROM {
        return;
    }
    crate::log_info!("clock: writing {t} through to the RTC before shutdown");
    if !write_rtc(t) {
        let mut cfg = config::main();
        cfg.set_int("clock", "last_seen", t);
        cfg.save();
    }
}

/// The current time into the config, for a device without a working RTC;
/// only when it has moved five minutes (each save rewrites the file on UBIFS).
pub fn remember() {
    let mut c = clock();
    if !c.set {
        return;
    }
    let t = now();
    if t < PLAUSIBLE_FROM || (c.last_written != 0 && t - c.last_written < REMEMBER_MIN_STEP_SECONDS) {
        return;
    }
    c.last_written = t;
    drop(c);
    let mut cfg = config::main();
    cfg.set_int("clock", "last_seen", t);
    cfg.save();
}

// ---------------------------------------------------------------------------
// 12 or 24 hour, cached: the status bar asks every second.
// ---------------------------------------------------------------------------

pub fn use_24h() -> bool {
    let mut c = clock();
    *c.use_24h.get_or_insert_with(|| config::main().get_bool("ui", "clock_24h", true))
}

pub fn set_use_24h(on: bool) {
    clock().use_24h = Some(on);
    let mut cfg = config::main();
    cfg.set_bool("ui", "clock_24h", on);
    cfg.save();
}

/// ("2:05", "PM") or ("14:05", ""): midnight and noon both read 12, and no
/// 12-hour clock pads the hour.
pub fn format_hm_parts_with(h24: bool, hour: i32, minute: i32) -> (String, &'static str) {
    if h24 {
        return (format!("{hour:02}:{minute:02}"), "");
    }
    let shown = match hour % 12 {
        0 => 12,
        h => h,
    };
    (format!("{shown}:{minute:02}"), if hour < 12 { "AM" } else { "PM" })
}

pub fn format_hm_parts(hour: i32, minute: i32) -> (String, &'static str) {
    format_hm_parts_with(use_24h(), hour, minute)
}

pub fn format_hm(hour: i32, minute: i32) -> String {
    match format_hm_parts(hour, minute) {
        (t, "") => t,
        (t, s) => format!("{t} {s}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_and_rules() {
        assert_eq!(posix_tz(120), "UTC-2:00");
        assert_eq!(posix_tz(-330), "UTC+5:30");
        assert_eq!(format_hm_parts_with(false, 0, 5), ("12:05".into(), "AM"));
        assert_eq!(format_hm_parts_with(false, 14, 5), ("2:05".into(), "PM"));
        assert_eq!(format_hm_parts_with(true, 9, 7), ("09:07".into(), ""));
        assert_eq!(zone_from_reply(r#"{"status":"success","timezone":"Europe/Rome"}"#).as_deref(), Some("Europe/Rome"));
        assert_eq!(zone_from_reply(r#"{"status":"fail"}"#), None);
    }

    #[test]
    fn utc_breakdown() {
        // 2026-11-19 14:16:05 UTC
        let t = sys::timegm(126, 10, 19, 14, 16, 5);
        assert_eq!(t, 1_795_097_765);
        assert_eq!(utc_parts(t), (10, 19, 14, 16, 5));
        assert_eq!(sys::utc_year(t), 126);
    }
}
