//! Only the trusted launcher may append a decision. No MCP method calls this path.
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

pub(super) fn open(path: &Path) -> Result<Connection, String> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| e.to_string())?;
    initialize(&db)?;
    Ok(db)
}
fn initialize(db: &Connection) -> Result<(), String> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS private_mentions(seq INTEGER PRIMARY KEY AUTOINCREMENT,source_id TEXT NOT NULL,version BLOB NOT NULL,created TEXT DEFAULT CURRENT_TIMESTAMP);
 CREATE INDEX IF NOT EXISTS private_mentions_source ON private_mentions(source_id,version);
 CREATE TABLE IF NOT EXISTS private_decisions(
 seq INTEGER PRIMARY KEY AUTOINCREMENT,slot TEXT NOT NULL,action TEXT NOT NULL,
 category TEXT NOT NULL,source_id TEXT NOT NULL,version TEXT NOT NULL,run TEXT NOT NULL,
 created TEXT DEFAULT CURRENT_TIMESTAMP);
 CREATE INDEX IF NOT EXISTS private_slots ON private_decisions(slot,seq);
 CREATE UNIQUE INDEX IF NOT EXISTS private_runs ON private_decisions(run) WHERE action='success';
 CREATE TABLE IF NOT EXISTS private_epoch(id INTEGER PRIMARY KEY CHECK(id=1),rev INTEGER NOT NULL);
 INSERT OR IGNORE INTO private_epoch VALUES(1,0);
 CREATE TRIGGER IF NOT EXISTS private_changed AFTER UPDATE OF expires_at,source,updated_at ON memories
 WHEN OLD.expires_at IS NOT NEW.expires_at OR OLD.source IS NOT NEW.source OR OLD.updated_at IS NOT NEW.updated_at
 BEGIN UPDATE private_epoch SET rev=rev+1; END;
 CREATE TRIGGER IF NOT EXISTS private_decided AFTER INSERT ON private_decisions
 BEGIN UPDATE private_epoch SET rev=rev+1; END;").map_err(|e|e.to_string())?;
    Ok(())
}

pub(super) fn generation(db: &Connection) -> Result<i64, String> {
    db.query_row("SELECT rev+(SELECT COALESCE(MAX(seq),0) FROM memory_changes) FROM private_epoch WHERE id=1",[],|r|r.get(0)).map_err(|e|e.to_string())
}

pub(super) fn digest(content: &str, updated: &str) -> [u8; 32] {
    Sha256::digest(format!("{updated}\0{content}")).into()
}
pub(super) fn encode(hash: &[u8; 32]) -> String {
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}
fn fingerprint(content: &str, updated: &str) -> String {
    encode(&digest(content, updated))
}
const LIVE: &str = "m.kind='fact' AND m.source='observation' AND m.expires_at IS NULL
 AND NOT EXISTS(SELECT 1 FROM json_each(m.tags) WHERE value='superseded')
 AND json_extract(m.metadata,'$.superseded_by') IS NULL";

fn key<'a>(input: &'a Value, name: &str) -> Result<&'a str, String> {
    input[name]
        .as_str()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
        })
        .ok_or_else(|| format!("Invalid {name}"))
}

