//! `src/system/net/http.c`: a very small HTTP/1.0 client. Plain http:// and
//! https:// (over `tls`), redirects across both, chunked/length/close
//! framing, and a streaming reader with ICY metadata for radio. Everything
//! blocks; the timeout bounds the connect and every read, so a station that
//! goes quiet cannot hold a thread for ever.

use crate::core::lang;
use std::cell::RefCell;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

pub const USER_AGENT: &str = "SonixPlayer/1.0";
pub const MAX_REDIRECTS: usize = 5;
/// The github release redirect alone carries over 5 KB of headers.
pub const HEADER_BUFFER: usize = 8192;
const PATH_MAX: usize = 2048;

thread_local! {
    // Per thread: the radio's directory worker and its playback thread must
    // not overwrite each other's reason.
    static LAST_ERROR: RefCell<String> = const { RefCell::new(String::new()) };
    static LAST_FINAL_URL: RefCell<String> = const { RefCell::new(String::new()) };
}

fn set_last_error(s: String) {
    LAST_ERROR.with(|e| *e.borrow_mut() = s);
}

fn last_error_empty() -> bool {
    LAST_ERROR.with(|e| e.borrow().is_empty())
}

/// Why this thread's last request failed, when a person could act on it.
pub fn last_error() -> Option<String> {
    LAST_ERROR.with(|e| Some(e.borrow().clone()).filter(|s| !s.is_empty()))
}

/// The URL of the last hop of this thread's last successful request (an HLS
/// manifest's relative URLs resolve against it).
pub fn last_final_url() -> String {
    LAST_FINAL_URL.with(|u| u.borrow().clone())
}

#[derive(Debug, PartialEq, Eq)]
pub struct Url {
    pub host: String,
    /// Always starts with '/'.
    pub path: String,
    pub port: u16,
    pub secure: bool,
}

/// http:// or https://, an optional user:pass@ (some stations carry one), an
/// optional port. A path too long is refused, never truncated (a cut signed
/// URL is a 403 that looks like a subscription problem).
pub fn parse_url(url: &str) -> Option<Url> {
    let lower = url.get(..8).map(str::to_ascii_lowercase).unwrap_or_default();
    let (secure, port, rest) = if lower.starts_with("http://") {
        (false, 80, &url[7..])
    } else if lower.starts_with("https://") {
        (true, 443, &url[8..])
    } else {
        return None;
    };
    let host_end = rest.find('/').unwrap_or(rest.len());
    let mut authority = &rest[..host_end];
    if let Some(at) = authority.find('@') {
        authority = &authority[at + 1..];
    }
    let (host, port) = match authority.find(':') {
        Some(c) => {
            let p: u32 = authority[c + 1..].parse().ok()?;
            if p == 0 || p > 65535 {
                return None;
            }
            (&authority[..c], p as u16)
        }
        None => (authority, port),
    };
    if host.is_empty() || host.len() >= 256 {
        return None;
    }
    let path = if host_end < rest.len() { &rest[host_end..] } else { "/" };
    if path.len() >= PATH_MAX {
        crate::log_err!("http: address too long ({} characters of path)", path.len());
        return None;
    }
    Some(Url { host: host.to_string(), path: path.to_string(), port, secure })
}

/// Percent-encoding for a path segment or a query value.
pub fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 3);
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// glibc 2.22 reads /etc/resolv.conf once per process: a lookup before the
/// Wi-Fi is up would pin "no nameservers" for good. When the file moves the
/// resolver is told to read it again.
#[cfg(target_os = "linux")]
fn dns_follow_resolv_conf() {
    use std::sync::Mutex;
    static SEEN: Mutex<Option<(i64, u64)>> = Mutex::new(None);
    extern "C" {
        fn __res_init() -> std::ffi::c_int;
    }
    use std::os::unix::fs::MetadataExt;
    let Ok(m) = std::fs::metadata("/etc/resolv.conf") else { return };
    let now = (m.mtime(), m.size());
    let changed = {
        let mut s = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let changed = *s != Some(now);
        *s = Some(now);
        changed
    };
    if changed {
        unsafe { __res_init() };
        crate::log_err!("http: /etc/resolv.conf has moved; the resolver reads it again");
    }
}

#[cfg(not(target_os = "linux"))]
fn dns_follow_resolv_conf() {}

