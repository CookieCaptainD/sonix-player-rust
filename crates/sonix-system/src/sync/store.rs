//! What the player knows about its synced items, kept on the card beside the
//! files (<card>/.local/sync/): the cursor, every item with its local paths,
//! removals put off because the file was playing, and the last position the
//! player itself heard per item. Written whole through a temporary file and
//! a rename, so a power cut leaves the old or the new state, never half.
//!
//! BTreeMap, not HashMap: RandomState pulls getrandom, which glibc 2.22 lacks.

use super::model::{self, opt_num, opt_quote, quote, Kind, Meta, PlaylistSet, Progress};
use crate::core::json::{Doc, TokId, Type};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const STATE_FILE: &str = "state.json";
pub const PROGRESS_FILE: &str = "progress.json";
pub const PLAYLISTS_FILE: &str = "playlists.json";
pub const STATS_FILE: &str = "stats.json";

/// What the player itself played of an item since the proxy last told its
/// play count: smart playlists see offline plays before they reach the server.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocalStat {
    /// The proxy's play count when the player began counting.
    pub base: i64,
    pub plays: i64,
    pub last_played_ms: i64,
}

impl LocalStat {
    /// The count as it stands now: the proxy's, once it has caught up.
    pub fn play_count(&self, server: i64) -> i64 {
        server.max(self.base + self.plays)
    }
}

pub fn meta_to_json(m: &Meta) -> String {
    format!(
        "{{\"artist\":{},\"album\":{},\"album_artist\":{},\"genre\":{},\"year\":{},\"track_no\":{},\"disc_no\":{},\"duration_ms\":{},\"author\":{},\"narrator\":{},\"series\":{},\"series_index\":{},\"published_at_ms\":{},\"play_count\":{},\"rating\":{}}}",
        opt_quote(&m.artist),
        opt_quote(&m.album),
        opt_quote(&m.album_artist),
        opt_quote(&m.genre),
        opt_num(m.year),
        opt_num(m.track_no),
        opt_num(m.disc_no),
        opt_num(m.duration_ms),
        opt_quote(&m.author),
        opt_quote(&m.narrator),
        opt_quote(&m.series),
        opt_quote(&m.series_index),
        opt_num(m.published_at_ms),
        m.play_count,
        opt_num(m.rating)
    )
}

fn meta_from(d: &Doc, t: TokId) -> Option<Meta> {
    if d.ty(t) != Some(Type::Object) {
        return None;
    }
    let s = |k: &str| d.obj_str(t, k).filter(|s| !s.is_empty());
    Some(Meta {
        artist: s("artist"),
        album: s("album"),
        album_artist: s("album_artist"),
        genre: s("genre"),
        year: num(d, t, "year"),
        track_no: num(d, t, "track_no"),
        disc_no: num(d, t, "disc_no"),
        duration_ms: num(d, t, "duration_ms"),
        author: s("author"),
        narrator: s("narrator"),
        series: s("series"),
        series_index: s("series_index"),
        published_at_ms: num(d, t, "published_at_ms"),
        play_count: num(d, t, "play_count").unwrap_or(0),
        rating: num(d, t, "rating"),
    })
}

pub fn stats_to_json(map: &BTreeMap<String, LocalStat>) -> String {
    let body: Vec<String> =
        map.iter().map(|(id, s)| format!("{}:{{\"base\":{},\"plays\":{},\"last_played_ms\":{}}}", quote(id), s.base, s.plays, s.last_played_ms)).collect();
    format!("{{{}}}\n", body.join(",\n"))
}

pub fn stats_from_json(text: &str) -> BTreeMap<String, LocalStat> {
    let mut out = BTreeMap::new();
    let Some(d) = Doc::parse(text) else { return out };
    for (k, v) in d.members(d.root()) {
        if let Some(id) = d.str(k) {
            out.insert(id, LocalStat { base: d.obj_int(v, "base", 0), plays: d.obj_int(v, "plays", 0), last_played_ms: d.obj_int(v, "last_played_ms", 0) });
        }
    }
    out
}

