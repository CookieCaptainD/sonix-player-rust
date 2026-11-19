//! `src/system/streaming/qobuz.c`: the Qobuz API, reconstructed from the
//! original binary, over https with certificate checks. Only the session
//! token is stored, never the password. The app keys come from streamkeys.
//! Everything that talks to the network blocks: workers only.

use super::streamkeys;
use crate::core::json::{Doc, TokId};
use crate::core::lang::{tr, trf};
use crate::core::{config, md5};
use crate::net::http;
use std::cell::RefCell;
use std::sync::Mutex;

const BASE_DEFAULT: &str = "https://www.qobuz.com/api.json/0.2";
const TIMEOUT_SECS: u32 = 15;
const BODY_LIMIT: usize = 2 * 1024 * 1024;

pub const FORMAT_MP3: i32 = 5;
pub const FORMAT_CD: i32 = 6;
pub const FORMAT_HIRES96: i32 = 7;
pub const FORMAT_HIRES192: i32 = 27;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Track {
    pub id: i64,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// To reopen the album the track comes from.
    pub album_id: String,
    pub cover: String,
    pub duration: i32,
    pub track_number: i32,
    pub hires: bool,
    /// False: present but not playable on this subscription.
    pub streamable: bool,
    pub bit_depth: i32,
    /// Hz.
    pub sample_rate: i32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Album {
    pub id: i64,
    /// Album ids are alphanumeric: this is the real one.
    pub id_text: String,
    pub title: String,
    pub artist: String,
    pub cover: String,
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

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Playlist {
    pub id: i64,
    pub name: String,
    pub owner: String,
    pub image: String,
    pub track_count: i32,
}

struct Session {
    base_url: String,
    app_id: String,
    app_secret: String,
    auth_token: String,
    display_name: String,
    format_id: i32,
}

static S: Mutex<Session> = Mutex::new(Session {
    base_url: String::new(),
    app_id: String::new(),
    app_secret: String::new(),
    auth_token: String::new(),
    display_name: String::new(),
    format_id: FORMAT_HIRES192,
});

fn sess() -> std::sync::MutexGuard<'static, Session> {
    S.lock().unwrap_or_else(|e| e.into_inner())
}

thread_local! {
    static LAST_ERROR: RefCell<String> = const { RefCell::new(String::new()) };
}

/// Why the last call on this thread failed, fit to display.
pub fn last_error() -> String {
    LAST_ERROR.with(|e| e.borrow().clone())
}

fn set_error(what: &str) {
    LAST_ERROR.with(|e| *e.borrow_mut() = what.to_string());
}

fn valid_format(f: i64) -> bool {
    matches!(f as i32, FORMAT_MP3 | FORMAT_CD | FORMAT_HIRES96 | FORMAT_HIRES192) && f == f as i32 as i64
}

pub fn init() {
    let c = config::main();
    let mut s = sess();
    s.base_url = c.get_or("qobuz", "base_url", BASE_DEFAULT).to_string();
    s.app_id = streamkeys::qobuz_app_id().unwrap_or_default();
    s.app_secret = streamkeys::qobuz_app_secret().unwrap_or_default();
    // The token only, never the password.
    s.auth_token = c.get_or("qobuz", "token", "").to_string();
    s.display_name = c.get_or("qobuz", "user", "").to_string();
    let f = c.get_int("qobuz", "format", FORMAT_HIRES192 as i64);
    s.format_id = if valid_format(f) { f as i32 } else { FORMAT_HIRES192 };
    crate::log_info!(
        "qobuz: {}, {}",
        if !s.app_id.is_empty() && !s.app_secret.is_empty() { "configured" } else { "no application keys" },
        if s.auth_token.is_empty() { "no session" } else { "saved session" }
    );
}

pub fn configured() -> bool {
    let s = sess();
    !s.app_id.is_empty() && !s.app_secret.is_empty()
}

pub fn logged_in() -> bool {
    configured() && !sess().auth_token.is_empty()
}

pub fn display_name() -> String {
    sess().display_name.clone()
}

pub fn format() -> i32 {
    sess().format_id
}

pub fn set_format(wanted: i32) {
    if !valid_format(wanted as i64) {
        return;
    }
    sess().format_id = wanted;
    let mut c = config::main();
    c.set_int("qobuz", "format", wanted as i64);
    c.save();
}

/// MP3 only when MP3 was asked for; FLAC otherwise.
pub fn expected_mime() -> &'static str {
    if format() == FORMAT_MP3 {
        "audio/mpeg"
    } else {
        "audio/flac"
    }
}