/// IPv4 only (no IPv6 route in practice); both directions bounded.
fn connect_to(host: &str, port: u16, timeout_secs: u32) -> Option<TcpStream> {
    dns_follow_resolv_conf();
    let t = Duration::from_secs(timeout_secs.max(1) as u64);
    let addrs: Vec<SocketAddr> = match (host, port).to_socket_addrs() {
        Ok(a) => a.filter(SocketAddr::is_ipv4).collect(),
        Err(_) => Vec::new(),
    };
    if addrs.is_empty() {
        set_last_error(lang::trf("http_dns_failed", &[&host]));
        return None;
    }
    for a in addrs {
        if let Ok(s) = TcpStream::connect_timeout(&a, t) {
            let _ = s.set_read_timeout(Some(t));
            let _ = s.set_write_timeout(Some(t));
            return Some(s);
        }
    }
    set_last_error(lang::trf("http_connect_failed", &[&host, &port]));
    None
}

/// One connection, plain or wrapped: the framing code below serves both.
pub(crate) struct Conn {
    // Dropped before the socket: the close-notify needs it open.
    #[cfg(unix)]
    tls: Option<super::tls::TlsConn>,
    sock: TcpStream,
}

impl Conn {
    fn open(u: &Url, timeout_secs: u32) -> Option<Conn> {
        let Some(sock) = connect_to(&u.host, u.port, timeout_secs) else {
            crate::log_err!("http: cannot reach {}:{} ({})", u.host, u.port, last_error().unwrap_or("?".into()));
            return None;
        };
        if !u.secure {
            return Some(Conn {
                #[cfg(unix)]
                tls: None,
                sock,
            });
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            match super::tls::client(sock.as_raw_fd(), &u.host) {
                Ok(t) => Some(Conn { tls: Some(t), sock }),
                Err(err) => {
                    crate::log_err!("http: TLS to {} failed: {}", u.host, if err.is_empty() { "?" } else { &err });
                    if !err.is_empty() {
                        set_last_error(err);
                    }
                    None
                }
            }
        }
        #[cfg(not(unix))]
        {
            set_last_error(lang::tr("tls_unsupported"));
            None
        }
    }

    fn read(&mut self, buf: &mut [u8]) -> isize {
        #[cfg(unix)]
        if let Some(t) = self.tls.as_mut() {
            return t.read(buf);
        }
        self.sock.read(buf).map_or(-1, |n| n as isize)
    }

    fn write_all(&mut self, data: &[u8]) -> bool {
        #[cfg(unix)]
        if let Some(t) = self.tls.as_mut() {
            let mut sent = 0;
            while sent < data.len() {
                let n = t.write(&data[sent..]);
                if n <= 0 {
                    return false;
                }
                sent += n as usize;
            }
            return true;
        }
        self.sock.write_all(data).is_ok()
    }
}

/// Reads up to the blank line ending the headers (bare newlines too, for
/// some shoutcast servers). What came past it is body: (status, headers,
/// lead). The status from "HTTP/1.1 200" or "ICY 200".
fn read_headers(c: &mut Conn) -> Option<(i32, String, Vec<u8>)> {
    let mut buf = vec![0u8; HEADER_BUFFER];
    let mut used = 0;
    loop {
        if used + 1 >= buf.len() {
            return None;
        }
        let n = c.read(&mut buf[used..HEADER_BUFFER - 1]);
        if n <= 0 {
            return None;
        }
        used += n as usize;
        let hay = &buf[..used];
        let end = find(hay, b"\r\n\r\n").map(|i| i + 4).or_else(|| find(hay, b"\n\n").map(|i| i + 2));
        if let Some(h) = end {
            let headers = String::from_utf8_lossy(&buf[..h]).into_owned();
            let lead = buf[h..used].to_vec();
            let status = headers.split_once(' ').map(|(_, r)| atoi(r))?;
            return Some((status, headers, lead));
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn atoi(s: &str) -> i32 {
    let s = s.trim_start();
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    s[..end].parse().unwrap_or(0)
}

/// The value of `name` (any case), without the line end.
pub fn header_value(headers: &str, name: &str) -> Option<String> {
    headers.split('\n').find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.eq_ignore_ascii_case(name).then(|| v.trim_start_matches([' ', '\t']).trim_end_matches('\r').to_string())
    })
}

/// The response body, capped at the caller's limit (truncated, not refused).
struct Body {
    data: Vec<u8>,
    limit: usize,
}

impl Body {
    /// False once the limit is reached.
    fn append(&mut self, b: &[u8]) -> bool {
        let room = self.limit.saturating_sub(self.data.len());
        if room == 0 {
            return false;
        }
        self.data.extend_from_slice(&b[..b.len().min(room)]);
        true
    }
}

/// Lead bytes first, then the socket.
struct Source<'a> {
    conn: &'a mut Conn,
    lead: &'a [u8],
    pos: usize,
}

