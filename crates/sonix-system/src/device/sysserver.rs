//! `src/system/device/sysserver.c`: the client of HiBy OS's sys_server, the
//! daemon that mounts the card (busybox mount, with the FUSE helpers for
//! exFAT/NTFS) and runs the radios' tools. Requests on /var/run/sys_server,
//! notifications pushed back to /var/run/sys_client. Everything fails fast
//! and harmlessly without the daemon (host build), so callers can fall back.
//!
//! Rust's sockets are close-on-exec (the daemons forked from this process
//! must not inherit them) and send with MSG_NOSIGNAL already.

#![cfg_attr(not(unix), allow(dead_code))]

const SYSSERVER_SOCKET: &str = "/var/run/sys_server";
const SYSCLIENT_SOCKET: &str = "/var/run/sys_client";
/// Right for mounting; the radios need more (a scan takes ten seconds).
pub const DEFAULT_TIMEOUT_MS: u64 = 2000;

/// sys_server answers a bare "OK" or "FAIL" (accepted or not); the
/// "<COMMAND>:OK" form is what it pushes later. Both count.
pub fn reply_ok(reply: &str) -> bool {
    !reply.is_empty() && !reply.contains("FAIL") && (reply.starts_with("OK") || reply.contains(":OK"))
}

/// A command as it may be written to the log: the Wi-Fi passphrase (the
/// field after the interface and the name) is cut.
pub fn safe_command(command: &str) -> std::borrow::Cow<'_, str> {
    const PREFIX: &str = "WIFI:SSID_CONNECT:";
    let Some(rest) = command.strip_prefix(PREFIX) else { return command.into() };
    let Some(i) = rest.find(':') else { return command.into() };
    let Some(j) = rest[i + 1..].find(':') else { return command.into() };
    format!("{}:***", &command[..PREFIX.len() + i + 1 + j]).into()
}

/// '_' wherever a character would not survive the daemon's shell; control
/// characters too (a newline is a second command). Whether anything changed.
fn sanitise(text: &str, unsafe_chars: &str) -> (String, bool) {
    let mut changed = false;
    let out = text
        .chars()
        .map(|c| {
            if (c as u32) < 0x20 || unsafe_chars.contains(c) {
                changed = true;
                '_'
            } else {
                c
            }
        })
        .collect();
    (out, changed)
}

/// For inside real double quotes: only quote, backslash, dollar, backtick.
pub fn safe_quoted(text: &str) -> (String, bool) {
    sanitise(text, "\"\\$`")
}

/// For a bare argument: anything the shell would read.
pub fn safe_bare(text: &str) -> (String, bool) {
    sanitise(text, "\"\\$`;&|<>()'*?[]{}#~! \t")
}

