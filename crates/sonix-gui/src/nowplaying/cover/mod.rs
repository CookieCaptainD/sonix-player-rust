//! Cover pictures (cover.c): found, decoded once, scaled to the size they
//! are drawn at, and kept on the card. `image` does the pixels; this half
//! walks the sources and keeps the thumbnail database
//! (`<card>/.local/thumbnails`): browser thumbnails, book covers, the
//! player's cover as JPEG rows under the picture's id, and each picture's
//! colour. Any thread; the database behind one lock.

mod image;

pub use image::{
    blur_copy, blur_fill, dominant_tone, mean_luma, page_tone, scaled_copy, set_backdrop_light, set_backdrop_upright,
    tone_stretched, CoverImage, Fit, PAGE_LIGHT_FROM,
};

use image::{build_images, decode_raw, make_backdrop, make_scaled, Raw, Request};
use sonix_system::core::crumb;
use sonix_system::core::utils::{has_extension, FileIdentity};
use sonix_system::db::{Db, Step};
use sonix_system::image::art_shrink;
use sonix_system::library::albumart::{self, Art};
use sonix_system::streaming::podcastcache;
use sonix_system::{log_err, log_info};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};

// ---------------------------------------------------------------------------
// Walking the sources: every candidate is tried until one decodes (a bad
// APIC must not hide a good cover.jpg), and "no picture" is told apart from
// "a picture that would not decode" -- only the first is worth remembering.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Build {
    Ok,
    None,
    Failed,
}

/// A caller's say over each candidate's bytes: the picture cache answers for
/// a picture already made, and keeps the one just built.
trait Hook {
    fn lookup(&mut self, art: &Art) -> Option<CoverImage>;
    fn store(&mut self, img: &CoverImage);
}

fn load_candidate(path: &str, is_dir: bool, i: usize) -> Option<Art> {
    if is_dir {
        albumart::load_dir_candidate(path, i)
    } else {
        albumart::load_candidate(path, i)
    }
}

/// The images, and the candidate they came from.
fn build_from_sources(
    path: &str,
    is_dir: bool,
    reqs: &[Request],
    mut hook: Option<&mut dyn Hook>,
) -> (Build, Vec<Option<CoverImage>>, Option<usize>) {
    let mut had_bytes = false;
    // For the crash handler: a log still naming a file says the fault landed
    // inside the decode.
    crumb::ARTWORK.set(Some(path));
    for i in 0..albumart::CANDIDATES {
        let Some(art) = load_candidate(path, is_dir, i) else { continue };
        had_bytes = true;
        if let Some(h) = hook.as_deref_mut() {
            if let Some(img) = h.lookup(&art) {
                crumb::ARTWORK.set(None);
                return (Build::Ok, vec![Some(img)], Some(i));
            }
        }
        // A card pulled out under the decode: an image of zeros, not kept.
        let built = build_images(art.data(), reqs).filter(|_| !art.faulted());
        if let Some(outs) = built {
            if let (Some(h), Some(Some(first))) = (hook.as_deref_mut(), outs.first()) {
                h.store(first);
            }
            crumb::ARTWORK.set(None);
            return (Build::Ok, outs, Some(i));
        }
    }
    crumb::ARTWORK.set(None);
    (if had_bytes { Build::Failed } else { Build::None }, Vec::new(), None)
}

fn one(fit: Fit, w: i32, h: i32) -> Request {
    Request { w, h, fit, backdrop: false, from_bottom: false }
}

fn first(outs: Vec<Option<CoverImage>>) -> Option<CoverImage> {
    outs.into_iter().next().flatten()
}

/// A track's art (embedded first, then a cover file in its folder).
pub fn load_for_file(path: &str, w: i32, h: i32, fit: Fit) -> Option<CoverImage> {
    first(build_from_sources(path, false, &[one(fit, w, h)], None).1)
}

/// A folder's: only cover.jpg / folder.png and the like inside it.
pub fn load_for_dir(path: &str, w: i32, h: i32, fit: Fit) -> Option<CoverImage> {
    first(build_from_sources(path, true, &[one(fit, w, h)], None).1)
}

fn read_image_file(path: &str) -> Option<Vec<u8>> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() == 0 || meta.len() as usize > albumart::MAX_BYTES {
        return None;
    }
    std::fs::read(path).ok()
}

