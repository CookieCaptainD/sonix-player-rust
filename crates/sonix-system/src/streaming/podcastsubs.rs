//! `src/system/streaming/podcastsubs.c`: followed podcasts, in
//! <card>/.local/podcast.db. The list lives in memory (worker and GUI both
//! read it); the database is its on-disk copy, rewritten whole in one
//! transaction. A legacy podcast-subs.ini is imported once and moved aside.

use super::podcast::Feed;
use super::podcastrss;
use crate::core::utils::FileIdentity;
use crate::db::{Db, Step};
use std::sync::{Mutex, MutexGuard};

pub const MAX: usize = 100;
const WHO: &str = "podcastsubs";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShowSettings {
    pub auto_download: bool,
    pub delete_played: bool,
    /// 0 = off.
    pub keep_limit: i32,
}

#[derive(Clone, Debug, Default)]
struct Entry {
    feed: Feed,
    settings: ShowSettings,
}

struct State {
    db_path: String,
    legacy_path: String,
    subs: Vec<Entry>,
    identity: FileIdentity,
}

static S: Mutex<State> = Mutex::new(State {
    db_path: String::new(),
    legacy_path: String::new(),
    subs: Vec::new(),
    identity: FileIdentity { exists: false, dev: 0, ino: 0 },
});

fn st() -> MutexGuard<'static, State> {
    S.lock().unwrap_or_else(|e| e.into_inner())
}

/// Opened with the library's choices for a card that can be pulled at any
/// moment. `followed_at` is a counter, not a clock (the clock restarts at 1970).
fn open_db(path: &str) -> Option<Db> {
    if path.is_empty() {
        return None;
    }
    let db = match Db::open(path) {
        Ok(db) => db,
        Err(e) => {
            crate::log_err!("{WHO}: cannot open {path}: {e}");
            return None;
        }
    };
    db.run(WHO, "PRAGMA synchronous=NORMAL");
    db.run(WHO, "PRAGMA journal_mode=TRUNCATE");
    db.run(WHO, "PRAGMA cache_size=-64");
    db.run(
        WHO,
        "CREATE TABLE IF NOT EXISTS PODCAST_SUBS(id INTEGER PRIMARY KEY, title TEXT, author TEXT, image TEXT,\
         followed_at INTEGER DEFAULT 0)",
    );
    // Added in place for lists written before them.
    if !db.has_column("PODCAST_SUBS", "url") {
        db.run(WHO, "ALTER TABLE PODCAST_SUBS ADD COLUMN url TEXT DEFAULT ''");
    }
    if !db.has_column("PODCAST_SUBS", "episodes") {
        db.run(WHO, "ALTER TABLE PODCAST_SUBS ADD COLUMN episodes INTEGER DEFAULT 0");
    }
    if !db.has_column("PODCAST_SUBS", "auto_download") {
        db.run(WHO, "ALTER TABLE PODCAST_SUBS ADD COLUMN auto_download INTEGER DEFAULT 0");
    }
    if !db.has_column("PODCAST_SUBS", "delete_played") {
        db.run(WHO, "ALTER TABLE PODCAST_SUBS ADD COLUMN delete_played INTEGER DEFAULT 0");
    }
    if !db.has_column("PODCAST_SUBS", "keep_limit") {
        db.run(WHO, "ALTER TABLE PODCAST_SUBS ADD COLUMN keep_limit INTEGER DEFAULT 0");
    }
    db.run(WHO, "CREATE TABLE IF NOT EXISTS PODCAST_RSS(id INTEGER PRIMARY KEY, url TEXT)");
    Some(db)
}