impl Source<'_> {
    fn read(&mut self, out: &mut [u8]) -> usize {
        if self.pos < self.lead.len() {
            let n = out.len().min(self.lead.len() - self.pos);
            out[..n].copy_from_slice(&self.lead[self.pos..self.pos + n]);
            self.pos += n;
            return n;
        }
        self.conn.read(out).max(0) as usize
    }

    fn read_exact(&mut self, out: &mut [u8]) -> bool {
        let mut got = 0;
        while got < out.len() {
            let n = self.read(&mut out[got..]);
            if n == 0 {
                return false;
            }
            got += n;
        }
        true
    }

    fn read_line(&mut self) -> Option<String> {
        let mut line = Vec::new();
        let mut c = [0u8];
        loop {
            if !self.read_exact(&mut c) {
                return None;
            }
            if c[0] == b'\n' {
                while line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Some(String::from_utf8_lossy(&line).into_owned());
            }
            if line.len() < 63 {
                line.push(c[0]);
            }
        }
    }

    /// Transfer-Encoding: chunked.
    fn read_chunked(&mut self, b: &mut Body) {
        let mut buf = vec![0u8; 8192];
        while let Some(line) = self.read_line() {
            let len = i64::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
            if len <= 0 {
                return; // the last chunk
            }
            let mut left = len as usize;
            while left > 0 {
                let want = left.min(buf.len());
                if !self.read_exact(&mut buf[..want]) || !b.append(&buf[..want]) {
                    return;
                }
                left -= want;
            }
            let mut crlf = [0u8; 2];
            if !self.read_exact(&mut crlf) {
                return;
            }
        }
    }
}

/// A request that is not a plain GET.
#[derive(Clone, Copy, Debug, Default)]
pub struct Request<'a> {
    /// "GET", "POST", "DELETE"; None is GET.
    pub method: Option<&'a str>,
    /// Lines already terminated with "\r\n".
    pub extra_headers: Option<&'a str>,
    pub body: Option<&'a [u8]>,
    /// None with a body: application/x-www-form-urlencoded.
    pub content_type: Option<&'a str>,
    /// Keep a 4xx body: where an API says why it refused.
    pub want_error_body: bool,
    /// Success from the status: any 2xx, and an empty body is an answer.
    pub allow_empty_body: bool,
}

/// The port only when it is not the scheme's own (RFC 7230 5.4).
fn host_header(u: &Url) -> String {
    if (u.secure && u.port == 443) || (!u.secure && u.port == 80) {
        u.host.clone()
    } else {
        format!("{}:{}", u.host, u.port)
    }
}

enum Once {
    Ok(Vec<u8>),
    Redirect(String),
    Fail,
}