/// A picture given by path (AirPlay's /tmp/cover-<md5>.jpg).
pub fn load_image_file(path: &str, w: i32, h: i32, fit: Fit) -> Option<CoverImage> {
    first(build_images(&read_image_file(path)?, &[one(fit, w, h)])?)
}

/// From bytes in memory: an EPUB's cover, inside the book's ZIP.
pub fn load_image_memory(data: &[u8], w: i32, h: i32, fit: Fit) -> Option<CoverImage> {
    if data.is_empty() || data.len() > albumart::MAX_BYTES {
        return None;
    }
    first(build_images(data, &[one(fit, w, h)])?)
}

/// The screensaver's photograph filling the screen, and the blurred bottom
/// band the clock sits on (the right way up: it continues the picture).
pub fn load_screensaver_images(path: &str, w: i32, h: i32, sw: i32, sh: i32) -> Option<(CoverImage, CoverImage)> {
    let data = read_image_file(path)?;
    let reqs = [
        one(Fit::Cover, w, h),
        Request { w: sw, h: sh, fit: Fit::Cover, backdrop: true, from_bottom: true },
    ];
    let mut outs = build_images(&data, &reqs)?.into_iter();
    Some((outs.next()??, outs.next()??))
}

const FNV_OFFSET: u64 = 1469598103934665603;
const FNV_PRIME: u64 = 1099511628211;

fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(FNV_OFFSET, |h, b| (h ^ b as u64).wrapping_mul(FNV_PRIME))
}

/// The size with four kilobytes from each end: two different covers that
/// agree on all three do not happen outside a deliberate attempt. Never 0,
/// which is "no artwork".
fn bytes_id(data: &[u8]) -> u64 {
    let mut h = (FNV_OFFSET ^ data.len() as u64).wrapping_mul(FNV_PRIME);
    let edge = data.len().min(4096);
    for &b in data[..edge].iter().chain(&data[data.len() - edge..]) {
        h = (h ^ b as u64).wrapping_mul(FNV_PRIME);
    }
    if h != 0 {
        h
    } else {
        1
    }
}

/// The first source that has bytes (where the decode will start), and its
/// candidate index.
fn source_id_uncached(path: &str) -> (u64, Option<usize>) {
    if path.is_empty() {
        return (0, None);
    }
    for i in 0..albumart::CANDIDATES {
        let Some(art) = albumart::load_candidate(path, i) else { continue };
        let mut id = if art.data().is_empty() { 0 } else { bytes_id(art.data()) };
        if art.faulted() {
            id = 0;
        }
        if id != 0 {
            return (id, Some(i));
        }
    }
    (0, None)
}

/// The backdrop made from a cover already scaled and packed.
fn backdrop_from_cover(cover: &CoverImage, w: i32, h: i32) -> Option<CoverImage> {
    make_backdrop(&raw_of(cover)?, w, h, false)
}

fn raw_of(c: &CoverImage) -> Option<Raw> {
    let (w, h) = (c.w(), c.h());
    if w < 2 || h < 2 {
        return None;
    }
    let mut px = Vec::with_capacity((w * h * 3) as usize);
    for &p in c.pixels() {
        let (r5, g6, b5) = ((p >> 11) as u8 & 0x1F, (p >> 5) as u8 & 0x3F, p as u8 & 0x1F);
        px.extend_from_slice(&[(r5 << 3) | (r5 >> 2), (g6 << 2) | (g6 >> 4), (b5 << 3) | (b5 >> 2)]);
    }
    Some(Raw { px, w, h })
}

