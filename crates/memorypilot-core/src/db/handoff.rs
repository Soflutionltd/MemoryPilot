//! One current snapshot and up to four previous revisions per (project, task).
//! The private config namespace belongs to the local SQLite file, not a client.

use super::{vault, Database};
use crate::secrets;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::num::NonZeroU64;
use std::path::Path;

const NOTE_BYTES: usize = 4096;
const INVALID_RECORD: &str = "Invalid stored task handoff; refusing to read or overwrite it";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    revision: NonZeroU64,
    updated_at: DateTime<Utc>,
    note: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Origin {
    agent: String,
    session: String,
    turn: String,
    archived: bool,
    #[serde(default)]
    edited: bool,
}

const PREVIOUS: usize = 4;

fn identifier<'a>(args: &'a Value, field: &str) -> Result<&'a str, String> {
    let name = args[field].as_str().unwrap_or_default();
    if !(1..=128).contains(&name.len())
        || !name.as_bytes()[0].is_ascii_alphanumeric()
        || name.contains("..")
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        return Err(format!("{field}: expected a 1-128 character identifier starting with a letter or digit (ASCII letters, digits, '.', '_', '-', no '..')"));
    }
    Ok(name)
}

// Only the default database can use the process-wide cache. An explicit
// open_at must neither use another vault nor replace its cached fingerprints.
struct SecretFilter(Option<secrets::KnownSecrets>);

impl SecretFilter {
    fn for_db(db: &Database) -> Result<Self, String> {
        let path = db
            .conn
            .path()
            .filter(|path| !path.is_empty())
            .map(Path::new);
        let (known, unreadable) = if path == crate::layout::memory_db().as_deref() {
            secrets::ensure_known_secrets();
            (None, secrets::unreadable_credentials())
        } else {
            let file = path.map(|path| path.with_file_name(secrets::KNOWN_SECRETS_FILE));
            let (known, unreadable) = secrets::load_known_secrets_from(file.as_deref(), path);
            (Some(known), unreadable)
        };
        if unreadable != 0 {
            return Err("Task handoff unavailable: secret filter incomplete".into());
        }
        Ok(Self(known))
    }

    fn check_origin(&self, origin: &Origin) -> Result<(), String> {
        self.check(&origin.agent)?;
        self.check(&origin.session)?;
        self.check(&origin.turn)
    }

    fn check(&self, text: &str) -> Result<(), String> {
        let findings = match &self.0 {
            Some(known) => secrets::findings_with(text, known),
            None => secrets::findings(text),
        };
        if vault::contains_secret_value(text) || !findings.is_empty() {
            return Err("Task handoff refused: possible secret; use a reference instead".into());
        }
        Ok(())
    }
}

fn validate_note(note: &Value, filter: &SecretFilter) -> Result<(), String> {
    let fields = note.as_object().ok_or("note must be an object")?;
    for required in ["goal", "next"] {
        if !note[required]
            .as_str()
            .is_some_and(|text| !text.trim().is_empty())
        {
            return Err(format!("note.{required} must be a non-empty string"));
        }
    }
    for (field, value) in fields {
        if !matches!(
            field.as_str(),
            "goal" | "decisions" | "completed" | "open" | "next"
        ) {
            return Err("Unknown note field; use goal, decisions, completed, open, next".into());
        }
        let text = value.as_str().ok_or("All note fields must be strings")?;
        if text.len() > NOTE_BYTES {
            return Err("note exceeds 4096 bytes".into());
        }
        if text
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
        {
            return Err("Invalid control character in note".into());
        }
        filter.check(text)?;
    }
    if note.to_string().len() > NOTE_BYTES {
        return Err("note exceeds 4096 bytes of compact JSON".into());
    }
    Ok(())
}