/// The array, written whole: the disk holds the old list or the new one.
fn save(s: &mut State) {
    let Some(db) = open_db(&s.db_path) else { return };
    if !db.run(WHO, "BEGIN") {
        return;
    }
    db.run(WHO, "DELETE FROM PODCAST_SUBS");
    if let Some(mut stmt) = db.prepare(
        "INSERT INTO PODCAST_SUBS(id,title,author,image,followed_at,url,episodes,auto_download,delete_played,keep_limit) \
         VALUES(?,?,?,?,?,?,?,?,?,?)",
    ) {
        let n = s.subs.len() as i32;
        for (i, e) in s.subs.iter().enumerate() {
            let f = &e.feed;
            stmt.bind_i64(1, f.id)
                .bind_text(2, &f.title)
                .bind_text(3, &f.author)
                .bind_text(4, &f.image)
                // The first entry is the most recently followed.
                .bind_int(5, n - i as i32)
                .bind_text(6, &f.url)
                .bind_int(7, f.episode_count)
                .bind_int(8, e.settings.auto_download as i32)
                .bind_int(9, e.settings.delete_played as i32)
                .bind_int(10, e.settings.keep_limit);
            if stmt.step() != Step::Done {
                crate::log_err!("{WHO}: insert failed: {}", db.errmsg());
            }
            stmt.reset();
        }
    }
    db.run(WHO, "COMMIT");
    drop(db);
    s.identity = FileIdentity::read(&s.db_path);
}

fn load(s: &mut State) {
    s.subs.clear();
    let Some(db) = open_db(&s.db_path) else { return };
    if let Some(mut stmt) = db.prepare(
        "SELECT id,title,author,image,url,episodes,auto_download,delete_played,keep_limit FROM PODCAST_SUBS ORDER BY followed_at DESC",
    ) {
        while s.subs.len() < MAX && stmt.step() == Step::Row {
            let feed = Feed {
                id: stmt.i64(0),
                title: stmt.text_or_empty(1),
                author: stmt.text_or_empty(2),
                image: stmt.text_or_empty(3),
                url: stmt.text_or_empty(4),
                episode_count: stmt.int(5),
            };
            if feed.id <= 0 {
                continue;
            }
            podcastrss::remember(feed.id, &feed.url);
            let settings = ShowSettings {
                auto_download: stmt.int(6) != 0,
                delete_played: stmt.int(7) != 0,
                keep_limit: stmt.int(8),
            };
            s.subs.push(Entry { feed, settings });
        }
    }
    drop(db);
    s.identity = FileIdentity::read(&s.db_path);
}

/// id|title|author|cover, newest first; moved into the database once.
fn import_legacy(s: &mut State) {
    if s.legacy_path.is_empty() {
        return;
    }
    let Ok(text) = std::fs::read_to_string(&s.legacy_path) else { return };
    crate::log_info!("{WHO}: importing {} into {}", s.legacy_path, s.db_path);
    let mut imported = 0;
    for line in text.lines() {
        if s.subs.len() >= MAX {
            break;
        }
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(4, '|');
        let id = crate::core::utils::strtoll(parts.next().unwrap_or("")).unwrap_or(0);
        if id <= 0 {
            continue;
        }
        let mut field = || parts.next().map(|p| p.split('|').next().unwrap_or("").to_string()).unwrap_or_default();
        let feed = Feed { id, title: field(), author: field(), image: field(), ..Default::default() };
        // A duplicate: the database copy is newer by construction.
        if !s.subs.iter().any(|e| e.feed.id == id) {
            s.subs.push(Entry { feed, settings: ShowSettings::default() });
            imported += 1;
        }
    }
    if imported > 0 {
        save(s);
    }
    // Renamed, not deleted: the user's own work stays readable.
    let moved = format!("{}.importato", s.legacy_path);
    if let Err(e) = std::fs::rename(&s.legacy_path, &moved) {
        crate::log_err!("{WHO}: cannot move {} aside: {e}", s.legacy_path);
    }
    crate::log_info!("{WHO}: imported {imported} podcasts from the old list");
}

pub fn set_root(sd_root: &str) {
    let mut s = st();
    if sd_root.is_empty() {
        s.db_path.clear();
        s.legacy_path.clear();
        s.subs.clear();
        return;
    }
    let dir = format!("{sd_root}/.local");
    let _ = std::fs::create_dir(&dir);
    s.db_path = format!("{dir}/podcast.db");
    s.legacy_path = format!("{dir}/podcast-subs.ini");
    load(&mut s);
    import_legacy(&mut s);
}

