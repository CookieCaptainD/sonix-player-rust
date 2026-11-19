//! `src/system/net/tls.c`: TLS for http on the OpenSSL the device ships
//! (libssl/libcrypto 1.1, opened at run time -- the cross toolchain has no
//! headers for them). Certificate chain and hostname are always verified;
//! the CA bundle comes from [network] ca_bundle, <card>/.local/cacert.pem,
//! /etc/ssl/cert.pem, /etc/ssl/certs, or OpenSSL's defaults.

use crate::core::dynlib::DynLib;
use crate::core::{config, lang};
use std::ffi::{c_char, c_int, c_long, c_ulong, c_void, CString};
use std::sync::{Mutex, OnceLock};

const SSL_VERIFY_PEER: c_int = 0x01;
const SSL_CTRL_SET_TLSEXT_HOSTNAME: c_int = 55;
const SSL_CTRL_SET_MIN_PROTO_VERSION: c_int = 123;
const TLSEXT_NAMETYPE_HOST_NAME: c_long = 0;
const TLS1_2_VERSION: c_long = 0x0303;
const SSL_ERROR_SYSCALL: c_int = 5;
const SSL_ERROR_ZERO_RETURN: c_int = 6;

type P = *mut c_void;

struct Api {
    tls_client_method: unsafe extern "C" fn() -> P,
    ctx_new: unsafe extern "C" fn(P) -> P,
    ctx_free: unsafe extern "C" fn(P),
    ctx_set_verify: unsafe extern "C" fn(P, c_int, P),
    ctx_load_verify_locations: unsafe extern "C" fn(P, *const c_char, *const c_char) -> c_int,
    ctx_set_default_verify_paths: unsafe extern "C" fn(P) -> c_int,
    ctx_ctrl: unsafe extern "C" fn(P, c_int, c_long, P) -> c_long,
    ssl_new: unsafe extern "C" fn(P) -> P,
    ssl_free: unsafe extern "C" fn(P),
    set_fd: unsafe extern "C" fn(P, c_int) -> c_int,
    ssl_ctrl: unsafe extern "C" fn(P, c_int, c_long, P) -> c_long,
    set1_host: unsafe extern "C" fn(P, *const c_char) -> c_int,
    connect: unsafe extern "C" fn(P) -> c_int,
    read: unsafe extern "C" fn(P, P, c_int) -> c_int,
    write: unsafe extern "C" fn(P, *const c_void, c_int) -> c_int,
    shutdown: unsafe extern "C" fn(P) -> c_int,
    get_error: unsafe extern "C" fn(P, c_int) -> c_int,
    get_verify_result: unsafe extern "C" fn(P) -> c_long,
    err_get_error: unsafe extern "C" fn() -> c_ulong,
    err_error_string_n: unsafe extern "C" fn(c_ulong, *mut c_char, usize),
    x509_verify_cert_error_string: unsafe extern "C" fn(c_long) -> *const c_char,
    _ssl: DynLib,
    _crypto: DynLib,
}

struct Loaded {
    api: Api,
    ctx: usize,
    version: String,
    ca_source: String,
}

// Function pointers into libraries that stay loaded; the context is shared
// read-only by OpenSSL's own locking.
unsafe impl Send for Loaded {}
unsafe impl Sync for Loaded {}

static CARD_ROOT: Mutex<String> = Mutex::new(String::new());

/// The card's root, for <card>/.local/cacert.pem; before the first connection.
pub fn set_card_root(root: Option<&str>) {
    *CARD_ROOT.lock().unwrap_or_else(|e| e.into_inner()) = root.unwrap_or("").to_string();
}

fn load_api() -> Option<Api> {
    // The target has 1.1; a development host may have 3. The subset is the same.
    let ssl = DynLib::open(&["libssl.so.1.1", "libssl.so.3", "libssl.so"]);
    let crypto = DynLib::open(&["libcrypto.so.1.1", "libcrypto.so.3", "libcrypto.so"]);
    let (ssl, crypto) = match (ssl, crypto) {
        (Ok(s), Ok(c)) => (s, c),
        (Err(e), _) | (_, Err(e)) => {
            crate::log_err!("tls: OpenSSL not loadable ({e}); https will be unavailable");
            return None;
        }
    };
    macro_rules! sym {
        ($lib:expr, $name:literal) => {
            match unsafe { $lib.sym($name) } {
                Ok(f) => f,
                Err(_) => {
                    crate::log_err!("tls: {} not found in the library", $name);
                    return None;
                }
            }
        };
    }
    Some(Api {
        tls_client_method: sym!(ssl, "TLS_client_method"),
        ctx_new: sym!(ssl, "SSL_CTX_new"),
        ctx_free: sym!(ssl, "SSL_CTX_free"),
        ctx_set_verify: sym!(ssl, "SSL_CTX_set_verify"),
        ctx_load_verify_locations: sym!(ssl, "SSL_CTX_load_verify_locations"),
        ctx_set_default_verify_paths: sym!(ssl, "SSL_CTX_set_default_verify_paths"),
        ctx_ctrl: sym!(ssl, "SSL_CTX_ctrl"),
        ssl_new: sym!(ssl, "SSL_new"),
        ssl_free: sym!(ssl, "SSL_free"),
        set_fd: sym!(ssl, "SSL_set_fd"),
        ssl_ctrl: sym!(ssl, "SSL_ctrl"),
        set1_host: sym!(ssl, "SSL_set1_host"),
        connect: sym!(ssl, "SSL_connect"),
        read: sym!(ssl, "SSL_read"),
        write: sym!(ssl, "SSL_write"),
        shutdown: sym!(ssl, "SSL_shutdown"),
        get_error: sym!(ssl, "SSL_get_error"),
        get_verify_result: sym!(ssl, "SSL_get_verify_result"),
        err_get_error: sym!(crypto, "ERR_get_error"),
        err_error_string_n: sym!(crypto, "ERR_error_string_n"),
        x509_verify_cert_error_string: sym!(crypto, "X509_verify_cert_error_string"),
        _ssl: ssl,
        _crypto: crypto,
    })
}

