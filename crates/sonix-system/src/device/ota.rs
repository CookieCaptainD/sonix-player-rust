//! `src/system/device/ota.c`: the update over the network -- the newest
//! stable GitHub release above the installed version that carries this
//! model's .upt, downloaded to the card under the name `firmware` looks for.
//! Both steps on a worker, one at a time; the interface polls. The network
//! (HTTP, the Wi-Fi state) comes in through the `Net` trait until net is
//! ported.

use super::{firmware, sysinfo};
use crate::core::{json, sha256::Sha256};
use std::sync::{Arc, Mutex};

const DEFAULT_REPO: &str = "Jepl4r/sonix-player";
const API_HEADERS: &str = "Accept: application/vnd.github+json\r\nX-GitHub-Api-Version: 2022-11-28\r\n";
const LIST_LIMIT: usize = 1536 * 1024;
const LIST_TIMEOUT_SECS: u32 = 20;
const DOWNLOAD_TIMEOUT_SECS: u32 = 30;
/// Room left on the card beyond the file itself.
const SPACE_MARGIN: u64 = 8 * 1024 * 1024;
/// The longest description kept.
pub const NOTES_MAX: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    Checking,
    Downloading,
    /// result() says how.
    Finished,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    UpToDate,
    NoNetwork,
    NoModel,
    CheckFailed,
    NoCard,
    NoSpace,
    DownloadFailed,
    /// Arrived whole but size or SHA-256 do not match.
    Corrupt,
    Cancelled,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    /// The title, the tag when it has none.
    pub name: String,
    /// Markdown as written, cut at NOTES_MAX.
    pub notes: String,
    pub size: i64,
    pub url: String,
    /// From the asset's digest; "" when GitHub gives none.
    pub sha256: String,
}

/// An open download.
pub trait Stream: Send {
    /// -1 when the server did not say.
    fn content_length(&self) -> i64;
    /// Bytes read, 0 or less at the end or on an error.
    fn read(&mut self, buf: &mut [u8]) -> isize;
    /// Something that makes a blocked read() return (http_stream_wake).
    fn waker(&self) -> Arc<dyn Fn() + Send + Sync>;
}

/// What ota.c takes from net/http.c and net/wifi.c.
pub trait Net: Send + Sync {
    fn connected(&self) -> bool;
    /// The body, or (status, why) on failure.
    fn get(&self, url: &str, headers: &str, limit: usize, timeout_secs: u32) -> Result<String, (i32, String)>;
    fn open(&self, url: &str, timeout_secs: u32) -> Result<Box<dyn Stream>, String>;
}

static NET: Mutex<Option<Arc<dyn Net>>> = Mutex::new(None);

pub fn set_net(net: Option<Arc<dyn Net>>) {
    *NET.lock().unwrap_or_else(|e| e.into_inner()) = net;
}

struct Shared {
    state: State,
    result: Outcome,
    done: i64,
    total: i64,
    cancel: bool,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
    release: Option<Release>,
    repo: String,
    stem: String,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared {
    state: State::Idle,
    result: Outcome::Ok,
    done: 0,
    total: 0,
    cancel: false,
    waker: None,
    release: None,
    repo: String::new(),
    stem: String::new(),
});

fn shared() -> std::sync::MutexGuard<'static, Shared> {
    SHARED.lock().unwrap_or_else(|e| e.into_inner())
}

fn begin(next: State) -> bool {
    let mut s = shared();
    let ok = matches!(s.state, State::Idle | State::Finished);
    if ok {
        s.state = next;
        s.cancel = false;
        s.done = 0;
        s.total = 0;
    }
    ok
}

fn finish(r: Outcome) {
    let mut s = shared();
    s.result = if s.cancel && r != Outcome::Ok { Outcome::Cancelled } else { r };
    s.state = State::Finished;
    s.waker = None;
}

fn cancelled() -> bool {
    shared().cancel
}

/// The running step ends in Finished/Cancelled unless it already finished.
pub fn cancel() {
    let mut s = shared();
    if matches!(s.state, State::Checking | State::Downloading) {
        s.cancel = true;
        if let Some(w) = s.waker.clone() {
            drop(s);
            w();
        }
    }
}

pub fn state() -> State {
    shared().state
}

pub fn result() -> Outcome {
    shared().result
}

/// Back to Idle once the interface has read a finished result.
pub fn acknowledge() {
    let mut s = shared();
    if s.state == State::Finished {
        s.state = State::Idle;
    }
}

/// power keeps the device and the radio awake for it.
pub fn busy() -> bool {
    matches!(state(), State::Checking | State::Downloading)
}

/// (bytes written, bytes expected).
pub fn progress() -> (i64, i64) {
    let s = shared();
    (s.done, s.total)
}

pub fn release() -> Option<Release> {
    shared().release.clone()
}

