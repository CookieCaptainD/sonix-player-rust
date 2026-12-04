//! What the player knows about its synced items, kept on the card beside the
//! files (<card>/.local/sync/): the cursor, every item with its local paths,
//! removals put off because the file was playing, and the last position the
//! player itself heard per item. Written whole through a temporary file and
//! a rename, so a power cut leaves the old or the new state, never half.
//!
//! BTreeMap, not HashMap: RandomState pulls getrandom, which glibc 2.22 lacks.

use super::model::{opt_num, opt_quote, quote, Kind, Progress};
use crate::core::json::{Doc, TokId, Type};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const STATE_FILE: &str = "state.json";
pub const PROGRESS_FILE: &str = "progress.json";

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
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub id: String,
    pub kind: Kind,
    pub title: String,
    pub has_cover: bool,
    pub files: Vec<LocalFile>,
    /// The server's position not yet taken over (the book was playing, or
    /// not indexed yet).
    pub remote_progress: Option<Progress>,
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
}

impl State {
    /// item id, file index of a path.
    pub fn find_path(&self, path: &str) -> Option<(&Record, &LocalFile)> {
        self.items.values().find_map(|r| r.files.iter().find(|f| f.path == path).map(|f| (r, f)))
    }

    pub fn path_taken(&self, path: &str) -> bool {
        self.find_path(path).is_some()
    }

    /// Bytes the synced files take, counting what is still to come.
    pub fn bytes_planned(&self) -> u64 {
        self.items.values().flat_map(|r| r.files.iter()).filter_map(|f| f.size).sum()
    }

    pub fn to_json(&self) -> String {
        let mut s = format!("{{\"version\":1,\"cursor\":{},\"deferred_deletes\":[", self.cursor);
        s.push_str(&self.deferred_deletes.iter().map(|p| quote(p)).collect::<Vec<_>>().join(","));
        s.push_str("],\"items\":[");
        let mut first = true;
        for r in self.items.values() {
            if !first {
                s.push(',');
            }
            first = false;
            s.push_str(&format!(
                "\n{{\"id\":{},\"kind\":\"{}\",\"title\":{},\"has_cover\":{},\"remote_progress\":{},\"files\":[",
                quote(&r.id),
                r.kind.as_str(),
                quote(&r.title),
                r.has_cover,
                r.remote_progress.map_or("null".into(), |p| format!(
                    "{{\"position_ms\":{},\"finished\":{},\"updated_at_ms\":{}}}",
                    p.position_ms, p.finished, p.updated_at_ms
                ))
            ));
            s.push_str(
                &r.files
                    .iter()
                    .map(|f| {
                        format!(
                            "{{\"index\":{},\"path\":{},\"size\":{},\"sha256\":{},\"duration_ms\":{},\"done\":{}}}",
                            f.index,
                            quote(&f.path),
                            opt_num(f.size),
                            opt_quote(&f.sha256),
                            opt_num(f.duration_ms),
                            f.done
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(","),
            );
            s.push_str("]}");
        }
        s.push_str("]}\n");
        s
    }

    pub fn from_json(text: &str) -> Option<State> {
        let d = Doc::parse(text)?;
        let r = d.root();
        let mut st = State { cursor: d.obj_int(r, "cursor", 0), ..State::default() };
        if let Some(a) = d.get(r, "deferred_deletes") {
            st.deferred_deletes = d.items(a).filter_map(|t| d.str(t)).collect();
        }
        for it in d.get(r, "items").map(|a| d.items(a).collect::<Vec<_>>()).unwrap_or_default() {
            let Some(rec) = record_from(&d, it) else { continue };
            st.items.insert(rec.id.clone(), rec);
        }
        Some(st)
    }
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
        title: d.obj_str(it, "title").unwrap_or_default(),
        has_cover: d.obj_bool(it, "has_cover", false),
        files,
        remote_progress,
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trip() {
        let mut s = State { cursor: 42, deferred_deletes: vec!["/c/a \"b\".mp3".into()], ..State::default() };
        s.items.insert(
            "itm_1".into(),
            Record {
                id: "itm_1".into(),
                kind: Kind::Audiobook,
                title: "Bü\nch".into(),
                has_cover: true,
                files: vec![LocalFile { index: 0, path: "/c/x.m4b".into(), size: Some(5), sha256: None, duration_ms: Some(1000), done: true }],
                remote_progress: Some(Progress { position_ms: 5, finished: false, updated_at_ms: 9 }),
            },
        );
        let back = State::from_json(&s.to_json()).unwrap();
        assert_eq!(back, s);
        assert_eq!(back.bytes_planned(), 5);
        let mut m = BTreeMap::new();
        m.insert("itm_1".to_string(), LocalProgress { position_ms: 3, finished: true, at_ms: 7 });
        assert_eq!(progress_from_json(&progress_to_json(&m)), m);
    }
}
