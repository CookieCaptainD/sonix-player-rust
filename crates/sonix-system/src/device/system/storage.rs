//! The microSD card: picking the node and the mount point, mounting it
//! (nothing in HiBy OS's boot does), the databases across a hot removal, a
//! supervisor that puts a lost card back, and the release for the power-off.

use super::hooks;
use crate::device::{sysserver, usb};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

#[derive(Clone, Debug, Default)]
pub struct Config {
    /// Preferred block device; None probes the nodes the firmware knows.
    pub device: Option<String>,
    /// Preferred mount point; None picks whichever of HiBy OS's three names
    /// for the same directory exists.
    pub mount_point: Option<String>,
    /// The player mounts the card itself (true on the device).
    pub manage_mount: bool,
}

/// /mnt and /data are symlinks into /usr/data; which name is real depends
/// on the build.
const SD_ROOT_CANDIDATES: [&str; 3] = ["/mnt/sd_0", "/data/mnt/sd_0", "/usr/data/mnt/sd_0"];
/// A card with a partition table, then one formatted whole-disk.
const SD_DEVICE_CANDIDATES: [&str; 4] = ["/dev/mmcblk0p1", "/dev/mmcblk1p1", "/dev/mmcblk0", "/dev/mmcblk1"];

struct Card {
    cfg: Option<Config>,
    root: String,
    device: String,
    /// Set for the power-off, never cleared.
    released: bool,
}

/// Also the card lock: mount, attach and detach go one at a time.
static CARD: Mutex<Card> = Mutex::new(Card { cfg: None, root: String::new(), device: String::new(), released: false });
static WRITABLE: AtomicBool = AtomicBool::new(true);
/// The card is mounted before the threads start.
static ATTACHED: AtomicBool = AtomicBool::new(true);

fn card() -> MutexGuard<'static, Card> {
    CARD.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where the card ended up mounted, once start_services has returned.
pub fn sd_root() -> Option<String> {
    Some(card().root.clone()).filter(|r| !r.is_empty())
}

/// The block device used (for the USB export), None without a card.
pub fn sd_device() -> Option<String> {
    Some(card().device.clone()).filter(|d| !d.is_empty())
}

/// False for a card mounted read-only (NTFS without ntfs-3g, a closed notch).
pub fn sd_writable() -> bool {
    WRITABLE.load(SeqCst)
}

/// In the slot and everything on it open.
pub fn card_attached() -> bool {
    ATTACHED.load(SeqCst)
}

fn exists(p: &str) -> bool {
    std::path::Path::new(p).exists()
}

fn mounts() -> Vec<(String, String)> {
    std::fs::read_to_string("/proc/mounts")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            Some((w.next()?.to_string(), w.next()?.to_string()))
        })
        .collect()
}

/// /proc/mounts holds the canonical path: both sides resolved first.
pub fn is_mounted(mount_point: &str) -> bool {
    let Ok(wanted) = std::fs::canonicalize(mount_point) else { return false };
    let wanted = wanted.to_string_lossy();
    mounts().iter().any(|(_, p)| *p == wanted)
}

/// A pulled card leaves its entry; opening the directory tells the corpse.
fn mount_is_alive(mount_point: &str) -> bool {
    match std::fs::read_dir(mount_point) {
        Ok(mut d) => !matches!(d.next(), Some(Err(_))),
        Err(_) => false,
    }
}

fn c_path(p: &str) -> std::ffi::CString {
    std::ffi::CString::new(p).unwrap_or_default()
}

/// umount, then forced, then lazily detached: a dead mount must go.
fn force_unmount(mount_point: &str) -> bool {
    let c = c_path(mount_point);
    unsafe {
        if libc::umount(c.as_ptr()) == 0 || libc::umount2(c.as_ptr(), libc::MNT_FORCE) == 0 {
            return true;
        }
        if libc::umount2(c.as_ptr(), libc::MNT_DETACH) == 0 {
            crate::log_err!("storage: {mount_point} was busy; detached it lazily");
            return true;
        }
    }
    crate::log_err!("storage: could not unmount {mount_point}: {}", std::io::Error::last_os_error());
    false
}

