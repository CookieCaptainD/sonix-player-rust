//! `library.c`: the music index. SQLite, MEDIA_TABLE one row per track and
//! the lookup tables of distinct names; lists ordered by `listorder`
//! (collate.rs) through a stored sort key so an index can serve them.
//!
//! Split by subject: this file (the handle, schema, lookups, favourites,
//! counts, history, lists and list handles), `scan` (the walk, Detect
//! changes, reorganizing), `playlists` (one table per playlist) and `state`
//! (remembered track, queue, playlist counts).

pub mod collate;
pub mod playlists;
pub mod scan;
pub mod state;

pub use collate::{album_same, album_title, index_letter, index_letter_of_key, index_slot, natural_compare, set_skip_articles, skip_articles, sort_key, ALBUM_KEY_SEP, INDEX_BUCKETS, INDEX_PAST_Z, INDEX_PAST_Z_SLOT, SORT_KEY_MAX};

use crate::core::utils::FileIdentity;
use crate::db::{Db, Step, Stmt};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

pub const PLAYLIST_PREFIX: &str = "M3U_";
pub const HISTORY_MAX: i64 = 1000;
const PLAYLIST_TABLE_MAX: usize = 512;
const TRACK_PLACE_BATCH: usize = 64;
const BACKFILL_BATCH: i64 = 2000;

// The `format` column's codes: the stock player's five, then local ones.
pub const FORMAT_WAV: i32 = 0;
pub const FORMAT_MP3: i32 = 1;
pub const FORMAT_FLAC: i32 = 2;
pub const FORMAT_OGG: i32 = 3;
pub const FORMAT_DSD: i32 = 4;
pub const FORMAT_AAC: i32 = 5;
pub const FORMAT_OPUS: i32 = 6;
pub const FORMAT_WAVPACK: i32 = 7;
pub const FORMAT_ALAC: i32 = 8;
pub const FORMAT_APE: i32 = 9;

const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS MEDIA_TABLE(id INT,path TEXT COLLATE NOCASE,name TEXT COLLATE NOCASE,album TEXT COLLATE NOCASE,artist TEXT COLLATE NOCASE,genre TEXT COLLATE NOCASE,year INT,dis_id INT,ck_id INT,has_child_file INT,begin_time INT,end_time INT,cue_id INT,character TEXT COLLATE NOCASE,size INT,sample_rate INT,bit_rate INT,bit INT,channel INT,format INT,quality TEXT COLLATE NOCASE,album_pic_path TEXT COLLATE NOCASE,lrc_path TEXT COLLATE NOCASE,track_gain REAL,track_peak REAL,album_artist TEXT COLLATE NOCASE,ctime INT,mtime INT,sortkey TEXT,disc INT,PRIMARY KEY(id, path, cue_id))",
    "CREATE TABLE IF NOT EXISTS ALBUM_TABLE(id INT, album TEXT COLLATE NOCASE,character TEXT COLLATE NOCASE, cn INT, sortkey TEXT, PRIMARY KEY(album))",
    "CREATE TABLE IF NOT EXISTS ALBUM_GROUP_TABLE(album TEXT COLLATE NOCASE, album_key TEXT, sortkey TEXT, PRIMARY KEY(album, album_key))",
    "CREATE TABLE IF NOT EXISTS ARTIST_TABLE(id INT, artist TEXT COLLATE NOCASE,character TEXT COLLATE NOCASE, cn INT, sortkey TEXT, PRIMARY KEY(artist))",
    "CREATE TABLE IF NOT EXISTS ALBUM_ARTIST_TABLE(id INT, album_artist TEXT COLLATE NOCASE,character TEXT COLLATE NOCASE, cn INT, ctime INT, mtime INT,mqa INT,pinyin_charater TEXT,sortkey TEXT,PRIMARY KEY(album_artist))",
    "CREATE TABLE IF NOT EXISTS GENRE_TABLE( id INT,genre TEXT COLLATE NOCASE,character TEXT COLLATE NOCASE, cn INT, sortkey TEXT, PRIMARY KEY(genre))",
    "CREATE TABLE IF NOT EXISTS FAVOURITES(path TEXT PRIMARY KEY, name TEXT, artist TEXT, added_at INT)",
    "CREATE TABLE IF NOT EXISTS PLAY_COUNTS(path TEXT PRIMARY KEY, plays INT NOT NULL, last_played INT)",
    "CREATE TABLE IF NOT EXISTS PLAY_HISTORY(id INTEGER PRIMARY KEY AUTOINCREMENT, path TEXT NOT NULL, name TEXT, artist TEXT, played_at INT)",
    "CREATE TABLE IF NOT EXISTS PLAYBACK_STATE(id INT PRIMARY KEY, path TEXT, position REAL, updated_at INT)",
    "CREATE TABLE IF NOT EXISTS PLAYBACK_QUEUE(idx INT PRIMARY KEY, path TEXT, slot INT)",
    "CREATE TABLE IF NOT EXISTS PLAYBACK_QUEUE_STATE(id INT PRIMARY KEY, pos INT, custom INT, updated_at INT)",
    "CREATE TABLE IF NOT EXISTS PLAYBACK_QUEUE_QUERY(id INT PRIMARY KEY, kind INT, filter INT, ord INT, desc INT, value TEXT, pos INT, updated_at INT)",
    "CREATE TABLE IF NOT EXISTS PLAYBACK_QUEUE_ALBUM(id INT PRIMARY KEY, album TEXT)",
    "CREATE TABLE IF NOT EXISTS PLAYLIST_COUNTS(path TEXT PRIMARY KEY, mtime INT, size INT, tracks INT, mount INT)",
    "CREATE TABLE IF NOT EXISTS MOUNT_SERIAL(id INT PRIMARY KEY, serial INT)",
    "CREATE TABLE IF NOT EXISTS PLAYLIST_MIGRATION(id INT PRIMARY KEY, done INT)",
    "CREATE TABLE IF NOT EXISTS FOLDER_TABLE(path TEXT COLLATE NOCASE PRIMARY KEY, mtime INT, files INT, names INT)",
    "CREATE TABLE IF NOT EXISTS CUE_STATE(path TEXT COLLATE NOCASE PRIMARY KEY, mtime INT, size INT, audio TEXT, version INT)",
    "CREATE TABLE IF NOT EXISTS ARTIST_LINK(path TEXT COLLATE NOCASE, artist TEXT COLLATE NOCASE)",
    "CREATE TABLE IF NOT EXISTS ALBUM_ARTIST_LINK(path TEXT COLLATE NOCASE, album_artist TEXT COLLATE NOCASE)",
    "CREATE TABLE IF NOT EXISTS GENRE_LINK(path TEXT COLLATE NOCASE, genre TEXT COLLATE NOCASE)",
    "CREATE TABLE IF NOT EXISTS ORGANIZE_STATE(id INT PRIMARY KEY, rules TEXT)",
    "CREATE TABLE IF NOT EXISTS VERSION_TABLE( version_id INT,PRIMARY KEY(version_id))",
    "CREATE TABLE IF NOT EXISTS COUNT_TABLE( cn INT)",
];

/// Columns added to an older database; "duplicate column" is the usual answer.
const SCHEMA_COLUMNS: &[&str] = &[
    "ALTER TABLE MEDIA_TABLE ADD COLUMN sortkey TEXT",
    "ALTER TABLE MEDIA_TABLE ADD COLUMN disc INT",
    "ALTER TABLE MEDIA_TABLE ADD COLUMN album_key TEXT",
    "ALTER TABLE ALBUM_TABLE ADD COLUMN sortkey TEXT",
    "ALTER TABLE ARTIST_TABLE ADD COLUMN sortkey TEXT",
    "ALTER TABLE ALBUM_ARTIST_TABLE ADD COLUMN sortkey TEXT",
    "ALTER TABLE GENRE_TABLE ADD COLUMN sortkey TEXT",
    "ALTER TABLE PLAYLIST_COUNTS ADD COLUMN mount INT",
    "ALTER TABLE PLAYBACK_QUEUE ADD COLUMN slot INT",
    "ALTER TABLE CUE_STATE ADD COLUMN version INT",
];

const SCHEMA_INDEXES: &[&str] = &[
    "CREATE INDEX IF NOT EXISTS media_path_idx ON MEDIA_TABLE(path)",
    "CREATE INDEX IF NOT EXISTS media_album_key_idx ON MEDIA_TABLE(album, album_key, year, ctime)",
    "DROP INDEX IF EXISTS media_album_idx",
    "CREATE INDEX IF NOT EXISTS media_artist_ctime_idx ON MEDIA_TABLE(artist, ctime)",
    "DROP INDEX IF EXISTS media_artist_idx",
    "CREATE INDEX IF NOT EXISTS media_album_artist_ctime_idx ON MEDIA_TABLE(album_artist, ctime)",
    "DROP INDEX IF EXISTS media_album_artist_idx",
    "CREATE INDEX IF NOT EXISTS artist_link_name_idx ON ARTIST_LINK(artist)",
    "CREATE INDEX IF NOT EXISTS artist_link_path_idx ON ARTIST_LINK(path)",
    "CREATE INDEX IF NOT EXISTS album_artist_link_name_idx ON ALBUM_ARTIST_LINK(album_artist)",
    "CREATE INDEX IF NOT EXISTS album_artist_link_path_idx ON ALBUM_ARTIST_LINK(path)",
    "CREATE INDEX IF NOT EXISTS genre_link_name_idx ON GENRE_LINK(genre)",
    "CREATE INDEX IF NOT EXISTS genre_link_path_idx ON GENRE_LINK(path)",
];

/// Built once every row has a key.
const SORT_INDEXES: &[&str] = &[
    "CREATE INDEX IF NOT EXISTS media_sort_idx ON MEDIA_TABLE(sortkey)",
    "CREATE INDEX IF NOT EXISTS media_genre_sort_idx ON MEDIA_TABLE(genre, sortkey)",
    "DROP INDEX IF EXISTS media_genre_idx",
    "CREATE INDEX IF NOT EXISTS album_sort_idx ON ALBUM_TABLE(sortkey, album)",
    "CREATE INDEX IF NOT EXISTS album_group_sort_idx ON ALBUM_GROUP_TABLE(sortkey, album)",
    "CREATE INDEX IF NOT EXISTS artist_sort_idx ON ARTIST_TABLE(sortkey, artist)",
    "CREATE INDEX IF NOT EXISTS album_artist_sort_idx ON ALBUM_ARTIST_TABLE(sortkey, album_artist)",
    "CREATE INDEX IF NOT EXISTS genre_sort_idx ON GENRE_TABLE(sortkey, genre)",
];

