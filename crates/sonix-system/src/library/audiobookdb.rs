//! `audiobookdb.c`: the index of the books in the Audiobooks folder, a small
//! SQLite database apart from the music library.
//!
//! A book is a single file (an .m4b, or an .mp3/.opus/.ogg/.flac with
//! chapter marks, or a loose file whose album no neighbour shares) or a
//! folder: two or more loose files of one folder with one album tag, its
//! "CD 1"/"Disc 2" subfolders counting as its own. A row per book, keyed by
//! the file, the folder, or for one of several folder books in one folder
//! "<folder>/\x1f<album>". Author and series come from the tags, else from
//! the folders above: Audiobooks/Author/Series/...

use super::library::collate;
use super::textmatch::{self, Query, Stage};
use crate::core::utils::{has_extension, FileIdentity};
use crate::db::{Db, Step};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering::SeqCst};
use std::sync::{Condvar, Mutex, MutexGuard};

pub const FOLDER: &str = super::library::scan::AUDIOBOOKS_FOLDER;
const SCAN_MAX_DEPTH: i32 = 12;
const SCAN_COMMIT_EVERY: i32 = 50;
const SCAN_MAX_ENTRIES: usize = 4096;
/// user_version of an index whose rows carry authors, series, folder books
/// of any format and summaries.
const SCHEMA_VERSION: i32 = 4;
const BOOKMARKS_PER_BOOK: i64 = 64;
const BOOKMARK_MERGE_SECONDS: f64 = 2.0;

struct State {
    db: Option<Db>,
    /// Bumped whenever row ids may have moved.
    generation: u32,
    outdated: bool,
    file: String,
    identity: FileIdentity,
    /// The last position write, so an older one does not land after it.
    written_seq: u64,
    written_book: String,
}

static ST: Mutex<State> = Mutex::new(State { db: None, generation: 1, outdated: false, file: String::new(), identity: FileIdentity { exists: false, dev: 0, ino: 0 }, written_seq: 0, written_book: String::new() });
/// Which card the handle is on: a queued write for another card is dropped.
static CARD_EPOCH: AtomicU32 = AtomicU32::new(0);

static SCAN_RUNNING: AtomicBool = AtomicBool::new(false);
static SCAN_CANCEL: AtomicBool = AtomicBool::new(false);
static SCAN_FOUND: AtomicI32 = AtomicI32::new(0);

fn st() -> MutexGuard<'static, State> {
    ST.lock().unwrap_or_else(|e| e.into_inner())
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

impl State {
    fn exec(&self, sql: &str) -> bool {
        let Some(db) = &self.db else { return false };
        match db.exec(sql) {
            Ok(()) => true,
            Err(e) => {
                crate::log_err!("audiobooks: {e}");
                false
            }
        }
    }

    fn exec_quiet(&self, sql: &str) -> bool {
        self.db.as_ref().is_some_and(|d| d.exec(sql).is_ok())
    }

    fn int(&self, sql: &str) -> i64 {
        let Some(mut s) = self.db.as_ref().and_then(|d| d.prepare(sql)) else { return 0 };
        if s.step() == Step::Row {
            s.i64(0)
        } else {
            0
        }
    }

    fn bump(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }
}

pub fn revision() -> u32 {
    st().generation
}

/// Opens (creating if needed) the index; again is harmless.
pub fn open(db_path: &str) -> bool {
    let mut s = st();
    if s.db.is_some() {
        return true;
    }
    if db_path.is_empty() {
        return false;
    }
    let db = match Db::open(db_path) {
        Ok(d) => d,
        Err(e) => {
            crate::log_err!("audiobooks: cannot open {db_path}: {e}");
            return false;
        }
    };
    db.create_collation("listorder", collate::compare);
    db.create_function("foldcase", 1, textmatch::sql_foldcase);
    s.db = Some(db);
    s.exec("PRAGMA synchronous=NORMAL");
    s.exec("PRAGMA journal_mode=TRUNCATE");
    s.exec("PRAGMA cache_size=-128");
    s.exec("CREATE TABLE IF NOT EXISTS AUDIOBOOK_TABLE(path TEXT PRIMARY KEY, name TEXT COLLATE NOCASE, size INT, mtime INT,last_played INT DEFAULT 0, resume_file TEXT, resume_pos REAL,author TEXT DEFAULT '', series TEXT DEFAULT '', series_part REAL, added INT DEFAULT 0,folder INT DEFAULT 0, summary TEXT)");
    for c in ["resume_file TEXT", "resume_pos REAL", "author TEXT DEFAULT ''", "series TEXT DEFAULT ''", "series_part REAL", "added INT DEFAULT 0", "folder INT DEFAULT 0", "summary TEXT"] {
        s.exec_quiet(&format!("ALTER TABLE AUDIOBOOK_TABLE ADD COLUMN {c}"));
    }
    s.exec("CREATE TABLE IF NOT EXISTS AUDIOBOOK_PARTS(path TEXT PRIMARY KEY, book TEXT, idx INT, title TEXT)");
    s.exec("CREATE INDEX IF NOT EXISTS AUDIOBOOK_PARTS_BOOK ON AUDIOBOOK_PARTS(book, idx)");
    // Not a column: a rescan wipes AUDIOBOOK_TABLE, and having read a book is
    // not something a rescan may forget. Bookmarks likewise.
    s.exec("CREATE TABLE IF NOT EXISTS AUDIOBOOK_FINISHED(path TEXT PRIMARY KEY, finished_at INT DEFAULT 0)");
    s.exec("CREATE TABLE IF NOT EXISTS AUDIOBOOK_BOOKMARKS(id INTEGER PRIMARY KEY, book TEXT, file TEXT, pos REAL, label TEXT DEFAULT '', created INT DEFAULT 0)");
    s.exec("CREATE INDEX IF NOT EXISTS AUDIOBOOK_BOOKMARKS_BOOK ON AUDIOBOOK_BOOKMARKS(book)");
    let books = s.int("SELECT COUNT(*) FROM AUDIOBOOK_TABLE");
    s.outdated = books > 0 && s.int("PRAGMA user_version") < SCHEMA_VERSION as i64;
    s.bump();
    CARD_EPOCH.fetch_add(1, SeqCst);
    s.file = db_path.to_string();
    s.identity = FileIdentity::read(db_path);
    crate::log_info!("audiobooks: {db_path} open, {books} books indexed{}", if s.outdated { " (an older scan)" } else { "" });
    true
}