fn is_file(p: &str) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() > 0)
}

/// Trust anchors into the context; None when nothing was found (verifying
/// against an empty store rejects everything without saying why).
fn load_ca(api: &Api, ctx: P) -> Option<String> {
    let load = |file: Option<&str>, dir: Option<&str>| -> bool {
        let f = file.and_then(|s| CString::new(s).ok());
        let d = dir.and_then(|s| CString::new(s).ok());
        unsafe {
            (api.ctx_load_verify_locations)(
                ctx,
                f.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                d.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            ) == 1
        }
    };
    let configured = config::main().get_or("network", "ca_bundle", "").to_string();
    if !configured.is_empty() && is_file(&configured) {
        if load(Some(&configured), None) {
            return Some(configured);
        }
        crate::log_err!("tls: [network] ca_bundle = {configured} could not be read");
    }
    let root = CARD_ROOT.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if !root.is_empty() {
        let c = format!("{root}/.local/cacert.pem");
        if is_file(&c) && load(Some(&c), None) {
            return Some(c);
        }
    }
    if is_file("/etc/ssl/cert.pem") && load(Some("/etc/ssl/cert.pem"), None) {
        return Some("/etc/ssl/cert.pem".into());
    }
    if std::path::Path::new("/etc/ssl/certs").is_dir() && load(None, Some("/etc/ssl/certs")) {
        return Some("/etc/ssl/certs/".into());
    }
    (unsafe { (api.ctx_set_default_verify_paths)(ctx) } == 1).then(|| "(OpenSSL default paths)".into())
}

/// The libraries, the symbols, one context and its trust store, once.
fn loaded() -> Option<&'static Loaded> {
    static L: OnceLock<Option<Loaded>> = OnceLock::new();
    L.get_or_init(|| {
        let api = load_api()?;
        let version = DynLib::open(&["libcrypto.so.1.1", "libcrypto.so.3", "libcrypto.so"])
            .ok()
            .and_then(|l| unsafe { l.sym::<unsafe extern "C" fn(c_int) -> *const c_char>("OpenSSL_version") }.ok())
            .map(|f| unsafe { std::ffi::CStr::from_ptr(f(0)) }.to_string_lossy().into_owned())
            .unwrap_or_else(|| "OpenSSL".into());
        let ctx = unsafe { (api.ctx_new)((api.tls_client_method)()) };
        if ctx.is_null() {
            crate::log_err!("tls: SSL_CTX_new failed");
            return None;
        }
        // TLS 1.2 at the least.
        unsafe { (api.ctx_ctrl)(ctx, SSL_CTRL_SET_MIN_PROTO_VERSION, TLS1_2_VERSION, std::ptr::null_mut()) };
        let Some(ca_source) = load_ca(&api, ctx) else {
            crate::log_err!("tls: no CA bundle found -- put Mozilla's cacert.pem at");
            crate::log_err!("tls:   /etc/ssl/cert.pem (firmware) or <card>/.local/cacert.pem");
            unsafe { (api.ctx_free)(ctx) };
            return None;
        };
        unsafe { (api.ctx_set_verify)(ctx, SSL_VERIFY_PEER, std::ptr::null_mut()) };
        crate::log_err!("tls: {version}, certificates from {ca_source}");
        Some(Loaded { api, ctx: ctx as usize, version, ca_source })
    })
    .as_ref()
}

pub fn available() -> bool {
    loaded().is_some()
}

pub fn version() -> String {
    loaded().map_or(String::new(), |l| l.version.clone())
}

/// Where the CA bundle came from: "cannot open https" and "no certificates"
/// look the same otherwise.
pub fn ca_source() -> Option<String> {
    loaded().map(|l| l.ca_source.clone())
}

