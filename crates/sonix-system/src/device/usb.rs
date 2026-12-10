//! `src/system/device/usb.c`: USB mass storage the stock firmware's way. A
//! card-reader gadget is kept bound with no medium (so a PC, which
//! enumerates it, can be told from a wall charger, which does not); when a
//! host configures it, the card is unmounted and its block device inserted;
//! on unplug or eject it is taken back and remounted. ADB's gadget gets the
//! storage as a composite function when it owns the controller; DAC mode and
//! a USB-C sound card make everything here stand down.

use super::{adb, sysinfo, sysserver};
use crate::audio::{player, usbaudio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::sync::Mutex;
use std::time::Duration;

const ADB_GADGET: &str = "/sys/kernel/config/usb_gadget/adb_demo";
const STORAGE_GADGET: &str = "/sys/kernel/config/usb_gadget/android0";
/// Every node is polled; any reading 1 is a cable.
const VBUS_CANDIDATES: [&str; 2] =
    ["/sys/class/power_supply/usb/online", "/sys/class/power_supply/mp2731-charger/online"];
const POLL_SECONDS: u64 = 1;
const POLL_SECONDS_STANDBY: u64 = 4;
const USB_ID_VENDOR: &str = "0x32BB";
/// The stock storage pid (0x0004 is the DAC's).
const USB_ID_PRODUCT: &str = "0x0101";
const USB_MANUFACTURER: &str = "HiBy";

/// What usb.c calls in modules not ported yet.
#[derive(Clone, Copy, Default)]
pub struct Hooks {
    /// Before the export: where the track was noted, the library and the
    /// audiobook index closed, the btlog off the card.
    pub card_release: Option<fn()>,
    /// After the remount, with the mount point: the databases and the btlog
    /// back, the library told to look for what the computer changed.
    pub card_returned: Option<fn(&str)>,
    /// A popup on the GUI thread (gui_post + gui_notify_popup); the "available
    /// again" one also refreshes the browser.
    pub popup: Option<fn(&str)>,
    /// power_screen_is_on.
    pub screen_on: Option<fn() -> bool>,
}

static HOOKS: Mutex<Hooks> = Mutex::new(Hooks { card_release: None, card_returned: None, popup: None, screen_on: None });

pub fn set_hooks(h: Hooks) {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner()) = h;
}

/// Only the screen question, leaving the other hooks as they are.
pub fn set_screen_on_query(f: fn() -> bool) {
    HOOKS.lock().unwrap_or_else(|e| e.into_inner()).screen_on = Some(f);
}

fn hooks() -> Hooks {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner())
}

