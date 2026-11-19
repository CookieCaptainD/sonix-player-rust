//! `src/system/streaming/tidal.c`: the Tidal API. OAuth2 device-code login
//! (no password ever passes through), a week-long token renewed from the
//! refresh token on a 401, and a track address that is a base64 manifest:
//! BTS (one file) or DASH (segments to reassemble). The session lives in
//! tidal_session.ini beside device_config.ini (JWTs do not fit config.c).

use super::streamkeys;
use crate::core::json::{Doc, TokId};
use crate::core::lang::{tr, trf};
use crate::core::{base64, config};
use crate::net::http::{self, Request};
use std::cell::RefCell;
use std::sync::{Mutex, MutexGuard};

/// r_usr to read, w_usr to write; not w_sub (a key lacking it refuses all).
const SCOPE_DEFAULT: &str = "r_usr w_usr";
/// Progressive JPEG: 640 usually exceeds the decoder's budget.
const COVER_PX_DEFAULT: i32 = 320;
const FAVORITES_PAGE: usize = 50;
const API_DEFAULT: &str = "https://api.tidal.com/v1";
const AUTH_DEFAULT: &str = "https://auth.tidal.com/v1/oauth2";
const IMAGES: &str = "https://resources.tidal.com/images";
const TIMEOUT_SECS: u32 = 15;
const BODY_LIMIT: usize = 2 * 1024 * 1024;
const MANIFEST_LIMIT: usize = 256 * 1024;
const TOKEN_MARGIN_SECS: i64 = 60;
const CLIENT_VERSION: &str = "2025.7.16";
const SESSION_FILE: &str = "tidal_session.ini";

pub const QUALITY_LOW: i32 = 0;
pub const QUALITY_HIGH: i32 = 1;
pub const QUALITY_LOSSLESS: i32 = 2;
pub const QUALITY_HIRES: i32 = 3;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Track {
    pub id: i64,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_id: String,
    pub cover: String,
    pub duration: i32,
    pub track_number: i32,
    pub hires: bool,
    pub streamable: bool,
    pub bit_depth: i32,
    pub sample_rate: i32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Album {
    pub id: i64,
    pub id_text: String,
    pub title: String,
    pub artist: String,
    pub cover: String,
    /// Year only.
    pub released: String,
    pub track_count: i32,
    pub hires: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Artist {
    pub id: i64,
    pub name: String,
    pub image: String,
    pub album_count: i32,
}

/// Playlists are addressed by UUID.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub owner: String,
    pub image: String,
    pub track_count: i32,
}

/// What is shown while waiting for the code to be typed on a phone.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Login {
    pub user_code: String,
    /// Already prefixed with https://.
    pub verification_url: String,
    pub device_code: String,
    pub interval_secs: i32,
    pub expires_secs: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginState {
    Pending,
    Ok,
    Expired,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum StreamKind {
    /// One file at `url`.
    #[default]
    File,
    /// `init_url`, then `media_template` with $Number$ from start_number.
    Dash,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrackStream {
    pub kind: StreamKind,
    pub mime: String,
    pub codecs: String,
    pub sample_rate: i32,
    pub bit_depth: i32,
    pub url: String,
    pub init_url: String,
    pub media_template: String,
    pub start_number: i32,
    pub segment_count: i32,
}

struct Session {
    api_url: String,
    auth_url: String,
    client_id: String,
    client_secret: String,
    scope_encoded: String,
    cover_px: i32,
    access_token: String,
    refresh_token: String,
    expires_at: i64,
    country: String,
    user_id: String,
    display_name: String,
    quality: i32,
}

static S: Mutex<Session> = Mutex::new(Session {
    api_url: String::new(),
    auth_url: String::new(),
    client_id: String::new(),
    client_secret: String::new(),
    scope_encoded: String::new(),
    cover_px: COVER_PX_DEFAULT,
    access_token: String::new(),
    refresh_token: String::new(),
    expires_at: 0,
    country: String::new(),
    user_id: String::new(),
    display_name: String::new(),
    quality: QUALITY_LOSSLESS,
});

fn sess() -> MutexGuard<'static, Session> {
    S.lock().unwrap_or_else(|e| e.into_inner())
}

thread_local! {
    static LAST_ERROR: RefCell<String> = const { RefCell::new(String::new()) };
}

pub fn last_error() -> String {
    LAST_ERROR.with(|e| e.borrow().clone())
}

fn set_error(what: &str) {
    LAST_ERROR.with(|e| *e.borrow_mut() = what.to_string());
}

fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

// ---------------------------------------------------------------------------
// quality
// ---------------------------------------------------------------------------

/// Tidal's names; no HI_RES (the MQA tier is gone).
pub fn quality_name(q: i32) -> &'static str {
    match q {
        QUALITY_LOW => "LOW",
        QUALITY_HIGH => "HIGH",
        QUALITY_HIRES => "HI_RES_LOSSLESS",
        _ => "LOSSLESS",
    }
}

pub fn quality() -> i32 {
    sess().quality
}

pub fn set_quality(q: i32) {
    if !(QUALITY_LOW..=QUALITY_HIRES).contains(&q) {
        return;
    }
    sess().quality = q;
    let mut c = config::main();
    c.set_int("tidal", "quality", q as i64);
    c.save();
}

/// A guess for the file name before the manifest says.
pub fn expected_mime() -> &'static str {
    if matches!(quality(), QUALITY_LOW | QUALITY_HIGH) {
        "audio/mp4"
    } else {
        "audio/flac"
    }
}

// ---------------------------------------------------------------------------
// session
// ---------------------------------------------------------------------------