/// The player's two images: the cover and the blurred copy behind the
/// controls. A picture already kept at this size comes out of the database
/// and the backdrop is made from it; otherwise one decode feeds both and the
/// cover is kept. Either may be skipped (0 size). None without artwork.
pub fn load_player_images(path: &str, cw: i32, ch: i32, bw: i32, bh: i32) -> Option<(Option<CoverImage>, Option<CoverImage>)> {
    let want_cover = cw > 0 && ch > 0;
    let want_backdrop = bw > 0 && bh > 0;
    let (id, source) = if want_cover { player_source_id(path) } else { (0, None) };
    if id != 0 {
        if let Some(mut c) = player_cover_load(id, cw, ch) {
            tone_attach(id, &mut c);
            let b = if want_backdrop { backdrop_from_cover(&c, bw, bh) } else { None };
            return Some((Some(c), b));
        }
    }
    let mut reqs = Vec::new();
    if want_cover {
        reqs.push(one(Fit::Cover, cw, ch));
    }
    if want_backdrop {
        reqs.push(Request { w: bw, h: bh, fit: Fit::Cover, backdrop: true, from_bottom: false });
    }
    let (mut built, mut outs, mut used) = build_from_sources(path, false, &reqs, None);
    if built == Build::None {
        // A podcast episode whose cover was never downloaded: fetched now, on
        // the loader thread, which can wait on the network.
        if !podcastcache::ensure_cover(path) {
            return None;
        }
        (built, outs, used) = build_from_sources(path, false, &reqs, None);
    }
    if built != Build::Ok {
        return None;
    }
    let mut it = outs.into_iter();
    let mut cover = if want_cover { it.next().flatten() } else { None };
    let backdrop = if want_backdrop { it.next().flatten() } else { None };
    if let Some(c) = cover.as_mut() {
        // Kept only when it came from the source the id was taken from.
        let keyed = id != 0 && used == source;
        if keyed {
            player_cover_store(id, cw, ch, c);
        }
        tone_attach(if keyed { id } else { 0 }, c);
    }
    Some((cover, backdrop))
}

/// Makes and keeps the player's cover of `path`, for the track likely next.
/// Loader thread only.
pub fn prefetch_player(path: &str, cw: i32, ch: i32) {
    if path.is_empty() || cw <= 0 || ch <= 0 {
        return;
    }
    let (id, _) = player_source_id(path);
    if id == 0 || player_cover_kept(id, cw, ch) {
        return;
    }
    let _ = load_player_images(path, cw, ch, 0, 0);
}

/// A square of `size` made from the player's own cover of the file (its
/// table asked first, filled otherwise): an album page's head.
pub fn load_shared(path: &str, pw: i32, ph: i32, size: i32) -> Option<CoverImage> {
    if path.is_empty() || pw <= 0 || ph <= 0 || size <= 0 {
        return None;
    }
    let (id, source) = player_source_id(path);
    let (mut big, keyed) = match (id != 0).then(|| player_cover_load(id, pw, ph)).flatten() {
        Some(b) => (b, true),
        None => {
            let (built, outs, used) = build_from_sources(path, false, &[one(Fit::Cover, pw, ph)], None);
            if built != Build::Ok {
                return None;
            }
            let b = first(outs)?;
            let keyed = id != 0 && used == source;
            if keyed {
                player_cover_store(id, pw, ph, &b);
            }
            (b, keyed)
        }
    };
    tone_attach(if keyed { id } else { 0 }, &mut big);
    if pw == size && ph == size {
        return Some(big);
    }
    scaled_copy(&big, size)
}

// ---------------------------------------------------------------------------
// The thumbnail database: one SQLite file, keys hashed from path, size and
// mtime so a replaced cover invalidates itself; "no artwork here" stored too.
// synchronous=OFF: it is a cache, and every fsync saved is smoother scrolling.
// ---------------------------------------------------------------------------

/// The largest thumbnail kept (the album carousel decodes at 210).
const THUMB_DISK_MAX_SIZE: i32 = 216;
/// In the key of every folder and .wav: once answered "no artwork" wrongly.
const THUMB_WAV_EPOCH: &str = "|w2";
/// A "no artwork" row has no width; its height is this epoch.
const THUMB_NONE_EPOCH: i32 = 3;
const DB_SUBPATH: &str = ".local/thumbnails";
const BOOK_DISK_MAX: (i32, i32) = (512, 768);
const BOOK_NONE_EPOCH: i32 = 1;
const PLAYER_COVER_MAX_ROWS: i32 = 1000;
/// Above 90 the encoder keeps colour at full resolution: lettering stays clean.
const PLAYER_COVER_QUALITY: i32 = 92;
const PLAYER_ID_MAX_ROWS: i32 = 20000;
const PRUNE_EVERY: u32 = 256;
const PLAYER_COVER_EPOCH: i32 = 1;
const TONE_EPOCH: i32 = 1;
const TONE_MAX_ROWS: i32 = 20000;

struct Cache {
    db: Db,
    base: String,
    path: String,
    identity: FileIdentity,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);
static ID_STORES: AtomicU32 = AtomicU32::new(0);
static TONE_STORES: AtomicU32 = AtomicU32::new(0);

fn cache() -> MutexGuard<'static, Option<Cache>> {
    CACHE.lock().unwrap_or_else(|e| e.into_inner())
}

