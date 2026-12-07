//! The engine against a proxy in memory, and once over real HTTP against the
//! same proxy behind a local TCP listener.

use super::download::tests::tmpdir;
use super::engine::*;
use super::events::EventKind;
use super::model::{quote, Progress};
use super::network::tests::FakeDevice;
use super::platform::Applied;
use super::store::{Dir, LocalProgress};
use super::transport::{DlHead, HttpTransport, NetError, Reply, Transport};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;

// ---------------------------------------------------------------------------
// the proxy
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct PItem {
    json: String,
    files: Vec<Vec<u8>>,
}

#[derive(Default)]
struct ProxyState {
    items: BTreeMap<String, PItem>,
    /// (seq, op, item id); compacted: an item appears once, at its latest seq.
    log: Vec<(i64, &'static str, String)>,
    seq: i64,
    events: BTreeSet<String>,
    event_posts: u32,
    lose_event_reply_once: bool,
    downloads: u32,
    fail_downloads_after: Option<u32>,
    budget: Option<u64>,
    forget_cursors: bool,
    auth_seen: Vec<String>,
    /// (version, body of GET /v1/playlists); None: a proxy without playlists.
    playlists: Option<(String, String)>,
    playlist_gets: u32,
    /// GET /v1/changes calls so far; the one numbered here fails (no network).
    changes_calls: u32,
    fail_changes_at: Option<u32>,
    /// A batch holding an event for this item is refused with 400.
    bad_event_item: Option<String>,
    /// Bodies of POST /v1/sync.
    sync_posts: Vec<String>,
    /// This provider answers 409 (locked until its owner signs in).
    locked: Option<String>,
    /// Bodies of POST /v1/pair; wrong codes so far.
    pair_bodies: Vec<String>,
    pair_fails: u32,
    /// The device id is paired to another user.
    pair_owned_elsewhere: bool,
    /// Playlist checkboxes of the content view.
    selected: BTreeMap<String, bool>,
    /// The virtual list (provider "p").
    virtual_ids: Vec<String>,
}

const PAIR_CODE: &str = "610249";

#[derive(Default)]
struct Proxy(Mutex<ProxyState>);

fn sha_hex(d: &[u8]) -> String {
    let mut h = crate::core::sha256::Sha256::new();
    h.update(d);
    h.finalize_hex()
}

fn item_json(id: &str, kind: &str, title: &str, extra: &str, files: &[Vec<u8>], progress: Option<Progress>) -> String {
    let files: Vec<String> = files
        .iter()
        .enumerate()
        .map(|(i, f)| format!("{{\"index\":{i},\"path\":\"/v1/items/{id}/files/{i}\",\"size\":{},\"suffix\":\"mp3\",\"duration_ms\":10000,\"sha256\":\"{}\"}}", f.len(), sha_hex(f)))
        .collect();
    format!(
        "{{\"id\":{},\"kind\":\"{kind}\",\"provider_id\":\"p\",\"title\":{},\"has_cover\":false,\"chapters\":[],\"play_count\":0,{extra}\"files\":[{}],\"progress\":{}}}",
        quote(id),
        quote(title),
        files.join(","),
        progress.map_or("null".into(), |p| format!("{{\"position_ms\":{},\"finished\":{},\"updated_at_ms\":{}}}", p.position_ms, p.finished, p.updated_at_ms))
    )
}

impl Proxy {
    fn put(&self, id: &str, kind: &str, title: &str, extra: &str, files: Vec<Vec<u8>>, progress: Option<Progress>) {
        self.put_in("p", id, kind, title, extra, files, progress);
    }

    /// An item of another provider.
    #[allow(clippy::too_many_arguments)]
    fn put_in(&self, provider: &str, id: &str, kind: &str, title: &str, extra: &str, files: Vec<Vec<u8>>, progress: Option<Progress>) {
        let mut s = self.0.lock().unwrap();
        let op = if s.items.contains_key(id) { "update" } else { "add" };
        let json = item_json(id, kind, title, extra, &files, progress).replace("\"provider_id\":\"p\"", &format!("\"provider_id\":{}", quote(provider)));
        s.items.insert(id.into(), PItem { json, files });
        s.seq += 1;
        let seq = s.seq;
        s.log.retain(|(_, _, i)| i != id);
        s.log.push((seq, op, id.into()));
    }

    /// The proxy's `files[].file_name` for the (single) file of `id`.
    fn set_file_name(&self, id: &str, name: &str) {
        let mut s = self.0.lock().unwrap();
        let it = s.items.get_mut(id).unwrap();
        it.json = it.json.replacen("\"suffix\":\"mp3\"", &format!("\"suffix\":\"mp3\",\"file_name\":{}", quote(name)), 1);
    }

    /// `playlists`: (subscription, kind, name, item ids, definition JSON);
    /// an empty subscription is sent as null (a virtual list).
    fn set_playlists(&self, version: &str, playlists: &[(&str, &str, &str, &[&str], Option<&str>)]) {
        let rows: Vec<String> = playlists
            .iter()
            .map(|(sub, kind, name, ids, def)| {
                format!(
                    "{{\"subscription_id\":{},\"kind\":\"{kind}\",\"name\":{},\"provider_id\":\"nd\",\"source_id\":\"src_{sub}\",\"item_ids\":[{}],\"definition\":{}}}",
                    if sub.is_empty() { "null".to_string() } else { quote(sub) },
                    quote(name),
                    ids.iter().map(|i| quote(i)).collect::<Vec<_>>().join(","),
                    def.unwrap_or("null")
                )
            })
            .collect();
        let body = format!("{{\"version\":{},\"playlists\":[{}]}}", quote(version), rows.join(","));
        self.0.lock().unwrap().playlists = Some((version.to_string(), body));
    }

    fn remove(&self, id: &str) {
        let mut s = self.0.lock().unwrap();
        s.items.remove(id);
        s.seq += 1;
        let seq = s.seq;
        s.log.retain(|(_, _, i)| i != id);
        s.log.push((seq, "remove", id.into()));
    }

    fn header(headers: &str, name: &str) -> Option<String> {
        crate::net::http::header_value(headers, name)
    }