fn screen_on() -> bool {
    hooks().screen_on.is_none_or(|f| f())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Export {
    None,
    OwnGadget,
    AdbComposite,
}

struct Storage {
    device: String,
    mount: String,
    export: Export,
}

/// Export and restore one at a time (the watcher, DAC mode and ADB all ask).
static STORAGE: Mutex<Storage> = Mutex::new(Storage { device: String::new(), mount: String::new(), export: Export::None });
static STORAGE_ACTIVE: AtomicBool = AtomicBool::new(false);
/// DAC mode owns the controller: nothing here touches a gadget.
static DAC_OWNS_USB: AtomicBool = AtomicBool::new(false);
/// Entering/leaving DAC mode moves the card like a cable would: no popups.
static SUPPRESS_POPUPS: AtomicBool = AtomicBool::new(false);
/// Bumped when the controller changes hands: what the watcher knew is stale.
static OWNER_SERIAL: AtomicU32 = AtomicU32::new(0);

fn sh(cmd: &str) -> i32 {
    std::process::Command::new("/bin/sh").args(["-c", cmd]).status().map_or(-1, |s| s.code().unwrap_or(-1))
}

fn read_trim(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok().map(|s| s.trim_end_matches(['\r', '\n']).to_string())
}

fn writable(path: &str) -> bool {
    std::fs::OpenOptions::new().write(true).open(path).is_ok()
}

pub fn storage_active() -> bool {
    STORAGE_ACTIVE.load(SeqCst)
}

/// The model's name without the maker's: "R3 Pro II", "R1".
pub fn product() -> String {
    match sysinfo::model() {
        None => "R3 Pro II".into(),
        Some(m) => m.name.get(..5).filter(|p| p.eq_ignore_ascii_case("HiBy ")).map_or(m.name, |_| &m.name[5..]).into(),
    }
}

/// The SCSI INQUIRY: vendor (8), product (16), revision (4).
pub fn inquiry_string(product: &str) -> String {
    let p: String = format!("{product} U-DISK").chars().take(16).collect();
    format!("{USB_MANUFACTURER:<8}{p:<16}0100")
}

fn popup(what: &str) {
    if !SUPPRESS_POPUPS.load(SeqCst) {
        if let Some(f) = hooks().popup {
            f(what);
        }
    }
}

pub fn vbus_present() -> bool {
    VBUS_CANDIDATES.iter().any(|p| read_trim(p).is_some_and(|s| s.starts_with('1')))
}

fn adb_gadget_bound() -> bool {
    read_trim(&format!("{ADB_GADGET}/UDC")).is_some_and(|s| !s.is_empty())
}

fn first_udc() -> Option<String> {
    std::fs::read_dir("/sys/class/udc")
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .find(|n| !n.starts_with('.'))
}

/// A host has enumerated the bound gadget: a PC, not a charger. By hand, not
/// through a shell (this runs every second).
fn udc_configured() -> bool {
    let state = read_trim("/sys/class/udc/13500000.otg_new/state")
        .or_else(|| first_udc().and_then(|u| read_trim(&format!("/sys/class/udc/{u}/state"))));
    state.is_some_and(|s| s.eq_ignore_ascii_case("configured"))
}

/// The port as the peripheral end -- never while a DAC is driven on it
/// (writing "sink" ends the host session the headphones live in). The R1 has
/// no Type-C class; usbaudio arbitrates its role.
fn typec_force_sink() {
    static ANNOUNCED: AtomicBool = AtomicBool::new(false);
    if usbaudio::active() {
        return;
    }
    for port in 0..4 {
        let path = format!("/sys/class/typec/port{port}/port_type");
        if !writable(&path) {
            continue;
        }
        let r = std::fs::write(&path, "sink");
        if !ANNOUNCED.swap(true, SeqCst) {
            crate::log_err!("usb: {path} <- sink ({})", r.map_or_else(|e| e.to_string(), |_| "ok".into()));
        }
        return;
    }
    if !ANNOUNCED.swap(true, SeqCst) {
        crate::log_err!("usb: no writable /sys/class/typec/portN/port_type; leaving the role alone");
    }
}

/// The card reader with the device's real name and no medium, bound.
/// Idempotent; the descriptors rewritten whenever unbound (DAC mode leaves
/// its own class behind in this same gadget).
fn ensure_storage_gadget() {
    if DAC_OWNS_USB.load(SeqCst) || usbaudio::active() {
        return;
    }
    typec_force_sink();
    let product = product();
    let inquiry = inquiry_string(&product);
    let g = STORAGE_GADGET;
    sh(&format!(
        "[ -d /sys/kernel/config/usb_gadget ] || mount -t configfs none /sys/kernel/config; \
         mkdir -p {g}/strings/0x409 {g}/configs/c.1/strings/0x409 && cd {g} && \
         if ! grep -q '[a-zA-Z0-9]' UDC; then \
         echo 0x00 > bDeviceClass; echo 0x00 > bDeviceSubClass; echo 0x00 > bDeviceProtocol; \
         echo 0x0200 > bcdUSB; echo 0x0100 > bcdDevice; echo {USB_ID_VENDOR} > idVendor; \
         echo {USB_ID_PRODUCT} > idProduct; echo '{USB_MANUFACTURER}' > strings/0x409/manufacturer; \
         echo '{product}' > strings/0x409/product; echo '{USB_MANUFACTURER} {product}' > strings/0x409/serialnumber; \
         echo 500 > configs/c.1/MaxPower; echo 0x80 > configs/c.1/bmAttributes; \
         echo storage > configs/c.1/strings/0x409/configuration; \
         for l in configs/c.1/*; do [ -L \"$l\" ] && [ \"$l\" != configs/c.1/mass_storage.0 ] && rm -f \"$l\"; done; \
         fi; \
         if [ ! -d functions/mass_storage.0 ]; then mkdir functions/mass_storage.0; \
         echo 0 > functions/mass_storage.0/lun.0/ro; echo 1 > functions/mass_storage.0/lun.0/removable; \
         echo 1 > functions/mass_storage.0/lun.0/nofua; echo 0 > functions/mass_storage.0/lun.0/cdrom; \
         echo '' > functions/mass_storage.0/lun.0/file; \
         echo '{inquiry}' > functions/mass_storage.0/lun.0/inquiry_string 2>/dev/null; fi; \
         [ -e configs/c.1/mass_storage.0 ] || ln -s functions/mass_storage.0 configs/c.1; \
         grep -q '[a-zA-Z0-9]' UDC || echo $(ls /sys/class/udc/ | head -n1) > UDC"
    ));
}

/// A soft disconnect: the host enumerates again (a phone reads the LUN
/// only at attach).
fn storage_reenumerate() {
    for p in ["/sys/class/usb_gadget/android0/soft_disconnect", &format!("{STORAGE_GADGET}/soft_disconnect")] {
        if writable(p) {
            let _ = std::fs::write(p, "1");
            std::thread::sleep(Duration::from_millis(300));
            let _ = std::fs::write(p, "0");
            crate::log_err!("usb: re-enumerated with the medium in, via {p}");
            return;
        }
    }
}

/// Written straight (this pair runs on the standby path, a fork is heard).
fn gadget_write_udc(text: &str) -> bool {
    std::fs::write(format!("{STORAGE_GADGET}/UDC"), format!("{text}\n")).is_ok()
}

fn gadget_unbind() {
    gadget_write_udc("");
}

fn gadget_rebind() -> bool {
    writable(&format!("{STORAGE_GADGET}/UDC")) && first_udc().is_some_and(|u| gadget_write_udc(&u))
}

/// While DAC mode owns the controller everything here stands down; the
/// flag goes up before anything else.
pub fn set_dac_mode(on: bool) {
    SUPPRESS_POPUPS.store(true, SeqCst);
    if on {
        DAC_OWNS_USB.store(true, SeqCst);
        take_card_back("DAC mode takes the controller");
    }
    DAC_OWNS_USB.store(on, SeqCst);
    OWNER_SERIAL.fetch_add(1, SeqCst);
    crate::log_err!("usb: controller {}", if on { "handed to DAC mode" } else { "back from DAC mode" });
    if !on {
        if adb::switched_on() && adb::is_running() {
            crate::log_err!("usb: ADB is on; its gadget gets the controller back");
        } else {
            ensure_storage_gadget();
        }
    }
    SUPPRESS_POPUPS.store(false, SeqCst);
}

pub fn dac_mode() -> bool {
    DAC_OWNS_USB.load(SeqCst)
}

/// Before adbd starts: two gadgets cannot bind at once.
pub fn gadget_yield_to_adb() {
    take_card_back("ADB is starting");
    OWNER_SERIAL.fetch_add(1, SeqCst);
    gadget_unbind();
}

/// After ADB stops (its script tears the configfs down): rebuilt.
pub fn gadget_reclaim_from_adb() {
    take_card_back("ADB stopped");
    if !adb::is_running() {
        let _ = std::fs::write(format!("{ADB_GADGET}/UDC"), "\n");
    }
    OWNER_SERIAL.fetch_add(1, SeqCst);
    ensure_storage_gadget();
}

/// ADB on and adbd up, but its gadget not on the controller (the card
/// reader's took it at boot): handed over.
fn adb_keep_controller() {
    static SAID: Mutex<Option<bool>> = Mutex::new(None);
    if !adb::switched_on()
        || adb_gadget_bound()
        || !std::path::Path::new(&format!("{ADB_GADGET}/functions/ffs.adb")).exists()
        || !adb::is_running()
    {
        return;
    }
    let Some(udc) = first_udc() else { return };
    gadget_unbind();
    let ok = std::fs::write(format!("{ADB_GADGET}/UDC"), format!("{udc}\n")).is_ok();
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if *said != Some(ok) {
        *said = Some(ok);
        crate::log_err!(
            "usb: ADB is on but its gadget was not bound; {}",
            if ok { "handed it the controller" } else { "adbd is not ready yet, retrying" }
        );
    }
}

/// Every gadget off the controller before the SoC goes down: a bound gadget
/// makes it reset instead of resume.
pub fn suspend_prepare() {
    if STORAGE.lock().unwrap_or_else(|e| e.into_inner()).device.is_empty() {
        return;
    }
    sh("for u in /sys/kernel/config/usb_gadget/*/UDC; do echo '' > $u 2>/dev/null; done");
    crate::log_err!("usb: gadgets unbound for suspend");
}

pub fn resume_restore() {
    if STORAGE.lock().unwrap_or_else(|e| e.into_inner()).device.is_empty() {
        return;
    }
    ensure_storage_gadget();
    crate::log_err!("usb: storage gadget rebound after resume");
}

fn composite_export(device: &str) {
    let product = product();
    crate::log_err!("usb: adding storage to the adb gadget");
    let rc = sh(&format!(
        "cd {ADB_GADGET} && echo '' > UDC; \
         echo '{USB_MANUFACTURER}' > strings/0x409/manufacturer 2>/dev/null; \
         echo '{product}' > strings/0x409/product 2>/dev/null; \
         mkdir -p functions/mass_storage.0 && echo 0 > functions/mass_storage.0/lun.0/ro; \
         echo 1 > functions/mass_storage.0/lun.0/removable; echo 1 > functions/mass_storage.0/lun.0/nofua; \
         echo 0 > functions/mass_storage.0/lun.0/cdrom; echo {device} > functions/mass_storage.0/lun.0/file; \
         [ -e configs/c.1/mass_storage.0 ] || ln -s functions/mass_storage.0 configs/c.1; \
         echo $(ls /sys/class/udc/ | head -n1) > UDC"
    ));
    crate::log_err!("usb: composite export exit code {rc}");
}

fn composite_restore() {
    let rc = sh(&format!(
        "cd {ADB_GADGET} && echo '' > UDC; echo '' > functions/mass_storage.0/lun.0/file; \
         rm -f configs/c.1/mass_storage.0; rmdir functions/mass_storage.0; \
         echo $(ls /sys/class/udc/ | head -n1) > UDC"
    ));
    crate::log_err!("usb: composite restore exit code {rc}");
}

/// Something is mounted on `mount` (resolved: the firmware reaches the card
/// through links).
fn mount_still_up(mount: &str) -> bool {
    let Ok(wanted) = std::fs::canonicalize(mount) else { return false };
    let wanted = wanted.to_string_lossy().into_owned();
    std::fs::read_to_string("/proc/mounts")
        .is_ok_and(|m| m.lines().any(|l| l.split_whitespace().nth(1) == Some(wanted.as_str())))
}

/// The host's "safely remove" empties the lun's backing file.
fn host_ejected(export: Export) -> bool {
    let g = if export == Export::AdbComposite { ADB_GADGET } else { STORAGE_GADGET };
    read_trim(&format!("{g}/functions/mass_storage.0/lun.0/file")).is_some_and(|s| s.is_empty())
}

/// Stop touching the card, unmount it, export the raw device. Flagged active
/// first: the card supervisor must not remount it under the PC.
fn storage_export(s: &mut Storage) {
    crate::log_err!("usb: host attached, exporting {}", s.device);
    STORAGE_ACTIVE.store(true, SeqCst);
    if let Some(f) = hooks().card_release {
        f();
    }
    player::stop();
    crate::core::logging::suspend_for_usb();
    if sysserver::available() {
        sysserver::umount(&s.mount);
    } else {
        sh(&format!("umount {}", s.mount));
    }
    // Plain, forced, lazy -- and abandoned if DAC mode takes the controller.
    for flags in ["", "-f ", "-l "] {
        if !mount_still_up(&s.mount) || DAC_OWNS_USB.load(SeqCst) {
            break;
        }
        let cmd = format!("umount {flags}{}", s.mount);
        crate::log_err!("usb: card still mounted, retrying: {cmd}");
        sh(&cmd);
        std::thread::sleep(Duration::from_secs(1));
    }
    if DAC_OWNS_USB.load(SeqCst) {
        crate::log_err!("usb: DAC mode took the controller; export abandoned");
        STORAGE_ACTIVE.store(false, SeqCst);
        return;
    }
    if mount_still_up(&s.mount) {
        crate::log_err!("usb: could not unmount {}; exporting anyway (read-mostly card)", s.mount);
    }
    if adb_gadget_bound() {
        composite_export(&s.device);
        s.export = Export::AdbComposite;
    } else {
        let rc = sh(&format!("echo {} > {STORAGE_GADGET}/functions/mass_storage.0/lun.0/file", s.device));
        crate::log_err!("usb: medium inserted ({}), exit code {rc}", s.device);
        s.export = Export::OwnGadget;
        storage_reenumerate();
    }
    sh("for u in /sys/class/udc/*/state; do echo \"usb: udc $u: $(cat $u)\" >&2; done");
    popup("usb_storage_shared");
}

/// The card back from the host: the medium out, a stale mount dropped, the
/// card mounted again (checked, by every route), and its users back.
fn storage_restore(s: &mut Storage) {
    crate::log_err!("usb: host detached, reclaiming {}", s.device);
    if s.export == Export::AdbComposite {
        composite_restore();
    } else {
        let rc = sh(&format!("echo '' > {STORAGE_GADGET}/functions/mass_storage.0/lun.0/file"));
        crate::log_err!("usb: medium removed, exit code {rc}");
    }
    s.export = Export::None;
    let (dev, mnt) = (s.device.clone(), s.mount.clone());
    if mount_still_up(&mnt) {
        crate::log_err!("usb: dropping the pre-export mount before reading the card again");
        if sysserver::available() {
            sysserver::umount(&mnt);
        }
        if mount_still_up(&mnt) {
            sh(&format!("umount {mnt} 2>/dev/null || umount -l {mnt}"));
        }
    }
    for attempt in 0..6 {
        if mount_still_up(&mnt) {
            break;
        }
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(1));
        }
        if sysserver::available() && sysserver::mount(&dev, &mnt) {
            continue;
        }
        // NTFS last, ntfs-3g before the read-only kernel driver.
        sh(&format!(
            "mount -t exfat,vfat,ext4,ext3,ext2,ntfs3 {dev} {mnt} 2>/dev/null || \
             ntfs-3g {dev} {mnt} -o big_writes,noatime 2>/dev/null || mount -t ntfs {dev} {mnt}"
        ));
    }
    crate::log_err!("usb: card remounted on {mnt}: {}", if mount_still_up(&mnt) { "yes" } else { "NO" });
    crate::core::logging::resume_after_usb();
    STORAGE_ACTIVE.store(false, SeqCst);
    if let Some(f) = hooks().card_returned {
        f(&mnt);
    }
    popup("usb_storage_available_again");
}

