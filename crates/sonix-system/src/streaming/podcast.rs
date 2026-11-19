//! `src/system/streaming/podcast.c`: Podcast Index, the catalogue behind the
//! Podcasts section (search, chart, episodes), signed with key + secret +
//! time. Feeds it does not have are read directly (podcastrss), with ids of
//! their own that every call here routes there. Everything blocks: workers only.

use super::{podcastrss, podcastsubs, streamkeys};
use crate::core::json::Doc;
use crate::core::lang::{tr, trf};
use crate::core::{config, sha1};
use crate::net::http;
use std::cell::{Cell, RefCell};

const API_DEFAULT: &str = "https://api.podcastindex.org/api/1.0";
const BODY_MAX: usize = 4 * 1024 * 1024;
const TIMEOUT_SECS: u32 = 15;
/// The directory's own ceiling for `max`.
const API_MAX: usize = 1000;
pub const PAGE_LIMIT: usize = 60;
pub const SKIP_SHORT: i32 = 10;
pub const SKIP_LONG: i32 = 30;
pub const SKIP_HUGE: i32 = 60;

/// A podcast: the feed, not an episode. Ids are 64-bit (Podcast Index numbers
/// episodes with eleven digits).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Feed {
    pub id: i64,
    pub title: String,
    pub author: String,
    pub image: String,
    /// The RSS feed; "" when not known.
    pub url: String,
    /// 0 when the catalogue does not say.
    pub episode_count: i32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Episode {
    pub id: i64,
    pub feed_id: i64,
    pub title: String,
    pub feed_title: String,
    pub image: String,
    /// The audio itself.
    pub enclosure: String,
    /// The declared type, for the extension.
    pub mime: String,
    /// Unix time, 0 when unknown.
    pub published: i64,
    pub duration_secs: i32,
}

thread_local! {
    static LAST_ERROR: RefCell<String> = const { RefCell::new(String::new()) };
    static LAST_RAW_COUNT: Cell<usize> = const { Cell::new(0) };
}

/// Why the last call on this thread failed, translated.
pub fn last_error() -> String {
    LAST_ERROR.with(|e| e.borrow().clone())
}

pub fn set_last_error(what: &str) {
    LAST_ERROR.with(|e| *e.borrow_mut() = what.to_string());
}

/// Entries in the last response before the unusable ones were dropped: the
/// count that says whether asking for more is worthwhile.
pub fn last_raw_count() -> usize {
    LAST_RAW_COUNT.with(|c| c.get())
}

pub(super) fn set_last_raw_count(n: usize) {
    LAST_RAW_COUNT.with(|c| c.set(n));
}

pub fn configured() -> bool {
    streamkeys::podcast_key().is_some() && streamkeys::podcast_secret().is_some()
}

fn api_base() -> String {
    config::main().get_or("podcast", "api_base", API_DEFAULT).to_string()
}

/// The interface language as the directory's codes.
fn interface_language_code() -> &'static str {
    const MAP: [(&str, &str); 12] = [
        ("Italiano", "it"),
        ("English", "en"),
        ("Deutsch", "de"),
        ("Français", "fr"),
        ("Español", "es"),
        ("Japanese", "ja"),
        ("Nederlands", "nl"),
        ("Polski", "pl"),
        ("Russian", "ru"),
        ("Chinese", "zh,zh-cn"),
        ("Português BR", "pt,pt-br"),
        ("Čeština", "cs"),
    ];
    let current = crate::core::lang::current();
    MAP.iter().find(|(n, _)| *n == current).map_or("en", |(_, c)| c)
}

fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// A year before 2020 means NTP has not run: the clock, not the keys.
fn clock_is_unset(secs: i64) -> bool {
    secs < 1_577_836_800
}