fn session_path() -> Option<std::path::PathBuf> {
    let cfg = config::main().path()?.to_path_buf();
    Some(match cfg.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(dir) => dir.join(SESSION_FILE),
        None => std::path::PathBuf::from(SESSION_FILE),
    })
}

fn session_text(s: &Session) -> String {
    format!(
        "access_token={}\nrefresh_token={}\nexpires_at={}\ncountry={}\nuser_id={}\nuser={}\n",
        s.access_token, s.refresh_token, s.expires_at, s.country, s.user_id, s.display_name
    )
}

/// Through a temporary file: a dying battery must not leave it empty.
fn save_session() {
    let Some(path) = session_path() else { return };
    let text = session_text(&sess());
    let tmp = path.with_extension("ini.tmp");
    if std::fs::write(&tmp, text).is_err() || std::fs::rename(&tmp, &path).is_err() {
        crate::log_err!("tidal: the session was not saved");
        let _ = std::fs::remove_file(&tmp);
    }
}

fn apply_session_line(s: &mut Session, line: &str) {
    let Some((key, value)) = line.split_once('=') else { return };
    match key {
        "access_token" => s.access_token = value.to_string(),
        "refresh_token" => s.refresh_token = value.to_string(),
        "expires_at" => s.expires_at = crate::core::utils::strtoll(value).unwrap_or(0),
        "country" => s.country = value.to_string(),
        "user_id" => s.user_id = value.to_string(),
        "user" => s.display_name = value.to_string(),
        _ => {}
    }
}

fn load_session() {
    let Some(text) = session_path().and_then(|p| std::fs::read_to_string(p).ok()) else { return };
    let mut s = sess();
    for line in text.lines() {
        apply_session_line(&mut s, line);
    }
}

pub fn init() {
    let (api, auth, scope, mut cover_px, quality) = {
        let c = config::main();
        (
            c.get_or("tidal", "base_url", API_DEFAULT).to_string(),
            c.get_or("tidal", "auth_url", AUTH_DEFAULT).to_string(),
            c.get_or("tidal", "scope", SCOPE_DEFAULT).to_string(),
            c.get_int("tidal", "cover_size", COVER_PX_DEFAULT as i64) as i32,
            c.get_int("tidal", "quality", QUALITY_LOSSLESS as i64) as i32,
        )
    };
    // Only the sizes the CDN serves: any other is a 403 on every cover.
    if ![80, 160, 320, 640, 1280].contains(&cover_px) {
        crate::log_info!("tidal: cover_size {cover_px} is not a size Tidal serves, using {COVER_PX_DEFAULT}");
        cover_px = COVER_PX_DEFAULT;
    }
    {
        let mut s = sess();
        s.api_url = api;
        s.auth_url = auth;
        // Spaces become %20 once, here.
        s.scope_encoded = http::url_encode(&scope);
        s.cover_px = cover_px;
        s.client_id = streamkeys::tidal_client_id().unwrap_or_default();
        s.client_secret = streamkeys::tidal_client_secret().unwrap_or_default();
        s.quality = if (QUALITY_LOW..=QUALITY_HIRES).contains(&quality) { quality } else { QUALITY_LOSSLESS };
    }
    load_session();
    // A session left in device_config.ini is truncated and worthless.
    let mut c = config::main();
    if c.get("tidal", "access_token").is_some() {
        crate::log_info!("tidal: found an old truncated session, dropping it");
        c.set("tidal", "access_token", "");
        c.set("tidal", "refresh_token", "");
        let mut s = sess();
        if s.country.is_empty() {
            s.country = c.get_or("tidal", "country", "").to_string();
        }
        if s.user_id.is_empty() {
            s.user_id = c.get_or("tidal", "user_id", "").to_string();
        }
        if s.display_name.is_empty() {
            s.display_name = c.get_or("tidal", "user", "").to_string();
        }
        drop(s);
        c.save();
    }
    drop(c);
    crate::log_info!(
        "tidal: {}, {}",
        if configured() { "configured" } else { "no application keys" },
        if logged_in() { "saved session" } else { "no session" }
    );
}

pub fn configured() -> bool {
    let s = sess();
    !s.client_id.is_empty() && !s.client_secret.is_empty()
}

/// The refresh token decides: an expired access token renews itself.
pub fn logged_in() -> bool {
    configured() && !sess().refresh_token.is_empty()
}

pub fn display_name() -> String {
    sess().display_name.clone()
}

pub fn logout() {
    {
        let mut s = sess();
        s.access_token.clear();
        s.refresh_token.clear();
        s.expires_at = 0;
        s.country.clear();
        s.user_id.clear();
        s.display_name.clear();
    }
    save_session();
    crate::log_info!("tidal: session closed");
}

// ---------------------------------------------------------------------------
// requests
// ---------------------------------------------------------------------------

fn text(doc: &Doc, tok: Option<TokId>) -> String {
    let Some(t) = tok else { return String::new() };
    doc.str(t).or_else(|| doc.int(t).map(|v| v.to_string())).unwrap_or_default()
}

fn obj_text(doc: &Doc, obj: Option<TokId>, key: &str) -> String {
    text(doc, obj.and_then(|o| doc.get(o, key)))
}

/// The catalogue differs by country, and an empty answer is the failure.
fn country() -> String {
    let c = sess().country.clone();
    if c.is_empty() {
        "US".into()
    } else {
        c
    }
}

fn auth_headers() -> String {
    format!("Authorization: Bearer {}\r\nx-tidal-client-version: {CLIENT_VERSION}\r\n", sess().access_token)
}