pub fn logout() {
    {
        let mut s = sess();
        s.auth_token.clear();
        s.display_name.clear();
    }
    let mut c = config::main();
    c.set("qobuz", "token", "");
    c.set("qobuz", "user", "");
    c.save();
    crate::log_info!("qobuz: session closed");
}

// ---------------------------------------------------------------------------
// requests
// ---------------------------------------------------------------------------

/// A string, or a number's text (Qobuz sends ids both ways).
fn text(doc: &Doc, tok: Option<TokId>) -> String {
    let Some(t) = tok else { return String::new() };
    doc.str(t).or_else(|| doc.int(t).map(|v| v.to_string())).unwrap_or_default()
}

fn obj_text(doc: &Doc, obj: Option<TokId>, key: &str) -> String {
    text(doc, obj.and_then(|o| doc.get(o, key)))
}

/// The common headers: X-App-Id, and the token in a header, not the query.
fn headers(extra: &str) -> String {
    let s = sess();
    let mut h = format!("X-App-Id: {}\r\n", s.app_id);
    if !s.auth_token.is_empty() {
        h.push_str(&format!("X-User-Auth-Token: {}\r\n", s.auth_token));
    }
    h.push_str(extra);
    h
}

/// {"status":"error","message":...}: the message beats anything invented.
fn note_api_error(doc: &Doc, status: i32) {
    let m = obj_text(doc, Some(doc.root()), "message");
    set_error(&if m.is_empty() { trf("qobuz_answered_with", &[&status]) } else { m });
}

/// The reply body when the call succeeded (status 200, no status:error).
fn api_call(url: &str, extra_headers: &str) -> Option<String> {
    set_error("");
    if !configured() {
        set_error(&tr("api_keys_unavailable"));
        return None;
    }
    let (body, status) = http::get_ex(url, Some(&headers(extra_headers)), true, BODY_LIMIT, TIMEOUT_SECS);
    let Some(body) = body else {
        let why = http::last_error().unwrap_or_default();
        set_error(&if why.is_empty() { tr("qobuz_no_reply") } else { why });
        return None;
    };
    let body = String::from_utf8_lossy(&body).into_owned();
    let Some(doc) = Doc::parse(&body) else {
        set_error(&tr("qobuz_unreadable_qobuz_reply"));
        return None;
    };
    // A 200 carrying status:error happens too.
    if status != 200 || obj_text(&doc, Some(doc.root()), "status") == "error" {
        note_api_error(&doc, status);
        return None;
    }
    drop(doc);
    Some(body)
}

/// Calls and hands the parsed reply to `f`.
fn with_reply<T>(url: &str, extra: &str, f: impl FnOnce(&Doc) -> T) -> Option<T> {
    let body = api_call(url, extra)?;
    let doc = Doc::parse(&body)?;
    Some(f(&doc))
}

fn not_signed_in() -> bool {
    if logged_in() {
        return false;
    }
    set_error(&tr("qobuz_you_are_not_signed_in_to_qobuz"));
    true
}

/// Username and password in headers, as the original; device_manufacturer_id
/// carries the app_secret, as the original does.
pub fn login(username: &str, password: &str) -> bool {
    set_error("");
    if !configured() {
        set_error(&tr("api_keys_unavailable"));
        return false;
    }
    if username.is_empty() || password.is_empty() {
        set_error(&tr("credentials_required"));
        return false;
    }
    let (url, extra, saved) = {
        let mut s = sess();
        let url = format!("{}/user/login?app_id={}", s.base_url, s.app_id);
        let extra = format!("username: {username}\r\npassword: {password}\r\ndevice_manufacturer_id: {}\r\n", s.app_secret);
        // No token during login.
        (url, extra, std::mem::take(&mut s.auth_token))
    };
    let got = with_reply(&url, &extra, |doc| {
        let root = Some(doc.root());
        let token = obj_text(doc, root, "user_auth_token");
        let user = doc.get(doc.root(), "user");
        let name = ["display_name", "login", "email"].iter().map(|k| obj_text(doc, user, k)).find(|n| !n.is_empty());
        (token, name.unwrap_or_else(|| username.to_string()))
    });
    let Some((token, name)) = got.filter(|(t, _)| !t.is_empty()).or_else(|| {
        if last_error().is_empty() {
            set_error(&tr("qobuz_gave_no_session_token"));
        }
        None
    }) else {
        sess().auth_token = saved;
        return false;
    };
    {
        let mut s = sess();
        s.auth_token = token.clone();
        s.display_name = name.clone();
    }
    let mut c = config::main();
    c.set("qobuz", "token", &token);
    c.set("qobuz", "user", &name);
    c.save();
    crate::log_info!("qobuz: logged in as {name}");
    true
}