const SCHEMA: &str = "PRAGMA synchronous=OFF;\
    PRAGMA cache_size=-256;\
    CREATE TABLE IF NOT EXISTS thumbs(key TEXT PRIMARY KEY, w INTEGER NOT NULL, h INTEGER NOT NULL, pixels BLOB);\
    CREATE TABLE IF NOT EXISTS books(key TEXT PRIMARY KEY, title TEXT, w INTEGER NOT NULL, h INTEGER NOT NULL, pixels BLOB);\
    CREATE TABLE IF NOT EXISTS player_covers(key TEXT PRIMARY KEY, w INTEGER NOT NULL, h INTEGER NOT NULL, used INTEGER NOT NULL, pixels BLOB NOT NULL);\
    CREATE INDEX IF NOT EXISTS player_covers_used ON player_covers(used);\
    CREATE TABLE IF NOT EXISTS player_cover_ids(key TEXT PRIMARY KEY, id TEXT NOT NULL);\
    CREATE TABLE IF NOT EXISTS cover_colours(key TEXT PRIMARY KEY, tone INTEGER NOT NULL, luma INTEGER NOT NULL, light INTEGER NOT NULL)";

fn open_db(path: &str) -> Option<Db> {
    let d = Db::open(path).map_err(|e| log_err!("cover: cannot open {path}: {e}")).ok()?;
    match d.exec(SCHEMA) {
        Ok(()) => Some(d),
        Err(e) => {
            log_err!("cover: thumbnails db refused: {e}");
            None
        }
    }
}

/// An earlier release kept a directory of 16-hex-digit files at the path the
/// database now wants: emptied and removed.
fn wipe_old_dir(dir: &str) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let _ = std::fs::remove_file(e.path());
        }
        let _ = std::fs::remove_dir(dir);
        log_info!("cover: old folder cache removed ({dir})");
    }
}

fn try_cache_db(base: &str) -> Option<Cache> {
    let _ = std::fs::create_dir(format!("{base}/.local"));
    let path = format!("{base}/{DB_SUBPATH}");
    if std::path::Path::new(&path).is_dir() {
        wipe_old_dir(&path);
        if std::path::Path::new(&path).is_dir() {
            return None; // it would not go away
        }
    }
    // A corrupt database (a card pulled mid-write) does not heal: delete and
    // start clean, it is only a cache.
    let db = open_db(&path).or_else(|| {
        let _ = std::fs::remove_file(&path);
        open_db(&path)
    })?;
    log_info!("cover: thumbnail cache in {path}");
    Some(Cache { db, base: base.into(), identity: FileIdentity::read(&path), path })
}

/// Normally a hidden folder on the card; a card missing or read-only falls
/// back to /tmp, which still saves the rescan within one run.
pub fn set_cache_dir(sd_root: Option<&str>) {
    let mut c = cache();
    *c = None;
    *c = sd_root.filter(|s| !s.is_empty()).and_then(try_cache_db).or_else(|| try_cache_db("/tmp"));
    if c.is_none() {
        log_info!("cover: thumbnail cache disabled");
    }
    drop(c);
    log_err!("cover: decode budget {} KB", image::decode_budget() / 1024);
}

/// Opens the cache again when its file was deleted or replaced under it.
pub fn cache_reopen_if_replaced() {
    let mut c = cache();
    let Some(cur) = c.as_ref() else { return };
    if !cur.identity.changed(&cur.path) {
        return;
    }
    log_info!("cover: {} was deleted or replaced; opening it again", cur.path);
    let base = cur.base.clone();
    *c = None;
    *c = try_cache_db(&base).or_else(|| try_cache_db("/tmp"));
    if c.is_none() {
        log_info!("cover: thumbnail cache disabled");
    }
}

fn mtime_size(path: &str) -> Option<(i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| (m.mtime(), m.size() as i64))
}

fn thumb_key(path: &str, bx: i32, is_dir: bool) -> Option<String> {
    if bx > THUMB_DISK_MAX_SIZE {
        return None;
    }
    let epoch = if is_dir || has_extension(path, ".wav") { THUMB_WAV_EPOCH } else { "" };
    let kind = if is_dir { 'd' } else { 'f' };
    let material = match mtime_size(path) {
        Some((m, s)) => format!("{path}|{bx}|{kind}|{m}|{s}{epoch}"),
        None => format!("{path}|{bx}|{kind}|?{epoch}"),
    };
    Some(format!("{:016x}", fnv1a(&material)))
}

