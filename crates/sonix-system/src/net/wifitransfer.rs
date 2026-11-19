//! `src/system/net/wifitransfer.c`: the microSD reachable from a browser. The
//! firmware ships it all (thttpd, the page's six CGI programs, the udp_server
//! beacon HiBy's app looks for); this drives it, writes the player's own page
//! into the document root, and writes thttpd's config so the extension-less
//! CGIs run (the stock `cgipat=**.cgi` answers every button with 403).

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use super::{mdns, wifi};
use crate::core::lang;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::Duration;

/// The stock player's port: HiBy's app expects the beacon on it.
const WT_PORT: u16 = 4399;
/// A .local name carries no port, so the page is also on 80.
const WT_PORT_NAMED: u16 = 80;
const WT_MDNS_NAME: &str = "sonix-transfer";
const THTTPD_BIN: &str = "/usr/bin/thttpd";
const UDP_SERVER_BIN: &str = "/usr/bin/udp_server";
const CGIC_DISABLE: &str = "/usr/bin/cgic_disable";
/// As shipped, read-only.
const WEB_SRC: &str = "/usr/share/web";
const WEB_PARENT: &str = "/usr/data/share";
const WEB_DIR: &str = "/usr/data/share/web";
/// One contract with web/index.html: seven characters, one occurrence each.
const ACCENT_TOKEN: &[u8] = b"#3584e4";
const ACCENT_PRESSED_TOKEN: &[u8] = b"#2b6fc4";
const ACCENT_DEFAULT: u32 = 0x3584e4;
/// In /tmp: rewritten every start, no flash erase block for them.
const CONF_PATH: &str = "/tmp/sonix-thttpd.conf";
const CONF_NAMED: &str = "/tmp/sonix-thttpd-80.conf";
/// Compiled into all six CGI programs.
const CGI_CARD_ROOT: &str = "/data/mnt/sd_0";
const MARKER_MAX: usize = 256;
const MARKER_JS: &str = "js|";
const WEB_TREE_DEPTH: u32 = 4;
const RUNNING_CACHE_MS: u128 = 1000;

/// The page, decoded from the C tree's webpage.h (tools/web_to_c.py output).
static PAGE: &[u8] = include_bytes!("../../assets/wifitransfer.html");

static LOCK: Mutex<()> = Mutex::new(());
static ENABLED: AtomicBool = AtomicBool::new(false);
static CARD_BOUND: AtomicBool = AtomicBool::new(false);
static ACCENT: AtomicU32 = AtomicU32::new(ACCENT_DEFAULT);
/// Bumped by every change of intent, so the cached answer is thrown away.
static GENERATION: AtomicU32 = AtomicU32::new(0);

fn exists(p: &str) -> bool {
    Path::new(p).exists()
}

/// fork+exec, never a shell; the daemons it starts keep the player's log.
#[cfg(unix)]
fn run(path: &str, args: &[&str]) -> i32 {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(path);
    cmd.args(args);
    unsafe {
        cmd.pre_exec(|| {
            crate::core::logging::child_stdio();
            Ok(())
        });
    }
    match cmd.status() {
        Ok(s) => s.code().unwrap_or(-1),
        Err(e) => {
            crate::log_info!("wifitransfer: {path}: {e}");
            -1
        }
    }
}

#[cfg(not(unix))]
fn run(_: &str, _: &[&str]) -> i32 {
    -1
}

fn process_running(name: &str) -> bool {
    let Ok(dir) = std::fs::read_dir("/proc") else { return false };
    dir.flatten().any(|e| {
        let pid = e.file_name();
        pid.to_str().is_some_and(|p| p.starts_with(|c: char| c.is_ascii_digit()))
            && std::fs::read_to_string(e.path().join("comm"))
                .is_ok_and(|c| c.trim_end_matches(['\r', '\n']) == name)
    })
}