// ---------------------------------------------------------------------------
// from JSON
// ---------------------------------------------------------------------------

/// "large" (600 px) first: the player draws covers 480 px wide.
fn read_cover(doc: &Doc, image: Option<TokId>) -> String {
    ["large", "extralarge", "small", "thumbnail", "mega"]
        .iter()
        .map(|k| obj_text(doc, image, k))
        .find(|s| !s.is_empty())
        .unwrap_or_default()
}

fn year_of(stamp: i64) -> String {
    // Days to civil year (Howard Hinnant's algorithm).
    let z = stamp.div_euclid(86400) + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + (m <= 2) as i64).to_string()
}

fn read_album(doc: &Doc, obj: Option<TokId>) -> Album {
    let Some(o) = obj else { return Album::default() };
    let mut released = obj_text(doc, obj, "release_date_original");
    if !released.is_empty() {
        released = released.chars().take(4).collect();
    } else {
        let stamp = doc.obj_int(o, "released_at", 0);
        if stamp > 0 {
            released = year_of(stamp);
        }
    }
    Album {
        id_text: obj_text(doc, obj, "id"),
        id: doc.obj_int(o, "id", 0),
        title: obj_text(doc, obj, "title"),
        artist: obj_text(doc, doc.get(o, "artist"), "name"),
        cover: read_cover(doc, doc.get(o, "image")),
        released,
        track_count: doc.obj_int(o, "tracks_count", 0) as i32,
        hires: doc.obj_bool(o, "hires", false),
    }
}

fn read_track(doc: &Doc, obj: Option<TokId>, hint: Option<&Album>) -> Track {
    let Some(o) = obj else { return Track::default() };
    let khz = doc.get(o, "maximum_sampling_rate").and_then(|t| doc.float(t)).unwrap_or(0.0);
    let mut t = Track {
        id: doc.obj_int(o, "id", 0),
        title: obj_text(doc, obj, "title"),
        duration: doc.obj_int(o, "duration", 0) as i32,
        track_number: doc.obj_int(o, "track_number", 0) as i32,
        hires: doc.obj_bool(o, "hires", false),
        streamable: doc.obj_bool(o, "streamable", true),
        bit_depth: doc.obj_int(o, "maximum_bit_depth", 0) as i32,
        sample_rate: (khz * 1000.0 + 0.5) as i32,
        ..Default::default()
    };
    // The performer when there is one, else the artist.
    t.artist = obj_text(doc, doc.get(o, "performer"), "name");
    if t.artist.is_empty() {
        t.artist = obj_text(doc, doc.get(o, "artist"), "name");
    }
    if let Some(album) = doc.get(o, "album") {
        t.album = obj_text(doc, Some(album), "title");
        t.album_id = obj_text(doc, Some(album), "id");
        t.cover = read_cover(doc, doc.get(album, "image"));
        if t.artist.is_empty() {
            t.artist = obj_text(doc, doc.get(album, "artist"), "name");
        }
    } else if let Some(a) = hint {
        // Inside album/get tracks do not repeat the album.
        t.album = a.title.clone();
        t.album_id = a.id_text.clone();
        t.cover = a.cover.clone();
        if t.artist.is_empty() {
            t.artist = a.artist.clone();
        }
    }
    t
}

fn read_artist(doc: &Doc, obj: Option<TokId>) -> Artist {
    let Some(o) = obj else { return Artist::default() };
    Artist {
        id: doc.obj_int(o, "id", 0),
        name: obj_text(doc, obj, "name"),
        album_count: doc.obj_int(o, "albums_count", 0) as i32,
        image: read_cover(doc, doc.get(o, "image")),
    }
}

