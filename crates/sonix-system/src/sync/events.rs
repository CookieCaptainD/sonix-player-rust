//! The event log: everything the player did with synced items (started,
//! where it was, finished, deleted), appended to <card>/.local/sync/
//! events.jsonl as it happens and uploaded in batches at the next sync. An
//! event keeps its id until the proxy has answered for it, so a batch sent
//! again after a lost reply is a duplicate there, not a second play.

use super::model::quote;
use crate::core::json::Doc;
use std::io::Write;
use std::path::PathBuf;

pub const FILE: &str = "events.jsonl";
/// Past this the oldest positions go first: they are superseded anyway.
pub const MAX_PENDING: usize = 5000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventKind {
    PlayStarted,
    Progress { position_ms: i64, finished: bool },
    PlayFinished,
    RemovedLocally,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub id: String,
    pub kind: EventKind,
    pub item_id: String,
    pub at_ms: i64,
}

impl Event {
    pub fn to_json(&self) -> String {
        let (ty, extra) = match self.kind {
            EventKind::PlayStarted => ("play_started", String::new()),
            EventKind::PlayFinished => ("play_finished", String::new()),
            EventKind::RemovedLocally => ("removed_locally", String::new()),
            EventKind::Progress { position_ms, finished } => ("progress", format!(",\"position_ms\":{position_ms},\"finished\":{finished}")),
        };
        format!(
            "{{\"event_id\":{},\"type\":\"{ty}\",\"item_id\":{},\"occurred_at_ms\":{}{extra}}}",
            quote(&self.id),
            quote(&self.item_id),
            self.at_ms
        )
    }

    pub fn from_json(line: &str) -> Option<Event> {
        let d = Doc::parse(line)?;
        let r = d.root();
        let kind = match d.obj_str(r, "type")?.as_str() {
            "play_started" => EventKind::PlayStarted,
            "play_finished" => EventKind::PlayFinished,
            "removed_locally" => EventKind::RemovedLocally,
            "progress" => EventKind::Progress { position_ms: d.obj_int(r, "position_ms", 0), finished: d.obj_bool(r, "finished", false) },
            _ => return None,
        };
        Some(Event { id: d.obj_str(r, "event_id")?, kind, item_id: d.obj_str(r, "item_id")?, at_ms: d.obj_int(r, "occurred_at_ms", 0) })
    }
}

/// The queue in memory and on the card.
pub struct EventLog {
    path: Option<PathBuf>,
    /// Unique per run of the player: ids from different runs never meet.
    epoch: String,
    seq: u64,
    pending: Vec<Event>,
}

impl EventLog {
    /// None as path: memory only (tests, no card).
    pub fn open(path: Option<PathBuf>, epoch: &str) -> EventLog {
        let pending = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|t| t.lines().filter_map(Event::from_json).collect())
            .unwrap_or_default();
        EventLog { path, epoch: epoch.to_string(), seq: 0, pending }
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn pending(&self) -> &[Event] {
        &self.pending
    }

    /// Records one event; on the card at once (one appended line).
    pub fn append(&mut self, kind: EventKind, item_id: &str, at_ms: i64) -> Event {
        self.seq += 1;
        let e = Event { id: format!("{}-{}", self.epoch, self.seq), kind, item_id: item_id.to_string(), at_ms };
        self.pending.push(e.clone());
        if self.pending.len() > MAX_PENDING {
            if let Some(i) = self.pending.iter().position(|e| matches!(e.kind, EventKind::Progress { .. })) {
                self.pending.remove(i);
            } else {
                self.pending.remove(0);
            }
            self.rewrite();
        } else if let Some(p) = &self.path {
            let r = (|| {
                if let Some(d) = p.parent() {
                    std::fs::create_dir_all(d)?;
                }
                let mut f = std::fs::OpenOptions::new().create(true).append(true).open(p)?;
                f.write_all(format!("{}\n", e.to_json()).as_bytes())
            })();
            if let Err(err) = r {
                crate::log_err!("sync: cannot append an event: {err}");
            }
        }
        e
    }

    /// The next batch to upload.
    pub fn batch(&self, max: usize) -> &[Event] {
        &self.pending[..self.pending.len().min(max)]
    }

    /// `POST /v1/events` body for a batch.
    pub fn body(batch: &[Event]) -> String {
        format!("{{\"events\":[{}]}}", batch.iter().map(Event::to_json).collect::<Vec<_>>().join(","))
    }

    /// The proxy has answered for these: they leave the queue.
    pub fn ack(&mut self, ids: &[String]) -> usize {
        let before = self.pending.len();
        self.pending.retain(|e| !ids.contains(&e.id));
        let n = before - self.pending.len();
        if n > 0 {
            self.rewrite();
        }
        n
    }

    fn rewrite(&self) {
        let Some(p) = &self.path else { return };
        let text: String = self.pending.iter().map(|e| e.to_json() + "\n").collect();
        if let Err(e) = super::store::write_atomic(p, text.as_bytes()) {
            crate::log_err!("sync: cannot rewrite the event log: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sonix-sync-ev-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d.join(FILE)
    }

    #[test]
    fn persisted_ids_survive_and_ack_removes() {
        let p = tmp("persist");
        let mut log = EventLog::open(Some(p.clone()), "e1");
        let a = log.append(EventKind::PlayStarted, "itm_a", 1000);
        let b = log.append(EventKind::Progress { position_ms: 5000, finished: false }, "itm_a", 2000);
        let c = log.append(EventKind::PlayFinished, "itm_a", 3000);
        assert_ne!(a.id, b.id);

        // Reopened (a restart): the same events with the same ids.
        let mut again = EventLog::open(Some(p.clone()), "e2");
        assert_eq!(again.pending(), &[a.clone(), b.clone(), c.clone()]);
        // A new run's ids cannot collide with the old run's.
        let d = again.append(EventKind::RemovedLocally, "itm_b", 4000);
        assert!(d.id.starts_with("e2-"));

        // A batch of two; the reply lost: the same batch goes again, same ids.
        let first: Vec<String> = again.batch(2).iter().map(|e| e.id.clone()).collect();
        assert_eq!(first, vec![a.id.clone(), b.id.clone()]);
        assert_eq!(again.batch(2).iter().map(|e| e.id.clone()).collect::<Vec<_>>(), first);
        assert_eq!(again.ack(&first), 2);
        assert_eq!(again.ack(&first), 0, "acking twice is harmless");
        let reread = EventLog::open(Some(p.clone()), "e3");
        assert_eq!(reread.pending(), &[c, d]);
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn body_is_valid_json() {
        let mut log = EventLog::open(None, "x");
        log.append(EventKind::Progress { position_ms: 7, finished: true }, "it\"m", 9);
        let body = EventLog::body(log.batch(10));
        let d = Doc::parse(&body).unwrap();
        let ev = d.path(d.root(), "events.0").unwrap();
        assert_eq!(d.obj_str(ev, "item_id").as_deref(), Some("it\"m"));
        assert_eq!(d.obj_int(ev, "position_ms", 0), 7);
        assert_eq!(Event::from_json(&log.pending()[0].to_json()).as_ref(), Some(&log.pending()[0]));
    }

    #[test]
    fn cap_drops_positions_first() {
        let mut log = EventLog::open(None, "x");
        log.append(EventKind::PlayFinished, "a", 1);
        for i in 0..MAX_PENDING {
            log.append(EventKind::Progress { position_ms: i as i64, finished: false }, "a", 2);
        }
        assert_eq!(log.len(), MAX_PENDING);
        assert_eq!(log.pending()[0].kind, EventKind::PlayFinished);
    }
}