fn device_mounted_on(mount_point: &str) -> Option<String> {
    let wanted = std::fs::canonicalize(mount_point).ok()?.to_string_lossy().into_owned();
    mounts().into_iter().find(|(d, p)| *p == wanted && d.starts_with("/dev/")).map(|(d, _)| d)
}

fn pick_sd_device(cfg: &Config) -> Option<String> {
    if let Some(d) = cfg.device.as_deref().filter(|d| exists(d)) {
        return Some(d.to_string());
    }
    SD_DEVICE_CANDIDATES.iter().find(|d| exists(d)).map(|d| d.to_string()).or_else(|| cfg.device.clone())
}

/// A mount point already in use wins, then one that exists.
fn pick_sd_root(cfg: &Config) -> String {
    if let Some(m) = cfg.mount_point.as_deref().filter(|m| is_mounted(m)) {
        return m.into();
    }
    if let Some(m) = SD_ROOT_CANDIDATES.iter().find(|m| is_mounted(m)) {
        return m.to_string();
    }
    if let Some(m) = cfg.mount_point.as_deref().filter(|m| exists(m)) {
        return m.into();
    }
    if let Some(m) = SD_ROOT_CANDIDATES.iter().find(|m| exists(m)) {
        return m.to_string();
    }
    cfg.mount_point.clone().unwrap_or_else(|| SD_ROOT_CANDIDATES[0].into())
}

fn count_entries(path: &str) -> i64 {
    std::fs::read_dir(path).map_or(-1, |d| d.count() as i64)
}

fn list_block_devices() {
    let names: Vec<String> = std::fs::read_dir("/dev")
        .map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("mmcblk") || n.starts_with("sd")).collect())
        .unwrap_or_default();
    crate::log_err!("storage: block devices present: {}", names.join(" "));
}

/// The SD slot loses power in suspend (keep_power_in_suspend=0), so a card
/// swapped while asleep can be present at wake with no kernel re-enumeration
/// and no /dev/mmcblk* node. Poking rescan asks the MMC host to look again.
fn rescan_mmc() {
    for path in [
        "/sys/class/mmc_host/mmc0/rescan",
        "/sys/class/mmc_host/mmc1/rescan",
        "/sys/class/mmc_host/mmc2/rescan",
    ] {
        let _ = std::fs::write(path, b"1");
    }
}

/// statvfs, then a file actually created: FUSE can claim to be writable.
fn mount_is_writable(mount_point: &str) -> bool {
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path(mount_point).as_ptr(), &mut st) } == 0 && st.f_flag & libc::ST_RDONLY != 0 {
        return false;
    }
    let probe = format!("{mount_point}/.sonix-write-test");
    let ok = std::fs::OpenOptions::new().write(true).create_new(true).open(&probe).is_ok();
    if ok {
        let _ = std::fs::remove_file(&probe);
    }
    ok
}

/// NTFS read-write through the userspace helper: the kernel's is read-only.
fn mount_ntfs_rw(device: &str, mount_point: &str) -> bool {
    use std::os::unix::process::CommandExt;
    for helper in ["/usr/bin/ntfs-3g", "/bin/ntfs-3g", "/sbin/mount.ntfs-3g", "/usr/sbin/mount.ntfs-3g"] {
        if !exists(helper) {
            continue;
        }
        let mut cmd = std::process::Command::new(helper);
        cmd.args([device, mount_point, "-o", "big_writes,noatime"]);
        unsafe {
            cmd.pre_exec(|| {
                crate::core::logging::child_stdio();
                Ok(())
            });
        }
        match cmd.status() {
            Ok(s) if s.success() && is_mounted(mount_point) => {
                crate::log_info!("storage: mounted {device} on {mount_point} as ntfs-3g ({helper})");
                return true;
            }
            Ok(s) => crate::log_err!("storage: {helper} would not mount {device} (status {})", s.code().unwrap_or(-1)),
            Err(_) => return false,
        }
    }
    false
}