fn read_playlist(doc: &Doc, obj: Option<TokId>) -> Playlist {
    let Some(o) = obj else { return Playlist::default() };
    // Playlists carry arrays of URLs instead of an "image" object.
    let images = doc.get(o, "images300").or_else(|| doc.get(o, "images150"));
    Playlist {
        id: doc.obj_int(o, "id", 0),
        name: obj_text(doc, obj, "name"),
        track_count: doc.obj_int(o, "tracks_count", 0) as i32,
        owner: obj_text(doc, doc.get(o, "owner"), "name"),
        image: text(doc, images.and_then(|i| doc.at(i, 0))),
    }
}

/// `container.items`, each read by `read`, at most `max`.
fn read_items<T>(doc: &Doc, container: Option<TokId>, max: usize, read: impl Fn(&Doc, Option<TokId>) -> T) -> Vec<T> {
    let Some(items) = container.and_then(|c| doc.get(c, "items")) else { return Vec::new() };
    doc.items(items).take(max).map(|i| read(doc, Some(i))).collect()
}

fn base_and_id() -> (String, String) {
    let s = sess();
    (s.base_url.clone(), s.app_id.clone())
}

/// One endpoint per type, the results under its plural.
fn search<T>(kind: &str, bucket: &str, query: &str, offset: usize, max: usize, read: impl Fn(&Doc, Option<TokId>) -> T) -> Option<Vec<T>> {
    if query.is_empty() || max == 0 {
        return Some(Vec::new());
    }
    let (base, app) = base_and_id();
    let url = format!("{base}/{kind}/search?app_id={app}&query={}&limit={max}&offset={offset}", http::url_encode(query));
    with_reply(&url, "", |doc| read_items(doc, doc.get(doc.root(), bucket), max, read))
}

pub fn search_tracks(query: &str, offset: usize, max: usize) -> Option<Vec<Track>> {
    search("track", "tracks", query, offset, max, |d, o| read_track(d, o, None))
}

pub fn search_albums(query: &str, offset: usize, max: usize) -> Option<Vec<Album>> {
    search("album", "albums", query, offset, max, read_album)
}

pub fn search_artists(query: &str, offset: usize, max: usize) -> Option<Vec<Artist>> {
    search("artist", "artists", query, offset, max, read_artist)
}

/// album/get sends everything at once: the page is cut out here.
pub fn album_tracks(album_id: &str, offset: usize, max: usize) -> Option<Vec<Track>> {
    if album_id.is_empty() || max == 0 {
        return Some(Vec::new());
    }
    let (base, app) = base_and_id();
    let url = format!("{base}/album/get?app_id={app}&album_id={}", http::url_encode(album_id));
    with_reply(&url, "", |doc| {
        let root = doc.root();
        let album = read_album(doc, Some(root));
        let Some(items) = doc.path(root, "tracks.items") else { return Vec::new() };
        doc.items(items).skip(offset).take(max).map(|i| read_track(doc, Some(i), Some(&album))).collect()
    })
}

pub fn artist_albums(artist_id: i64, offset: usize, max: usize) -> Option<Vec<Album>> {
    if max == 0 {
        return Some(Vec::new());
    }
    let (base, app) = base_and_id();
    // limit/offset apply to the "albums" extra.
    let url = format!("{base}/artist/get?app_id={app}&artist_id={artist_id}&extra=albums&limit={max}&offset={offset}");
    with_reply(&url, "", |doc| read_items(doc, doc.get(doc.root(), "albums"), max, read_album))
}

pub fn playlist_tracks(playlist_id: i64, offset: usize, max: usize) -> Option<Vec<Track>> {
    if max == 0 {
        return Some(Vec::new());
    }
    let (base, app) = base_and_id();
    let url =
        format!("{base}/playlist/get?app_id={app}&playlist_id={playlist_id}&extra=tracks&limit={max}&offset={offset}");
    with_reply(&url, "", |doc| read_items(doc, doc.get(doc.root(), "tracks"), max, |d, o| read_track(d, o, None)))
}