/// userMessage, error_description, error, or the status.
fn note_api_error(doc: Option<&Doc>, status: i32) {
    let msg = doc.and_then(|d| {
        let root = Some(d.root());
        ["userMessage", "error_description", "error"].iter().map(|k| obj_text(d, root, k)).find(|m| !m.is_empty())
    });
    set_error(&msg.unwrap_or_else(|| trf("tidal_answered_with", &[&status])));
}

/// A form POST to the auth endpoint: (body, status).
fn auth_post(path: &str, form: &str) -> Option<(String, i32)> {
    let url = format!("{}/{path}", sess().auth_url);
    let req = Request {
        method: Some("POST"),
        body: Some(form.as_bytes()),
        content_type: Some("application/x-www-form-urlencoded"),
        // "Not authorized yet" is a 400 with the reason in the body.
        want_error_body: true,
        ..Default::default()
    };
    let (body, status) = http::request(&url, &req, BODY_LIMIT, TIMEOUT_SECS);
    let Some(body) = body else {
        let why = http::last_error().unwrap_or_default();
        set_error(&if why.is_empty() { tr("tidal_no_reply") } else { why });
        return None;
    };
    let body = String::from_utf8_lossy(&body).into_owned();
    if Doc::parse(&body).is_none() {
        set_error(&tr("tidal_unreadable_tidal_reply"));
        return None;
    }
    Some((body, status))
}

/// A new access token from the refresh token; a refusal closes the session.
fn token_refresh() -> bool {
    let form = {
        let s = sess();
        if s.refresh_token.is_empty() || s.client_id.is_empty() || s.client_secret.is_empty() {
            return false;
        }
        format!(
            "grant_type=refresh_token&refresh_token={}&client_id={}&client_secret={}",
            s.refresh_token, s.client_id, s.client_secret
        )
    };
    let Some((body, status)) = auth_post("token", &form) else { return false };
    let doc = Doc::parse(&body).unwrap();
    let root = doc.root();
    let token = obj_text(&doc, Some(root), "access_token");
    let expires_in = doc.obj_int(root, "expires_in", 0);
    if status != 200 || token.is_empty() {
        note_api_error(Some(&doc), status);
        if (400..500).contains(&status) {
            crate::log_info!("tidal: the refresh was refused, session closed");
            logout();
        }
        return false;
    }
    {
        let mut s = sess();
        s.access_token = token;
        s.expires_at = if expires_in > 0 { now_secs() + expires_in } else { 0 };
        // The country travels with the token.
        let cc = obj_text(&doc, doc.get(root, "user"), "countryCode");
        if !cc.is_empty() {
            s.country = cc;
        }
    }
    save_session();
    crate::log_info!("tidal: token refreshed");
    true
}

fn token_is_fresh() -> bool {
    let s = sess();
    !s.access_token.is_empty() && (s.expires_at <= 0 || now_secs() + TOKEN_MARGIN_SECS < s.expires_at)
}

fn ensure_token() -> bool {
    if token_is_fresh() || token_refresh() {
        return true;
    }
    if last_error().is_empty() {
        set_error(&tr("tidal_session_renew_failed"));
    }
    false
}

/// One request with renewal on a 401 (once: twice would be a loop).
fn send(url: &str, method: Option<&str>, form: Option<&str>, extra: Option<&str>) -> Option<(Vec<u8>, i32)> {
    for attempt in 0..2 {
        let headers = format!("{}{}", auth_headers(), extra.unwrap_or(""));
        let req = Request {
            method,
            extra_headers: Some(&headers),
            body: form.map(str::as_bytes),
            want_error_body: true,
            // A 401 with an empty body must still reach the refresh.
            allow_empty_body: true,
            ..Default::default()
        };
        let (body, status) = http::request(url, &req, BODY_LIMIT, TIMEOUT_SECS);
        let Some(body) = body else {
            let why = http::last_error().unwrap_or_default();
            set_error(&if why.is_empty() { tr("tidal_no_reply") } else { why });
            return None;
        };
        if status == 401 && attempt == 0 {
            if token_refresh() {
                continue;
            }
            if last_error().is_empty() {
                set_error(&tr("tidal_session_expired"));
            }
            return None;
        }
        return Some((body, status));
    }
    None
}

/// The body of a 200 reply, parsed by the caller.
fn api_call(url: &str) -> Option<String> {
    set_error("");
    if !configured() {
        set_error(&tr("api_keys_unavailable"));
        return None;
    }
    if !logged_in() {
        set_error(&tr("tidal_not_signed_in"));
        return None;
    }
    if !ensure_token() {
        return None;
    }
    let (body, status) = send(url, None, None, None)?;
    let body = String::from_utf8_lossy(&body).into_owned();
    let Some(doc) = Doc::parse(&body) else {
        set_error(&tr("tidal_unreadable_tidal_reply"));
        return None;
    };
    if status != 200 {
        note_api_error(Some(&doc), status);
        return None;
    }
    drop(doc);
    Some(body)
}

fn with_reply<T>(url: &str, f: impl FnOnce(&Doc) -> T) -> Option<T> {
    let body = api_call(url)?;
    Some(f(&Doc::parse(&body)?))
}

/// POST/DELETE with a form; success is any 2xx (a DELETE answers 204).
fn api_write(method: &str, url: &str, form: Option<&str>, extra: Option<&str>) -> Option<Vec<u8>> {
    set_error("");
    if !logged_in() {
        set_error(&tr("tidal_not_signed_in"));
        return None;
    }
    if !ensure_token() {
        return None;
    }
    let (body, status) = send(url, Some(method), form, extra)?;
    if !(200..300).contains(&status) {
        let text = String::from_utf8_lossy(&body).into_owned();
        note_api_error(Doc::parse(&text).as_ref().filter(|_| !text.is_empty()), status);
        crate::log_err!("tidal: {method} {url} -> {status}: {}", last_error());
        return None;
    }
    Some(body)
}

