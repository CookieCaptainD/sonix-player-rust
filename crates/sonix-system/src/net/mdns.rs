//! `src/system/net/mdns.c`: a minimal multicast-DNS responder, so the Wi-Fi
//! transfer page is reachable as http://<name>.local. It answers exactly one
//! question: the A record for that name. No service advertisement, no IPv6,
//! no conflict probing (the firmware has no responder that can be asked).

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::Duration;

const MDNS_GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const MDNS_PORT: u16 = 5353;
/// RFC 6762's recommendation for host records.
const MDNS_TTL: u32 = 120;
const MDNS_BUF: usize = 1500;
const DNS_TYPE_A: u16 = 1;
const DNS_TYPE_ANY: u16 = 255;
const DNS_CLASS_IN: u16 = 1;
/// The owner is the only publisher: everyone else's cache drops theirs.
const DNS_CACHE_FLUSH: u16 = 0x8000;
/// The querier wants the answer straight back.
const DNS_UNICAST_RESPONSE: u16 = 0x8000;

struct Host {
    full: String,
    port: u16,
}

static HOST: Mutex<Host> = Mutex::new(Host { full: String::new(), port: 0 });
static RUNNING: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);

fn host() -> std::sync::MutexGuard<'static, Host> {
    HOST.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------
// DNS names
// ---------------------------------------------------------------------------

/// The dotted name at `at`, and the offset just past it. Compression
/// pointers are followed (with a budget against loops) although a question
/// should not use them.
fn read_name(buf: &[u8], mut at: usize) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut budget = 32;
    let mut after: Option<usize> = None;
    while at < buf.len() {
        let label = buf[at] as usize;
        if label == 0 {
            return Some((out, after.unwrap_or(at + 1)));
        }
        if label & 0xC0 == 0xC0 {
            budget -= 1;
            if at + 1 >= buf.len() || budget <= 0 {
                return None;
            }
            after.get_or_insert(at + 2);
            at = ((label & 0x3F) << 8) | buf[at + 1] as usize;
            continue;
        }
        if label & 0xC0 != 0 || at + 1 + label > buf.len() {
            return None;
        }
        if !out.is_empty() {
            out.push('.');
        }
        out.push_str(&String::from_utf8_lossy(&buf[at + 1..at + 1 + label]));
        at += 1 + label;
    }
    None
}

/// The wire form, uncompressed.
fn write_name(out: &mut Vec<u8>, name: &str) -> Option<()> {
    for part in name.split('.') {
        if part.is_empty() || part.len() > 63 {
            return None;
        }
        out.push(part.len() as u8);
        out.extend_from_slice(part.as_bytes());
    }
    out.push(0);
    Some(())
}

/// One answer: this name, an A record, this address.
fn build_answer(id: u16, name: &str, address: Ipv4Addr) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(64);
    for v in [id, 0x8400, 0, 1, 0, 0] {
        out.extend_from_slice(&v.to_be_bytes());
    }
    write_name(&mut out, name)?;
    out.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
    out.extend_from_slice(&(DNS_CLASS_IN | DNS_CACHE_FLUSH).to_be_bytes());
    out.extend_from_slice(&MDNS_TTL.to_be_bytes());
    out.extend_from_slice(&4u16.to_be_bytes());
    out.extend_from_slice(&address.octets());
    (out.len() <= MDNS_BUF).then_some(out)
}

fn get16(buf: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([buf[at], buf[at + 1]])
}

/// The reply and whether it goes straight back, or None when the query is
/// not about this host.
fn handle_query(input: &[u8], address: Ipv4Addr, name: &str) -> Option<(Vec<u8>, bool)> {
    if input.len() < 12 || get16(input, 2) & 0x8000 != 0 {
        return None; // too short, or a response
    }
    let id = get16(input, 0);
    let mut at = 12;
    for _ in 0..get16(input, 4) {
        let (asked, next) = read_name(input, at)?;
        if next + 4 > input.len() {
            return None;
        }
        let qtype = get16(input, next);
        let qclass = get16(input, next + 2);
        at = next + 4;
        if qclass & 0x7FFF != DNS_CLASS_IN || (qtype != DNS_TYPE_A && qtype != DNS_TYPE_ANY) {
            continue;
        }
        if !asked.eq_ignore_ascii_case(name) {
            continue;
        }
        return Some((build_answer(id, name, address)?, qclass & DNS_UNICAST_RESPONSE != 0));
    }
    None
}

