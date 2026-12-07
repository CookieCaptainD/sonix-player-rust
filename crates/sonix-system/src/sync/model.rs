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
    /// The proxy's suggestion for the name on the card, with the
    /// `[<provider_id>-<file_id>]` tag before the extension.
    pub file_name: Option<String>,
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
    /// The provider (a Navidrome or Audiobookshelf account) it comes from.
    pub provider_id: String,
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
    /// What the smart playlists are evaluated on.
    pub meta: Meta,
}

/// The fields of an item that only matter to smart playlists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Meta {
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub genre: Option<String>,
    pub year: Option<i64>,
    pub track_no: Option<i64>,
    pub disc_no: Option<i64>,
    pub duration_ms: Option<i64>,
    pub author: Option<String>,
    pub narrator: Option<String>,
    pub series: Option<String>,
    /// "3", "3.5": as the proxy sends it.
    pub series_index: Option<String>,
    pub published_at_ms: Option<i64>,
    pub play_count: i64,
    /// 1..5, None unrated.
    pub rating: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaylistKind {
    Playlist,
    Smart,
    /// The single items chosen on the device, one list per provider.
    Virtual,
}

impl PlaylistKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PlaylistKind::Playlist => "playlist",
            PlaylistKind::Smart => "smart",
            PlaylistKind::Virtual => "virtual",
        }
    }
}

/// One entry of `GET /v1/playlists`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemotePlaylist {
    /// The subscription; a virtual list has none and is keyed
    /// "virtual:<provider_id>" instead.
    pub subscription_id: String,
    pub kind: PlaylistKind,
    pub name: String,
    pub provider_id: String,
    pub source_id: String,
    /// In playlist order, only items meant for this device.
    pub item_ids: Vec<String>,
    /// The `.nsp` definition as JSON text (smart playlists).
    pub definition: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlaylistSet {
    pub version: String,
    pub playlists: Vec<RemotePlaylist>,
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
    /// `GET /v1/playlists` is fetched again only when this moved.
    pub playlists_version: Option<String>,
}