pub(super) fn decide(db: &mut Connection, project: &str, input: &Value) -> Result<Value, String> {
    let slot = key(input, "slot")?;
    if slot.bytes().any(|b| b.is_ascii_uppercase()) {
        return Err("Use a lowercase slot".into());
    }
    let action = key(input, "action")?;
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    if action == "history" {
        let mut stmt=tx.prepare("SELECT seq,action,category,source_id,version,created FROM private_decisions WHERE slot=? ORDER BY seq DESC").map_err(|e|e.to_string())?;
        let rows=stmt.query_map([slot],|r|Ok(json!({"seq":r.get::<_,i64>(0)?,"action":r.get::<_,String>(1)?,"category":r.get::<_,String>(2)?,"id":r.get::<_,String>(3)?,"version":r.get::<_,String>(4)?,"at":r.get::<_,String>(5)?}))).map_err(|e|e.to_string())?.collect::<Result<Vec<_>,_>>().map_err(|e|e.to_string())?;
        return Ok(json!(rows));
    }
    if input["user_confirmed"] != true || input["origin"] != "user" {
        return Err("Explicit user review required".into());
    }
    if action == "revoke" {
        tx.execute("INSERT INTO private_decisions(slot,action,category,source_id,version,run) VALUES(?,'revoke','','','','')",[slot]).map_err(|e|e.to_string())?;
    } else {
        let category = key(input, "category")?;
        let id = key(input, "id")?;
        if !matches!(
            category,
            "identity"
                | "preference"
                | "rule"
                | "decision"
                | "event"
                | "task"
                | "fact"
                | "procedure"
                | "correction"
        ) || !matches!(action, "success" | "confirm")
            || input["sensitivity_reviewed"] != true
        {
            return Err("Invalid or unreviewed decision".into());
        }
        let (content, updated): (String, String) = tx
            .query_row(
                &format!(
                    "SELECT content,updated_at FROM memories m WHERE id=? AND project=? AND {LIVE}"
                ),
                [id, project],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|_| "No active observation")?;
        let version = fingerprint(&content, &updated);
        if input["version"] != version {
            return Err("Source changed, review again".into());
        }
        let run = if action == "success" {
            if category != "procedure" {
                return Err("Only procedures have runs".into());
            }
            key(input, "run")?
        } else {
            ""
        };
        if category == "procedure" && action == "confirm" {
            let count:i64=tx.query_row("SELECT count(*) FROM private_decisions WHERE slot=?1 AND source_id=?2 AND version=?3 AND action='success' AND seq>coalesce((SELECT max(seq) FROM private_decisions WHERE slot=?1 AND action='revoke'),0)",params![slot,id,version],|r|r.get(0)).map_err(|e|e.to_string())?;
            if count < 2 {
                return Err("Two validated executions required".into());
            }
        }
        tx.execute("INSERT INTO private_decisions(slot,action,category,source_id,version,run) VALUES(?,?,?,?,?,?)",params![slot,action,category,id,version,run]).map_err(|e|e.to_string())?;
    }
    let seq = tx.last_insert_rowid();
    tx.commit().map_err(|e| e.to_string())?;
    Ok(json!({"seq":seq,"action":action}))
}

pub(super) fn active(db: &Connection, project: &str, query: &str) -> Result<Vec<Value>, String> {
    let filter = if query.is_empty() {
        "d.category IN ('identity','preference','rule','correction')"
    } else if query == ":tasks" {
        "d.category='task'"
    } else if query == ":decisions" {
        "d.category='decision'"
    } else {
        "d.slot=?2"
    };
    let sql=format!("SELECT d.slot,d.category,d.source_id,d.version,m.content,m.updated_at FROM private_decisions d
 JOIN memories m ON m.id=d.source_id WHERE m.project=?1 AND {filter} AND d.action='confirm' AND {LIVE}
 AND NOT EXISTS(SELECT 1 FROM private_decisions n WHERE n.slot=d.slot AND n.seq>d.seq AND n.action!='success')
 ORDER BY d.seq DESC LIMIT 8");
    let mut stmt = db.prepare(&sql).map_err(|e| e.to_string())?;
    let mut rows = stmt
        .query(rusqlite::params_from_iter(
            [project, query].into_iter().take(
                if query.is_empty() || matches!(query, ":tasks" | ":decisions") {
                    1
                } else {
                    2
                },
            ),
        ))
        .map_err(|e| e.to_string())?;
    let mut items = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let field = |i| row.get::<_, String>(i).map_err(|e| e.to_string());
        let content = field(4)?;
        let updated = field(5)?;
        if fingerprint(&content, &updated) != field(3)? {
            continue;
        }
        let limit = if query.is_empty() { 96 } else { 240 };
        items.push(json!({"slot":field(0)?,"category":field(1)?,"id":field(2)?,"source":"observation","updated":updated,"project":project,"excerpt":content.chars().take(limit).collect::<String>(),"truncated":content.chars().count()>limit}));
    }
    Ok(items)
}
pub(super) fn record_repeat(path: &Path, record: &Value) -> Result<(), String> {
    if record["_merged"] != true || record["kind"] != "fact" || record["source"] != "observation" {
        return Ok(());
    }
    let field = |name: &str| record[name].as_str().ok_or("Missing source field");
    let hash = digest(field("content")?, field("updated_at")?);
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| e.to_string())?;
    db.execute(
        "INSERT INTO private_mentions(source_id,version) VALUES(?,?)",
        params![field("id")?, hash.as_slice()],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}
