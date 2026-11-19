//! `src/system/bluetooth/dbuslite.c`: exactly the part of D-Bus this player
//! needs (libdbus is not in the sysroot): EXTERNAL auth, Hello, one pending
//! call at a time, incoming calls and signals dispatched on a reader thread,
//! file descriptors received on request, and the padded wire format for the
//! types the media player and bluez interfaces use.

use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub const TYPE_METHOD_CALL: u8 = 1;
pub const TYPE_METHOD_RETURN: u8 = 2;
pub const TYPE_ERROR: u8 = 3;
pub const TYPE_SIGNAL: u8 = 4;

const SOCKET_PATHS: [&str; 2] = ["/var/run/dbus/system_bus_socket", "/run/dbus/system_bus_socket"];
/// GetManagedObjects on a card with a dozen devices is big; past this the
/// peer is not something to talk to.
const READ_BUF_MAX: usize = 512 * 1024;
const WRITE_BUF_MAX: usize = 16 * 1024;
const FDS_MAX: usize = 4;

fn host_big_endian() -> bool {
    cfg!(target_endian = "big")
}

/// The alignment a type starts at (an array's elements: after the length).
fn align_of(sig: &str) -> usize {
    match sig.as_bytes().first() {
        Some(b'y' | b'g' | b'v') => 1,
        Some(b'n' | b'q') => 2,
        Some(b'x' | b't' | b'd' | b'(' | b'{') => 8,
        _ => 4,
    }
}

// ---------------------------------------------------------------------------
// The writer: offsets count from the start of the body, so `buf.len()` is all
// the padding needs.
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct Writer {
    buf: Vec<u8>,
    overflow: bool,
}

impl Writer {
    fn pad(&mut self, align: usize) {
        while self.buf.len() % align != 0 {
            self.raw(&[0]);
        }
    }

    fn raw(&mut self, b: &[u8]) {
        if self.buf.len() + b.len() > WRITE_BUF_MAX {
            self.overflow = true;
        } else {
            self.buf.extend_from_slice(b);
        }
    }

    pub fn byte(&mut self, v: u8) {
        self.raw(&[v]);
    }

    pub fn u16(&mut self, v: u16) {
        self.pad(2);
        self.raw(&v.to_ne_bytes());
    }

    pub fn u32(&mut self, v: u32) {
        self.pad(4);
        self.raw(&v.to_ne_bytes());
    }

    /// A 32-bit word, 0 or 1.
    pub fn bool(&mut self, v: bool) {
        self.u32(v as u32);
    }

    pub fn i64(&mut self, v: i64) {
        self.pad(8);
        self.raw(&v.to_ne_bytes());
    }

    /// Length, bytes, and a terminator the length does not count.
    pub fn string(&mut self, v: &str) {
        self.u32(v.len() as u32);
        self.raw(v.as_bytes());
        self.raw(&[0]);
    }

    pub fn path(&mut self, v: &str) {
        self.string(v);
    }

    /// One byte of length, no padding.
    pub fn signature(&mut self, v: &str) {
        self.byte(v.len() as u8);
        self.raw(v.as_bytes());
        self.raw(&[0]);
    }

    /// An array of `elem_sig`: whatever `f` writes is its content.
    pub fn array(&mut self, elem_sig: &str, f: impl FnOnce(&mut Writer)) {
        self.u32(0);
        let len_at = self.buf.len() - 4;
        self.pad(align_of(elem_sig));
        let body_at = self.buf.len();
        f(self);
        if !self.overflow && len_at + 4 <= self.buf.len() {
            let len = (self.buf.len() - body_at) as u32;
            self.buf[len_at..len_at + 4].copy_from_slice(&len.to_ne_bytes());
        }
    }

    /// {sv}: a dict entry is a struct, on eight bytes.
    fn dict_key(&mut self, key: &str, value_sig: &str) {
        self.pad(8);
        self.string(key);
        self.signature(value_sig);
    }

    pub fn dict_string(&mut self, key: &str, v: &str) {
        self.dict_key(key, "s");
        self.string(v);
    }

    pub fn dict_path(&mut self, key: &str, v: &str) {
        self.dict_key(key, "o");
        self.path(v);
    }