/// The signed request; the body, or None with the error set.
fn api_get(path: &str) -> Option<String> {
    let (Some(key), Some(secret)) = (streamkeys::podcast_key(), streamkeys::podcast_secret()) else {
        set_last_error(&tr("api_keys_unavailable"));
        return None;
    };
    let now = now_secs();
    let signature = sha1::sha1_hex(format!("{key}{secret}{now}").as_bytes());
    // The directory refuses requests without a User-Agent.
    let headers = format!(
        "X-Auth-Key: {key}\r\nX-Auth-Date: {now}\r\nAuthorization: {signature}\r\nUser-Agent: {}\r\n",
        http::USER_AGENT
    );
    let url = format!("{}{path}", api_base());
    // want_error_body: a 4xx comes back with the directory's explanation.
    let (body, status) = http::get_ex(&url, Some(&headers), true, BODY_MAX, TIMEOUT_SECS);
    let Some(body) = body else {
        if status >= 500 {
            set_last_error(&tr("podcast_the_podcast_directory_is_not_answering"));
        } else if status > 0 {
            set_last_error(&trf("podcast_directory_status", &[&status]));
        } else {
            let why = http::last_error().unwrap_or_default();
            set_last_error(&if why.is_empty() { tr("podcast_i_cannot_reach_the_podcast_directory") } else { why });
        }
        return None;
    };
    if status >= 400 {
        if status == 401 || status == 403 {
            set_last_error(&tr(if clock_is_unset(now) {
                "podcast_clock_behind"
            } else {
                "podcast_the_podcast_directory_refused_the_keys"
            }));
        } else {
            set_last_error(&trf("podcast_directory_status", &[&status]));
        }
        return None;
    }
    set_last_error("");
    Some(String::from_utf8_lossy(&body).into_owned())
}

fn read_feed(doc: &Doc, obj: usize) -> Feed {
    let s = |k: &str| doc.obj_str(obj, k).unwrap_or_default();
    // "artwork" is the square one the directory derives.
    let mut image = s("artwork");
    if image.is_empty() {
        image = s("image");
    }
    Feed {
        id: doc.obj_int(obj, "id", 0),
        title: s("title"),
        author: s("author"),
        image,
        url: s("url"),
        episode_count: doc.obj_int(obj, "episodeCount", 0) as i32,
    }
}

fn read_episode(doc: &Doc, obj: usize) -> Episode {
    let s = |k: &str| doc.obj_str(obj, k).unwrap_or_default();
    let mut image = s("image");
    if image.is_empty() {
        image = s("feedImage");
    }
    Episode {
        id: doc.obj_int(obj, "id", 0),
        feed_id: doc.obj_int(obj, "feedId", 0),
        title: s("title"),
        feed_title: s("feedTitle"),
        image,
        enclosure: s("enclosureUrl"),
        mime: s("enclosureType"),
        published: doc.obj_int(obj, "datePublished", 0),
        duration_secs: doc.obj_int(obj, "duration", 0) as i32,
    }
}

/// The items of `array_key` in a "status":"true" answer, read by `read`.
fn parse_list<T>(body: &str, array_key: &str, max: usize, read: impl Fn(&Doc, usize) -> Option<T>) -> Option<Vec<T>> {
    let Some(doc) = Doc::parse(body) else {
        set_last_error(&tr("podcast_directory_unparsable"));
        return None;
    };
    let root = doc.root();
    // 200 even when nothing was found: the truth is in "status".
    if doc.obj_str(root, "status").is_some_and(|s| s.starts_with(['f', 'F'])) {
        let description = doc.obj_str(root, "description").unwrap_or_default();
        set_last_error(&if description.is_empty() {
            tr("podcast_the_podcast_directory_found_nothing")
        } else {
            description
        });
        return None;
    }
    let mut out = Vec::new();
    if let Some(arr) = doc.get(root, array_key) {
        set_last_raw_count(doc.len(arr));
        for item in doc.items(arr) {
            if out.len() >= max {
                break;
            }
            if let Some(v) = read(&doc, item) {
                out.push(v);
            }
        }
    }
    Some(out)
}

fn fetch_feeds(path: &str, max: usize) -> Option<Vec<Feed>> {
    set_last_raw_count(0);
    let body = api_get(path)?;
    parse_list(&body, "feeds", max, |d, i| Some(read_feed(d, i)).filter(|f| f.id != 0 && !f.title.is_empty()))
}