    /// (status, extra headers, body)
    fn handle(&self, method: &str, path: &str, headers: &str, body: &str) -> (i32, String, Vec<u8>) {
        let mut s = self.0.lock().unwrap();
        if let Some(a) = Self::header(headers, "Authorization") {
            s.auth_seen.push(a);
        }
        let (route, query) = path.split_once('?').unwrap_or((path, ""));
        let q = |k: &str| query.split('&').find_map(|kv| kv.strip_prefix(&format!("{k}="))).and_then(|v| v.parse::<i64>().ok());
        let json = |st: i32, b: String| (st, String::new(), b.into_bytes());
        match (method, route) {
            ("GET", "/v1/capabilities") => json(200, "{\"api_version\":\"1\"}".into()),
            ("GET", "/v1/device") => json(200, format!("{{\"storage_budget_bytes\":{}}}", s.budget.map_or("null".into(), |b| b.to_string()))),
            ("GET", "/v1/changes") => {
                s.changes_calls += 1;
                if s.fail_changes_at == Some(s.changes_calls) {
                    return (-1, String::new(), Vec::new());
                }
                let since = q("since").unwrap_or(0);
                let limit = q("limit").unwrap_or(200) as usize;
                if since > s.seq || (since > 0 && std::mem::take(&mut s.forget_cursors)) {
                    return json(200, format!("{{\"cursor\":{},\"reset\":true,\"has_more\":true,\"changes\":[]}}", since));
                }
                let mut changes = Vec::new();
                let mut cursor = since;
                let pending: Vec<_> = s.log.iter().filter(|(seq, _, _)| *seq > since).cloned().collect();
                for (seq, op, id) in pending.iter().take(limit) {
                    let item = if *op == "remove" { "null".to_string() } else { s.items[id].json.clone() };
                    changes.push(format!("{{\"seq\":{seq},\"op\":\"{op}\",\"item_id\":{},\"item\":{item}}}", quote(id)));
                    cursor = *seq;
                }
                let has_more = pending.len() > limit;
                let version = s.playlists.as_ref().map_or(String::new(), |(v, _)| format!(",\"playlists_version\":{}", quote(v)));
                json(200, format!("{{\"cursor\":{cursor},\"reset\":false,\"has_more\":{has_more},\"changes\":[{}]{version}}}", changes.join(",")))
            }
            ("GET", "/v1/playlists") if s.playlists.is_some() => {
                s.playlist_gets += 1;
                let body = s.playlists.as_ref().unwrap().1.clone();
                json(200, body)
            }
            ("POST", "/v1/events") => {
                s.event_posts += 1;
                let d = crate::core::json::Doc::parse(body).unwrap();
                if let Some(bad) = &s.bad_event_item {
                    if d.items(d.get(d.root(), "events").unwrap()).any(|e| d.obj_str(e, "item_id").as_deref() == Some(bad.as_str())) {
                        return json(400, "{\"error\":{\"code\":\"bad_request\",\"message\":\"x\"}}".into());
                    }
                }
                let mut acc = Vec::new();
                let mut dup = Vec::new();
                for e in d.items(d.get(d.root(), "events").unwrap()) {
                    let id = d.obj_str(e, "event_id").unwrap();
                    if s.events.insert(id.clone()) {
                        acc.push(quote(&id));
                    } else {
                        dup.push(quote(&id));
                    }
                }
                if std::mem::take(&mut s.lose_event_reply_once) {
                    return (502, String::new(), Vec::new());
                }
                json(200, format!("{{\"accepted\":[{}],\"duplicates\":[{}],\"rejected\":[]}}", acc.join(","), dup.join(",")))
            }
            ("POST", "/v1/pair") => {
                s.pair_bodies.push(body.to_string());
                if s.pair_fails >= 3 {
                    return json(429, "{\"error\":{\"code\":\"rate_limited\",\"message\":\"x\"}}".into());
                }
                let d = crate::core::json::Doc::parse(body).unwrap();
                if d.obj_str(d.root(), "code").as_deref() != Some(PAIR_CODE) {
                    s.pair_fails += 1;
                    return json(401, "{\"error\":{\"code\":\"unauthorized\",\"message\":\"x\"}}".into());
                }
                if s.pair_owned_elsewhere {
                    return json(409, "{\"error\":{\"code\":\"conflict\",\"message\":\"x\"}}".into());
                }
                let id = d.obj_str(d.root(), "device_id").unwrap();
                json(200, format!("{{\"device_id\":{},\"name\":\"Peters HiBy R1\",\"device_type\":\"hiby-r1\",\"owner\":\"peter\",\"token\":\"tok-1\"}}", quote(&id)))
            }
            ("POST", "/v1/sync") => {
                s.sync_posts.push(body.to_string());
                if s.locked.as_ref().is_some_and(|l| body.contains(&quote(l))) {
                    return json(409, "{\"error\":{\"code\":\"conflict\",\"message\":\"locked\"}}".into());
                }
                let version = s.playlists.as_ref().map_or("null".into(), |(v, _)| quote(v));
                json(200, format!("{{\"resolved\":1,\"errors\":[],\"playlists_version\":{version}}}"))
            }
            ("GET", "/v1/providers") => json(
                200,
                r#"{"providers":[{"id":"p","type":"navidrome","name":"Home music","media_kinds":["music"],"locked":false,"last_error":null,"selected_playlists":0,"virtual_items":0},
                {"id":"q","type":"audiobookshelf","name":"Books","media_kinds":["audiobook","podcast"],"locked":true,"last_error":null,"selected_playlists":0,"virtual_items":0}]}"#
                    .into(),
            ),
            (m, r) if r.starts_with("/v1/providers/") => {
                let parts: Vec<&str> = r.split('/').collect(); // "", v1, providers, id, what, sub
                let (prov, what, sub) = (parts.get(3).copied().unwrap_or(""), parts.get(4).copied().unwrap_or(""), parts.get(5).copied());
                if s.locked.as_deref() == Some(prov) || prov == "q" {
                    return json(409, "{\"error\":{\"code\":\"conflict\",\"message\":\"locked\"}}".into());
                }
                let in_v = |s: &ProxyState, id: &str, j: &str| format!("{},\"in_virtual\":{}}}", &j[..j.len() - 1], s.virtual_ids.iter().any(|v| v == id));
                match (m, what, sub) {
                    ("GET", "playlists", None) => {
                        let sel = |id: &str| s.selected.get(id).copied().unwrap_or(false);
                        json(200, format!(
                            "{{\"playlists\":[{{\"id\":\"col_1\",\"kind\":\"playlist\",\"name\":\"Road trip\",\"item_count\":40,\"selected\":{}}},{{\"id\":\"spl_1\",\"kind\":\"smart\",\"name\":\"Fresh\",\"item_count\":null,\"selected\":{}}}]}}",
                            sel("col_1"),
                            sel("spl_1")
                        ))
                    }
                    ("PUT", "playlists", Some(pl)) => {
                        let on = body.contains("true");
                        s.selected.insert(pl.to_string(), on);
                        json(200, format!("{{\"selected\":{on}}}"))
                    }
                    ("GET", "search", None) => {
                        let q = query.split('&').find_map(|kv| kv.strip_prefix("q=")).unwrap_or("").to_lowercase();
                        let hits: Vec<String> = s.items.iter().filter(|(_, i)| i.json.to_lowercase().contains(&q)).map(|(id, i)| in_v(&s, id, &i.json)).collect();
                        json(200, format!("{{\"items\":[{}],\"collections\":[]}}", hits.join(",")))
                    }
                    ("GET", "virtual", None) => {
                        let items: Vec<String> = s.virtual_ids.iter().filter_map(|id| s.items.get(id)).map(|i| i.json.clone()).collect();
                        json(200, format!("{{\"items\":[{}],\"entries\":[]}}", items.join(",")))
                    }
                    ("PUT", "virtual", Some(id)) => {
                        if !s.virtual_ids.iter().any(|v| v == id) {
                            s.virtual_ids.push(id.to_string());
                        }
                        json(204, String::new())
                    }
                    ("DELETE", "virtual", Some(id)) => {
                        let before = s.virtual_ids.len();
                        s.virtual_ids.retain(|v| v != id);
                        if before == s.virtual_ids.len() {
                            return json(404, "{\"error\":{\"code\":\"not_found\",\"message\":\"x\"}}".into());
                        }
                        json(204, String::new())
                    }
                    _ => json(404, "{\"error\":{\"code\":\"not_found\",\"message\":\"x\"}}".into()),
                }
            }
            ("GET", r) if r.starts_with("/v1/items/") => {
                let parts: Vec<&str> = r.split('/').collect(); // "", v1, items, id, files, n
                let (Some(id), Some(n)) = (parts.get(3), parts.get(5).and_then(|n| n.parse::<usize>().ok())) else {
                    return json(404, "{}".into());
                };
                let Some(data) = s.items.get(*id).and_then(|i| i.files.get(n)).cloned() else { return json(404, "{}".into()) };
                s.downloads += 1;
                if s.fail_downloads_after.is_some_and(|k| s.downloads > k) {
                    return (-1, String::new(), Vec::new());
                }
                let etag = format!("\"{}\"", sha_hex(&data));
                let from = Self::header(headers, "Range").and_then(|r| r.strip_prefix("bytes=").and_then(|v| v.trim_end_matches('-').parse::<usize>().ok()));
                match from {
                    Some(f) if f < data.len() => (206, format!("Content-Range: bytes {f}-{}/{}\r\nETag: {etag}\r\n", data.len() - 1, data.len()), data[f..].to_vec()),
                    Some(_) => (416, String::new(), Vec::new()),
                    None => (200, format!("ETag: {etag}\r\nX-Content-SHA256: {}\r\n", sha_hex(&data)), data),
                }
            }
            _ => json(404, "{\"error\":{\"code\":\"not_found\",\"message\":\"x\"}}".into()),
        }
    }
}

impl Transport for Proxy {
    fn get(&self, path: &str, headers: &str) -> Result<Reply, NetError> {
        let (st, _, b) = self.handle("GET", path, headers, "");
        if st < 0 {
            return Err(NetError::Network);
        }
        Ok(Reply { status: st, body: String::from_utf8(b).unwrap() })
    }
    fn post(&self, path: &str, body: &str) -> Result<Reply, NetError> {
        let (st, _, b) = self.handle("POST", path, "", body);
        if st == 502 {
            return Err(NetError::Network); // the reply lost
        }
        Ok(Reply { status: st, body: String::from_utf8(b).unwrap() })
    }
    fn send(&self, method: &str, path: &str, body: Option<&str>) -> Result<Reply, NetError> {
        let (st, _, b) = self.handle(method, path, "", body.unwrap_or(""));
        Ok(Reply { status: st, body: String::from_utf8(b).unwrap() })
    }
    fn download(&self, path: &str, from: u64, _: Option<&str>, sink: &mut dyn FnMut(&DlHead, &[u8]) -> bool) -> Result<DlHead, NetError> {
        let h = if from > 0 { format!("Range: bytes={from}-\r\n") } else { String::new() };
        let (st, hdr, body) = self.handle("GET", path, &h, "");
        if st < 0 {
            return Err(NetError::Network);
        }
        let head = DlHead {
            status: st,
            content_length: Some(body.len() as u64),
            total: None,
            etag: crate::net::http::header_value(&hdr, "ETag"),
            sha256: crate::net::http::header_value(&hdr, "X-Content-SHA256"),
        };
        if (st == 200 || st == 206) && !body.is_empty() && !sink(&head, &body) {
            return Err(NetError::Stopped);
        }
        Ok(head)
    }
}

