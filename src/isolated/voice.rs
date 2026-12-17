//! Bounded retrieval for a single launcher-bound private session.
use super::approval;
use crate::db::Database;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::time::{Duration, Instant};

type Reply = Result<Value, String>;
struct Job {
    query: String,
    reply: SyncSender<Reply>,
}
struct Pending {
    key: String,
    generation: i64,
    reply: Receiver<Reply>,
}
pub(super) struct Voice {
    version: Connection,
    project: String,
    profile: Option<(i64, Instant, Value)>,
    send: SyncSender<Job>,
    pending: Option<Pending>,
    cached: Option<(String, i64, Instant, Value)>,
}

fn topic(query: &str) -> Option<String> {
    if query.is_empty() || query.len() > 180 {
        return None;
    }
    let text = query.trim_end_matches('?').trim().to_lowercase();
    match text.as_str() {
        "current tasks" | "tâches en cours" => return Some(":tasks".into()),
        "recent decisions" | "décisions récentes" => return Some(":decisions".into()),
        _ => (),
    }
    let subject = [
        "what is my ",
        "what's my ",
        "what are my ",
        "quelle est ma ",
        "quel est mon ",
        "quelles sont mes ",
        "quels sont mes ",
    ]
    .iter()
    .find_map(|prefix| text.strip_prefix(prefix))
    .unwrap_or(&text);
    let key = subject.split_whitespace().collect::<Vec<_>>().join("_");
    if key.is_empty()
        || key.len() > 128
        || !key
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
    {
        return None;
    }
    Some(key)
}

fn retrieve(db: &Database, query: &str, project: &str) -> Reply {
    if query.is_empty() {
        let profile = db.get_user_profile(Some(240))?;
        return Ok(json!({"level":1,"status":"profile","profile":profile}));
    }
    let (hits, confidence) = db.search_at(
        chrono::Utc::now(),
        query,
        5,
        Some(project),
        None,
        None,
        None,
    )?;
    let status = if confidence.degraded.is_some() {
        "unavailable"
    } else if hits.is_empty() {
        "not_found"
    } else if confidence.abstain {
        "uncertain"
    } else {
        "evidence"
    };
    let evidence: Vec<_> = hits
        .iter()
        .take(3)
        .map(|hit| {
            json!({
                "id": hit.memory.id,
                "excerpt": hit.memory.content.chars().take(200).collect::<String>(),
                "truncated": hit.memory.content.chars().count() > 200,
                "source": hit.memory.source,
                "updated": hit.memory.updated_at,
                "project": hit.memory.project
            })
        })
        .collect();
    Ok(
        json!({"level":3,"status":status,"abstain":confidence.abstain,"confidence":confidence,"evidence":evidence}),
    )
}

