//! `src/system/device/adb.c`: ADB on and off. The firmware's boot never
//! starts it (a T?? script); the stock player does, and so must this one, or
//! the device has no way in. The firmware script refuses once the USB
//! configfs exists -- and this player builds the card reader's gadget in it
//! at startup -- so then the gadget is built here, step for step as the
//! script does, minus that guard.

use crate::core::config;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::Duration;

const ADB_SCRIPT_ANDROID_USB: &str = "/etc/init.d/adb/S310adb";
const ADB_SCRIPT_CONFIGFS: &str = "/etc/init.d/adb/S440adb";
const ANDROID_USB_FUNCTIONS: &str = "/sys/class/android_usb/android0/functions";
const ADB_GADGET: &str = "/sys/kernel/config/usb_gadget/adb_demo";
const ADB_FFS_DIR: &str = "/dev/usb-ffs/adb";

/// What adb.c calls in modules not ported yet (usb, system).
#[derive(Clone, Copy, Default)]
pub struct Hooks {
    /// usb_gadget_yield_to_adb: one controller, one gadget at a time.
    pub usb_yield: Option<fn()>,
    /// usb_gadget_reclaim_from_adb.
    pub usb_reclaim: Option<fn()>,
    /// storage_recheck_card: switching ADB off can leave the card unmounted.
    pub storage_recheck: Option<fn()>,
}

static HOOKS: Mutex<Hooks> = Mutex::new(Hooks { usb_yield: None, usb_reclaim: None, storage_recheck: None });

pub fn set_hooks(h: Hooks) {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner()) = h;
}

pub fn hooks() -> Hooks {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner())
}

fn exists(path: &str) -> bool {
    std::path::Path::new(path).exists()
}

/// The script T90adb itself would pick.
fn script() -> &'static str {
    if exists(ANDROID_USB_FUNCTIONS) {
        ADB_SCRIPT_ANDROID_USB
    } else {
        ADB_SCRIPT_CONFIGFS
    }
}

/// The state after the command in /proc/<pid>/stat (from the last ')': the
/// command may hold one). A dead child keeps its name until reaped.
fn is_zombie(stat: &str) -> bool {
    stat.rfind(')').is_some_and(|i| stat[i + 1..].starts_with(" Z"))
}

/// Any live process under this name, from /proc (no pidof fork).
fn process_running(name: &str) -> bool {
    let Ok(dir) = std::fs::read_dir("/proc") else { return false };
    dir.flatten().any(|e| {
        let pid = e.file_name();
        let Some(pid) = pid.to_str().filter(|p| p.starts_with(|c: char| c.is_ascii_digit())) else { return false };
        std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim_end_matches(['\r', '\n']) == name)
            && !std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| is_zombie(&s))
    })
}

pub fn is_running() -> bool {
    process_running("adbd")
}

fn sh(cmd: &str) -> i32 {
    std::process::Command::new("/bin/sh").args(["-c", cmd]).status().map_or(-1, |s| s.code().unwrap_or(-1))
}

/// "<script> start|stop" in a reaped child (the script backgrounds adbd).
fn run_script(script: &str, action: &str) -> bool {
    if !exists(script) {
        crate::log_err!("adb: {script} is not on this firmware");
        return false;
    }
    let mut cmd = std::process::Command::new("/bin/sh");
    cmd.args([script, action]);
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            crate::core::logging::child_stdio(); // the script leaves adbd running
            Ok(())
        });
    }
    match cmd.status() {
        Ok(s) => {
            crate::log_info!("adb: {script} {action} -> exit {}", s.code().unwrap_or(-1));
            true
        }
        Err(e) => {
            crate::log_err!("adb: fork: {e}");
            false
        }
    }
}

/// adbd started twice-forked, so init (not the player) reaps it and a killed
/// adbd leaves no zombie to read as "running"; setsid in the middle child.
#[cfg(unix)]
fn spawn_adbd() -> bool {
    let (bin, arg) = (c"/usr/bin/adbd", c"adbd");
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        crate::log_err!("adb: fork: {}", std::io::Error::last_os_error());
        return false;
    }
    if pid == 0 {
        unsafe {
            libc::setsid();
            if libc::fork() == 0 {
                crate::core::logging::child_stdio();
                libc::execl(bin.as_ptr(), arg.as_ptr(), std::ptr::null::<libc::c_char>());
                libc::execlp(arg.as_ptr(), arg.as_ptr(), std::ptr::null::<libc::c_char>());
                libc::_exit(127);
            }
            libc::_exit(0);
        }
    }
    let mut status = 0;
    while unsafe { libc::waitpid(pid, &mut status, 0) } < 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
    {}
    true
}

#[cfg(not(unix))]
fn spawn_adbd() -> bool {
    false
}