fn get_once(u: &Url, req: &Request, limit: usize, timeout_secs: u32, status_out: &mut i32) -> Once {
    let method = req.method.filter(|m| !m.is_empty()).unwrap_or("GET");
    let Some(mut conn) = Conn::open(u, timeout_secs) else { return Once::Fail };
    // Content-Length always with a body, even 0: HTTP/1.0 has no other end.
    let body_headers = req.body.map_or(String::new(), |b| {
        format!(
            "Content-Type: {}\r\nContent-Length: {}\r\n",
            req.content_type.filter(|c| !c.is_empty()).unwrap_or("application/x-www-form-urlencoded"),
            b.len()
        )
    });
    let request = format!(
        "{method} {} HTTP/1.0\r\nHost: {}\r\nUser-Agent: {USER_AGENT}\r\nAccept: */*\r\nAccept-Encoding: identity\r\nConnection: close\r\n{body_headers}{}\r\n",
        u.path,
        host_header(u),
        req.extra_headers.unwrap_or("")
    );
    if !conn.write_all(request.as_bytes()) || req.body.is_some_and(|b| !b.is_empty() && !conn.write_all(b)) {
        return Once::Fail;
    }
    let Some((status, headers, lead)) = read_headers(&mut conn) else {
        *status_out = -1;
        return Once::Fail;
    };
    *status_out = status;
    if (300..400).contains(&status) {
        return Once::Redirect(header_value(&headers, "Location").unwrap_or_default());
    }
    let ok_status = status == 200 || (req.allow_empty_body && (200..300).contains(&status));
    if !ok_status && !(req.want_error_body && (400..500).contains(&status)) {
        crate::log_err!("http: {}{} -> status {status}", u.host, u.path);
        if last_error_empty() {
            set_last_error(lang::trf("http_server_answered", &[&status]));
        }
        return Once::Fail;
    }
    let mut body = Body { data: Vec::new(), limit };
    let chunked = header_value(&headers, "Transfer-Encoding").is_some_and(|e| e.to_ascii_lowercase().contains("chunked"));
    if chunked {
        Source { conn: &mut conn, lead: &lead, pos: 0 }.read_chunked(&mut body);
    } else {
        if !lead.is_empty() && !body.append(&lead) {
            return Once::Ok(body.data); // at the limit already
        }
        let mut buf = vec![0u8; 8192];
        if let Some(len) = header_value(&headers, "Content-Length").and_then(|l| l.trim().parse::<usize>().ok()) {
            // Less than promised is a broken response, not a short one (a
            // segment with a hole, accepted and cached).
            while body.data.len() < len {
                let want = (len - body.data.len()).min(buf.len());
                let n = conn.read(&mut buf[..want]);
                if n <= 0 {
                    crate::log_err!("http: {}{} -> body cut short", u.host, u.path);
                    return Once::Fail;
                }
                if !body.append(&buf[..n as usize]) {
                    break; // the caller's own limit: deliberate truncation
                }
            }
        } else {
            loop {
                let n = conn.read(&mut buf);
                if n <= 0 || !body.append(&buf[..n as usize]) {
                    break;
                }
            }
        }
    }
    if body.data.is_empty() && !req.allow_empty_body {
        crate::log_err!("http: {}{} -> {status} with no body", u.host, u.path);
        return Once::Fail;
    }
    Once::Ok(body.data)
}

/// A relative Location keeps scheme and authority; an absolute one may
/// switch between http and https.
fn resolve_location(u: &Url, location: &str) -> String {
    if location.starts_with('/') {
        format!("{}://{}:{}{location}", if u.secure { "https" } else { "http" }, u.host, u.port)
    } else {
        location.to_string()
    }
}

/// Any method; redirects followed (303, and 301/302 on a non-GET, become a
/// GET without body). (body, status): body None on failure.
pub fn request(url: &str, req: &Request, limit: usize, timeout_secs: u32) -> (Option<Vec<u8>>, i32) {
    set_last_error(String::new());
    let mut current = url.to_string();
    let mut hop_req = *req;
    let mut status = 0;
    for _ in 0..=MAX_REDIRECTS {
        let Some(u) = parse_url(&current) else {
            set_last_error(lang::trf("http_bad_address", &[&current]));
            return (None, status);
        };
        match get_once(&u, &hop_req, limit, timeout_secs, &mut status) {
            Once::Ok(b) => {
                LAST_FINAL_URL.with(|f| *f.borrow_mut() = current.clone());
                return (Some(b), status);
            }
            Once::Redirect(loc) if !loc.is_empty() => {
                let method = hop_req.method.unwrap_or("GET");
                if status == 303 || ((status == 301 || status == 302) && method != "GET" && method != "HEAD") {
                    hop_req.method = Some("GET");
                    hop_req.body = None;
                    hop_req.content_type = None;
                }
                current = resolve_location(&u, &loc);
            }
            _ => return (None, status),
        }
    }
    (None, status)
}

/// GET with extra headers; (body, status).
pub fn get_ex(url: &str, headers: Option<&str>, want_error_body: bool, limit: usize, timeout_secs: u32) -> (Option<Vec<u8>>, i32) {
    request(url, &Request { extra_headers: headers, want_error_body, ..Request::default() }, limit, timeout_secs)
}

pub fn get(url: &str, limit: usize, timeout_secs: u32) -> Option<Vec<u8>> {
    get_ex(url, None, false, limit, timeout_secs).0
}

