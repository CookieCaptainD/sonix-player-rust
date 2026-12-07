//! How the sync talks to the proxy: a trait, so the engine runs against a
//! fake in tests, and the real thing over net::http (plain HTTP in the LAN,
//! TLS through the device's OpenSSL when the address says https).

use crate::net::http;

pub const API_TIMEOUT_SECS: u32 = 30;
/// The proxy may fetch the original first before the first byte comes.
pub const DOWNLOAD_TIMEOUT_SECS: u32 = 60;
const API_LIMIT: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    pub status: i32,
    pub body: String,
}

impl Reply {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetError {
    /// No connection or no answer.
    Network,
    /// The link dropped mid-body.
    Truncated,
    /// The sink (cancel, full card) stopped it.
    Stopped,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DlHead {
    pub status: i32,
    pub content_length: Option<u64>,
    /// The whole file's size from Content-Range on a 206.
    pub total: Option<u64>,
    pub etag: Option<String>,
    pub sha256: Option<String>,
}

pub trait Transport {
    /// `headers`: extra lines, each ending in "\r\n".
    fn get(&self, path: &str, headers: &str) -> Result<Reply, NetError>;
    fn post(&self, path: &str, body: &str) -> Result<Reply, NetError>;
    /// The body goes to `sink` (with the response head, so the ETag can be
    /// kept before the link may drop) only on a 200 or 206.
    fn download(&self, path: &str, from: u64, if_range: Option<&str>, sink: &mut dyn FnMut(&DlHead, &[u8]) -> bool) -> Result<DlHead, NetError>;
    /// PUT / DELETE of the content view; a body only when given.
    fn send(&self, method: &str, path: &str, body: Option<&str>) -> Result<Reply, NetError> {
        let _ = (method, path, body);
        Err(NetError::Network)
    }
}

/// "bytes 100-199/1000" -> 1000.
pub fn content_range_total(v: &str) -> Option<u64> {
    v.rsplit('/').next()?.trim().parse().ok()
}

pub struct HttpTransport {
    /// "http://host:8086", no trailing slash.
    pub base: String,
    pub token: Option<String>,
}

impl HttpTransport {
    pub fn new(base: &str, token: Option<&str>) -> HttpTransport {
        HttpTransport { base: base.trim().trim_end_matches('/').to_string(), token: token.filter(|t| !t.is_empty()).map(str::to_string) }
    }

    fn auth(&self) -> String {
        self.token.as_ref().map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default()
    }

    fn call(&self, path: &str, method: &str, headers: &str, body: Option<&str>) -> Result<Reply, NetError> {
        let headers = format!("{}{headers}", self.auth());
        let req = http::Request {
            method: Some(method),
            extra_headers: Some(&headers),
            body: body.map(str::as_bytes),
            content_type: body.map(|_| "application/json"),
            want_error_body: true,
            allow_empty_body: true,
        };
        match http::request(&format!("{}{path}", self.base), &req, API_LIMIT, API_TIMEOUT_SECS) {
            (Some(b), status) => Ok(Reply { status, body: String::from_utf8_lossy(&b).into_owned() }),
            // A 5xx: the status without its body.
            (None, status) if status >= 400 => Ok(Reply { status, body: String::new() }),
            _ => Err(NetError::Network),
        }
    }
}

impl Transport for HttpTransport {
    fn get(&self, path: &str, headers: &str) -> Result<Reply, NetError> {
        self.call(path, "GET", headers, None)
    }

    fn post(&self, path: &str, body: &str) -> Result<Reply, NetError> {
        self.call(path, "POST", "", Some(body))
    }

    fn send(&self, method: &str, path: &str, body: Option<&str>) -> Result<Reply, NetError> {
        self.call(path, method, "", body)
    }

    fn download(&self, path: &str, from: u64, if_range: Option<&str>, sink: &mut dyn FnMut(&DlHead, &[u8]) -> bool) -> Result<DlHead, NetError> {
        let dl = std::cell::RefCell::new(DlHead::default());
        let mut headers = self.auth();
        if from > 0 {
            headers.push_str(&format!("Range: bytes={from}-\r\n"));
            if let Some(t) = if_range {
                headers.push_str(&format!("If-Range: {t}\r\n"));
            }
        }
        let r = http::fetch(
            &format!("{}{path}", self.base),
            &headers,
            DOWNLOAD_TIMEOUT_SECS,
            &mut |h| {
                let mut dl = dl.borrow_mut();
                dl.status = h.status;
                dl.content_length = h.content_length;
                dl.total = http::header_value(&h.headers, "Content-Range").and_then(|v| content_range_total(&v));
                dl.etag = http::header_value(&h.headers, "ETag").map(|e| e.trim().to_string());
                dl.sha256 = http::header_value(&h.headers, "X-Content-SHA256").map(|e| e.trim().to_ascii_lowercase());
                h.status == 200 || h.status == 206
            },
            &mut |chunk| sink(&dl.borrow(), chunk),
        );
        match r {
            Ok(_) => Ok(dl.into_inner()),
            Err(http::FetchError::Network) => Err(NetError::Network),
            Err(http::FetchError::Truncated) => Err(NetError::Truncated),
            Err(http::FetchError::Stopped) => Err(NetError::Stopped),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn content_range() {
        assert_eq!(super::content_range_total("bytes 100-199/1000"), Some(1000));
        assert_eq!(super::content_range_total("bytes */1000"), Some(1000));
        assert_eq!(super::content_range_total("bytes 1-2/*"), None);
    }
}