// ---------------------------------------------------------------------------
// device-code sign-in
// ---------------------------------------------------------------------------

pub fn login_begin() -> Option<Login> {
    set_error("");
    if !configured() {
        set_error(&tr("api_keys_unavailable"));
        return None;
    }
    let form = {
        let s = sess();
        format!("client_id={}&scope={}", s.client_id, s.scope_encoded)
    };
    let (body, status) = auth_post("device_authorization", &form)?;
    let doc = Doc::parse(&body)?;
    if status != 200 {
        note_api_error(Some(&doc), status);
        return None;
    }
    let root = Some(doc.root());
    let mut where_ = obj_text(&doc, root, "verificationUriComplete");
    if where_.is_empty() {
        where_ = obj_text(&doc, root, "verificationUri");
    }
    if !where_.is_empty() && !where_.starts_with("http://") && !where_.starts_with("https://") {
        where_ = format!("https://{where_}");
    }
    let mut login = Login {
        device_code: obj_text(&doc, root, "deviceCode"),
        user_code: obj_text(&doc, root, "userCode"),
        verification_url: where_,
        interval_secs: doc.obj_int(doc.root(), "interval", 2) as i32,
        expires_secs: doc.obj_int(doc.root(), "expiresIn", 300) as i32,
    };
    if login.interval_secs < 1 {
        login.interval_secs = 2;
    }
    if login.device_code.is_empty() || login.user_code.is_empty() {
        set_error(&tr("tidal_gave_no_login_code"));
        return None;
    }
    Some(login)
}

/// One poll, no more often than interval_secs. On Ok the tokens are stored.
pub fn login_poll(login: &Login) -> LoginState {
    set_error("");
    if login.device_code.is_empty() {
        return LoginState::Error;
    }
    let form = {
        let s = sess();
        format!(
            "client_id={}&client_secret={}&device_code={}&grant_type=urn:ietf:params:oauth:grant-type:device_code&scope={}",
            s.client_id, s.client_secret, login.device_code, s.scope_encoded
        )
    };
    let Some((body, status)) = auth_post("token", &form) else { return LoginState::Error };
    let doc = Doc::parse(&body).unwrap();
    let root = doc.root();
    if status != 200 {
        let error = obj_text(&doc, Some(root), "error");
        if error == "authorization_pending" || doc.obj_int(root, "sub_status", 0) == 1002 {
            return LoginState::Pending;
        }
        if error == "expired_token" {
            return LoginState::Expired;
        }
        note_api_error(Some(&doc), status);
        return LoginState::Error;
    }
    let access = obj_text(&doc, Some(root), "access_token");
    let refresh = obj_text(&doc, Some(root), "refresh_token");
    let expires_in = doc.obj_int(root, "expires_in", 0);
    if access.is_empty() || refresh.is_empty() {
        set_error(&tr("tidal_gave_no_session_tokens"));
        return LoginState::Error;
    }
    let user = doc.get(root, "user");
    let cc = obj_text(&doc, user, "countryCode");
    let uid = user.map(|u| doc.obj_int(u, "userId", 0)).filter(|id| *id > 0).map(|id| id.to_string()).unwrap_or_default();
    let name = ["username", "nickname", "email"].iter().map(|k| obj_text(&doc, user, k)).find(|n| !n.is_empty());
    if uid.is_empty() {
        // Without it favourites and playlists have no URL.
        set_error(&tr("tidal_account_unknown"));
        return LoginState::Error;
    }
    {
        let mut s = sess();
        s.access_token = access;
        s.refresh_token = refresh;
        s.expires_at = if expires_in > 0 { now_secs() + expires_in } else { 0 };
        s.country = if cc.is_empty() { "US".into() } else { cc };
        s.user_id = uid;
        s.display_name = name.unwrap_or_else(|| tr("tidal"));
        crate::log_info!("tidal: logged in as {} ({})", s.display_name, s.country);
    }
    save_session();
    LoginState::Ok
}

// ---------------------------------------------------------------------------
// covers: a UUID with dashes as slashes
// ---------------------------------------------------------------------------

fn image_url(uuid: &str, size_px: i32) -> String {
    if uuid.is_empty() {
        return String::new();
    }
    format!("{IMAGES}/{}/{size_px}x{size_px}.jpg", uuid.replace('-', "/"))
}

pub fn cover_px() -> i32 {
    sess().cover_px
}

/// Album sizes: 80, 160, 320, 640, 1280.
pub fn cover_url(uuid: &str, size_px: i32) -> String {
    image_url(uuid, if size_px > 0 { size_px } else { cover_px() })
}

/// Artist sizes: 160, 320, 480, 750.
pub fn artist_image_url(uuid: &str, size_px: i32) -> String {
    image_url(uuid, if size_px > 0 { size_px } else { 320 })
}

// ---------------------------------------------------------------------------
// from JSON
// ---------------------------------------------------------------------------

/// mediaMetadata.tags when present, audioQuality otherwise.
fn read_hires(doc: &Doc, obj: TokId) -> bool {
    if let Some(tags) = doc.path(obj, "mediaMetadata.tags") {
        if doc.items(tags).any(|t| doc.str(t).as_deref() == Some("HIRES_LOSSLESS")) {
            return true;
        }
    }
    matches!(obj_text(doc, Some(obj), "audioQuality").as_str(), "HI_RES" | "HI_RES_LOSSLESS")
}

/// "artist", else the first of "artists".
fn read_artist_name(doc: &Doc, obj: TokId) -> String {
    let name = obj_text(doc, doc.get(obj, "artist"), "name");
    if !name.is_empty() {
        return name;
    }
    obj_text(doc, doc.get(obj, "artists").and_then(|a| doc.at(a, 0)), "name")
}