/// playlists.json: `GET /v1/playlists` as it came, the definitions kept as
/// the proxy wrote them.
pub fn playlists_to_json(p: &PlaylistSet) -> String {
    let mut s = format!("{{\"version\":{},\"playlists\":[", quote(&p.version));
    let rows: Vec<String> = p
        .playlists
        .iter()
        .map(|pl| {
            format!(
                "\n{{\"subscription_id\":{},\"kind\":\"{}\",\"name\":{},\"provider_id\":{},\"source_id\":{},\"item_ids\":[{}],\"definition\":{}}}",
                quote(&pl.subscription_id),
                pl.kind.as_str(),
                quote(&pl.name),
                quote(&pl.provider_id),
                quote(&pl.source_id),
                pl.item_ids.iter().map(|i| quote(i)).collect::<Vec<_>>().join(","),
                pl.definition.as_deref().unwrap_or("null")
            )
        })
        .collect();
    s.push_str(&rows.join(","));
    s.push_str("]}\n");
    s
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalFile {
    pub index: u32,
    /// Absolute path on the card.
    pub path: String,
    pub size: Option<u64>,
    pub sha256: Option<String>,
    pub duration_ms: Option<i64>,
    /// Complete and verified at `path`.
    pub done: bool,
    /// Was on the card before the sync claimed it (same bytes): never
    /// deleted by the sync, only forgotten.
    pub adopted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub id: String,
    pub kind: Kind,
    /// Which provider it comes from: a provider's sync fetches only its own.
    pub provider_id: String,
    pub title: String,
    pub has_cover: bool,
    pub files: Vec<LocalFile>,
    /// The server's position not yet taken over (the book was playing, or
    /// not indexed yet).
    pub remote_progress: Option<Progress>,
    /// For smart playlists; None for an item stored before the player kept it.
    pub meta: Option<Meta>,
}

impl Record {
    /// The folder the item's files live in.
    pub fn dir(&self) -> Option<String> {
        let p = Path::new(&self.files.first()?.path);
        p.parent().map(|d| d.to_string_lossy().into_owned())
    }
}

/// Where the player itself last was in an item, and when.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocalProgress {
    pub position_ms: i64,
    pub finished: bool,
    pub at_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub cursor: i64,
    pub items: BTreeMap<String, Record>,
    /// Files to delete once they are no longer playing.
    pub deferred_deletes: Vec<String>,
    /// A full list from the proxy is being read (after a reset or a new
    /// address): the cursor stays at 0 until it is through, so an
    /// interrupted run starts the list again instead of losing it.
    pub reconcile: bool,
    /// Items of a state written before the `Sync` folder (version 1): files
    /// in the card's own Music / Audiobooks / Podcast folders. A file the
    /// proxy still delivers is moved into the Sync folder instead of being
    /// fetched again; what is left once the full list is through is deleted
    /// (never an adopted file: that one was the user's).
    pub legacy: BTreeMap<String, Record>,
}

/// state.json's layout: 2 = everything below `<card>/Sync`, tagged names.
pub const STATE_VERSION: i64 = 2;

impl State {
    /// item id, file index of a path.
    pub fn find_path(&self, path: &str) -> Option<(&Record, &LocalFile)> {
        self.items.values().find_map(|r| r.files.iter().find(|f| f.path == path).map(|f| (r, f)))
    }

    /// Ours, or waiting to be deleted. Letter case does not count: the card
    /// is FAT, where "A.mp3" and "a.mp3" are one file.
    pub fn path_taken(&self, path: &str) -> bool {
        self.items.values().any(|r| r.files.iter().any(|f| f.path.eq_ignore_ascii_case(path))) || self.deferred_deletes.iter().any(|p| p.eq_ignore_ascii_case(path))
    }

    /// Bytes the synced files take, counting what is still to come.
    pub fn bytes_planned(&self) -> u64 {
        self.items.values().flat_map(|r| r.files.iter()).filter_map(|f| f.size).sum()
    }