// ---------------------------------------------------------------------------
// the socket
// ---------------------------------------------------------------------------

/// The wireless interface's IPv4, asked of the kernel at the moment of need.
#[cfg(unix)]
fn local_address() -> Option<Ipv4Addr> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return None;
    }
    let mut found = None;
    'want: for want in ["wlan0", "wlan1", "eth0"] {
        let mut p = list;
        while !p.is_null() {
            let ifa = unsafe { &*p };
            p = ifa.ifa_next;
            if ifa.ifa_addr.is_null() || unsafe { (*ifa.ifa_addr).sa_family } as i32 != libc::AF_INET {
                continue;
            }
            if unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }.to_bytes() != want.as_bytes() {
                continue;
            }
            let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
            found = Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
            break 'want;
        }
    }
    unsafe { libc::freeifaddrs(list) };
    found
}

#[cfg(not(unix))]
fn local_address() -> Option<Ipv4Addr> {
    None
}

/// Port 5353 shared with every other responder (SO_REUSEPORT), the group
/// joined on this interface's address, not one the kernel picks.
#[cfg(unix)]
fn open_socket(address: Ipv4Addr) -> Option<UdpSocket> {
    use std::os::fd::FromRawFd;
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        crate::log_err!("mdns: socket: {}", std::io::Error::last_os_error());
        return None;
    }
    let sock = unsafe { UdpSocket::from_raw_fd(fd) };
    let on: libc::c_int = 1;
    for opt in [libc::SO_REUSEADDR, libc::SO_REUSEPORT] {
        unsafe {
            libc::setsockopt(fd, libc::SOL_SOCKET, opt, (&on as *const libc::c_int).cast(), 4);
        }
    }
    let addr = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: MDNS_PORT.to_be(),
        sin_addr: libc::in_addr { s_addr: 0 },
        sin_zero: [0; 8],
    };
    let rc = unsafe {
        libc::bind(fd, (&addr as *const libc::sockaddr_in).cast(), std::mem::size_of::<libc::sockaddr_in>() as _)
    };
    if rc != 0 {
        crate::log_info!("mdns: cannot bind :{MDNS_PORT}: {}", std::io::Error::last_os_error());
        return None;
    }
    if let Err(e) = sock.join_multicast_v4(&MDNS_GROUP, &address) {
        crate::log_info!("mdns: cannot join {MDNS_GROUP}: {e}");
        return None;
    }
    // 255, as RFC 6762 requires.
    let _ = sock.set_multicast_ttl_v4(255);
    let out_if = libc::in_addr { s_addr: u32::from(address).to_be() };
    unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_IP,
            libc::IP_MULTICAST_IF,
            (&out_if as *const libc::in_addr).cast(),
            std::mem::size_of::<libc::in_addr>() as _,
        );
    }
    let _ = sock.set_read_timeout(Some(Duration::from_millis(1000)));
    Some(sock)
}

#[cfg(not(unix))]
fn open_socket(_: Ipv4Addr) -> Option<UdpSocket> {
    None
}

fn to_group(sock: &UdpSocket, packet: &[u8]) {
    let _ = sock.send_to(packet, SocketAddrV4::new(MDNS_GROUP, MDNS_PORT));
}