// ---------------------------------------------------------------------------
// harness
// ---------------------------------------------------------------------------

struct Env {
    root: PathBuf,
    layout: Layout,
    core: Mutex<Core>,
    dev: FakeDevice,
    cancel: AtomicBool,
    cfg: Settings,
}

impl Env {
    fn new(name: &str) -> Env {
        let root = tmpdir(name);
        let layout = Layout::new(&root.to_string_lossy());
        let core = Mutex::new(Core::new(Some(Dir(root.join(".local/sync"))), "t1"));
        Env { root, layout, core, dev: FakeDevice::new(true), cancel: AtomicBool::new(false), cfg: Settings { keep_free_bytes: 0, ..Settings::default() } }
    }

    fn run(&self, tr: &dyn Transport) -> (Result<(), RunError>, Summary) {
        self.run_with(tr, &self.cfg)
    }

    /// A provider's own sync button.
    fn run_only(&self, tr: &dyn Transport, provider: &str) -> (Result<(), RunError>, Summary) {
        self.run_with(tr, &Settings { only_provider: Some(provider.into()), ..self.cfg.clone() })
    }

    fn run_with(&self, tr: &dyn Transport, cfg: &Settings) -> (Result<(), RunError>, Summary) {
        let eng = Engine { tr, p: &self.dev, core: &self.core, layout: &self.layout, cfg, cancel: &self.cancel, report: &|_, _, _| {} };
        let mut sum = Summary::default();
        let r = eng.run(&mut sum);
        (r, sum)
    }

    /// As after a restart: the state read back from the card.
    fn reload(&mut self, epoch: &str) {
        self.core = Mutex::new(Core::new(Some(Dir(self.root.join(".local/sync"))), epoch));
    }

