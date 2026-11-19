//! `src/system/streaming/podcastrss.c`: podcasts read straight from their
//! RSS feed, for those the catalogue does not have. Ids made from the feed
//! address and the episode guid, above any the catalogue hands out, so the
//! rest of the section treats them like the catalogue's. Not a general XML
//! parser: elements found by name, CDATA skipped over. Blocks: workers only.

use super::podcast::{self, Episode, Feed};
use crate::core::lang::tr;
use crate::net::http;
use std::sync::Mutex;
use std::time::Instant;

pub const ID_BASE: i64 = 0x4000_0000_0000_0000;
const BODY_MAX: usize = 4 * 1024 * 1024;
const TIMEOUT_SECS: u32 = 20;
const MAX_ITEMS: usize = 1000;
/// How long the last feed read answers for itself.
const CACHE_SECS: u64 = 600;
/// Anything past a week is not a length but a typo.
const DURATION_MAX: f64 = 7.0 * 24.0 * 3600.0;

// ---------------------------------------------------------------------------
// ids
// ---------------------------------------------------------------------------

fn fnv1a(a: &str, b: Option<&str>) -> u64 {
    let mut h: u64 = 1469598103934665603;
    let mut eat = |byte: u8| {
        h ^= byte as u64;
        h = h.wrapping_mul(1099511628211);
    };
    a.bytes().for_each(&mut eat);
    if let Some(b) = b {
        eat(b'\n');
        b.bytes().for_each(&mut eat);
    }
    h
}

fn make_id(a: &str, b: Option<&str>) -> i64 {
    ID_BASE | (fnv1a(a, b) & (ID_BASE as u64 - 1)) as i64
}

pub fn is_id(id: i64) -> bool {
    id >= ID_BASE
}

pub fn feed_id(url: &str) -> i64 {
    make_id(url, None)
}

// ---------------------------------------------------------------------------
// where each feed is (this run)
// ---------------------------------------------------------------------------

static KNOWN: Mutex<Vec<(i64, String)>> = Mutex::new(Vec::new());

pub fn remember(feed_id: i64, url: &str) {
    if !is_id(feed_id) || url.is_empty() {
        return;
    }
    let mut k = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    if !k.iter().any(|(id, _)| *id == feed_id) {
        k.push((feed_id, url.to_string()));
    }
}

pub fn url_for(feed_id: i64) -> Option<String> {
    KNOWN.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(id, _)| *id == feed_id).map(|(_, u)| u.clone())
}

// ---------------------------------------------------------------------------
// reading the XML
// ---------------------------------------------------------------------------

/// The next '<' at or after `p` that opens markup, past any CDATA section.
fn next_markup(s: &[u8], mut p: usize, end: usize) -> Option<usize> {
    while p < end {
        let lt = p + s[p..end].iter().position(|&c| c == b'<')?;
        if s[lt..end].starts_with(b"<![CDATA[") {
            let stop = find_bytes(s, lt + 9, s.len(), b"]]>")?;
            if stop >= end {
                return None;
            }
            p = stop + 3;
            continue;
        }
        return Some(lt);
    }
    None
}

fn find_bytes(s: &[u8], from: usize, end: usize, needle: &[u8]) -> Option<usize> {
    s.get(from..end)?.windows(needle.len()).position(|w| w == needle).map(|i| from + i)
}

/// The next start tag `name` ("<name" then '>', '/' or space).
fn find_tag(s: &[u8], mut p: usize, end: usize, name: &str) -> Option<usize> {
    let n = name.len();
    while p < end {
        let lt = next_markup(s, p, end)?;
        if lt + 1 + n >= end {
            return None;
        }
        if &s[lt + 1..lt + 1 + n] == name.as_bytes() {
            let c = s[lt + 1 + n];
            if c == b'>' || c == b'/' || c.is_ascii_whitespace() {
                return Some(lt);
            }
        }
        p = lt + 1;
    }
    None
}

/// The end tag "</name>" from p on.
fn find_end(s: &[u8], mut p: usize, end: usize, name: &str) -> Option<usize> {
    let close = format!("</{name}>");
    while p < end {
        let lt = next_markup(s, p, end)?;
        if lt + close.len() > end {
            return None;
        }
        if s[lt..].starts_with(close.as_bytes()) {
            return Some(lt);
        }
        p = lt + 1;
    }
    None
}