/// mount(2) with the plausible types; ntfs-3g before the kernel's
/// read-only ntfs.
fn mount_sd_directly(device: &str, mount_point: &str) -> bool {
    const TYPES: [&str; 7] = ["exfat", "vfat", "ext4", "ext3", "ext2", "ntfs3", "ntfs"];
    let (d, m) = (c_path(device), c_path(mount_point));
    for (i, t) in TYPES.iter().enumerate() {
        if i == TYPES.len() - 1 && mount_ntfs_rw(device, mount_point) {
            return true;
        }
        let ty = c_path(t);
        if unsafe { libc::mount(d.as_ptr(), m.as_ptr(), ty.as_ptr(), libc::MS_NOATIME, std::ptr::null()) } == 0 {
            crate::log_info!("storage: mounted {device} on {mount_point} as {t}");
            return true;
        }
        let e = std::io::Error::last_os_error();
        if !matches!(e.raw_os_error(), Some(libc::ENODEV) | Some(libc::EINVAL)) {
            crate::log_err!("storage: mounting {device} as {t} failed: {e}");
        }
    }
    false
}

fn mount_settled(mount_point: &str) -> bool {
    let w = mount_is_writable(mount_point);
    WRITABLE.store(w, SeqCst);
    if !w {
        crate::log_err!("storage: {mount_point} is READ-ONLY. Browsing works; the log, the databases, the thumbnail cache and the EQ presets all need to write and will fall back or fail. An NTFS card needs ntfs-3g on the device; a card in an adapter may have its write-protect notch closed.");
    }
    true
}

/// Under the card lock.
fn mount_sd(c: &mut Card) -> bool {
    let Some(cfg) = c.cfg.clone() else { return false };
    let mount_point = pick_sd_root(&cfg);
    c.root = mount_point.clone();
    if !cfg.manage_mount || std::env::var_os("SONIX_NO_MOUNT").is_some() {
        return mount_settled(&mount_point);
    }
    // A mount left by the card just pulled holds the mount point.
    if is_mounted(&mount_point) && !mount_is_alive(&mount_point) {
        crate::log_err!("storage: {mount_point} is mounted but dead; clearing it first");
        force_unmount(&mount_point);
    }
    if is_mounted(&mount_point) {
        crate::log_info!("storage: {mount_point} is already mounted, leaving it alone ({} entries)", count_entries(&mount_point));
        // The device still recorded: the USB export needs it.
        if let Some(d) = device_mounted_on(&mount_point).or_else(|| pick_sd_device(&cfg)) {
            crate::log_info!("storage: the card device is {d}");
            c.device = d;
        }
        return mount_settled(&mount_point);
    }
    let Some(device) = pick_sd_device(&cfg) else {
        crate::log_err!("storage: no microSD block device found");
        list_block_devices();
        return false;
    };
    c.device = device.clone();
    let _ = std::fs::create_dir(&mount_point);
    crate::log_info!("storage: mounting {device} on {mount_point}");
    if mount_sd_directly(&device, &mount_point) {
        return mount_settled(&mount_point);
    }
    // HiBy's daemon reaches the exFAT/NTFS helpers the syscall cannot.
    if sysserver::mount(&device, &mount_point) && is_mounted(&mount_point) {
        crate::log_info!("storage: mounted via sys_server ({} entries)", count_entries(&mount_point));
        return mount_settled(&mount_point);
    }
    crate::log_err!("storage: could not mount {device} on {mount_point}");
    list_block_devices();
    false
}