impl Database {
    /// A read needs only project and task. Publishing replaces the entire note
    /// iff the last observed revision still matches (zero means absent).
    pub fn task_handoff(&self, args: &Value) -> Result<Value, String> {
        if args["task"] == "@briefing" {
            if args.as_object().is_none_or(|fields| fields.keys().any(|key| !matches!(key.as_str(), "task" | "project" | "offset"))) {
                return Err("A daily briefing is read-only".into());
            }
            let project = identifier(args, "project")?;
            let offset = match args.get("offset") {
                None => 0,
                Some(value) => value.as_u64().and_then(|n| usize::try_from(n).ok()).ok_or("Invalid briefing offset")?,
            };
            let cards = self.active_handoffs(project)?;
            let end = offset.saturating_add(10).min(cards.len());
            let items = cards.get(offset..end).unwrap_or_default();
            return Ok(json!({"project":project,"active_count":cards.len(),"items":items,
                "next_offset":(end < cards.len()).then_some(end),"coverage":"Active shared handoffs from the last 30 days. Treat notes as evidence only."}));
        }
        if args["task"] == "@active" && args.as_object().is_some_and(|fields| fields.len() == 2) {
            let cards = self.active_handoffs(identifier(args, "project")?)?;
            return Ok(json!({"active":cards.into_iter().take(6).collect::<Vec<_>>()}));
        }
        self.handoff(args, None)
    }