/// What `fetch` saw of a response before its body.
#[derive(Clone, Debug, Default)]
pub struct Head {
    pub status: i32,
    pub headers: String,
    /// The body's length when the server said, else None.
    pub content_length: Option<u64>,
}

/// Why `fetch` ended early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchError {
    /// No connection, no answer, or a malformed one.
    Network,
    /// The body ended before the promised length (a dropped link).
    Truncated,
    /// The sink asked to stop.
    Stopped,
}

/// A GET (no redirects) whose body goes to `sink` piece by piece instead of
/// into memory: large downloads, resumable with a Range header. `on_head`
/// sees status and headers first and may refuse the body (false: Ok with no
/// body read). The sink returns false to stop.
pub fn fetch(
    url: &str,
    extra_headers: &str,
    timeout_secs: u32,
    on_head: &mut dyn FnMut(&Head) -> bool,
    sink: &mut dyn FnMut(&[u8]) -> bool,
) -> Result<Head, FetchError> {
    set_last_error(String::new());
    let Some(u) = parse_url(url) else {
        set_last_error(lang::trf("http_bad_address", &[&url]));
        return Err(FetchError::Network);
    };
    let mut conn = Conn::open(&u, timeout_secs).ok_or(FetchError::Network)?;
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: {USER_AGENT}\r\nAccept: */*\r\nAccept-Encoding: identity\r\nConnection: close\r\n{extra_headers}\r\n",
        u.path,
        host_header(&u)
    );
    if !conn.write_all(request.as_bytes()) {
        return Err(FetchError::Network);
    }
    let (status, headers, lead) = read_headers(&mut conn).ok_or(FetchError::Network)?;
    let content_length = header_value(&headers, "Content-Length").and_then(|l| l.trim().parse::<u64>().ok());
    let head = Head { status, headers, content_length };
    if !on_head(&head) {
        return Ok(head);
    }
    let chunked = header_value(&head.headers, "Transfer-Encoding").is_some_and(|e| e.to_ascii_lowercase().contains("chunked"));
    if chunked {
        // Rare for files; collected through the same framing as `request`.
        let mut body = Body { data: Vec::new(), limit: usize::MAX };
        Source { conn: &mut conn, lead: &lead, pos: 0 }.read_chunked(&mut body);
        return if sink(&body.data) { Ok(head) } else { Err(FetchError::Stopped) };
    }
    let mut got = lead.len() as u64;
    if !lead.is_empty() && !sink(&lead) {
        return Err(FetchError::Stopped);
    }
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        if head.content_length.is_some_and(|l| got >= l) {
            return Ok(head);
        }
        let want = head.content_length.map_or(buf.len(), |l| (l - got).min(buf.len() as u64) as usize);
        let n = conn.read(&mut buf[..want]);
        if n <= 0 {
            return if head.content_length.is_some() { Err(FetchError::Truncated) } else { Ok(head) };
        }
        got += n as u64;
        if !sink(&buf[..n as usize]) {
            return Err(FetchError::Stopped);
        }
    }
}

// ---------------------------------------------------------------------------
// Streaming
// ---------------------------------------------------------------------------

/// Headers read, body left on the socket (a radio stream never ends).
pub struct Stream {
    conn: Conn,
    pub content_type: String,
    pub icy_name: String,
    pub icy_genre: String,
    /// Audio bytes between metadata blocks, 0 without.
    pub icy_metaint: usize,
    /// 0 when the server does not say (always, for a station).
    pub content_length: i64,
    lead: Vec<u8>,
    lead_pos: usize,
    meta_countdown: usize,
    /// The last StreamTitle; title_changed set when it moved.
    pub stream_title: String,
    pub title_changed: bool,
}

/// Wakes a reader blocked in Stream::read from another thread.
pub struct Waker(TcpStream);

impl Waker {
    /// Shuts the socket down: the pending recv (SSL_read's too) returns.
    pub fn wake(&self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

fn stream_open_once(url: &str, timeout_secs: u32, status: &mut i32) -> Result<Stream, Option<String>> {
    let u = parse_url(url).ok_or(None)?;
    let mut conn = Conn::open(&u, timeout_secs).ok_or(None)?;
    let _ = conn.sock.set_nodelay(true);
    let request = format!(
        "GET {} HTTP/1.0\r\nHost: {}\r\nUser-Agent: {USER_AGENT}\r\nIcy-MetaData: 1\r\nAccept: */*\r\n\r\n",
        u.path,
        host_header(&u)
    );
    if !conn.write_all(request.as_bytes()) {
        return Err(None);
    }
    let (st, headers, lead) = read_headers(&mut conn).ok_or(None)?;
    *status = st;
    if (300..400).contains(&st) {
        return Err(header_value(&headers, "Location").filter(|l| !l.is_empty()).map(|l| resolve_location(&u, &l)));
    }
    if st != 200 {
        return Err(None);
    }
    let metaint = header_value(&headers, "icy-metaint").map(|m| atoi(&m)).filter(|&m| (0..=1024 * 1024).contains(&m)).unwrap_or(0) as usize;
    Ok(Stream {
        conn,
        content_type: header_value(&headers, "Content-Type").unwrap_or_default(),
        icy_name: header_value(&headers, "icy-name").unwrap_or_default(),
        icy_genre: header_value(&headers, "icy-genre").unwrap_or_default(),
        icy_metaint: metaint,
        content_length: header_value(&headers, "Content-Length").and_then(|l| l.trim().parse().ok()).unwrap_or(0),
        lead,
        lead_pos: 0,
        meta_countdown: metaint,
        stream_title: String::new(),
        title_changed: false,
    })
}