// ---------------------------------------------------------------------------
// the card where the CGIs look for it: a bind mount, gone with the server
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn same_directory(a: &str, b: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

#[cfg(target_os = "linux")]
fn bind_card() {
    let Some(root) = crate::device::sd_root() else {
        crate::log_info!("wifitransfer: no card mounted; the page will have nothing to show");
        return;
    };
    if same_directory(&root, CGI_CARD_ROOT) {
        return;
    }
    let _ = std::fs::create_dir_all(CGI_CARD_ROOT);
    let (Ok(src), Ok(dst)) = (std::ffi::CString::new(root.as_str()), std::ffi::CString::new(CGI_CARD_ROOT)) else {
        return;
    };
    let rc = unsafe { libc::mount(src.as_ptr(), dst.as_ptr(), std::ptr::null(), libc::MS_BIND, std::ptr::null()) };
    if rc == 0 {
        CARD_BOUND.store(true, Relaxed);
        crate::log_info!("wifitransfer: {root} is also {CGI_CARD_ROOT} now (bind mount)");
    } else {
        crate::log_info!(
            "wifitransfer: cannot bind {root} onto {CGI_CARD_ROOT}: {}",
            std::io::Error::last_os_error()
        );
    }
}

#[cfg(target_os = "linux")]
fn unbind_card() {
    if !CARD_BOUND.swap(false, Relaxed) {
        return;
    }
    let dst = c"/data/mnt/sd_0";
    if unsafe { libc::umount(dst.as_ptr()) } != 0 && unsafe { libc::umount2(dst.as_ptr(), libc::MNT_DETACH) } != 0 {
        crate::log_info!("wifitransfer: cannot unbind {CGI_CARD_ROOT}: {}", std::io::Error::last_os_error());
    }
}

#[cfg(not(target_os = "linux"))]
fn bind_card() {}
#[cfg(not(target_os = "linux"))]
fn unbind_card() {}

// ---------------------------------------------------------------------------
// the document root
// ---------------------------------------------------------------------------

/// The player itself as `sonix-list`, the listing that can show dot files
/// (see webcgi). A hard link when possible, a symlink otherwise.
#[cfg(unix)]
fn link_self_as_cgi(web_root: &str) {
    let Ok(exe) = std::fs::read_link("/proc/self/exe") else {
        crate::log_info!("wifitransfer: cannot find my own path; the listing falls back to the firmware's");
        return;
    };
    let to = format!("{web_root}/sonix-list");
    let _ = std::fs::remove_file(&to);
    let _ = std::fs::remove_file(format!("{web_root}/ohp-list")); // an older name
    if std::fs::hard_link(&exe, &to).is_ok() {
        crate::log_info!("wifitransfer: {to} == {} (directory listing)", exe.display());
        return;
    }
    match std::os::unix::fs::symlink(&exe, &to) {
        Ok(()) => crate::log_info!("wifitransfer: {to} -> {} (directory listing)", exe.display()),
        Err(e) => crate::log_info!("wifitransfer: cannot link {to} -> {}: {e}", exe.display()),
    }
}

/// The player's typeface as fonts/, symlinked (6.5 MB, not twice).
#[cfg(unix)]
fn link_fonts(web_root: &str) {
    let font_dir = format!("{}/fonts", crate::core::respath::SONIX_RESOURCE_DIR);
    let dir = format!("{web_root}/fonts");
    let mut linked = 0;
    for face in ["default.ttf", "default.otf", "bold.ttf", "bold.otf"] {
        let from = format!("{font_dir}/{face}");
        if std::fs::File::open(&from).is_err() {
            continue;
        }
        let _ = std::fs::create_dir(&dir);
        let to = format!("{dir}/{face}");
        match std::os::unix::fs::symlink(&from, &to) {
            Ok(()) => linked += 1,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => linked += 1,
            Err(e) => crate::log_info!("wifitransfer: cannot link {to} -> {from}: {e}"),
        }
    }
    crate::log_info!("wifitransfer: {linked} font file(s) from {font_dir} reachable as fonts/");
}

/// The accent the page should wear, set before the server comes up.
pub fn set_accent(rgb: u32) {
    ACCENT.store(rgb & 0xFF_FFFF, Relaxed);
}

/// Four fifths of each channel, as the template derives its own.
fn accent_pressed(rgb: u32) -> u32 {
    let c = |shift: u32| ((rgb >> shift) & 0xFF) * 4 / 5;
    (c(16) << 16) | (c(8) << 8) | c(0)
}

/// Quotes too, so the text is safe inside a JS-built string or attribute.
fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// Backslash and both quotes: "n'est pas" must not close a string.
fn escape_js(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '"' | '\'') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The template with the accent literals swapped and every {{text}} or
/// {{js|text}} marker translated. Returns the page and how many markers.
fn render_page(src: &[u8], accent: u32, tr: &dyn Fn(&str) -> String) -> (Vec<u8>, usize) {
    let now = format!("#{accent:06x}");
    let down = format!("#{:06x}", accent_pressed(accent));
    let mut out = Vec::with_capacity(src.len() + 4096);
    let mut translated = 0;
    let mut i = 0;
    while i < src.len() {
        if src[i..].starts_with(b"{{") {
            let inner_start = i + 2;
            let close = src[inner_start..].windows(2).position(|w| w == b"}}");
            if let Some(len) = close.filter(|l| *l < MARKER_MAX) {
                let text = String::from_utf8_lossy(&src[inner_start..inner_start + len]);
                let replacement = match text.strip_prefix(MARKER_JS) {
                    Some(key) => escape_js(&tr(key)),
                    None => escape_html(&tr(&text)),
                };
                out.extend_from_slice(replacement.as_bytes());
                translated += 1;
                i = inner_start + len + 2;
                continue;
            }
        } else if src[i..].starts_with(ACCENT_TOKEN) {
            out.extend_from_slice(now.as_bytes());
            i += ACCENT_TOKEN.len();
            continue;
        } else if src[i..].starts_with(ACCENT_PRESSED_TOKEN) {
            out.extend_from_slice(down.as_bytes());
            i += ACCENT_PRESSED_TOKEN.len();
            continue;
        }
        out.push(src[i]);
        i += 1;
    }
    (out, translated)
}

fn install_page(web_root: &str) -> bool {
    let path = format!("{web_root}/index.html");
    let accent = ACCENT.load(Relaxed);
    let (page, translated) = render_page(PAGE, accent, &|k| lang::tr(k));
    let ok = std::fs::write(&path, &page);
    if let Err(e) = &ok {
        crate::log_info!("wifitransfer: cannot write {path}: {e}");
    }
    crate::log_info!(
        "wifitransfer: {path} <- our page ({} bytes, accent #{accent:06x}, {translated} texts in {}): {}",
        PAGE.len(),
        lang::current(),
        if ok.is_ok() { "ok" } else { "FAILED" }
    );
    ok.is_ok()
}

/// thttpd serves nothing "others" may not read: o+r everywhere, o+x on
/// directories and wherever the owner has x. Nothing is taken away.
#[cfg(unix)]
fn open_up_tree(path: &Path, depth: u32) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    let Ok(st) = std::fs::symlink_metadata(path) else { return 0 };
    if st.file_type().is_symlink() {
        return 0;
    }
    let mode = st.permissions().mode() & 0o7777;
    let mut want = mode | 0o444;
    if st.is_dir() || mode & 0o100 != 0 {
        want |= 0o111;
    }
    let mut fixed = 0;
    if want != mode {
        match std::fs::set_permissions(path, std::fs::Permissions::from_mode(want)) {
            Ok(()) => fixed += 1,
            Err(e) if e.raw_os_error() == Some(libc::EROFS) => {} // the shipped tree, as it is
            Err(e) => crate::log_info!("wifitransfer: cannot open up {}: {e}", path.display()),
        }
    }
    if !st.is_dir() || depth >= WEB_TREE_DEPTH {
        return fixed;
    }
    if let Ok(dir) = std::fs::read_dir(path) {
        for e in dir.flatten() {
            fixed += open_up_tree(&e.path(), depth + 1);
        }
    }
    fixed
}