fn unmount_sd(c: &Card) {
    if !c.cfg.as_ref().is_some_and(|c| c.manage_mount) || c.root.is_empty() {
        return;
    }
    if sysserver::umount(&c.root) && !is_mounted(&c.root) {
        return;
    }
    force_unmount(&c.root);
}

// ---------------------------------------------------------------------------
// the databases across a hot removal; both halves idempotent (two uevents
// per card)
// ---------------------------------------------------------------------------

fn detach() {
    if !ATTACHED.swap(false, SeqCst) {
        return;
    }
    // Where the track was, then playback stopped: it holds the file open.
    crate::playback::device_state::note_storage_gone();
    crate::audio::player::stop();
    crate::streaming::podcaststate::set_root("");
    crate::core::logging::suspend_for_usb();
    crate::bluetooth::btlog::card_release();
    crate::library::library::close();
    crate::library::audiobookdb::close();
    if let Some(f) = hooks().card_detach {
        f();
    }
    crate::log_info!("storage: card databases closed for removal");
}

fn attach(root: &str) {
    if ATTACHED.swap(true, SeqCst) {
        return;
    }
    crate::library::library::open(&format!("{root}/.local/library.db"));
    crate::library::audiobookdb::open(&format!("{root}/.local/audiobooks.db"));
    // The card may have been written elsewhere while it was out.
    crate::library::library::scan::card_returned(root);
    crate::library::playlists::init(root);
    crate::playback::playlist::set_card_root(root);
    if let Some(f) = hooks().card_attach {
        f(root);
    }
    crate::audio::eq::presets_set_dir(root);
    crate::audio::eq::mseb::presets_set_dir(root);
    crate::streaming::qobuzcache::set_root(root);
    crate::streaming::tidalcache::set_root(root);
    crate::streaming::podcastcache::set_root(root);
    crate::streaming::podcastsubs::set_root(root);
    crate::streaming::podcaststate::set_root(root);
    crate::remote::dlna::set_root(root);
    crate::gearboy::gbdb::set_root(root);
    // From the setting, not a remembered flag.
    crate::core::logging::attach_sd(Some(root));
    crate::bluetooth::btlog::card_attach(root);
    crate::log_info!("storage: card databases reopened on {root}");
}

/// Reopens what was deleted or replaced since it was opened (file manager,
/// Wi-Fi transfer). Interface thread.
pub fn card_files_recheck() {
    if !card_attached() || usb::storage_active() {
        return;
    }
    crate::library::library::reopen_if_replaced();
    crate::library::audiobookdb::reopen_if_replaced();
    if let Some(f) = hooks().card_files_recheck {
        f();
    }
    crate::streaming::radio::store_reopen_if_replaced();
    crate::streaming::podcastsubs::reload_if_replaced();
}

fn manages(c: &Card) -> bool {
    c.cfg.as_ref().is_some_and(|c| c.manage_mount) && std::env::var_os("SONIX_NO_MOUNT").is_none()
}

/// Puts the card back if it has gone missing; any thread, cheap when fine.
pub fn recheck_card() {
    // A card handed to a computer is not taken back from under it.
    if usb::storage_active() {
        return;
    }
    let mut c = card();
    if !manages(&c) || c.released || (!c.root.is_empty() && is_mounted(&c.root) && mount_is_alive(&c.root)) {
        return;
    }
    let Some(cfg) = c.cfg.clone() else { return };
    let mut dev = pick_sd_device(&cfg);
    if dev.is_none() {
        // A card swapped while the slot was unpowered during suspend can be
        // present at wake with no /dev/mmcblk* node and no hotplug event.
        let lost_card = card_attached() || (!c.root.is_empty() && is_mounted(&c.root));
        detach();
        if !lost_card {
            return;
        }
        rescan_mmc();
        for _ in 0..10 {
            drop(c);
            std::thread::sleep(Duration::from_millis(300));
            c = card();
            if c.released || usb::storage_active() {
                return;
            }
            dev = pick_sd_device(&cfg);
            if dev.is_some() {
                break;
            }
        }
        if dev.is_none() {
            return;
        }
    }
    crate::log_err!("storage: the card is not readable; putting it back");
    detach();
    if !c.root.is_empty() && is_mounted(&c.root) {
        force_unmount(&c.root);
    }
    if mount_sd(&mut c) && mount_is_alive(&c.root) {
        let root = c.root.clone();
        attach(&root);
        crate::log_err!("storage: the card is back on {root}");
        if let Some(f) = hooks().notify {
            f("sd_card_inserted");
        }
    }
}