pub fn installed_version() -> String {
    sysinfo::versions().os_version
}

/// Parsed OTA version: up to four numeric parts and an optional prerelease mark.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OtaVersion {
    pub parts: [i64; 4],
    /// A `-` suffix means this is lower than the matching release.
    pub prerelease: bool,
}

/// "1.0.2", "v1.0.2", "1.0.2-dev": up to four numbers; None without one.
pub fn parse_version(text: &str) -> Option<OtaVersion> {
    let t = text.strip_prefix(['v', 'V']).unwrap_or(text);
    let bytes = t.as_bytes();
    if bytes.first().is_none_or(|c| !c.is_ascii_digit()) {
        return None;
    }
    let mut out = OtaVersion::default();
    let mut p = 0usize;
    for i in 0..4 {
        let start = p;
        while p < bytes.len() && bytes[p].is_ascii_digit() {
            p += 1;
        }
        out.parts[i] = t[start..p].parse().unwrap_or(i64::MAX);
        if p >= bytes.len() || bytes[p] != b'.' {
            break;
        }
        p += 1; // skip '.'
        if p >= bytes.len() || !bytes[p].is_ascii_digit() {
            p -= 1; // leave p at '.' so suffix scan sees it
            break;
        }
    }
    // A '-' anywhere in the suffix marks a prerelease (e.g. 1.3.1-dev).
    // A '+' stops the scan without marking prerelease.
    let mut s = p;
    while s < bytes.len() {
        match bytes[s] {
            b'-' => {
                out.prerelease = true;
                break;
            }
            b'+' => break,
            _ => s += 1,
        }
    }
    Some(out)
}

fn version_cmp(a: &OtaVersion, b: &OtaVersion) -> std::cmp::Ordering {
    match a.parts.cmp(&b.parts) {
        std::cmp::Ordering::Equal => match (a.prerelease, b.prerelease) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => std::cmp::Ordering::Equal,
        },
        other => other,
    }
}