    fn p(&self, rel: &str) -> PathBuf {
        rel.split('/').fold(self.root.clone(), |p, c| p.join(c))
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn track(p: &Proxy, id: &str, title: &str, data: &[u8]) {
    p.put(id, "track", title, "\"artist\":\"Art\",\"album\":\"Alb\",\"track_no\":1,", vec![data.to_vec()], None);
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[test]
fn delta_applies_downloads_and_persists_cursor() {
    let mut env = Env::new("delta");
    let px = Proxy::default();
    track(&px, "itm_t", "Song", b"music-bytes");
    px.put("itm_b", "audiobook", "Book", "\"author\":\"Au\",", vec![b"part-one".to_vec(), b"part-two!".to_vec()], None);
    px.put("itm_p", "podcast_episode", "Ep 1", "\"album\":\"Show\",", vec![b"pod".to_vec()], None);

    let (r, sum) = env.run(&px);
    assert_eq!(r, Ok(()));
    assert_eq!((sum.added, sum.files), (3, 4));
    assert!(sum.changed.music && sum.changed.audiobooks && sum.changed.podcasts);
    assert_eq!(std::fs::read(env.p("Sync/Music/Art/Alb/01 Song [p-itm_t].mp3")).unwrap(), b"music-bytes");
    assert_eq!(std::fs::read(env.p("Sync/Audiobooks/Au/Book/001 Book [p-itm_b-0].mp3")).unwrap(), b"part-one");
    assert_eq!(std::fs::read(env.p("Sync/Audiobooks/Au/Book/002 Book [p-itm_b-1].mp3")).unwrap(), b"part-two!");
    assert_eq!(std::fs::read(env.p("Sync/Podcasts/Show/Ep 1 [p-itm_p].mp3")).unwrap(), b"pod");
    assert_eq!(env.core.lock().unwrap().state.cursor, 3);

    // Restarted: cursor and files known; nothing again.
    env.reload("t2");
    assert_eq!(env.core.lock().unwrap().state.cursor, 3);
    let before = px.0.lock().unwrap().downloads;
    let (r, sum) = env.run(&px);
    assert_eq!(r, Ok(()));
    assert_eq!(sum.files, 0);
    assert_eq!(px.0.lock().unwrap().downloads, before);
}

#[test]
fn update_remove_and_playing_file_is_deferred() {
    let env = Env::new("update");
    let px = Proxy::default();
    track(&px, "itm_a", "A", b"one");
    track(&px, "itm_b", "B", b"two");
    assert_eq!(env.run(&px).0, Ok(()));

    // A new version of A; B gone; while A plays.
    let a = env.p("Sync/Music/Art/Alb/01 A [p-itm_a].mp3");
    *env.dev.playing.lock().unwrap() = Some(a.to_string_lossy().into());
    track(&px, "itm_a", "A", b"one-v2");
    px.remove("itm_b");
    let (r, sum) = env.run(&px);
    assert_eq!(r, Ok(()));
    assert_eq!(sum.removed, 1);
    assert!(!env.p("Sync/Music/Art/Alb/01 B [p-itm_b].mp3").exists());
    assert_eq!(std::fs::read(&a).unwrap(), b"one", "the playing file is not replaced");
    assert_eq!(sum.deferred, 1);

    // Playback moved on: the new version lands.
    *env.dev.playing.lock().unwrap() = None;
    let (_, sum) = env.run(&px);
    assert_eq!(sum.files, 1);
    assert_eq!(std::fs::read(&a).unwrap(), b"one-v2");

    // Removed while playing: deleted only once it stops.
    *env.dev.playing.lock().unwrap() = Some(a.to_string_lossy().into());
    px.remove("itm_a");
    let _ = env.run(&px);
    assert!(a.exists());
    assert_eq!(env.core.lock().unwrap().state.deferred_deletes.len(), 1);
    *env.dev.playing.lock().unwrap() = None;
    let _ = env.run(&px);
    assert!(!a.exists());
    assert!(!env.p("Sync/Music/Art").exists(), "empty folders pruned");
    assert!(env.p("Sync/Music").exists(), "the top folder stays");
}

#[test]
fn paging_and_reset_reconcile() {
    let mut env = Env::new("paging");
    let px = Proxy::default();
    for i in 0..(PAGE_LIMIT + 5) {
        track(&px, &format!("itm_{i:03}"), &format!("T{i:03}"), &[i as u8]);
    }
    let (r, sum) = env.run(&px);
    assert_eq!(r, Ok(()));
    assert_eq!(sum.added, PAGE_LIMIT + 5);
    assert_eq!(env.core.lock().unwrap().state.items.len(), (PAGE_LIMIT + 5) as usize);

    // The proxy lost its memory (restored DB) and one item is gone there.
    {
        let mut s = px.0.lock().unwrap();
        s.items.remove("itm_000");
        s.log.retain(|(_, _, id)| id != "itm_000");
        s.forget_cursors = true;
    }
    env.reload("t3");
    let (r, sum) = env.run(&px);
    assert_eq!(r, Ok(()));
    assert_eq!(sum.removed, 1);
    assert!(!env.p("Sync/Music/Art/Alb/01 T000 [p-itm_000].mp3").exists());
    assert!(env.p("Sync/Music/Art/Alb/01 T001 [p-itm_001].mp3").exists());
    assert_eq!(sum.files, 0, "known files are not fetched again");
}

#[test]
fn network_drop_keeps_cursor_and_resumes() {
    let mut env = Env::new("drop");
    let px = Proxy::default();
    for i in 0..4 {
        track(&px, &format!("itm_{i}"), &format!("S{i}"), format!("data-{i}").as_bytes());
    }
    px.0.lock().unwrap().fail_downloads_after = Some(2);
    let (r, sum) = env.run(&px);
    assert_eq!(r, Err(RunError::Network));
    assert_eq!(sum.files, 2);
    assert_eq!(env.core.lock().unwrap().state.cursor, 4, "the delta was applied before the downloads");

    px.0.lock().unwrap().fail_downloads_after = None;
    env.reload("t4");
    let (r, sum) = env.run(&px);
    assert_eq!(r, Ok(()));
    assert_eq!(sum.files, 2);
    for i in 0..4 {
        assert!(env.p(&format!("Sync/Music/Art/Alb/01 S{i} [p-itm_{i}].mp3")).exists());
    }
}

#[test]
fn events_upload_batched_and_idempotent() {
    let env = Env::new("events");
    let px = Proxy::default();
    track(&px, "itm_t", "Song", b"x");
    px.put("itm_b", "audiobook", "Book", "\"author\":\"Au\",", vec![vec![1; 4], vec![2; 4]], None);
    assert_eq!(env.run(&px).0, Ok(()));
    let song = env.p("Sync/Music/Art/Alb/01 Song [p-itm_t].mp3").to_string_lossy().into_owned();
    let part2 = env.p("Sync/Audiobooks/Au/Book/002 Book [p-itm_b-1].mp3").to_string_lossy().into_owned();
    {
        let mut c = env.core.lock().unwrap();
        c.note_started(&song, 1000, 0);
        c.note_started(&song, 1001, 10); // same play: once
        c.note_counted(&song, 2000);
        c.note_position(&part2, 3.0, false, false, 3000, 0);
        c.note_position(&part2, 4.0, false, false, 3500, 1000); // within the minute: no event
        c.note_position(&part2, 5.0, false, true, 4000, 2000); // pause: at once
        c.note_counted("/not/synced.mp3", 1);
        for i in 0..(EVENT_BATCH as i64 + 20) {
            c.events.append(EventKind::PlayStarted, "itm_t", 5000 + i);
        }
        let ev: Vec<_> = c.events.pending().iter().take(4).map(|e| e.kind).collect();
        assert_eq!(
            ev,
            vec![
                EventKind::PlayStarted,
                EventKind::PlayFinished,
                EventKind::Progress { position_ms: 13_000, finished: false },
                EventKind::Progress { position_ms: 15_000, finished: false }
            ]
        );
    }
    let queued = env.core.lock().unwrap().events.len();

    // The first reply is lost: the batch goes again and counts once.
    px.0.lock().unwrap().lose_event_reply_once = true;
    assert_eq!(env.run(&px).0, Err(RunError::Network));
    assert_eq!(env.core.lock().unwrap().events.len(), queued);
    let (r, sum) = env.run(&px);
    assert_eq!(r, Ok(()));
    assert_eq!(sum.events_sent as usize, queued);
    assert!(env.core.lock().unwrap().events.is_empty());
    let s = px.0.lock().unwrap();
    assert_eq!(s.events.len(), queued, "every event once on the server");
    assert!(s.event_posts >= 3, "batches of {EVENT_BATCH}");
}

#[test]
fn progress_conflict_rule() {
    let remote = Progress { position_ms: 5000, finished: false, updated_at_ms: 100 };
    assert!(adopt_remote(None, &remote));
    assert!(adopt_remote(Some(&LocalProgress { position_ms: 1, finished: false, at_ms: 99 }), &remote));
    assert!(!adopt_remote(Some(&LocalProgress { position_ms: 0, finished: true, at_ms: 100 }), &remote), "a stale position never undoes finished");

    let env = Env::new("progress");
    let px = Proxy::default();
    px.put("itm_b", "audiobook", "Book", "", vec![vec![1; 3]], Some(Progress { position_ms: 7000, finished: false, updated_at_ms: 500 }));
    // Heard locally later than the server's state: kept.
    env.core.lock().unwrap().progress.insert("itm_b".into(), LocalProgress { position_ms: 9000, finished: true, at_ms: 600 });
    let _ = env.run(&px);
    assert!(env.dev.applied.lock().unwrap().is_empty());

    // Listened elsewhere afterwards: taken over.
    px.put("itm_b", "audiobook", "Book", "", vec![vec![1; 3]], Some(Progress { position_ms: 2000, finished: false, updated_at_ms: 700 }));
    *env.dev.apply_answer.lock().unwrap() = Applied::Later; // the book is loaded
    let _ = env.run(&px);
    assert!(env.dev.applied.lock().unwrap().is_empty());
    assert!(env.core.lock().unwrap().state.items["itm_b"].remote_progress.is_some(), "kept for later");
    *env.dev.apply_answer.lock().unwrap() = Applied::Done;
    let _ = env.run(&px);
    assert_eq!(env.dev.applied.lock().unwrap().as_slice(), &[("itm_b".to_string(), Progress { position_ms: 2000, finished: false, updated_at_ms: 700 })]);
    let c = env.core.lock().unwrap();
    assert!(c.state.items["itm_b"].remote_progress.is_none());
    assert_eq!(c.progress["itm_b"].at_ms, 700);
}

#[test]
fn budget_and_free_space_stop_downloads_not_the_sync() {
    let mut env = Env::new("budget");
    let px = Proxy::default();
    track(&px, "itm_1", "One", &[1; 10]);
    track(&px, "itm_2", "Two", &[2; 10]);
    px.0.lock().unwrap().budget = Some(15);
    let (r, sum) = env.run(&px);
    assert_eq!(r, Ok(()));
    assert_eq!((sum.files, sum.skipped_space, sum.pending_files), (1, 1, 1));

    px.0.lock().unwrap().budget = None;
    env.dev.free = Some(5);
    let (_, sum) = env.run(&px);
    assert_eq!((sum.files, sum.skipped_space), (0, 1));
}

#[test]
fn low_battery_and_cancel_stop_cleanly() {
    let env = Env::new("battery");
    let px = Proxy::default();
    track(&px, "itm_1", "One", b"1");
    *env.dev.battery.lock().unwrap() = Some(5);
    assert_eq!(env.run(&px).0, Err(RunError::LowBattery));
    *env.dev.charging.lock().unwrap() = true;
    assert_eq!(env.run(&px).0, Ok(()), "on the charger the level does not matter");

    env.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(env.run(&px).0, Err(RunError::Cancelled));
}

#[test]
fn deleted_on_player_is_reported_and_forgotten() {
    let env = Env::new("deleted");
    let px = Proxy::default();
    px.put("itm_b", "audiobook", "Book", "\"author\":\"Au\",", vec![vec![1; 3], vec![2; 3]], None);
    let _ = env.run(&px);
    let p1 = env.p("Sync/Audiobooks/Au/Book/001 Book [p-itm_b-0].mp3");
    std::fs::remove_file(&p1).unwrap();
    env.core.lock().unwrap().note_deleted(&p1.to_string_lossy(), 77);
    assert!(!env.p("Sync/Audiobooks/Au/Book/002 Book [p-itm_b-1].mp3").exists(), "the whole item goes");
    let c = env.core.lock().unwrap();
    assert!(c.state.items.is_empty());
    assert_eq!(c.events.pending().last().unwrap().kind, EventKind::RemovedLocally);
}

#[test]
fn the_users_own_files_outside_the_sync_folder_are_never_touched() {
    let env = Env::new("foreign");
    std::fs::create_dir_all(env.p("Music/Art/Alb")).unwrap();
    std::fs::write(env.p("Music/Art/Alb/01 Song.mp3"), b"the user's own").unwrap();
    std::fs::write(env.p("Music/Art/Alb/01 Copy.mp3"), b"synced").unwrap();
    let px = Proxy::default();
    track(&px, "itm_t", "Song", b"synced");
    let (r, sum) = env.run(&px);
    assert_eq!(r, Ok(()));
    assert_eq!(sum.files, 1, "an equal file outside Sync is not taken over");
    assert_eq!(std::fs::read(env.p("Sync/Music/Art/Alb/01 Song [p-itm_t].mp3")).unwrap(), b"synced");
    px.remove("itm_t");
    assert_eq!(env.run(&px).0, Ok(()));
    assert!(!env.p("Sync/Music/Art").exists());
    assert_eq!(std::fs::read(env.p("Music/Art/Alb/01 Song.mp3")).unwrap(), b"the user's own");
    assert_eq!(std::fs::read(env.p("Music/Art/Alb/01 Copy.mp3")).unwrap(), b"synced");
}

#[test]
fn equal_titles_of_two_providers_do_not_collide_and_the_proxys_name_is_used() {
    let env = Env::new("names");
    let px = Proxy::default();
    track(&px, "itm_1", "Same", b"from p");
    px.put_in("q", "itm_2", "track", "Same", "\"artist\":\"Art\",\"album\":\"Alb\",\"track_no\":1,", vec![b"from q".to_vec()], None);
    px.put("itm_f", "track", "Ignored", "\"artist\":\"Air\",\"album\":\"Moon Safari\",", vec![b"f".to_vec()], None);
    px.set_file_name("itm_f", "01 La femme d'argent [p-itm_f].flac");
    px.put("itm_g", "track", "G", "\"artist\":\"Air\",", vec![b"g".to_vec()], None);
    px.set_file_name("itm_g", "Bad:Name?.ogg");
    let (r, _) = env.run(&px);
    assert_eq!(r, Ok(()));
    assert_eq!(std::fs::read(env.p("Sync/Music/Art/Alb/01 Same [p-itm_1].mp3")).unwrap(), b"from p");
    assert_eq!(std::fs::read(env.p("Sync/Music/Art/Alb/01 Same [q-itm_2].mp3")).unwrap(), b"from q");
    assert_eq!(std::fs::read(env.p("Sync/Music/Air/Moon Safari/01 La femme d'argent [p-itm_f].flac")).unwrap(), b"f");
    assert_eq!(std::fs::read(env.p("Sync/Music/Air/Bad-Name [p-itm_g].ogg")).unwrap(), b"g", "the tag is added, the name made safe");
}

#[test]
fn files_of_the_old_layout_are_moved_not_fetched_again() {
    let mut env = Env::new("migrate");
    // What the sync before the Sync folder left: two of its files and one
    // the user had (adopted).
    for (f, b) in [("Music/Art/Alb/01 Keep.mp3", &b"keep-bytes"[..]), ("Music/Art/Alb/01 Gone.mp3", b"gone"), ("Music/Mine/01 Mine.mp3", b"mine")] {
        std::fs::create_dir_all(env.p(f).parent().unwrap()).unwrap();
        std::fs::write(env.p(f), b).unwrap();
    }
    let file = |p: &str, b: &[u8], adopted: bool| {
        format!(
            "{{\"index\":0,\"path\":{},\"size\":{},\"sha256\":\"{}\",\"duration_ms\":null,\"done\":true{}}}",
            quote(&env.p(p).to_string_lossy()),
            b.len(),
            sha_hex(b),
            if adopted { ",\"adopted\":true" } else { "" }
        )
    };
    let old = format!(
        r#"{{"version":1,"cursor":9,"reconcile":false,"deferred_deletes":[],"items":[
        {{"id":"itm_k","kind":"track","title":"Keep","has_cover":false,"remote_progress":null,"meta":null,"files":[{}]}},
        {{"id":"itm_g","kind":"track","title":"Gone","has_cover":false,"remote_progress":null,"meta":null,"files":[{}]}},
        {{"id":"itm_m","kind":"track","title":"Mine","has_cover":false,"remote_progress":null,"meta":null,"files":[{}]}}]}}"#,
        file("Music/Art/Alb/01 Keep.mp3", b"keep-bytes", false),
        file("Music/Art/Alb/01 Gone.mp3", b"gone", false),
        file("Music/Mine/01 Mine.mp3", b"mine", true)
    );
    std::fs::create_dir_all(env.root.join(".local/sync")).unwrap();
    std::fs::write(env.root.join(".local/sync/state.json"), old).unwrap();
    env.reload("m1");
    assert_eq!(env.core.lock().unwrap().state.legacy.len(), 3);