/// Waits for a scan, writes the position still queued, then closes.
pub fn close() {
    scan_stop();
    for _ in 0..400 {
        if !scan_running() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    position_queue_drain();
    let mut s = st();
    CARD_EPOCH.fetch_add(1, SeqCst);
    s.db = None;
    s.outdated = false;
}

/// Reopens when the file was deleted or replaced under the handle.
pub fn reopen_if_replaced() -> bool {
    let path = {
        let s = st();
        if s.db.is_none() || s.file.is_empty() || !s.identity.changed(&s.file) {
            return false;
        }
        s.file.clone()
    };
    crate::log_info!("audiobooks: {path} was deleted or replaced; opening it again");
    close();
    if let Some(dir) = std::path::Path::new(&path).parent() {
        let _ = std::fs::create_dir(dir);
    }
    open(&path);
    true
}

pub fn needs_rescan() -> bool {
    let s = st();
    s.db.is_some() && s.outdated && !scan_running()
}

pub fn count() -> i64 {
    st().int("SELECT COUNT(*) FROM AUDIOBOOK_TABLE")
}

// ---------------------------------------------------------------------------
// list handles
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListKind {
    All,
    /// Heard to the end.
    Finished,
    /// Started and not back at their beginning.
    Continue,
    /// The books of one author; "" is the books with none.
    Author,
    Series,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListOrder {
    Name,
    /// By when the book landed; on the finished list, when it was finished.
    Added,
    Played,
    /// The place in the series, then the title.
    Series,
}

fn order_clause(order: ListOrder, desc: bool, when: &str) -> String {
    let dir = if desc { "DESC" } else { "ASC" };
    match order {
        ListOrder::Added => format!("{when} {dir}, t.name COLLATE listorder"),
        ListOrder::Played => format!("t.last_played {dir}, t.name COLLATE listorder"),
        ListOrder::Series => format!("t.series_part IS NULL, t.series_part {dir}, t.name COLLATE listorder {dir}"),
        ListOrder::Name => format!("t.name COLLATE listorder {dir}"),
    }
}

/// A list as row ids, read back a window at a time.
pub struct Index {
    rows: Vec<i64>,
    generation: u32,
    /// Names carry the book's number in its series.
    with_part: bool,
}

/// One row: (name, path).
pub type BookRow = (String, String);

impl Index {
    pub fn open(kind: ListKind, value: &str, order: ListOrder, desc: bool) -> Index {
        Self::build(kind, value, order, desc, None)
    }

    /// The list open() builds, holding only the books whose name matches
    /// `query` at the first stage that matches any (textmatch); with the
    /// stage, none for an empty query.
    pub fn open_matching(kind: ListKind, value: &str, order: ListOrder, desc: bool, query: &str) -> (Index, Option<Stage>) {
        let q = Query::new(query);
        let mut last = None;
        for &stage in q.stages() {
            let ix = Self::build(kind, value, order, desc, Some((&q, stage)));
            if ix.count() > 0 {
                return (ix, Some(stage));
            }
            last = Some((ix, Some(stage)));
        }
        last.unwrap_or_else(|| (Self::open(kind, value, order, desc), None))
    }

    fn build(kind: ListKind, value: &str, order: ListOrder, desc: bool, matching: Option<(&Query, Stage)>) -> Index {
        let sel = if matching.is_some() { "t.rowid, t.name AS mname" } else { "t.rowid" };
        let mut sql = match kind {
            ListKind::Finished => format!("SELECT {sel} FROM AUDIOBOOK_TABLE t JOIN AUDIOBOOK_FINISHED f ON f.path = t.path ORDER BY {}", order_clause(order, desc, "f.finished_at")),
            ListKind::Continue => format!(
                "SELECT {sel} FROM AUDIOBOOK_TABLE t WHERE t.last_played > 0 AND t.resume_file IS NOT NULL AND (t.resume_pos > 1 OR t.resume_file != COALESCE((SELECT p.path FROM AUDIOBOOK_PARTS p WHERE p.book = t.path ORDER BY p.idx LIMIT 1), t.path)) ORDER BY {}",
                order_clause(order, desc, "t.added")
            ),
            ListKind::Author => format!("SELECT {sel} FROM AUDIOBOOK_TABLE t WHERE t.author = ?1 COLLATE NOCASE ORDER BY {}", order_clause(order, desc, "t.added")),
            ListKind::Series => format!("SELECT {sel} FROM AUDIOBOOK_TABLE t WHERE t.series = ?1 COLLATE NOCASE ORDER BY {}", order_clause(order, desc, "t.added")),
            ListKind::All => format!("SELECT {sel} FROM AUDIOBOOK_TABLE t ORDER BY {}", order_clause(order, desc, "t.added")),
        };
        let patterns = matching.map(|(q, stage)| q.like_patterns(stage)).unwrap_or_default();
        if let Some((_, stage)) = matching {
            sql = format!("SELECT * FROM ({sql}) WHERE {}", textmatch::sql_condition(stage, patterns.len(), "mname", 2));
        }
        let s = st();
        let mut rows = Vec::new();
        if let Some(mut q) = s.db.as_ref().and_then(|d| d.prepare(&sql)) {
            if matches!(kind, ListKind::Author | ListKind::Series) {
                q.bind_text(1, value);
            }
            for (k, p) in patterns.iter().enumerate() {
                q.bind_text(2 + k as i32, p);
            }
            while q.step() == Step::Row {
                rows.push(q.i64(0));
            }
        }
        Index { rows, generation: s.generation, with_part: kind == ListKind::Series }
    }

    pub fn count(&self) -> usize {
        self.rows.len()
    }

    pub fn stale(&self) -> bool {
        self.generation != st().generation
    }

    /// Rows from `offset`; empty on a stale handle, a blank for a row gone.
    pub fn window(&self, offset: usize, count: usize) -> Vec<BookRow> {
        let mut out = Vec::new();
        if offset >= self.rows.len() {
            return out;
        }
        let end = (offset + count).min(self.rows.len());
        let s = st();
        if s.generation != self.generation {
            return out;
        }
        let Some(mut q) = s.db.as_ref().and_then(|d| d.prepare("SELECT name, path, series_part FROM AUDIOBOOK_TABLE WHERE rowid=?")) else { return out };
        for &id in &self.rows[offset..end] {
            q.reset();
            q.bind_i64(1, id);
            if q.step() != Step::Row {
                out.push(Default::default());
                continue;
            }
            let mut name = q.text_or_empty(0);
            if self.with_part && !q.is_null(2) {
                name = format!("{}. {name}", fmt_g(q.double(2)));
            }
            out.push((name, q.text_or_empty(1)));
        }
        out
    }
}

/// printf's %g for the numbers a series uses.
fn fmt_g(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e6 {
        format!("{}", v as i64)
    } else {
        let s = format!("{v:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Names {
    Authors,
    Series,
}

/// The authors or the series with how many books each; authors include ""
/// for the books with none, always last.
pub fn names(kind: Names, by_added: bool, desc: bool) -> Vec<(String, i32)> {
    let (column, filter) = match kind {
        Names::Series => ("series", "WHERE series != ''"),
        Names::Authors => ("author", ""),
    };
    let dir = if desc { "DESC" } else { "ASC" };
    let orderby = if by_added { format!("MAX(added) {dir}, {column} COLLATE listorder") } else { format!("{column} COLLATE listorder {dir}") };
    let sql = format!("SELECT {column}, COUNT(*) FROM AUDIOBOOK_TABLE {filter} GROUP BY {column} COLLATE NOCASE ORDER BY {column} = '', {orderby}");
    let s = st();
    let mut out = Vec::new();
    if let Some(mut q) = s.db.as_ref().and_then(|d| d.prepare(&sql)) {
        while q.step() == Step::Row {
            out.push((q.text_or_empty(0), q.int(1)));
        }
    }
    out
}

pub fn is_folder_book(book: &str) -> bool {
    if book.is_empty() {
        return false;
    }
    let s = st();
    let Some(mut q) = s.db.as_ref().and_then(|d| d.prepare("SELECT folder FROM AUDIOBOOK_TABLE WHERE path=?")) else { return false };
    q.bind_text(1, book);
    q.step() == Step::Row && q.int(0) != 0
}

/// The parts of a folder book in order: (file, title).
pub fn parts(book: &str) -> Vec<(String, String)> {
    let s = st();
    let mut out = Vec::new();
    if book.is_empty() {
        return out;
    }
    if let Some(mut q) = s.db.as_ref().and_then(|d| d.prepare("SELECT path, title FROM AUDIOBOOK_PARTS WHERE book=? ORDER BY idx")) {
        q.bind_text(1, book);
        while q.step() == Step::Row {
            out.push((q.text_or_empty(0), q.text_or_empty(1)));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// where the listener got to
// ---------------------------------------------------------------------------

#[derive(Default, Clone)]
struct Queued {
    pending: bool,
    book: String,
    file: String,
    seconds: f64,
    epoch: u32,
    seq: u64,
}

struct PosQueue {
    started: bool,
    /// The writer has taken an entry and not finished it.
    busy: bool,
    seq: u64,
    queued: Queued,
}

static PQ: Mutex<PosQueue> = Mutex::new(PosQueue { started: false, busy: false, seq: 0, queued: Queued { pending: false, book: String::new(), file: String::new(), seconds: 0.0, epoch: 0, seq: 0 } });
static PQ_COND: Condvar = Condvar::new();

fn pq() -> MutexGuard<'static, PosQueue> {
    PQ.lock().unwrap_or_else(|e| e.into_inner())
}

/// Skipped when a later write for the same book has landed.
fn write_position_locked(s: &mut State, book: &str, file: &str, seconds: f64, seq: u64) {
    if s.db.is_none() || (seq <= s.written_seq && book == s.written_book) {
        return;
    }
    if let Some(mut q) = s.db.as_ref().and_then(|d| d.prepare("UPDATE AUDIOBOOK_TABLE SET resume_file=?, resume_pos=?, last_played=? WHERE path=?")) {
        q.bind_text(1, file).bind_double(2, seconds).bind_i64(3, now()).bind_text(4, book);
        q.step();
    }
    s.written_seq = seq;
    s.written_book = book.to_string();
}

fn write_queued(e: &Queued) {
    let mut s = st();
    if e.epoch == CARD_EPOCH.load(SeqCst) {
        write_position_locked(&mut s, &e.book, &e.file, e.seconds, e.seq);
    }
}

fn queue_thread() {
    crate::core::thread::be_background(Some("book positions"));
    loop {
        let entry = {
            let mut g = pq();
            while !g.queued.pending {
                g = PQ_COND.wait(g).unwrap_or_else(|e| e.into_inner());
            }
            g.queued.pending = false;
            g.busy = true;
            g.queued.clone()
        };
        write_queued(&entry);
        pq().busy = false;
        PQ_COND.notify_all();
    }
}

/// Synchronous: a pause, a seek, a stop, the card going.
pub fn save_position(book: &str, file: &str, seconds: f64) {
    if book.is_empty() || file.is_empty() {
        return;
    }
    let seq = {
        let mut g = pq();
        if g.queued.pending && g.queued.book == book {
            g.queued.pending = false;
        }
        g.seq += 1;
        g.seq
    };
    write_position_locked(&mut st(), book, file, seconds, seq);
}

/// A checkpoint for the background writer; a newer one replaces one waiting.
pub fn queue_position(book: &str, file: &str, seconds: f64) {
    if book.is_empty() || file.is_empty() {
        return;
    }
    let mut g = pq();
    if !g.started {
        g.started = std::thread::Builder::new().name("bookpos".into()).spawn(queue_thread).is_ok();
    }
    if !g.started {
        drop(g);
        save_position(book, file, seconds);
        return;
    }
    g.seq += 1;
    let seq = g.seq;
    g.queued = Queued { pending: true, book: book.into(), file: file.into(), seconds, epoch: CARD_EPOCH.load(SeqCst), seq };
    PQ_COND.notify_all();
}

fn position_queue_drain() {
    let entry = {
        let mut g = pq();
        let e = g.queued.pending.then(|| g.queued.clone());
        g.queued.pending = false;
        while g.busy {
            g = PQ_COND.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        e
    };
    if let Some(e) = entry {
        write_queued(&e);
    }
}

/// (file, seconds) the book was left at.
pub fn get_position(book: &str) -> Option<(String, f64)> {
    if book.is_empty() {
        return None;
    }
    let s = st();
    let mut q = s.db.as_ref()?.prepare("SELECT resume_file, resume_pos FROM AUDIOBOOK_TABLE WHERE path=?")?;
    q.bind_text(1, book);
    if q.step() != Step::Row {
        return None;
    }
    let file = q.text(0).filter(|f| !f.is_empty())?;
    Some((file, q.double(1)))
}

/// The book a file belongs to: itself, or the folder book it is a part of.
pub fn book_for_file(file: &str) -> Option<String> {
    if file.is_empty() {
        return None;
    }
    let s = st();
    let db = s.db.as_ref()?;
    if let Some(mut q) = db.prepare("SELECT path FROM AUDIOBOOK_TABLE WHERE path=? AND folder=0") {
        q.bind_text(1, file);
        if q.step() == Step::Row {
            return Some(file.to_string());
        }
    }
    let mut q = db.prepare("SELECT book FROM AUDIOBOOK_PARTS WHERE path=?")?;
    q.bind_text(1, file);
    if q.step() == Step::Row {
        q.text(0).filter(|b| !b.is_empty())
    } else {
        None
    }
}

pub fn mark_finished(path: &str) {
    if path.is_empty() {
        return;
    }
    let mut s = st();
    if let Some(mut q) = s.db.as_ref().and_then(|d| d.prepare("INSERT OR REPLACE INTO AUDIOBOOK_FINISHED(path, finished_at) VALUES(?,?)")) {
        q.bind_text(1, path).bind_i64(2, now());
        q.step();
    }
    s.bump();
}

/// Off the Finished shelf (listened to again elsewhere: the media sync).
pub fn unmark_finished(path: &str) {
    if path.is_empty() {
        return;
    }
    let mut s = st();
    if let Some(mut q) = s.db.as_ref().and_then(|d| d.prepare("DELETE FROM AUDIOBOOK_FINISHED WHERE path=?")) {
        q.bind_text(1, path);
        q.step();
    }
    s.bump();
}

pub fn is_finished(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let s = st();
    let Some(mut q) = s.db.as_ref().and_then(|d| d.prepare("SELECT 1 FROM AUDIOBOOK_FINISHED WHERE path=?")) else { return false };
    q.bind_text(1, path);
    q.step() == Step::Row
}

/// Stamps a book as listened now (the order by last listened moves).
pub fn touch(path: &str) {
    if path.is_empty() {
        return;
    }
    let mut s = st();
    if let Some(mut q) = s.db.as_ref().and_then(|d| d.prepare("UPDATE AUDIOBOOK_TABLE SET last_played=? WHERE path=?")) {
        q.bind_i64(1, now()).bind_text(2, path);
        q.step();
    }
    s.bump();
}

/// (title, author, summary) of an indexed book.
pub fn book_info(book: &str) -> Option<(String, String, Option<String>)> {
    if book.is_empty() {
        return None;
    }
    let s = st();
    let mut q = s.db.as_ref()?.prepare("SELECT name, author, summary FROM AUDIOBOOK_TABLE WHERE path=?")?;
    q.bind_text(1, book);
    (q.step() == Step::Row).then(|| (q.text_or_empty(0), q.text_or_empty(1), q.text(2).filter(|t| !t.is_empty())))
}

// ---------------------------------------------------------------------------
// bookmarks
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BookmarkResult {
    Failed,
    Saved,
    /// The book already has as many as it may.
    Full,
}

/// At most 64 a book; one within two seconds of another in the same file
/// moves that one.
pub fn bookmark_add(book: &str, file: &str, seconds: f64, label: &str) -> BookmarkResult {
    if book.is_empty() || file.is_empty() || seconds < 0.0 {
        return BookmarkResult::Failed;
    }
    let s = st();
    let Some(db) = s.db.as_ref() else { return BookmarkResult::Failed };
    let mut near = 0;
    if let Some(mut q) = db.prepare("SELECT id FROM AUDIOBOOK_BOOKMARKS WHERE book=? AND file=? AND ABS(pos - ?) < ? LIMIT 1") {
        q.bind_text(1, book).bind_text(2, file).bind_double(3, seconds).bind_double(4, BOOKMARK_MERGE_SECONDS);
        if q.step() == Step::Row {
            near = q.i64(0);
        }
    }
    let saved = |ok: bool| if ok { BookmarkResult::Saved } else { BookmarkResult::Failed };
    if near > 0 {
        return saved(db.prepare("UPDATE AUDIOBOOK_BOOKMARKS SET pos=?, label=?, created=? WHERE id=?").is_some_and(|mut q| {
            q.bind_double(1, seconds).bind_text(2, label).bind_i64(3, now()).bind_i64(4, near);
            q.step() == Step::Done
        }));
    }
    let count = db.prepare("SELECT COUNT(*) FROM AUDIOBOOK_BOOKMARKS WHERE book=?").map_or(0, |mut q| {
        q.bind_text(1, book);
        if q.step() == Step::Row {
            q.i64(0)
        } else {
            0
        }
    });
    if count >= BOOKMARKS_PER_BOOK {
        return BookmarkResult::Full;
    }
    saved(db.prepare("INSERT INTO AUDIOBOOK_BOOKMARKS(book, file, pos, label, created) VALUES(?,?,?,?,?)").is_some_and(|mut q| {
        q.bind_text(1, book).bind_text(2, file).bind_double(3, seconds).bind_text(4, label).bind_i64(5, now());
        q.step() == Step::Done
    }))
}

pub fn bookmark_remove(id: i64) -> bool {
    let s = st();
    let Some(db) = s.db.as_ref() else { return false };
    db.prepare("DELETE FROM AUDIOBOOK_BOOKMARKS WHERE id=?").is_some_and(|mut q| {
        q.bind_i64(1, id);
        q.step() == Step::Done
    }) && db.changes() > 0
}

#[derive(Clone, Debug, PartialEq)]
pub struct Bookmark {
    pub id: i64,
    pub file: String,
    pub seconds: f64,
    pub label: String,
}

/// One book's marks in the order they come in it.
pub fn bookmarks(book: &str) -> Vec<Bookmark> {
    let s = st();
    let mut out = Vec::new();
    if book.is_empty() {
        return out;
    }
    if let Some(mut q) = s.db.as_ref().and_then(|d| d.prepare("SELECT b.id, b.file, b.pos, b.label FROM AUDIOBOOK_BOOKMARKS b LEFT JOIN AUDIOBOOK_PARTS p ON p.path = b.file WHERE b.book=? ORDER BY COALESCE(p.idx, 0), b.pos LIMIT ?")) {
        q.bind_text(1, book).bind_i64(2, BOOKMARKS_PER_BOOK);
        while q.step() == Step::Row {
            out.push(Bookmark { id: q.i64(0), file: q.text_or_empty(1), seconds: q.double(2), label: q.text_or_empty(3) });
        }
    }
    out
}

/// The books on the card with marks: (title, book, count), by title.
pub fn bookmarked_books() -> Vec<(String, String, i32)> {
    let s = st();
    let mut out = Vec::new();
    if let Some(mut q) = s.db.as_ref().and_then(|d| d.prepare("SELECT t.name, t.path, COUNT(*) FROM AUDIOBOOK_BOOKMARKS b JOIN AUDIOBOOK_TABLE t ON t.path = b.book GROUP BY t.path ORDER BY t.name COLLATE listorder")) {
        while q.step() == Step::Row {
            out.push((q.text_or_empty(0), q.text_or_empty(1), q.int(2)));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// scanning
// ---------------------------------------------------------------------------

/// Case-blind, runs of digits compared as numbers: "2 x" before "10 x".
pub fn natural_compare(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            while i < a.len() && a[i] == b'0' {
                i += 1;
            }
            while j < b.len() && b[j] == b'0' {
                j += 1;
            }
            let la = a[i..].iter().take_while(|c| c.is_ascii_digit()).count();
            let lb = b[j..].iter().take_while(|c| c.is_ascii_digit()).count();
            if la != lb {
                return la.cmp(&lb);
            }
            let c = a[i..i + la].cmp(&b[j..j + lb]);
            if c != Equal {
                return c;
            }
            i += la;
            j += lb;
            continue;
        }
        let (ca, cb) = (a[i].to_ascii_lowercase(), b[j].to_ascii_lowercase());
        if ca != cb {
            return ca.cmp(&cb);
        }
        i += 1;
        j += 1;
    }
    (i < a.len()).cmp(&(j < b.len()))
}

fn cancel() -> bool {
    SCAN_CANCEL.load(SeqCst)
}

/// Files and subfolders of `path`, each in natural order; links to folders
/// are skipped.
fn read_folder(path: &str) -> Option<(Vec<String>, Vec<String>)> {
    let rd = std::fs::read_dir(path).ok()?;
    let (mut files, mut dirs) = (Vec::new(), Vec::new());
    for e in rd.flatten() {
        if cancel() {
            break;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || crate::playback::playlist::is_junk_name(&name) {
            continue;
        }
        let child = format!("{path}/{name}");
        if child.len() >= 768 {
            continue;
        }
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            if dirs.len() < SCAN_MAX_ENTRIES {
                dirs.push(name);
            }
        } else if (ft.is_file() || (ft.is_symlink() && std::fs::metadata(&child).is_ok_and(|m| m.is_file()))) && files.len() < SCAN_MAX_ENTRIES {
            files.push(name);
        }
    }
    files.sort_by(|a, b| natural_compare(a, b));
    dirs.sort_by(|a, b| natural_compare(a, b));
    Some((files, dirs))
}

fn is_audio(name: &str) -> bool {
    [".mp3", ".m4a", ".m4b", ".aac", ".flac", ".ogg", ".opus", ".wav", ".rf64", ".w64", ".wv", ".ape", ".mp4"].iter().any(|e| has_extension(name, e))
}

/// A file whose chapters are marked inside it is a book of its own.
fn is_book_file(path: &str, name: &str) -> bool {
    if has_extension(name, ".m4b") || has_extension(name, ".m4a") || has_extension(name, ".mp4") {
        return crate::decode::mp4::Mp4::open(path).is_some_and(|m| !m.chapters().is_empty());
    }
    if has_extension(name, ".mp3") {
        return super::id3chap::present(path);
    }
    if has_extension(name, ".opus") || has_extension(name, ".ogg") || has_extension(name, ".flac") {
        return super::vorbischap::present(path);
    }
    false
}

/// "CD 1", "CD01", "Disc 2", "Disk 3".
fn is_disc_folder(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    let rest = if let Some(r) = l.strip_prefix("cd") {
        r
    } else if let Some(r) = l.strip_prefix("disc").or_else(|| l.strip_prefix("disk")) {
        r
    } else {
        return false;
    };
    let rest = rest.trim_start_matches([' ', '_', '-', '.']);
    !rest.is_empty() && rest.bytes().all(|c| c.is_ascii_digit())
}

fn strip_extension(name: &str) -> &str {
    match name.rfind('.') {
        Some(d) if d > 0 => &name[..d],
        _ => name,
    }
}

fn starts_ci(s: &str, p: &str) -> bool {
    s.len() >= p.len() && s.as_bytes()[..p.len()].eq_ignore_ascii_case(p.as_bytes())
}

/// A book's number in its series: from the tag ("3", "2.5", "3/12") or the
/// front of its name ("3 - Title", "Book 3", "Vol. 2", "#4", "<series> 1
/// Title"). None when there is none.
fn series_number(text: &str, from_name: bool, series: &str) -> Option<f64> {
    let mut p = text.trim_start_matches(' ');
    if p.is_empty() {
        return None;
    }
    if from_name && !series.is_empty() && starts_ci(p, series) {
        p = p[series.len()..].trim_start_matches([' ', '-', ',', ':', '_']);
    }
    if from_name {
        for pre in ["book", "vol.", "vol", "volume", "part", "tome", "band", "libro", "#"] {
            if starts_ci(p, pre) && p.as_bytes().get(pre.len()).is_some_and(|c| c.is_ascii_digit() || *c == b' ') {
                p = p[pre.len()..].trim_start_matches(' ');
                break;
            }
        }
    }
    if !p.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        return None;
    }
    // strtod over digits with one point.
    let b = p.as_bytes();
    let mut end = b.iter().take_while(|c| c.is_ascii_digit()).count();
    if b.get(end) == Some(&b'.') && b.get(end + 1).is_some_and(u8::is_ascii_digit) {
        end += 1 + b[end + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
    } else if b.get(end) == Some(&b'.') {
        end += 1;
    }
    let value: f64 = p[..end].trim_end_matches('.').parse().ok()?;
    if !(0.0..=100000.0).contains(&value) {
        return None;
    }
    // From a name the number stands apart from the title: "1984" is a title.
    if from_name {
        if let Some(&c) = b.get(end) {
            if !matches!(c, b' ' | b'.' | b'-' | b')' | b':' | b'_') {
                return None;
            }
        }
        if value >= 1000.0 {
            return None;
        }
    }
    Some(value)
}

#[derive(Default)]
struct Book {
    title: String,
    author: String,
    series: String,
    series_part: Option<f64>,
    added: i64,
    size: i64,
    mtime: i64,
    folder: bool,
    summary: Option<String>,
}

impl Book {
    fn from_tags(&mut self, t: &super::metadata::Metadata) {
        self.author = if t.album_artist.is_empty() { t.artist.clone() } else { t.album_artist.clone() };
        self.series = t.series.clone();
        self.series_part = series_number(&t.series_part, false, "");
    }

    /// What the tags left empty, from Audiobooks/Author/Series.
    fn fill_from_folders(&mut self, rel: &str) {
        let mut it = rel.split('/');
        let first = it.next().unwrap_or("");
        let second = it.next().unwrap_or("");
        if self.author.is_empty() {
            self.author = first.to_string();
        }
        if self.series.is_empty() {
            self.series = second.to_string();
        }
    }
}

fn stat3(path: &str) -> Option<(i64, i64, i64)> {
    let m = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((m.size() as i64, m.mtime(), m.ctime()))
    }
    #[cfg(not(unix))]
    {
        let t = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
        Some((m.len() as i64, t, t))
    }
}

/// Inside the scan's transaction; where the listener was comes back from
/// the stash taken before the wipe.
fn insert_book(path: &str, b: &Book) {
    let s = st();
    let Some(db) = s.db.as_ref() else { return };
    if let Some(mut q) = db.prepare("INSERT OR REPLACE INTO AUDIOBOOK_TABLE(path,name,size,mtime,author,series,series_part,added,folder,summary,last_played,resume_file,resume_pos) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,COALESCE((SELECT last_played FROM old_state WHERE path=?1),0),(SELECT resume_file FROM old_state WHERE path=?1),(SELECT resume_pos FROM old_state WHERE path=?1))") {
        q.bind_text(1, path).bind_text(2, &b.title).bind_i64(3, b.size).bind_i64(4, b.mtime).bind_text(5, &b.author).bind_text(6, &b.series);
        match b.series_part.filter(|_| !b.series.is_empty()) {
            Some(v) => q.bind_double(7, v),
            None => q.bind_null(7),
        };
        q.bind_i64(8, b.added).bind_int(9, b.folder as i32);
        match &b.summary {
            Some(t) => q.bind_text(10, t),
            None => q.bind_null(10),
        };
        q.step();
    } else {
        return;
    }
    let found = SCAN_FOUND.fetch_add(1, SeqCst) + 1;
    if found % SCAN_COMMIT_EVERY == 0 {
        s.exec("COMMIT");
        s.exec_quiet("PRAGMA shrink_memory");
        s.exec("BEGIN");
    }
}

fn insert_part(path: &str, book: &str, index: usize, title: &str) {
    let s = st();
    if let Some(mut q) = s.db.as_ref().and_then(|d| d.prepare("INSERT OR REPLACE INTO AUDIOBOOK_PARTS(path,book,idx,title) VALUES(?,?,?,?)")) {
        q.bind_text(1, path).bind_text(2, book).bind_int(3, index as i32).bind_text(4, title);
        q.step();
    };
}

struct Scan {
    root: String,
}

impl Scan {
    /// `dir` under the Audiobooks folder, "" for the folder itself.
    fn relative<'a>(&self, dir: &'a str) -> &'a str {
        match dir.strip_prefix(self.root.as_str()) {
            Some(r) => r.strip_prefix('/').unwrap_or(r),
            None => "",
        }
    }
}

fn parent_of(rel: &str) -> &str {
    rel.rfind('/').map_or("", |s| &rel[..s])
}

fn contains_ci(hay: &str, needle: &str) -> bool {
    hay.to_lowercase().contains(&needle.to_lowercase())
}

/// The folder `rel` ends in is the book's own: named like the file or the
/// title, one inside the other.
fn named_like(rel: &str, stem: &str, title: &str) -> bool {
    let folder = rel.rsplit('/').next().unwrap_or(rel);
    !folder.is_empty() && (contains_ci(folder, stem) || contains_ci(stem, folder) || (!title.is_empty() && (contains_ci(folder, title) || contains_ci(title, folder))))
}

fn index_single(path: &str, name: &str, rel: &str, alone: bool) {
    let Some((size, mtime, ctime)) = stat3(path) else { return };
    let (tags, summary) = super::metadata::read_with_description(path);
    let mut b = Book { summary, ..Default::default() };
    b.from_tags(&tags);
    b.title = if !tags.title.is_empty() {
        tags.title.clone()
    } else if !tags.album.is_empty() {
        tags.album.clone()
    } else {
        strip_extension(name).to_string()
    };
    let stem = strip_extension(name);
    let above = if alone && named_like(rel, stem, &b.title) { parent_of(rel) } else { rel };
    b.fill_from_folders(above);
    if !b.series.is_empty() && b.series_part.is_none() {
        b.series_part = series_number(stem, true, &b.series).or_else(|| series_number(&b.title, true, &b.series));
    }
    b.size = size;
    b.mtime = mtime;
    b.added = ctime;
    insert_book(path, &b);
}

/// A book made of `parts` in folder `dir` (and its disc folders).
fn index_folder(scan: &Scan, dir: &str, key: &str, parts: &[String], own_folder: bool) {
    let folder_name = dir.rsplit('/').next().unwrap_or(dir);
    let mut b = Book { folder: true, ..Default::default() };
    for (i, path) in parts.iter().enumerate() {
        if cancel() {
            break;
        }
        let Some((size, mtime, ctime)) = stat3(path) else { continue };
        // The summary is the first one any part carries.
        let tags = if b.summary.is_none() {
            let (t, s) = super::metadata::read_with_description(path);
            b.summary = s;
            t
        } else {
            super::metadata::read(path)
        };
        if i == 0 {
            b.from_tags(&tags);
            b.title = if tags.album.is_empty() { folder_name.to_string() } else { tags.album.clone() };
            b.added = ctime;
        }
        b.size += size;
        b.mtime = b.mtime.max(mtime);
        let title = if tags.title.is_empty() { strip_extension(path.rsplit('/').next().unwrap_or(path)).to_string() } else { tags.title.clone() };
        insert_part(path, key, i, &title);
    }
    let rel = scan.relative(dir);
    b.fill_from_folders(if own_folder { parent_of(rel) } else { rel });
    if !b.series.is_empty() && b.series_part.is_none() {
        let stem = parts.first().map_or("", |p| strip_extension(p.rsplit('/').next().unwrap_or(p)));
        b.series_part = series_number(if own_folder { folder_name } else { stem }, true, &b.series).or_else(|| series_number(&b.title, true, &b.series));
    }
    insert_book(key, &b);
}

/// The loose audio of `dir` into `parts` as full paths, the files with
/// chapter marks into `singles`.
fn collect(dir: &str, files: &[String], parts: &mut Vec<String>, mut singles: Option<&mut Vec<String>>) {
    for name in files {
        if cancel() {
            break;
        }
        if !is_audio(name) {
            continue;
        }
        let path = format!("{dir}/{name}");
        if path.len() >= 768 {
            continue;
        }
        if is_book_file(&path, name) {
            if let Some(s) = singles.as_deref_mut() {
                if s.len() < SCAN_MAX_ENTRIES {
                    s.push(path);
                }
            }
        } else if parts.len() < SCAN_MAX_ENTRIES {
            parts.push(path);
        }
    }
}

fn scan_directory(scan: &Scan, path: &str, depth: i32) {
    if cancel() || depth > SCAN_MAX_DEPTH {
        return;
    }
    let Some((files, dirs)) = read_folder(path) else { return };
    let mut parts = Vec::new();
    let mut singles = Vec::new();
    collect(path, &files, &mut parts, Some(&mut singles));
    // The disc folders belong to this folder's book.
    let mut walk = Vec::new();
    for d in &dirs {
        if cancel() {
            break;
        }
        let child = format!("{path}/{d}");
        if child.len() >= 768 {
            continue;
        }
        if is_disc_folder(d) {
            if let Some((df, _)) = read_folder(&child) {
                collect(&child, &df, &mut parts, None);
            }
        } else {
            walk.push(child);
        }
    }
    let root = depth == 0;
    // Loose files by album tag (each its own book at the root); the files
    // with none form one group.
    let mut albums: Vec<String> = Vec::new();
    let mut group_of = vec![0usize; parts.len()];
    let mut groups = 0;
    for (i, p) in parts.iter().enumerate() {
        if cancel() {
            break;
        }
        if root {
            group_of[i] = groups;
            groups += 1;
            continue;
        }
        let album = super::metadata::read(p).album;
        group_of[i] = match albums.iter().position(|a| a.eq_ignore_ascii_case(&album)) {
            Some(g) => g,
            None => {
                albums.push(album);
                groups += 1;
                albums.len() - 1
            }
        };
    }
    let mut books = singles.len();
    for g in 0..groups {
        let members = group_of.iter().filter(|&&x| x == g).count();
        books += if members >= 2 { 1 } else { members };
    }
    let rel = scan.relative(path);
    let alone = !root && books == 1 && walk.is_empty();
    for f in &singles {
        if cancel() {
            break;
        }
        index_single(f, f.rsplit('/').next().unwrap_or(f), rel, alone);
    }
    for g in 0..groups {
        if cancel() {
            break;
        }
        let members: Vec<String> = parts.iter().zip(&group_of).filter(|(_, &x)| x == g).map(|(p, _)| p.clone()).collect();
        if members.len() >= 2 {
            let album = albums.get(g).map(String::as_str).unwrap_or("");
            let key = if groups == 1 || album.is_empty() { path.to_string() } else { format!("{path}/\x1f{album}") };
            index_folder(scan, path, &key, &members, books == 1);
        } else {
            for m in &members {
                index_single(m, m.rsplit('/').next().unwrap_or(m), rel, alone);
            }
        }
    }
    for w in &walk {
        if cancel() {
            break;
        }
        scan_directory(scan, w, depth + 1);
    }
}

fn scan_thread(scan: Scan) {
    crate::core::thread::be_background(Some("audiobook scan"));
    crate::log_info!("audiobooks: scanning {}", scan.root);
    {
        let mut s = st();
        // Wipe and refill; where each book was left is stashed first.
        s.exec("CREATE TEMP TABLE IF NOT EXISTS old_state(path TEXT PRIMARY KEY, last_played INT, resume_file TEXT, resume_pos REAL)");
        s.exec("DELETE FROM old_state");
        s.exec("INSERT INTO old_state SELECT path, last_played, resume_file, resume_pos FROM AUDIOBOOK_TABLE WHERE last_played > 0 OR resume_file IS NOT NULL");
        s.exec("DELETE FROM AUDIOBOOK_TABLE");
        s.exec("DELETE FROM AUDIOBOOK_PARTS");
        s.bump();
        s.exec("BEGIN");
    }
    let root = scan.root.clone();
    scan_directory(&scan, &root, 0);
    // The media sync's books live in a folder of their own beside it.
    if let Some(synced) = sync_folder_of(&root).filter(|d| std::path::Path::new(d).is_dir()) {
        crate::log_info!("audiobooks: scanning {synced}");
        scan_directory(&Scan { root: synced.clone() }, &synced, 0);
    }
    {
        let mut s = st();
        s.exec("COMMIT");
        if s.db.is_some() {
            if !cancel() {
                s.exec(&format!("PRAGMA user_version={SCHEMA_VERSION}"));
                s.outdated = false;
            }
            s.exec_quiet("PRAGMA shrink_memory");
        }
        s.bump();
    }
    crate::log_info!("audiobooks: scan finished, {} books{}", SCAN_FOUND.load(SeqCst), if cancel() { " (stopped early)" } else { "" });
    SCAN_RUNNING.store(false, SeqCst);
}

/// `<card>/Sync/Audiobooks` for `<card>/Audiobooks`.
pub fn sync_folder_of(root: &str) -> Option<String> {
    let (card, _) = root.trim_end_matches('/').rsplit_once('/')?;
    Some(format!("{card}/{}/{}", super::library::scan::SYNC_FOLDER, super::library::scan::SYNC_NOT_MUSIC[0]))
}

/// `root` is the Audiobooks folder; the Sync folder's books come along.
pub fn scan_start(root: &str) -> bool {
    if st().db.is_none() || root.is_empty() || SCAN_RUNNING.swap(true, SeqCst) {
        return false;
    }
    SCAN_FOUND.store(0, SeqCst);
    SCAN_CANCEL.store(false, SeqCst);
    let scan = Scan { root: root.to_string() };
    if std::thread::Builder::new().name("audiobooks".into()).spawn(move || scan_thread(scan)).is_err() {
        SCAN_RUNNING.store(false, SeqCst);
        crate::log_err!("audiobooks: could not start the scan thread");
        return false;
    }
    true
}

pub fn scan_running() -> bool {
    SCAN_RUNNING.load(SeqCst)
}

pub fn scan_found() -> i32 {
    SCAN_FOUND.load(SeqCst)
}

pub fn scan_stop() {
    if scan_running() {
        SCAN_CANCEL.store(true, SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering::*;

    #[test]
    fn helpers() {
        assert_eq!(natural_compare("2 x", "10 x"), Less);
        assert_eq!(natural_compare("Ch 02", "ch 2"), Equal);
        assert_eq!(natural_compare("a", "ab"), Less);
        assert!(is_disc_folder("CD 1") && is_disc_folder("disc_02") && is_disc_folder("Disk3") && !is_disc_folder("CD") && !is_disc_folder("Discography"));
        assert_eq!(series_number("3/12", false, ""), Some(3.0));
        assert_eq!(series_number("2.5", false, ""), Some(2.5));
        assert_eq!(series_number("Book 3 - Title", true, ""), Some(3.0));
        assert_eq!(series_number("Mistborn 1 The Final Empire", true, "Mistborn"), Some(1.0));
        assert_eq!(series_number("1984", true, ""), None);
        assert_eq!(series_number("03. Title", true, ""), Some(3.0));
        assert_eq!(series_number("Title", true, ""), None);
        assert_eq!(fmt_g(3.0), "3");
        assert_eq!(fmt_g(2.5), "2.5");
        assert!(named_like("Author/The Hobbit", "the hobbit", ""));
    }

    #[cfg(unix)]
    #[test]
    fn scan_positions_bookmarks() {
        let dir = std::env::temp_dir().join(format!("sonix-ab-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let d = dir.to_string_lossy().into_owned();
        let books = format!("{d}/Audiobooks");
        for f in ["Tolkien/Hobbit/CD 1", "Tolkien/Hobbit/CD 2"] {
            std::fs::create_dir_all(format!("{books}/{f}")).unwrap();
        }
        for f in ["Tolkien/Hobbit/CD 1/01.mp3", "Tolkien/Hobbit/CD 2/02.mp3", "Loose.mp3"] {
            std::fs::write(format!("{books}/{f}"), b"not really audio").unwrap();
        }
        assert!(open(&format!("{d}/audiobooks.db")));
        assert!(scan_start(&books));
        for _ in 0..500 {
            if !scan_running() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(count(), 2);
        let hobbit = format!("{books}/Tolkien/Hobbit");
        assert!(is_folder_book(&hobbit));
        assert_eq!(parts(&hobbit).len(), 2);
        assert_eq!(book_info(&hobbit).map(|i| (i.0, i.1)), Some(("Hobbit".into(), "Tolkien".into())));
        let part2 = format!("{hobbit}/CD 2/02.mp3");
        assert_eq!(book_for_file(&part2), Some(hobbit.clone()));
        save_position(&hobbit, &part2, 12.0);
        queue_position(&hobbit, &part2, 20.0);
        position_queue_drain();
        assert_eq!(get_position(&hobbit), Some((part2.clone(), 20.0)));
        touch(&hobbit);
        let ix = Index::open(ListKind::Continue, "", ListOrder::Name, false);
        assert_eq!(ix.window(0, 5).iter().map(|r| r.1.clone()).collect::<Vec<_>>(), vec![hobbit.clone()]);
        // Filtered: case folded, the stages in turn, nothing typed is all.
        let (f, st) = Index::open_matching(ListKind::All, "", ListOrder::Name, false, "HOB");
        assert_eq!((f.count(), st), (1, Some(Stage::All)));
        let (f, st) = Index::open_matching(ListKind::All, "", ListOrder::Name, false, "obbi");
        assert_eq!((f.count(), st), (1, Some(Stage::All)));
        let (f, st) = Index::open_matching(ListKind::All, "", ListOrder::Name, false, "hobbit loose");
        assert_eq!((f.count(), st), (2, Some(Stage::Any)));
        assert_eq!(Index::open_matching(ListKind::All, "", ListOrder::Name, false, "").0.count(), 2);
        assert_eq!(names(Names::Authors, false, false), vec![("Tolkien".to_string(), 1), (String::new(), 1)]);
        assert_eq!(bookmark_add(&hobbit, &part2, 5.0, "a"), BookmarkResult::Saved);
        assert_eq!(bookmark_add(&hobbit, &part2, 6.0, "b"), BookmarkResult::Saved);
        let marks = bookmarks(&hobbit);
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].label, "b");
        assert!(bookmark_remove(marks[0].id));
        mark_finished(&hobbit);
        assert!(is_finished(&hobbit) && ix.stale());
        close();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