/// Character references, the five XML entities and a few feeds use anyway.
fn decode_entities(s: &str) -> String {
    const NAMED: [(&str, &str); 13] = [
        ("amp", "&"),
        ("lt", "<"),
        ("gt", ">"),
        ("quot", "\""),
        ("apos", "'"),
        ("nbsp", " "),
        ("rsquo", "\u{2019}"),
        ("lsquo", "\u{2018}"),
        ("rdquo", "\u{201D}"),
        ("ldquo", "\u{201C}"),
        ("ndash", "\u{2013}"),
        ("mdash", "\u{2014}"),
        ("hellip", "\u{2026}"),
    ];
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let semi = rest.find(';').filter(|&i| i <= 10);
        let decoded = semi.and_then(|semi| {
            let body = &rest[1..semi];
            let text = if let Some(num) = body.strip_prefix('#') {
                let code = match num.strip_prefix(['x', 'X']) {
                    Some(h) => u32::from_str_radix(leading(h, |c| c.is_ascii_hexdigit()), 16).ok(),
                    None => leading(num, |c| c.is_ascii_digit()).parse().ok(),
                };
                code.filter(|c| *c > 0).and_then(char::from_u32).map(String::from)
            } else {
                NAMED.iter().find(|(n, _)| *n == body).map(|(_, t)| t.to_string())
            };
            text.map(|t| (t, semi + 1))
        });
        match decoded {
            Some((t, skip)) => {
                out.push_str(&t);
                rest = &rest[skip..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn leading(s: &str, f: impl Fn(char) -> bool) -> &str {
    &s[..s.find(|c: char| !f(c)).unwrap_or(s.len())]
}

/// Whitespace runs to one space, none at either end.
fn squeeze(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The text of the element whose start tag is at `tag`, CDATA as it is.
fn element_text(s: &[u8], tag: usize, end: usize, name: &str) -> Option<String> {
    let gt = tag + s[tag..end].iter().position(|&c| c == b'>')?;
    if gt > 0 && s[gt - 1] == b'/' {
        return None;
    }
    let body = gt + 1;
    let close = find_end(s, body, end, name)?;
    let mut raw = Vec::with_capacity(close - body);
    let mut p = body;
    while p < close {
        if s[p..close].starts_with(b"<![CDATA[") {
            let stop = find_bytes(s, p + 9, s.len(), b"]]>").filter(|&x| x <= close).unwrap_or(close);
            raw.extend_from_slice(&s[p + 9..stop.max(p + 9)]);
            p = stop + 3;
            continue;
        }
        raw.push(s[p]);
        p += 1;
    }
    let text = squeeze(&decode_entities(&String::from_utf8_lossy(&raw)));
    (!text.is_empty()).then_some(text)
}

/// An attribute of the start tag at `tag`.
fn tag_attribute(s: &[u8], tag: usize, end: usize, attr: &str) -> Option<String> {
    let gt = tag + s[tag..end].iter().position(|&c| c == b'>')?;
    let n = attr.len();
    let mut p = tag;
    while p + n + 2 < gt {
        if !s[p].is_ascii_whitespace() || &s[p + 1..p + 1 + n] != attr.as_bytes() {
            p += 1;
            continue;
        }
        let mut q = p + 1 + n;
        while q < gt && s[q].is_ascii_whitespace() {
            q += 1;
        }
        if s.get(q) != Some(&b'=') {
            p += 1;
            continue;
        }
        q += 1;
        while q < gt && s[q].is_ascii_whitespace() {
            q += 1;
        }
        let quote = s[q];
        if quote != b'"' && quote != b'\'' {
            p += 1;
            continue;
        }
        let v = q + 1;
        let stop = v + s[v..gt].iter().position(|&c| c == quote)?;
        let text = squeeze(&decode_entities(&String::from_utf8_lossy(&s[v..stop])));
        return (!text.is_empty()).then_some(text);
    }
    None
}

fn first_text(s: &[u8], p: usize, end: usize, name: &str) -> Option<String> {
    let tag = find_tag(s, p, end, name)?;
    element_text(s, tag, end, name)
}

// ---------------------------------------------------------------------------
// dates and lengths
// ---------------------------------------------------------------------------

/// Days since 1970-01-01 of a civil date (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// timegm, normalising like it does (month 0..11 here, day may overflow).
fn timegm(y: i64, mon0: i64, d: i64, h: i64, mi: i64, s: i64) -> i64 {
    let y = y + mon0.div_euclid(12);
    let m = mon0.rem_euclid(12) + 1;
    days_from_civil(y, m, 1) * 86400 + (d - 1) * 86400 + h * 3600 + mi * 60 + s
}

fn month_of(s: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    let head = s.get(..3)?.to_ascii_lowercase();
    MONTHS.iter().position(|m| *m == head).map(|i| i as i64)
}

/// "+0200", "-0500", "GMT", "EST".
fn zone_offset(z: &str) -> i64 {
    if let Some(sign @ ('+' | '-')) = z.chars().next() {
        let hhmm: i64 = leading(&z[1..], |c| c.is_ascii_digit()).parse().unwrap_or(0);
        let secs = hhmm / 100 * 3600 + hhmm % 100 * 60;
        return if sign == '-' { -secs } else { secs };
    }
    const ZONES: [(&str, i64); 8] =
        [("EST", -5), ("EDT", -4), ("CST", -6), ("CDT", -5), ("MST", -7), ("MDT", -6), ("PST", -8), ("PDT", -7)];
    let head = z.get(..3).map(str::to_ascii_uppercase).unwrap_or_default();
    ZONES.iter().find(|(n, _)| *n == head).map_or(0, |(_, h)| h * 3600)
}

/// Leading integers separated by the given characters, as sscanf reads them.
fn ints(s: &str, seps: &[char], max: usize) -> Vec<i64> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while out.len() < max {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let start = i;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        let digits = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == digits {
            break;
        }
        out.push(s[start..i].parse().unwrap_or(0));
        match s[i..].chars().next() {
            Some(c) if seps.contains(&c) => i += c.len_utf8(),
            _ => break,
        }
    }
    out
}

/// RFC 822 as RSS has it, or ISO 8601. 0 when neither.
pub fn parse_date(s: &str) -> i64 {
    // "%d-%d-%dT%d:%d:%d"
    let iso = ints(s, &['-', 'T', ':'], 6);
    if iso.len() >= 3 && iso[0] > 1900 {
        let g = |i: usize| iso.get(i).copied().unwrap_or(0);
        return timegm(g(0), g(1) - 1, g(2), g(3), g(4), g(5));
    }
    let p = s.find(',').map_or(s, |i| &s[i + 1..]);
    let mut words = p.split_whitespace();
    let Some(d) = words.next().and_then(|w| leading(w, |c| c.is_ascii_digit()).parse::<i64>().ok()) else {
        return 0;
    };
    let month = words.next().unwrap_or("");
    let Some(mut y) = words.next().and_then(|w| leading(w, |c| c.is_ascii_digit()).parse::<i64>().ok()) else {
        return 0;
    };
    let clock = ints(words.next().unwrap_or(""), &[':'], 3);
    let zone = words.next().unwrap_or("");
    let Some(m) = month_of(month) else { return 0 };
    if y < 100 {
        y += if y < 70 { 2000 } else { 1900 };
    }
    let g = |i: usize| clock.get(i).copied().unwrap_or(0);
    timegm(y, m, d, g(0), g(1), g(2)) - zone_offset(zone)
}

/// atof: the leading number of `s`.
fn atof(s: &str) -> f64 {
    let t = s.trim_start();
    let end = t
        .char_indices()
        .find(|&(i, c)| !(c.is_ascii_digit() || c == '.' || (i == 0 && (c == '-' || c == '+'))))
        .map_or(t.len(), |x| x.0);
    t[..end].parse().unwrap_or(0.0)
}

/// "1:02:03", "62:03" or "3723". 0 past a week.
pub fn parse_duration(s: &str) -> i32 {
    let total = if !s.contains(':') {
        atof(s)
    } else {
        let mut total = 0.0;
        for part in s.split(':') {
            total = total * 60.0 + atof(part);
            if total > DURATION_MAX {
                break;
            }
        }
        total
    };
    if total > 0.0 && total <= DURATION_MAX {
        total as i32
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// one feed
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Parsed {
    feed: Feed,
    episodes: Vec<Episode>,
}

/// itunes:image (square) before the RSS <image>.
fn channel_image(s: &[u8], head: usize, end: usize) -> String {
    if let Some(v) = find_tag(s, head, end, "itunes:image").and_then(|t| tag_attribute(s, t, end, "href")) {
        return v;
    }
    find_tag(s, head, end, "image")
        .and_then(|image| {
            let stop = find_end(s, image, end, "image")?;
            first_text(s, image, stop, "url")
        })
        .unwrap_or_default()
}

/// The first <title> not inside <image>.
fn channel_title(s: &[u8], head: usize, end: usize) -> String {
    let image = find_tag(s, head, end, "image");
    let image_end = image.and_then(|i| find_end(s, i, end, "image"));
    let mut tag = find_tag(s, head, end, "title");
    if let (Some(t), Some(i), Some(ie)) = (tag, image, image_end) {
        if t > i && t < ie {
            tag = find_tag(s, ie, end, "title");
        }
    }
    tag.and_then(|t| element_text(s, t, end, "title")).unwrap_or_default()
}

fn parse(url: &str, s: &[u8]) -> Option<Parsed> {
    let end = s.len();
    let channel = find_tag(s, 0, end, "channel")?;
    let first_item = find_tag(s, channel, end, "item");
    let head_end = first_item.unwrap_or(end);
    let mut feed = Feed {
        id: feed_id(url),
        url: url.to_string(),
        title: channel_title(s, channel, head_end),
        author: first_text(s, channel, head_end, "itunes:author")
            .or_else(|| first_text(s, channel, head_end, "author"))
            .unwrap_or_default(),
        image: channel_image(s, channel, head_end),
        episode_count: 0,
    };
    if feed.title.is_empty() {
        return None;
    }
    let mut episodes = Vec::new();
    let mut item = first_item;
    while let Some(start) = item {
        if episodes.len() >= MAX_ITEMS {
            break;
        }
        let Some(item_end) = find_end(s, start, end, "item") else { break }; // cut by the size limit
        let enclosure = find_tag(s, start, item_end, "enclosure");
        if let Some((enc, audio)) = enclosure.and_then(|e| Some((e, tag_attribute(s, e, item_end, "url")?))) {
            // The guid names an episode for good; the audio stands in.
            let guid = first_text(s, start, item_end, "guid").unwrap_or_else(|| audio.chars().take(255).collect());
            let title = first_text(s, start, item_end, "title").unwrap_or_else(|| feed.title.clone());
            let image = find_tag(s, start, item_end, "itunes:image")
                .and_then(|t| tag_attribute(s, t, item_end, "href"))
                .unwrap_or_else(|| feed.image.clone());
            episodes.push(Episode {
                id: make_id(url, Some(&guid)),
                feed_id: feed.id,
                title,
                feed_title: feed.title.clone(),
                image,
                enclosure: audio,
                mime: tag_attribute(s, enc, item_end, "type").unwrap_or_default(),
                published: first_text(s, start, item_end, "pubDate").map_or(0, |t| parse_date(&t)),
                duration_secs: first_text(s, start, item_end, "itunes:duration").map_or(0, |t| parse_duration(&t)),
            });
        }
        item = find_tag(s, item_end, end, "item");
    }
    feed.episode_count = episodes.len() as i32;
    // Newest first, as the catalogue lists them (stable, like qsort's ties).
    episodes.sort_by(|a, b| b.published.cmp(&a.published));
    Some(Parsed { feed, episodes })
}

fn fetch(url: &str) -> Option<Parsed> {
    let headers = format!("User-Agent: {}\r\n", http::USER_AGENT);
    let (body, _) = http::get_ex(url, Some(&headers), false, BODY_MAX, TIMEOUT_SECS);
    let Some(body) = body else {
        let why = http::last_error().unwrap_or_default();
        podcast::set_last_error(&if why.is_empty() { tr("podcast_rss_unreachable") } else { why });
        return None;
    };
    let parsed = parse(url, &body);
    if parsed.is_none() {
        podcast::set_last_error(&tr("podcast_rss_not_a_feed"));
    }
    parsed
}

// ---------------------------------------------------------------------------
// the last feed read
// ---------------------------------------------------------------------------

static CACHE: Mutex<Option<(Parsed, Instant)>> = Mutex::new(None);

fn cache_store(fresh: Parsed) {
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((fresh, Instant::now()));
}

/// The feed `feed_id`, read now unless the cache has it, given to `f`.
fn with_cached<T>(feed_id: i64, f: impl FnOnce(&Parsed) -> T) -> Option<T> {
    {
        let c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((p, at)) = c.as_ref() {
            if p.feed.id == feed_id && at.elapsed().as_secs() < CACHE_SECS {
                return Some(f(p));
            }
        }
    }
    let Some(url) = url_for(feed_id) else {
        podcast::set_last_error(&tr("podcast_gone"));
        return None;
    };
    let fresh = fetch(&url)?;
    let answer = (fresh.feed.id == feed_id).then(|| f(&fresh));
    cache_store(fresh);
    if answer.is_none() {
        podcast::set_last_error(&tr("podcast_gone"));
    }
    answer
}

/// Reads the feed at `url`; None with podcast::last_error() set.
pub fn read_feed(url: &str) -> Option<Feed> {
    if url.is_empty() {
        return None;
    }
    let fresh = fetch(url)?;
    let feed = fresh.feed.clone();
    remember(feed.id, url);
    cache_store(fresh);
    Some(feed)
}

/// The episodes, up to `max`; the raw count is what the page compares.
pub fn episodes(feed_id: i64, max: usize) -> Option<Vec<Episode>> {
    podcast::set_last_raw_count(0);
    if max == 0 {
        return None;
    }
    let list = with_cached(feed_id, |p| p.episodes.iter().take(max).cloned().collect::<Vec<_>>())?;
    podcast::set_last_raw_count(list.len());
    Some(list)
}

pub fn feed(feed_id: i64) -> Option<Feed> {
    with_cached(feed_id, |p| p.feed.clone())
}

pub fn episode(feed_id: i64, episode_id: i64) -> Option<Episode> {
    let found = with_cached(feed_id, |p| p.episodes.iter().find(|e| e.id == episode_id).cloned())?;
    if found.is_none() {
        podcast::set_last_error(&tr("podcast_that_episode_is_gone"));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const FEED: &str = r#"<?xml version="1.0"?><rss><channel>
      <image><title>Logo</title><url>http://x/rss.jpg</url></image>
      <title>My &amp; <![CDATA[Show]]></title>
      <itunes:author>Ann</itunes:author>
      <itunes:image href="http://x/sq.jpg"/>
      <item><title>Old</title><guid>g1</guid><pubDate>Wed, 09 Oct 2024 06:00:00 +0200</pubDate>
        <enclosure url="http://x/1.mp3" type="audio/mpeg" length="1"/><itunes:duration>1:02:03</itunes:duration></item>
      <item><title>No audio</title></item>
      <item><description><![CDATA[<item><title>fake</title></item>]]></description>
        <enclosure url='http://x/2.mp3'/><pubDate>2025-01-02T03:04:05Z</pubDate></item>
    </channel></rss>"#;

    #[test]
    fn reads_a_feed() {
        let p = parse("http://x/feed", FEED.as_bytes()).unwrap();
        assert_eq!(p.feed.title, "My & Show");
        assert_eq!(p.feed.author, "Ann");
        assert_eq!(p.feed.image, "http://x/sq.jpg");
        assert!(is_id(p.feed.id));
        assert_eq!(p.episodes.len(), 2);
        let (new, old) = (&p.episodes[0], &p.episodes[1]);
        assert_eq!(new.enclosure, "http://x/2.mp3");
        assert_eq!(new.title, "My & Show"); // no title of its own
        assert_eq!(new.published, 1735787045);
        assert_eq!(old.published, 1728446400);
        assert_eq!(old.duration_secs, 3723);
        assert_eq!(old.id, make_id("http://x/feed", Some("g1")));
        assert_eq!(old.image, "http://x/sq.jpg");
    }

    #[test]
    fn small_parts() {
        assert_eq!(decode_entities("a&#233;&#x41;&rsquo;&bogus;&"), "aéA\u{2019}&bogus;&");
        assert_eq!(squeeze("  a \n b  "), "a b");
        assert_eq!(parse_duration("3723"), 3723);
        assert_eq!(parse_duration("62:03"), 3723);
        assert_eq!(parse_duration("9999999"), 0);
        assert_eq!(parse_date("Mon, 1 Jan 24 00:00:00 EST"), 1704085200);
        assert_eq!(parse_date("nonsense"), 0);
        assert!(!is_id(16795090626));
    }
}