    let px = Proxy::default();
    track(&px, "itm_k", "Keep", b"keep-bytes");
    track(&px, "itm_m", "Mine", b"mine");
    let (r, sum) = env.run(&px);
    assert_eq!(r, Ok(()));
    assert_eq!((sum.migrated, sum.files), (1, 1), "Keep moved; Mine (the user's) fetched anew");
    assert_eq!(px.0.lock().unwrap().downloads, 1);
    assert_eq!(std::fs::read(env.p("Sync/Music/Art/Alb/01 Keep [p-itm_k].mp3")).unwrap(), b"keep-bytes");
    assert!(!env.p("Music/Art/Alb/01 Gone.mp3").exists(), "not delivered again: deleted");
    assert!(!env.p("Music/Art").exists(), "its emptied folders too");
    assert_eq!(std::fs::read(env.p("Music/Mine/01 Mine.mp3")).unwrap(), b"mine", "an adopted file is only forgotten");
    let c = env.core.lock().unwrap();
    assert!(c.state.legacy.is_empty() && !c.state.reconcile);
    drop(c);
    env.reload("m2");
    assert!(env.core.lock().unwrap().state.legacy.is_empty(), "written as version 2");
}

#[test]
fn a_file_retagged_to_the_same_size_is_fetched_again() {
    let env = Env::new("retag");
    let px = Proxy::default();
    track(&px, "itm_r", "R", b"old tags");
    assert_eq!(env.run(&px).0, Ok(()));
    let f = env.p("Sync/Music/Art/Alb/01 R [p-itm_r].mp3");
    assert_eq!(std::fs::read(&f).unwrap(), b"old tags");

    // Rewritten upstream: same size, and the proxy has no hash for it yet.
    track(&px, "itm_r", "R", b"new tags");
    {
        let mut s = px.0.lock().unwrap();
        let it = s.items.get_mut("itm_r").unwrap();
        it.json = it.json.replace(&format!("\"sha256\":\"{}\"", sha_hex(b"new tags")), "\"sha256\":null");
    }
    let (r, sum) = env.run(&px);
    assert_eq!(r, Ok(()));
    assert_eq!(sum.files, 1);
    assert_eq!(std::fs::read(&f).unwrap(), b"new tags");

    // Nothing new since: not fetched once more.
    track(&px, "itm_r", "R", b"new tags");
    {
        let mut s = px.0.lock().unwrap();
        let it = s.items.get_mut("itm_r").unwrap();
        it.json = it.json.replace(&format!("\"sha256\":\"{}\"", sha_hex(b"new tags")), "\"sha256\":null");
    }
    assert_eq!(env.run(&px).1.files, 0);
}

#[test]
fn a_file_removed_while_playing_goes_once_it_stops() {
    let env = Env::new("deferred");
    let px = Proxy::default();
    track(&px, "itm_a", "A", b"old");
    assert_eq!(env.run(&px).0, Ok(()));
    let a = env.p("Sync/Music/Art/Alb/01 A [p-itm_a].mp3");
    *env.dev.playing.lock().unwrap() = Some(a.to_string_lossy().into());
    px.remove("itm_a");
    track(&px, "itm_a2", "A", b"new one");
    assert_eq!(env.run(&px).0, Ok(()));
    assert_eq!(std::fs::read(&a).unwrap(), b"old", "still playing");
    let a2 = env.p("Sync/Music/Art/Alb/01 A [p-itm_a2].mp3");
    assert_eq!(std::fs::read(&a2).unwrap(), b"new one", "a name of its own, no (2)");

    // Playback stops: the old file goes, the new one stays.
    *env.dev.playing.lock().unwrap() = None;
    assert_eq!(env.run(&px).0, Ok(()));
    assert!(!a.exists());
    assert_eq!(std::fs::read(&a2).unwrap(), b"new one");
}
#[test]
fn an_interrupted_full_list_is_read_again_from_the_start() {
    let mut env = Env::new("reconcile-cut");
    let px = Proxy::default();
    for i in 0..(PAGE_LIMIT + 5) {
        track(&px, &format!("itm_{i:03}"), &format!("T{i:03}"), &[i as u8]);
    }
    assert_eq!(env.run(&px).0, Ok(()));
    {
        let mut s = px.0.lock().unwrap();
        s.items.remove("itm_204");
        s.log.retain(|(_, _, id)| id != "itm_204");
        s.forget_cursors = true;
        // The reset answer, the first page, then the link drops.
        s.fail_changes_at = Some(s.changes_calls + 3);
    }
    assert_eq!(env.run(&px).0, Err(RunError::Network));
    {
        let c = env.core.lock().unwrap();
        assert!(c.state.reconcile);
        assert_eq!(c.state.cursor, 0, "not the first page's cursor");
    }
    px.0.lock().unwrap().fail_changes_at = None;
    env.reload("t5");
    let (r, sum) = env.run(&px);
    assert_eq!(r, Ok(()));
    assert_eq!(sum.removed, 1);
    assert!(!env.p("Sync/Music/Art/Alb/01 T204 [p-itm_204].mp3").exists());
    let c = env.core.lock().unwrap();
    assert!(!c.state.reconcile);
    assert_eq!(c.state.cursor, PAGE_LIMIT as i64 + 4, "the last page's cursor");
}

#[test]
fn a_new_address_reads_the_full_list() {
    let env = Env::new("new-url");
    let px = Proxy::default();
    track(&px, "itm_1", "One", b"1");
    track(&px, "itm_2", "Two", b"2");
    assert_eq!(env.run(&px).0, Ok(()));
    // Another server knows only one of them (what set_url leaves behind).
    let other = Proxy::default();
    track(&other, "itm_2", "Two", b"2");
    {
        let mut c = env.core.lock().unwrap();
        c.state.cursor = 0;
        c.state.reconcile = true;
    }
    let (r, sum) = env.run(&other);
    assert_eq!(r, Ok(()));
    assert_eq!(sum.removed, 1);
    assert!(!env.p("Sync/Music/Art/Alb/01 One [p-itm_1].mp3").exists());
    assert!(env.p("Sync/Music/Art/Alb/01 Two [p-itm_2].mp3").exists());
}