fn fetch_episodes(path: &str, max: usize) -> Option<Vec<Episode>> {
    set_last_raw_count(0);
    let body = api_get(path)?;
    // An episode with no audio would be a row that does nothing.
    parse_list(&body, "items", max, |d, i| Some(read_episode(d, i)).filter(|e| e.id != 0 && !e.enclosure.is_empty()))
}

fn looks_like_address(q: &str) -> bool {
    let l = q.to_ascii_lowercase();
    l.starts_with("http://") || l.starts_with("https://")
}

/// By name; an address finds that podcast (the catalogue's, or the feed read).
pub fn search(query: &str, max: usize) -> Option<Vec<Feed>> {
    if query.is_empty() || max == 0 {
        return None;
    }
    if looks_like_address(query) {
        set_last_raw_count(1);
        if configured() {
            if let Ok(Some(f)) = feed_by_url(query) {
                return Some(vec![f]);
            }
        }
        let f = podcastrss::read_feed(query)?;
        podcastsubs::keep_address(f.id, query);
        return Some(vec![f]);
    }
    // No `clean`: explicit podcasts are the listener's choice.
    fetch_feeds(&format!("/search/byterm?q={}&max={}", http::url_encode(query), max.min(API_MAX)), max)
}

/// The chart in the interface language, English when that one is empty.
pub fn trending(max: usize) -> Option<Vec<Feed>> {
    if max == 0 {
        return None;
    }
    let lang = interface_language_code();
    let n = max.min(API_MAX);
    let got = fetch_feeds(&format!("/podcasts/trending?max={n}&lang={lang}"), max);
    if got.as_ref().is_some_and(|v| v.is_empty()) && lang != "en" {
        return fetch_feeds(&format!("/podcasts/trending?max={n}&lang=en"), max);
    }
    got
}

/// A feed read directly is found by its address: this run's, or the kept one.
fn rss_find(feed_id: i64) {
    if podcastrss::url_for(feed_id).is_none() {
        if let Some(url) = podcastsubs::address(feed_id) {
            podcastrss::remember(feed_id, &url);
        }
    }
}

/// A podcast's episodes, most recent first.
pub fn episodes(feed_id: i64, max: usize) -> Option<Vec<Episode>> {
    if feed_id <= 0 || max == 0 {
        return None;
    }
    if podcastrss::is_id(feed_id) {
        rss_find(feed_id);
        return podcastrss::episodes(feed_id, max);
    }
    fetch_episodes(&format!("/episodes/byfeedid?id={feed_id}&max={}", max.min(API_MAX)), max)
}

/// One object at `key`, or the error `gone`.
fn fetch_one<T>(path: &str, key: &str, gone: &str, read: impl Fn(&Doc, usize) -> T, ok: impl Fn(&T) -> bool) -> Option<T> {
    let body = api_get(path)?;
    let Some(doc) = Doc::parse(&body) else {
        set_last_error(&tr("podcast_directory_unparsable"));
        return None;
    };
    let found = doc.get(doc.root(), key).map(|o| read(&doc, o)).filter(|v| ok(v));
    if found.is_none() {
        set_last_error(&tr(gone));
    }
    found
}

pub fn feed(feed_id: i64) -> Option<Feed> {
    if feed_id <= 0 {
        return None;
    }
    if podcastrss::is_id(feed_id) {
        rss_find(feed_id);
        return podcastrss::feed(feed_id);
    }
    fetch_one(&format!("/podcasts/byfeedid?id={feed_id}"), "feed", "podcast_gone", read_feed, |f| f.id != 0)
}

/// By the feed's address, as OPML names it: Ok(Some) found, Ok(None) the
/// catalogue does not have it, Err when it could not be asked.
pub fn feed_by_url(url: &str) -> Result<Option<Feed>, ()> {
    if url.is_empty() {
        return Err(());
    }
    let body = api_get(&format!("/podcasts/byfeedurl?url={}", http::url_encode(url))).ok_or(())?;
    let Some(doc) = Doc::parse(&body) else {
        set_last_error(&tr("podcast_directory_unparsable"));
        return Err(());
    };
    // No match is "feed" as an empty array: no id.
    Ok(doc.get(doc.root(), "feed").map(|o| read_feed(&doc, o)).filter(|f| f.id > 0).map(|mut f| {
        if f.url.is_empty() {
            f.url = url.to_string();
        }
        f
    }))
}