#[cfg(unix)]
fn fill_web_root(root: &str) {
    install_page(root);
    link_fonts(root);
    link_self_as_cgi(root);
    let fixed = open_up_tree(Path::new(root), 0);
    if fixed > 0 {
        crate::log_info!(
            "wifitransfer: {fixed} entr{} under {root} made readable for the server",
            if fixed == 1 { "y" } else { "ies" }
        );
    }
}

#[cfg(not(unix))]
fn fill_web_root(root: &str) {
    install_page(root);
}

/// The writable copy (made once, like cgic_enable does), or the shipped
/// tree read-only when the copy will not go.
fn prepare_web_root() -> &'static str {
    if !exists(WEB_DIR) {
        let _ = std::fs::create_dir(WEB_PARENT);
        let rc = run("/bin/cp", &["-a", WEB_SRC, &format!("{WEB_PARENT}/")]);
        if rc != 0 {
            crate::log_info!("wifitransfer: could not copy the web tree (cp -> {rc}); serving {WEB_SRC}");
            fill_web_root(WEB_SRC);
            return WEB_SRC;
        }
    }
    fill_web_root(WEB_DIR);
    WEB_DIR
}

/// /etc/thttpd.conf plus a cgipat for the extension-less CGIs, max_age=0 (the
/// page changes every start at one URL) and nosymlinkcheck (sonix-list is a
/// link out of the root). One per port: thttpd binds one each.
fn config_text(web_root: &str, port: u16, pidfile: &str) -> String {
    format!(
        "dir={web_root}\nuser=root\nport={port}\npidfile={pidfile}\nlogfile=/dev/null\n\
         cgipat=**.cgi|list|upload|download|create|move|delete|sonix-list\nmax_age=0\nnosymlinkcheck\n"
    )
}

/// thttpd forks into the background: the exit status only says it got there.
fn start_thttpd(web_root: &str, port: u16, conf_path: &str, pidfile: &str) -> bool {
    if let Err(e) = std::fs::write(conf_path, config_text(web_root, port, pidfile)) {
        crate::log_info!("wifitransfer: cannot write {conf_path}: {e}");
        return false;
    }
    let rc = run(THTTPD_BIN, &["-C", conf_path]);
    crate::log_info!("wifitransfer: thttpd on port {port} (root {web_root}) -> {rc}");
    rc == 0
}