fn favorites<T>(kind: &str, offset: usize, max: usize, read: impl Fn(&Doc, Option<TokId>) -> T) -> Option<Vec<T>> {
    if max == 0 {
        return Some(Vec::new());
    }
    if not_signed_in() {
        return None;
    }
    let (base, app) = base_and_id();
    let url = format!("{base}/favorite/getUserFavorites?app_id={app}&type={kind}&limit={max}&offset={offset}");
    with_reply(&url, "", |doc| read_items(doc, doc.get(doc.root(), kind), max, read))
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
    let (base, app) = base_and_id();
    let url = format!("{base}/playlist/getUserPlaylists?app_id={app}&limit={max}&offset={offset}");
    with_reply(&url, "", |doc| read_items(doc, doc.get(doc.root(), "playlists"), max, read_playlist))
}

/// "new-releases", "editor-picks", "best-sellers", "press-awards", "most-streamed".
pub fn featured_albums(kind: &str, offset: usize, max: usize) -> Option<Vec<Album>> {
    if max == 0 {
        return Some(Vec::new());
    }
    let (base, app) = base_and_id();
    let kind = if kind.is_empty() { "new-releases" } else { kind };
    let url = format!("{base}/album/getFeatured?app_id={app}&type={kind}&limit={max}&offset={offset}");
    with_reply(&url, "", |doc| read_items(doc, doc.get(doc.root(), "albums"), max, read_album))
}

// ---------------------------------------------------------------------------
// the signature: MD5(object method key+value... ts secret), sorted keys
// ---------------------------------------------------------------------------

fn sign_request(object: &str, method: &str, params: &mut [(&str, String)], ts: i64, secret: &str) -> String {
    params.sort_by(|a, b| a.0.cmp(b.0));
    let mut to_sign = format!("{object}{method}");
    for (k, v) in params.iter() {
        to_sign.push_str(k);
        to_sign.push_str(v);
    }
    to_sign.push_str(&format!("{ts}{secret}"));
    md5::md5_hex(to_sign.as_bytes())
}

fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FileUrl {
    pub url: String,
    pub mime: String,
    pub format_id: i32,
}

/// The signed address of a track's file: valid minutes, never stored.
/// Signature and query come from one list of parameters.
pub fn track_url(track_id: i64) -> Option<FileUrl> {
    set_error("");
    if not_signed_in() {
        return None;
    }
    let now = now_secs();
    let (base, app, token, secret, format_id) = {
        let s = sess();
        (s.base_url.clone(), s.app_id.clone(), s.auth_token.clone(), s.app_secret.clone(), s.format_id)
    };
    let mut params = [("format_id", format_id.to_string()), ("intent", "stream".to_string()), ("track_id", track_id.to_string())];
    let signature = sign_request("track", "getFileUrl", &mut params, now, &secret);
    let mut url = format!("{base}/track/getFileUrl?app_id={app}&user_auth_token={token}&request_sig={signature}&request_ts={now}");
    for (k, v) in &params {
        url.push_str(&format!("&{k}={v}"));
    }
    let got = with_reply(&url, "", |doc| {
        let root = doc.root();
        let f = FileUrl {
            url: obj_text(doc, Some(root), "url"),
            mime: obj_text(doc, Some(root), "mime_type"),
            format_id: doc.obj_int(root, "format_id", format_id as i64) as i32,
        };
        (f, doc.obj_bool(root, "streamable", true))
    })?;
    if got.0.url.is_empty() {
        // A 200 with no url: not covered by this subscription.
        set_error(&tr(if got.1 { "qobuz_no_track_address" } else { "stream_not_in_subscription" }));
        return None;
    }
    Some(got.0)
}

// ---------------------------------------------------------------------------
// writing to the account (the original's addresses, unsigned)
// ---------------------------------------------------------------------------

fn favorite_write(action: &str, kind: &str, ids: &str) -> bool {
    if not_signed_in() || ids.is_empty() {
        return false;
    }
    let (base, app, token) = {
        let s = sess();
        (s.base_url.clone(), s.app_id.clone(), s.auth_token.clone())
    };
    let url = format!("{base}/favorite/{action}?app_id={app}&{kind}={}&user_auth_token={token}", http::url_encode(ids));
    api_call(&url, "").is_some()
}

pub fn favorite_add_track(track_id: i64) -> bool {
    favorite_write("create", "track_ids", &track_id.to_string())
}

pub fn favorite_remove_track(track_id: i64) -> bool {
    favorite_write("delete", "track_ids", &track_id.to_string())
}