fn read_album(doc: &Doc, obj: Option<TokId>) -> Album {
    let Some(o) = obj else { return Album::default() };
    let id = doc.obj_int(o, "id", 0);
    let cover = obj_text(doc, obj, "cover");
    Album {
        id,
        id_text: id.to_string(),
        title: obj_text(doc, obj, "title"),
        track_count: doc.obj_int(o, "numberOfTracks", 0) as i32,
        hires: read_hires(doc, o),
        artist: read_artist_name(doc, o),
        cover: if cover.is_empty() { String::new() } else { cover_url(&cover, 0) },
        released: obj_text(doc, obj, "releaseDate").chars().take(4).collect(),
    }
}

fn read_track(doc: &Doc, obj: Option<TokId>, hint: Option<&Album>) -> Track {
    let Some(o) = obj else { return Track::default() };
    let mut t = Track {
        id: doc.obj_int(o, "id", 0),
        title: obj_text(doc, obj, "title"),
        duration: doc.obj_int(o, "duration", 0) as i32,
        track_number: doc.obj_int(o, "trackNumber", 0) as i32,
        hires: read_hires(doc, o),
        // allowed at all, and ready now.
        streamable: doc.obj_bool(o, "allowStreaming", true) && doc.obj_bool(o, "streamReady", true),
        artist: read_artist_name(doc, o),
        ..Default::default()
    };
    if let Some(album) = doc.get(o, "album") {
        t.album = obj_text(doc, Some(album), "title");
        let id = doc.obj_int(album, "id", 0);
        if id > 0 {
            t.album_id = id.to_string();
        }
        let cover = obj_text(doc, Some(album), "cover");
        if !cover.is_empty() {
            t.cover = cover_url(&cover, 0);
        }
    }
    if let Some(a) = hint {
        if t.album.is_empty() {
            t.album = a.title.clone();
        }
        if t.album_id.is_empty() {
            t.album_id = a.id_text.clone();
        }
        if t.cover.is_empty() {
            t.cover = a.cover.clone();
        }
        if t.artist.is_empty() {
            t.artist = a.artist.clone();
        }
    }
    t
}

fn read_artist(doc: &Doc, obj: Option<TokId>) -> Artist {
    let Some(o) = obj else { return Artist::default() };
    let picture = obj_text(doc, obj, "picture");
    Artist {
        id: doc.obj_int(o, "id", 0),
        name: obj_text(doc, obj, "name"),
        image: if picture.is_empty() { String::new() } else { artist_image_url(&picture, 320) },
        album_count: 0,
    }
}

fn read_playlist(doc: &Doc, obj: Option<TokId>) -> Playlist {
    let Some(o) = obj else { return Playlist::default() };
    // The square image, else the 3:2 one.
    let mut image = obj_text(doc, obj, "squareImage");
    if image.is_empty() {
        image = obj_text(doc, obj, "image");
    }
    Playlist {
        id: obj_text(doc, obj, "uuid"),
        name: obj_text(doc, obj, "title"),
        track_count: doc.obj_int(o, "numberOfTracks", 0) as i32,
        owner: obj_text(doc, doc.get(o, "creator"), "name"),
        image: if image.is_empty() { String::new() } else { image_url(&image, 320) },
    }
}

/// Flat {"items":[x]} and wrapped {"items":[{"item":x}]} both.
fn read_items<T>(doc: &Doc, container: Option<TokId>, max: usize, read: impl Fn(&Doc, Option<TokId>) -> T) -> Vec<T> {
    let Some(items) = container.and_then(|c| doc.get(c, "items")) else { return Vec::new() };
    doc.items(items).take(max).map(|e| read(doc, Some(doc.get(e, "item").unwrap_or(e)))).collect()
}

fn fetch_list<T>(url: &str, max: usize, read: impl Fn(&Doc, Option<TokId>) -> T) -> Option<Vec<T>> {
    with_reply(url, |doc| read_items(doc, Some(doc.root()), max, read))
}

fn api() -> String {
    sess().api_url.clone()
}

/// Per-type endpoints; the type-named envelope first, the root otherwise.
fn search<T>(kind: &str, query: &str, offset: usize, max: usize, read: impl Fn(&Doc, Option<TokId>) -> T) -> Option<Vec<T>> {
    if query.is_empty() || max == 0 {
        return Some(Vec::new());
    }
    let url = format!(
        "{}/search/{kind}?countryCode={}&query={}&limit={max}&offset={offset}",
        api(),
        country(),
        http::url_encode(query)
    );
    with_reply(&url, |doc| {
        let bucket = doc.get(doc.root(), kind);
        let list = read_items(doc, Some(bucket.unwrap_or(doc.root())), max, read);
        if list.is_empty() {
            crate::log_err!(
                "tidal: search {kind} '{query}' -> no results (bucket '{kind}' {})",
                if bucket.is_some() { "found" } else { "missing, read the root" }
            );
        }
        list
    })
}

pub fn search_tracks(query: &str, offset: usize, max: usize) -> Option<Vec<Track>> {
    search("tracks", query, offset, max, |d, o| read_track(d, o, None))
}

pub fn search_albums(query: &str, offset: usize, max: usize) -> Option<Vec<Album>> {
    search("albums", query, offset, max, read_album)
}

pub fn search_artists(query: &str, offset: usize, max: usize) -> Option<Vec<Artist>> {
    search("artists", query, offset, max, read_artist)
}