#[test]
fn an_event_the_proxy_refuses_does_not_block_the_rest() {
    let env = Env::new("bad-event");
    let px = Proxy::default();
    track(&px, "itm_t", "Song", b"x");
    {
        let mut c = env.core.lock().unwrap();
        for i in 0..7 {
            c.events.append(EventKind::PlayStarted, "itm_t", 1000 + i);
        }
        c.events.append(EventKind::PlayStarted, "itm_bad", 2000);
        for i in 0..5 {
            c.events.append(EventKind::PlayStarted, "itm_t", 3000 + i);
        }
    }
    px.0.lock().unwrap().bad_event_item = Some("itm_bad".into());
    let (r, sum) = env.run(&px);
    assert_eq!(r, Ok(()));
    assert_eq!(sum.events_sent, 12);
    assert!(env.core.lock().unwrap().events.is_empty());
    assert_eq!(px.0.lock().unwrap().events.len(), 12);
}

#[test]
fn a_file_removed_over_usb_is_fetched_again() {
    let env = Env::new("usb-removed");
    let px = Proxy::default();
    track(&px, "itm_1", "One", b"one!");
    assert_eq!(env.run(&px).0, Ok(()));
    let f = env.p("Sync/Music/Art/Alb/01 One [p-itm_1].mp3");
    std::fs::remove_file(&f).unwrap();
    let (r, sum) = env.run(&px);
    assert_eq!(r, Ok(()));
    assert_eq!(sum.files, 1);
    assert_eq!(std::fs::read(&f).unwrap(), b"one!");
}

#[test]
fn a_file_fetched_before_the_state_was_written_is_not_fetched_again() {
    let mut env = Env::new("unsaved-done");
    let px = Proxy::default();
    track(&px, "itm_1", "One", b"one!");
    assert_eq!(env.run(&px).0, Ok(()));
    // As if the power went before the state was written.
    {
        let mut c = env.core.lock().unwrap();
        c.state.items.get_mut("itm_1").unwrap().files[0].done = false;
        c.save_state();
    }
    env.reload("t6");
    let before = px.0.lock().unwrap().downloads;
    let (r, sum) = env.run(&px);
    assert_eq!(r, Ok(()));
    assert_eq!((sum.files, px.0.lock().unwrap().downloads), (0, before));
    assert!(env.core.lock().unwrap().state.items["itm_1"].files[0].done);
}

#[test]
fn deleting_on_the_player_writes_the_state_once_quiet() {
    let mut env = Env::new("deleted-lazy");
    let px = Proxy::default();
    track(&px, "itm_1", "One", b"1");
    track(&px, "itm_2", "Two", b"2");
    assert_eq!(env.run(&px).0, Ok(()));
    {
        let mut c = env.core.lock().unwrap();
        c.note_deleted(&env.p("Sync/Music/Art/Alb/01 One [p-itm_1].mp3").to_string_lossy(), 5);
        c.note_deleted(&env.p("Sync/Music/Art/Alb/01 Two [p-itm_2].mp3").to_string_lossy(), 6);
        assert!(c.dirty);
        c.flush();
        assert!(!c.dirty);
    }
    env.reload("t7");
    assert!(env.core.lock().unwrap().state.items.is_empty());
}