pub fn episode(episode_id: i64) -> Option<Episode> {
    if episode_id <= 0 {
        return None;
    }
    // Read from a feed: only its feed knows it.
    if podcastrss::is_id(episode_id) {
        set_last_error(&tr("podcast_episode_gone"));
        return None;
    }
    fetch_one(&format!("/episodes/byid?id={episode_id}"), "episode", "podcast_episode_gone", read_episode, |e| {
        e.id != 0
    })
}

pub fn episode_in_feed(feed_id: i64, episode_id: i64) -> Option<Episode> {
    if podcastrss::is_id(episode_id) {
        rss_find(feed_id);
        return podcastrss::episode(feed_id, episode_id);
    }
    episode(episode_id)
}

// ---------------------------------------------------------------------------
// skip intervals, speed, stop at episode end ([podcast] in the config)
// ---------------------------------------------------------------------------

/// Only what the buttons can draw.
fn clamp_skip(v: i64) -> i32 {
    match v as i32 {
        SKIP_LONG => SKIP_LONG,
        SKIP_HUGE => SKIP_HUGE,
        _ => SKIP_SHORT,
    }
}

pub fn skip_back() -> i32 {
    clamp_skip(config::main().get_int("podcast", "skip_back", SKIP_SHORT as i64))
}

/// Thirty by default: a sponsor read.
pub fn skip_forward() -> i32 {
    clamp_skip(config::main().get_int("podcast", "skip_forward", SKIP_LONG as i64))
}

pub fn set_skip_back(seconds: i32) {
    config::main().set_int("podcast", "skip_back", clamp_skip(seconds as i64) as i64);
}

pub fn set_skip_forward(seconds: i32) {
    config::main().set_int("podcast", "skip_forward", clamp_skip(seconds as i64) as i64);
}

pub fn speed_permille() -> i32 {
    let v = config::main().get_int("podcast", "speed", 1000);
    if (250..=4000).contains(&v) {
        v as i32
    } else {
        1000
    }
}

pub fn set_speed_permille(permille: i32) {
    let v = if (250..=4000).contains(&permille) { permille } else { 1000 };
    config::main().set_int("podcast", "speed", v as i64);
}

pub fn speed() -> f64 {
    speed_permille() as f64 / 1000.0
}

pub fn stop_at_episode_end() -> bool {
    config::main().get_int("podcast", "stop_episode_end", 0) != 0
}

pub fn set_stop_at_episode_end(on: bool) {
    config::main().set_int("podcast", "stop_episode_end", on as i64);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists() {
        let body = r#"{"status":"true","count":3,"items":[
            {"id":16795090626,"feedId":5,"title":"A","enclosureUrl":"http://a.mp3","image":"","feedImage":"f.jpg"},
            {"id":2,"feedId":5,"title":"no audio","enclosureUrl":""},
            {"id":3,"feedId":5,"title":"C","enclosureUrl":"http://c.mp3","datePublished":1700000000}]}"#;
        let eps = parse_list(body, "items", 10, |d, i| {
            Some(read_episode(d, i)).filter(|e| e.id != 0 && !e.enclosure.is_empty())
        })
        .unwrap();
        assert_eq!(eps.len(), 2);
        assert_eq!(last_raw_count(), 3);
        assert_eq!((eps[0].id, eps[0].image.as_str()), (16795090626, "f.jpg"));
        assert_eq!(eps[1].published, 1700000000);
        assert!(parse_list(r#"{"status":"false","description":"nope"}"#, "feeds", 5, |_, _| Some(0)).is_none());
        assert_eq!(last_error(), "nope");
    }

    #[test]
    fn helpers() {
        assert_eq!(clamp_skip(30), 30);
        assert_eq!(clamp_skip(700), 10);
        assert!(clock_is_unset(0));
        assert!(!clock_is_unset(1_700_000_000));
        assert!(looks_like_address("HTTPS://x"));
    }
}