/// The blob in column `col` as a w x h image; a size mismatch (an interrupted
/// write) is a miss.
fn image_from_blob(blob: &[u8], w: i32, h: i32) -> Option<CoverImage> {
    if w <= 0 || h <= 0 || w > 0xFFFF || h > 0xFFFF || blob.len() != (w * h * 2) as usize {
        return None;
    }
    let px: Box<[u16]> = blob.chunks_exact(2).map(|b| u16::from_ne_bytes([b[0], b[1]])).collect();
    Some(CoverImage::from_rgb565(px, w, h))
}

/// Some(None) for a cached "no artwork", None on a miss.
fn thumb_db_load(key: &str) -> Option<Option<CoverImage>> {
    let c = cache();
    let mut s = c.as_ref()?.db.prepare("SELECT w, h, pixels FROM thumbs WHERE key = ?1")?;
    s.bind_text(1, key);
    if s.step() != Step::Row {
        return None;
    }
    let (w, h) = (s.int(0), s.int(1));
    if w == 0 {
        return (h == THUMB_NONE_EPOCH).then_some(None);
    }
    image_from_blob(s.blob(2), w, h).map(Some)
}

fn thumb_db_store(key: &str, img: Option<&CoverImage>) {
    let c = cache();
    let Some(mut s) = c.as_ref().and_then(|c| c.db.prepare("INSERT OR REPLACE INTO thumbs(key, w, h, pixels) VALUES(?1, ?2, ?3, ?4)")) else {
        return;
    };
    s.bind_text(1, key);
    match img {
        Some(i) => s.bind_int(2, i.w()).bind_int(3, i.h()).bind_blob(4, i.bytes()),
        None => s.bind_int(2, 0).bind_int(3, THUMB_NONE_EPOCH).bind_null(4),
    };
    s.step(); // a failure only costs a future re-decode
}

/// A picture's key rather than a file's: the bytes' id and the box. Starts
/// with a letter that is no hex digit, so the two never meet.
fn picture_key(id: u64, bx: i32) -> String {
    format!("p{id:016x}|{bx}")
}

/// The same picture made at a larger size (for Cover Flow) shrunk: a few
/// milliseconds against a decode.
fn thumb_shrink_cached(id: u64, size: i32) -> Option<CoverImage> {
    let big = {
        let c = cache();
        let mut s = c.as_ref()?.db.prepare(
            "SELECT w, h, pixels FROM thumbs WHERE key >= ?1 AND key < ?2 AND w > 0 AND (w >= ?3 OR h >= ?3) ORDER BY w * h LIMIT 1",
        )?;
        s.bind_text(1, &format!("p{id:016x}|")).bind_text(2, &format!("p{id:016x}}}")).bind_int(3, size);
        if s.step() != Step::Row {
            return None;
        }
        image_from_blob(s.blob(2), s.int(0), s.int(1))?
    };
    make_scaled(&raw_of(&big)?, size, size, Fit::Contain)
}

/// The thumbnails' picture cache as a source hook.
struct PictureHook {
    bx: i32,
    key: Option<String>,
}

impl Hook for PictureHook {
    fn lookup(&mut self, art: &Art) -> Option<CoverImage> {
        self.key = None;
        if art.data().is_empty() {
            return None;
        }
        let id = bytes_id(art.data());
        // After the hash: a card pulled during it leaves an id of zeroes.
        if art.faulted() {
            return None;
        }
        let key = picture_key(id, self.bx);
        self.key = Some(key.clone());
        if let Some(Some(img)) = thumb_db_load(&key) {
            return Some(img);
        }
        let img = thumb_shrink_cached(id, self.bx)?;
        thumb_db_store(&key, Some(&img));
        Some(img)
    }
    fn store(&mut self, img: &CoverImage) {
        if let Some(k) = &self.key {
            thumb_db_store(k, Some(img));
        }
    }
}

/// A track's thumbnail, decoded at most once per picture: the dozen tracks of
/// an album carrying the same embedded cover share one decode.
fn thumb_uncached(path: &str, is_dir: bool, size: i32) -> (Build, Option<CoverImage>) {
    let req = [one(Fit::Contain, size, size)];
    let (b, outs, _) = if !is_dir && size <= THUMB_DISK_MAX_SIZE {
        let mut hook = PictureHook { bx: size, key: None };
        build_from_sources(path, false, &req, Some(&mut hook))
    } else {
        build_from_sources(path, is_dir, &req, None)
    };
    (b, first(outs))
}