fn on_card(path: &str, root: &str) -> bool {
    path.strip_prefix(root).is_some_and(|r| r.is_empty() || r.starts_with('/'))
}

/// Every process holding something on the card, for the log.
fn log_open_on_card(root: &str) {
    let Ok(root) = std::fs::canonicalize(root) else { return };
    let root = root.to_string_lossy().into_owned();
    let log_file = std::fs::canonicalize(crate::core::logging::path()).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let me = std::process::id();
    let Ok(procs) = std::fs::read_dir("/proc") else { return };
    for pe in procs.flatten() {
        let Ok(pid) = pe.file_name().to_string_lossy().parse::<u32>() else { continue };
        let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).map(|n| n.trim_end().to_string()).unwrap_or_else(|_| "?".into());
        if let Ok(cwd) = std::fs::read_link(format!("/proc/{pid}/cwd")) {
            let cwd = cwd.to_string_lossy();
            if on_card(&cwd, &root) {
                crate::log_err!("storage:   on the card: {cwd} ({name}, pid {pid}, working directory)");
            }
        }
        if let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) {
            for fd in fds.flatten() {
                let Ok(t) = std::fs::read_link(fd.path()) else { continue };
                let t = t.to_string_lossy();
                if on_card(&t, &root) && !(pid == me && t == log_file) {
                    crate::log_err!("storage:   on the card: {t} ({name}, pid {pid}, fd {})", fd.file_name().to_string_lossy());
                }
            }
        }
        let mut last = String::new();
        for line in std::fs::read_to_string(format!("/proc/{pid}/maps")).unwrap_or_default().lines() {
            let Some(at) = line.find('/') else { continue };
            let file = &line[at..];
            if on_card(file, &root) && file != last {
                last = file.to_string();
                crate::log_err!("storage:   on the card: {file} ({name}, pid {pid}, mapped)");
            }
        }
    }
}

/// Before power-off or reboot: playback stopped, everything on the card
/// closed, the card unmounted (or remounted read-only), and never mounted
/// again. Call it last.
pub fn release_for_shutdown() {
    let mut c = card();
    if !c.cfg.as_ref().is_some_and(|c| c.manage_mount) {
        return;
    }
    let already = std::mem::replace(&mut c.released, true);
    if already || c.root.is_empty() || !is_mounted(&c.root) || usb::storage_active() {
        return;
    }
    detach();
    if let Some(f) = hooks().cover_cache_to_tmp {
        f();
    }
    crate::streaming::radio::store_close();
    unsafe { libc::sync() };
    let root = c_path(&c.root);
    if unsafe { libc::umount(root.as_ptr()) } == 0 {
        crate::log_info!("storage: card unmounted for the power-off");
        return;
    }
    let busy = std::io::Error::last_os_error();
    if unsafe { libc::mount(std::ptr::null(), root.as_ptr(), std::ptr::null(), libc::MS_REMOUNT | libc::MS_RDONLY, std::ptr::null()) } == 0 {
        crate::log_info!("storage: card busy ({busy}), remounted read-only for the power-off");
        return;
    }
    let err = std::io::Error::last_os_error();
    // Still writable: the log goes back on it and says why.
    crate::core::logging::resume_after_usb();
    crate::log_err!("storage: the card could not be released for the power-off: unmount {busy}, read-only {err}");
    log_open_on_card(&c.root);
    unsafe { libc::sync() };
}