/// Cut at `max` bytes without splitting a character.
fn cut_utf8(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// The highest non-draft, non-prerelease tag above `installed` with an
/// uploaded "<stem>.upt" (any case).
pub fn pick_release(body: &str, installed: &str, stem: &str) -> Result<Release, Outcome> {
    let doc = json::Doc::parse(body).ok_or(Outcome::CheckFailed)?;
    let root = doc.root();
    if doc.ty(root) != Some(json::Type::Array) {
        return Err(Outcome::CheckFailed);
    }
    let wanted = format!("{stem}.upt");
    let mut best = parse_version(installed).unwrap_or_default();
    let mut found = None;
    for rel in doc.items(root) {
        if doc.obj_bool(rel, "draft", true) || doc.obj_bool(rel, "prerelease", true) {
            continue;
        }
        let Some(tag) = doc.obj_str(rel, "tag_name") else { continue };
        let Some(version) = parse_version(&tag) else { continue };
        if version_cmp(&version, &best).is_le() {
            continue;
        }
        let asset = doc.get(rel, "assets").and_then(|assets| {
            doc.items(assets).find(|&a| {
                doc.obj_str(a, "name").is_some_and(|n| n.eq_ignore_ascii_case(&wanted))
                    && doc.obj_str(a, "state").as_deref() == Some("uploaded")
            })
        });
        let Some(asset) = asset else {
            crate::log_info!("ota: {tag} has no {wanted}, skipped");
            continue;
        };
        best = version;
        found = Some((rel, asset));
    }
    let (rel, asset) = found.ok_or(Outcome::UpToDate)?;
    let tag = doc.obj_str(rel, "tag_name").unwrap_or_default();
    let name = doc.obj_str(rel, "name").filter(|n| !n.is_empty()).unwrap_or_else(|| tag.clone());
    let notes = doc.obj_str(rel, "body").map(|b| cut_utf8(&b, NOTES_MAX - 1)).unwrap_or_default();
    let sha256 = doc
        .obj_str(asset, "digest")
        .and_then(|d| d.strip_prefix("sha256:").map(str::to_string))
        .filter(|h| h.len() == 64)
        .unwrap_or_default();
    let r = Release {
        tag,
        name,
        notes,
        size: doc.obj_int(asset, "size", 0),
        url: doc.obj_str(asset, "browser_download_url").unwrap_or_default(),
        sha256,
    };
    if r.size <= 0 || !r.url.starts_with("https://") {
        return Err(Outcome::CheckFailed);
    }
    crate::log_info!(
        "ota: {} ({}) available, {} bytes, sha256 {}",
        r.tag,
        r.name,
        r.size,
        if r.sha256.is_empty() { "not published" } else { &r.sha256 }
    );
    Ok(r)
}

fn net() -> Option<Arc<dyn Net>> {
    NET.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn do_check() -> Outcome {
    let Some(net) = net().filter(|n| n.connected()) else { return Outcome::NoNetwork };
    let (repo, stem) = {
        let s = shared();
        (s.repo.clone(), s.stem.clone())
    };
    if stem.is_empty() {
        return Outcome::NoModel;
    }
    let url = format!("https://api.github.com/repos/{repo}/releases?per_page=20");
    let installed = installed_version();
    crate::log_info!("ota: checking {url}, installed '{installed}', file {stem}.upt");
    let body = match net.get(&url, API_HEADERS, LIST_LIMIT, LIST_TIMEOUT_SECS) {
        Ok(b) => b,
        Err((status, why)) => {
            crate::log_info!("ota: release list not fetched (status {status}{}{why})", if why.is_empty() { "" } else { ", " });
            return Outcome::CheckFailed;
        }
    };
    if cancelled() {
        return Outcome::Cancelled;
    }
    match pick_release(&body, &installed, &stem) {
        Ok(r) => {
            shared().release = Some(r);
            Outcome::Ok
        }
        Err(o) => o,
    }
}

/// False when a check or a download is already running.
pub fn check_start() -> bool {
    if !begin(State::Checking) {
        return false;
    }
    {
        let mut s = shared();
        s.release = None;
        let repo = sysinfo::versions().ota_repo;
        s.repo = if repo.is_empty() { DEFAULT_REPO.to_string() } else { repo };
        s.stem = firmware::update_stem().unwrap_or_default();
    }
    let spawned = std::thread::Builder::new().name("ota check".into()).spawn(|| {
        crate::core::thread::be_background(Some("ota check"));
        finish(do_check());
    });
    if spawned.is_err() {
        finish(Outcome::CheckFailed);
    }
    true
}

/// Every "<stem>.upt" on the card, any case (exFAT can hold two spellings).
fn remove_old_files(root: &str, stem: &str) {
    let wanted = format!("{stem}.upt");
    if let Ok(d) = std::fs::read_dir(root) {
        for e in d.flatten() {
            if e.file_name().to_string_lossy().eq_ignore_ascii_case(&wanted) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

fn do_download() -> Outcome {
    use std::io::Write;
    let Some(root) = super::sd_root() else { return Outcome::NoCard };
    let (release, stem) = {
        let s = shared();
        (s.release.clone(), s.stem.clone())
    };
    let Some(release) = release else { return Outcome::DownloadFailed };
    if let Some(st) = super::sysinfo::sd_usage(&root) {
        if st.free < release.size as u64 + SPACE_MARGIN {
            return Outcome::NoSpace;
        }
    }
    let final_path = format!("{root}/{stem}.upt");
    let part_path = format!("{final_path}.part");
    let Ok(mut f) = std::fs::File::create(&part_path) else {
        crate::log_info!("ota: cannot create {part_path}");
        return Outcome::DownloadFailed;
    };
    let Some(net) = net() else { return Outcome::NoNetwork };
    crate::log_info!("ota: downloading {}", release.url);
    let mut stream = match net.open(&release.url, DOWNLOAD_TIMEOUT_SECS) {
        Ok(s) => s,
        Err(why) => {
            crate::log_info!("ota: download not started{}{why}", if why.is_empty() { "" } else { ": " });
            drop(f);
            let _ = std::fs::remove_file(&part_path);
            return if cancelled() { Outcome::Cancelled } else { Outcome::DownloadFailed };
        }
    };
    let mut stop = {
        let mut s = shared();
        s.waker = Some(stream.waker());
        s.cancel
    };
    let mut r = Outcome::Ok;
    let cl = stream.content_length();
    if cl > 0 && cl != release.size {
        crate::log_info!("ota: the server sends {cl} bytes, the release says {}", release.size);
        r = Outcome::Corrupt;
    }
    let mut sha = Sha256::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let mut done = 0i64;
    while r == Outcome::Ok && !stop && done < release.size {
        let want = ((release.size - done) as usize).min(chunk.len());
        let n = stream.read(&mut chunk[..want]);
        if n <= 0 {
            crate::log_info!("ota: the connection ended at {done} of {} bytes", release.size);
            r = Outcome::DownloadFailed;
            break;
        }
        let n = n as usize;
        if f.write_all(&chunk[..n]).is_err() {
            crate::log_info!("ota: write to the card failed at {done} bytes");
            r = Outcome::DownloadFailed;
            break;
        }
        sha.update(&chunk[..n]);
        done += n as i64;
        let mut s = shared();
        s.done = done;
        stop = s.cancel;
    }
    shared().waker = None;
    drop(stream);
    if f.sync_all().is_err() && r == Outcome::Ok {
        r = Outcome::DownloadFailed;
    }
    drop(f);
    if stop {
        r = Outcome::Cancelled;
    }
    if r == Outcome::Ok && !release.sha256.is_empty() {
        let hex = sha.finalize_hex();
        if !hex.eq_ignore_ascii_case(&release.sha256) {
            crate::log_info!("ota: sha256 {hex}, the release says {}", release.sha256);
            r = Outcome::Corrupt;
        }
    }
    if r != Outcome::Ok {
        let _ = std::fs::remove_file(&part_path);
        return r;
    }
    remove_old_files(&root, &stem);
    if std::fs::rename(&part_path, &final_path).is_err() {
        crate::log_info!("ota: cannot rename {part_path}");
        let _ = std::fs::remove_file(&part_path);
        return Outcome::DownloadFailed;
    }
    #[cfg(unix)]
    unsafe {
        libc::sync()
    };
    crate::log_info!(
        "ota: {final_path} ready ({done} bytes{})",
        if release.sha256.is_empty() { "" } else { ", sha256 matches" }
    );
    Outcome::Ok
}

/// Downloads what the last check found; false without one or while busy.
pub fn download_start() -> bool {
    let Some(size) = shared().release.as_ref().map(|r| r.size) else { return false };
    if !begin(State::Downloading) {
        return false;
    }
    shared().total = size;
    let spawned = std::thread::Builder::new().name("ota download".into()).spawn(|| {
        crate::core::thread::be_background(Some("ota download"));
        finish(do_download());
    });
    if spawned.is_err() {
        finish(Outcome::DownloadFailed);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_and_pick() {
        let v = |s: &str| parse_version(s).unwrap();
        assert_eq!(v("v1.0.2-r1").parts, [1, 0, 2, 0]);
        assert!(v("v1.0.2-r1").prerelease);
        assert_eq!(v("2").parts, [2, 0, 0, 0]);
        assert!(!v("2").prerelease);
        assert_eq!(parse_version("beta"), None);

        // Development builds must not block the matching final release.
        assert_eq!(version_cmp(&v("1.3.0"), &v("1.3.1")), std::cmp::Ordering::Less);
        assert_eq!(version_cmp(&v("v1.3.1"), &v("1.3.1")), std::cmp::Ordering::Equal);
        assert_eq!(version_cmp(&v("1.3.1"), &v("1.3.1.0")), std::cmp::Ordering::Equal);
        assert_eq!(version_cmp(&v("1.3.1-dev"), &v("1.3.1")), std::cmp::Ordering::Less);
        assert_eq!(version_cmp(&v("1.3.0"), &v("1.3.1-dev")), std::cmp::Ordering::Less);
        assert_eq!(version_cmp(&v("1.3.1-dev"), &v("1.3.1-dev.abc")), std::cmp::Ordering::Equal);
        assert_eq!(version_cmp(&v("1.3.1-dev.abc"), &v("1.3.1")), std::cmp::Ordering::Less);
        assert_eq!(version_cmp(&v("1.3.1"), &v("1.3.1-dev")), std::cmp::Ordering::Greater);

        // Unknown installed version is treated as 0.0.0.0 (not newer).
        assert!(version_cmp(&parse_version("unknown").unwrap_or_default(), &v("1.3.1")).is_lt());
        assert!(version_cmp(&v("1.3.1"), &parse_version("unknown").unwrap_or_default()).is_gt());

        let body = r#"[
          {"tag_name":"v1.3","draft":false,"prerelease":true,"assets":[]},
          {"tag_name":"v1.2","name":"","draft":false,"prerelease":false,"body":"Fixes",
           "assets":[{"name":"R1.UPT","state":"uploaded","size":1234,
             "browser_download_url":"https://x/r1.upt",
             "digest":"sha256:0000000000000000000000000000000000000000000000000000000000000000"}]},
          {"tag_name":"v1.1","draft":false,"prerelease":false,
           "assets":[{"name":"r1.upt","state":"uploaded","size":1,"browser_download_url":"https://y"}]},
          {"tag_name":"v1.5","draft":false,"prerelease":false,
           "assets":[{"name":"r3proii.upt","state":"uploaded","size":1,"browser_download_url":"https://z"}]}
        ]"#;
        let r = pick_release(body, "1.0", "r1").unwrap();
        assert_eq!((r.tag.as_str(), r.name.as_str(), r.notes.as_str(), r.size), ("v1.2", "v1.2", "Fixes", 1234));
        assert_eq!(r.sha256.len(), 64);
        assert_eq!(pick_release(body, "1.2", "r1"), Err(Outcome::UpToDate));
        // A dev build must still be offered the matching final release.
        let r = pick_release(body, "1.2-dev", "r1").unwrap();
        assert_eq!(r.tag, "v1.2");
        assert_eq!(cut_utf8("aä", 2), "a");
    }
}