    pub fn to_json(&self) -> String {
        let mut s = format!("{{\"version\":{STATE_VERSION},\"cursor\":{},\"reconcile\":{},\"deferred_deletes\":[", self.cursor, self.reconcile);
        s.push_str(&self.deferred_deletes.iter().map(|p| quote(p)).collect::<Vec<_>>().join(","));
        s.push_str("],\"items\":[");
        s.push_str(&self.items.values().map(record_to_json).collect::<Vec<_>>().join(","));
        s.push_str("],\"legacy\":[");
        s.push_str(&self.legacy.values().map(record_to_json).collect::<Vec<_>>().join(","));
        s.push_str("]}\n");
        s
    }

    /// A state of the layout before the Sync folder becomes legacy: its
    /// items are read again from the proxy (full list from cursor 0).
    pub fn from_json(text: &str) -> Option<State> {
        let d = Doc::parse(text)?;
        let r = d.root();
        let mut st = State { cursor: d.obj_int(r, "cursor", 0), reconcile: d.obj_bool(r, "reconcile", false), ..State::default() };
        if let Some(a) = d.get(r, "deferred_deletes") {
            st.deferred_deletes = d.items(a).filter_map(|t| d.str(t)).collect();
        }
        let records = |key: &str| -> BTreeMap<String, Record> {
            d.get(r, key).map(|a| d.items(a).filter_map(|it| record_from(&d, it)).map(|rec| (rec.id.clone(), rec)).collect()).unwrap_or_default()
        };
        st.items = records("items");
        st.legacy = records("legacy");
        if d.obj_int(r, "version", 1) < STATE_VERSION {
            st.legacy.append(&mut st.items);
            st.cursor = 0;
            st.reconcile = true;
        }
        Some(st)
    }
}

fn record_to_json(r: &Record) -> String {
    let files: Vec<String> = r
        .files
        .iter()
        .map(|f| {
            format!(
                "{{\"index\":{},\"path\":{},\"size\":{},\"sha256\":{},\"duration_ms\":{},\"done\":{}{}}}",
                f.index,
                quote(&f.path),
                opt_num(f.size),
                opt_quote(&f.sha256),
                opt_num(f.duration_ms),
                f.done,
                if f.adopted { ",\"adopted\":true" } else { "" }
            )
        })
        .collect();
    format!(
        "\n{{\"id\":{},\"kind\":\"{}\",\"provider_id\":{},\"title\":{},\"has_cover\":{},\"remote_progress\":{},\"meta\":{},\"files\":[{}]}}",
        quote(&r.id),
        r.kind.as_str(),
        quote(&r.provider_id),
        quote(&r.title),
        r.has_cover,
        r.remote_progress
            .map_or("null".into(), |p| format!("{{\"position_ms\":{},\"finished\":{},\"updated_at_ms\":{}}}", p.position_ms, p.finished, p.updated_at_ms)),
        r.meta.as_ref().map_or("null".into(), meta_to_json),
        files.join(",")
    )
}

fn num(d: &Doc, o: TokId, k: &str) -> Option<i64> {
    d.get(o, k).filter(|&t| d.ty(t) == Some(Type::Number)).and_then(|t| d.int(t))
}