/// Only the on-disk cache, never a decode: for a page that wants covers
/// instantly or not at all.
pub fn thumb_cached(path: &str, size: i32) -> Option<CoverImage> {
    thumb_db_load(&thumb_key(path, size, false)?).flatten()
}

/// A square thumbnail; None without artwork. A track answers for itself
/// (asking the folder first breaks a folder of mixed albums).
pub fn thumb_load(path: &str, is_dir: bool, size: i32) -> Option<CoverImage> {
    let key = thumb_key(path, size, is_dir);
    if let Some(k) = &key {
        if let Some(hit) = thumb_db_load(k) {
            return hit;
        }
    }
    let (built, img) = thumb_uncached(path, is_dir, size);
    // "No artwork" is worth storing; a refused decode is not: the budget
    // changes from minute to minute, and nothing would invalidate the row.
    if let Some(k) = &key {
        if built != Build::Failed {
            thumb_db_store(k, img.as_ref());
        }
    }
    img
}

fn book_key(path: &str, w: i32, h: i32) -> Option<String> {
    if w <= 0 || h <= 0 || w > BOOK_DISK_MAX.0 || h > BOOK_DISK_MAX.1 {
        return None;
    }
    let (m, s) = mtime_size(path)?;
    Some(format!("{:016x}", fnv1a(&format!("book|{path}|{w}|{h}|{m}|{s}"))))
}

/// A book's cached cover: Some((cover or None for a book without one,
/// title)) on a hit.
pub fn book_cached(path: &str, w: i32, h: i32) -> Option<(Option<CoverImage>, String)> {
    let key = book_key(path, w, h)?;
    let c = cache();
    let mut s = c.as_ref()?.db.prepare("SELECT title, w, h, pixels FROM books WHERE key = ?1")?;
    s.bind_text(1, &key);
    if s.step() != Step::Row {
        return None;
    }
    let (bw, bh) = (s.int(1), s.int(2));
    let cover = if bw == 0 {
        if bh != BOOK_NONE_EPOCH {
            return None;
        }
        None
    } else {
        Some(image_from_blob(s.blob(3), bw, bh)?)
    };
    Some((cover, s.text_or_empty(0)))
}

/// Keeps what was read from the book: its cover (None without one) and title.
pub fn book_store(path: &str, w: i32, h: i32, cover: Option<&CoverImage>, title: &str) {
    let Some(key) = book_key(path, w, h) else { return };
    let c = cache();
    let Some(mut s) = c
        .as_ref()
        .and_then(|c| c.db.prepare("INSERT OR REPLACE INTO books(key, title, w, h, pixels) VALUES(?1, ?2, ?3, ?4, ?5)"))
    else {
        return;
    };
    s.bind_text(1, &key).bind_text(2, title);
    match cover {
        Some(i) => s.bind_int(3, i.w()).bind_int(4, i.h()).bind_blob(5, i.bytes()),
        None => s.bind_int(3, 0).bind_int(4, BOOK_NONE_EPOCH).bind_null(5),
    };
    s.step();
}

// ---------------------------------------------------------------------------
// The player's cover: one JPEG row per picture and size (some 80 KB against
// 450 KB of pixels), most recently shown kept; player_cover_ids keeps the id
// of each track whose picture is embedded, so a track already seen is matched
// without reading it.
// ---------------------------------------------------------------------------

fn player_id_key(path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let (m, s) = mtime_size(path)?;
    Some(format!("{:016x}", fnv1a(&format!("pid|{path}|{m}|{s}"))))
}

fn player_id_lookup(key: &str) -> Option<u64> {
    let c = cache();
    let mut s = c.as_ref()?.db.prepare("SELECT id FROM player_cover_ids WHERE key = ?1")?;
    s.bind_text(1, key);
    if s.step() != Step::Row {
        return None;
    }
    u64::from_str_radix(&s.text_or_empty(0), 16).ok().filter(|v| *v != 0)
}