/// Mounts the card at startup.
pub fn start(cfg: Config) {
    let mut c = card();
    c.cfg = Some(cfg.clone());
    mount_sd(&mut c);
    if !cfg.manage_mount {
        return;
    }
    let root = c.root.clone();
    crate::log_info!("storage: browsing {root} ({} entries, mounted={})", count_entries(&root), if is_mounted(&root) { "yes" } else { "no" });
    // An unmounted mount point is internal storage at the right path.
    if !is_mounted(&root) {
        crate::log_err!("storage: WARNING -- {root} is NOT a mount point; anything listed there is internal storage, not the card");
        list_block_devices();
    }
}

/// Every few seconds: the paths that lose the card are many.
pub fn supervisor_thread() {
    crate::core::thread::be_background(Some("card supervisor"));
    loop {
        // Resting while dark in the power-saving mode: a removal still comes
        // as a uevent (hotplug_thread), and the screen lighting wakes this.
        crate::device::saver::rest(Duration::from_secs(4), crate::device::saver::DARK_SUPERVISE_MS);
        recheck_card();
    }
}

/// Card insert and removal from kernel uevents; `device_name` is matched
/// ("mmcblk" with no configured device: every node).
pub fn hotplug_thread(device_name: String) {
    let fd = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, libc::NETLINK_KOBJECT_UEVENT) };
    if fd < 0 {
        crate::log_err!("Failed to open netlink socket");
        return;
    }
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    addr.nl_pid = std::process::id();
    addr.nl_groups = 1;
    if unsafe { libc::bind(fd, (&addr as *const libc::sockaddr_nl).cast(), std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t) } < 0 {
        crate::log_err!("Failed to bind netlink socket");
        unsafe { libc::close(fd) };
        return;
    }
    let mut buf = vec![0u8; 4096];
    loop {
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n <= 0 {
            continue;
        }
        // NUL-separated fields: matched as one text, as strstr does on the first.
        let text = String::from_utf8_lossy(&buf[..n as usize]);
        let head = text.split('\0').next().unwrap_or("");
        if !head.contains(&device_name) {
            continue;
        }
        if head.contains("add@") {
            crate::log_info!("SD Card Inserted");
            let mut c = card();
            if c.released {
                continue;
            }
            // Before mdev has made the node, and twice per card: retried.
            let mut mounted = false;
            for attempt in 0..12 {
                if mounted {
                    break;
                }
                if attempt > 0 {
                    std::thread::sleep(Duration::from_millis(300));
                }
                mounted = mount_sd(&mut c) && mount_is_alive(&c.root);
            }
            if mounted {
                let root = c.root.clone();
                attach(&root);
                drop(c);
                if let Some(f) = hooks().notify {
                    f("sd_card_inserted");
                }
            } else {
                crate::log_err!("storage: the card would not mount after the insert");
            }
        }
        if head.contains("remove@") {
            crate::log_info!("SD Card Removed");
            let c = card();
            let was = card_attached();
            detach();
            unmount_sd(&c);
            drop(c);
            if was {
                if let Some(f) = hooks().notify {
                    f("sd_card_removed");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_paths() {
        assert!(on_card("/mnt/sd_0/a.flac", "/mnt/sd_0"));
        assert!(on_card("/mnt/sd_0", "/mnt/sd_0"));
        assert!(!on_card("/mnt/sd_01/a", "/mnt/sd_0"));
        assert!(is_mounted("/") || !std::path::Path::new("/proc/mounts").exists());
        let cfg = Config { device: Some("/nonexistent/dev".into()), mount_point: Some("/nonexistent/mnt".into()), manage_mount: false };
        assert_eq!(pick_sd_root(&cfg), "/nonexistent/mnt");
    }
}
