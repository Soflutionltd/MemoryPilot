//! One explicit snapshot per (project, task), never a memory, episode or prompt.
//! The private config namespace belongs to the local SQLite file, not a client.

use super::{vault, Database};
use crate::secrets;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior};
use serde::Deserialize;
use serde_json::{json, Value};
use std::num::NonZeroU64;
use std::path::Path;

const NOTE_BYTES: usize = 4096;
const INVALID_RECORD: &str = "Invalid stored task handoff; refusing to read or overwrite it";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    revision: NonZeroU64,
    updated_at: DateTime<Utc>,
    note: Value,
}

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
        let fields = args.as_object().ok_or("Expected a task handoff object")?;
        if fields.keys().any(|key| {
            !matches!(
                key.as_str(),
                "project" | "task" | "expected_revision" | "note"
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

        let filter = SecretFilter::for_db(self)?;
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
        let response = if let Some((expected, note)) = publication {
            if expected != revision {
                return Err(format!("Task handoff conflict: expected revision {expected}, current revision {revision}; read again before publishing"));
            }
            let revision = revision
                .checked_add(1)
                .ok_or("Task handoff revision exhausted")?;
            let updated_at = Utc::now();
            let snapshot = json!({"revision": revision, "updated_at": updated_at, "note": note});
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