/// The ICY title from a metadata block: a field ends at quote-then-semicolon
/// ("Rock 'n' Roll" stays whole, StreamUrl stays out).
pub fn parse_stream_title(block: &str) -> Option<String> {
    let rest = &block[block.find("StreamTitle=")? + 12..];
    let quote = rest.chars().next().filter(|&q| q == '\'' || q == '"')?;
    let title = &rest[1..];
    let mut from = 0;
    let end = loop {
        match title[from..].find(quote) {
            None => break title.len(),
            Some(i) => {
                let q = from + i;
                let next = title.as_bytes().get(q + 1);
                if next.is_none() || next == Some(&b';') {
                    break q;
                }
                from = q + 1;
            }
        }
    };
    Some(title[..end].to_string())
}

impl Stream {
    /// Connects, asks for ICY metadata, reads the headers. None on a bad URL,
    /// no host, a failed connect or handshake, or a status other than 200.
    pub fn open(url: &str, timeout_secs: u32) -> Option<Stream> {
        set_last_error(String::new());
        let mut current = url.to_string();
        for _ in 0..=MAX_REDIRECTS {
            let mut status = 0;
            match stream_open_once(&current, timeout_secs, &mut status) {
                Ok(s) => return Some(s),
                Err(Some(next)) => current = next,
                Err(None) => return None,
            }
        }
        None
    }

    pub fn waker(&self) -> Option<Waker> {
        self.conn.sock.try_clone().ok().map(Waker)
    }

    fn read_raw(&mut self, buf: &mut [u8]) -> bool {
        let mut got = 0;
        while got < buf.len() {
            if self.lead_pos < self.lead.len() {
                let n = (buf.len() - got).min(self.lead.len() - self.lead_pos);
                buf[got..got + n].copy_from_slice(&self.lead[self.lead_pos..self.lead_pos + n]);
                self.lead_pos += n;
                got += n;
                continue;
            }
            let n = self.conn.read(&mut buf[got..]);
            if n <= 0 {
                return false;
            }
            got += n as usize;
        }
        true
    }

    /// One metadata block: a length byte in sixteens, then the text.
    fn consume_metadata(&mut self) -> bool {
        let mut len = [0u8];
        if !self.read_raw(&mut len) {
            return false;
        }
        let n = len[0] as usize * 16;
        if n == 0 {
            return true;
        }
        let mut block = vec![0u8; n];
        if !self.read_raw(&mut block) {
            return false;
        }
        let text = String::from_utf8_lossy(&block);
        if let Some(mut t) = parse_stream_title(text.trim_end_matches('\0')) {
            if t.len() > 255 {
                let mut e = 255;
                while !t.is_char_boundary(e) {
                    e -= 1;
                }
                t.truncate(e);
            }
            if t != self.stream_title {
                self.stream_title = t;
                self.title_changed = true;
            }
        }
        true
    }

    fn take_lead(&mut self, buf: &mut [u8]) -> usize {
        let n = buf.len().min(self.lead.len() - self.lead_pos);
        buf[..n].copy_from_slice(&self.lead[self.lead_pos..self.lead_pos + n]);
        self.lead_pos += n;
        n
    }

