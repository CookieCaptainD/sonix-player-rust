//! The proxy's `/v1` documents (openapi.yaml in simple-media-proxy) as far as
//! the player reads them, and a small JSON writer for what it sends back.
//! Unknown fields and enum values are ignored, as the protocol asks.

use crate::core::json::{Doc, TokId, Type};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Track,
    Audiobook,
    PodcastEpisode,
}

impl Kind {
    pub fn parse(s: &str) -> Option<Kind> {
        match s {
            "track" => Some(Kind::Track),
            "audiobook" => Some(Kind::Audiobook),
            "podcast_episode" => Some(Kind::PodcastEpisode),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Track => "track",
            Kind::Audiobook => "audiobook",
            Kind::PodcastEpisode => "podcast_episode",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteFile {
    pub index: u32,
    pub size: Option<u64>,
    pub suffix: Option<String>,
    pub content_type: Option<String>,
    pub duration_ms: Option<i64>,
    pub sha256: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub position_ms: i64,
    pub finished: bool,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub id: String,
    pub kind: Kind,
    pub title: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub track_no: Option<i64>,
    pub disc_no: Option<i64>,
    pub author: Option<String>,
    pub has_cover: bool,
    pub files: Vec<RemoteFile>,
    pub progress: Option<Progress>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Add,
    Update,
    Remove,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub seq: i64,
    pub op: Op,
    pub item_id: String,
    pub item: Option<Item>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    pub cursor: i64,
    pub reset: bool,
    pub has_more: bool,
    pub changes: Vec<Change>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PairingStarted {
    pub pairing_code: String,
    pub pairing_secret: String,
    pub poll_interval_secs: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairingState {
    Pending,
    Approved,
    Rejected,
    Revoked,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IngestResult {
    /// accepted + duplicates + rejected: everything that may leave the queue.
    pub done: Vec<String>,
    pub rejected: usize,
}

fn opt_str(d: &Doc, o: TokId, k: &str) -> Option<String> {
    d.obj_str(o, k).filter(|s| !s.is_empty())
}

fn opt_int(d: &Doc, o: TokId, k: &str) -> Option<i64> {
    d.get(o, k).filter(|&t| d.ty(t) == Some(Type::Number)).and_then(|t| d.int(t))
}

fn parse_file(d: &Doc, t: TokId) -> Option<RemoteFile> {
    Some(RemoteFile {
        index: u32::try_from(opt_int(d, t, "index")?).ok()?,
        size: opt_int(d, t, "size").and_then(|v| u64::try_from(v).ok()),
        suffix: opt_str(d, t, "suffix"),
        content_type: opt_str(d, t, "content_type"),
        duration_ms: opt_int(d, t, "duration_ms"),
        sha256: opt_str(d, t, "sha256").map(|s| s.to_ascii_lowercase()),
    })
}

pub fn parse_item_tok(d: &Doc, t: TokId) -> Option<Item> {
    if d.ty(t) != Some(Type::Object) {
        return None;
    }
    let progress = d.get(t, "progress").filter(|&p| d.ty(p) == Some(Type::Object)).map(|p| Progress {
        position_ms: d.obj_int(p, "position_ms", 0).max(0),
        finished: d.obj_bool(p, "finished", false),
        updated_at_ms: d.obj_int(p, "updated_at_ms", 0),
    });
    let mut files: Vec<RemoteFile> = d.get(t, "files").map(|a| d.items(a).filter_map(|f| parse_file(d, f)).collect()).unwrap_or_default();
    files.sort_by_key(|f| f.index);
    Some(Item {
        id: opt_str(d, t, "id")?,
        kind: Kind::parse(&d.obj_str(t, "kind")?)?,
        title: d.obj_str(t, "title").unwrap_or_default(),
        artist: opt_str(d, t, "artist"),
        album: opt_str(d, t, "album"),
        album_artist: opt_str(d, t, "album_artist"),
        track_no: opt_int(d, t, "track_no"),
        disc_no: opt_int(d, t, "disc_no"),
        author: opt_str(d, t, "author"),
        has_cover: d.obj_bool(t, "has_cover", false),
        files,
        progress,
    })
}

/// `GET /v1/changes`. A change of an unknown kind is kept as a removal when
/// it is one, and dropped otherwise (forward compatibility).
pub fn parse_changes(text: &str) -> Option<Changes> {
    let d = Doc::parse(text)?;
    let r = d.root();
    let mut out = Changes {
        cursor: opt_int(&d, r, "cursor")?,
        reset: d.obj_bool(r, "reset", false),
        has_more: d.obj_bool(r, "has_more", false),
        changes: Vec::new(),
    };
    for c in d.get(r, "changes").map(|a| d.items(a).collect::<Vec<_>>()).unwrap_or_default() {
        let Some(item_id) = opt_str(&d, c, "item_id") else { continue };
        let op = match d.obj_str(c, "op").as_deref() {
            Some("add") => Op::Add,
            Some("update") => Op::Update,
            Some("remove") => Op::Remove,
            _ => continue,
        };
        let item = d.get(c, "item").and_then(|i| parse_item_tok(&d, i));
        if op != Op::Remove && item.is_none() {
            continue; // an item of a kind this player does not know
        }
        out.changes.push(Change { seq: d.obj_int(c, "seq", 0), op, item_id, item });
    }
    Some(out)
}

pub fn parse_pairing_started(text: &str) -> Option<PairingStarted> {
    let d = Doc::parse(text)?;
    let r = d.root();
    Some(PairingStarted {
        pairing_code: d.obj_str(r, "pairing_code")?,
        pairing_secret: d.obj_str(r, "pairing_secret")?,
        poll_interval_secs: d.obj_int(r, "poll_interval_secs", 5).clamp(1, 60) as u32,
    })
}

/// (state, token when approved).
pub fn parse_pairing_status(text: &str) -> Option<(PairingState, Option<String>)> {
    let d = Doc::parse(text)?;
    let r = d.root();
    let state = match d.obj_str(r, "status")?.as_str() {
        "pending" => PairingState::Pending,
        "approved" => PairingState::Approved,
        "rejected" => PairingState::Rejected,
        "revoked" => PairingState::Revoked,
        _ => return None,
    };
    Some((state, opt_str(&d, r, "token")))
}

pub fn parse_ingest(text: &str) -> Option<IngestResult> {
    let d = Doc::parse(text)?;
    let r = d.root();
    let mut out = IngestResult::default();
    for key in ["accepted", "duplicates"] {
        if let Some(a) = d.get(r, key) {
            out.done.extend(d.items(a).filter_map(|t| d.str(t)));
        }
    }
    if let Some(a) = d.get(r, "rejected") {
        for t in d.items(a) {
            if let Some(id) = d.obj_str(t, "event_id") {
                out.done.push(id);
                out.rejected += 1;
            }
        }
    }
    Some(out)
}

/// `GET /v1/device`: the server-side storage budget, None for unlimited.
pub fn parse_device_budget(text: &str) -> Option<Option<u64>> {
    let d = Doc::parse(text)?;
    Some(opt_int(&d, d.root(), "storage_budget_bytes").and_then(|v| u64::try_from(v).ok()))
}

/// The error code of `{"error": {"code": ...}}`.
pub fn parse_error_code(text: &str) -> Option<String> {
    let d = Doc::parse(text)?;
    d.path(d.root(), "error.code").and_then(|t| d.str(t))
}

// ---------------------------------------------------------------------------
// writing
// ---------------------------------------------------------------------------

/// `s` as a JSON string literal.
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn opt_quote(s: &Option<String>) -> String {
    s.as_deref().map_or_else(|| "null".to_string(), quote)
}

pub fn opt_num<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map_or_else(|| "null".to_string(), |v| v.to_string())
}

pub fn pairing_request(device_id: &str, name: &str, client_version: &str) -> String {
    format!(
        "{{\"device_id\":{},\"name\":{},\"model\":\"HiBy R1\",\"client_version\":{}}}",
        quote(device_id),
        quote(name),
        quote(client_version)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_parse_and_skip_unknown() {
        let t = r#"{"cursor":12,"reset":false,"has_more":true,"changes":[
            {"seq":10,"op":"add","item_id":"itm_a","item":{"id":"itm_a","kind":"track","provider_id":"nd","title":"Song \"1\"",
              "artist":"A","album":"B","track_no":3,"has_cover":true,"chapters":[],"play_count":0,"future":{"x":1},
              "files":[{"index":1,"path":"/v1/items/itm_a/files/1","size":20,"suffix":"flac"},{"index":0,"path":"p","size":10,"suffix":"mp3","sha256":"AB"}]}},
            {"seq":11,"op":"remove","item_id":"itm_b"},
            {"seq":12,"op":"add","item_id":"itm_c","item":{"id":"itm_c","kind":"video","title":"x","files":[]}},
            {"seq":13,"op":"teleport","item_id":"itm_d"}]}"#;
        let c = parse_changes(t).unwrap();
        assert_eq!((c.cursor, c.reset, c.has_more), (12, false, true));
        assert_eq!(c.changes.len(), 2);
        let i = c.changes[0].item.as_ref().unwrap();
        assert_eq!(i.title, "Song \"1\"");
        assert_eq!(i.files[0].index, 0);
        assert_eq!(i.files[0].sha256.as_deref(), Some("ab"));
        assert_eq!(c.changes[1].op, Op::Remove);
    }

    #[test]
    fn pairing_and_ingest() {
        let p = parse_pairing_started(r#"{"device_id":"d","status":"pending","pairing_code":"610249","pairing_secret":"s","poll_interval_secs":5}"#).unwrap();
        assert_eq!(p.pairing_code, "610249");
        assert_eq!(parse_pairing_status(r#"{"status":"approved","token":"t1"}"#), Some((PairingState::Approved, Some("t1".into()))));
        let r = parse_ingest(r#"{"accepted":["a"],"duplicates":["b"],"rejected":[{"event_id":"c","reason":"x"}]}"#).unwrap();
        assert_eq!(r.done, vec!["a", "b", "c"]);
        assert_eq!(r.rejected, 1);
        assert_eq!(quote("a\"b\\\n\u{1}"), "\"a\\\"b\\\\\\n\\u0001\"");
        assert_eq!(parse_error_code(r#"{"error":{"code":"unauthorized","message":"m"}}"#).as_deref(), Some("unauthorized"));
        assert_eq!(parse_device_budget(r#"{"storage_budget_bytes":null}"#), Some(None));
    }
}