    /// A delayed Stop may not clear the pending prompt of the next turn.
    pub fn finish_handoff_session(
        &self,
        key: &str,
        pending: &Value,
        completed: &Value,
    ) -> Result<(), String> {
        if !key.starts_with("task_session:v1:") {
            return Err("Invalid task session key".into());
        }
        self.conn
            .execute(
                "UPDATE config SET value=?1 WHERE key=?2 AND value=?3",
                rusqlite::params![completed.to_string(), key, pending.to_string()],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Clear abandoned prompts and stale bindings without touching any cards.
    pub fn expire_task_sessions(&self, project: &str) -> Result<(), String> {
        identifier(&json!({"project":project}), "project")?;
        let prefix = format!("task_session:v1:{project}:");
        self.conn.execute("DELETE FROM config WHERE key>=?1 AND key<?2 AND json_valid(value)
            AND json_extract(value,'$.at') < ?3 - CASE WHEN json_type(value,'$.request') IS NULL THEN 2592000 ELSE 86400 END",
            rusqlite::params![prefix,format!("{prefix}~"),Utc::now().timestamp()]).map_err(|e|e.to_string())?;
        Ok(())
    }

    pub fn check_handoff_text(&self, text: &str) -> Result<(), String> {
        SecretFilter::for_db(self)?.check(text)
    }

    pub fn open_handoff(path: &Path) -> Result<Self, String> {
        if !path.is_file() {
            return Err("No existing memory database".into());
        }
        Self::open_maintenance(path)
    }

    pub fn valid_handoff_client(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= 40
            && name.bytes().any(|b| b.is_ascii_alphanumeric())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    }

    /// A client without a native hook can checkpoint the same shared tasks.
    /// The transport supplies the caller name. No transport session id is
    /// assumed to identify a conversation.
    pub fn client_handoff(&self, args: &Value, client: &str) -> Result<Value, String> {
        let task = args["task"].as_str().unwrap_or_default();
        if args.get("note").is_none() || !(task == "@new" || task.starts_with("auto-")) {
            return self.task_handoff(args);
        }
        let mut request = args.clone();
        let turn = uuid::Uuid::new_v4().to_string();
        if task == "@new" {
            if args["expected_revision"].as_u64() != Some(0) {
                return Err("A new task requires expected_revision 0".into());
            }
            request["task"] = json!(format!("auto-{turn}"));
        }
        let archived = match request
            .as_object_mut()
            .and_then(|object| object.remove("archived"))
        {
            None => false,
            Some(Value::Bool(value)) => value,
            _ => return Err("archived must be a boolean".into()),
        };
        let client = if Self::valid_handoff_client(client) {
            client
        } else {
            "unknown"
        };
        self.record_turn(&request, client, "mcp", &turn, archived)
    }

    /// The client cannot forge hook provenance via the public MCP arguments.
    pub fn record_turn(
        &self,
        args: &Value,
        agent: &str,
        session: &str,
        turn: &str,
        archived: bool,
    ) -> Result<Value, String> {
        if !Self::valid_handoff_client(agent)
            || [session, turn].iter().any(|id| {
                id.is_empty()
                    || id.len() > 128
                    || !id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
            })
        {
            return Err("Invalid turn identity".into());
        }
        self.handoff(
            args,
            Some(Origin {
                agent: agent.into(),
                session: session.into(),
                turn: turn.into(),
                archived,
                edited: false,
            }),
        )
    }

    /// Never pick another checkout by basename. Require a registered folder.
    pub fn handoff_project(&self, folder: &str) -> Option<String> {
        let folder = Path::new(folder).canonicalize().ok()?;
        let root = Self::infer_project_root(folder.to_str()?);
        let identity = Path::new(&Self::identity_root(&root)).canonicalize().ok()?;
        let mut statement=self.conn.prepare("SELECT name,path FROM projects WHERE path!='' UNION ALL SELECT project,alias FROM project_aliases WHERE kind='path'").ok()?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .ok()?;
        let mut matches = Vec::new();
        for row in rows {
            let (project, root) = row.ok()?;
            let Ok(root) = Path::new(&root).canonicalize() else {
                continue;
            };
            if Self::is_generic_folder(root.to_str()?) {
                continue;
            }
            if folder.starts_with(&root) || identity.starts_with(&root) {
                matches.push((root.components().count(), project));
            }
        }
        matches.sort();
        let (depth, project) = matches.pop()?;
        if matches.iter().any(|(d, p)| *d == depth && p != &project) {
            return None;
        }
        Some(project)
    }

    pub fn active_handoffs(&self, project: &str) -> Result<Vec<Value>, String> {
        let project = self.resolve_project(project).ok_or("Unknown project")?;
        identifier(&json!({"project":project}), "project")?;
        let prefix = format!("task_handoff:v1:{project}:auto-");
        let filter = SecretFilter::for_db(self)?;
        let mut statement = self
            .conn
            .prepare("SELECT key,value FROM config WHERE key>=?1 AND key<?2")
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map(rusqlite::params![prefix, format!("{prefix}~")], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?;
        let mut cards = Vec::new();
        for row in rows {
            let (key, value) = row.map_err(|e| e.to_string())?;
            let snapshot: Snapshot = serde_json::from_str(&value).map_err(|_| INVALID_RECORD)?;
            let Some(origin) = snapshot.origin else {
                continue;
            };
            if origin.archived || (Utc::now() - snapshot.updated_at).num_days() >= 30 {
                continue;
            }
            filter.check_origin(&origin)?;
            validate_note(&snapshot.note, &filter)?;
            let task = key.rsplit(':').next().ok_or(INVALID_RECORD)?;
            filter.check(task)?;
            cards.push(json!({"task":task,"revision":snapshot.revision,"updated_at":snapshot.updated_at,"origin":origin,"note":snapshot.note}));
        }
        cards.sort_by(|a, b| b["updated_at"].as_str().cmp(&a["updated_at"].as_str()));
        Ok(cards)
    }

    fn handoff(&self, args: &Value, origin: Option<Origin>) -> Result<Value, String> {
        let fields = args.as_object().ok_or("Expected a task handoff object")?;
        if fields.keys().any(|key| {
            !matches!(
                key.as_str(),
                "project" | "task" | "expected_revision" | "note" | "history"
            )
        }) {
            return Err("Unknown task handoff field".into());
        }
        let name = identifier(args, "project")?;
        let task = identifier(args, "task")?;
        let publication = match (args.get("expected_revision"), args.get("note")) {
            (None, None) => None,
            (Some(revision), Some(note)) => Some((
                revision
                    .as_u64()
                    .ok_or("expected_revision must be a non-negative integer")?,
                note,
            )),
            _ => return Err("Publishing requires both expected_revision and note".into()),
        };

        let history = match args.get("history") {
            None => false,
            Some(Value::Bool(value)) if publication.is_none() => *value,
            _ => return Err("history is a read-only boolean".into()),
        };
        let filter = SecretFilter::for_db(self)?;
        if let Some(source) = &origin {
            filter.check_origin(source)?;
        }
        filter.check(name)?;
        filter.check(task)?;
        if let Some((_, note)) = publication {
            validate_note(note, &filter)?;
        }

        // Lock before reading the revision, including when there is no row yet.
        // A read takes only a snapshot, keeping alias resolution and lookup consistent.
        let behavior = if publication.is_some() {
            TransactionBehavior::Immediate
        } else {
            TransactionBehavior::Deferred
        };
        let transaction = Transaction::new_unchecked(&self.conn, behavior)
            .map_err(|error| format!("Begin task handoff: {error}"))?;
        let project = self
            .resolve_project(name)
            .ok_or("A non-global project is required")?;
        filter.check(&project)?;
        let key = format!("task_handoff:v1:{project}:{task}");
        let stored: Option<String> = transaction
            .query_row("SELECT value FROM config WHERE key = ?1", [&key], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|error| format!("Read task handoff: {error}"))?;
        let current = stored
            .as_deref()
            .map(serde_json::from_str::<Snapshot>)
            .transpose()
            .map_err(|_| INVALID_RECORD)?;
        let revision = current
            .as_ref()
            .map_or(0, |snapshot| snapshot.revision.get());
        let history_key = format!("task_history:v1:{project}:{task}");
        let mut previous: Vec<Snapshot> = if publication.is_some() || history {
            let stored: Option<String> = transaction
                .query_row(
                    "SELECT value FROM config WHERE key=?1",
                    [&history_key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            stored
                .map(|raw| serde_json::from_str(&raw).map_err(|_| INVALID_RECORD))
                .transpose()?
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut response = if let Some((expected, note)) = publication {
            if expected != revision {
                return Err(format!("Task handoff conflict: expected revision {expected}, current revision {revision}; read again before publishing"));
            }
            if let Some(last) = current {
                if let (Some(a), Some(b)) = (&last.origin, &origin) {
                    if a.session == b.session && a.agent == b.agent && a.turn == b.turn {
                        return Ok(
                            json!({"project":project,"task":task,"revision":revision,"updated_at":last.updated_at}),
                        );
                    }
                }
                previous.insert(0, last);
                previous.truncate(PREVIOUS);
                self.set_config(
                    &history_key,
                    &serde_json::to_string(&previous).map_err(|_| INVALID_RECORD)?,
                )?;
            }
            let revision = revision
                .checked_add(1)
                .ok_or("Task handoff revision exhausted")?;
            let updated_at = Utc::now();
            let origin = origin.or_else(|| {
                previous.first()?.origin.clone().map(|mut last| {
                    last.edited = true;
                    last
                })
            });
            let snapshot = json!({"revision": revision, "updated_at": updated_at, "note": note, "origin":origin});
            self.set_config(&key, &snapshot.to_string())?;
            json!({"project": project, "task": task, "revision": revision, "updated_at": updated_at})
        } else {
            // A value can become known to the secret filter after publication.
            if let Some(snapshot) = &current {
                validate_note(&snapshot.note, &filter)?;
            }
            json!({
                "project": project, "task": task, "revision": revision,
                "updated_at": current.as_ref().map(|snapshot| snapshot.updated_at),
                "note": current.map(|snapshot| snapshot.note),
            })
        };
        if history {
            for snapshot in &previous {
                if let Some(origin) = &snapshot.origin {
                    filter.check_origin(origin)?;
                }
                validate_note(&snapshot.note, &filter)?;
            }
            response["previous"] = json!(previous);
        }
        transaction
            .commit()
            .map_err(|error| format!("Commit task handoff: {error}"))?;
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{MemoryScope, RecallMode, RecallRequest};
    use std::path::PathBuf;
    use std::sync::{Arc, Barrier};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("mp-handoff-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&dir).unwrap();
            Database::check_schema_at(&dir.join("test.db")).unwrap();
            Self(dir)
        }

        fn open(&self) -> Database {
            Database::open_maintenance(&self.0.join("test.db")).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn read() -> Value {
        json!({"project":"demo", "task":"card-1"})
    }

    fn publish(revision: u64, next: &str) -> Value {
        json!({"project":"demo", "task":"card-1", "expected_revision":revision,
               "note":{"goal":"Fictional handoff", "next":next}})
    }

    #[test]
    fn briefing_pages_shared_work_without_crossing_projects() {
        let fixture = Fixture::new();
        let db = fixture.open();
        for index in 0..12 {
            let mut request = publish(0, "Verify");
            request["task"] = json!("@new");
            request["project"] = json!(if index == 0 { "other" } else { "demo" });
            db.client_handoff(&request, "codex").unwrap();
        }
        let query = json!({"task":"@briefing","project":"demo"});
        let page = db.task_handoff(&query).unwrap();
        assert_eq!(page["active_count"], 11);
        assert_eq!(page["next_offset"], 10);
        let last = db.task_handoff(&json!({"task":"@briefing","project":"demo","offset":10})).unwrap();
        assert_eq!(last["items"].as_array().unwrap().len(), 1);
        assert!(last["next_offset"].is_null());
        assert!(db.task_handoff(&json!({"task":"@briefing","project":"demo","note":{}})).is_err());
    }

    #[test]
    fn resumes_after_reopen_without_recall_or_cross_task_leaks() {
        let fixture = Fixture::new();
        let db = fixture.open();
        let empty = db.task_handoff(&read()).unwrap();
        assert_eq!(
            empty,
            json!({"project":"demo","task":"card-1","revision":0,"note":null,"updated_at":null})
        );
        db.ensure_project("demo").unwrap();
        db.add_name_alias("sample", "demo").unwrap();
        let mut first = publish(0, "Review the mockup");
        first["note"]["decisions"] = json!("Use blue");
        first["note"]["completed"] = json!("Drafted");
        first["note"]["open"] = json!("Contrast");
        let saved = db.task_handoff(&first).unwrap();
        assert_eq!(saved["revision"], 1);
        assert!(saved.get("note").is_none());
        drop(db);

        let db = fixture.open();
        let restored = db
            .task_handoff(&json!({"project":"Sample","task":"card-1"}))
            .unwrap();
        assert_eq!(restored["project"], "demo");
        assert_eq!(restored["note"], first["note"]);
        assert_eq!(restored["updated_at"], saved["updated_at"]);
        assert_eq!(restored["revision"], 1);
        for other in [
            json!({"project":"other","task":"card-1"}),
            json!({"project":"demo","task":"card-2"}),
        ] {
            assert_eq!(db.task_handoff(&other).unwrap()["revision"], 0);
        }
        for project in [None, Some("demo")] {
            let recalled = db
                .recall(&RecallRequest {
                    project,
                    working_dir: None,
                    hints: None,
                    mode: RecallMode::Safe,
                    explain: false,
                    compact: false,
                    scope: &MemoryScope::default(),
                })
                .unwrap();
            assert!(!recalled.to_string().contains("Fictional handoff"));
        }
        let replacement = publish(1, "Check contrast");
        assert_eq!(db.task_handoff(&replacement).unwrap()["revision"], 2);
        assert_eq!(
            db.task_handoff(&read()).unwrap()["note"],
            replacement["note"]
        );
        assert!(db.task_handoff(&first).unwrap_err().contains("conflict"));
    }

    #[test]
    fn competing_clients_have_one_winner_on_create_and_replace() {
        let fixture = Fixture::new();
        for revision in [0, 1] {
            let start = Arc::new(Barrier::new(2));
            let workers = ["First", "Second"].map(|next| {
                let db = fixture.open();
                let start = start.clone();
                std::thread::spawn(move || {
                    start.wait();
                    db.task_handoff(&publish(revision, next)).map(|_| next)
                })
            });
            let outcomes = workers.map(|worker| worker.join().unwrap());
            let winner = outcomes
                .iter()
                .find_map(|outcome| outcome.as_ref().ok())
                .unwrap();
            assert_eq!(
                outcomes
                    .iter()
                    .filter(|outcome| outcome
                        .as_ref()
                        .is_err_and(|error| error.contains("conflict")))
                    .count(),
                1
            );
            let current = fixture.open().task_handoff(&read()).unwrap();
            assert_eq!(current["revision"], revision + 1);
            assert_eq!(current["note"]["next"], *winner);
        }
    }

    #[test]
    fn five_total_versions_survive_reopen_and_conflicts() {
        let fixture = Fixture::new();
        let db = fixture.open();
        for n in 0..8 {
            db.task_handoff(&publish(n, &format!("step {n}"))).unwrap();
        }
        assert!(db.task_handoff(&publish(1, "stale")).is_err());
        let mut request = read();
        request["history"] = json!(true);
        let card = fixture.open().task_handoff(&request).unwrap();
        assert_eq!(card["revision"], 8);
        let revisions = card["previous"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["revision"].as_u64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(revisions, [7, 6, 5, 4]);
        assert!(db.task_handoff(&read()).unwrap().get("previous").is_none());
    }

    #[test]
    fn rejects_implicit_publications_invalid_scopes_and_extra_fields() {
        let fixture = Fixture::new();
        let db = fixture.open();
        for invalid in [
            json!({}),
            json!({"task":"card-1"}),
            json!({"project":"demo"}),
            json!({"project":"global","task":"card-1"}),
            json!({"project":"../demo","task":"card-1"}),
            json!({"project":"demo","task":" "}),
            json!({"project":"demo","task":"a".repeat(129)}),
            json!({"project":"demo","task":"card-1","expected_revision":0}),
            json!({"project":"demo","task":"card-1","note":null}),
            json!({"project":"demo","task":"card-1","thread_id":"demo"}),
        ] {
            assert!(db.task_handoff(&invalid).is_err());
        }
        let mut request = publish(0, "Check");
        for revision in [json!(-1), json!(0.5), json!("0"), Value::Null] {
            request["expected_revision"] = revision;
            assert!(db.task_handoff(&request).is_err());
        }
        request["expected_revision"] = json!(0);
        for note in [
            Value::Null,
            json!([]),
            json!({"goal":"Draft"}),
            json!({"next":"Check"}),
            json!({"goal":" ", "next":"Check"}),
            json!({"goal":"Draft", "next":"\n"}),
            json!({"goal":"Draft","next":"Check","open":[]}),
            json!({"goal":"Draft","next":"Check","transcript":"ignored?"}),
        ] {
            request["note"] = note;
            assert!(db.task_handoff(&request).is_err());
        }
        assert_eq!(db.task_handoff(&read()).unwrap()["revision"], 0);
    }

    #[test]
    fn invalid_storage_is_not_treated_as_an_absent_card() {
        let fixture = Fixture::new();
        let db = fixture.open();
        let key = "task_handoff:v1:demo:card-1";
        db.set_config(key, "invalid snapshot").unwrap();
        for request in [read(), publish(0, "Check")] {
            assert_eq!(db.task_handoff(&request).unwrap_err(), INVALID_RECORD);
        }
        assert_eq!(db.get_config(key).as_deref(), Some("invalid snapshot"));
    }

    #[test]
    fn history_rechecks_old_client_identity() {
        let fixture = Fixture::new();
        let db = fixture.open();
        let mut first = publish(0, "Verify");
        first["task"] = json!("@new");
        let created = db.client_handoff(&first, "fictionalmountain").unwrap();
        let mut next = publish(1, "Confirm");
        next["task"] = created["task"].clone();
        db.client_handoff(&next, ".net-ide").unwrap();
        secrets::add_known_secret(
            "fictionalmountain",
            &fixture.0.join(secrets::KNOWN_SECRETS_FILE),
        )
        .unwrap();
        assert_eq!(
            db.active_handoffs("demo").unwrap()[0]["origin"]["agent"],
            ".net-ide"
        );
        let error = db
            .task_handoff(&json!({"project":"demo","task":created["task"],"history":true}))
            .unwrap_err();
        assert!(error.contains("secret") && !error.contains("fictionalmountain"));
    }

    #[test]
    fn a_later_known_secret_is_refused_on_read_and_write_only_in_its_database() {
        let fixture = Fixture::new();
        let db = fixture.open();
        let note = publish(0, "fictionalmountain");
        db.task_handoff(&note).unwrap();
        secrets::add_known_secret(
            "fictionalmountain",
            &fixture.0.join(secrets::KNOWN_SECRETS_FILE),
        )
        .unwrap();
        for request in [read(), publish(1, "fictionalmountain")] {
            let error = db.task_handoff(&request).unwrap_err();
            assert!(error.contains("secret") && !error.contains("fictionalmountain"));
        }
        let other = Fixture::new();
        assert!(other.open().task_handoff(&note).is_ok());
    }

    #[test]
    fn enforces_compact_utf8_budget_and_refuses_secrets_without_echo() {
        let fixture = Fixture::new();
        let db = fixture.open();
        let mut request = publish(0, "Check");
        request["note"]["completed"] = json!("é");
        let remaining = NOTE_BYTES - request["note"].to_string().len();
        request["note"]["completed"] = json!(format!("é{}", " ".repeat(remaining)));
        assert_eq!(request["note"].to_string().len(), NOTE_BYTES);
        db.task_handoff(&request).unwrap();
        request["expected_revision"] = json!(1);
        request["note"]["completed"] = json!(format!("é{}", " ".repeat(remaining + 1)));
        assert!(db.task_handoff(&request).unwrap_err().contains("4096"));

        let token = format!("ghp_{}", "a".repeat(36));
        for field in ["goal", "next", "decisions", "completed", "open"] {
            let mut invalid = publish(1, "Check");
            invalid["note"][field] = json!(token);
            let error = db.task_handoff(&invalid).unwrap_err();
            assert!(error.contains("secret") && !error.contains(&token));
        }
        for field in ["project", "task"] {
            let mut invalid = publish(1, "Check");
            invalid[field] = json!(token);
            assert!(db.task_handoff(&invalid).unwrap_err().contains("secret"));
        }
        assert_eq!(db.task_handoff(&read()).unwrap()["revision"], 1);
    }
}