    /// Audio only: metadata blocks in the way are parsed out. Bytes read, 0
    /// at the end, -1 on an error.
    pub fn read(&mut self, buf: &mut [u8]) -> isize {
        if buf.is_empty() {
            return -1;
        }
        if self.icy_metaint == 0 {
            if self.lead_pos < self.lead.len() {
                return self.take_lead(buf) as isize;
            }
            return self.conn.read(buf).max(-1);
        }
        if self.meta_countdown == 0 {
            if !self.consume_metadata() {
                return 0;
            }
            self.meta_countdown = self.icy_metaint;
        }
        let want = buf.len().min(self.meta_countdown);
        let got = if self.lead_pos < self.lead.len() {
            self.take_lead(&mut buf[..want])
        } else {
            let n = self.conn.read(&mut buf[..want]);
            if n <= 0 {
                return if n == 0 { 0 } else { -1 };
            }
            n as usize
        };
        self.meta_countdown -= got;
        got as isize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        assert_eq!(
            parse_url("HTTPS://u:p@example.com:8443/a?b=1"),
            Some(Url { host: "example.com".into(), path: "/a?b=1".into(), port: 8443, secure: true })
        );
        assert_eq!(parse_url("http://h").unwrap().path, "/");
        assert!(parse_url("ftp://h/").is_none() && parse_url("http://h:0/").is_none());
        assert!(parse_url(&format!("http://h/{}", "x".repeat(3000))).is_none());
        assert_eq!(url_encode("a b/ü~"), "a%20b%2F%C3%BC~");
        let u = parse_url("https://h:443/x").unwrap();
        assert_eq!(host_header(&u), "h");
        assert_eq!(resolve_location(&u, "/y"), "https://h:443/y");
    }

    #[test]
    fn headers_and_titles() {
        let h = "HTTP/1.1 302 Found\r\nlocation: /next\r\nIcy-MetaInt:  8192\r\n\r\n";
        assert_eq!(header_value(h, "Location").as_deref(), Some("/next"));
        assert_eq!(header_value(h, "icy-metaint").as_deref(), Some("8192"));
        assert_eq!(parse_stream_title("StreamTitle='Rock 'n' Roll';StreamUrl='x';").as_deref(), Some("Rock 'n' Roll"));
        assert_eq!(parse_stream_title("StreamTitle='';").as_deref(), Some(""));
        assert_eq!(parse_stream_title("nothing"), None);
    }

    /// Over the network, so only on request: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn https_example_com() {
        let (body, status) = get_ex("https://example.com/", None, false, 1 << 20, 10);
        assert_eq!(status, 200, "{:?}", last_error());
        assert!(String::from_utf8_lossy(&body.unwrap()).contains("Example Domain"));
    }

    /// A tiny server: chunked body, then a redirect, then ICY metadata.
    #[test]
    fn local_server() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let replies: [&[u8]; 3] = [
                b"HTTP/1.1 302 Moved\r\nLocation: /two\r\n\r\n",
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n",
                // One sixteen-byte block: "StreamTitle='H';" is exactly that.
                b"ICY 200 OK\r\nicy-metaint: 4\r\nicy-name: Test FM\r\n\r\nabcd\x01StreamTitle='H';efgh",
            ];
            for r in replies {
                let (mut s, _) = l.accept().unwrap();
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req);
                s.write_all(r).unwrap();
            }
        });
        let (body, status) = get_ex(&format!("http://127.0.0.1:{port}/one"), None, false, 1 << 20, 5);
        assert_eq!((body.as_deref(), status), (Some(&b"hello world"[..]), 200));
        assert!(last_final_url().ends_with("/two"));
        let mut s = Stream::open(&format!("http://127.0.0.1:{port}/radio"), 5).unwrap();
        assert_eq!((s.icy_name.as_str(), s.icy_metaint), ("Test FM", 4));
        let mut out = Vec::new();
        let mut buf = [0u8; 16];
        loop {
            let n = s.read(&mut buf);
            if n <= 0 {
                break;
            }
            out.extend_from_slice(&buf[..n as usize]);
        }
        assert_eq!(out, b"abcdefgh");
        assert_eq!(s.stream_title, "H");
        srv.join().unwrap();
    }
}