fn disabled() -> bool {
    std::env::var_os("SONIX_NO_SYSSERVER").is_some()
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::time::Duration;

    fn connect(timeout_ms: u64) -> Option<UnixStream> {
        let s = UnixStream::connect(SYSSERVER_SOCKET).ok()?;
        // Never block the startup path on a daemon that may be wedged.
        let t = Some(Duration::from_millis(timeout_ms.max(1)));
        let _ = s.set_read_timeout(t);
        let _ = s.set_write_timeout(t);
        Some(s)
    }

    pub fn available() -> bool {
        !disabled() && connect(DEFAULT_TIMEOUT_MS).is_some()
    }

    /// One command, its reply; Ok when accepted. The terminator goes over the
    /// wire too: the daemon parses with sscanf.
    pub fn request_timeout(command: &str, timeout_ms: u64) -> Result<String, String> {
        if disabled() {
            return Err(String::new());
        }
        let Some(mut s) = connect(timeout_ms) else { return Err(String::new()) };
        let shown = safe_command(command);
        let mut wire = command.as_bytes().to_vec();
        wire.push(0);
        if let Err(e) = s.write_all(&wire) {
            crate::log_err!("sysserver: sending \"{shown}\" failed: {e}");
            return Err(String::new());
        }
        let mut buf = [0u8; 1023];
        let got = match s.read(&mut buf) {
            Ok(0) => {
                crate::log_err!("sysserver: no reply to \"{shown}\": connection closed");
                return Err(String::new());
            }
            Err(e) => {
                crate::log_err!("sysserver: no reply to \"{shown}\": {e}");
                return Err(String::new());
            }
            Ok(n) => n,
        };
        // Replies may be NUL-separated; the first field is the one.
        let first = buf[..got].split(|&b| b == 0).next().unwrap_or(&[]);
        let reply = String::from_utf8_lossy(first).into_owned();
        crate::log_info!("sysserver: \"{shown}\" -> \"{reply}\"");
        if reply_ok(&reply) {
            Ok(reply)
        } else {
            Err(reply)
        }
    }

    /// Listens for the daemon's (and bluetoothd's) notifications; `cb` runs on
    /// the listener thread once per message. A second call does nothing.
    pub fn listen(cb: fn(&str)) {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
        static LISTENING: AtomicBool = AtomicBool::new(false);
        if disabled() || LISTENING.load(Relaxed) {
            return;
        }
        // A node left by a previous run (or the stock player) would make bind
        // fail against a corpse.
        let _ = std::fs::remove_file(SYSCLIENT_SOCKET);
        let listener = match UnixListener::bind(SYSCLIENT_SOCKET) {
            Ok(l) => l,
            Err(e) => {
                crate::log_err!("sysclient: cannot bind {SYSCLIENT_SOCKET}: {e}");
                return;
            }
        };
        LISTENING.store(true, Relaxed);
        let spawned = std::thread::Builder::new().name("sysclient".into()).spawn(move || {
            crate::core::thread::be_background(Some("sysclient"));
            let mut transient: Option<i32> = None;
            loop {
                let mut client = match listener.accept() {
                    Ok((c, _)) => c,
                    Err(e) => {
                        let errno = e.raw_os_error().unwrap_or(0);
                        if errno == libc::EINTR {
                            continue;
                        }
                        // Only a dead socket ends this thread: it is the only
                        // writer of the Bluetooth audio state.
                        let fatal = [libc::EBADF, libc::EINVAL, libc::ENOTSOCK, libc::EOPNOTSUPP].contains(&errno);
                        if fatal {
                            crate::log_err!("sysclient: accept failed for good: {e}");
                            break;
                        }
                        if transient != Some(errno) {
                            transient = Some(errno);
                            crate::log_err!("sysclient: accept failed: {e}; retrying");
                        }
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                };
                transient = None;
                let mut buf = [0u8; 1023];
                if let Ok(got) = client.read(&mut buf) {
                    if got > 0 {
                        // Past the first NUL is a second message in the packet.
                        for m in buf[..got].split(|&b| b == 0) {
                            if m.is_empty() {
                                break;
                            }
                            cb(&String::from_utf8_lossy(m));
                        }
                        // The stock player answers two bytes before closing.
                        let _ = client.write_all(b"\0\0");
                    }
                }
            }
            LISTENING.store(false, Relaxed);
        });
        if spawned.is_ok() {
            crate::log_info!("sysclient: listening on {SYSCLIENT_SOCKET} for daemon notifications");
        } else {
            LISTENING.store(false, Relaxed);
        }
    }
}

#[cfg(not(unix))]
mod imp {
    pub fn available() -> bool {
        false
    }
    pub fn request_timeout(_: &str, _: u64) -> Result<String, String> {
        Err(String::new())
    }
    pub fn listen(_: fn(&str)) {}
}

pub use imp::{available, listen, request_timeout};

/// Blocks up to two seconds: never from the interface thread.
pub fn request(command: &str) -> Result<String, String> {
    request_timeout(command, DEFAULT_TIMEOUT_MS)
}

/// Asks sys_server to mount `device` on `mount_point`.
pub fn mount(device: &str, mount_point: &str) -> bool {
    request(&format!("MOUNT:MOUNT:{device} {mount_point}")).is_ok()
}

pub fn umount(mount_point: &str) -> bool {
    request(&format!("MOUNT:UMOUNT:{mount_point}")).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_and_quoting() {
        assert!(reply_ok("OK"));
        assert!(reply_ok("BT:PAIR:OK"));
        assert!(!reply_ok("FAIL"));
        assert!(!reply_ok("BT:OK:FAIL"));
        assert!(!reply_ok(""));
        assert_eq!(safe_command("WIFI:SSID_CONNECT:wlan0:home:secret:x"), "WIFI:SSID_CONNECT:wlan0:home:***");
        assert_eq!(safe_command("WIFI:SSID_CONNECT:wlan0"), "WIFI:SSID_CONNECT:wlan0");
        assert_eq!(safe_command("MOUNT:UMOUNT:/mnt"), "MOUNT:UMOUNT:/mnt");
        assert_eq!(safe_quoted("my \"R1\" $x"), ("my _R1_ _x".into(), true));
        assert_eq!(safe_bare("Sonix R1"), ("Sonix_R1".into(), true));
        assert_eq!(safe_bare("SonixR1"), ("SonixR1".into(), false));
    }
}
