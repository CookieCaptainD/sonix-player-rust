//! `src/system/streaming/streamkeys.c`: the services' API keys, from a sealed
//! streaming-keys.bin (tools/seal_streamkeys.py) or a plain .ini. A read-only
//! INI of its own, never config.c's. The log says which keys are present,
//! never their values.

use crate::core::sha1::sha1;
use std::sync::Mutex;

include!(concat!(env!("OUT_DIR"), "/streamkeys_key.rs"));

const MAX_FILE: usize = 16384; // mirrored as MAX_FILE in the tool
const SEAL_MAGIC: &[u8] = b"SXK1";
const SEAL_NONCE_LEN: usize = 16;
const DIGEST_LEN: usize = 20;

#[derive(Clone, Default)]
struct Keys {
    qobuz_app_id: String,
    qobuz_app_secret: String,
    tidal_client_id: String,
    tidal_client_secret: String,
    podcast_key: String,
    podcast_secret: String,
    lastfm_key: String,
    lastfm_secret: String,
    source: String,
    loaded_any: bool,
}

static KEYS: Mutex<Option<Keys>> = Mutex::new(None);

fn wipe(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        unsafe { std::ptr::write_volatile(b, 0) };
    }
}

fn clip(s: &str, size: usize) -> String {
    let mut end = s.len().min(size - 1);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// One trimmed line; `section` carries across lines.
fn parse_line(keys: &mut Keys, line: &str, section: &mut String) {
    if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
        return;
    }
    if let Some(rest) = line.strip_prefix('[') {
        if let Some(close) = rest.find(']') {
            *section = clip(&rest[..close], 32).trim_matches([' ', '\t']).to_string();
        }
        return;
    }
    let Some((key, value)) = line.split_once('=') else { return };
    let (key, value) = (key.trim_matches([' ', '\t', '\r', '\n']), value.trim_matches([' ', '\t', '\r', '\n']));
    if value.is_empty() {
        return;
    }
    let dest = match (section.as_str(), key) {
        ("qobuz", "app_id") => Some((&mut keys.qobuz_app_id, 64)),
        ("qobuz", "app_secret") => Some((&mut keys.qobuz_app_secret, 128)),
        ("podcast", "api_key") => Some((&mut keys.podcast_key, 64)),
        ("podcast", "api_secret") => Some((&mut keys.podcast_secret, 128)),
        ("lastfm", "api_key") => Some((&mut keys.lastfm_key, 64)),
        ("lastfm", "api_secret") => Some((&mut keys.lastfm_secret, 64)),
        ("tidal", "client_id") => Some((&mut keys.tidal_client_id, 64)),
        ("tidal", "client_secret") => Some((&mut keys.tidal_client_secret, 128)),
        _ => None,
    };
    if let Some((d, size)) = dest {
        *d = clip(value, size);
        keys.loaded_any = true;
    }
}

fn parse_text(keys: &mut Keys, text: &[u8]) {
    let mut section = String::new();
    for raw in text.split(|b| *b == b'\n') {
        let mut line = String::from_utf8_lossy(&raw[..raw.len().min(511)]).into_owned();
        let trimmed = line.trim_matches([' ', '\t', '\r', '\n']).to_string();
        parse_line(keys, &trimmed, &mut section);
        unsafe { wipe(line.as_bytes_mut()) };
    }
}

/// SHA1(key | nonce | block as 32-bit big-endian), XORed over `buf`.
fn apply_keystream(key: &[u8; 32], nonce: &[u8], buf: &mut [u8]) {
    let mut input = Vec::with_capacity(32 + SEAL_NONCE_LEN + 4);
    input.extend_from_slice(key);
    input.extend_from_slice(nonce);
    input.extend_from_slice(&[0; 4]);
    for (i, chunk) in buf.chunks_mut(DIGEST_LEN).enumerate() {
        let n = input.len();
        input[n - 4..].copy_from_slice(&(i as u32).to_be_bytes());
        let block = sha1(&input);
        for (b, k) in chunk.iter_mut().zip(block.iter()) {
            *b ^= k;
        }
    }
    wipe(&mut input);
}

/// Opens the sealed form; the reason in the log when this build cannot.
fn parse_sealed(keys: &mut Keys, path: &str, data: &mut [u8], key: Option<&[u8; 32]>) -> bool {
    let Some(key) = key else {
        crate::log_info!("streamkeys: {path} is sealed and this build has no key to open it");
        return false;
    };
    let head = SEAL_MAGIC.len() + SEAL_NONCE_LEN + DIGEST_LEN;
    if data.len() < head {
        crate::log_info!("streamkeys: {path} is cut short");
        return false;
    }
    let (front, text) = data.split_at_mut(head);
    let nonce = &front[SEAL_MAGIC.len()..SEAL_MAGIC.len() + SEAL_NONCE_LEN];
    let tag = &front[SEAL_MAGIC.len() + SEAL_NONCE_LEN..];
    apply_keystream(key, nonce, text);
    let mut signed = Vec::with_capacity(32 + SEAL_NONCE_LEN + text.len());
    signed.extend_from_slice(key);
    signed.extend_from_slice(nonce);
    signed.extend_from_slice(text);
    let check = sha1(&signed);
    wipe(&mut signed);
    if check[..] != tag[..] {
        crate::log_info!("streamkeys: {path} was sealed with a key this build does not have");
        return false;
    }
    parse_text(keys, text);
    true
}