fn player_id_store(key: &str, id: u64) {
    let c = cache();
    let Some(cc) = c.as_ref() else { return };
    if let Some(mut s) = cc.db.prepare("INSERT OR REPLACE INTO player_cover_ids(key, id) VALUES(?1, ?2)") {
        s.bind_text(1, key).bind_text(2, &format!("{id:016x}"));
        s.step();
    }
    if (ID_STORES.fetch_add(1, Ordering::Relaxed) + 1) % PRUNE_EVERY == 0 {
        if let Some(mut s) = cc.db.prepare(
            "DELETE FROM player_cover_ids WHERE rowid IN (SELECT rowid FROM player_cover_ids ORDER BY rowid DESC LIMIT -1 OFFSET ?1)",
        ) {
            s.bind_int(1, PLAYER_ID_MAX_ROWS);
            s.step();
        }
    };
}

/// The id, and the candidate it came from (0 when from the table, which only
/// holds embedded pictures).
fn player_source_id(path: &str) -> (u64, Option<usize>) {
    let key = player_id_key(path);
    if let Some(id) = key.as_deref().and_then(player_id_lookup) {
        return (id, Some(0));
    }
    let (id, index) = source_id_uncached(path);
    if let (Some(k), true) = (&key, id != 0 && index == Some(0)) {
        player_id_store(k, id);
    }
    (id, index)
}

/// What the artwork of this file IS, as one number, without decoding it: two
/// tracks of a record carrying the same picture agree. 0 for none.
pub fn source_id(path: &str) -> u64 {
    player_source_id(path).0
}

/// The id kept for `path`, from the table only.
pub fn known_id(path: &str) -> Option<u64> {
    player_id_lookup(&player_id_key(path)?)
}

/// The player will not need this file's embedded picture: its id is kept,
/// and so is a cover made from it.
pub fn picture_known(path: &str) -> bool {
    let Some(id) = known_id(path) else { return false };
    let c = cache();
    let Some(mut s) = c.as_ref().and_then(|c| c.db.prepare("SELECT 1 FROM player_covers WHERE key >= ?1 AND key < ?2 LIMIT 1"))
    else {
        return false;
    };
    s.bind_text(1, &format!("{id:016x}|")).bind_text(2, &format!("{id:016x}}}"));
    s.step() == Step::Row
}

fn player_cover_key(id: u64, w: i32, h: i32) -> String {
    format!("{id:016x}|{w}x{h}|{PLAYER_COVER_EPOCH}")
}

/// A row's JPEG back as the cover; its size has to be the key's.
fn image_from_jpeg(data: &[u8], w: i32, h: i32) -> Option<CoverImage> {
    let raw = decode_raw(data, w.max(h))?;
    (raw.w == w && raw.h == h).then(|| image::pack(&raw.px, w, h))
}

fn player_cover_load(id: u64, w: i32, h: i32) -> Option<CoverImage> {
    if w <= 0 || h <= 0 || w > 0xFFFF || h > 0xFFFF {
        return None;
    }
    let key = player_cover_key(id, w, h);
    // Copied out under the lock and decoded after it.
    let blob = {
        let c = cache();
        let cc = c.as_ref()?;
        let blob = {
            let mut s = cc.db.prepare("SELECT w, h, pixels FROM player_covers WHERE key = ?1")?;
            s.bind_text(1, &key);
            (s.step() == Step::Row && s.int(0) == w && s.int(1) == h).then(|| s.blob(2).to_vec()).filter(|b| !b.is_empty())?
        };
        // To the front of the queue the pruning deletes from.
        if let Some(mut s) = cc
            .db
            .prepare("UPDATE player_covers SET used = (SELECT IFNULL(MAX(used), 0) + 1 FROM player_covers) WHERE key = ?1")
        {
            s.bind_text(1, &key);
            s.step();
        }
        blob
    };
    if blob.len() == (w * h * 2) as usize {
        // Pixels, as an older build wrote them: used, and rewritten as JPEG.
        let img = image_from_blob(&blob, w, h)?;
        player_cover_store(id, w, h, &img);
        return Some(img);
    }
    if blob.len() > 2 && blob[0] == 0xFF && blob[1] == 0xD8 {
        image_from_jpeg(&blob, w, h)
    } else {
        None
    }
}

fn player_cover_kept(id: u64, w: i32, h: i32) -> bool {
    let c = cache();
    let Some(mut s) = c.as_ref().and_then(|c| c.db.prepare("SELECT 1 FROM player_covers WHERE key = ?1")) else {
        return false;
    };
    s.bind_text(1, &player_cover_key(id, w, h));
    s.step() == Step::Row
}