/// Album ids are text: leading zeros matter.
pub fn favorite_add_album(album_id: &str) -> bool {
    favorite_write("create", "album_ids", album_id)
}

pub fn favorite_remove_album(album_id: &str) -> bool {
    favorite_write("delete", "album_ids", album_id)
}

fn token_url(path_and_query: &str) -> String {
    let s = sess();
    format!("{}/{path_and_query}&user_auth_token={}", s.base_url, s.auth_token).replacen("{app}", &s.app_id, 1)
}

pub fn playlist_delete(playlist_id: i64) -> bool {
    if not_signed_in() {
        return false;
    }
    api_call(&token_url(&format!("playlist/delete?app_id={{app}}&playlist_id={playlist_id}")), "").is_some()
}

/// The favourite track ids, one request for the star's sake.
pub fn favorite_track_ids(max: usize) -> Option<Vec<i64>> {
    if max == 0 || not_signed_in() {
        return None;
    }
    let url = token_url(&format!("favorite/getUserFavorites?app_id={{app}}&type=tracks&limit={max}&offset=0"));
    with_reply(&url, "", |doc| {
        let items = doc.get(doc.root(), "tracks").and_then(|t| doc.get(t, "items"));
        items
            .map(|i| doc.items(i).map(|t| doc.obj_int(t, "id", 0)).filter(|id| *id > 0).take(max).collect())
            .unwrap_or_default()
    })
}

pub fn playlist_create(name: &str) -> Option<i64> {
    if not_signed_in() {
        return None;
    }
    if name.is_empty() {
        set_error(&tr("the_playlist_needs_a_name"));
        return None;
    }
    let (base, app, token) = {
        let s = sess();
        (s.base_url.clone(), s.app_id.clone(), s.auth_token.clone())
    };
    let url = format!(
        "{base}/playlist/create?app_id={app}&user_auth_token={token}&name={}&is_public=false&is_collaborative=false",
        http::url_encode(name)
    );
    let id = with_reply(&url, "", |doc| doc.obj_int(doc.root(), "id", 0))?;
    if id <= 0 {
        set_error(&tr("qobuz_did_not_name_the_new_playlist"));
        return None;
    }
    Some(id)
}

pub fn playlist_add_track(playlist_id: i64, track_id: i64) -> bool {
    if not_signed_in() {
        return false;
    }
    let url = token_url(&format!("playlist/addTracks?app_id={{app}}&playlist_id={playlist_id}&track_ids={track_id}"));
    api_call(&url, "").is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_is_sorted_and_unseparated() {
        let mut p = [("track_id", "5".to_string()), ("format_id", "27".to_string()), ("intent", "stream".to_string())];
        let sig = sign_request("track", "getFileUrl", &mut p, 1700000000, "sec");
        assert_eq!(sig, md5::md5_hex(b"trackgetFileUrlformat_id27intentstreamtrack_id51700000000sec"));
        assert_eq!(p[0].0, "format_id");
    }

    #[test]
    fn reads_an_album_reply() {
        let body = r#"{"id":"0060254798879","title":"A","artist":{"name":"Art"},"released_at":1558656000,
            "image":{"small":"s.jpg","large":"l.jpg"},"tracks_count":2,"hires":true,
            "tracks":{"items":[{"id":11,"title":"One","duration":61,"maximum_sampling_rate":44.1,"maximum_bit_depth":16},
                               {"id":12,"title":"Two","performer":{"name":"Guest"},"streamable":false}]}}"#;
        let doc = Doc::parse(body).unwrap();
        let a = read_album(&doc, Some(doc.root()));
        assert_eq!((a.id_text.as_str(), a.released.as_str(), a.cover.as_str()), ("0060254798879", "2019", "l.jpg"));
        let items = doc.path(doc.root(), "tracks.items").unwrap();
        let t: Vec<Track> = doc.items(items).map(|i| read_track(&doc, Some(i), Some(&a))).collect();
        assert_eq!((t[0].sample_rate, t[0].artist.as_str(), t[0].album_id.as_str()), (44100, "Art", "0060254798879"));
        assert_eq!((t[1].artist.as_str(), t[1].streamable), ("Guest", false));
    }

    #[test]
    fn years() {
        assert_eq!(year_of(0), "1970");
        assert_eq!(year_of(1558656000), "2019");
        assert_eq!(year_of(951782400), "2000"); // 2000-02-29
    }
}
