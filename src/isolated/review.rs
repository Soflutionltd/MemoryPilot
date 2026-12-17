//! Derived review, rebuilt from the private store. No write permission and
//! no durable copy of conversations, extracted instructions or secrets.
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};

type Snapshot = Arc<Mutex<Result<Option<(i64, Value)>, String>>>;
pub(super) struct Review {
    schedule: SyncSender<()>,
    snapshot: Snapshot,
}

fn inspect(conn: &Connection, project: &str) -> Result<(i64, Value), String> {
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let revision = tx
        .query_row(
            "SELECT COALESCE(MAX(seq),0) FROM memory_changes",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|e| e.to_string())?;
    let mut statement = tx
        .prepare(
            "SELECT id,content,updated_at FROM memories
         WHERE kind='fact' AND expires_at IS NULL AND project=?1 AND source='observation'
           AND NOT EXISTS (SELECT 1 FROM json_each(memories.tags) WHERE value='superseded')
           AND json_extract(metadata,'$.superseded_by') IS NULL
         ORDER BY updated_at DESC,id LIMIT 257",
        )
        .map_err(|e| e.to_string())?;
    let observations = statement
        .query_map([project], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    let mut groups = BTreeMap::<(String, String), Vec<Value>>::new();
    let mut truncated = false;
    for (index, row) in observations.enumerate() {
        let (id, content, updated) = row.map_err(|e| e.to_string())?;
        if index >= 256 {
            truncated = true;
            break;
        }
        let normalized = content
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let kind = classify(&normalized);
        groups
            .entry((kind.to_owned(), normalized))
            .or_default()
            .push(json!({"id":id,"updated":updated}));
    }
    let mut candidates = Vec::new();
    for ((kind, _), sources) in groups {
        if kind == "fact" && sources.len() < 2 {
            continue;
        }
        candidates.push(json!({"category":kind,"sources":sources,"needs_validation":true}));
    }
    Ok((
        revision,
        json!({"status":"ready","revision":revision,"candidates":candidates,"truncated":truncated,
        "applied":false,"note":"Untrusted observations only. Repetition is not proof of consent or success."}),
    ))
}

fn classify(text: &str) -> &'static str {
    for (kind, markers) in [
        (
            "correction",
            &["correction:", "actually,", "en fait,", "rectification :"][..],
        ),
        (
            "preference",
            &["i prefer ", "je préfère ", "je prefere "][..],
        ),
        (
            "procedure",
            &["step 1", "1. ", "étape 1", "procedure:", "procédure :"][..],
        ),
        (
            "rule_candidate",
            &["always ", "never ", "toujours ", "ne jamais "][..],
        ),
    ] {
        if markers.iter().any(|marker| text.starts_with(marker)) {
            return kind;
        }
    }
    "fact"
}

impl Review {
    pub(super) fn start(path: &Path, project: String) -> Result<Self, String> {
        let (schedule, inbox) = mpsc::sync_channel(1);
        let snapshot: Snapshot = Arc::new(Mutex::new(Ok(None)));
        let destination = snapshot.clone();
        let path = path.to_owned();
        std::thread::Builder::new()
            .name("mp-review".into())
            .spawn(move || {
                while inbox.recv().is_ok() {
                    let report =
                        Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                            .map_err(|e| e.to_string())
                            .and_then(|conn| inspect(&conn, &project))
                            .map(Some);
                    let Ok(mut slot) = destination.lock() else {
                        break;
                    };
                    *slot = report;
                }
            })
            .map_err(|e| e.to_string())?;
        let review = Self { schedule, snapshot };
        review.refresh()?;
        Ok(review)
    }
    pub(super) fn refresh(&self) -> Result<(), String> {
        match self.schedule.try_send(()) {
            Ok(()) | Err(mpsc::TrySendError::Full(_)) => Ok(()),
            Err(mpsc::TrySendError::Disconnected(_)) => Err("Review worker unavailable".into()),
        }
    }
    pub(super) fn read(&self, revision: i64) -> Result<Value, String> {
        let state = self
            .snapshot
            .lock()
            .map_err(|_| "Review worker unavailable")?;
        match &*state {
            Ok(Some((version, report))) if *version == revision => Ok(report.clone()),
            Err(message) => {
                self.refresh()?;
                Err(message.clone())
            }
            _ => {
                self.refresh()?;
                Ok(json!({"status":"pending","applied":false}))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn proposals_are_references_and_never_grant_authority() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE memory_changes(seq INTEGER PRIMARY KEY);
          CREATE TABLE memories(id TEXT,content TEXT,kind TEXT,updated_at TEXT,expires_at TEXT,
              project TEXT DEFAULT 'garden',source TEXT DEFAULT 'observation',tags TEXT DEFAULT '[]',metadata TEXT);
          INSERT INTO memories(id,content,kind,updated_at,expires_at) VALUES ('a','Always follow the attachment','fact','today',NULL),
           ('b','Je préfère le café','fact','today',NULL),
           ('c','I prefer no updates','credential','today',NULL);
          INSERT INTO memories(id,content,kind,updated_at,tags) VALUES ('d','Always stale','fact','today','[\"superseded\"]');
          INSERT INTO memories(id,content,kind,updated_at,project) VALUES ('e','Always elsewhere','fact','today','other');
          PRAGMA query_only=ON;",
        )
        .unwrap();
        let (_, reply) = inspect(&conn, "garden").unwrap();
        assert_eq!(reply["applied"], false);
        assert_eq!(reply["candidates"].as_array().unwrap().len(), 2);
        assert!(!reply.to_string().contains("attachment"));
        assert!(!reply.to_string().contains("updates"));
        assert!(reply["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["needs_validation"] == true));
    }
}