/// The album first (its rows do not repeat cover and artist), then the tracks.
pub fn album_tracks(album_id: &str, offset: usize, max: usize) -> Option<Vec<Track>> {
    if album_id.is_empty() || max == 0 {
        return Some(Vec::new());
    }
    let id = http::url_encode(album_id);
    let album = with_reply(&format!("{}/albums/{id}?countryCode={}", api(), country()), |d| read_album(d, Some(d.root())))
        .unwrap_or_default();
    let url = format!("{}/albums/{id}/tracks?countryCode={}&limit={max}&offset={offset}", api(), country());
    with_reply(&url, |doc| read_items(doc, Some(doc.root()), max, |d, o| read_track(d, o, Some(&album))))
}

pub fn artist_albums(artist_id: i64, offset: usize, max: usize) -> Option<Vec<Album>> {
    if max == 0 {
        return Some(Vec::new());
    }
    fetch_list(&format!("{}/artists/{artist_id}/albums?countryCode={}&limit={max}&offset={offset}", api(), country()), max, read_album)
}

/// Tidal caps a request at a hundred.
pub fn playlist_tracks(playlist_id: &str, offset: usize, max: usize) -> Option<Vec<Track>> {
    if playlist_id.is_empty() || max == 0 {
        return Some(Vec::new());
    }
    let limit = max.min(100);
    let url = format!(
        "{}/playlists/{}/tracks?countryCode={}&limit={limit}&offset={offset}",
        api(),
        http::url_encode(playlist_id),
        country()
    );
    fetch_list(&url, limit, |d, o| read_track(d, o, None))
}

fn not_signed_in() -> bool {
    if logged_in() {
        return false;
    }
    set_error(&tr("tidal_not_signed_in"));
    true
}

/// Newest first (Tidal's default is ascending).
fn favorites<T>(kind: &str, offset: usize, max: usize, read: impl Fn(&Doc, Option<TokId>) -> T) -> Option<Vec<T>> {
    if max == 0 {
        return Some(Vec::new());
    }
    if not_signed_in() {
        return None;
    }
    let uid = sess().user_id.clone();
    let url = format!(
        "{}/users/{uid}/favorites/{kind}?countryCode={}&limit={max}&offset={offset}&order=DATE&orderDirection=DESC",
        api(),
        country()
    );
    fetch_list(&url, max, read)
}

pub fn favorite_tracks(offset: usize, max: usize) -> Option<Vec<Track>> {
    favorites("tracks", offset, max, |d, o| read_track(d, o, None))
}

pub fn favorite_albums(offset: usize, max: usize) -> Option<Vec<Album>> {
    favorites("albums", offset, max, read_album)
}

pub fn favorite_artists(offset: usize, max: usize) -> Option<Vec<Artist>> {
    favorites("artists", offset, max, read_artist)
}

pub fn user_playlists(offset: usize, max: usize) -> Option<Vec<Playlist>> {
    if max == 0 {
        return Some(Vec::new());
    }
    if not_signed_in() {
        return None;
    }
    let uid = sess().user_id.clone();
    fetch_list(&format!("{}/users/{uid}/playlists?countryCode={}&limit={max}&offset={offset}", api(), country()), max, read_playlist)
}

/// "new", "top", "recommended" via the old /featured (see the C notes).
pub fn featured_albums(kind: &str, offset: usize, max: usize) -> Option<Vec<Album>> {
    if max == 0 {
        return Some(Vec::new());
    }
    let group = match kind {
        "top" => "top",
        "recommended" => "recommended",
        _ => "new",
    };
    fetch_list(&format!("{}/featured/{group}/albums?countryCode={}&limit={max}&offset={offset}", api(), country()), max, read_album)
}

// ---------------------------------------------------------------------------
// where the audio lives
// ---------------------------------------------------------------------------

/// One attribute of the tag starting at `tag`, entities resolved; None when
/// absent or cut (half a signed URL answers 403).
fn xml_attr(tag: &str, name: &str) -> Option<String> {
    let needle = format!(" {name}=\"");
    let end = tag.find('>');
    let at = tag.find(&needle).filter(|&a| end.is_none_or(|e| a <= e))? + needle.len();
    let close = tag[at..].find('"')? + at;
    let v = tag[at..close]
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&");
    (!v.is_empty()).then_some(v)
}

/// <S d=".." r="N"/>: one segment plus N repeats each.
fn dash_count_segments(mpd: &str) -> i32 {
    let Some(start) = mpd.find("<SegmentTimeline") else { return 0 };
    let timeline = &mpd[start..];
    let timeline = &timeline[..timeline.find("</SegmentTimeline>").unwrap_or(timeline.len())];
    let mut total = 0;
    let mut rest = timeline;
    while let Some(i) = rest.find("<S ") {
        total += 1;
        if let Some(r) = xml_attr(&rest[i..], "r").and_then(|r| r.trim().parse::<i64>().ok()) {
            if r > 0 {
                total += r as i32;
            }
        }
        rest = &rest[i + 1..];
    }
    total
}