fn gadget_start() -> bool {
    // The firmware script's own descriptors; every step idempotent.
    let g = ADB_GADGET;
    let f = ADB_FFS_DIR;
    let rc = sh(&format!(
        "[ -d /sys/kernel/config/usb_gadget ] || mount -t configfs none /sys/kernel/config; \
         if [ ! -d {g} ]; then mkdir {g} && cd {g} && \
         echo 0x18d1 > idVendor; echo 0xd002 > idProduct; echo 0x200 > bcdUSB; echo 0x100 > bcdDevice; \
         mkdir strings/0x409; echo ingenic > strings/0x409/manufacturer; \
         echo composite-adb > strings/0x409/product; echo dev > strings/0x409/serialnumber; \
         mkdir configs/c.1; echo 120 > configs/c.1/MaxPower; mkdir configs/c.1/strings/0x409; \
         echo adb > configs/c.1/strings/0x409/configuration; fi; \
         cd {g} && [ -d functions/ffs.adb ] || mkdir functions/ffs.adb; \
         [ -e configs/c.1/ffs.adb ] || ln -s functions/ffs.adb configs/c.1; \
         mkdir -p {f}; grep -q ' {f} ' /proc/mounts || mount -t functionfs adb {f}"
    ));
    crate::log_info!("adb: gadget setup -> {rc}");
    // adbd writes the functionfs descriptors; only then can the gadget bind.
    if !spawn_adbd() {
        return false;
    }
    for _ in 0..20 {
        if is_running() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let rc = sh(&format!(
        "grep -q '[a-zA-Z0-9]' {g}/UDC 2>/dev/null || echo $(ls /sys/class/udc/ | head -n1) > {g}/UDC"
    ));
    let running = is_running();
    crate::log_info!("adb: gadget bound -> {rc}, adbd {}", if running { "running" } else { "not running" });
    running
}

fn wait_until_gone(ms: u64) -> bool {
    let mut waited = 0;
    while waited < ms {
        if !is_running() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
        waited += 100;
    }
    !is_running()
}

/// Down in the order the pieces let go: off the controller, adbd asked then
/// insisted on, and only then the descriptors (unmounting them under adbd
/// wedges it and keeps the controller from the card reader). The configfs
/// stays: the card reader's gadget lives in it.
fn gadget_stop() {
    let g = ADB_GADGET;
    let f = ADB_FFS_DIR;
    sh(&format!("[ -d {g} ] && echo '' > {g}/UDC 2>/dev/null"));
    sh("killall adbserver.sh 2>/dev/null; killall adbd 2>/dev/null");
    if !wait_until_gone(2000) {
        crate::log_err!("adb: adbd did not exit on its own, killing it");
        sh("killall -9 adbd 2>/dev/null");
        wait_until_gone(2000);
    }
    sh(&format!(
        "umount {f} 2>/dev/null || umount -l {f} 2>/dev/null; \
         if [ -d {g} ]; then rm -f {g}/configs/c.1/ffs.adb; rmdir {g}/functions/ffs.adb 2>/dev/null; fi"
    ));
    crate::log_info!("adb: off, adbd {}", if is_running() { "STILL ALIVE" } else { "gone" });
}

/// One request at a time: two quick taps must not build and tear down the
/// gadget at once on one controller.
static APPLY: Mutex<()> = Mutex::new(());

fn apply(enabled: bool) -> bool {
    let _g = APPLY.lock().unwrap_or_else(|e| e.into_inner());
    let h = hooks();
    if enabled {
        if let Some(f) = h.usb_yield {
            f();
        }
        return if exists("/sys/kernel/config/usb_gadget") { gadget_start() } else { run_script(script(), "start") };
    }
    let ok = if exists(ADB_GADGET) {
        gadget_stop();
        !is_running()
    } else {
        let ok = run_script(script(), "stop");
        wait_until_gone(2000); // the script returns before adbd is gone
        ok
    };
    if let Some(f) = h.usb_reclaim {
        f();
    }
    if let Some(f) = h.storage_recheck {
        f();
    }
    ok
}

/// The switch as last set, for usb's watcher thread.
static WANTED: AtomicBool = AtomicBool::new(false);

pub fn switched_on() -> bool {
    WANTED.load(Relaxed)
}

/// Remembers the choice and applies it off the interface thread (a second or
/// two of forks; a stalled interface means a watchdog reboot).
pub fn set_enabled(enabled: bool) -> bool {
    WANTED.store(enabled, Relaxed);
    {
        let mut c = config::main();
        c.set_bool("system", "adb", enabled);
        c.save();
    }
    if std::thread::Builder::new().name("adb".into()).spawn(move || apply(enabled)).is_err() {
        return apply(enabled);
    }
    true
}

/// The remembered choice, once at startup.
pub fn apply_saved_state() {
    if !config::main().get_bool("system", "adb", false) {
        return;
    }
    WANTED.store(true, Relaxed);
    if is_running() {
        crate::log_info!("adb: already running");
        return;
    }
    crate::log_info!("adb: enabled in the settings, starting it");
    if let Some(f) = hooks().usb_yield {
        f();
    }
    if exists("/sys/kernel/config/usb_gadget") {
        gadget_start();
    } else {
        run_script(script(), "start");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zombie_state() {
        assert!(is_zombie("123 (adbd) Z 1 1 1"));
        assert!(!is_zombie("123 (a) b) S 1"));
        assert!(is_zombie("123 (a) b) Z 1"));
        assert!(!is_zombie("garbage"));
    }
}