pub fn reload_if_replaced() {
    let mut s = st();
    if s.db_path.is_empty() || !s.identity.changed(&s.db_path) {
        return;
    }
    crate::log_info!("{WHO}: {} was deleted or replaced; reading it again", s.db_path);
    if let Some(dir) = std::path::Path::new(&s.db_path).parent() {
        let _ = std::fs::create_dir(dir); // the folder may have gone with it
    }
    load(&mut s);
}

pub fn count() -> usize {
    st().subs.len()
}

pub fn list() -> Vec<Feed> {
    st().subs.iter().map(|e| e.feed.clone()).collect()
}

pub fn is_followed(feed_id: i64) -> bool {
    st().subs.iter().any(|e| e.feed.id == feed_id)
}

pub fn settings(feed_id: i64) -> ShowSettings {
    st().subs.iter().find(|e| e.feed.id == feed_id).map(|e| e.settings).unwrap_or_default()
}

pub fn set_settings(feed_id: i64, settings: ShowSettings) {
    let mut s = st();
    let Some(e) = s.subs.iter_mut().find(|e| e.feed.id == feed_id) else { return };
    if e.settings != settings {
        e.settings = settings;
        save(&mut s);
    }
}

pub fn auto_download_feeds() -> Vec<Feed> {
    st().subs
        .iter()
        .filter(|e| e.settings.auto_download)
        .map(|e| e.feed.clone())
        .collect()
}

/// Followed, to the head. Already followed: refreshed and moved up, keeping
/// the address and count the caller (the player's star) may not have.
pub fn follow(given: &Feed) {
    if given.id <= 0 {
        return;
    }
    let mut feed = given.clone();
    if feed.url.is_empty() {
        feed.url = podcastrss::url_for(feed.id).or_else(|| address(feed.id)).unwrap_or_default();
    }
    podcastrss::remember(feed.id, &feed.url);
    let mut s = st();
    if let Some(i) = s.subs.iter().position(|e| e.feed.id == feed.id) {
        let mut old = s.subs.remove(i);
        if feed.url.is_empty() {
            feed.url = old.feed.url;
        }
        if feed.episode_count <= 0 {
            feed.episode_count = old.feed.episode_count;
        }
        old.feed = feed;
        s.subs.insert(0, old);
        save(&mut s);
        return;
    }
    // Full: the oldest goes, rather than a star that does nothing.
    s.subs.truncate(MAX - 1);
    s.subs.insert(0, Entry { feed, settings: ShowSettings::default() });
    save(&mut s);
}

pub fn unfollow(feed_id: i64) {
    let removed = {
        let mut s = st();
        let Some(i) = s.subs.iter().position(|e| e.feed.id == feed_id) else { return };
        let removed = s.subs.remove(i);
        save(&mut s);
        removed.feed
    };
    // Its episodes may still be on the card: the podcast stays reachable.
    if podcastrss::is_id(feed_id) {
        keep_address(feed_id, &removed.url);
    }
}

/// In the order given, each ahead of the ones before it. How many were new.
pub fn follow_batch(feeds: &[Feed]) -> usize {
    let mut s = st();
    let mut added = 0;
    for f in feeds {
        if s.subs.len() >= MAX {
            break;
        }
        if f.id <= 0 || s.subs.iter().any(|e| e.feed.id == f.id) {
            continue;
        }
        podcastrss::remember(f.id, &f.url);
        s.subs.insert(0, Entry { feed: f.clone(), settings: ShowSettings::default() });
        added += 1;
    }
    if added > 0 {
        save(&mut s);
    }
    added
}

pub fn missing_urls(max: usize) -> Vec<i64> {
    st().subs.iter().filter(|e| e.feed.url.is_empty()).take(max).map(|e| e.feed.id).collect()
}

pub fn missing_details(max: usize) -> Vec<i64> {
    st().subs
        .iter()
        .filter(|e| e.feed.url.is_empty() || e.feed.episode_count <= 0)
        .take(max)
        .map(|e| e.feed.id)
        .collect()
}

pub fn set_url(feed_id: i64, url: &str) {
    if url.is_empty() {
        return;
    }
    let mut s = st();
    if let Some(e) = s.subs.iter_mut().find(|e| e.feed.id == feed_id) {
        if e.feed.url != url {
            e.feed.url = url.to_string();
            save(&mut s);
        }
    }
}