// ---------------------------------------------------------------------------
// up and down
// ---------------------------------------------------------------------------

fn stop_server() {
    mdns::stop();
    // The firmware's teardown also reaps CGIs a browser left running.
    if exists(CGIC_DISABLE) {
        run(CGIC_DISABLE, &[]);
    } else {
        for name in
            ["thttpd", "udp_server", "list.cgi", "upload.cgi", "download.cgi", "create.cgi", "move.cgi", "delete.cgi"]
        {
            run("/usr/bin/killall", &[name]);
        }
    }
    // After the programs that were reading through it.
    unbind_card();
}

fn start_server() -> bool {
    bind_card();
    if process_running("thttpd") {
        return true;
    }
    let web_root = prepare_web_root();
    // The beacon first, as cgic_enable orders them; not fatal if missing.
    if exists(UDP_SERVER_BIN) {
        run(UDP_SERVER_BIN, &["-p", &WT_PORT.to_string()]);
    }
    start_thttpd(web_root, WT_PORT_NAMED, CONF_NAMED, "/var/run/thttpd-80.pid");
    start_thttpd(web_root, WT_PORT, CONF_PATH, "/var/run/thttpd.pid");
    for _ in 0..20 {
        if process_running("thttpd") {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let up = process_running("thttpd");
    crate::log_info!("wifitransfer: thttpd {}", if up { "up" } else { "NOT RUNNING" });
    // Not publishing the name is not failing to serve.
    if up {
        mdns::start(WT_MDNS_NAME, WT_PORT_NAMED);
    }
    up
}

fn apply(on: bool) {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if on {
        start_server();
    } else {
        stop_server();
    }
}

// ---------------------------------------------------------------------------
// public
// ---------------------------------------------------------------------------

/// The firmware carries the server and the page.
pub fn available() -> bool {
    exists(THTTPD_BIN) && (exists(WEB_DIR) || exists(WEB_SRC))
}

/// Returns at once: the first start copies the web tree.
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Relaxed);
    GENERATION.fetch_add(1, Relaxed);
    if !available() {
        return;
    }
    if std::thread::Builder::new().name("wifitransfer".into()).spawn(move || apply(on)).is_err() {
        apply(on); // no thread: here rather than not at all
    }
}

pub fn enabled() -> bool {
    ENABLED.load(Relaxed)
}

/// thttpd in /proc, cached a second: the page asks twice a second and the
/// walk costs an upload's worth of syscalls.
pub fn running() -> bool {
    static CACHE: Mutex<Option<(bool, std::time::Instant, u32)>> = Mutex::new(None);
    let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let generation = GENERATION.load(Relaxed);
    if let Some((answer, at, g)) = *c {
        if g == generation && at.elapsed().as_millis() < RUNNING_CACHE_MS {
            return answer;
        }
    }
    let answer = process_running("thttpd");
    *c = Some((answer, std::time::Instant::now(), generation));
    answer
}

/// "http://sonix-transfer.local", or empty while the name is not published.
pub fn url() -> String {
    if !mdns::running() {
        return String::new();
    }
    let host = mdns::hostname();
    if host.is_empty() {
        String::new()
    } else {
        format!("http://{host}")
    }
}

/// "http://192.168.1.42" from the kernel's address, or empty.
pub fn address() -> String {
    wifi::interface_address().map(|ip| format!("http://{ip}")).unwrap_or_default()
}

/// Puts the server back if it went away; call every few seconds.
pub fn watchdog() {
    if !enabled() || !available() || process_running("thttpd") {
        return;
    }
    crate::log_info!("wifitransfer: the server went away; starting it again");
    set_enabled(true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_is_rendered() {
        let src = b"<b>{{Hello}}</b><script>x('{{js|It's}}')</script> #3584e4 #2b6fc4 {{open";
        let tr = |k: &str| if k == "Hello" { "Ciao \"tu\"".to_string() } else { k.to_string() };
        let (out, n) = render_page(src, 0x102030, &tr);
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out, "<b>Ciao &quot;tu&quot;</b><script>x('It\\'s')</script> #102030 #0c1926 {{open");
        assert_eq!(n, 2);
    }

    #[test]
    fn the_embedded_page_has_its_tokens() {
        assert!(PAGE.starts_with(b"<!DOCTYPE html>"));
        assert!(PAGE.windows(7).filter(|w| *w == ACCENT_TOKEN).count() == 1);
        assert!(PAGE.windows(7).filter(|w| *w == ACCENT_PRESSED_TOKEN).count() == 1);
    }

    #[test]
    fn config() {
        let c = config_text("/w", 80, "/p");
        assert!(c.contains("port=80\n") && c.contains("|sonix-list\n") && c.ends_with("nosymlinkcheck\n"));
        assert_eq!(accent_pressed(0x3584e4), 0x2a69b6);
    }
}