const KEYED_TABLES: [(&str, &str); 6] = [("MEDIA_TABLE", "name"), ("ALBUM_TABLE", "album"), ("ARTIST_TABLE", "artist"), ("ALBUM_ARTIST_TABLE", "album_artist"), ("GENRE_TABLE", "genre"), ("ALBUM_GROUP_TABLE", "album")];

/// Copied out of a damaged file: what no scan can rebuild.
const KEPT_TABLES: [&str; 9] = ["FAVOURITES", "PLAYBACK_STATE", "PLAYBACK_QUEUE", "PLAYBACK_QUEUE_STATE", "PLAYBACK_QUEUE_QUERY", "PLAYBACK_QUEUE_ALBUM", "PLAYLIST_MIGRATION", "PLAY_COUNTS", "PLAY_HISTORY"];

// SQL fragments shared by the queries.
pub(crate) const TRACK_ORDER_IN_ALBUM: &str = "COALESCE(disc,1), dis_id";
const TRACK_ORDER_ADDED: &str = "ctime";
const FAV_ARTIST: &str = "COALESCE(NULLIF((SELECT m.artist FROM MEDIA_TABLE m WHERE m.path = FAVOURITES.path LIMIT 1), ''), artist)";
const FAV_NAME: &str = "COALESCE(NULLIF((SELECT m.name FROM MEDIA_TABLE m WHERE m.path = FAVOURITES.path LIMIT 1), ''), name)";
const PLAYS_IN_INDEX: &str = "EXISTS(SELECT 1 FROM MEDIA_TABLE m WHERE m.path = PLAY_COUNTS.path)";
const PLAYS_ORDER: &str = "plays DESC, last_played DESC, rowid";
const PLAYS_NAME: &str = "(SELECT m.name FROM MEDIA_TABLE m WHERE m.path = PLAY_COUNTS.path LIMIT 1)";
const PLAYS_ARTIST: &str = "(SELECT m.artist FROM MEDIA_TABLE m WHERE m.path = PLAY_COUNTS.path LIMIT 1)";
pub(crate) const ALBUM_VALUE_MATCH: &str = "album = (CASE WHEN instr(?1, char(31)) > 0 THEN substr(?1, 1, instr(?1, char(31)) - 1) ELSE ?1 END) AND (instr(?1, char(31)) = 0 OR album_key = substr(?1, instr(?1, char(31)) + 1))";
const ALBUM_GROUP_VALUE: &str = "album || char(31) || album_key";
const ALBUM_GROUP_NEWEST: &str = "(SELECT MAX(m.ctime) FROM MEDIA_TABLE m WHERE m.album = g.album AND m.album_key = g.album_key)";
const ALBUM_GROUP_YEAR: &str = "(SELECT MAX(CASE WHEN m.year > 0 THEN m.year END) FROM MEDIA_TABLE m WHERE m.album = g.album AND m.album_key = g.album_key)";
const TRACK_YEAR: &str = "(CASE WHEN year > 0 THEN year END)";
const ALBUM_ORDER_KEY: &str = "sortkey(album), album_key";
pub(crate) const PLAYLIST_SHOWN: &str = "(p.present<>0 OR EXISTS(SELECT 1 FROM MEDIA_TABLE m WHERE m.path = p.path))";
pub(crate) const PLAYLIST_TITLE: &str = "COALESCE(NULLIF((SELECT m.name FROM MEDIA_TABLE m WHERE m.path = p.path LIMIT 1), ''), p.title)";
pub(crate) const PLAYLIST_ARTIST: &str = "COALESCE(NULLIF((SELECT m.artist FROM MEDIA_TABLE m WHERE m.path = p.path LIMIT 1), ''), p.artist)";

fn year_key_up(expr: &str) -> String {
    format!("IFNULL({expr}, 1000000)")
}

fn year_key_down(expr: &str) -> String {
    format!("IFNULL({expr}, -1) DESC")
}

