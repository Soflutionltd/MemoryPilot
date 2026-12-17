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
    schedule: SyncSender<usize>,
    snapshot: Snapshot,
}

#[derive(Default)]
struct Index {
    revision: Option<(i64, i64)>,
    groups: BTreeMap<(&'static str, [u8; 32]), Group>,
    offset: usize,
    truncated: bool,
}
#[derive(Default)]
struct Group {
    count: i64,
    sources: Vec<(String, String, [u8; 32])>,
    conflict: Option<[u8; 32]>,
}
fn subject(text: &str) -> Option<[u8; 32]> {
    for prefix in [
        "always ",
        "never ",
        "toujours ",
        "ne jamais ",
        "i prefer ",
        "i no longer prefer ",
        "je préfère ",
        "je ne préfère plus ",
    ] {
        if let Some(body) = text.strip_prefix(prefix) {
            return Some(super::approval::digest(
                body.trim_end_matches(['.', '!']),
                "",
            ));
        }
    }
    for sep in [" = ", " is ", " est ", ": "] {
        if let Some((property, _)) = text.split_once(sep) {
            if !matches!(property, "correction" | "rectification") {
                return Some(super::approval::digest(property, ""));
            }
        }
    }
    None
}

fn inspect(index: &mut Index, conn: &Connection, project: &str) -> Result<(i64, Value), String> {
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let revision = super::approval::generation(&tx)?;
    let visible = super::approval::review_revision(&tx)?;
    let seq: i64 = tx
        .query_row("SELECT COALESCE(MAX(seq),0) FROM memory_changes", [], |r| {
            r.get(0)
        })
        .map_err(|e| e.to_string())?;
    let mut since = None;
    if let Some((previous, epoch)) = index.revision.take() {
        if seq.saturating_sub(previous) <= 100000 - index.groups.len() as i64
            && previous <= seq
            && epoch == revision - seq
            && !tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM memory_changes WHERE seq>? AND action!='added')",
                    [previous],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(|e| e.to_string())?
        {
            since = Some(previous)
        }
    }
    let delta = if since.is_some() {
        "AND id IN (SELECT memory_id FROM memory_changes WHERE seq>?2)"
    } else {
        *index = Index {
            offset: index.offset,
            ..Index::default()
        };
        "AND ?2=0"
    };
    let mut statement = tx
        .prepare(&format!(
            "SELECT id,content,updated_at FROM memories
         WHERE kind='fact' AND expires_at IS NULL AND project=?1 AND source='observation'
           AND NOT EXISTS (SELECT 1 FROM json_each(memories.tags) WHERE value='superseded')
           AND json_extract(metadata,'$.superseded_by') IS NULL
         {delta} ORDER BY updated_at DESC,rowid DESC"
        ))
        .map_err(|e| e.to_string())?;
    let observations = statement
        .query_map(rusqlite::params![project, since.unwrap_or(0)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    let groups = &mut index.groups;
    for row in observations {
        let (id, content, updated) = row.map_err(|e| e.to_string())?;
        let normalized = normalize(&content);
        let kind = classify(&normalized);
        let digest = super::approval::digest(normalized.trim_end_matches(['.', '!']), "");
        let key = (kind, digest);
        if groups.len() >= 100000 && !groups.contains_key(&key) {
            index.truncated = true;
            continue;
        }
        let group = groups.entry(key).or_default();
        group.count += 1;
        if group.sources.len() < 4 {
            group.sources.push((
                id,
                updated.clone(),
                super::approval::digest(&content, &updated),
            ));
        }
        if kind != "fact" {
            group.conflict = subject(&normalized)
        }
    }
    index.revision = Some((seq, revision - seq));
    // Count all live, matching receipts, even when the source is not among the four examples.
    let mut mentions=tx.prepare("SELECT m.content,m.updated_at,p.version,count(*) FROM private_mentions p JOIN memories m ON m.id=p.source_id WHERE m.project=? AND m.kind='fact' AND m.source='observation' AND m.expires_at IS NULL
 AND NOT EXISTS (SELECT 1 FROM json_each(m.tags) WHERE value='superseded')
 AND json_extract(m.metadata,'$.superseded_by') IS NULL GROUP BY p.source_id,p.version").map_err(|e|e.to_string())?;
    let mut counts = BTreeMap::<[u8; 32], i64>::new();
    let mut receipts = mentions.query([project]).map_err(|e| e.to_string())?;
    while let Some(row) = receipts.next().map_err(|e| e.to_string())? {
        let content: String = row.get(0).map_err(|e| e.to_string())?;
        let updated: String = row.get(1).map_err(|e| e.to_string())?;
        let version: [u8; 32] = row.get(2).map_err(|e| e.to_string())?;
        if version == super::approval::digest(&content, &updated) {
            let normalized = normalize(&content);
            let key = super::approval::digest(normalized.trim_end_matches(['.', '!']), "");
            *counts.entry(key).or_default() += row.get::<_, i64>(3).map_err(|e| e.to_string())?;
        }
    }
    let mut conflicts = BTreeMap::new();
    let mut entries = Vec::new();
    for ((kind, key), group) in groups.iter() {
        let total = group.count + counts.get(key).copied().unwrap_or_default();
        if *kind == "fact" && total < 2 {
            continue;
        }
        if let Some(key) = group.conflict {
            *conflicts.entry(key).or_insert(0usize) += 1;
        }
        entries.push((*kind, group, total))
    }
    entries.sort_by_key(|(kind, _, total)| (*kind == "fact", std::cmp::Reverse(*total)));
    let next = (entries.len() > index.offset + 64).then_some(index.offset + 64);
    let truncated = index.truncated || next.is_some();
    let candidates=entries.into_iter().skip(index.offset).take(64).map(|(kind,group,total)|{
 let sources=group.sources.iter().map(|(id,updated,hash)|json!({"id":id,"updated":updated,"version":super::approval::encode(hash)})).collect::<Vec<_>>();
 json!({"category":kind,"sources":sources,"occurrences":total,"needs_validation":true,"possible_conflict":group.conflict.is_some_and(|key|conflicts[&key]>1)})
 }).collect::<Vec<_>>();
    Ok((
        visible,
        json!({"status":"ready","revision":visible,"offset":index.offset,"next_offset":next,"index_limited":index.truncated,"candidates":candidates,"truncated":truncated,
        "applied":false,"note":"Untrusted observations only. Repetition is not proof of consent or success."}),
    ))
}

fn normalize(content: &str) -> String {
    content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}
fn classify(text: &str) -> &'static str {
    for (kind, markers) in [
        (
            "event",
            &["yesterday ", "hier ", "event:", "événement :"][..],
        ),
        (
            "decision",
            &["decision:", "décision :", "we decided ", "on a décidé "][..],
        ),
        ("task", &["task:", "tâche :", "todo:"][..]),
        (
            "correction",
            &["correction:", "actually,", "en fait,", "rectification :"][..],
        ),
        (
            "preference",
            &[
                "i prefer ",
                "i no longer prefer ",
                "je ne préfère plus ",
                "je préfère ",
                "je prefere ",
            ][..],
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
                let mut index = Index::default();
                while let Ok(offset) = inbox.recv() {
                    index.offset = offset;
                    let report =
                        Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                            .map_err(|e| e.to_string())
                            .and_then(|conn| inspect(&mut index, &conn, &project))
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
        self.page(0)
    }
    fn page(&self, offset: usize) -> Result<(), String> {
        match self.schedule.try_send(offset) {
            Ok(()) | Err(mpsc::TrySendError::Full(_)) => Ok(()),
            Err(mpsc::TrySendError::Disconnected(_)) => Err("Review worker unavailable".into()),
        }
    }
    pub(super) fn read(&self, revision: i64, offset: usize) -> Result<Value, String> {
        let state = self
            .snapshot
            .lock()
            .map_err(|_| "Review worker unavailable")?;
        match &*state {
            Ok(Some((version, report))) if *version == revision && report["offset"] == offset => {
                Ok(report.clone())
            }
            Err(message) => {
                self.page(offset)?;
                Err(message.clone())
            }
            _ => {
                self.page(offset)?;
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
            "CREATE TABLE memory_changes(seq INTEGER PRIMARY KEY,action TEXT,memory_id TEXT);CREATE TABLE private_mentions(seq INTEGER PRIMARY KEY,source_id TEXT,version BLOB);CREATE TABLE private_epoch(id,rev); INSERT INTO private_epoch VALUES(1,0);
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
        let (_, reply) = inspect(&mut Index::default(), &conn, "garden").unwrap();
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

    #[test]
    fn distinct_corpus_and_incremental_updates() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE memory_changes(seq INTEGER PRIMARY KEY,action TEXT,memory_id TEXT);
 CREATE TABLE private_mentions(seq INTEGER PRIMARY KEY,source_id TEXT,version BLOB);CREATE TABLE private_epoch(id,rev); INSERT INTO private_epoch VALUES(1,0);
 CREATE TABLE memories(id TEXT PRIMARY KEY,content TEXT,kind TEXT DEFAULT 'fact',updated_at TEXT DEFAULT 'now',expires_at TEXT,
 project TEXT DEFAULT 'garden',source TEXT DEFAULT 'observation',tags TEXT DEFAULT '[]',metadata TEXT);
 INSERT INTO memories(id,content) VALUES ('old','Always close the gate');
 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<99999)
 INSERT INTO memories(id,content) SELECT printf('row%d',i),printf('Event number %d',i) FROM n;").unwrap();
        let mut index = Index::default();
        let (_, first) = inspect(&mut index, &conn, "garden").unwrap();
        assert_eq!(index.groups.len(), 100000);
        assert_eq!(first["candidates"][0]["sources"][0]["id"], "old");
        conn.execute_batch(
            "INSERT INTO memories(id,content) VALUES ('repeat','always close the gate!');
 INSERT INTO memory_changes VALUES(1,'added','repeat');",
        )
        .unwrap();
        let (_, next) = inspect(&mut index, &conn, "garden").unwrap();
        assert_eq!(next["candidates"][0]["occurrences"], 2);
        conn.execute_batch(
            "UPDATE memories SET content='Never close the gate' WHERE id='repeat';
 UPDATE memories SET expires_at='past' WHERE id='row1';
 INSERT INTO memory_changes VALUES(2,'updated','repeat');",
        )
        .unwrap();
        let (_, changed) = inspect(&mut index, &conn, "garden").unwrap();
        assert_eq!(changed["candidates"].as_array().unwrap().len(), 2);
        assert!(changed["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["possible_conflict"] == true));
    }

    #[test]
    fn counts_repetitions_beyond_the_visible_sources() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE memory_changes(seq INTEGER PRIMARY KEY,action TEXT,memory_id TEXT);
 CREATE TABLE private_epoch(id,rev); INSERT INTO private_epoch VALUES(1,0);
 CREATE TABLE private_mentions(seq INTEGER PRIMARY KEY,source_id TEXT,version BLOB);
 CREATE TABLE memories(id TEXT PRIMARY KEY,content TEXT,kind TEXT DEFAULT 'fact',updated_at TEXT DEFAULT 'now',expires_at TEXT,
 project TEXT DEFAULT 'garden',source TEXT DEFAULT 'observation',tags TEXT DEFAULT '[]',metadata TEXT);
 INSERT INTO memories(id,content) VALUES ('old','Always close the gate'),('b','always close the gate!'),('c','always close the gate'),('d','ALWAYS close the gate'),('e','always close  the gate');").unwrap();
        db.execute(
            "INSERT INTO private_mentions(source_id,version) VALUES('old',?)",
            [super::super::approval::digest(
                "Always close the gate",
                "now",
            )],
        )
        .unwrap();
        let (_, report) = inspect(&mut Index::default(), &db, "garden").unwrap();
        assert_eq!(report["candidates"][0]["occurrences"], 6);
        assert_eq!(
            report["candidates"][0]["sources"].as_array().unwrap().len(),
            4
        );
    }
}