/// Reads `path`, sealed or plain. False when it is not there.
fn load(keys: &mut Keys, path: &str) -> bool {
    let Ok(mut data) = std::fs::read(path) else { return false };
    if data.len() > MAX_FILE {
        crate::log_info!("streamkeys: {path} is over {MAX_FILE} bytes, ignored");
        wipe(&mut data);
        return true;
    }
    if data.starts_with(SEAL_MAGIC) {
        parse_sealed(keys, path, &mut data, KEY.as_ref());
    } else {
        parse_text(keys, &data);
    }
    wipe(&mut data);
    true
}

fn sealed_path() -> String {
    format!("{}/components/streaming-keys.bin", crate::core::respath::SONIX_RESOURCE_DIR)
}

fn plain_path() -> String {
    format!("{}/components/streaming-keys.ini", crate::core::respath::SONIX_RESOURCE_DIR)
}

pub fn init() {
    let configured = crate::core::config::main().get_or("streaming", "keys_file", "").to_string();
    let mut keys = Keys::default();
    let path = if !configured.is_empty() {
        load(&mut keys, &configured).then(|| configured.clone())
    } else if load(&mut keys, &sealed_path()) {
        Some(sealed_path())
    } else if load(&mut keys, &plain_path()) {
        Some(plain_path())
    } else {
        None
    };
    let Some(path) = path else {
        crate::log_info!(
            "streamkeys: no {}, Tidal, Qobuz, podcasts and Last.fm stay off",
            if configured.is_empty() { sealed_path() } else { configured }
        );
        return;
    };
    let yes = |a: &str, b: &str| if !a.is_empty() && !b.is_empty() { "yes" } else { "no" };
    crate::log_info!(
        "streamkeys: from {path} -- Qobuz {}, Tidal {}, Podcast {}, Last.fm {}",
        yes(&keys.qobuz_app_id, &keys.qobuz_app_secret),
        yes(&keys.tidal_client_id, &keys.tidal_client_secret),
        yes(&keys.podcast_key, &keys.podcast_secret),
        yes(&keys.lastfm_key, &keys.lastfm_secret)
    );
    keys.source = path;
    *KEYS.lock().unwrap_or_else(|e| e.into_inner()) = Some(keys);
}

fn get(f: impl Fn(&Keys) -> &String) -> Option<String> {
    KEYS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|k| f(k).clone()).filter(|s| !s.is_empty())
}

pub fn qobuz_app_id() -> Option<String> {
    get(|k| &k.qobuz_app_id)
}
pub fn qobuz_app_secret() -> Option<String> {
    get(|k| &k.qobuz_app_secret)
}
pub fn tidal_client_id() -> Option<String> {
    get(|k| &k.tidal_client_id)
}
pub fn tidal_client_secret() -> Option<String> {
    get(|k| &k.tidal_client_secret)
}
pub fn podcast_key() -> Option<String> {
    get(|k| &k.podcast_key)
}
pub fn podcast_secret() -> Option<String> {
    get(|k| &k.podcast_secret)
}
pub fn lastfm_key() -> Option<String> {
    get(|k| &k.lastfm_key)
}
pub fn lastfm_secret() -> Option<String> {
    get(|k| &k.lastfm_secret)
}

/// Where the keys came from, when any were read.
pub fn source() -> Option<String> {
    KEYS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|k| k.loaded_any).map(|k| k.source.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    const INI: &str = "# keys\n[qobuz]\n app_id = 123 \napp_secret=s\n[tidal]\nclient_id=t\n[x]\napp_id=no\n";

    #[test]
    fn plain() {
        let mut k = Keys::default();
        parse_text(&mut k, INI.as_bytes());
        assert_eq!((k.qobuz_app_id.as_str(), k.qobuz_app_secret.as_str()), ("123", "s"));
        assert_eq!(k.tidal_client_id, "t");
        assert!(k.loaded_any);
    }

    #[test]
    fn sealed_round_trip() {
        let key = [7u8; 32];
        let nonce = [9u8; SEAL_NONCE_LEN];
        let mut text = INI.as_bytes().to_vec();
        let mut signed = key.to_vec();
        signed.extend_from_slice(&nonce);
        signed.extend_from_slice(&text);
        let tag = sha1(&signed);
        apply_keystream(&key, &nonce, &mut text);
        let mut sealed = SEAL_MAGIC.to_vec();
        sealed.extend_from_slice(&nonce);
        sealed.extend_from_slice(&tag);
        sealed.extend_from_slice(&text);

        let mut k = Keys::default();
        assert!(parse_sealed(&mut k, "x", &mut sealed.clone(), Some(&key)));
        assert_eq!(k.qobuz_app_id, "123");
        let mut k = Keys::default();
        assert!(!parse_sealed(&mut k, "x", &mut sealed, Some(&[8u8; 32])));
        assert!(!k.loaded_any);
    }
}