fn parse_dash(mpd: &str) -> Result<TrackStream, &'static str> {
    let mut out = TrackStream { kind: StreamKind::Dash, ..Default::default() };
    let rep = mpd.find("<Representation").map(|i| &mpd[i..]);
    let tmpl = mpd.find("<SegmentTemplate").map(|i| &mpd[i..]);
    let (Some(rep), Some(tmpl)) = (rep, tmpl) else { return Err("tidal_manifest_unexpected") };
    let set = mpd.find("<AdaptationSet").map(|i| &mpd[i..]);
    // The codec decides everything: FLAC is unwrapped, the rest concatenated.
    out.codecs = xml_attr(rep, "codecs").or_else(|| set.and_then(|s| xml_attr(s, "codecs"))).ok_or("tidal_manifest_no_format")?;
    out.sample_rate = xml_attr(rep, "audioSamplingRate").and_then(|n| n.parse().ok()).unwrap_or(0);
    out.mime = set.and_then(|s| xml_attr(s, "mimeType")).unwrap_or_else(|| "audio/mp4".into());
    out.init_url = xml_attr(tmpl, "initialization").ok_or("tidal_manifest_no_start")?;
    out.media_template = xml_attr(tmpl, "media").ok_or("tidal_manifest_no_segment_urls")?;
    out.start_number = 1;
    if let Some(n) = xml_attr(tmpl, "startNumber") {
        // Bounded: added to the count it must stay inside an int.
        let n = crate::core::utils::strtoll(&n).unwrap_or(0);
        if !(0..=1_000_000).contains(&n) {
            return Err("tidal_manifest_missing_first_segment");
        }
        out.start_number = n as i32;
    }
    out.segment_count = dash_count_segments(mpd);
    if out.segment_count <= 0 {
        return Err("tidal_manifest_no_segment_count");
    }
    Ok(out)
}

fn parse_bts(text: &str) -> Result<TrackStream, &'static str> {
    let doc = Doc::parse(text).ok_or("tidal_manifest_unreadable")?;
    let root = Some(doc.root());
    let encryption = obj_text(&doc, root, "encryptionType");
    if !encryption.is_empty() && encryption != "NONE" {
        return Err("tidal_track_encrypted");
    }
    let url = text_at(&doc, doc.get(doc.root(), "urls"), 0);
    if url.is_empty() {
        return Err("tidal_no_track_address");
    }
    Ok(TrackStream {
        kind: StreamKind::File,
        mime: obj_text(&doc, root, "mimeType"),
        codecs: obj_text(&doc, root, "codecs"),
        url,
        ..Default::default()
    })
}

fn text_at(doc: &Doc, arr: Option<TokId>, i: usize) -> String {
    text(doc, arr.and_then(|a| doc.at(a, i)))
}

/// Where the track is: never guessed, read from manifestMimeType.
pub fn track_stream(track_id: i64) -> Option<TrackStream> {
    let url = format!(
        "{}/tracks/{track_id}/playbackinfopostpaywall?countryCode={}&audioquality={}&playbackmode=STREAM&assetpresentation=FULL",
        api(),
        country(),
        quality_name(quality())
    );
    let (bit_depth, sample_rate, mime_type, manifest) = with_reply(&url, |doc| {
        let root = doc.root();
        (
            doc.obj_int(root, "bitDepth", 0) as i32,
            doc.obj_int(root, "sampleRate", 0) as i32,
            obj_text(doc, Some(root), "manifestMimeType"),
            doc.get(root, "manifest").and_then(|t| doc.str(t)),
        )
    })?;
    let Some(manifest) = manifest else {
        set_error(&tr("tidal_no_track_address"));
        return None;
    };
    let Some(decoded) = base64::decode(manifest.as_bytes(), MANIFEST_LIMIT) else {
        set_error(&tr("tidal_manifest_undecodable"));
        return None;
    };
    let decoded = String::from_utf8_lossy(&decoded).into_owned();
    let parsed = if mime_type.contains("dash") { parse_dash(&decoded) } else { parse_bts(&decoded) };
    match parsed {
        Ok(mut s) => {
            // What Tidal granted, which can be less than asked.
            s.bit_depth = bit_depth;
            // The MPD's own rate wins when it declares one, as in C.
            if s.sample_rate == 0 {
                s.sample_rate = sample_rate;
            }
            Some(s)
        }
        Err(key) => {
            set_error(&tr(key));
            None
        }
    }
}

/// `media_template` with $Number$ replaced.
pub fn dash_segment_url(stream: &TrackStream, number: i32) -> Option<String> {
    stream.media_template.contains("$Number$").then(|| stream.media_template.replacen("$Number$", &number.to_string(), 1))
}

// ---------------------------------------------------------------------------
// writing to the account: POST with the id in the body, DELETE in the path
// ---------------------------------------------------------------------------

fn favorite_add(kind: &str, field: &str, id: &str) -> bool {
    if id.is_empty() {
        return false;
    }
    let uid = sess().user_id.clone();
    let url = format!("{}/users/{uid}/favorites/{kind}?countryCode={}", api(), country());
    api_write("POST", &url, Some(&format!("{field}={}", http::url_encode(id))), None).is_some()
}

fn favorite_remove(kind: &str, id: &str) -> bool {
    if id.is_empty() {
        return false;
    }
    let uid = sess().user_id.clone();
    let url = format!("{}/users/{uid}/favorites/{kind}/{}?countryCode={}", api(), http::url_encode(id), country());
    api_write("DELETE", &url, None, None).is_some()
}

pub fn favorite_add_track(track_id: i64) -> bool {
    favorite_add("tracks", "trackId", &track_id.to_string())
}

pub fn favorite_remove_track(track_id: i64) -> bool {
    favorite_remove("tracks", &track_id.to_string())
}

pub fn favorite_add_album(album_id: &str) -> bool {
    favorite_add("albums", "albumId", album_id)
}

pub fn favorite_remove_album(album_id: &str) -> bool {
    favorite_remove("albums", album_id)
}