fn responder() {
    let mut sock: Option<UdpSocket> = None;
    let mut bound: Option<Ipv4Addr> = None;
    while !STOP.load(Relaxed) {
        // No address, or it moved: answering with an old one is worse than silence.
        let Some(address) = local_address() else {
            sock = None;
            bound = None;
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };
        if sock.is_none() || bound != Some(address) {
            sock = open_socket(address);
            let Some(s) = &sock else {
                std::thread::sleep(Duration::from_millis(1000));
                continue;
            };
            bound = Some(address);
            let (name, port) = {
                let h = host();
                (h.full.clone(), h.port)
            };
            crate::log_info!("mdns: answering for {name} at {address} (port {port})");
            // Said twice before being asked: a browser that had the page open
            // picks up the new address without timing out first.
            if let Some(packet) = build_answer(0, &name, address) {
                to_group(s, &packet);
                std::thread::sleep(Duration::from_millis(150));
                to_group(s, &packet);
            }
        }
        let s = sock.as_ref().unwrap();
        let mut input = [0u8; MDNS_BUF];
        let Ok((got, from)) = s.recv_from(&mut input) else { continue };
        let name = host().full.clone();
        if got == 0 || name.is_empty() {
            continue;
        }
        if let Some((reply, unicast)) = handle_query(&input[..got], address, &name) {
            if unicast {
                let _ = s.send_to(&reply, from);
            } else {
                to_group(s, &reply);
            }
        }
    }
    RUNNING.store(false, Relaxed);
}

// ---------------------------------------------------------------------------
// public
// ---------------------------------------------------------------------------

/// Starts answering for "<name>.local"; a second call replaces the name.
pub fn start(name: &str, port: u16) -> bool {
    if name.is_empty() {
        return false;
    }
    {
        let mut h = host();
        h.full = format!("{name}.local");
        h.port = port;
    }
    if RUNNING.load(Relaxed) {
        return true; // it answers for the new name now
    }
    STOP.store(false, Relaxed);
    RUNNING.store(true, Relaxed);
    if std::thread::Builder::new().name("mdns".into()).spawn(responder).is_err() {
        crate::log_err!("mdns: no thread");
        RUNNING.store(false, Relaxed);
        return false;
    }
    true
}

/// Stops answering. The thread wakes at least once a second; bounded anyway.
pub fn stop() {
    if !RUNNING.load(Relaxed) {
        return;
    }
    STOP.store(true, Relaxed);
    for _ in 0..30 {
        if !RUNNING.load(Relaxed) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    host().full.clear();
}

pub fn running() -> bool {
    RUNNING.load(Relaxed)
}

/// "<name>.local", or empty.
pub fn hostname() -> String {
    host().full.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(name: &str, qtype: u16, qclass: u16) -> Vec<u8> {
        let mut q = vec![0x12, 0x34, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        write_name(&mut q, name).unwrap();
        q.extend_from_slice(&qtype.to_be_bytes());
        q.extend_from_slice(&qclass.to_be_bytes());
        q
    }

    #[test]
    fn answers_its_own_name_only() {
        let me = Ipv4Addr::new(192, 168, 1, 7);
        let (reply, unicast) = handle_query(&query("Sonix-Transfer.local", 1, 1), me, "sonix-transfer.local").unwrap();
        assert!(!unicast);
        assert_eq!(&reply[..4], &[0x12, 0x34, 0x84, 0x00]);
        assert_eq!(&reply[reply.len() - 4..], &[192, 168, 1, 7]);
        let (name, end) = read_name(&reply, 12).unwrap();
        assert_eq!(name, "sonix-transfer.local");
        assert_eq!(get16(&reply, end + 2), DNS_CLASS_IN | DNS_CACHE_FLUSH);
        let (_, unicast) = handle_query(&query("sonix-transfer.local", 255, 0x8001), me, "sonix-transfer.local").unwrap();
        assert!(unicast);
        assert!(handle_query(&query("other.local", 1, 1), me, "sonix-transfer.local").is_none());
        assert!(handle_query(&query("sonix-transfer.local", 28, 1), me, "sonix-transfer.local").is_none());
    }

    #[test]
    fn names_follow_pointers_and_stop_loops() {
        // "a.b" at 0, then a pointer back to it at 5.
        let buf = [1, b'a', 1, b'b', 0, 0xC0, 0x00];
        assert_eq!(read_name(&buf, 5), Some(("a.b".into(), 7)));
        let looped = [0xC0, 0x00];
        assert_eq!(read_name(&looped, 0), None);
    }
}