/// From any thread: the card back if it was handed over.
fn take_card_back(why: &str) {
    let mut s = STORAGE.lock().unwrap_or_else(|e| e.into_inner());
    if STORAGE_ACTIVE.load(SeqCst) {
        crate::log_err!("usb: {why}; taking the card back from the host");
        storage_restore(&mut s);
    }
}

fn locked_export() {
    storage_export(&mut STORAGE.lock().unwrap_or_else(|e| e.into_inner()));
}

fn locked_restore() {
    let mut s = STORAGE.lock().unwrap_or_else(|e| e.into_inner());
    if STORAGE_ACTIVE.load(SeqCst) {
        storage_restore(&mut s);
    }
}

fn watcher() {
    crate::core::thread::be_background(Some("usb watcher"));
    let mut exported = false;
    // After an eject: not re-exported until the cable goes.
    let mut await_unplug = false;
    let mut said_adb = false;
    // Gadget unbound in standby with no cable (the PHY stays clocked otherwise).
    let mut parked = false;
    let mut seen_owner = OWNER_SERIAL.load(SeqCst);
    loop {
        // DAC mode or a sound card on the port: stand completely down.
        if DAC_OWNS_USB.load(SeqCst) || usbaudio::active() {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        std::thread::sleep(Duration::from_secs(if screen_on() { POLL_SECONDS } else { POLL_SECONDS_STANDBY }));
        let owner = OWNER_SERIAL.load(SeqCst);
        if owner != seen_owner {
            seen_owner = owner;
            await_unplug = false;
            said_adb = false;
        }
        if exported && !storage_active() {
            exported = false;
        }
        adb_keep_controller();
        // A host that enumerated this device is a cable, whatever the charger
        // says (a phone can be the data host without supplying).
        let vbus = vbus_present() || udc_configured();
        if !vbus {
            if exported {
                locked_restore();
                exported = false;
            }
            await_unplug = false;
            // Housekeeping only, never in the middle of a track.
            if player::device_is_open() {
                continue;
            }
            if !parked && !screen_on() && !adb::is_running() {
                gadget_unbind();
                parked = true;
                crate::log_err!("usb: no cable and the screen is dark; gadget unbound");
            } else if parked && screen_on() {
                if !adb::switched_on() && !gadget_rebind() {
                    ensure_storage_gadget();
                }
                parked = false;
                crate::log_err!("usb: awake again; gadget rebound");
            }
            continue;
        }
        if parked {
            typec_force_sink();
            if !adb::switched_on() && !gadget_rebind() {
                ensure_storage_gadget();
            }
            parked = false;
            crate::log_err!("usb: cable in; gadget rebound");
            continue; // a poll for the controller to enumerate
        }
        if exported {
            let export = STORAGE.lock().unwrap_or_else(|e| e.into_inner()).export;
            if host_ejected(export) {
                crate::log_err!("usb: host ejected the medium, reclaiming the card");
                locked_restore();
                exported = false;
                await_unplug = true;
            }
            continue;
        }
        if await_unplug {
            continue;
        }
        // ADB on: the cable carries a shell; the card stays mounted.
        if adb::is_running() {
            if !said_adb {
                crate::log_err!("usb: ADB is running; the card stays mounted (no mass storage)");
                said_adb = true;
            }
            continue;
        }
        said_adb = false;
        // Only a host that enumerated the gadget, never a charger.
        if !udc_configured() {
            continue;
        }
        crate::device::power::wake_for_usb_host();
        locked_export();
        exported = storage_active();
    }
}

/// Starts the watcher for the card `device` mounted at `mount_point`.
pub fn start(device: &str, mount_point: &str) {
    if device.is_empty() || mount_point.is_empty() {
        crate::log_err!("usb: no card device/mount known; USB mode disabled");
        return;
    }
    let mut any = false;
    for p in VBUS_CANDIDATES {
        let have = std::fs::File::open(p).is_ok();
        crate::log_err!("usb: vbus node {p}: {}", if have { "present" } else { "missing" });
        any |= have;
    }
    if !any {
        crate::log_err!("usb: no VBUS node found; USB mode disabled");
        return;
    }
    if !std::path::Path::new("/sys/kernel/config").exists() {
        crate::log_err!("usb: no configfs on this kernel; USB mode disabled");
        return;
    }
    typec_force_sink();
    {
        let mut s = STORAGE.lock().unwrap_or_else(|e| e.into_inner());
        s.device = device.to_string();
        s.mount = mount_point.to_string();
    }
    // Unless ADB owns the controller, or is about to bind it.
    if !adb_gadget_bound() && !(adb::switched_on() && adb::is_running()) {
        ensure_storage_gadget();
    }
    if std::thread::Builder::new().name("usb watcher".into()).spawn(watcher).is_ok() {
        crate::log_err!("usb: watching for a USB host (exporting {device})");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inquiry() {
        assert_eq!(inquiry_string("R3 Pro II"), "HiBy    R3 Pro II U-DISK0100");
        assert_eq!(inquiry_string("R1"), "HiBy    R1 U-DISK       0100");
    }
}