impl Voice {
    fn current(&self, answer: &Value) -> Result<bool, String> {
        let Some(items) = answer["evidence"].as_array() else {
            return Ok(answer["status"] == "profile");
        };
        for item in items {
            let valid: bool = self.version.query_row(
                "SELECT EXISTS(SELECT 1 FROM memories WHERE id=?1 AND updated_at=?2 AND source=?3
                 AND project=?4 AND expires_at IS NULL AND kind='fact'
                 AND NOT EXISTS (SELECT 1 FROM json_each(memories.tags) WHERE value='superseded')
                 AND json_extract(metadata,'$.superseded_by') IS NULL)",
                rusqlite::params![item["id"].as_str(),item["updated"].as_str(),item["source"].as_str(),item["project"].as_str()],
                |row| row.get(0)
            ).map_err(|e|e.to_string())?;
            if !valid {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn start(path: &Path, project: String) -> Result<Self, String> {
        let version = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| e.to_string())?;
        version
            .busy_timeout(Duration::ZERO)
            .map_err(|e| e.to_string())?;
        let (send, receive) = mpsc::sync_channel::<Job>(1);
        let scope = project.clone();
        let path = path.to_owned();
        std::thread::Builder::new()
            .name("mp-background-recall".into())
            .spawn(move || {
                let mut store = None;
                let reader = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY);
                while let Ok(job) = receive.recv() {
                    let answer = (|| {
                        let reader = reader.as_ref().map_err(|e| e.to_string())?;
                        if store.is_none() {
                            store = Some(Database::open_at(&path)?);
                        }
                        let db = store.as_ref().ok_or("Worker unavailable")?;
                        let mut answer = retrieve(db, &job.query, &project)?;
                        if job.query.is_empty() {
                            answer["confirmed"] = json!(approval::active(reader, &project, "")?);
                        }
                        Ok(answer)
                    })();
                    let _ = job.reply.send(answer);
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            version,
            project: scope,
            profile: None,
            send,
            pending: None,
            cached: None,
        })
    }

    pub(super) fn review_revision(&self) -> Result<i64, String> {
        approval::review_revision(&self.version)
    }
    pub(super) fn generation(&self) -> Result<i64, String> {
        approval::generation(&self.version)
    }

    pub(super) fn read(&mut self, query: &str, budget: Duration) -> Reply {
        let start = Instant::now();
        if query.len() > 4096 {
            return Err("Expected at most 4096 bytes".into());
        }
        let generation = self.generation()?;
        if query.is_empty() {
            if let Some((revision, at, answer)) = &self.profile {
                if *revision == generation && at.elapsed() < Duration::from_secs(10) {
                    self.pending = None;
                    return Ok(answer.clone());
                }
            }
        } else if let Some(slot) = topic(query) {
            let items = approval::active(&self.version, &self.project, &slot)?;
            if !items.is_empty() && generation == self.generation()? {
                self.pending = None;
                return Ok(
                    json!({"level":2,"status":"evidence","reviewed":true,"abstain":false,"evidence":items}),
                );
            }
        }
        if let Some((key, revision, at, answer)) = &self.cached {
            if key == query
                && *revision == generation
                && at.elapsed() < Duration::from_secs(10)
                && self.current(answer)?
            {
                self.pending = None;
                let mut hit = answer.clone();
                hit["level"] = json!(2);
                return Ok(hit);
            }
        }
        // An interrupted turn can never satisfy a different query or revision.
        if self
            .pending
            .as_ref()
            .is_none_or(|job| job.key != query || job.generation != generation)
        {
            self.pending = None;
            let (reply, receiver) = mpsc::sync_channel(1);
            match self.send.try_send(Job {
                query: query.to_owned(),
                reply,
            }) {
                Ok(()) => {
                    self.pending = Some(Pending {
                        key: query.to_owned(),
                        generation,
                        reply: receiver,
                    })
                }
                Err(mpsc::TrySendError::Full(_)) => {
                    return Ok(json!({"status":"busy","abstain":true}))
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err("Worker disconnected".into())
                }
            }
        }
        let pending = self.pending.as_ref().ok_or("Missing retrieval job")?;
        let response = match pending.reply.try_recv() {
            Ok(reply) => Ok(reply),
            Err(TryRecvError::Disconnected) => Err(mpsc::RecvTimeoutError::Disconnected),
            Err(TryRecvError::Empty) => pending
                .reply
                .recv_timeout(budget.saturating_sub(start.elapsed())),
        };
        match response {
            Ok(reply) => {
                self.pending = None;
                let mut answer = reply?;
                if self.generation()? != generation || !self.current(&answer)? {
                    return Ok(json!({"status":"stale","abstain":true}));
                }
                if answer["status"] == "profile" {
                    answer["revision"] = json!(approval::encode(&approval::digest(
                        &answer.to_string(),
                        &generation.to_string()
                    )));
                    self.profile = Some((generation, Instant::now(), answer.clone()));
                }
                if answer["status"] == "evidence" {
                    self.cached =
                        Some((query.to_owned(), generation, Instant::now(), answer.clone()));
                }
                Ok(answer)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(json!({"status":"pending","abstain":true})),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.pending = None;
                Err("Worker disconnected".into())
            }
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.profile = None;
        self.cached = None;
        self.pending = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expiration_invalidates_a_hit_without_a_journal_change() {
        let version = Connection::open_in_memory().unwrap();
        version.execute_batch(
            "CREATE TABLE memories(id TEXT,updated_at TEXT,source TEXT,project TEXT,expires_at TEXT,kind TEXT,tags TEXT,metadata TEXT);
             INSERT INTO memories VALUES ('one','today','observation','garden',NULL,'fact','[]',NULL);"
        ).unwrap();
        let (send, _receiver) = mpsc::sync_channel(1);
        let voice = Voice {
            version,
            project: "garden".into(),
            profile: None,
            send,
            pending: None,
            cached: None,
        };
        let answer = json!({"evidence":[{"id":"one","updated":"today","source":"observation","project":"garden"}]});
        assert!(voice.current(&answer).unwrap());
        voice
            .version
            .execute_batch("UPDATE memories SET expires_at='2001-01-01'")
            .unwrap();
        assert!(!voice.current(&answer).unwrap());
    }

    #[test]
    fn cancellation_and_revision_changes_never_replay_old_evidence() {
        let version = Connection::open_in_memory().unwrap();
        version
            .execute_batch("CREATE TABLE memory_changes(seq INTEGER PRIMARY KEY); CREATE TABLE private_epoch(id,rev); INSERT INTO private_epoch VALUES(1,0)")
            .unwrap();
        let (send, receive) = mpsc::sync_channel(1);
        let mut voice = Voice {
            version,
            project: "garden".into(),
            profile: None,
            send,
            pending: None,
            cached: None,
        };
        let now = Duration::ZERO;
        assert_eq!(voice.read("one!", now).unwrap()["status"], "pending");
        let old = receive.recv().unwrap();
        assert_eq!(voice.read("two!", now).unwrap()["status"], "pending");
        assert!(old.reply.send(Ok(json!({"status":"evidence"}))).is_err());
        let current = receive.recv().unwrap();
        current
            .reply
            .send(Ok(json!({"status":"evidence","level":3,"evidence":[]})))
            .unwrap();
        assert_eq!(voice.read("two!", now).unwrap()["level"], 3);
        assert_eq!(voice.read("two!", now).unwrap()["level"], 2);
        voice
            .version
            .execute_batch("INSERT INTO memory_changes DEFAULT VALUES")
            .unwrap();
        assert_eq!(voice.read("two!", now).unwrap()["status"], "pending");
        let stale = receive.recv().unwrap();
        voice.invalidate();
        assert!(stale.reply.send(Ok(json!({"status":"evidence"}))).is_err());
        assert_eq!(voice.read("two!", now).unwrap()["status"], "pending");
    }
}