/// A TLS session over a socket the caller still owns and closes.
pub struct TlsConn {
    ssl: P,
    l: &'static Loaded,
}

unsafe impl Send for TlsConn {}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// A failed handshake as something a person can act on: a verification
/// failure first (an expired certificate is usually the device's clock).
fn explain(l: &Loaded, ssl: P, ret: c_int) -> String {
    let verify = unsafe { (l.api.get_verify_result)(ssl) };
    let code = unsafe { (l.api.get_error)(ssl, ret) };
    if verify != 0 {
        return match verify {
            10 | 12 => lang::tr("tls_cert_expired"),
            9 | 11 => lang::tr("tls_cert_not_yet_valid"),
            62 => lang::tr("tls_cert_name_mismatch"),
            2 | 20 | 21 | 27 => lang::tr("tls_cert_unknown_authority"),
            18 | 19 => lang::tr("tls_cert_self_signed"),
            _ => {
                let p = unsafe { (l.api.x509_verify_cert_error_string)(verify) };
                let text = if p.is_null() {
                    lang::tr("tls_reason_unknown")
                } else {
                    unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy().into_owned()
                };
                lang::trf("tls_cert_rejected", &[&text])
            }
        };
    }
    let e = errno();
    if code == SSL_ERROR_SYSCALL && (e == libc_eagain()) {
        return lang::tr("tls_timeout");
    }
    if code == SSL_ERROR_SYSCALL || code == SSL_ERROR_ZERO_RETURN {
        return lang::tr("tls_handshake_closed");
    }
    let err = unsafe { (l.api.err_get_error)() };
    if err != 0 {
        let mut buf = [0 as c_char; 160];
        unsafe { (l.api.err_error_string_n)(err, buf.as_mut_ptr(), buf.len()) };
        let s = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }.to_string_lossy().into_owned();
        lang::trf("tls_error", &[&s])
    } else {
        lang::tr("tls_handshake_failed")
    }
}

#[cfg(unix)]
fn libc_eagain() -> i32 {
    libc::EAGAIN
}

#[cfg(not(unix))]
fn libc_eagain() -> i32 {
    11
}

/// The handshake over `fd`, with SNI and hostname verification -- `hostname`
/// from the URL, never a resolved address. Err is meant for the user.
pub fn client(fd: c_int, hostname: &str) -> Result<TlsConn, String> {
    if fd < 0 || hostname.is_empty() {
        return Err(String::new());
    }
    let Some(l) = loaded() else { return Err(lang::tr("tls_unsupported")) };
    let host = CString::new(hostname).map_err(|_| lang::tr("tls_handshake_failed"))?;
    let ssl = unsafe { (l.api.ssl_new)(l.ctx as P) };
    if ssl.is_null() {
        return Err(lang::tr("tls_no_memory"));
    }
    unsafe {
        // SNI picks the certificate on a shared host; set1_host checks it.
        (l.api.ssl_ctrl)(ssl, SSL_CTRL_SET_TLSEXT_HOSTNAME, TLSEXT_NAMETYPE_HOST_NAME, host.as_ptr() as P);
        (l.api.set1_host)(ssl, host.as_ptr());
        if (l.api.set_fd)(ssl, fd) != 1 {
            (l.api.ssl_free)(ssl);
            return Err(lang::tr("tls_handshake_failed"));
        }
        let ret = (l.api.connect)(ssl);
        if ret != 1 {
            let why = explain(l, ssl, ret);
            (l.api.ssl_free)(ssl);
            return Err(why);
        }
    }
    Ok(TlsConn { ssl, l })
}

impl TlsConn {
    /// >0 bytes, 0 at a clean (or torn) end, -1 on an error or a timeout.
    pub fn read(&mut self, buf: &mut [u8]) -> isize {
        if buf.is_empty() {
            return -1;
        }
        let n = unsafe { (self.l.api.read)(self.ssl, buf.as_mut_ptr().cast(), buf.len().min(i32::MAX as usize) as c_int) };
        if n > 0 {
            return n as isize;
        }
        let e = errno();
        match unsafe { (self.l.api.get_error)(self.ssl, n) } {
            SSL_ERROR_ZERO_RETURN => 0,
            SSL_ERROR_SYSCALL if e == 0 => 0, // a server that just drops the line
            _ => -1,
        }
    }

    /// SIGPIPE on a dead peer is ignored process-wide (Rust's runtime does).
    pub fn write(&mut self, buf: &[u8]) -> isize {
        if buf.is_empty() {
            return -1;
        }
        let n = unsafe { (self.l.api.write)(self.ssl, buf.as_ptr().cast(), buf.len().min(i32::MAX as usize) as c_int) };
        if n > 0 {
            n as isize
        } else {
            -1
        }
    }
}

impl Drop for TlsConn {
    /// One shutdown try, no waiting for the peer.
    fn drop(&mut self) {
        unsafe {
            (self.l.api.shutdown)(self.ssl);
            (self.l.api.ssl_free)(self.ssl);
        }
    }
}