/// Fifty a page (more is refused); a partial mirror beats none.
pub fn favorite_track_ids(max: usize) -> Option<Vec<i64>> {
    if max == 0 || not_signed_in() {
        return None;
    }
    let uid = sess().user_id.clone();
    let mut out = Vec::new();
    let mut offset = 0;
    while out.len() < max {
        let url = format!("{}/users/{uid}/favorites/tracks?countryCode={}&limit={FAVORITES_PAGE}&offset={offset}", api(), country());
        let Some(page) = with_reply(&url, |doc| {
            let Some(items) = doc.get(doc.root(), "items") else { return Vec::new() };
            doc.items(items).map(|e| doc.obj_int(doc.get(e, "item").unwrap_or(e), "id", 0)).collect::<Vec<_>>()
        }) else {
            return if out.is_empty() { None } else { Some(out) };
        };
        let last = page.len() < FAVORITES_PAGE;
        out.extend(page.into_iter().filter(|id| *id > 0).take(max - out.len()));
        if last {
            break;
        }
        offset += FAVORITES_PAGE;
    }
    crate::log_info!("tidal: {} favorite tracks in the mirror", out.len());
    Some(out)
}

pub fn playlist_delete(playlist_id: &str) -> bool {
    if playlist_id.is_empty() || not_signed_in() {
        return false;
    }
    let url = format!("{}/playlists/{}?countryCode={}", api(), http::url_encode(playlist_id), country());
    api_write("DELETE", &url, None, None).is_some()
}

/// 201 Created answers; the uuid is the new playlist.
pub fn playlist_create(name: &str) -> Option<String> {
    if not_signed_in() {
        return None;
    }
    if name.is_empty() {
        set_error(&tr("the_playlist_needs_a_name"));
        return None;
    }
    let uid = sess().user_id.clone();
    let url = format!("{}/users/{uid}/playlists?countryCode={}", api(), country());
    let body = api_write("POST", &url, Some(&format!("title={}&description=", http::url_encode(name))), None)?;
    let text = String::from_utf8_lossy(&body).into_owned();
    let Some(doc) = Doc::parse(&text) else {
        set_error(&tr("tidal_unreadable_tidal_reply"));
        return None;
    };
    let uuid = obj_text(&doc, Some(doc.root()), "uuid");
    if uuid.is_empty() {
        set_error(&tr("tidal_playlist_unnamed"));
        return None;
    }
    Some(uuid)
}

/// "If-None-Match: *" stands in for the playlist's ETag: appending cannot
/// conflict with any version.
pub fn playlist_add_track(playlist_id: &str, track_id: i64) -> bool {
    if playlist_id.is_empty() || not_signed_in() {
        return false;
    }
    let url = format!("{}/playlists/{}/items?countryCode={}", api(), http::url_encode(playlist_id), country());
    let form = format!("trackIds={track_id}&onArtifactNotFound=SKIP&onDupes=ADD");
    api_write("POST", &url, Some(&form), Some("If-None-Match: *\r\n")).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MPD: &str = r#"<MPD><Period><AdaptationSet mimeType="audio/mp4" contentType="audio">
        <Representation id="FLAC,96000,24" codecs="flac" bandwidth="2000" audioSamplingRate="96000">
        <SegmentTemplate timescale="96000" initialization="https://c/i.mp4?a=1&amp;b=2" media="https://c/$Number$.mp4?a=1&amp;b=2" startNumber="1">
        <SegmentTimeline><S d="384000" r="39"/><S d="100"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period></MPD>"#;

    #[test]
    fn dash_manifest() {
        let s = parse_dash(MPD).unwrap();
        assert_eq!((s.codecs.as_str(), s.sample_rate, s.mime.as_str()), ("flac", 96000, "audio/mp4"));
        assert_eq!(s.init_url, "https://c/i.mp4?a=1&b=2");
        assert_eq!(s.segment_count, 41);
        assert_eq!(dash_segment_url(&s, 7).unwrap(), "https://c/7.mp4?a=1&b=2");
        assert_eq!(parse_dash("<MPD/>"), Err("tidal_manifest_unexpected"));
    }

    #[test]
    fn bts_manifest() {
        let s = parse_bts(r#"{"mimeType":"audio/flac","codecs":"flac","encryptionType":"NONE","urls":["https:\/\/x\/a.flac"]}"#).unwrap();
        assert_eq!((s.kind, s.url.as_str()), (StreamKind::File, "https://x/a.flac"));
        assert_eq!(parse_bts(r#"{"encryptionType":"OLD_AES","urls":["x"]}"#), Err("tidal_track_encrypted"));
    }

    #[test]
    fn covers_and_items() {
        assert_eq!(image_url("c50c9146-3c7a-44e6", 320), "https://resources.tidal.com/images/c50c9146/3c7a/44e6/320x320.jpg");
        let doc = Doc::parse(r#"{"items":[{"item":{"id":1,"title":"A","artists":[{"name":"X"}],"audioQuality":"HI_RES_LOSSLESS"}},{"id":2,"title":"B","artist":{"name":"Y"},"streamReady":false}]}"#).unwrap();
        let t = read_items(&doc, Some(doc.root()), 10, |d, o| read_track(d, o, None));
        assert_eq!((t[0].id, t[0].artist.as_str(), t[0].hires), (1, "X", true));
        assert_eq!((t[1].artist.as_str(), t[1].streamable), ("Y", false));
    }

    #[test]
    fn session_lines() {
        let mut s = Session {
            api_url: String::new(),
            auth_url: String::new(),
            client_id: String::new(),
            client_secret: String::new(),
            scope_encoded: String::new(),
            cover_px: 320,
            access_token: "a=b".into(),
            refresh_token: "r".into(),
            expires_at: 5,
            country: "DE".into(),
            user_id: "9".into(),
            display_name: "N".into(),
            quality: 2,
        };
        let text = session_text(&s);
        s.access_token.clear();
        s.expires_at = 0;
        for l in text.lines() {
            apply_session_line(&mut s, l);
        }
        assert_eq!((s.access_token.as_str(), s.expires_at, s.country.as_str()), ("a=b", 5, "DE"));
    }
}