    pub fn dict_bool(&mut self, key: &str, v: bool) {
        self.dict_key(key, "b");
        self.bool(v);
    }

    pub fn dict_i64(&mut self, key: &str, v: i64) {
        self.dict_key(key, "x");
        self.i64(v);
    }

    /// A variant holding an array of strings (empty means "no value").
    pub fn dict_strings(&mut self, key: &str, values: &[&str]) {
        self.dict_key(key, "as");
        self.array("s", |w| values.iter().for_each(|v| w.string(v)));
    }

    /// The key and the value's signature; the caller writes the value next.
    pub fn dict_variant_begin(&mut self, key: &str, value_sig: &str) {
        self.dict_key(key, value_sig);
    }

    pub fn variant_string(&mut self, v: &str) {
        self.signature("s");
        self.string(v);
    }

    pub fn variant_bool(&mut self, v: bool) {
        self.signature("b");
        self.bool(v);
    }

    pub fn variant_u16(&mut self, v: u16) {
        self.signature("q");
        self.u16(v);
    }

    pub fn variant_u32(&mut self, v: u32) {
        self.signature("u");
        self.u32(v);
    }

    pub fn bytes(&self) -> &[u8] {
        &self.buf
    }
}

// ---------------------------------------------------------------------------
// The reader: once something does not fit, every read after it is a no-op.
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct Reader<'a> {
    data: &'a [u8],
    at: usize,
    big_endian: bool,
    pub bad: bool,
}

pub struct ArrayIter {
    end: usize,
    align: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8], big_endian: bool) -> Reader<'a> {
        Reader { data, at: 0, big_endian, bad: false }
    }

    fn pad(&mut self, align: usize) {
        while self.at % align != 0 {
            if self.at >= self.data.len() {
                self.bad = true;
                return;
            }
            self.at += 1;
        }
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.bad || self.at + n > self.data.len() {
            self.bad = true;
            return None;
        }
        let s = &self.data[self.at..self.at + n];
        self.at += n;
        Some(s)
    }

    pub fn byte(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    pub fn u16(&mut self) -> Option<u16> {
        self.pad(2);
        let b: [u8; 2] = self.take(2)?.try_into().ok()?;
        Some(if self.big_endian { u16::from_be_bytes(b) } else { u16::from_le_bytes(b) })
    }

    pub fn u32(&mut self) -> Option<u32> {
        self.pad(4);
        let b: [u8; 4] = self.take(4)?.try_into().ok()?;
        Some(if self.big_endian { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) })
    }

    pub fn bool(&mut self) -> Option<bool> {
        self.u32().map(|v| v != 0)
    }

    pub fn i64(&mut self) -> Option<i64> {
        self.pad(8);
        let b: [u8; 8] = self.take(8)?.try_into().ok()?;
        Some(if self.big_endian { i64::from_be_bytes(b) } else { i64::from_le_bytes(b) })
    }

    pub fn string(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        let b = self.take(len + 1)?;
        Some(String::from_utf8_lossy(&b[..len]).into_owned())
    }

    pub fn signature(&mut self) -> Option<String> {
        let len = self.byte()? as usize;
        let b = self.take(len + 1)?;
        Some(String::from_utf8_lossy(&b[..len]).into_owned())
    }

    /// The element signature is needed before the first element: the
    /// content starts at its alignment, after the (uncounted) padding.
    pub fn array_begin(&mut self, elem_sig: &str) -> Option<ArrayIter> {
        let len = self.u32()? as usize;
        let align = align_of(elem_sig);
        self.pad(align);
        if self.bad || self.at + len > self.data.len() {
            self.bad = true;
            return None;
        }
        Some(ArrayIter { end: self.at + len, align })
    }

    pub fn more(&mut self, it: &ArrayIter) -> bool {
        if self.bad || self.at >= it.end {
            return false;
        }
        self.pad(it.align);
        !self.bad && self.at < it.end
    }

    /// Steps over one complete value of `sig`, whatever it holds.
    pub fn skip(&mut self, sig: &str) -> bool {
        if self.bad {
            return false;
        }
        let Some(&c) = sig.as_bytes().first() else { return true };
        let ok = match c {
            b'y' => self.byte().is_some(),
            b'n' | b'q' => self.u16().is_some(),
            b'b' | b'i' | b'u' | b'h' => self.u32().is_some(),
            b'x' | b't' | b'd' => self.i64().is_some(),
            b's' | b'o' => self.string().is_some(),
            b'g' => self.signature().is_some(),
            b'v' => self.signature().is_some_and(|inner| self.skip(&inner)),
            b'a' => {
                let elem = &sig[1..sig_first_len(sig)];
                match self.array_begin(elem) {
                    Some(it) => {
                        while self.more(&it) {
                            if !self.skip(elem) {
                                return false;
                            }
                        }
                        true
                    }
                    None => false,
                }
            }
            b'(' | b'{' => {
                self.pad(8);
                let inner = &sig[1..sig_first_len(sig).saturating_sub(1).max(1)];
                let mut at = 0;
                while at < inner.len() {
                    let n = sig_first_len(&inner[at..]);
                    if n == 0 || !self.skip(&inner[at..at + n]) {
                        self.bad = true;
                        return false;
                    }
                    at += n;
                }
                true
            }
            _ => {
                self.bad = true; // a type this client cannot measure
                false
            }
        };
        ok && !self.bad
    }
}

