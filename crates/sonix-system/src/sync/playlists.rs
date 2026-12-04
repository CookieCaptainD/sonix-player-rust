//! The proxy's playlists on the player, offline: `GET /v1/playlists` as kept
//! in playlists.json, its item ids turned into the files on the card through
//! the sync state. Items not on the card (yet) are left out. Smart playlists
//! are evaluated again over what the proxy chose, with what the player heard
//! since (plays, positions, finished books), see [`super::smart`].

use super::model::{Kind, Meta, PlaylistKind, PlaylistSet};
use super::smart::{Field, Fields, SmartPlaylist, Value};
use super::store::{LocalProgress, LocalStat, Record, State};
use std::collections::BTreeMap;

/// One item of a playlist, playable: every file of it is on the card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub item_id: String,
    pub kind: Kind,
    pub title: String,
    /// In order; a book or a multi-part item has several.
    pub files: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub subscription_id: String,
    pub name: String,
    pub smart: bool,
    /// The player's own evaluation decided the entries (else the proxy's list).
    pub reevaluated: bool,
    pub entries: Vec<Entry>,
    /// Of the proxy's list: not on the card, or dropped by the evaluation.
    pub left_out: usize,
}

/// What the player knows of an item, as the smart rules read it.
struct Local<'a> {
    rec: &'a Record,
    meta: &'a Meta,
    stat: Option<&'a LocalStat>,
    progress: Option<LocalProgress>,
}

impl Local<'_> {
    fn duration_ms(&self) -> Option<i64> {
        self.meta.duration_ms.or_else(|| self.rec.files.iter().map(|f| f.duration_ms).sum())
    }

    /// (position ms, finished), books and episodes only.
    fn position(&self) -> Option<(i64, bool)> {
        if self.rec.kind == Kind::Track {
            return None;
        }
        self.progress
            .map(|p| (p.position_ms, p.finished))
            .or_else(|| self.rec.remote_progress.map(|p| (p.position_ms, p.finished)))
            .or(Some((0, false)))
    }

    fn last_played_ms(&self) -> i64 {
        let heard = if self.rec.kind == Kind::Track { 0 } else { self.progress.map_or(0, |p| p.at_ms) };
        self.stat.map_or(0, |s| s.last_played_ms).max(heard)
    }
}

impl Fields for Local<'_> {
    fn field(&self, f: Field) -> Value {
        let m = self.meta;
        match f {
            Field::Title => Value::Str(self.rec.title.clone()),
            Field::Album => Value::opt_str(m.album.as_deref()),
            Field::Artist => Value::opt_str(m.artist.as_deref()),
            Field::AlbumArtist => Value::opt_str(m.album_artist.as_deref()),
            Field::Genre => Value::opt_str(m.genre.as_deref()),
            // The proxy means the path on its server, not the one on the card.
            Field::FilePath => Value::Unknown,
            // The extension of the file name only (a dot in a folder is not one).
            Field::FileType => Value::opt_str(self.rec.files.first().and_then(|f| std::path::Path::new(&f.path).extension()).and_then(|e| e.to_str())),
            Field::TrackNumber => Value::opt_num(m.track_no),
            Field::DiscNumber => Value::opt_num(m.disc_no),
            Field::Year => Value::opt_num(m.year),
            Field::Duration => self.duration_ms().map_or(Value::None, |d| Value::Num(d as f64 / 1000.0)),
            Field::Size => Value::Num(self.rec.files.iter().filter_map(|f| f.size).sum::<u64>() as f64),
            Field::Rating => Value::Num(m.rating.unwrap_or(0) as f64),
            Field::PlayCount => Value::Num(self.stat.map_or(m.play_count, |s| s.play_count(m.play_count)) as f64),
            // The proxy knows; the player only what it heard itself.
            Field::LastPlayed => match self.last_played_ms() {
                0 => Value::Unknown,
                t => Value::DateAtLeast(t),
            },
            // Not sent by the proxy at all.
            Field::BitRate | Field::Loved | Field::DateAdded => Value::Unknown,
            Field::Date => m.published_at_ms.map_or(Value::None, Value::Date),
            Field::HasCoverArt => Value::Bool(self.rec.has_cover),
            Field::Author => Value::opt_str(m.author.as_deref()),
            Field::Narrator => Value::opt_str(m.narrator.as_deref()),
            Field::Series => Value::opt_str(m.series.as_deref()),
            Field::SeriesIndex => m.series_index.as_deref().and_then(|s| s.trim().parse::<f64>().ok()).map_or(Value::None, Value::Num),
            Field::Progress => match (self.position(), self.duration_ms()) {
                (None, _) => Value::None,
                (Some((_, true)), _) => Value::Num(100.0),
                (Some((p, false)), Some(d)) if d > 0 => Value::Num((p as f64 * 100.0 / d as f64).clamp(0.0, 100.0)),
                (Some(_), _) => Value::Num(0.0),
            },
            Field::Finished => self.position().map_or(Value::None, |(_, f)| Value::Bool(f)),
            Field::InProgress => self.position().map_or(Value::None, |(p, f)| Value::Bool(p > 0 && !f)),
            Field::Kind => Value::Str(self.rec.kind.as_str().into()),
        }
    }
}

fn entry(r: &Record) -> Entry {
    let mut files: Vec<_> = r.files.iter().collect();
    files.sort_by_key(|f| f.index);
    Entry { item_id: r.id.clone(), kind: r.kind, title: r.title.clone(), files: files.into_iter().map(|f| f.path.clone()).collect() }
}

/// Every playlist with its entries on the card. `now_ms` <= 0 (the clock is
/// not set) keeps the proxy's lists: date rules would be wrong.
pub fn resolve(set: &PlaylistSet, state: &State, progress: &BTreeMap<String, LocalProgress>, stats: &BTreeMap<String, LocalStat>, now_ms: i64) -> Vec<Resolved> {
    set.playlists
        .iter()
        .map(|pl| {
            let on_card: Vec<&Record> = pl
                .item_ids
                .iter()
                .filter_map(|id| state.items.get(id))
                .filter(|r| !r.files.is_empty() && r.files.iter().all(|f| f.done))
                .collect();
            let smart = pl.kind == PlaylistKind::Smart;
            let rule = if smart && now_ms > 0 { pl.definition.as_deref().map(SmartPlaylist::parse) } else { None };
            let rule = match rule {
                Some(Ok(r)) => Some(r),
                Some(Err(e)) => {
                    crate::log_info!("sync: smart playlist '{}' kept as the proxy sent it: {e}", pl.name);
                    None
                }
                None => None,
            };
            // An item stored before the player kept its fields: the
            // evaluation would be wrong for it, so none happens.
            let locals: Option<Vec<Local>> = on_card
                .iter()
                .map(|r| Some(Local { rec: r, meta: r.meta.as_ref()?, stat: stats.get(&r.id), progress: progress.get(&r.id).copied() }))
                .collect();
            let (entries, reevaluated) = match (rule, locals) {
                (Some(rule), Some(locals)) => (rule.evaluate(&locals, now_ms).into_iter().map(|i| entry(on_card[i])).collect::<Vec<_>>(), true),
                _ => (on_card.iter().map(|r| entry(r)).collect(), false),
            };
            Resolved {
                subscription_id: pl.subscription_id.clone(),
                name: pl.name.clone(),
                smart,
                reevaluated,
                left_out: pl.item_ids.len().saturating_sub(entries.len()),
                entries,
            }
        })
        .collect()
}