fn record_from(d: &Doc, it: TokId) -> Option<Record> {
    let files = d
        .get(it, "files")
        .map(|a| {
            d.items(a)
                .filter_map(|f| {
                    Some(LocalFile {
                        index: num(d, f, "index")? as u32,
                        path: d.obj_str(f, "path")?,
                        size: num(d, f, "size").map(|v| v as u64),
                        sha256: d.obj_str(f, "sha256"),
                        duration_ms: num(d, f, "duration_ms"),
                        done: d.obj_bool(f, "done", false),
                        adopted: d.obj_bool(f, "adopted", false),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let remote_progress = d.get(it, "remote_progress").filter(|&p| d.ty(p) == Some(Type::Object)).map(|p| Progress {
        position_ms: d.obj_int(p, "position_ms", 0),
        finished: d.obj_bool(p, "finished", false),
        updated_at_ms: d.obj_int(p, "updated_at_ms", 0),
    });
    Some(Record {
        id: d.obj_str(it, "id")?,
        kind: Kind::parse(&d.obj_str(it, "kind")?)?,
        provider_id: d.obj_str(it, "provider_id").unwrap_or_default(),
        title: d.obj_str(it, "title").unwrap_or_default(),
        has_cover: d.obj_bool(it, "has_cover", false),
        files,
        remote_progress,
        meta: d.get(it, "meta").and_then(|m| meta_from(d, m)),
    })
}

pub fn progress_to_json(map: &BTreeMap<String, LocalProgress>) -> String {
    let body: Vec<String> = map
        .iter()
        .map(|(id, p)| format!("{}:{{\"position_ms\":{},\"finished\":{},\"at_ms\":{}}}", quote(id), p.position_ms, p.finished, p.at_ms))
        .collect();
    format!("{{{}}}\n", body.join(",\n"))
}

pub fn progress_from_json(text: &str) -> BTreeMap<String, LocalProgress> {
    let mut out = BTreeMap::new();
    let Some(d) = Doc::parse(text) else { return out };
    for (k, v) in d.members(d.root()) {
        if let Some(id) = d.str(k) {
            out.insert(
                id,
                LocalProgress { position_ms: d.obj_int(v, "position_ms", 0), finished: d.obj_bool(v, "finished", false), at_ms: d.obj_int(v, "at_ms", 0) },
            );
        }
    }
    out
}

/// Through `<path>.tmp` and a rename.
pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let r = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// The state folder's files.
#[derive(Clone, Debug)]
pub struct Dir(pub PathBuf);

impl Dir {
    pub fn load_state(&self) -> State {
        std::fs::read_to_string(self.0.join(STATE_FILE)).ok().and_then(|t| State::from_json(&t)).unwrap_or_default()
    }

    pub fn save_state(&self, s: &State) -> bool {
        match write_atomic(&self.0.join(STATE_FILE), s.to_json().as_bytes()) {
            Ok(()) => true,
            Err(e) => {
                crate::log_err!("sync: cannot write the state: {e}");
                false
            }
        }
    }

    pub fn load_progress(&self) -> BTreeMap<String, LocalProgress> {
        std::fs::read_to_string(self.0.join(PROGRESS_FILE)).map(|t| progress_from_json(&t)).unwrap_or_default()
    }

    pub fn save_progress(&self, m: &BTreeMap<String, LocalProgress>) {
        if let Err(e) = write_atomic(&self.0.join(PROGRESS_FILE), progress_to_json(m).as_bytes()) {
            crate::log_err!("sync: cannot write positions: {e}");
        }
    }

    pub fn load_playlists(&self) -> PlaylistSet {
        std::fs::read_to_string(self.0.join(PLAYLISTS_FILE)).ok().and_then(|t| playlists_from_json(&t)).unwrap_or_default()
    }

    pub fn save_playlists(&self, p: &PlaylistSet) -> bool {
        match write_atomic(&self.0.join(PLAYLISTS_FILE), playlists_to_json(p).as_bytes()) {
            Ok(()) => true,
            Err(e) => {
                crate::log_err!("sync: cannot write the playlists: {e}");
                false
            }
        }
    }

    pub fn load_stats(&self) -> BTreeMap<String, LocalStat> {
        std::fs::read_to_string(self.0.join(STATS_FILE)).map(|t| stats_from_json(&t)).unwrap_or_default()
    }

    pub fn save_stats(&self, m: &BTreeMap<String, LocalStat>) {
        if let Err(e) = write_atomic(&self.0.join(STATS_FILE), stats_to_json(m).as_bytes()) {
            crate::log_err!("sync: cannot write play counts: {e}");
        }
    }
}

pub fn playlists_from_json(text: &str) -> Option<PlaylistSet> {
    model::parse_playlists(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::model::PlaylistKind;

    #[test]
    fn state_round_trip() {
        let mut s = State { cursor: 42, deferred_deletes: vec!["/c/a \"b\".mp3".into()], reconcile: true, ..State::default() };
        s.items.insert(
            "itm_1".into(),
            Record {
                id: "itm_1".into(),
                kind: Kind::Audiobook,
                provider_id: "p1".into(),
                title: "Bü\nch".into(),
                has_cover: true,
                files: vec![LocalFile { index: 0, path: "/c/x.m4b".into(), size: Some(5), sha256: None, duration_ms: Some(1000), done: true, adopted: true }],
                remote_progress: Some(Progress { position_ms: 5, finished: false, updated_at_ms: 9 }),
                meta: Some(Meta { series: Some("Disc\"world".into()), series_index: Some("2.5".into()), year: Some(1990), play_count: 4, rating: Some(5), ..Meta::default() }),
            },
        );
        s.items.insert(
            "itm_2".into(),
            Record { id: "itm_2".into(), kind: Kind::Track, provider_id: String::new(), title: "Old".into(), has_cover: false, files: vec![], remote_progress: None, meta: None },
        );
        s.legacy.insert(
            "itm_9".into(),
            Record { id: "itm_9".into(), kind: Kind::Track, provider_id: String::new(), title: "L".into(), has_cover: false, files: vec![], remote_progress: None, meta: None },
        );
        let back = State::from_json(&s.to_json()).unwrap();
        assert_eq!(back, s);
        assert_eq!(back.bytes_planned(), 5);
        // FAT: letter case does not make a second file; a deferred delete is taken.
        assert!(back.path_taken("/C/X.M4B"));
        assert!(back.path_taken("/c/A \"B\".mp3"));
        assert!(!back.path_taken("/c/y.m4b"));
        let mut m = BTreeMap::new();
        m.insert("itm_1".to_string(), LocalProgress { position_ms: 3, finished: true, at_ms: 7 });
        assert_eq!(progress_from_json(&progress_to_json(&m)), m);
        let mut st = BTreeMap::new();
        st.insert("itm_1".to_string(), LocalStat { base: 4, plays: 2, last_played_ms: 99 });
        assert_eq!(stats_from_json(&stats_to_json(&st)), st);
        assert_eq!(st["itm_1"].play_count(4), 6);
        assert_eq!(st["itm_1"].play_count(9), 9, "the proxy caught up: no double count");
    }

    #[test]
    fn a_state_of_the_old_layout_becomes_legacy() {
        let old = r#"{"version":1,"cursor":42,"reconcile":false,"deferred_deletes":["/c/x.mp3"],"items":[
            {"id":"itm_1","kind":"track","title":"A","has_cover":false,"remote_progress":null,"meta":null,
             "files":[{"index":0,"path":"/c/Music/A/01 A.mp3","size":3,"sha256":"ab","duration_ms":null,"done":true}]}]}"#;
        let s = State::from_json(old).unwrap();
        assert!(s.items.is_empty());
        assert_eq!(s.legacy["itm_1"].files[0].path, "/c/Music/A/01 A.mp3");
        assert_eq!((s.cursor, s.reconcile), (0, true), "the full list decides what stays");
        assert_eq!(s.deferred_deletes, vec!["/c/x.mp3".to_string()]);
        // Written again it is version 2 and stays legacy.
        let again = State::from_json(&s.to_json()).unwrap();
        assert_eq!(again, s);
    }

    #[test]
    fn playlists_round_trip_keeps_the_definition() {
        let p = PlaylistSet {
            version: "v\"1".into(),
            playlists: vec![
                model::RemotePlaylist {
                    subscription_id: "sub_1".into(),
                    kind: PlaylistKind::Smart,
                    name: "Fresh".into(),
                    provider_id: "nd".into(),
                    source_id: "spl_1".into(),
                    item_ids: vec!["itm_a".into(), "itm_b".into()],
                    definition: Some(r#"{"all":[{"is":{"title":"a \"b\""}}],"sort":"-year"}"#.into()),
                },
                model::RemotePlaylist {
                    subscription_id: "sub_2".into(),
                    kind: PlaylistKind::Playlist,
                    name: "Road trip".into(),
                    provider_id: "nd".into(),
                    source_id: "col_1".into(),
                    item_ids: vec![],
                    definition: None,
                },
                model::RemotePlaylist {
                    subscription_id: "virtual:p3".into(),
                    kind: PlaylistKind::Virtual,
                    name: "Single items".into(),
                    provider_id: "p3".into(),
                    source_id: String::new(),
                    item_ids: vec!["itm_c".into()],
                    definition: None,
                },
            ],
        };
        assert_eq!(playlists_from_json(&playlists_to_json(&p)).unwrap(), p);
    }
}