pub fn is_followed_url(url: &str) -> bool {
    !url.is_empty() && st().subs.iter().any(|e| !e.feed.url.is_empty() && e.feed.url == url)
}

/// Fills in what the stored entry lacks (address, count, author, image).
pub fn update(feed: &Feed) {
    if feed.id <= 0 {
        return;
    }
    let mut s = st();
    let Some(e) = s.subs.iter_mut().find(|e| e.feed.id == feed.id) else { return };
    let f = &mut e.feed;
    let mut changed = false;
    if f.url.is_empty() && !feed.url.is_empty() {
        f.url = feed.url.clone();
        changed = true;
    }
    if feed.episode_count > 0 && f.episode_count != feed.episode_count {
        f.episode_count = feed.episode_count;
        changed = true;
    }
    if f.author.is_empty() && !feed.author.is_empty() {
        f.author = feed.author.clone();
        changed = true;
    }
    if f.image.is_empty() && !feed.image.is_empty() {
        f.image = feed.image.clone();
        changed = true;
    }
    if changed {
        save(&mut s);
    }
}

/// Keeps a feed-read podcast's address across restarts.
pub fn keep_address(feed_id: i64, url: &str) {
    if !podcastrss::is_id(feed_id) || url.is_empty() {
        return;
    }
    let path = st().db_path.clone();
    let Some(db) = open_db(&path) else { return };
    db.busy_timeout(1000);
    if let Some(mut stmt) = db.prepare("INSERT OR REPLACE INTO PODCAST_RSS(id,url) VALUES(?,?)") {
        stmt.bind_i64(1, feed_id).bind_text(2, url);
        if stmt.step() != Step::Done {
            crate::log_err!("{WHO}: cannot keep a feed address: {}", db.errmsg());
        }
    };
}

/// The address of a podcast: the followed list, then the kept ones.
pub fn address(feed_id: i64) -> Option<String> {
    let path = {
        let s = st();
        if let Some(e) = s.subs.iter().find(|e| e.feed.id == feed_id && !e.feed.url.is_empty()) {
            return Some(e.feed.url.clone());
        }
        s.db_path.clone()
    };
    if !podcastrss::is_id(feed_id) {
        return None;
    }
    let db = open_db(&path)?;
    db.busy_timeout(1000);
    let mut url = None;
    if let Some(mut stmt) = db.prepare("SELECT url FROM PODCAST_RSS WHERE id=?") {
        stmt.bind_i64(1, feed_id);
        if stmt.step() == Step::Row {
            url = Some(stmt.text_or_empty(0)).filter(|u| !u.is_empty());
        }
    }
    url
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn follow_save_load_import() {
        let dir = std::env::temp_dir().join(format!("sonix-subs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".local")).unwrap();
        std::fs::write(dir.join(".local/podcast-subs.ini"), "# old\n7|Seven|A|img\nbad\n8|Eight\n").unwrap();
        let root = dir.to_str().unwrap();
        set_root(root);
        assert_eq!(list().iter().map(|f| f.id).collect::<Vec<_>>(), [7, 8]);
        assert!(dir.join(".local/podcast-subs.ini.importato").exists());

        follow(&Feed { id: 9, title: "Nine".into(), url: "http://9".into(), ..Default::default() });
        follow(&Feed { id: 7, title: "Seven again".into(), ..Default::default() });
        assert_eq!(list().iter().map(|f| f.id).collect::<Vec<_>>(), [7, 9, 8]);
        update(&Feed { id: 8, episode_count: 12, url: "http://8".into(), ..Default::default() });
        unfollow(9);

        let rss = podcastrss::feed_id("http://rss");
        keep_address(rss, "http://rss");
        set_root(root); // read back from disk
        let l = list();
        assert_eq!(l.iter().map(|f| f.id).collect::<Vec<_>>(), [7, 8]);
        assert_eq!((l[0].title.as_str(), l[1].episode_count, l[1].url.as_str()), ("Seven again", 12, "http://8"));
        assert_eq!(address(rss).as_deref(), Some("http://rss"));
        assert_eq!(missing_urls(10), [7]);
        set_root("");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
