//! `src/system/net/webcgi.c`: the player as a CGI. thttpd runs it as
//! `sonix-list` (a link in the transfer page's root) and it prints a JSON
//! directory listing instead of starting up -- the firmware's list.cgi drops
//! every dot file, so "show hidden files" needs a listing of its own.

use std::fmt::Write;

/// The root the stock CGIs may look at; this answers the same URL.
const CGI_ROOT: &str = "/data/mnt/";
const MAX_PATH: usize = 1024;

fn hexval(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|d| d as u8)
}

/// %XX, and + to a space.
fn url_decode(s: &[u8]) -> String {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        let hex = (c == b'%')
            .then(|| Some((hexval(*s.get(i + 1)?)?, hexval(*s.get(i + 2)?)?)))
            .flatten();
        match (c, hex) {
            (b'+', _) => out.push(b' '),
            (_, Some((h, l))) => {
                out.push(h << 4 | l);
                i += 2;
            }
            _ => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The decoded value of `key`, truncated to `size - 1` bytes before decoding.
fn query_value(query: &str, key: &str, size: usize) -> Option<String> {
    query.split('&').find_map(|pair| {
        let value = pair.strip_prefix(key)?.strip_prefix('=')?;
        let raw = &value.as_bytes()[..value.len().min(size - 1)];
        Some(url_decode(raw))
    })
}

/// Any name a real directory holds must come out as valid JSON.
fn json_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn fail(why: &str) -> String {
    let mut out = String::from("Status: 404 Not Found\r\nContent-Type: application/json; charset=utf-8\r\n\r\n{\"error\":");
    json_string(&mut out, why);
    out.push_str("}\n");
    out
}

/// Run as the CGI: the server set GATEWAY_INTERFACE and argv[0] is the
/// published name, not a shell that happens to export the variable.
pub fn should_run(argv0: &str) -> bool {
    std::env::var_os("GATEWAY_INTERFACE").is_some() && argv0.rsplit('/').next() == Some("sonix-list")
}

/// The whole CGI response for a query string, and the exit code.
pub fn respond(query: &str) -> (String, i32) {
    let Some(mut path) = query_value(query, "path", MAX_PATH).filter(|p| !p.is_empty()) else {
        return (fail("no path"), 1);
    };
    let hidden = query_value(query, "hidden", 8).is_some_and(|h| h.starts_with('1'));
    // Below /data/mnt and no climbing out: this runs as root.
    if !path.starts_with(CGI_ROOT) || path.contains("/../") {
        return (fail("path not allowed"), 1);
    }
    while path.len() > 1 && path.ends_with('/') {
        path.pop();
    }
    let Ok(dir) = std::fs::read_dir(&path) else { return (fail("cannot open"), 1) };

    let mut out = String::from("Content-Type: application/json; charset=utf-8\r\nCache-Control: no-store\r\n\r\n[");
    let mut first = true;
    for entry in dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !hidden && name.starts_with('.') {
            continue;
        }
        let mut full = format!("{path}/{name}");
        if full.len() + 1 >= MAX_PATH + 256 {
            continue; // left out rather than listed under a cut name
        }
        // lstat: vanished between readdir and here says nothing.
        let Ok(info) = std::fs::symlink_metadata(&full) else { continue };
        let is_dir = info.is_dir();
        if !first {
            out.push(',');
        }
        first = false;
        if is_dir {
            full.push('/');
        }
        out.push_str("{\"path\":");
        json_string(&mut out, &full);
        out.push_str(",\"name\":");
        json_string(&mut out, &name);
        let mtime = info
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs() as i64);
        let _ = write!(out, ",\"ctime\":\"{mtime}\"");
        if !is_dir {
            let _ = write!(out, ",\"size\":{}", info.len());
        }
        out.push('}');
    }
    out.push_str("]\n");
    (out, 0)
}

/// Prints the response for $QUERY_STRING; the process exit code.
pub fn main() -> i32 {
    let query = std::env::var("QUERY_STRING").unwrap_or_default();
    let (out, code) = respond(&query);
    use std::io::Write as _;
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(out.as_bytes());
    let _ = stdout.flush();
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_strings() {
        assert_eq!(query_value("a=1&path=%2Fdata%2Fmnt+x%zz", "path", 1024).as_deref(), Some("/data/mnt x%zz"));
        assert_eq!(query_value("xpath=1", "path", 1024), None);
        assert_eq!(query_value("path=abcdef", "path", 4).as_deref(), Some("abc"));
        assert_eq!(url_decode(b"a%41"), "aA");
    }

    #[test]
    fn json() {
        let mut s = String::new();
        json_string(&mut s, "a\"b\\c\u{1}é");
        assert_eq!(s, "\"a\\\"b\\\\c\\u0001é\"");
    }

    #[test]
    fn refuses_outside_the_card() {
        assert!(respond("path=/etc").0.starts_with("Status: 404"));
        assert!(respond("path=/data/mnt/sd_0/../../etc").0.contains("not allowed"));
        assert!(respond("").0.contains("no path"));
    }
}