/// How many characters of `sig` make its first complete type.
fn sig_first_len(sig: &str) -> usize {
    let b = sig.as_bytes();
    let mut n = 0;
    while n < b.len() && b[n] == b'a' {
        n += 1;
    }
    if n >= b.len() {
        return n;
    }
    if b[n] == b'(' || b[n] == b'{' {
        let mut depth = 0;
        while n < b.len() {
            match b[n] {
                b'(' | b'{' => depth += 1,
                b')' | b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return n + 1;
                    }
                }
                _ => {}
            }
            n += 1;
        }
        return n;
    }
    n + 1
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

/// One incoming message; the body borrows the reader thread's buffer.
pub struct Msg<'a> {
    pub kind: u8,
    pub serial: u32,
    pub reply_serial: u32,
    pub path: String,
    pub interface: String,
    /// The member, or the error name of an error.
    pub member: String,
    pub sender: String,
    pub signature: String,
    pub body: &'a [u8],
    pub big_endian: bool,
    pub unix_fds: u32,
    fds: Mutex<Vec<Option<OwnedFd>>>,
}

impl Msg<'_> {
    pub fn reader(&self) -> Reader<'_> {
        Reader::new(self.body, self.big_endian)
    }

    /// Descriptor `index` of this message, now the caller's to close. The
    /// ones not taken close when the handler returns.
    pub fn take_fd(&self, index: u32) -> Option<OwnedFd> {
        self.fds.lock().unwrap_or_else(|e| e.into_inner()).get_mut(index as usize)?.take()
    }
}

/// The header fields this client acts on.
fn parse_fields(m: &mut Msg, data: &[u8], big_endian: bool) {
    let mut r = Reader::new(data, big_endian);
    while r.at < data.len() && !r.bad {
        r.pad(8);
        let Some(code) = r.byte() else { break };
        let Some(sig) = r.signature() else { break };
        match sig.as_str() {
            "s" | "o" => {
                let Some(v) = r.string() else { return };
                match code {
                    1 => m.path = v,
                    2 => m.interface = v,
                    3 | 4 => m.member = v, // 4: an error name
                    7 => m.sender = v,
                    _ => {}
                }
            }
            "g" => {
                let Some(v) = r.signature() else { return };
                if code == 8 {
                    m.signature = v;
                }
            }
            "u" => {
                let Some(v) = r.u32() else { return };
                match code {
                    5 => m.reply_serial = v,
                    9 => m.unix_fds = v,
                    _ => {}
                }
            }
            _ => return, // a type this client does not read
        }
    }
}