#[test]
fn pairing_with_the_code_and_its_failures() {
    use super::{pair_with_code, valid_code, Outcome};
    assert!(valid_code("012345") && !valid_code("12345") && !valid_code("12345a") && !valid_code("1234567"));
    let px = Proxy::default();
    assert_eq!(pair_with_code(&px, "111111", "sonix-abc"), Err(Outcome::PairingRejected), "wrong or expired: ask again");
    let p = pair_with_code(&px, PAIR_CODE, "sonix-abc").unwrap();
    assert_eq!((p.name.as_str(), p.owner.as_str(), p.token.as_str(), p.device_id.as_str()), ("Peters HiBy R1", "peter", "tok-1", "sonix-abc"));
    {
        let s = px.0.lock().unwrap();
        assert_eq!(s.pair_bodies.last().unwrap(), &format!(r#"{{"code":"{PAIR_CODE}","device_id":"sonix-abc","model":"HiBy R1","client_version":"{}"}}"#, super::CLIENT_VERSION));
        assert!(s.auth_seen.is_empty(), "no token before pairing");
    }
    px.0.lock().unwrap().pair_owned_elsewhere = true;
    assert_eq!(pair_with_code(&px, PAIR_CODE, "sonix-abc"), Err(Outcome::PairingConflict), "another user's device");
    for _ in 0..2 {
        assert_eq!(pair_with_code(&px, "000000", "sonix-abc"), Err(Outcome::PairingRejected));
    }
    assert_eq!(pair_with_code(&px, PAIR_CODE, "sonix-abc"), Err(Outcome::PairingWait), "too many wrong codes: wait");
    assert_eq!(Outcome::PairingWait.key(), "sync_result_pairing_wait");
}
#[test]
fn schedule_rules() {
    let cfg = super::Config {
        enabled: true,
        url: "http://x".into(),
        device_name: "n".into(),
        owner: "o".into(),
        token: "t".into(),
        schedule: true,
        schedule_minute: 23 * 60,
        charging_only: true,
        min_battery: 30,
        budget_mb: 0,
        verify_hash: true,
    };
    let now = 1_700_000_000_000;
    assert!(super::schedule_due(&cfg, Some(23 * 60 + 5), now, 0, true, Some(10)));
    assert!(super::schedule_due(&cfg, Some(60), now, 0, true, None), "the window crosses midnight");
    assert!(!super::schedule_due(&cfg, Some(3 * 60), now, 0, true, None), "after the window");
    assert!(!super::schedule_due(&cfg, Some(23 * 60 + 5), now, 0, false, Some(90)), "charging only");
    assert!(!super::schedule_due(&cfg, Some(23 * 60 + 5), now, now - 3600_000, true, None), "synced an hour ago");
    assert!(!super::schedule_due(&cfg, None, now, 0, true, None), "clock not set");
    let any = super::Config { charging_only: false, ..cfg };
    assert!(super::schedule_due(&any, Some(23 * 60), now, 0, false, Some(50)));
    assert!(!super::schedule_due(&any, Some(23 * 60), now, 0, false, Some(20)), "low battery");
    assert_eq!(super::normalize_url(" 192.168.1.2:8086/ "), "http://192.168.1.2:8086");
    assert!(super::valid_device_id("sonix-0123abcd") && !super::valid_device_id("a b"));
}

// ---------------------------------------------------------------------------
// playlists
// ---------------------------------------------------------------------------

fn names(env: &Env, now: i64) -> Vec<(String, bool, Vec<String>)> {
    env.core.lock().unwrap().resolved_playlists(now).into_iter().map(|p| (p.name, p.smart, p.entries.into_iter().map(|e| e.title).collect())).collect()
}

#[test]
fn playlists_stored_with_version_and_resolved_to_card_files() {
    let mut env = Env::new("playlists");
    let px = Proxy::default();
    track(&px, "itm_a", "Alpha", b"a");
    track(&px, "itm_b", "Beta", b"b");
    px.put("itm_book", "audiobook", "Book", "\"author\":\"Au\",", vec![b"p1".to_vec(), b"p2".to_vec()], None);
    px.set_playlists("v1", &[("sub_1", "playlist", "Road trip", &["itm_b", "itm_gone", "itm_book", "itm_a"], None)]);

    let (r, sum) = env.run(&px);
    assert_eq!(r, Ok(()));
    assert!(sum.playlists_changed);
    assert!(env.root.join(".local/sync/playlists.json").exists());
    let got = env.core.lock().unwrap().resolved_playlists(1);
    assert_eq!(got.len(), 1);
    let p = &got[0];
    assert_eq!((p.name.as_str(), p.smart, p.left_out), ("Road trip", false, 1), "the item not on the device is left out");
    let titles: Vec<_> = p.entries.iter().map(|e| e.title.as_str()).collect();
    assert_eq!(titles, ["Beta", "Book", "Alpha"], "the proxy's order");
    assert_eq!(p.entries[0].files, [env.p("Sync/Music/Art/Alb/01 Beta [p-itm_b].mp3").to_string_lossy()]);
    assert_eq!(p.entries[1].files.len(), 2, "every part of a book, in order");
    assert!(p.entries[1].files[1].ends_with("002 Book [p-itm_book-1].mp3"));

    // The same version: not fetched again; a new one is.
    let _ = env.run(&px);
    assert_eq!(px.0.lock().unwrap().playlist_gets, 1);
    px.set_playlists("v2", &[("sub_1", "playlist", "Road trip", &["itm_a"], None), ("sub_2", "playlist", "Other", &[], None)]);
    let (_, sum) = env.run(&px);
    assert!(sum.playlists_changed);
    assert_eq!(px.0.lock().unwrap().playlist_gets, 2);

    // Restarted, offline: read back from the card.
    env.reload("t9");
    assert_eq!(env.core.lock().unwrap().playlists.version, "v2");
    assert_eq!(names(&env, 1), [("Road trip".to_string(), false, vec!["Alpha".to_string()]), ("Other".to_string(), false, vec![])]);
    let _ = env.run(&px);
    assert_eq!(px.0.lock().unwrap().playlist_gets, 2);
}

#[test]
fn files_still_downloading_are_not_listed_yet() {
    let env = Env::new("plpending");
    let px = Proxy::default();
    track(&px, "itm_a", "Alpha", b"a");
    track(&px, "itm_b", "Beta", b"b");
    px.set_playlists("v1", &[("sub_1", "playlist", "Mix", &["itm_a", "itm_b"], None)]);
    px.0.lock().unwrap().fail_downloads_after = Some(1);
    assert_eq!(env.run(&px).0, Err(RunError::Network));
    assert_eq!(names(&env, 1)[0].2, ["Alpha"], "the playlist came before the downloads; only what is complete");
}

#[test]
fn proxy_without_playlists_is_left_alone() {
    let env = Env::new("noplaylists");
    let px = Proxy::default();
    track(&px, "itm_a", "Alpha", b"a");
    let (r, sum) = env.run(&px);
    assert_eq!(r, Ok(()));
    assert!(!sum.playlists_changed);
    assert!(env.core.lock().unwrap().resolved_playlists(1).is_empty());
    assert!(!env.root.join(".local/sync/playlists.json").exists());
}

const NOW: i64 = 1_767_225_600_000; // 2026-01-01

#[test]
fn smart_playlists_follow_what_was_heard_offline() {
    let env = Env::new("smart");
    let px = Proxy::default();
    for (id, title, year) in [("itm_1", "One", 1981), ("itm_2", "Two", 1985), ("itm_3", "Three", 1989)] {
        px.put(id, "track", title, &format!("\"artist\":\"Art\",\"album\":\"Alb\",\"track_no\":1,\"year\":{year},\"genre\":\"Rock\","), vec![title.as_bytes().to_vec()], None);
    }
    px.put("itm_b1", "audiobook", "Book A", "\"author\":\"Au\",\"series\":\"Saga\",\"series_index\":\"2\",", vec![vec![1; 4]], None);
    px.put("itm_b2", "audiobook", "Book B", "\"author\":\"Au\",\"series\":\"Saga\",\"series_index\":1,", vec![vec![2; 4]], None);
    px.set_playlists(
        "v1",
        &[
            ("sub_u", "smart", "Unplayed 80s", &["itm_3", "itm_2", "itm_1"], Some(r#"{"all":[{"is":{"playcount":0}},{"inTheRange":{"year":[1980,1989]}}],"sort":"-year"}"#)),
            ("sub_k", "smart", "Keep listening", &["itm_b1", "itm_b2"], Some(r#"{"all":[{"is":{"kind":"audiobook"}},{"is":{"finished":false}}],"sort":"seriesindex"}"#)),
            ("sub_l", "smart", "Loved", &["itm_1", "itm_2"], Some(r#"{"all":[{"is":{"loved":true}},{"notInTheLast":{"lastplayed":7}}],"sort":"-dateadded"}"#)),
        ],
    );
    assert_eq!(env.run(&px).0, Ok(()));
    let s = |v: &[&str]| v.iter().map(|t| t.to_string()).collect::<Vec<_>>();
    let got = names(&env, NOW);
    assert_eq!(got[0].2, s(&["Three", "Two", "One"]));
    assert_eq!(got[1].2, s(&["Book B", "Book A"]), "re-sorted by series index");
    assert_eq!(got[2].2, s(&["One", "Two"]), "loved is not known on the player: the proxy decided");

    // Offline: Two is played, Book B heard to the end.
    let two = env.p("Sync/Music/Art/Alb/01 Two [p-itm_2].mp3").to_string_lossy().into_owned();
    let book_b = env.p("Sync/Audiobooks/Au/Book B/Book B [p-itm_b2].mp3").to_string_lossy().into_owned();
    {
        let mut c = env.core.lock().unwrap();
        c.note_counted(&two, NOW - 1000);
        c.note_position(&book_b, 0.0, true, true, NOW - 500, 0);
    }
    let got = names(&env, NOW);
    assert_eq!(got[0].2, s(&["Three", "One"]), "played offline: no longer unplayed");
    assert_eq!(got[1].2, s(&["Book A"]), "finished offline");
    assert_eq!(got[2].2, s(&["One"]), "played within the last 7 days");
    assert!(env.root.join(".local/sync/stats.json").exists());

    // The proxy has heard of the play (count 1): no double count.
    px.put("itm_2", "track", "Two", "\"artist\":\"Art\",\"album\":\"Alb\",\"track_no\":1,\"year\":1985,", vec![b"Two".to_vec()], None);
    {
        let mut s = px.0.lock().unwrap();
        let it = s.items.get_mut("itm_2").unwrap();
        it.json = it.json.replace("\"play_count\":0", "\"play_count\":1");
    }
    assert_eq!(env.run(&px).0, Ok(()));
    {
        let c = env.core.lock().unwrap();
        let st = c.stats["itm_2"];
        assert_eq!(st.play_count(c.state.items["itm_2"].meta.as_ref().unwrap().play_count), 1);
    }

    // The clock is not set: the proxy's lists as they are.
    assert_eq!(names(&env, 0)[0].2, s(&["Three", "Two", "One"]));

    // An item synced before the player kept its fields: no evaluation.
    env.core.lock().unwrap().state.items.get_mut("itm_3").unwrap().meta = None;
    let r = env.core.lock().unwrap().resolved_playlists(NOW);
    assert!(!r[0].reevaluated);
    assert!(r[1].reevaluated);
}

#[test]
fn a_broken_definition_keeps_the_proxys_list() {
    let env = Env::new("smartbad");
    let px = Proxy::default();
    track(&px, "itm_a", "Alpha", b"a");
    px.set_playlists("v1", &[("sub_x", "smart", "Odd", &["itm_a"], Some(r#"{"all":[{"inPlaylist":{"id":"x"}}]}"#))]);
    assert_eq!(env.run(&px).0, Ok(()));
    let r = env.core.lock().unwrap().resolved_playlists(NOW);
    assert_eq!((r[0].smart, r[0].reevaluated, r[0].entries.len()), (true, false, 1));
}

#[test]
fn smart_lists_are_evaluated_again_on_every_open_and_virtual_lists_come_along() {
    let env = Env::new("smart-lastplayed");
    let px = Proxy::default();
    track(&px, "itm_1", "One", b"1");
    track(&px, "itm_2", "Two", b"2");
    px.set_playlists(
        "v1",
        &[
            // The rule as protocol.md writes it.
            ("sub_r", "smart", "Not today", &["itm_1", "itm_2"], Some(r#"{"all":[{"field":"lastplayed","operator":"notInTheLast","value":1}]}"#)),
            ("", "virtual", "Single items", &["itm_2"], None),
        ],
    );
    assert_eq!(env.run(&px).0, Ok(()));
    let s = |v: &[&str]| v.iter().map(|t| t.to_string()).collect::<Vec<_>>();
    assert_eq!(names(&env, NOW), [("Not today".to_string(), true, s(&["One", "Two"])), ("Single items".to_string(), false, s(&["Two"]))]);
    assert_eq!(env.core.lock().unwrap().playlists.playlists[1].subscription_id, "virtual:nd");

    // Played offline: out at once, on the next open.
    let one = env.p("Sync/Music/Art/Alb/01 One [p-itm_1].mp3").to_string_lossy().into_owned();
    env.core.lock().unwrap().note_counted(&one, NOW - 1000);
    assert_eq!(names(&env, NOW)[0].2, s(&["Two"]));
    // A day later it is back.
    assert_eq!(names(&env, NOW + super::smart::DAY_MS)[0].2, s(&["One", "Two"]));
}

#[test]
fn a_providers_sync_fetches_only_its_files_but_applies_every_removal() {
    let env = Env::new("provider-sync");
    let px = Proxy::default();
    track(&px, "itm_p1", "P1", b"p1");
    px.put_in("q", "itm_q1", "audiobook", "Q1", "\"author\":\"Au\",", vec![b"q1".to_vec()], None);
    assert_eq!(env.run(&px).0, Ok(()));
    assert_eq!(px.0.lock().unwrap().sync_posts.last().map(String::as_str), Some("{}"), "all providers");
    let p1 = env.p("Sync/Music/Art/Alb/01 P1 [p-itm_p1].mp3");
    assert!(p1.exists() && env.p("Sync/Audiobooks/Au/Q1/Q1 [q-itm_q1].mp3").exists());
    assert_eq!(env.core.lock().unwrap().state.items["itm_q1"].provider_id, "q");

    // New items of both, and one of p goes; q's button is pressed.
    track(&px, "itm_p2", "P2", b"p2");
    px.put_in("q", "itm_q2", "audiobook", "Q2", "\"author\":\"Au\",", vec![b"q2".to_vec()], None);
    px.remove("itm_p1");
    let (r, sum) = env.run_only(&px, "q");
    assert_eq!(r, Ok(()));
    assert_eq!(px.0.lock().unwrap().sync_posts.last().map(String::as_str), Some(r#"{"provider_id":"q"}"#));
    assert_eq!(sum.files, 1);
    assert!(env.p("Sync/Audiobooks/Au/Q2/Q2 [q-itm_q2].mp3").exists());
    let p2 = env.p("Sync/Music/Art/Alb/01 P2 [p-itm_p2].mp3");
    assert!(!p2.exists(), "p's file waits for p's or the global sync");
    assert!(!p1.exists(), "removals apply whatever the provider");
    assert_eq!(env.core.lock().unwrap().state.items.len(), 3, "p2 is known, only not fetched");

    // The global sync brings the rest.
    let (r, sum) = env.run(&px);
    assert_eq!((r, sum.files), (Ok(()), 1));
    assert!(p2.exists());

    // A locked provider: the run goes on, the user is told.
    px.0.lock().unwrap().locked = Some("q".into());
    let (r, sum) = env.run_only(&px, "q");
    assert_eq!(r, Ok(()));
    assert!(sum.provider_locked);
}

#[test]
fn the_content_view_changes_the_server_first_then_syncs_the_provider() {
    use super::remote::ApiError;
    use super::{browse, run_job, Job};
    let px = Proxy::default();
    track(&px, "itm_1", "Two Tribes", b"x");
    track(&px, "itm_2", "Relax", b"y");
    let synced = std::cell::RefCell::new(Vec::<String>::new());
    let sync = |p: &str| synced.borrow_mut().push(p.to_string());

    run_job(&px, &Job::Providers, &sync).unwrap();
    let b = browse();
    assert!(b.providers_loaded);
    assert_eq!(b.providers.iter().map(|p| (p.name.as_str(), p.locked)).collect::<Vec<_>>(), [("Home music", false), ("Books", true)]);

    // The usable provider's lists came along; the locked one has none.
    assert!(!b.playlists.contains_key("q"));
    run_job(&px, &Job::Open("p".into()), &sync).unwrap();
    assert_eq!(browse().playlists["p"].iter().map(|p| (p.name.as_str(), p.smart, p.selected)).collect::<Vec<_>>(), [("Road trip", false, false), ("Fresh", true, false)]);

    // The checkbox: the server first, then the provider's sync.
    run_job(&px, &Job::Select("p".into(), "col_1".into(), true), &sync).unwrap();
    assert_eq!(px.0.lock().unwrap().selected.get("col_1"), Some(&true));
    assert!(browse().playlists["p"][0].selected);
    assert_eq!(browse().providers[0].selected_playlists, 1);
    assert_eq!(*synced.borrow(), ["p"]);

    // "Search new media", then into the virtual list and out again.
    run_job(&px, &Job::Search("p".into(), "tribes".into()), &sync).unwrap();
    let b = browse();
    assert_eq!((b.hits.len(), b.hits[0].title.as_str(), b.hits[0].in_virtual), (1, "Two Tribes", false));
    run_job(&px, &Job::Virtual("p".into(), "itm_1".into(), true), &sync).unwrap();
    let b = browse();
    assert!(b.hits[0].in_virtual);
    assert_eq!(b.virtual_items["p"].iter().map(|h| h.id.as_str()).collect::<Vec<_>>(), ["itm_1"]);
    assert_eq!(px.0.lock().unwrap().virtual_ids, ["itm_1"]);
    run_job(&px, &Job::Virtual("p".into(), "itm_1".into(), false), &sync).unwrap();
    assert!(browse().virtual_items["p"].is_empty() && !browse().hits[0].in_virtual);
    assert_eq!(synced.borrow().len(), 3);

    // A locked provider says so; nothing is synced for it.
    assert_eq!(run_job(&px, &Job::Open("q".into()), &sync), Err(ApiError::Locked));
    assert_eq!(run_job(&px, &Job::Select("q".into(), "col_1".into(), true), &sync), Err(ApiError::Locked));
    assert_eq!(synced.borrow().len(), 3);
}

// ---------------------------------------------------------------------------
// over real HTTP
// ---------------------------------------------------------------------------

fn serve(px: std::sync::Arc<Proxy>) -> String {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut c) = conn else { continue };
            let px = px.clone();
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let head_end = loop {
                    let n = c.read(&mut tmp).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                let len: usize = crate::net::http::header_value(&head, "Content-Length").and_then(|v| v.trim().parse().ok()).unwrap_or(0);
                while buf.len() < head_end + len {
                    let n = c.read(&mut tmp).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let body = String::from_utf8_lossy(&buf[head_end..]).into_owned();
                let mut first = head.lines().next().unwrap_or("").split(' ');
                let (method, path) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
                let (st, extra, out) = px.handle(method, path, &head, &body);
                if st < 0 {
                    return; // the link drops
                }
                let reason = if st == 200 { "OK" } else { "X" };
                let _ = c.write_all(format!("HTTP/1.1 {st} {reason}\r\nContent-Length: {}\r\nContent-Type: application/json\r\n{extra}Connection: close\r\n\r\n", out.len()).as_bytes());
                let _ = c.write_all(&out);
            });
        }
    });
    format!("http://{addr}")
}

#[test]
fn end_to_end_over_http() {
    let px = std::sync::Arc::new(Proxy::default());
    track(&px, "itm_t", "Song", &vec![7u8; 100_000]);
    px.put("itm_b", "audiobook", "Book", "\"author\":\"Au\",", vec![vec![1; 5000], vec![2; 7000]], None);
    px.set_playlists("h1", &[("sub_h", "smart", "Über \"HTTP\"", &["itm_b", "itm_t"], Some(r#"{"any":[{"is":{"kind":"track"}}]}"#))]);
    let base = serve(px.clone());

    let env = Env::new("http");
    let tr = HttpTransport::new(&base, Some("tok"));
    env.core.lock().unwrap().events.append(EventKind::PlayStarted, "itm_t", 1);
    let (r, sum) = env.run(&tr);
    assert_eq!(r, Ok(()));
    assert_eq!((sum.added, sum.files, sum.events_sent), (2, 3, 1));
    assert_eq!(names(&env, NOW), [("Über \"HTTP\"".to_string(), true, vec!["Song".to_string()])]);
    assert_eq!(std::fs::read(env.p("Sync/Music/Art/Alb/01 Song [p-itm_t].mp3")).unwrap().len(), 100_000);
    assert_eq!(std::fs::read(env.p("Sync/Audiobooks/Au/Book/002 Book [p-itm_b-1].mp3")).unwrap(), vec![2; 7000]);
    assert!(px.0.lock().unwrap().auth_seen.iter().all(|a| a == "Bearer tok"));
    // PUT and DELETE of the content view over the wire.
    assert_eq!(super::remote::set_virtual(&tr, "p", "itm_t", true), Ok(()));
    assert_eq!(px.0.lock().unwrap().virtual_ids, ["itm_t"]);
    assert_eq!(super::remote::set_virtual(&tr, "p", "itm_t", false), Ok(()));
    assert!(super::remote::set_selected(&tr, "p", "spl_1", true).unwrap());

    // A partial left from before resumes with a Range request over HTTP.
    let fin = env.p("Sync/Music/Art/Alb/01 Next [p-itm_n].mp3");
    track(&px, "itm_n", "Next", &(0..50_000u32).map(|i| i as u8).collect::<Vec<_>>());
    std::fs::write(super::download::part_path(&fin), (0..20_000u32).map(|i| i as u8).collect::<Vec<_>>()).unwrap();
    let (r, sum) = env.run(&tr);
    assert_eq!(r, Ok(()));
    assert_eq!(sum.bytes, 30_000, "only the rest came over the wire");
    assert_eq!(std::fs::read(&fin).unwrap(), (0..50_000u32).map(|i| i as u8).collect::<Vec<_>>());
}