fn album_group_first(columns: &str) -> String {
    format!("(SELECT {columns} FROM MEDIA_TABLE m WHERE m.album = g.album AND m.album_key = g.album_key ORDER BY COALESCE(m.disc,1), m.dis_id LIMIT 1)")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum List {
    Tracks = 0,
    Albums,
    Artists,
    AlbumArtists,
    Genres,
    /// In order of addition, oldest first.
    Favourites,
    /// One playlist's table, in the order it was built.
    Playlist,
    /// Latest first; a row's name is the year. Handles only.
    Years,
    /// Most plays first. Handles only.
    MostPlayed,
}

impl List {
    pub fn from_i32(v: i32) -> Option<List> {
        use List::*;
        [Tracks, Albums, Artists, AlbumArtists, Genres, Favourites, Playlist, Years, MostPlayed].get(v as usize).copied()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum Filter {
    None = 0,
    Album,
    Artist,
    AlbumArtist,
    Genre,
    /// Names containing the value, matched as search() matches.
    Search,
    /// The albums of one year and their tracks.
    Year,
}

impl Filter {
    pub fn from_i32(v: i32) -> Option<Filter> {
        use Filter::*;
        [None, Album, Artist, AlbumArtist, Genre, Search, Year].get(v as usize).copied()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum Order {
    Default = 0,
    Album,
    Added,
    Year,
    YearDesc,
}

impl Order {
    pub fn from_i32(v: i32) -> Option<Order> {
        use Order::*;
        [Default, Album, Added, Year, YearDesc].get(v as usize).copied()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quality {
    None,
    Lossy,
    Cd,
    Hifi,
    Dsd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateEvent {
    Looking,
    Adding,
    Finished,
    Stopped,
    Reorganizing,
    Reorganized,
    Scanned,
}

/// One row of a list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub name: String,
    pub path: Option<String>,
    pub artist: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AlbumInfo {
    pub artist: String,
    pub genre: String,
    pub year: i32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HistoryItem {
    pub id: i64,
    /// Seconds since the epoch, 0 when the clock was not set.
    pub played_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gen {
    Media = 0,
    Favourites,
    Playlists,
}

fn domain_of(kind: List) -> Gen {
    match kind {
        List::Favourites => Gen::Favourites,
        List::Playlist => Gen::Playlists,
        _ => Gen::Media,
    }
}

pub(crate) struct Lib {
    pub db: Option<Db>,
    pub generation: [u32; 3],
    pub artist_links: bool,
    pub album_artist_links: bool,
    pub genre_links: bool,
    pub history_newest: i64,
    db_file: String,
    identity: FileIdentity,
}

static LIB: Mutex<Lib> = Mutex::new(Lib {
    db: None,
    generation: [1, 1, 1],
    artist_links: false,
    album_artist_links: false,
    genre_links: false,
    history_newest: -1,
    db_file: String::new(),
    identity: FileIdentity { exists: false, dev: 0, ino: 0 },
});

/// Every row of the media tables has a key: lists may order by it.
static SORTKEYS_READY: AtomicBool = AtomicBool::new(false);
static BACKFILL_STOP: AtomicBool = AtomicBool::new(false);
static BACKFILL: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
/// SQLITE_CORRUPT or NOTADB seen: the next full scan starts a new file.
pub(crate) static DB_DAMAGED: AtomicBool = AtomicBool::new(false);

pub(crate) fn lib() -> MutexGuard<'static, Lib> {
    LIB.lock().unwrap_or_else(|e| e.into_inner())
}

impl Lib {
    pub fn bump(&mut self, g: Gen) {
        self.generation[g as usize] = self.generation[g as usize].wrapping_add(1);
    }

    pub fn bump_all(&mut self) {
        for g in &mut self.generation {
            *g = g.wrapping_add(1);
        }
    }

    /// Logged, damage noted; false on failure.
    pub fn exec(&self, sql: &str) -> bool {
        let Some(db) = &self.db else { return false };
        match db.exec(sql) {
            Ok(()) => true,
            Err(e) => {
                note_damage(db.errcode());
                crate::log_err!("library: {e}");
                false
            }
        }
    }

    pub fn exec_quiet(&self, sql: &str) -> bool {
        self.db.as_ref().is_some_and(|d| d.exec(sql).is_ok())
    }

    /// The first column of the first row as a number, 0 otherwise.
    pub fn count_rows(&self, sql: &str) -> i64 {
        let Some(db) = &self.db else { return 0 };
        let Some(mut s) = db.prepare(sql) else {
            note_damage(db.errcode());
            return 0;
        };
        if s.step() == Step::Row {
            s.i64(0)
        } else {
            0
        }
    }

    pub fn prepare(&self, sql: &str) -> Option<Stmt<'_>> {
        self.db.as_ref()?.prepare(sql)
    }

    pub fn changes(&self) -> i32 {
        self.db.as_ref().map_or(0, Db::changes)
    }

    /// The filter as a condition with ?1 bound to the value.
    pub fn filter_where(&self, f: Filter) -> Option<String> {
        Some(match f {
            Filter::Album => ALBUM_VALUE_MATCH.into(),
            Filter::Artist if self.artist_links => "(artist=?1 OR path IN (SELECT path FROM ARTIST_LINK WHERE artist=?1))".into(),
            Filter::Artist => "artist=?1".into(),
            Filter::AlbumArtist if self.album_artist_links => "(album_artist=?1 OR path IN (SELECT path FROM ALBUM_ARTIST_LINK WHERE album_artist=?1))".into(),
            Filter::AlbumArtist => "album_artist=?1".into(),
            Filter::Genre if self.genre_links => "(genre=?1 OR path IN (SELECT path FROM GENRE_LINK WHERE genre=?1))".into(),
            Filter::Genre => "genre=?1".into(),
            Filter::Year => format!("(album, album_key) IN (SELECT g.album, g.album_key FROM ALBUM_GROUP_TABLE g WHERE {ALBUM_GROUP_YEAR} = CAST(?1 AS INTEGER))"),
            _ => return None,
        })
    }

    /// Whether the link tables hold anything (and so filters look there).
    pub fn links_check(&mut self) {
        self.artist_links = self.count_rows("SELECT 1 FROM ARTIST_LINK LIMIT 1") > 0;
        self.album_artist_links = self.count_rows("SELECT 1 FROM ALBUM_ARTIST_LINK LIMIT 1") > 0;
        self.genre_links = self.count_rows("SELECT 1 FROM GENRE_LINK LIMIT 1") > 0;
    }
}

pub(crate) fn note_damage(rc: i32) {
    const SQLITE_CORRUPT: i32 = 11;
    const SQLITE_NOTADB: i32 = 26;
    let rc = rc & 0xff;
    if (rc == SQLITE_CORRUPT || rc == SQLITE_NOTADB) && !DB_DAMAGED.swap(true, SeqCst) {
        crate::log_err!("library: the database file is damaged; the next scan starts a new one");
    }
}

fn filter_column(f: Filter) -> Option<&'static str> {
    match f {
        Filter::Album => Some("album"),
        Filter::Artist => Some("artist"),
        Filter::AlbumArtist => Some("album_artist"),
        Filter::Genre => Some("genre"),
        Filter::Year => Some("year"),
        _ => None,
    }
}

pub(crate) fn sortkeys_ready() -> bool {
    SORTKEYS_READY.load(SeqCst)
}

/// Favourites, playlists and the most played have no sort key.
fn list_uses_sortkey(kind: List) -> bool {
    sortkeys_ready() && !matches!(kind, List::Favourites | List::Playlist | List::MostPlayed)
}

// ---------------------------------------------------------------------------
// opening and closing
// ---------------------------------------------------------------------------

/// Index statements; a DROP runs only when the CREATE before it worked.
fn index_steps(l: &Lib, steps: &[&str], what: &str) {
    let mut made = true;
    for (i, s) in steps.iter().enumerate() {
        if s.starts_with("DROP INDEX") && !made {
            continue;
        }
        made = l.exec(s);
        if !made {
            crate::log_err!("library: {what} step {i} failed");
        }
    }
}

// Bump when the sort key format changes so stored keys are regenerated.
const SORTKEY_VERSION: i64 = 3;

fn sortkey_version_read() -> i64 {
    let l = lib();
    let mut out = 0;
    if let Some(mut s) = l.prepare("PRAGMA user_version") {
        if s.step() == Step::Row {
            out = s.i64(0);
        }
    }
    out
}

fn sortkey_version_write(v: i64) {
    let l = lib();
    l.exec(&format!("PRAGMA user_version={v}"));
}

fn sortkeys_invalidate_all() {
    let l = lib();
    for (t, _) in &KEYED_TABLES {
        l.exec(&format!("UPDATE {t} SET sortkey=NULL"));
    }
    SORTKEYS_READY.store(false, SeqCst);
}

fn sortkeys_missing() -> bool {
    let l = lib();
    KEYED_TABLES.iter().any(|(t, _)| l.count_rows(&format!("SELECT 1 FROM {t} WHERE sortkey IS NULL LIMIT 1")) > 0)
}

fn build_sort_indexes() {
    let l = lib();
    if l.db.is_some() {
        index_steps(&l, SORT_INDEXES, "sort index");
    }
}

/// Fills the keys of an older database, a slice of row ids at a time.
fn backfill_worker() {
    crate::core::thread::be_background(Some("sortkeys"));
    let started = Instant::now();
    let mut filled = 0;
    for (t, c) in &KEYED_TABLES[1..] {
        if BACKFILL_STOP.load(SeqCst) {
            break;
        }
        let l = lib();
        if l.exec(&format!("UPDATE {t} SET sortkey=sortkey({c}) WHERE sortkey IS NULL")) {
            filled += l.changes();
        }
    }
    let highest = lib().count_rows("SELECT IFNULL(MAX(rowid),0) FROM MEDIA_TABLE");
    let mut from = 0;
    while from < highest && !BACKFILL_STOP.load(SeqCst) {
        // A scan writes the key with the row, and empties the tables first.
        if scan::running() {
            break;
        }
        let l = lib();
        if let Some(mut s) = l.prepare("UPDATE MEDIA_TABLE SET sortkey=sortkey(name) WHERE rowid > ? AND rowid <= ?") {
            s.bind_i64(1, from).bind_i64(2, from + BACKFILL_BATCH);
            s.step();
        };
        filled += l.changes();
        drop(l);
        from += BACKFILL_BATCH;
    }
    if !BACKFILL_STOP.load(SeqCst) && !sortkeys_missing() {
        build_sort_indexes();
        sortkey_version_write(SORTKEY_VERSION);
        SORTKEYS_READY.store(true, SeqCst);
        crate::log_info!("library: {filled} sort keys filled in in {} ms; the lists are indexed from now on", started.elapsed().as_millis());
    }
}

fn sortkeys_start_backfill() {
    if sortkey_version_read() != SORTKEY_VERSION {
        crate::log_info!("library: sort key version changed; regenerating sort keys");
        sortkeys_invalidate_all();
        sortkey_version_write(0);
    }

    if !sortkeys_missing() {
        build_sort_indexes();
        SORTKEYS_READY.store(true, SeqCst);
        return;
    }
    crate::log_info!("library: the index predates the sort keys; filling them in the background");
    BACKFILL_STOP.store(false, SeqCst);
    match std::thread::Builder::new().name("sortkeys".into()).spawn(backfill_worker) {
        Ok(h) => *BACKFILL.lock().unwrap_or_else(|e| e.into_inner()) = Some(h),
        Err(_) => crate::log_err!("library: cannot fill in the sort keys; the lists keep the old ordering"),
    }
}

/// Drops the stored sort keys and rebuilds them in the background.
pub fn sortkeys_regenerate() {
    if lib().db.is_none() {
        return;
    }
    backfill_stop_and_wait();
    sortkey_version_write(0);
    sortkeys_start_backfill();
}

fn backfill_stop_and_wait() {
    let h = BACKFILL.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(h) = h {
        BACKFILL_STOP.store(true, SeqCst);
        let _ = h.join();
    }
}

fn sql_sortkey(a: &[Option<&[u8]>]) -> String {
    collate::sort_key(&String::from_utf8_lossy(a.first().copied().flatten().unwrap_or(b"")))
}

use crate::library::textmatch::{self, sql_foldcase, Query, Stage};

fn sql_albumkey(a: &[Option<&[u8]>]) -> String {
    let artist = a.first().copied().flatten().map(String::from_utf8_lossy);
    let path = a.get(1).copied().flatten().map(String::from_utf8_lossy).unwrap_or_default();
    collate::album_key(artist.as_deref(), &path)
}

/// Spill sorts next to the database, not into tmpfs (RAM by another name).
fn set_temp_directory(db_path: &str) {
    let Some(slash) = db_path.rfind('/') else {
        crate::db::set_temp_directory(None);
        return;
    };
    let dir = if slash == 0 { "/" } else { &db_path[..slash] };
    let writable = std::ffi::CString::new(dir).is_ok_and(|c| unsafe { libc_access_w(&c) });
    if !writable {
        crate::log_err!("library: {dir} is not writable; sorts will spill to the default temp folder");
        crate::db::set_temp_directory(None);
        return;
    }
    crate::db::set_temp_directory(Some(dir));
}

#[cfg(unix)]
unsafe fn libc_access_w(c: &std::ffi::CStr) -> bool {
    libc::access(c.as_ptr(), libc::W_OK) == 0
}

#[cfg(not(unix))]
unsafe fn libc_access_w(_: &std::ffi::CStr) -> bool {
    false
}

/// Opens the file and brings the schema up to date (lock held).
fn db_open_file(l: &mut Lib, path: &str) -> bool {
    l.history_newest = -1;
    crate::db::soft_heap_limit(1536 * 1024);
    let db = match Db::open(path) {
        Ok(d) => d,
        Err(e) => {
            crate::log_err!("library: cannot open {path}: {e}");
            return false;
        }
    };
    db.create_collation("listorder", collate::compare);
    db.create_function("sortkey", 1, sql_sortkey);
    db.create_function("foldcase", 1, sql_foldcase);
    db.create_function("albumkey", 2, sql_albumkey);
    set_temp_directory(path);
    l.db = Some(db);
    // WAL needs shared memory FAT does not give.
    l.exec("PRAGMA synchronous=NORMAL");
    l.exec("PRAGMA journal_mode=TRUNCATE");
    l.exec("PRAGMA cache_size=-256");
    for (i, s) in SCHEMA.iter().enumerate() {
        if !l.exec(s) {
            crate::log_err!("library: schema step {i} failed");
        }
    }
    for s in SCHEMA_COLUMNS {
        l.exec_quiet(s);
    }
    index_steps(l, SCHEMA_INDEXES, "index");
    // An index from before albums were told apart by artist.
    if l.count_rows("SELECT 1 FROM ALBUM_GROUP_TABLE LIMIT 1") == 0 && l.count_rows("SELECT 1 FROM MEDIA_TABLE WHERE album <> '' LIMIT 1") > 0 {
        let t = Instant::now();
        l.exec("INSERT OR IGNORE INTO ALBUM_GROUP_TABLE(album, album_key, sortkey) SELECT album, albumkey(album_artist, path), sortkey(album) FROM MEDIA_TABLE WHERE album <> ''");
        crate::log_info!("library: {} albums told apart by artist in {} ms", l.count_rows("SELECT COUNT(*) FROM ALBUM_GROUP_TABLE"), t.elapsed().as_millis());
    }
    if l.count_rows("SELECT 1 FROM MEDIA_TABLE WHERE album_key IS NULL LIMIT 1") > 0 {
        let t = Instant::now();
        l.exec("UPDATE MEDIA_TABLE SET album_key = albumkey(album_artist, path) WHERE album_key IS NULL");
        crate::log_info!("library: album keys written down for {} tracks in {} ms", l.changes(), t.elapsed().as_millis());
    }
    true
}

/// Opens (creating if needed) the index; again is harmless.
pub fn open(db_path: &str) -> bool {
    {
        let mut l = lib();
        if l.db.is_some() {
            return true;
        }
        if db_path.is_empty() || !db_open_file(&mut l, db_path) {
            return false;
        }
        l.links_check();
        // A different card is a different set of row ids.
        l.bump_all();
        l.db_file = db_path.to_string();
        l.identity = FileIdentity::read(db_path);
    }
    state::next_mount_serial();
    crate::log_info!("library: {db_path} open, {} tracks indexed", track_count());
    sortkeys_start_backfill();
    true
}

/// Waits for a scan and the backfill: an open file on the card makes the
/// unmount fail.
pub fn close() {
    scan::stop_and_wait();
    backfill_stop_and_wait();
    SORTKEYS_READY.store(false, SeqCst);
    let mut l = lib();
    if l.db.take().is_some() {
        l.artist_links = false;
        l.album_artist_links = false;
        l.genre_links = false;
        l.bump_all();
    }
}

pub fn is_open() -> bool {
    lib().db.is_some()
}

/// "M3U_<name>", quoted, quotes doubled; None when too long.
pub(crate) fn playlist_table(name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(name.len() + 8);
    out.push('"');
    out.push_str(PLAYLIST_PREFIX);
    for c in name.chars() {
        if c == '"' {
            out.push('"');
        }
        out.push(c);
    }
    out.push('"');
    (out.len() < PLAYLIST_TABLE_MAX).then_some(out)
}

/// Copies one table from the attached damaged file (lock held).
fn rescue_table(l: &Lib, quoted: &str, create: Option<&str>) {
    if let Some(c) = create {
        if !l.exec(c) {
            return;
        }
    }
    if !l.exec("SAVEPOINT rescue") {
        return;
    }
    if !l.exec(&format!("INSERT OR IGNORE INTO main.{quoted} SELECT * FROM damaged.{quoted}")) {
        l.exec("ROLLBACK TO rescue");
    }
    l.exec("RELEASE rescue");
}

fn rescue_user_tables(l: &Lib, damaged: &str) {
    let attached = l.prepare("ATTACH ?1 AS damaged").is_some_and(|mut s| {
        s.bind_text(1, damaged);
        s.step() == Step::Done
    });
    if !attached {
        return;
    }
    for t in KEPT_TABLES {
        rescue_table(l, t, None);
    }
    let mut lists = Vec::new();
    if let Some(mut s) = l.prepare("SELECT name, sql FROM damaged.sqlite_master WHERE type = 'table' AND substr(name, 1, length(?1)) = ?1") {
        s.bind_text(1, PLAYLIST_PREFIX);
        while s.step() == Step::Row {
            if let (Some(n), Some(c)) = (s.text(0), s.text(1)) {
                lists.push((n, c));
            }
        }
    }
    for (name, create) in lists {
        if let Some(q) = playlist_table(&name[PLAYLIST_PREFIX.len()..]) {
            rescue_table(l, &q, Some(&create));
        }
    }
    l.exec("DETACH damaged");
}

/// Puts the damaged file aside as "<name>.damaged" and opens a new one with
/// what could be carried out. No scan may be writing.
pub(crate) fn replace_damaged() -> bool {
    let path = lib().db_file.clone();
    if path.is_empty() {
        return false;
    }
    let aside = format!("{path}.damaged");
    backfill_stop_and_wait();
    SORTKEYS_READY.store(false, SeqCst);
    let (opened, moved) = {
        let mut l = lib();
        l.db = None;
        l.artist_links = false;
        l.album_artist_links = false;
        l.genre_links = false;
        let _ = std::fs::remove_file(&aside);
        let _ = std::fs::remove_file(format!("{aside}-journal"));
        let moved = std::fs::rename(&path, &aside).is_ok();
        if moved {
            let _ = std::fs::rename(format!("{path}-journal"), format!("{aside}-journal"));
        }
        let opened = db_open_file(&mut l, &path);
        if opened && moved {
            rescue_user_tables(&l, &aside);
        }
        if opened {
            l.links_check();
        }
        l.bump_all();
        (opened, moved)
    };
    if !opened {
        crate::log_err!("library: cannot open {path} again");
        return false;
    }
    DB_DAMAGED.store(false, SeqCst);
    lib().identity = FileIdentity::read(&path);
    state::next_mount_serial();
    sortkeys_start_backfill();
    crate::log_info!("library: the damaged database is kept as {}; scanning into a new one", if moved { &aside } else { "(not moved)" });
    moved
}

/// Closes and reopens an index whose file was deleted or replaced.
pub fn reopen_if_replaced() -> bool {
    let (path, changed) = {
        let l = lib();
        (l.db_file.clone(), l.db.is_some() && !l.db_file.is_empty() && l.identity.changed(&l.db_file))
    };
    if !changed {
        return false;
    }
    crate::log_info!("library: {path} was deleted or replaced; opening it again");
    close();
    if let Some(s) = path.rfind('/') {
        let _ = std::fs::create_dir(&path[..s]);
    }
    open(&path);
    true
}

pub fn track_count() -> i64 {
    lib().count_rows("SELECT COUNT(*) FROM MEDIA_TABLE")
}

/// Bumped whenever the row ids behind `kind` may have moved.
pub fn revision(kind: List) -> u32 {
    lib().generation[domain_of(kind) as usize]
}

// ---------------------------------------------------------------------------
// single-row lookups
// ---------------------------------------------------------------------------

fn one_text(sql: &str, bind: &str) -> Option<String> {
    let l = lib();
    let mut s = l.prepare(sql)?;
    s.bind_text(1, bind);
    (s.step() == Step::Row).then(|| s.text(0)).flatten().filter(|t| !t.is_empty())
}

/// A track's title as the scan stored it.
pub fn track_title(path: &str) -> Option<String> {
    (!path.is_empty()).then(|| one_text("SELECT name FROM MEDIA_TABLE WHERE path=? LIMIT 1", path)).flatten()
}

/// (album, disc, track) per path the index holds, by its position in
/// `paths`; the lock is let go between batches.
pub fn track_places(paths: &[String], mut cb: impl FnMut(usize, &str, i32, i32)) -> usize {
    let mut found = 0;
    for start in (0..paths.len()).step_by(TRACK_PLACE_BATCH) {
        let end = (start + TRACK_PLACE_BATCH).min(paths.len());
        let l = lib();
        let Some(mut s) = l.prepare("SELECT album, COALESCE(disc,1), dis_id FROM MEDIA_TABLE WHERE path=? LIMIT 1") else { break };
        for (i, p) in paths.iter().enumerate().take(end).skip(start) {
            if p.is_empty() {
                continue;
            }
            s.bind_text(1, p);
            if s.step() == Step::Row {
                cb(i, &s.text_or_empty(0), s.int(1), s.int(2));
                found += 1;
            }
            s.reset();
            s.clear_bindings();
        }
    }
    found
}

/// The artist an album is credited to: the album artist (or artist) of its
/// first track.
pub fn album_artist(album: &str) -> Option<String> {
    if album.is_empty() {
        return None;
    }
    one_text(&format!("SELECT COALESCE(NULLIF(album_artist,''), artist) FROM MEDIA_TABLE WHERE {ALBUM_VALUE_MATCH} ORDER BY COALESCE(disc,1), dis_id LIMIT 1"), album)
}

/// The head of an album's page: artist, genre, year (the latest).
pub fn album_info(album: &str) -> Option<AlbumInfo> {
    if album.is_empty() {
        return None;
    }
    let l = lib();
    let mut s = l.prepare(&format!(
        "SELECT COALESCE(NULLIF(album_artist,''), artist), genre, (SELECT MAX(CASE WHEN year > 0 THEN year END) FROM MEDIA_TABLE WHERE {ALBUM_VALUE_MATCH}) FROM MEDIA_TABLE WHERE {ALBUM_VALUE_MATCH} ORDER BY COALESCE(disc,1), dis_id LIMIT 1"
    ))?;
    s.bind_text(1, album);
    (s.step() == Step::Row).then(|| AlbumInfo { artist: s.text_or_empty(0), genre: s.text_or_empty(1), year: if s.is_null(2) { 0 } else { s.int(2) } })
}

/// Disc and track of every track of an album, in its running order.
pub fn album_places(album: &str) -> Vec<(u16, u16)> {
    let mut out = Vec::new();
    if album.is_empty() {
        return out;
    }
    let l = lib();
    if let Some(mut s) = l.prepare(&format!("SELECT COALESCE(disc,1), dis_id FROM MEDIA_TABLE WHERE {ALBUM_VALUE_MATCH} ORDER BY {TRACK_ORDER_IN_ALBUM}")) {
        s.bind_text(1, album);
        while s.step() == Step::Row {
            out.push((s.int(0).clamp(1, u16::MAX as i32) as u16, s.int(1).clamp(0, u16::MAX as i32) as u16));
        }
    };
    out
}

/// (title, artist) of an indexed track; None when not indexed or untitled.
pub fn track_names(path: &str) -> Option<(String, String)> {
    if path.is_empty() {
        return None;
    }
    let l = lib();
    let mut s = l.prepare("SELECT name, artist FROM MEDIA_TABLE WHERE path=? LIMIT 1")?;
    s.bind_text(1, path);
    if s.step() != Step::Row {
        return None;
    }
    let title = s.text_or_empty(0);
    (!title.is_empty()).then(|| (title, s.text_or_empty(1)))
}

/// The badge for a track, with the stored rate and bits.
pub fn track_quality(path: &str) -> (Quality, i32, i32) {
    let (mut format, mut rate, mut bits) = (-1, 0, 0);
    if !path.is_empty() {
        let l = lib();
        if let Some(mut s) = l.prepare("SELECT format, sample_rate, bit FROM MEDIA_TABLE WHERE path=? LIMIT 1") {
            s.bind_text(1, path);
            if s.step() == Step::Row {
                format = s.int(0);
                rate = s.int(1);
                bits = s.int(2);
            }
        };
    }
    let q = match format {
        FORMAT_DSD => Quality::Dsd,
        FORMAT_MP3 | FORMAT_OGG | FORMAT_AAC | FORMAT_OPUS => Quality::Lossy,
        FORMAT_WAV | FORMAT_FLAC | FORMAT_WAVPACK | FORMAT_ALAC | FORMAT_APE => {
            if rate <= 0 || bits <= 0 {
                Quality::None
            } else if bits <= 16 && rate <= 44100 {
                Quality::Cd
            } else {
                Quality::Hifi
            }
        }
        _ => Quality::None,
    };
    (q, rate, bits)
}

/// Tracks by file name alone, the whole batch in one pass; `cb(slot, path)`
/// per match (case-insensitive by byte, as the card compares).
pub fn match_basenames(names: &[String], mut cb: impl FnMut(usize, &str)) -> usize {
    let mut sorted: Vec<(&str, usize)> = names.iter().enumerate().filter(|(_, n)| !n.is_empty()).map(|(i, n)| (n.as_str(), i)).collect();
    if sorted.is_empty() {
        return 0;
    }
    let lc = |s: &str| s.to_ascii_lowercase();
    sorted.sort_by(|a, b| lc(a.0).cmp(&lc(b.0)).then(a.1.cmp(&b.1)));
    let mut matched = 0;
    let l = lib();
    if let Some(mut s) = l.prepare("SELECT path FROM MEDIA_TABLE") {
        while s.step() == Step::Row {
            let Some(path) = s.text(0).filter(|p| !p.is_empty()) else { continue };
            let base = lc(path.rsplit('/').next().unwrap_or(&path));
            let low = sorted.partition_point(|x| lc(x.0) < base);
            for x in sorted[low..].iter().take_while(|x| lc(x.0) == base) {
                cb(x.1, &path);
                matched += 1;
            }
        }
    };
    matched
}

fn track_album(path: &str, with_key: bool) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let l = lib();
    let mut s = l.prepare("SELECT album, album_key FROM MEDIA_TABLE WHERE path=? LIMIT 1")?;
    s.bind_text(1, path);
    if s.step() != Step::Row {
        return None;
    }
    let album = s.text(0).filter(|a| !a.is_empty())?;
    Some(match s.text(1).filter(|_| with_key) {
        Some(k) => format!("{album}{ALBUM_KEY_SEP}{k}"),
        None => album,
    })
}

/// The album a track belongs to, by name.
pub fn track_album_name(path: &str) -> Option<String> {
    track_album(path, false)
}

/// The same as a value naming that one record ("Show album").
pub fn track_album_value(path: &str) -> Option<String> {
    track_album(path, true)
}

// ---------------------------------------------------------------------------
// favourites, play counts, history
// ---------------------------------------------------------------------------

pub fn fav_contains(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let l = lib();
    l.prepare("SELECT 1 FROM FAVOURITES WHERE path=?").is_some_and(|mut s| {
        s.bind_text(1, path);
        s.step() == Step::Row
    })
}

/// Stars or unstars; the new state.
pub fn fav_toggle(path: &str, name: &str, artist: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let now = !fav_contains(path);
    let mut l = lib();
    if l.db.is_none() {
        return now;
    }
    let sql = if now { "INSERT OR REPLACE INTO FAVOURITES(path,name,artist,added_at) VALUES(?,?,?,strftime('%s','now'))" } else { "DELETE FROM FAVOURITES WHERE path=?" };
    if let Some(mut s) = l.prepare(sql) {
        s.bind_text(1, path);
        if now {
            s.bind_text(2, name).bind_text(3, artist);
        }
        s.step();
    };
    l.bump(Gen::Favourites);
    now
}

/// One more play, for a track the index has (an upsert: the row id stays).
pub fn note_play(path: &str) {
    if path.is_empty() {
        return;
    }
    let l = lib();
    let Some(db) = &l.db else { return };
    if let Some(mut s) = db.prepare("INSERT INTO PLAY_COUNTS(path, plays, last_played) SELECT ?1, 1, strftime('%s','now') WHERE EXISTS (SELECT 1 FROM MEDIA_TABLE m WHERE m.path = ?1) ON CONFLICT(path) DO UPDATE SET plays = plays + 1, last_played = excluded.last_played") {
        s.bind_text(1, path);
        if s.step() != Step::Done {
            crate::log_err!("library: play of '{path}' not counted: {}", db.errmsg());
        } else if db.changes() > 0 {
            crate::log_info!("library: play of '{path}' counted");
        }
    };
}

/// An entry at the end of the history; only the latest HISTORY_MAX kept.
pub fn history_add(path: &str, name: &str, artist: &str, played_at: i64) {
    if path.is_empty() {
        return;
    }
    let mut l = lib();
    let Some(db) = &l.db else { return };
    let mut newest = None;
    if let Some(mut s) = db.prepare("INSERT INTO PLAY_HISTORY(path, name, artist, played_at) VALUES(?1, ?2, ?3, ?4)") {
        s.bind_text(1, path).bind_text(2, name).bind_text(3, artist).bind_i64(4, played_at);
        if s.step() != Step::Done {
            crate::log_err!("library: '{path}' not added to the history: {}", db.errmsg());
        } else {
            newest = Some(db.last_insert_rowid());
        }
    };
    if let Some(n) = newest {
        l.history_newest = n;
    }
    l.exec(&format!("DELETE FROM PLAY_HISTORY WHERE id <= (SELECT MAX(id) FROM PLAY_HISTORY) - {HISTORY_MAX}"));
}

/// Every entry, oldest first.
pub fn history_items() -> Vec<HistoryItem> {
    let mut out = Vec::new();
    let l = lib();
    if let Some(mut s) = l.prepare("SELECT id, played_at FROM PLAY_HISTORY ORDER BY id") {
        while s.step() == Step::Row {
            out.push(HistoryItem { id: s.i64(0), played_at: s.i64(1) });
        }
    };
    out
}

/// The newest entry's id, 0 while there is none.
pub fn history_revision() -> i64 {
    let mut l = lib();
    if l.history_newest < 0 && l.db.is_some() {
        l.history_newest = l.count_rows("SELECT COALESCE(MAX(id), 0) FROM PLAY_HISTORY");
    }
    l.history_newest.max(0)
}

/// One entry's (path, name).
pub fn history_entry(id: i64) -> Option<(String, String)> {
    let l = lib();
    let mut s = l.prepare("SELECT path, name FROM PLAY_HISTORY WHERE id = ?1")?;
    s.bind_i64(1, id);
    if s.step() != Step::Row {
        return None;
    }
    let p = s.text_or_empty(0);
    (!p.is_empty()).then(|| (p, s.text_or_empty(1)))
}

/// Stars every row not starred yet, in one transaction; how many.
pub fn fav_add_many(rows: &[(String, String, String)]) -> usize {
    let mut l = lib();
    if l.db.is_none() || rows.is_empty() {
        return 0;
    }
    l.exec("BEGIN");
    let mut starred = 0;
    let ok = match l.prepare("INSERT OR IGNORE INTO FAVOURITES(path,name,artist,added_at) VALUES(?,?,?,strftime('%s','now'))") {
        Some(mut s) => {
            for (p, n, a) in rows.iter().filter(|r| !r.0.is_empty()) {
                s.bind_text(1, p).bind_text(2, n).bind_text(3, a);
                if s.step() == Step::Done {
                    starred += 1;
                }
                s.reset();
            }
            true
        }
        None => false,
    };
    l.exec(if ok { "COMMIT" } else { "ROLLBACK" });
    l.bump(Gen::Favourites);
    if ok {
        starred
    } else {
        0
    }
}

/// Unstars every path, in one transaction; how many were starred.
pub fn fav_remove_many(paths: &[String]) -> usize {
    let mut l = lib();
    if l.db.is_none() || paths.is_empty() {
        return 0;
    }
    l.exec("BEGIN");
    let mut removed = 0;
    let mut ok = false;
    if let Some(db) = &l.db {
        if let Some(mut s) = db.prepare("DELETE FROM FAVOURITES WHERE path=?") {
            ok = true;
            for p in paths.iter().filter(|p| !p.is_empty()) {
                s.bind_text(1, p);
                ok = s.step() == Step::Done;
                if !ok {
                    break;
                }
                removed += (db.changes() > 0) as usize;
                s.reset();
            }
        }
    }
    l.exec(if ok { "COMMIT" } else { "ROLLBACK" });
    l.bump(Gen::Favourites);
    if ok {
        removed
    } else {
        0
    }
}

/// Favourites (and the remembered position) under `prefix`, gone.
pub fn forget_under(prefix: &str) -> i32 {
    if prefix.is_empty() {
        return 0;
    }
    let mut cut = prefix.len().min(500);
    while !prefix.is_char_boundary(cut) {
        cut -= 1;
    }
    let pattern = format!("{}%", &prefix[..cut]);
    let mut l = lib();
    let mut removed = 0;
    if let Some(db) = &l.db {
        if let Some(mut s) = db.prepare("DELETE FROM FAVOURITES WHERE path LIKE ?") {
            s.bind_text(1, &pattern);
            if s.step() == Step::Done {
                removed = db.changes();
            }
        }
        if let Some(mut s) = db.prepare("DELETE FROM PLAYBACK_STATE WHERE path LIKE ?") {
            s.bind_text(1, &pattern);
            s.step();
        }
    }
    l.bump(Gen::Favourites);
    if removed > 0 {
        crate::log_info!("library: removed {removed} favourites that pointed at the Qobuz cache");
    }
    removed
}

// ---------------------------------------------------------------------------
// lists
// ---------------------------------------------------------------------------

fn track_order_sql(order: Order, in_album: bool, by_name: &str) -> String {
    match order {
        Order::Album => format!("{ALBUM_ORDER_KEY}, {TRACK_ORDER_IN_ALBUM}, {by_name}"),
        Order::Added => format!("{TRACK_ORDER_ADDED}, {by_name}"),
        Order::Year | Order::YearDesc => {
            let y = if order == Order::Year { year_key_up(TRACK_YEAR) } else { year_key_down(TRACK_YEAR) };
            format!("{y}, {ALBUM_ORDER_KEY}, {TRACK_ORDER_IN_ALBUM}, {by_name}")
        }
        Order::Default if in_album => format!("{TRACK_ORDER_IN_ALBUM}, {by_name}"),
        Order::Default => by_name.to_string(),
    }
}

const SOURCES: [(&str, &str); 5] = [("MEDIA_TABLE", "name"), ("ALBUM_TABLE", "album"), ("ARTIST_TABLE", "artist"), ("ALBUM_ARTIST_TABLE", "album_artist"), ("GENRE_TABLE", "genre")];

/// Up to `max` names of a list, in collation order.
pub fn list_names(kind: List, max: usize) -> Vec<String> {
    let Some(&(t, c)) = SOURCES.get(kind as usize).filter(|_| (kind as usize) < 5 && max > 0) else { return Vec::new() };
    let mut out = Vec::new();
    let l = lib();
    if let Some(mut s) = l.prepare(&format!("SELECT {c} FROM {t} WHERE {c} <> '' ORDER BY {c} COLLATE listorder LIMIT {max}")) {
        while out.len() < max && s.step() == Step::Row {
            out.push(s.text_or_empty(0));
        }
    };
    out
}

/// The whole result set, one row per call; `cb` returning false stops.
pub fn for_each_ordered(kind: List, filter: Filter, value: Option<&str>, order: Order, mut cb: impl FnMut(&Row) -> bool) -> usize {
    if filter == Filter::Search {
        return 0; // read through a handle
    }
    let col = filter_column(filter);
    let by_name = if list_uses_sortkey(kind) { "sortkey" } else { "name COLLATE listorder" };
    let l = lib();
    let sql = match kind {
        List::Favourites => format!("SELECT name, path, {FAV_ARTIST} FROM FAVOURITES ORDER BY added_at, rowid"),
        List::MostPlayed => format!("SELECT {PLAYS_NAME}, path, {PLAYS_ARTIST} FROM PLAY_COUNTS WHERE {PLAYS_IN_INDEX} ORDER BY {PLAYS_ORDER}"),
        List::Tracks => {
            let o = track_order_sql(order, col.is_some() && value.is_some() && filter == Filter::Album, by_name);
            match (col, value, l.filter_where(filter)) {
                (Some(_), Some(_), Some(w)) => format!("SELECT name, path, artist FROM MEDIA_TABLE WHERE {w} ORDER BY {o}"),
                _ => format!("SELECT name, path, artist FROM MEDIA_TABLE ORDER BY {o}"),
            }
        }
        List::Albums => format!(
            "SELECT {ALBUM_GROUP_VALUE}, {}, NULL FROM ALBUM_GROUP_TABLE g WHERE album <> '' ORDER BY {}",
            album_group_first("m.path"),
            if list_uses_sortkey(kind) { "sortkey" } else { "album COLLATE listorder" }
        ),
        List::Artists | List::AlbumArtists | List::Genres => {
            let (t, c) = SOURCES[kind as usize];
            if list_uses_sortkey(kind) {
                format!("SELECT {c}, NULL, NULL FROM {t} WHERE {c} <> '' ORDER BY sortkey")
            } else {
                format!("SELECT {c}, NULL, NULL FROM {t} WHERE {c} <> '' ORDER BY {c} COLLATE listorder")
            }
        }
        _ => return 0,
    };
    let mut count = 0;
    if let Some(mut s) = l.prepare(&sql) {
        if let (Some(_), Some(v), List::Tracks) = (col, value, kind) {
            s.bind_text(1, v);
        }
        while s.step() == Step::Row {
            let row = Row { name: s.text_or_empty(0), path: s.text(1), artist: s.text(2) };
            if !cb(&row) {
                break;
            }
            count += 1;
        }
    };
    count
}

pub fn for_each(kind: List, filter: Filter, value: Option<&str>, cb: impl FnMut(&Row) -> bool) -> usize {
    for_each_ordered(kind, filter, value, Order::Default, cb)
}

/// The LIKE pattern of a search: folded, wildcards around, LIKE's own
/// escaped. None for a query that folds to nothing.
pub fn search_pattern(query: &str) -> Option<String> {
    let folded = collate::fold_text(&query.chars().take(255).collect::<String>());
    if folded.is_empty() {
        return None;
    }
    let mut out = String::from("%");
    for c in folded.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    Some(out)
}

/// The ordered query behind a list; "" when it cannot be built.
fn list_sql(l: &Lib, select: &str, kind: List, filter: Filter, value: Option<&str>, order: Order) -> String {
    let col = filter_column(filter);
    let keyed = list_uses_sortkey(kind);
    if filter == Filter::Search {
        return String::new(); // Index::open turns a search into a matching list
    }
    match kind {
        List::Favourites => return format!("SELECT {select} FROM FAVOURITES ORDER BY added_at, rowid"),
        List::MostPlayed => return format!("SELECT {select} FROM PLAY_COUNTS WHERE {PLAYS_IN_INDEX} ORDER BY {PLAYS_ORDER}"),
        List::Playlist => {
            return value.and_then(playlist_table).map_or(String::new(), |q| format!("SELECT {select} FROM {q} p WHERE {PLAYLIST_SHOWN} ORDER BY p.idx"));
        }
        _ => {}
    }
    let by_name = if keyed { "sortkey" } else { "name COLLATE listorder" };
    let album_name = if keyed { "sortkey" } else { "album COLLATE listorder" };
    if kind == List::Tracks {
        let o = track_order_sql(order, col.is_some() && value.is_some() && filter == Filter::Album, by_name);
        return match (col, value, l.filter_where(filter)) {
            (Some(_), Some(_), Some(w)) => format!("SELECT {select} FROM MEDIA_TABLE WHERE {w} ORDER BY {o}"),
            _ => format!("SELECT {select} FROM MEDIA_TABLE ORDER BY {o}"),
        };
    }
    if kind == List::Years {
        let years = format!("SELECT g.rowid AS rid, {ALBUM_GROUP_YEAR} AS y FROM ALBUM_GROUP_TABLE g WHERE g.album <> ''");
        return if select.starts_with("COUNT(") {
            format!("SELECT COUNT(DISTINCT y) FROM ({years}) WHERE y IS NOT NULL")
        } else {
            format!("SELECT MIN(rid), y FROM ({years}) WHERE y IS NOT NULL GROUP BY y ORDER BY y DESC")
        };
    }
    if kind == List::Albums && filter == Filter::Year && value.is_some() {
        return format!("SELECT {select} FROM ALBUM_GROUP_TABLE g WHERE album <> '' AND {ALBUM_GROUP_YEAR} = CAST(?1 AS INTEGER) ORDER BY {album_name}");
    }
    if kind == List::Albums && col.is_some() && value.is_some() && matches!(filter, Filter::Artist | Filter::AlbumArtist | Filter::Genre) {
        let w = l.filter_where(filter).unwrap_or_default();
        return format!("SELECT {select} FROM ALBUM_GROUP_TABLE WHERE album <> '' AND (album, album_key) IN (SELECT album, album_key FROM MEDIA_TABLE WHERE {w}) ORDER BY {album_name}");
    }
    if order == Order::Added && kind == List::Albums {
        return format!("SELECT {select} FROM ALBUM_GROUP_TABLE g WHERE album <> '' ORDER BY {ALBUM_GROUP_NEWEST}, {album_name}");
    }
    if matches!(order, Order::Year | Order::YearDesc) && kind == List::Albums {
        let y = if order == Order::Year { year_key_up(ALBUM_GROUP_YEAR) } else { year_key_down(ALBUM_GROUP_YEAR) };
        return format!("SELECT {select} FROM ALBUM_GROUP_TABLE g WHERE album <> '' ORDER BY {y}, {album_name}");
    }
    if order == Order::Added && matches!(kind, List::Artists | List::AlbumArtists) {
        let (t, c) = if kind == List::Artists { ("ARTIST_TABLE", "artist") } else { ("ALBUM_ARTIST_TABLE", "album_artist") };
        let by = if keyed { "sortkey".to_string() } else { format!("{c} COLLATE listorder") };
        let linked = match kind {
            List::Artists if l.artist_links => " OR m.path IN (SELECT l.path FROM ARTIST_LINK l WHERE l.artist = ARTIST_TABLE.artist)",
            List::AlbumArtists if l.album_artist_links => " OR m.path IN (SELECT l.path FROM ALBUM_ARTIST_LINK l WHERE l.album_artist = ALBUM_ARTIST_TABLE.album_artist)",
            _ => "",
        };
        return format!("SELECT {select} FROM {t} WHERE {c} <> '' ORDER BY (SELECT MAX(m.ctime) FROM MEDIA_TABLE m WHERE m.{c} = {t}.{c}{linked}), {by}");
    }
    let src = [("MEDIA_TABLE", "name"), ("ALBUM_GROUP_TABLE", "album"), ("ARTIST_TABLE", "artist"), ("ALBUM_ARTIST_TABLE", "album_artist"), ("GENRE_TABLE", "genre")];
    let Some(&(t, c)) = src.get(kind as usize) else { return String::new() };
    if keyed {
        format!("SELECT {select} FROM {t} WHERE {c} <> '' ORDER BY sortkey")
    } else {
        format!("SELECT {select} FROM {t} WHERE {c} <> '' ORDER BY {c} COLLATE listorder")
    }
}

/// One row by row id.
fn row_by_id_sql(kind: List, value: &str) -> Option<String> {
    Some(match kind {
        List::Playlist => format!("SELECT {PLAYLIST_TITLE}, p.path, {PLAYLIST_ARTIST} FROM {} p WHERE p.rowid=?", playlist_table(value)?),
        List::Tracks => "SELECT name, path, artist FROM MEDIA_TABLE WHERE rowid=?".into(),
        List::Albums => format!("SELECT {ALBUM_GROUP_VALUE}, {}, {} FROM ALBUM_GROUP_TABLE g WHERE rowid=?", album_group_first("m.path"), album_group_first("COALESCE(NULLIF(m.album_artist,''), m.artist)")),
        List::Artists => "SELECT artist, NULL, NULL FROM ARTIST_TABLE WHERE rowid=?".into(),
        List::AlbumArtists => "SELECT album_artist, NULL, NULL FROM ALBUM_ARTIST_TABLE WHERE rowid=?".into(),
        List::Genres => "SELECT genre, NULL, NULL FROM GENRE_TABLE WHERE rowid=?".into(),
        List::Years => format!("SELECT {ALBUM_GROUP_YEAR}, NULL, NULL FROM ALBUM_GROUP_TABLE g WHERE rowid=?"),
        List::Favourites => format!("SELECT {FAV_NAME}, path, {FAV_ARTIST} FROM FAVOURITES WHERE rowid=?"),
        List::MostPlayed => format!("SELECT {PLAYS_NAME}, path, {PLAYS_ARTIST} FROM PLAY_COUNTS WHERE rowid=?"),
    })
}

fn name_column(kind: List) -> &'static str {
    match kind {
        List::Albums => "album",
        List::Playlist => "title",
        List::Artists => "artist",
        List::AlbumArtists => "album_artist",
        List::Genres => "genre",
        List::MostPlayed => "path",
        _ => "name",
    }
}

/// What a handle was built from, to build it again after a reboot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexSpec {
    pub kind: List,
    pub filter: Filter,
    pub order: Order,
    pub desc: bool,
    pub value: String,
    /// A filter typed over the list ("" for none), matched as textmatch
    /// matches.
    pub query: String,
}

/// The name a row is matched by when a list is filtered.
fn match_expr(kind: List) -> &'static str {
    match kind {
        List::Albums => "album",
        List::Artists => "artist",
        List::AlbumArtists => "album_artist",
        List::Genres => "genre",
        List::Favourites => FAV_NAME,
        List::MostPlayed => PLAYS_NAME,
        List::Playlist => PLAYLIST_TITLE,
        List::Years => "y",
        List::Tracks => "name",
    }
}

/// A list as row ids: four bytes a row, read back a window at a time.
#[derive(Clone, Debug)]
pub struct Index {
    pub spec: IndexSpec,
    domain: Gen,
    generation: u32,
    rows: Vec<i32>,
    buckets: [i32; INDEX_BUCKETS],
    buckets_valid: bool,
}

impl Index {
    /// The same list for_each_ordered would stream; `desc` reads it from the
    /// other end. None when it cannot be built.
    pub fn open(kind: List, filter: Filter, value: Option<&str>, order: Order, desc: bool) -> Option<Index> {
        if filter == Filter::Search {
            // The whole list of a kind, narrowed by the query.
            let text = value.unwrap_or("");
            let q = Query::new(text);
            if q.is_empty() {
                return None;
            }
            let (mut ix, _) = Self::open_staged(kind, Filter::None, None, order, desc, &q)?;
            ix.spec.filter = Filter::Search;
            ix.spec.value = text.chars().take(textmatch::QUERY_MAX).collect();
            return Some(ix);
        }
        Self::build(kind, filter, value, order, desc, None)
    }

    /// The list open() builds, holding only the rows whose name matches
    /// `query` at the first stage that matches any; with the stage. An empty
    /// query is the whole list, and no stage.
    pub fn open_matching(kind: List, filter: Filter, value: Option<&str>, order: Order, desc: bool, query: &str) -> Option<(Index, Option<Stage>)> {
        let q = Query::new(query);
        if q.is_empty() || filter == Filter::Search {
            return Self::open(kind, filter, value, order, desc).map(|ix| (ix, None));
        }
        let (mut ix, stage) = Self::open_staged(kind, filter, value, order, desc, &q)?;
        ix.spec.query = query.chars().take(textmatch::QUERY_MAX).collect();
        Some((ix, Some(stage)))
    }

    /// Stage after stage until one holds a row; the last when none does.
    fn open_staged(kind: List, filter: Filter, value: Option<&str>, order: Order, desc: bool, q: &Query) -> Option<(Index, Stage)> {
        let mut last = None;
        for &stage in q.stages() {
            let ix = Self::build(kind, filter, value, order, desc, Some((q, stage)))?;
            if ix.count() > 0 {
                return Some((ix, stage));
            }
            last = Some((ix, stage));
        }
        last
    }

    fn build(kind: List, filter: Filter, value: Option<&str>, order: Order, desc: bool, matching: Option<(&Query, Stage)>) -> Option<Index> {
        let spec = IndexSpec { kind, filter, order, desc, value: value.unwrap_or("").chars().take(255).collect(), query: String::new() };
        let col = filter_column(filter);
        let bound = col.is_some() && value.is_some() && (kind == List::Tracks || (kind == List::Albums && matches!(filter, Filter::Artist | Filter::AlbumArtist | Filter::Genre | Filter::Year)));
        let bind_value = value.map(str::to_string);
        let keyed = list_uses_sortkey(kind);
        let l = lib();
        l.db.as_ref()?;
        let rows_select = format!("rowid, {}", if keyed { "sortkey" } else { name_column(kind) });
        let mut count_sql = list_sql(&l, "COUNT(*)", kind, filter, value, order);
        let mut rows_sql = list_sql(&l, &rows_select, kind, filter, value, order);
        if rows_sql.is_empty() {
            return None;
        }
        // A filtered list: the same rows in the same order, the ones whose
        // name matches; its patterns bound from ?2, after the list's value.
        let patterns = matching.map(|(q, stage)| q.like_patterns(stage)).unwrap_or_default();
        if let Some((_, stage)) = matching {
            let (inner, field) = if kind == List::Years {
                (rows_sql, "y")
            } else {
                (list_sql(&l, &format!("{rows_select}, {} AS mfield", match_expr(kind)), kind, filter, value, order), "mfield")
            };
            rows_sql = format!("SELECT * FROM ({inner}) WHERE {}", textmatch::sql_condition(stage, patterns.len(), field, 2));
            count_sql.clear();
        }
        // COUNT(*) has no business sorting.
        if let Some(o) = count_sql.find(" ORDER BY ") {
            count_sql.truncate(o);
        }
        let domain = domain_of(kind);
        let generation = l.generation[domain as usize];
        l.exec("PRAGMA cache_size=-2048");
        let started = Instant::now();
        let bind = |s: &mut Stmt| {
            if bound {
                if let Some(v) = &bind_value {
                    s.bind_text(1, v);
                }
            }
            for (k, p) in patterns.iter().enumerate() {
                s.bind_text(2 + k as i32, p);
            }
        };
        // A filtered list is not counted first: it is read to its end.
        let mut expected = if matching.is_some() { usize::MAX } else { 0 };
        if let Some(mut s) = (!count_sql.is_empty()).then(|| l.prepare(&count_sql)).flatten() {
            bind(&mut s);
            if s.step() == Step::Row {
                expected = s.int(0).max(0) as usize;
            }
        };
        let mut rows = Vec::with_capacity(if matching.is_some() { 0 } else { expected });
        let mut buckets = [0i32; INDEX_BUCKETS];
        if expected > 0 {
            if let Some(mut s) = l.prepare(&rows_sql) {
                bind(&mut s);
                while rows.len() < expected && s.step() == Step::Row {
                    rows.push(s.i64(0) as i32);
                    let second = s.text_or_empty(1);
                    let letter = if keyed { collate::index_letter_of_key(&second) } else { collate::index_letter(&second) };
                    buckets[collate::index_slot(letter)] += 1;
                }
            };
        }
        // Counts say where each letter begins only in a list ordered by name.
        let by_name = !matches!(kind, List::Favourites | List::Playlist | List::Years | List::MostPlayed) && order == Order::Default && !(kind == List::Tracks && filter == Filter::Album);
        l.exec("PRAGMA cache_size=-256");
        drop(l);
        let elapsed = started.elapsed().as_millis();
        if elapsed > 250 {
            crate::log_err!("library: list of {} rows built in {elapsed} ms", rows.len());
        }
        let buckets_valid = by_name && !rows.is_empty();
        Some(Index { spec, domain, generation, rows, buckets, buckets_valid })
    }

    pub fn count(&self) -> usize {
        self.rows.len()
    }

    /// The rows may no longer be the ones it was built over.
    pub fn stale(&self) -> bool {
        self.generation != lib().generation[self.domain as usize]
    }

    /// Rows per A-Z bucket, when they describe this list.
    pub fn buckets(&self) -> Option<[i32; INDEX_BUCKETS]> {
        self.buckets_valid.then_some(self.buckets)
    }

    fn slot(&self, i: usize) -> usize {
        if self.spec.desc {
            self.rows.len() - 1 - i
        } else {
            i
        }
    }

    /// `count` rows from `offset`; a row gone meanwhile comes as a blank. None
    /// on a stale handle.
    pub fn window(&self, offset: usize, count: usize) -> Vec<Row> {
        if offset >= self.rows.len() || count == 0 {
            return Vec::new();
        }
        let count = count.min(self.rows.len() - offset);
        let Some(sql) = row_by_id_sql(self.spec.kind, &self.spec.value) else { return Vec::new() };
        let l = lib();
        if self.generation != l.generation[self.domain as usize] {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(count);
        if let Some(mut s) = l.prepare(&sql) {
            for i in 0..count {
                s.reset();
                s.bind_i64(1, self.rows[self.slot(offset + i)] as i64);
                if s.step() != Step::Row {
                    out.push(Row::default());
                    continue;
                }
                out.push(Row { name: s.text_or_empty(0), path: s.text(1), artist: s.text(2) });
            }
        };
        out
    }

    fn position_of_row(&self, rowid: i64) -> Option<usize> {
        let p = self.rows.iter().position(|&r| r as i64 == rowid)?;
        Some(if self.spec.desc { self.rows.len() - 1 - p } else { p })
    }

    /// Where a track sits, by path.
    pub fn find_path(&self, path: &str) -> Option<usize> {
        if path.is_empty() || self.spec.kind == List::Albums {
            return None;
        }
        let sql = match self.spec.kind {
            List::Playlist => format!("SELECT p.rowid FROM {} p WHERE p.path = ? AND {PLAYLIST_SHOWN}", playlist_table(&self.spec.value)?),
            List::Favourites => "SELECT rowid FROM FAVOURITES WHERE path = ?".into(),
            List::MostPlayed => "SELECT rowid FROM PLAY_COUNTS WHERE path = ?".into(),
            _ => "SELECT rowid FROM MEDIA_TABLE WHERE path = ?".into(),
        };
        let rowid = {
            let l = lib();
            if self.generation != l.generation[self.domain as usize] {
                return None;
            }
            let mut s = l.prepare(&sql)?;
            s.bind_text(1, path);
            (s.step() == Step::Row).then(|| s.i64(0))?
        };
        self.position_of_row(rowid)
    }

    /// Where a name list's row sits; an album value with its key finds that
    /// record, a name alone the first of the name.
    pub fn find_name(&self, name: &str) -> Option<usize> {
        if name.is_empty() {
            return None;
        }
        let (sql, n, key) = match self.spec.kind {
            List::Albums => {
                let key = name.split_once(ALBUM_KEY_SEP).map(|x| x.1);
                (if key.is_some() { "SELECT rowid FROM ALBUM_GROUP_TABLE WHERE album = ?1 AND album_key = ?2" } else { "SELECT rowid FROM ALBUM_GROUP_TABLE WHERE album = ?1 ORDER BY rowid" }, album_title(name), key)
            }
            List::Artists => ("SELECT rowid FROM ARTIST_TABLE WHERE artist = ?1", name, None),
            List::AlbumArtists => ("SELECT rowid FROM ALBUM_ARTIST_TABLE WHERE album_artist = ?1", name, None),
            List::Genres => ("SELECT rowid FROM GENRE_TABLE WHERE genre = ?1", name, None),
            _ => return None,
        };
        let rowid = {
            let l = lib();
            if self.generation != l.generation[self.domain as usize] {
                return None;
            }
            let mut s = l.prepare(sql)?;
            s.bind_text(1, n);
            if let Some(k) = key {
                s.bind_text(2, k);
            }
            (s.step() == Step::Row).then(|| s.i64(0))?
        };
        self.position_of_row(rowid)
    }
}

// ---------------------------------------------------------------------------
// search
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchType {
    Track,
    Album,
    Artist,
}

/// Names LIKE %query% across tracks, albums (with their first track as the
/// path, for the artwork) and artists, capped per category.
pub fn search(query: &str, per_category: usize, mut cb: impl FnMut(SearchType, &str, Option<&str>)) -> usize {
    let Some(like) = search_pattern(query) else { return 0 };
    let queries = [
        (SearchType::Track, "SELECT name, path FROM MEDIA_TABLE WHERE foldcase(name) LIKE ? ESCAPE '\\' ORDER BY name LIMIT ?".to_string()),
        (SearchType::Album, format!("SELECT {ALBUM_GROUP_VALUE}, {} FROM ALBUM_GROUP_TABLE g WHERE foldcase(album) LIKE ? ESCAPE '\\' ORDER BY album LIMIT ?", album_group_first("m.path"))),
        (SearchType::Artist, "SELECT artist, NULL FROM ARTIST_TABLE WHERE foldcase(artist) LIKE ? ESCAPE '\\' ORDER BY artist LIMIT ?".to_string()),
    ];
    let mut total = 0;
    let l = lib();
    for (ty, sql) in queries {
        let Some(mut s) = l.prepare(&sql) else { continue };
        s.bind_text(1, &like).bind_int(2, per_category as i32);
        while s.step() == Step::Row {
            let name = s.text_or_empty(0);
            if ty != SearchType::Track && name.is_empty() {
                continue;
            }
            let path = s.text(1).or_else(|| (ty != SearchType::Artist).then(String::new));
            cb(ty, &name, path.as_deref());
            total += 1;
        }
    }
    total
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::core::config;

    /// One test for the whole module: the index is global state.
    pub(crate) fn with_index(f: impl FnOnce(&str)) {
        static ONE: Mutex<()> = Mutex::new(());
        let _g = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("sonix-lib-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("library.db").to_string_lossy().into_owned();
        assert!(open(&db));
        f(&dir.to_string_lossy());
        close();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn lists_handles_favourites() {
        with_index(|_| {
            {
                let l = lib();
                for (i, (name, album, artist, year)) in [("Song B", "Hits", "Ann", 2001), ("song a", "Hits", "Ann", 2003), ("The Zoo", "Other", "Bob", 0)].iter().enumerate() {
                    let path = format!("/m/{i}.flac");
                    let mut s = l.prepare("INSERT INTO MEDIA_TABLE(id,path,name,album,artist,genre,year,dis_id,disc,album_artist,sortkey,album_key,format,sample_rate,bit,ctime) VALUES(?,?,?,?,?,'Rock',?,?,1,'',?,albumkey('',?2),2,96000,24,?1)").unwrap();
                    s.bind_int(1, i as i32).bind_text(2, &path).bind_text(3, name).bind_text(4, album).bind_text(5, artist).bind_int(6, *year).bind_int(7, 3 - i as i32).bind_text(8, &sort_key(name));
                    assert_eq!(s.step(), Step::Done);
                }
                l.exec("INSERT INTO ALBUM_GROUP_TABLE SELECT DISTINCT album, album_key, sortkey(album) FROM MEDIA_TABLE");
                l.exec("INSERT INTO ARTIST_TABLE(artist, sortkey) SELECT DISTINCT artist, sortkey(artist) FROM MEDIA_TABLE");
            }
            assert_eq!(track_count(), 3);
            let ix = Index::open(List::Tracks, Filter::None, None, Order::Default, false).unwrap();
            let names: Vec<String> = ix.window(0, 10).into_iter().map(|r| r.name).collect();
            assert_eq!(names, vec!["song a", "Song B", "The Zoo"]);
            let b = ix.buckets().unwrap();
            assert_eq!((b[index_slot('S')], b[index_slot('Z')]), (2, 1));
            assert_eq!(ix.find_path("/m/2.flac"), Some(2));
            let albums = Index::open(List::Albums, Filter::None, None, Order::Default, true).unwrap();
            let first = albums.window(0, 1).remove(0);
            assert_eq!(album_title(&first.name), "Other");
            assert_eq!(albums.find_name("Hits"), Some(1));
            let hits = Index::open(List::Tracks, Filter::Album, Some(&format!("Hits{ALBUM_KEY_SEP}{}", collate::album_key(Some(""), "/m/0.flac"))), Order::Default, false).unwrap();
            assert_eq!(hits.window(0, 5).iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), vec!["song a", "Song B"]);
            let years = Index::open(List::Years, Filter::None, None, Order::Default, false).unwrap();
            assert_eq!(years.window(0, 5).iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), vec!["2003"]);
            let found = Index::open(List::Tracks, Filter::Search, Some("SONG"), Order::Default, false).unwrap();
            assert_eq!(found.count(), 2);
            // Filtering: three stages, case folded, nothing typed is the list.
            let m = |q: &str| {
                let (ix, st) = Index::open_matching(List::Tracks, Filter::None, None, Order::Default, false, q).unwrap();
                (ix.window(0, 10).into_iter().map(|r| r.name).collect::<Vec<_>>(), st)
            };
            assert_eq!(m("SONG b"), (vec!["Song B".to_string()], Some(Stage::Ordered)));
            assert_eq!(m("b song"), (vec!["Song B".to_string()], Some(Stage::All)));
            assert_eq!(m("zoo a"), (vec!["song a".to_string(), "The Zoo".to_string()], Some(Stage::Any)));
            assert_eq!(m("").0.len(), 3);
            assert_eq!(m("").1, None);
            assert_eq!(m("nothing here").0.len(), 0);
            let (in_album, _) = Index::open_matching(List::Tracks, Filter::Album, Some(&format!("Hits{ALBUM_KEY_SEP}{}", collate::album_key(Some(""), "/m/0.flac"))), Order::Default, false, "b").unwrap();
            assert_eq!(in_album.count(), 1);
            assert_eq!(in_album.spec.query, "b");
            let (y, _) = Index::open_matching(List::Years, Filter::None, None, Order::Default, false, "2003").unwrap();
            assert_eq!(y.count(), 1);
            let (artists, st) = Index::open_matching(List::Artists, Filter::None, None, Order::Default, false, "bo").unwrap();
            assert_eq!((artists.count(), st), (1, Some(Stage::All)));
            assert!(Index::open(List::Tracks, Filter::Search, Some("zoo"), Order::Default, false).unwrap().count() == 1);
            assert_eq!(album_info("Hits").map(|a| a.year), Some(2003));
            assert_eq!(track_quality("/m/0.flac").0, Quality::Hifi);
            assert!(fav_toggle("/m/1.flac", "x", "y") && fav_contains("/m/1.flac"));
            assert!(ix.stale() == false);
            note_play("/m/1.flac");
            note_play("/nowhere");
            history_add("/m/1.flac", "song a", "Ann", 5);
            assert_eq!(history_revision(), 1);
            assert_eq!(history_entry(1), Some(("/m/1.flac".into(), "song a".into())));
            let mut n = 0;
            match_basenames(&["1.FLAC".into(), "zz".into()], |slot, p| {
                assert_eq!((slot, p), (0, "/m/1.flac"));
                n += 1;
            });
            assert_eq!(n, 1);
            let mut s = Vec::new();
            search("zoo", 5, |t, name, _| s.push((t, name.to_string())));
            assert_eq!(s, vec![(SearchType::Track, "The Zoo".into())]);
        });
    }

    fn wav(path: &std::path::Path) {
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&40u32.to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        for v in [1u16, 2] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(&44100u32.to_le_bytes());
        b.extend_from_slice(&176400u32.to_le_bytes());
        for v in [4u16, 16] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(b"data");
        b.extend_from_slice(&4u32.to_le_bytes());
        b.extend_from_slice(&[0; 4]);
        std::fs::write(path, b).unwrap();
    }

    fn wait_scan() {
        for _ in 0..500 {
            if !scan::running() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("scan did not finish");
    }

    #[test]
    fn scan_detect_changes_playlists_queue() {
        with_index(|dir| {
            let root = format!("{dir}/card");
            for d in ["A", "B/Deep", "Audiobooks", "__MACOSX", "Sync/Music/X", "Sync/Audiobooks/Y", "Sync/Podcasts/Z"] {
                std::fs::create_dir_all(format!("{root}/{d}")).unwrap();
            }
            for f in ["A/One.wav", "A/Two.wav", "B/Deep/Three.wav", "Audiobooks/Book.wav", "__MACOSX/Junk.wav", "A/._One.wav", "Sync/Music/X/S [p-i].wav", "Sync/Audiobooks/Y/B.wav", "Sync/Podcasts/Z/E.wav"] {
                wav(std::path::Path::new(&format!("{root}/{f}")));
            }
            assert!(scan::scan_start(&root));
            wait_scan();
            // The sync's music counts; its books and episodes do not.
            assert_eq!(track_count(), 4);
            assert_eq!(scan::found(), 4);
            assert_eq!(track_title(&format!("{root}/A/One.wav")).as_deref(), Some("One"));
            assert_eq!(track_quality(&format!("{root}/A/One.wav")).1, 44100);
            assert!(scan::organized_as_set());

            // playlists
            assert!(playlists::create("Mix") && !playlists::create("Mix"));
            for n in ["One", "Two", "Three"] {
                let p = match n {
                    "Three" => format!("{root}/B/Deep/Three.wav"),
                    _ => format!("{root}/A/{n}.wav"),
                };
                assert!(playlists::append("Mix", &playlists::Row { path: p, title: n.into(), present: true, ..Default::default() }));
            }
            assert!(playlists::move_entry("Mix", 0, 2));
            let order: Vec<String> = playlists::rows("Mix").into_iter().map(|r| r.title).collect();
            assert_eq!(order, vec!["Two", "Three", "One"]);
            assert_eq!(playlists::remove_positions("Mix", &[0]), 1);
            assert!(playlists::rename("Mix", "Best") && playlists::names() == vec!["Best".to_string()]);

            // queue and state
            state::queue_save(&["/a".into(), "/b".into()], 1, true);
            assert_eq!(state::queue_load(), (vec!["/a".to_string(), "/b".to_string()], 1, true));
            let spec = IndexSpec { kind: List::Albums, filter: Filter::Artist, order: Order::Year, desc: true, value: "Ann".into(), query: String::new() };
            state::queue_save_query(Some(&spec), 7, &[("/x".into(), 3)]);
            assert_eq!(state::queue_load_query(), Some((spec.clone(), 7)));
            assert_eq!(state::queue_load_extra(), vec![("/x".to_string(), 3)]);
            // A filtered list keeps its query.
            let filtered = IndexSpec { query: "one two".into(), ..spec };
            state::queue_save_query(Some(&filtered), 2, &[]);
            assert_eq!(state::queue_load_query(), Some((filtered, 2)));
            state::playback_state_save("/p", 12.5);
            assert_eq!(state::playback_state_load(), Some(("/p".into(), 12.5)));
            state::playlist_count_save("/l.m3u", 1, 2, 9);
            assert_eq!(state::playlist_count_get("/l.m3u", 1, 2), Some(9));
            assert!(state::playlist_count_is_verified("/l.m3u", 1, 2));

            // Detect changes: one gone, one new, a folder gone.
            std::fs::remove_file(format!("{root}/A/Two.wav")).unwrap();
            std::fs::remove_dir_all(format!("{root}/B")).unwrap();
            wav(std::path::Path::new(&format!("{root}/A/Four.wav")));
            wav(std::path::Path::new(&format!("{root}/Sync/Audiobooks/Y/C.wav")));
            config::main().set_bool("library", "detect_changes", true);
            assert!(scan::card_returned(&root));
            wait_scan();
            config::main().set("library", "detect_changes", "");
            assert_eq!(track_count(), 3);
            assert!(track_title(&format!("{root}/A/Four.wav")).is_some());
            assert!(track_title(&format!("{root}/B/Deep/Three.wav")).is_none());
            // The playlist's entry of a file gone is hidden.
            assert_eq!(playlists::count("Best"), 1);

            assert_eq!(scan::forget_deleted(&[format!("{root}/A/One.wav")]), 0);
            std::fs::remove_file(format!("{root}/A/One.wav")).unwrap();
            assert_eq!(scan::forget_deleted(&[format!("{root}/A/One.wav")]), 1);
            assert_eq!(track_count(), 2);
        });
    }
}