/// The header for a body: fixed part, the (yv) fields, padding to eight.
#[allow(clippy::too_many_arguments)]
fn header(
    kind: u8,
    serial: u32,
    body_len: usize,
    path: &str,
    interface: &str,
    member: &str,
    error: &str,
    reply_serial: u32,
    destination: &str,
    signature: &str,
) -> Writer {
    let mut h = Writer::default();
    h.byte(if host_big_endian() { b'B' } else { b'l' });
    h.byte(kind);
    h.byte(0); // replies wanted, no auto-start
    h.byte(1);
    h.u32(body_len as u32);
    h.u32(serial);
    h.array("(yv)", |h| {
        let mut field = |code: u8, sig: &str, write: &dyn Fn(&mut Writer)| {
            h.pad(8);
            h.byte(code);
            h.signature(sig);
            write(h);
        };
        if !path.is_empty() {
            field(1, "o", &|w| w.path(path));
        }
        if !interface.is_empty() {
            field(2, "s", &|w| w.string(interface));
        }
        if !member.is_empty() {
            field(3, "s", &|w| w.string(member));
        }
        if !error.is_empty() {
            field(4, "s", &|w| w.string(error));
        }
        if reply_serial != 0 {
            field(5, "u", &|w| w.u32(reply_serial));
        }
        if !destination.is_empty() {
            field(6, "s", &|w| w.string(destination));
        }
        if !signature.is_empty() {
            field(8, "g", &|w| w.signature(signature));
        }
    });
    h.pad(8);
    h
}

// ---------------------------------------------------------------------------
// The connection
// ---------------------------------------------------------------------------

pub type CallHandler = Box<dyn Fn(&Conn, &Msg) + Send + Sync>;
/// Must not make a call of its own: the reply would need this thread.
pub type SignalHandler = Box<dyn Fn(&Conn, &Msg) + Send + Sync>;

#[derive(Default)]
struct ReplyState {
    waiting: u32,
    arrived: bool,
    ok: bool,
    error: String,
    body: Vec<u8>,
    big_endian: bool,
}

pub struct Inner {
    sock: UnixStream,
    alive: AtomicBool,
    stopping: AtomicBool,
    /// One message on the wire at a time; the next serial.
    write: Mutex<u32>,
    /// One call waiting at a time.
    call_lock: Mutex<()>,
    reply: Mutex<ReplyState>,
    reply_cond: Condvar,
    on_call: Option<CallHandler>,
    on_signal: Mutex<Option<Arc<SignalHandler>>>,
    reader: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// What Hello answered.
    unique_name: Mutex<String>,
}

#[derive(Clone)]
pub struct Conn(Arc<Inner>);

/// A method return's body, for the calls whose answer is the point.
pub struct Reply {
    pub body: Vec<u8>,
    pub big_endian: bool,
}

impl Reply {
    pub fn reader(&self) -> Reader<'_> {
        Reader::new(&self.body, self.big_endian)
    }
}

fn read_line(s: &mut UnixStream) -> Option<String> {
    use std::io::Read;
    let mut line = Vec::new();
    let mut c = [0u8];
    loop {
        if s.read_exact(&mut c).is_err() {
            return None;
        }
        if c[0] == b'\n' {
            while line.last() == Some(&b'\r') {
                line.pop();
            }
            return Some(String::from_utf8_lossy(&line).into_owned());
        }
        if line.len() < 255 {
            line.push(c[0]);
        }
    }
}

/// EXTERNAL: the kernel vouches for the uid; it goes as hex of its decimal
/// digits. The leading NUL is the byte a unix socket conversation needs.
fn authenticate(s: &mut UnixStream, want_fds: bool) -> bool {
    let uid = unsafe { libc::geteuid() }.to_string();
    let hex: String = uid.bytes().map(|b| format!("{b:02x}")).collect();
    if s.write_all(b"\0").is_err() || s.write_all(format!("AUTH EXTERNAL {hex}\r\n").as_bytes()).is_err() {
        return false;
    }
    match read_line(s) {
        Some(l) if l.starts_with("OK") => {}
        l => {
            crate::log_err!("dbus: authentication refused ({})", l.unwrap_or_default());
            return false;
        }
    }
    if want_fds {
        let agreed = s.write_all(b"NEGOTIATE_UNIX_FD\r\n").is_ok() && read_line(s).is_some_and(|l| l.starts_with("AGREE_UNIX_FD"));
        if !agreed {
            crate::log_err!("dbus: the daemon will not pass descriptors");
            return false;
        }
    }
    s.write_all(b"BEGIN\r\n").is_ok()
}