pub(super) fn review_revision(db: &Connection) -> Result<i64, String> {
    db.query_row("SELECT rev+(SELECT COALESCE(MAX(seq),0) FROM memory_changes)+(SELECT COALESCE(MAX(seq),0) FROM private_mentions) FROM private_epoch WHERE id=1",[],|row|row.get(0)).map_err(|e|e.to_string())
}
#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY,content TEXT,updated_at TEXT DEFAULT 'now',source TEXT DEFAULT 'observation',kind TEXT DEFAULT 'fact',project TEXT DEFAULT 'garden',expires_at TEXT,tags TEXT DEFAULT '[]',metadata TEXT);
 CREATE TABLE memory_changes(seq INTEGER PRIMARY KEY);
 INSERT INTO memories(id,content) VALUES ('a','Je préfère le thé'),('b','I prefer coffee'),('c','Step 1: collect leaves');").unwrap();
        initialize(&db).unwrap();
        db
    }
    fn input(id: &str, text: &str) -> Value {
        json!({"slot":"drink","action":"confirm","category":"preference","id":id,"version":fingerprint(text,"now"),"origin":"user","user_confirmed":true,"sensitivity_reviewed":true})
    }
    #[test]
    fn reviewed_replacements_revoke_without_rewriting_sources() {
        let mut db = fixture();
        let first = input("a", "Je préfère le thé");
        for (name, value) in [
            ("origin", json!("external")),
            ("user_confirmed", json!(false)),
            ("sensitivity_reviewed", json!(false)),
            ("version", json!("expired")),
        ] {
            let mut bad = first.clone();
            bad[name] = value;
            assert!(decide(&mut db, "garden", &bad).is_err());
        }
        assert!(decide(&mut db, "elsewhere", &first).is_err());
        decide(&mut db, "garden", &first).unwrap();
        assert_eq!(active(&db, "garden", "").unwrap()[0]["id"], "a");
        let rev = generation(&db).unwrap();
        decide(&mut db, "garden", &input("b", "I prefer coffee")).unwrap();
        assert!(generation(&db).unwrap() > rev);
        assert_eq!(active(&db, "garden", "drink").unwrap()[0]["id"], "b");
        let mut change = first.clone();
        change["action"] = json!("revoke");
        decide(&mut db, "garden", &change).unwrap();
        assert!(active(&db, "garden", "").unwrap().is_empty());
        change["action"] = json!("history");
        assert_eq!(
            decide(&mut db, "garden", &change)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            3
        );
        decide(&mut db, "garden", &first).unwrap();
        db.execute_batch("UPDATE memories SET content='other' WHERE id='a'")
            .unwrap();
        assert!(active(&db, "garden", "drink").unwrap().is_empty());
        assert!(decide(&mut db, "garden", &first).is_err());
    }
    #[test]
    fn repeated_observations_do_not_count_as_validated_runs() {
        let mut db = fixture();
        let mut confirm = input("c", "Step 1: collect leaves");
        confirm["category"] = json!("procedure");
        confirm["slot"] = json!("leaves");
        let mut run = confirm.clone();
        run["action"] = json!("success");
        run["run"] = json!("first");
        decide(&mut db, "garden", &run).unwrap();
        assert!(decide(&mut db, "garden", &run).is_err());
        assert!(decide(&mut db, "garden", &confirm).is_err());
        run["run"] = json!("second");
        decide(&mut db, "garden", &run).unwrap();
        assert!(active(&db, "garden", "leaves").unwrap().is_empty());
        decide(&mut db, "garden", &confirm).unwrap();
        assert_eq!(
            active(&db, "garden", "leaves").unwrap()[0]["category"],
            "procedure"
        );
        assert!(active(&db, "garden", "").unwrap().is_empty());
        confirm["action"] = json!("revoke");
        decide(&mut db, "garden", &confirm).unwrap();
        confirm["action"] = json!("confirm");
        assert!(decide(&mut db, "garden", &confirm).is_err());
    }
}