/// `POST /v1/pair` answered 200.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Paired {
    pub device_id: String,
    /// The name given in the web UI ("Peters HiBy R1").
    pub name: String,
    pub device_type: String,
    pub owner: String,
    pub token: String,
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
        file_name: opt_str(d, t, "file_name"),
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
    let series_index = d.get(t, "series_index").and_then(|v| match d.ty(v) {
        Some(Type::String) => d.str(v).filter(|s| !s.is_empty()),
        Some(Type::Number) => d.raw_json(v).map(str::to_string),
        _ => None,
    });
    let meta = Meta {
        artist: opt_str(d, t, "artist"),
        album: opt_str(d, t, "album"),
        album_artist: opt_str(d, t, "album_artist"),
        genre: opt_str(d, t, "genre"),
        year: opt_int(d, t, "year"),
        track_no: opt_int(d, t, "track_no"),
        disc_no: opt_int(d, t, "disc_no"),
        duration_ms: opt_int(d, t, "duration_ms"),
        author: opt_str(d, t, "author"),
        narrator: opt_str(d, t, "narrator"),
        series: opt_str(d, t, "series"),
        series_index,
        published_at_ms: opt_int(d, t, "published_at_ms"),
        play_count: opt_int(d, t, "play_count").unwrap_or(0).max(0),
        rating: opt_int(d, t, "rating").filter(|r| (1..=5).contains(r)),
    };
    Some(Item {
        id: opt_str(d, t, "id")?,
        kind: Kind::parse(&d.obj_str(t, "kind")?)?,
        provider_id: d.obj_str(t, "provider_id").unwrap_or_default(),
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
        meta,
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
        playlists_version: opt_str(&d, r, "playlists_version"),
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

/// One playlist of `GET /v1/playlists` (also how playlists.json keeps it).
pub fn parse_playlist_tok(d: &Doc, p: TokId) -> Option<RemotePlaylist> {
    let kind = match d.obj_str(p, "kind")?.as_str() {
        "playlist" => PlaylistKind::Playlist,
        "smart" => PlaylistKind::Smart,
        "virtual" => PlaylistKind::Virtual,
        _ => return None, // a kind this player does not know
    };
    let definition = d.get(p, "definition").filter(|&t| d.ty(t) == Some(Type::Object)).and_then(|t| d.raw_json(t)).map(str::to_string);
    let provider_id = d.obj_str(p, "provider_id").unwrap_or_default();
    let subscription_id = match opt_str(d, p, "subscription_id") {
        Some(s) => s,
        None if kind == PlaylistKind::Virtual => format!("virtual:{provider_id}"),
        None => return None,
    };
    Some(RemotePlaylist {
        subscription_id,
        kind,
        name: d.obj_str(p, "name").unwrap_or_default(),
        provider_id,
        source_id: d.obj_str(p, "source_id").unwrap_or_default(),
        item_ids: d.get(p, "item_ids").map(|a| d.items(a).filter_map(|t| d.str(t)).filter(|s| !s.is_empty()).collect()).unwrap_or_default(),
        definition,
    })
}

/// `GET /v1/playlists`.
pub fn parse_playlists(text: &str) -> Option<PlaylistSet> {
    let d = Doc::parse(text)?;
    let r = d.root();
    let list = d.get(r, "playlists").filter(|&a| d.ty(a) == Some(Type::Array))?;
    Some(PlaylistSet { version: d.obj_str(r, "version").unwrap_or_default(), playlists: d.items(list).filter_map(|p| parse_playlist_tok(&d, p)).collect() })
}

/// `POST /v1/pair`'s answer; None without a token.
pub fn parse_paired(text: &str) -> Option<Paired> {
    let d = Doc::parse(text)?;
    let r = d.root();
    Some(Paired {
        device_id: d.obj_str(r, "device_id").unwrap_or_default(),
        name: d.obj_str(r, "name").unwrap_or_default(),
        device_type: d.obj_str(r, "device_type").unwrap_or_default(),
        owner: d.obj_str(r, "owner").unwrap_or_default(),
        token: opt_str(&d, r, "token")?,
    })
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

/// `POST /v1/sync`: what the proxy resolved now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncReply {
    pub resolved: i64,
    pub errors: Vec<String>,
    pub playlists_version: Option<String>,
}

pub fn parse_sync_reply(text: &str) -> Option<SyncReply> {
    let d = Doc::parse(text)?;
    let r = d.root();
    if d.ty(r) != Some(Type::Object) {
        return None;
    }
    Some(SyncReply {
        resolved: d.obj_int(r, "resolved", 0),
        errors: d.get(r, "errors").map(|a| d.items(a).filter_map(|t| d.str(t)).collect()).unwrap_or_default(),
        playlists_version: opt_str(&d, r, "playlists_version"),
    })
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

pub fn pair_request(code: &str, device_id: &str, client_version: &str) -> String {
    format!("{{\"code\":{},\"device_id\":{},\"model\":\"HiBy R1\",\"client_version\":{}}}", quote(code), quote(device_id), quote(client_version))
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
    fn playlists_and_meta_parse() {
        let t = r#"{"version":"3f9a","playlists":[
            {"subscription_id":"sub_1","kind":"smart","name":"Most played","provider_id":"navidrome","source_id":"spl_1",
             "item_ids":["itm_a","itm_b"],"definition":{"all":[{"gt":{"playcount":3}}],"sort":"-playcount"}},
            {"subscription_id":"sub_2","kind":"playlist","name":"Road trip","provider_id":"navidrome","source_id":"col_1","item_ids":[],"definition":null},
            {"subscription_id":"sub_3","kind":"radio","name":"x","provider_id":"p","source_id":"s","item_ids":[]}]}"#;
        let p = parse_playlists(t).unwrap();
        assert_eq!(p.version, "3f9a");
        assert_eq!(p.playlists.len(), 2, "an unknown kind is skipped");
        assert_eq!(p.playlists[0].kind, PlaylistKind::Smart);
        assert_eq!(p.playlists[0].definition.as_deref(), Some(r#"{"all":[{"gt":{"playcount":3}}],"sort":"-playcount"}"#));
        assert_eq!(p.playlists[1].definition, None);
        assert!(parse_playlists(r#"{"version":"x"}"#).is_none());

        let c = parse_changes(r#"{"cursor":1,"reset":false,"has_more":false,"changes":[{"seq":1,"op":"add","item_id":"i","item":{"id":"i","kind":"audiobook","title":"B",
            "year":2001,"genre":"Fantasy","narrator":"N","series":"S","series_index":2.5,"play_count":7,"rating":4,"published_at_ms":5,"duration_ms":9,"files":[]}}],
            "playlists_version":"v7"}"#)
        .unwrap();
        assert_eq!(c.playlists_version.as_deref(), Some("v7"));
        let m = &c.changes[0].item.as_ref().unwrap().meta;
        assert_eq!((m.year, m.genre.as_deref(), m.series_index.as_deref(), m.play_count, m.rating), (Some(2001), Some("Fantasy"), Some("2.5"), 7, Some(4)));
        assert_eq!(parse_changes(r#"{"cursor":0,"changes":[]}"#).unwrap().playlists_version, None);
    }

    #[test]
    fn pairing_and_ingest() {
        let p = parse_paired(r#"{"device_id":"d","name":"Peters R1","device_type":"hiby-r1","owner":"peter","token":"t1","x":1}"#).unwrap();
        assert_eq!((p.name.as_str(), p.owner.as_str(), p.token.as_str()), ("Peters R1", "peter", "t1"));
        assert!(parse_paired(r#"{"name":"x"}"#).is_none());
        assert_eq!(pair_request("610249", "sonix-1", "0.1"), r#"{"code":"610249","device_id":"sonix-1","model":"HiBy R1","client_version":"0.1"}"#);
        let r = parse_ingest(r#"{"accepted":["a"],"duplicates":["b"],"rejected":[{"event_id":"c","reason":"x"}]}"#).unwrap();
        assert_eq!(r.done, vec!["a", "b", "c"]);
        assert_eq!(r.rejected, 1);
        assert_eq!(quote("a\"b\\\n\u{1}"), "\"a\\\"b\\\\\\n\\u0001\"");
        assert_eq!(parse_error_code(r#"{"error":{"code":"unauthorized","message":"m"}}"#).as_deref(), Some("unauthorized"));
        assert_eq!(parse_device_budget(r#"{"storage_budget_bytes":null}"#), Some(None));
    }
}