/// read_exact with SCM_RIGHTS descriptors kept (past FDS_MAX closed).
fn read_all_fds(fd: i32, buf: &mut [u8], fds: &mut Vec<Option<OwnedFd>>) -> bool {
    let mut got = 0;
    while got < buf.len() {
        let mut iov = libc::iovec { iov_base: buf[got..].as_mut_ptr().cast(), iov_len: buf.len() - got };
        let mut control = [0u64; 8]; // room for CMSG_SPACE(4 ints), aligned
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = std::mem::size_of_val(&control) as _;
        let n = unsafe { libc::recvmsg(fd, &mut msg, 0) };
        if n <= 0 {
            if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return false;
        }
        unsafe {
            let mut cm = libc::CMSG_FIRSTHDR(&msg);
            while !cm.is_null() {
                if (*cm).cmsg_level == libc::SOL_SOCKET && (*cm).cmsg_type == libc::SCM_RIGHTS {
                    let count = ((*cm).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / std::mem::size_of::<i32>();
                    let data = libc::CMSG_DATA(cm) as *const i32;
                    for i in 0..count {
                        let rfd = std::ptr::read_unaligned(data.add(i));
                        if fds.len() < FDS_MAX {
                            libc::fcntl(rfd, libc::F_SETFD, libc::FD_CLOEXEC);
                            fds.push(Some(OwnedFd::from_raw_fd(rfd)));
                        } else {
                            libc::close(rfd);
                        }
                    }
                }
                cm = libc::CMSG_NXTHDR(&msg, cm);
            }
        }
        got += n as usize;
    }
    true
}

fn reader_loop(conn: Conn) {
    let c = &conn.0;
    let fd = c.sock.as_raw_fd();
    let mut buf: Vec<u8> = Vec::new();
    while !c.stopping.load(SeqCst) {
        let mut fds = Vec::new();
        let mut head = [0u8; 16];
        if !read_all_fds(fd, &mut head, &mut fds) {
            break;
        }
        let be = head[0] == b'B';
        let word = |i: usize| {
            let b: [u8; 4] = head[i..i + 4].try_into().unwrap();
            if be {
                u32::from_be_bytes(b)
            } else {
                u32::from_le_bytes(b)
            }
        };
        let (body_len, serial, fields_len) = (word(4) as usize, word(8), word(12) as usize);
        // The body starts on eight, counted with the 16-byte header.
        let body_at = (16 + fields_len + 7) & !7;
        let total = body_at - 16 + body_len;
        if total > READ_BUF_MAX {
            crate::log_err!("dbus: {total} byte message, over the limit: closing");
            break;
        }
        buf.resize(total, 0);
        if total > 0 && !read_all_fds(fd, &mut buf, &mut fds) {
            break;
        }
        let mut m = Msg {
            kind: head[1],
            serial,
            reply_serial: 0,
            path: String::new(),
            interface: String::new(),
            member: String::new(),
            sender: String::new(),
            signature: String::new(),
            body: &buf[body_at - 16..],
            big_endian: be,
            unix_fds: 0,
            fds: Mutex::new(fds),
        };
        parse_fields(&mut m, &buf[..fields_len], be);
        if m.kind == TYPE_METHOD_RETURN || m.kind == TYPE_ERROR {
            let mut r = c.reply.lock().unwrap_or_else(|e| e.into_inner());
            if r.waiting != 0 && m.reply_serial == r.waiting {
                r.arrived = true;
                r.ok = m.kind == TYPE_METHOD_RETURN;
                r.error = if m.kind == TYPE_ERROR { m.member.clone() } else { String::new() };
                // The text says more than the name ("Host is down"); after
                // it, so a search for the name still finds it.
                if m.kind == TYPE_ERROR && m.signature.starts_with('s') {
                    if let Some(t) = m.reader().string().filter(|t| !t.is_empty()) {
                        let t: String = t.chars().take(95).collect();
                        r.error = format!("{}: {t}", r.error);
                    }
                }
                r.body = m.body.to_vec();
                r.big_endian = be;
                c.reply_cond.notify_all();
            }
            continue;
        }
        if m.kind == TYPE_METHOD_CALL {
            if let Some(h) = &c.on_call {
                h(&conn, &m);
            }
        } else if m.kind == TYPE_SIGNAL {
            let h = c.on_signal.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(h) = h {
                h(&conn, &m);
            }
        }
    }
    // Whoever waits for a reply will not get one.
    let _r = c.reply.lock().unwrap_or_else(|e| e.into_inner());
    c.alive.store(false, SeqCst);
    c.reply_cond.notify_all();
}

impl Conn {
    /// The system bus (or DBUS_SYSTEM_BUS_ADDRESS, or `address`), authenticated
    /// and named by Hello. None when it is not there or refuses.
    pub fn connect_system(address: Option<&str>, on_call: Option<CallHandler>) -> Option<Conn> {
        Self::connect(address, on_call, false)
    }

    /// The same, with descriptors passed (an 'h' is then an index for
    /// Msg::take_fd).
    pub fn connect_system_fds(address: Option<&str>, on_call: Option<CallHandler>) -> Option<Conn> {
        Self::connect(address, on_call, true)
    }

    fn connect(address: Option<&str>, on_call: Option<CallHandler>, want_fds: bool) -> Option<Conn> {
        let env = std::env::var("DBUS_SYSTEM_BUS_ADDRESS").ok().filter(|s| !s.is_empty());
        let address = address.map(str::to_string).or(env);
        // Rust's sockets are close-on-exec: the daemons forked from this
        // process do not inherit them.
        let mut sock = match address {
            Some(a) => {
                let path = a.split("path=").nth(1)?.split(',').next()?.to_string();
                UnixStream::connect(path).ok()?
            }
            None => SOCKET_PATHS.iter().find_map(|p| UnixStream::connect(p).ok())?,
        };
        if !authenticate(&mut sock, want_fds) {
            return None;
        }
        let conn = Conn(Arc::new(Inner {
            sock,
            alive: AtomicBool::new(true),
            stopping: AtomicBool::new(false),
            write: Mutex::new(1),
            call_lock: Mutex::new(()),
            reply: Mutex::new(ReplyState::default()),
            reply_cond: Condvar::new(),
            on_call,
            on_signal: Mutex::new(None),
            reader: Mutex::new(None),
            unique_name: Mutex::new(String::new()),
        }));
        let reader = conn.clone();
        let handle = std::thread::Builder::new().name("dbus".into()).spawn(move || reader_loop(reader)).ok()?;
        *conn.0.reader.lock().unwrap() = Some(handle);
        // Until Hello is answered the connection has no name.
        match conn.call("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "Hello", "", |_| {}, 5000) {
            Ok(r) => *conn.0.unique_name.lock().unwrap() = r.reader().string().unwrap_or_default(),
            Err(_) => {
                crate::log_err!("dbus: no reply to Hello");
                conn.disconnect();
                return None;
            }
        }
        Some(conn)
    }

    /// The name the bus gave this connection (":1.42").
    pub fn unique_name(&self) -> String {
        self.0.unique_name.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn alive(&self) -> bool {
        self.0.alive.load(SeqCst)
    }

    /// Signals are dropped until one is installed: before the first match.
    pub fn set_signal_handler(&self, h: Option<SignalHandler>) {
        *self.0.on_signal.lock().unwrap_or_else(|e| e.into_inner()) = h.map(Arc::new);
    }

    #[allow(clippy::too_many_arguments)]
    fn send(
        &self,
        kind: u8,
        path: &str,
        interface: &str,
        member: &str,
        error: &str,
        reply_serial: u32,
        destination: &str,
        signature: &str,
        body: Writer,
    ) -> Option<u32> {
        if body.overflow {
            crate::log_err!("dbus: message too big; not sent");
            return None;
        }
        let mut serial = self.0.write.lock().unwrap_or_else(|e| e.into_inner());
        let s = *serial;
        *serial = serial.wrapping_add(1).max(1); // zero is not a serial
        let h = header(kind, s, body.buf.len(), path, interface, member, error, reply_serial, destination, signature);
        let mut sock = &self.0.sock;
        (sock.write_all(&h.buf).is_ok() && sock.write_all(&body.buf).is_ok()).then_some(s)
    }

    /// A method call and its answer within `timeout_ms`; Err carries the
    /// error name (and text), empty on a timeout or a dead connection.
    #[allow(clippy::too_many_arguments)]
    pub fn call(
        &self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        signature: &str,
        body: impl FnOnce(&mut Writer),
        timeout_ms: u64,
    ) -> Result<Reply, String> {
        let _one = self.0.call_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut w = Writer::default();
        body(&mut w);
        // Armed before the message goes out: a fast reply must find a waiter.
        // The serial is known only once sent, so the write lock is taken first.
        let mut serial_guard = self.0.write.lock().unwrap_or_else(|e| e.into_inner());
        let serial = *serial_guard;
        {
            let mut r = self.0.reply.lock().unwrap_or_else(|e| e.into_inner());
            *r = ReplyState { waiting: serial, ..ReplyState::default() };
        }
        *serial_guard = serial.wrapping_add(1).max(1);
        if w.overflow {
            crate::log_err!("dbus: message too big; not sent");
            return Err(String::new());
        }
        let h = header(TYPE_METHOD_CALL, serial, w.buf.len(), path, interface, member, "", 0, destination, signature);
        let mut sock = &self.0.sock;
        let sent = sock.write_all(&h.buf).is_ok() && sock.write_all(&w.buf).is_ok();
        drop(serial_guard);
        if !sent {
            return Err(String::new());
        }
        let deadline = std::time::Instant::now() + Duration::from_millis(if timeout_ms > 0 { timeout_ms } else { 5000 });
        let mut r = self.0.reply.lock().unwrap_or_else(|e| e.into_inner());
        while !r.arrived && self.alive() {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            r = self.0.reply_cond.wait_timeout(r, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        r.waiting = 0;
        if r.arrived && r.ok {
            Ok(Reply { body: std::mem::take(&mut r.body), big_endian: r.big_endian })
        } else {
            Err(std::mem::take(&mut r.error))
        }
    }

    /// The reply to `call` (dropped quietly by the bus when no reply was asked).
    pub fn reply(&self, call: &Msg, signature: &str, body: impl FnOnce(&mut Writer)) -> bool {
        let mut w = Writer::default();
        body(&mut w);
        self.send(TYPE_METHOD_RETURN, "", "", "", "", call.serial, &call.sender, signature, w).is_some()
    }

    pub fn error(&self, call: &Msg, name: &str, message: &str) -> bool {
        let mut w = Writer::default();
        w.string(if message.is_empty() { name } else { message });
        self.send(TYPE_ERROR, "", "", "", name, call.serial, &call.sender, "s", w).is_some()
    }

    pub fn signal(&self, path: &str, interface: &str, member: &str, signature: &str, body: impl FnOnce(&mut Writer)) -> bool {
        let mut w = Writer::default();
        body(&mut w);
        self.send(TYPE_SIGNAL, path, interface, member, "", 0, "", signature, w).is_some()
    }

    /// Without a match rule a connection receives no signals at all.
    pub fn add_match(&self, rule: &str) -> bool {
        match self.call("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "AddMatch", "s", |w| w.string(rule), 5000) {
            Ok(_) => true,
            Err(e) => {
                crate::log_err!("dbus: AddMatch refused ({}): {rule}", if e.is_empty() { "no reply" } else { &e });
                false
            }
        }
    }

    /// Shuts the socket down (that ends the reader's read) and joins it.
    pub fn disconnect(&self) {
        self.0.stopping.store(true, SeqCst);
        let _ = self.0.sock.shutdown(std::net::Shutdown::Both);
        let h = self.0.reader.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = h {
            if h.thread().id() != std::thread::current().id() {
                let _ = h.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_round_trip() {
        let mut w = Writer::default();
        w.byte(7);
        w.array("{sv}", |w| {
            w.dict_string("Title", "Song");
            w.dict_i64("Length", 123456);
            w.dict_strings("xesam:artist", &["A", "B"]);
            w.dict_bool("Shuffle", true);
        });
        w.variant_u16(42);
        let mut r = Reader::new(w.bytes(), host_big_endian());
        assert_eq!(r.byte(), Some(7));
        let it = r.array_begin("{sv}").unwrap();
        let mut keys = Vec::new();
        while r.more(&it) {
            r.pad(8);
            let k = r.string().unwrap();
            if k == "Title" {
                let sig = r.signature().unwrap();
                assert_eq!(sig, "s");
                assert_eq!(r.string().as_deref(), Some("Song"));
            } else {
                assert!(r.skip("v"), "{k}");
            }
            keys.push(k);
        }
        assert_eq!(keys, ["Title", "Length", "xesam:artist", "Shuffle"]);
        assert_eq!(r.signature().as_deref(), Some("q"));
        assert_eq!(r.u16(), Some(42));
        assert!(!r.bad);
        // The whole array skipped in one go.
        let mut r2 = Reader::new(w.bytes(), host_big_endian());
        r2.byte();
        assert!(r2.skip("a{sv}") && r2.skip("v") && !r2.bad);
        assert_eq!(sig_first_len("a{sv}s"), 5);
        assert_eq!(sig_first_len("(yv)"), 4);
    }

    /// Against a private dbus-daemon, when the machine has one: a call from
    /// one connection to the other and back, an error reply, a signal.
    #[test]
    fn live_bus() {
        let dir = std::env::temp_dir().join(format!("sonix-dbus-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("bus");
        let conf = dir.join("bus.conf");
        std::fs::write(
            &conf,
            format!(
                "<busconfig><type>session</type><listen>unix:path={}</listen><auth>EXTERNAL</auth>\
                 <policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/>\
                 <allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>",
                sock.display()
            ),
        )
        .unwrap();
        let Ok(mut daemon) = std::process::Command::new("dbus-daemon")
            .arg(format!("--config-file={}", conf.display()))
            .arg("--nofork")
            .spawn()
        else {
            return; // no dbus-daemon here
        };
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let addr = format!("unix:path={}", sock.display());
        let server = Conn::connect_system(
            Some(&addr),
            Some(Box::new(|c: &Conn, m: &Msg| {
                if m.member == "Echo" {
                    let s = m.reader().string().unwrap_or_default();
                    c.reply(m, "s", |w| w.string(&format!("echo {s}")));
                } else {
                    c.error(m, "org.sonix.Error.Nope", "not here");
                }
            })),
        )
        .expect("server connection");
        let client = Conn::connect_system(Some(&addr), None).expect("client connection");
        let name = server.unique_name();
        assert!(name.starts_with(':'));
        let r = client.call(&name, "/x", "org.sonix.T", "Echo", "s", |w| w.string("hi"), 2000).unwrap();
        assert_eq!(r.reader().string().as_deref(), Some("echo hi"));
        let e = client.call(&name, "/x", "org.sonix.T", "Other", "", |_| {}, 2000).err().unwrap();
        assert_eq!(e, "org.sonix.Error.Nope: not here");
        // A signal from the server reaches a client that matched it.
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        client.set_signal_handler(Some(Box::new(move |_c: &Conn, m: &Msg| {
            let _ = tx.lock().unwrap().send((m.member.clone(), m.reader().u32()));
        })));
        assert!(client.add_match("type='signal',interface='org.sonix.T'"));
        assert!(server.signal("/x", "org.sonix.T", "Tick", "u", |w| w.u32(7)));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), ("Tick".to_string(), Some(7)));
        client.disconnect();
        server.disconnect();
        let _ = daemon.kill();
        let _ = daemon.wait();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn header_fields() {
        let h = header(TYPE_SIGNAL, 9, 0, "/org/x", "org.x.I", "Changed", "", 0, "", "sa{sv}as");
        assert_eq!(h.buf.len() % 8, 0);
        let fields_len = u32::from_ne_bytes(h.buf[12..16].try_into().unwrap()) as usize;
        let mut m = Msg {
            kind: h.buf[1],
            serial: 9,
            reply_serial: 0,
            path: String::new(),
            interface: String::new(),
            member: String::new(),
            sender: String::new(),
            signature: String::new(),
            body: &[],
            big_endian: host_big_endian(),
            unix_fds: 0,
            fds: Mutex::new(Vec::new()),
        };
        parse_fields(&mut m, &h.buf[16..16 + fields_len], host_big_endian());
        assert_eq!((m.path.as_str(), m.interface.as_str(), m.member.as_str()), ("/org/x", "org.x.I", "Changed"));
        assert_eq!(m.signature, "sa{sv}as");
    }
}