fn player_cover_store(id: u64, w: i32, h: i32, img: &CoverImage) {
    if img.w() != w || img.h() != h {
        return; // the key would not describe it
    }
    // Encoded before the lock: it is the slow part.
    let Some(raw) = raw_of(img) else { return };
    let Some(jpeg) = art_shrink::encode_jpeg(&raw.px, raw.w, raw.h, PLAYER_COVER_QUALITY) else { return };
    let c = cache();
    let Some(cc) = c.as_ref() else { return };
    if let Some(mut s) = cc.db.prepare(
        "INSERT OR REPLACE INTO player_covers(key, w, h, used, pixels) VALUES(?1, ?2, ?3, (SELECT IFNULL(MAX(used), 0) + 1 FROM player_covers), ?4)",
    ) {
        s.bind_text(1, &player_cover_key(id, w, h)).bind_int(2, w).bind_int(3, h).bind_blob(4, &jpeg);
        s.step();
    }
    if let Some(mut s) = cc
        .db
        .prepare("DELETE FROM player_covers WHERE used <= (SELECT used FROM player_covers ORDER BY used DESC LIMIT 1 OFFSET ?1)")
    {
        s.bind_int(1, PLAYER_COVER_MAX_ROWS);
        s.step();
    };
}

// The picture's colour, kept under its id so it is worked out once per
// picture, on the loader thread.

fn tone_key(id: u64) -> String {
    format!("{id:016x}|{PAGE_LIGHT_FROM}|{TONE_EPOCH}")
}

fn tone_load(id: u64, img: &mut CoverImage) -> bool {
    let c = cache();
    let Some(mut s) = c.as_ref().and_then(|c| c.db.prepare("SELECT tone, luma, light FROM cover_colours WHERE key = ?1")) else {
        return false;
    };
    s.bind_text(1, &tone_key(id));
    if s.step() != Step::Row {
        return false;
    }
    img.set_tone(s.i64(0) as u32, s.int(1), s.int(2) != 0);
    true
}

fn tone_store(id: u64, img: &CoverImage) {
    let c = cache();
    let Some(cc) = c.as_ref() else { return };
    if let Some(mut s) = cc.db.prepare("INSERT OR REPLACE INTO cover_colours(key, tone, luma, light) VALUES(?1, ?2, ?3, ?4)") {
        s.bind_text(1, &tone_key(id)).bind_i64(2, img.tone as i64).bind_int(3, img.tone_luma as i32).bind_int(4, img.tone_light as i32);
        s.step();
    }
    if (TONE_STORES.fetch_add(1, Ordering::Relaxed) + 1) % PRUNE_EVERY == 0 {
        if let Some(mut s) = cc.db.prepare(
            "DELETE FROM cover_colours WHERE rowid IN (SELECT rowid FROM cover_colours ORDER BY rowid DESC LIMIT -1 OFFSET ?1)",
        ) {
            s.bind_int(1, TONE_MAX_ROWS);
            s.step();
        }
    };
}

/// The colour of `img`: read back under `id`, or worked out and written down.
/// An id of 0 is a picture the id does not describe: worked out, not kept.
fn tone_attach(id: u64, img: &mut CoverImage) {
    img.has_tone = false;
    if id != 0 && tone_load(id, img) {
        return;
    }
    img.ensure_tone();
    if id != 0 && img.has_tone {
        tone_store(id, img);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_keys() {
        assert_ne!(bytes_id(b"abc"), bytes_id(b"abd"));
        assert_eq!(bytes_id(&[7u8; 9000]), bytes_id(&[7u8; 9000]));
        assert_eq!(picture_key(0xab, 72), "p00000000000000ab|72");
        assert!(thumb_key("/nope", THUMB_DISK_MAX_SIZE + 1, false).is_none());
        assert!(thumb_key("/nope", 72, true).is_some());
    }

    #[test]
    fn cache_round_trip() {
        let dir = std::env::temp_dir().join(format!("sonix-cover-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        set_cache_dir(dir.to_str());
        let px: Box<[u16]> = vec![0xF800u16; 16].into();
        let img = CoverImage::from_rgb565(px, 4, 4);
        thumb_db_store("k1", Some(&img));
        thumb_db_store("k2", None);
        assert_eq!(thumb_db_load("k1").unwrap().unwrap().pixels()[0], 0xF800);
        assert!(thumb_db_load("k2").unwrap().is_none());
        assert!(thumb_db_load("k3").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
}
