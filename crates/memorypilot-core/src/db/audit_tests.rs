//! Regression tests for the defects found in the October and November 2026 audits.
//! Each test drives the public path the MCP tools use.

use super::{Database, MemoryScope};
use std::path::PathBuf;
use uuid::Uuid;

/// A database in a folder of its own: the store writes files next to it
/// (ANN index, query cache, reveal log) that were left in the temp folder.
fn temp_db_path(test_name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("memory-pilot-audit-{test_name}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("test folder");
    dir.join(format!("memory-pilot-audit-{test_name}.db"))
}

/// Removes the test's folder, every file the store wrote included.
fn cleanup(path: &std::path::Path) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn add(db: &Database, content: &str, kind: &str, project: &str) -> (super::Memory, bool) {
    db.add_memory(&crate::db::NewMemory { content, kind, project: Some(project), tags: &[], source: "test", importance: 3, expires_at: None, metadata: None, scope: &MemoryScope::default() })
        .expect("add memory")
}

/// A limit above the internal pool caps used to panic in `clamp` (min > max),
/// which aborts the whole process in release builds.
#[test]
fn search_accepts_large_limits_without_panicking() {
    let path = temp_db_path("large-limit");
    {
        let db = Database::open_at(&path).expect("db");
        for i in 0..5 {
            add(&db, &format!("Deployment note {i} about the ingestion worker"), "note", "proj");
        }
        for limit in [1usize, 24, 25, 31, 50, 100, 10_000] {
            db.search("deployment ingestion worker", limit, Some("proj"), None, None, None)
                .expect("plain search");
            db.search("when did we deploy last week", limit, Some("proj"), None, None, None)
                .expect("temporal search");
        }
        assert!(db.search("deployment", 0, None, None, None, None).expect("zero").is_empty());
    }
    cleanup(&path);
}

const URI: &str = "postgres://alice:synthetic_password@db.example.com/app";

fn file_bytes_contain(path: &std::path::Path, needle: &str) -> bool {
    let mut hit = false;
    for file in [path.display().to_string(), format!("{}-wal", path.display())] {
        if let Ok(bytes) = std::fs::read(&file) {
            hit |= bytes.windows(needle.len()).any(|w| w == needle.as_bytes());
        }
    }
    hit
}

/// A connection URI with a password: masked label, no clear text in the
/// table, FTS, entities, project brain or database files.
#[test]
fn credential_uri_never_stored_or_returned_in_clear() {
    let path = temp_db_path("cred-uri");
    {
        let db = Database::open_at(&path).expect("db");
        let (stored, _) = add(&db, &format!("Prod database: {URI}"), "credential", "proj");
        assert!(!stored.content.contains("synthetic_password"), "label: {}", stored.content);
        assert!(stored.content.contains("postgres://alice:••••@db.example.com/app"), "label: {}", stored.content);

        // The same URI in a note: the note stays a note, its password is
        // masked and kept nowhere (the checks below cover both memories).
        let (note, _) = add(&db, &format!("Staging uses DATABASE_URL={URI} for now"), "note", "proj");
        assert_eq!(note.kind, "note");
        assert!(!note.content.contains("synthetic_password"));
        assert!(note.content.contains("[secret masked: ") && note.content.starts_with("Staging uses") && note.content.ends_with("for now"), "{}", note.content);
        assert!(note.metadata.as_ref().is_none_or(|m| m.get("enc").is_none()), "no ciphertext for a note");

        let raw: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM memories WHERE content LIKE '%synthetic_password%'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(raw, 0);
        let fts: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH 'synthetic_password'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts, 0);
        let entities: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM memory_entities WHERE entity_value LIKE '%synthetic_password%'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(entities, 0);
        let brain = db.get_project_brain("proj", Some(1500), false).expect("brain");
        assert!(!brain.to_string().contains("synthetic_password"), "brain leaked: {brain}");
        let got = db.get_memory(&stored.id).unwrap().unwrap();
        assert!(!got.content.contains("synthetic_password"));
        // Still recoverable from the vault.
        assert_eq!(db.credential_clear_text(&stored.id).unwrap().as_deref(), Some(format!("Prod database: {URI}").as_str()));
    }
    assert!(!file_bytes_contain(&path, "synthetic_password"), "secret found in the database files");
    cleanup(&path);
}

/// Databases written by older versions: the startup migration re-masks
/// leaked labels, reclassifies notes holding a URI password and rebuilds
/// entities from the masked text.
#[test]
fn startup_migration_cleans_credentials_left_by_older_versions() {
    let path = temp_db_path("cred-migration");
    {
        let db = Database::open_at(&path).expect("db");
        let now = chrono::Utc::now().to_rfc3339();
        for (id, kind, content) in [
            ("legacy-cred", "credential", format!("🔒 Prod database: {URI}")),
            ("legacy-note", "note", format!("Staging DATABASE_URL={URI}")),
        ] {
            db.conn
                .execute(
                    "INSERT INTO memories (id,content,kind,project,tags,source,importance,expires_at,metadata,embedding,content_hash,created_at,updated_at,access_count)
                     VALUES (?1,?2,?3,'proj','[]','test',3,NULL,NULL,NULL,'h',?4,?4,0)",
                    rusqlite::params![id, content, kind, now],
                )
                .unwrap();
            let rowid = db.conn.last_insert_rowid();
            db.conn
                .execute(
                    "INSERT INTO memories_fts (rowid,content,tags,kind,project) VALUES (?1,?2,'[]',?3,'proj')",
                    rusqlite::params![rowid, content, kind],
                )
                .unwrap();
            db.conn
                .execute(
                    "INSERT INTO memory_entities (memory_id, entity_kind, entity_value) VALUES (?1,'file',?2)",
                    rusqlite::params![id, URI],
                )
                .unwrap();
        }
        db.conn.execute("DELETE FROM config WHERE key='credential_mask_version'", []).unwrap();
    }
    {
        let db = Database::open_at(&path).expect("reopen");
        for sql in [
            "SELECT COUNT(*) FROM memories WHERE content LIKE '%synthetic_password%'",
            "SELECT COUNT(*) FROM memory_entities WHERE entity_value LIKE '%synthetic_password%'",
            "SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH 'synthetic_password'",
        ] {
            let n: i64 = db.conn.query_row(sql, [], |r| r.get(0)).unwrap();
            assert_eq!(n, 0, "{sql}");
        }
        let kind: String = db.conn.query_row("SELECT kind FROM memories WHERE id='legacy-note'", [], |r| r.get(0)).unwrap();
        assert_eq!(kind, "credential");
    }
    cleanup(&path);
}

/// A same-length correction of a near-duplicate used to be dropped, the old
/// figure kept and its date refreshed.
#[test]
fn dedup_keeps_the_correction_and_the_previous_version() {
    let path = temp_db_path("dedup-correction");
    {
        let db = Database::open_at(&path).expect("db");
        let old = "Le délai de règlement contractuel applicable à tous les clients de notre entreprise est fixé à 30 jours.";
        let new = "Le délai de règlement contractuel applicable à tous les clients de notre entreprise est fixé à 60 jours.";
        let (first, _) = add(&db, old, "fact", "proj");
        let (second, merged) = add(&db, new, "fact", "proj");
        assert!(merged, "still one memory");
        assert_eq!(second.id, first.id);
        let stored = db.get_memory(&first.id).unwrap().unwrap();
        assert!(stored.content.contains("60 jours"), "{}", stored.content);
        let versions = stored.metadata.as_ref().and_then(|m| m.get("previous_versions")).and_then(|v| v.as_array()).cloned().unwrap_or_default();
        assert_eq!(versions.len(), 1);
        assert!(versions[0]["content"].as_str().unwrap().contains("30 jours"));

        // A repeat that adds nothing keeps the stored text.
        let (_, merged) = add(&db, "Le délai de règlement contractuel applicable à tous les clients de notre entreprise est fixé à 60 jours", "fact", "proj");
        assert!(merged);
        let stored = db.get_memory(&first.id).unwrap().unwrap();
        assert!(stored.content.ends_with("60 jours."));
        let versions = stored.metadata.as_ref().and_then(|m| m.get("previous_versions")).and_then(|v| v.as_array()).map(|v| v.len()).unwrap_or(0);
        assert_eq!(versions, 1, "no version added for a repeat");
    }
    cleanup(&path);
}

/// A correction that only removes words ("n'est pas activée" -> "est
/// activée") used to be judged a repeat: the old, now false statement stayed
/// and the correction was dropped without a trace.
#[test]
fn dedup_keeps_a_correction_that_only_removes_words() {
    let path = temp_db_path("dedup-negation");
    {
        let db = Database::open_at(&path).expect("db");
        let old = "La fonction de sauvegarde automatique du service de production n'est pas activée par défaut.";
        let new = "La fonction de sauvegarde automatique du service de production est activée par défaut.";
        let (first, _) = add(&db, old, "fact", "proj");
        let (second, merged) = add(&db, new, "fact", "proj");
        assert!(merged, "still one memory");
        assert_eq!(second.id, first.id);
        let stored = db.get_memory(&first.id).unwrap().unwrap();
        assert_eq!(stored.content, new, "the latest statement wins");
        let versions = stored.metadata.as_ref().and_then(|m| m.get("previous_versions")).and_then(|v| v.as_array()).cloned().unwrap_or_default();
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0]["content"].as_str(), Some(old), "the replaced statement is kept");
    }
    cleanup(&path);
}

/// Each HTTP worker opens the database for itself. Every handle used to
/// load its own ANN index while the embedding worker fed the last one opened
/// only: past the ANN threshold, a new memory was missing from the semantic
/// candidates of the other workers until the server restarted.
#[test]
fn handles_on_the_same_database_share_one_ann_index() {
    let path = temp_db_path("shared-ann");
    {
        let first = Database::open_at(&path).expect("db");
        let second = Database::open_at(&path).expect("db");
        let (ann_first, ann_second) = (first.ann_index().expect("ann"), second.ann_index().expect("ann"));
        assert!(std::sync::Arc::ptr_eq(&ann_first, &ann_second), "one index for both handles");
        let mut vector = vec![0.0f32; crate::embedding::vector_dim()];
        vector[0] = 1.0;
        ann_second.add("written-through-the-second", &vector).expect("add");
        assert_eq!(ann_first.search(&vector, 1).first().map(|hit| hit.0.as_str()), Some("written-through-the-second"));
    }
    cleanup(&path);
}

fn seed_old(db: &Database, id: &str, content: &str, kind: &str, importance: i32, tags: &str) {
    let stale = (chrono::Utc::now() - chrono::Duration::days(60)).to_rfc3339();
    db.conn
        .execute(
            "INSERT INTO memories (id,content,kind,project,tags,source,importance,expires_at,metadata,embedding,content_hash,created_at,updated_at,access_count)
             VALUES (?1,?2,?3,'proj',?4,'test',?5,NULL,NULL,NULL,?6,?7,?7,0)",
            rusqlite::params![id, content, kind, tags, importance, super::content_hash(content), stale],
        )
        .unwrap();
    let rowid = db.conn.last_insert_rowid();
    db.conn
        .execute(
            "INSERT INTO memories_fts (rowid,content,tags,kind,project) VALUES (?1,?2,?3,?4,'proj')",
            rusqlite::params![rowid, content, tags, kind],
        )
        .unwrap();
}

/// Capsules used to delete their originals (pinned ones included) with no
/// way back. Pinned memories are now skipped and every original is archived.
#[test]
fn compaction_skips_pinned_and_archives_every_original() {
    let path = temp_db_path("capsule-archive");
    {
        let db = Database::open_at(&path).expect("db");
        for i in 0..6 {
            seed_old(&db, &format!("n{i}"), &format!("Point {i}. Root cause detail {i}: the cache key ignored the tenant id {i}."), "note", 2, "[]");
        }
        seed_old(&db, "pinned-decision", "We decided to keep Postgres 16. Reason: logical replication.", "decision", 2, "[\"pinned\"]");
        let (capsules, compressed) = db.compact_to_capsules(14, 3).expect("compact");
        assert!(capsules >= 1 && compressed == 6, "capsules {capsules}, compressed {compressed}");
        assert!(db.get_memory("pinned-decision").unwrap().is_some(), "pinned memory compacted");
        let archived = db.list_archived(None, 50).unwrap();
        assert_eq!(archived.len(), 6);
        assert!(archived.iter().all(|a| a["replaced_by"].is_string()));
        // Full text recoverable.
        let restored = db.restore_archived("n3").unwrap().expect("restored");
        assert!(restored.content.contains("Root cause detail 3"));
        assert_eq!(db.list_archived(None, 50).unwrap().len(), 5);
    }
    cleanup(&path);
}

#[test]
fn gc_merge_archives_its_sources() {
    let path = temp_db_path("gc-archive");
    {
        let db = Database::open_at(&path).expect("db");
        for i in 0..10 {
            seed_old(&db, &format!("t{i}"), &format!("Todo {i}: fix the export. Detail {i} explains why the cursor skips lines."), "todo", 1, "[]");
        }
        db.run_gc(&crate::gc::GcConfig::default(), false).expect("gc");
        let remaining: i64 = db.conn.query_row("SELECT COUNT(*) FROM memories WHERE id LIKE 't%'", [], |r| r.get(0)).unwrap();
        let archived = db.list_archived(None, 50).unwrap().len() as i64;
        assert!(archived > 0, "gc merged nothing");
        assert_eq!(remaining + archived, 10, "an original vanished: {remaining} left, {archived} archived");
    }
    cleanup(&path);
}

/// A vector computed for an old text must not be written once the memory
/// was edited while its batch was embedding.
#[test]
fn stale_embedding_is_not_written_for_edited_content() {
    let path = temp_db_path("stale-embedding");
    {
        let db = Database::open_at(&path).expect("db");
        let (mem, _) = add(&db, "The ingestion worker runs every five minutes on the cron host", "fact", "proj");
        db.conn.execute("UPDATE memories SET embedding=NULL WHERE id=?1", rusqlite::params![mem.id]).unwrap();
        // Job taken from the queue with the old text, then the memory is edited.
        let old_text = mem.content.clone();
        db.update_memory_full(&mem.id, &crate::db::MemoryEdit { content: Some("The ingestion worker now runs every hour on the queue host"), ..Default::default() })
            .unwrap();
        db.conn.execute("UPDATE memories SET embedding=NULL WHERE id=?1", rusqlite::params![mem.id]).unwrap();
        let blob = crate::embedding::vec_to_blob(&[0.5f32; 8]);
        let written = super::embed_worker::store_embedding(&db.conn, &mem.id, &old_text, &blob, &super::content_hash(&old_text));
        assert_eq!(written, 0, "stale vector written");
        let current = db.get_memory(&mem.id).unwrap().unwrap().content;
        let written = super::embed_worker::store_embedding(&db.conn, &mem.id, &current, &blob, &super::content_hash(&current));
        assert_eq!(written, 1);
    }
    cleanup(&path);
}

/// Episodes used to group every project of an hour together, and were never
/// refreshed when a source memory changed or was deleted.
#[test]
fn episodes_stay_within_one_project_and_follow_their_sources() {
    let path = temp_db_path("episodes");
    {
        let db = Database::open_at(&path).expect("db");
        let hour = "2026-09-01T10:15:00+00:00";
        for (id, project, content) in [
            ("a1", "alpha", "Alpha billing export moved to the nightly job"),
            ("a2", "alpha", "Alpha invoices now carry the VAT number"),
            ("b1", "beta", "Beta mobile app switched to the new login screen"),
            ("b2", "beta", "Beta push notifications use the EU endpoint"),
        ] {
            db.conn
                .execute(
                    "INSERT INTO memories (id,content,kind,project,tags,source,importance,expires_at,metadata,embedding,content_hash,created_at,updated_at,access_count)
                     VALUES (?1,?2,'fact',?3,'[]','test',3,NULL,NULL,NULL,'h',?4,?4,0)",
                    rusqlite::params![id, content, project, hour],
                )
                .unwrap();
        }
        db.roll_up_episodes().expect("rollup");
        let episodes = db.list_episodes(None, Some("interval"), 50).unwrap();
        assert_eq!(episodes.len(), 2, "one episode per project");
        for e in &episodes {
            let ids = db.resolve_episode_sources(&e.id);
            let prefix = if e.project.as_deref() == Some("alpha") { 'a' } else { 'b' };
            assert!(ids.iter().all(|id| id.starts_with(prefix)), "mixed projects: {ids:?}");
        }
        // Source edited: the episode is rebuilt from the new text.
        db.conn.execute("UPDATE memories SET content='Alpha billing export moved to the hourly job' WHERE id='a1'", []).unwrap();
        db.roll_up_episodes().expect("rollup 2");
        let alpha = db.list_episodes(Some("alpha"), Some("interval"), 50).unwrap();
        assert_eq!(alpha.len(), 1, "stale episode kept");
        assert!(alpha[0].summary.contains("hourly") || alpha[0].title.contains("hourly") || !alpha[0].summary.contains("nightly"), "summary not refreshed: {}", alpha[0].summary);
        // Source deleted: below the minimum, the episode goes.
        db.delete_memory("b2").unwrap();
        db.roll_up_episodes().expect("rollup 3");
        assert!(db.list_episodes(Some("beta"), Some("interval"), 50).unwrap().is_empty());
    }
    cleanup(&path);
}

/// Exports stopped at 10,000 memories without saying so.
#[test]
fn export_includes_every_memory_past_ten_thousand() {
    let path = temp_db_path("export-all");
    {
        let db = Database::open_at(&path).expect("db");
        let now = chrono::Utc::now().to_rfc3339();
        let tx = db.conn.unchecked_transaction().unwrap();
        for i in 0..10_050 {
            tx.execute(
                "INSERT INTO memories (id,content,kind,project,tags,source,importance,expires_at,metadata,embedding,content_hash,created_at,updated_at,access_count)
                 VALUES (?1,?2,'note','proj','[]','test',3,NULL,NULL,NULL,'h',?3,?3,0)",
                rusqlite::params![format!("m{i:05}"), format!("note {i}"), now],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        let json = db.export_memories(Some("proj"), "json").expect("export");
        let rows: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
        assert_eq!(rows.len(), 10_050);
        let ids: std::collections::HashSet<&str> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(ids.len(), 10_050, "duplicates across pages");
    }
    cleanup(&path);
}

// ─── November 2026 audit: the life cycle of a memory ─────────────────────

fn seed_episode(db: &Database, id: &str, level: &str, summary: &str, source_ids: &str, child_ids: &str) {
    db.conn
        .execute(
            "INSERT INTO episodes (id,project,level,title,summary,start_at,end_at,source_ids,child_ids,created_at,updated_at)
             VALUES (?1,'proj',?2,'',?3,'2026-09-01T10:00:00+00:00','2026-09-01T11:00:00+00:00',?4,?5,'2026-09-01T11:00:00+00:00','2026-09-01T11:00:00+00:00')",
            rusqlite::params![id, level, summary, source_ids, child_ids],
        )
        .unwrap();
}

fn episode_ids(db: &Database) -> Vec<String> {
    let mut stmt = db.conn.prepare("SELECT id FROM episodes ORDER BY id").unwrap();
    let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
    rows.map(|r| r.unwrap()).collect()
}

/// The 🔒 prefix is what a sealed label looks like, and any caller can type
/// it: a credential written with it, with or without a made-up `enc`, used
/// to be stored in clear.
#[test]
fn a_credential_typed_with_the_lock_is_still_sealed() {
    let path = temp_db_path("typed-lock");
    {
        let db = Database::open_at(&path).expect("db");
        let typed = format!("{}Compte de test : demo@example.com / password: synthetic_lock_value", super::SEAL_PREFIX);
        let forged = serde_json::json!({ "enc": "bm90IGEgY2lwaGVydGV4dA==", "sealed": true });
        for metadata in [None, Some(&forged)] {
            let (stored, _) = db
                .add_memory(&crate::db::NewMemory { content: &typed, kind: "credential", project: Some("proj"), tags: &[], source: "test", importance: 3, expires_at: None, metadata, scope: &MemoryScope::default() })
                .expect("add");
            let raw: String = db
                .conn
                .query_row("SELECT content FROM memories WHERE id=?1", rusqlite::params![stored.id], |r| r.get(0))
                .unwrap();
            assert!(!raw.contains("synthetic_lock_value"), "stored in clear: {raw}");
            assert!(!serde_json::to_string(&stored).unwrap().contains("synthetic_lock_value"));
            let clear = db.credential_clear_text(&stored.id).expect("readable").expect("credential");
            assert!(clear.contains("synthetic_lock_value"), "the value must be in the vault: {clear}");
            db.delete_memory(&stored.id).unwrap();
        }
        let fts: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH 'synthetic_lock_value'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts, 0);
    }
    assert!(!file_bytes_contain(&path, "synthetic_lock_value"), "secret found in the database files");
    cleanup(&path);
}

/// The archive did not keep `expires_at`: a temporary memory restored from
/// it became permanent. And a capsule has no expiry, so it kept for good
/// what its sources were meant to lose.
#[test]
fn an_archived_memory_keeps_its_expiry_and_a_temporary_one_is_not_compacted() {
    let path = temp_db_path("archive-expiry");
    {
        let db = Database::open_at(&path).expect("db");
        let expiry = (chrono::Utc::now() + chrono::Duration::days(30)).to_rfc3339();
        let (temporary, _) = db
            .add_memory(&crate::db::NewMemory { content: "The staging banner stays until the migration is over", kind: "note", project: Some("proj"), tags: &[], source: "test", importance: 3, expires_at: Some(&expiry), metadata: None, scope: &MemoryScope::default() })
            .expect("add");
        assert!(db.archive_and_delete(&temporary.id, "test", None).unwrap());
        let restored = db.restore_archived(&temporary.id).unwrap().expect("restored");
        assert_eq!(restored.expires_at.as_deref(), Some(expiry.as_str()));
        assert_eq!(db.get_memory(&temporary.id).unwrap().unwrap().expires_at.as_deref(), Some(expiry.as_str()));

        for i in 0..6 {
            seed_old(&db, &format!("tmp{i}"), &format!("Point {i}. Temporary detail {i}: the feature flag {i} is on for the trial."), "note", 2, "[]");
        }
        db.conn.execute("UPDATE memories SET expires_at=?1 WHERE id LIKE 'tmp%'", rusqlite::params![expiry]).unwrap();
        assert_eq!(db.compact_to_capsules(14, 3).expect("compact"), (0, 0), "temporary memories were folded into a capsule");

        // Past its expiry, an archived original goes with the rest.
        assert!(db.archive_and_delete(&temporary.id, "test", None).unwrap());
        db.conn
            .execute("UPDATE memories_archive SET expires_at='2020-01-01T00:00:00+00:00' WHERE id=?1", rusqlite::params![temporary.id])
            .unwrap();
        db.remove_expired().unwrap();
        assert!(db.restore_archived(&temporary.id).unwrap().is_none(), "an expired original stayed in the archive");
    }
    cleanup(&path);
}

/// An expired memory was removed for good, whatever its importance: nothing
/// was left to restore. It now goes to the archive, where it stays 90 days.
#[test]
fn reversible_mode_preserves_archives_past_the_normal_retention_window() {
    let path = temp_db_path("archive-retained");
    {
        let db = Database::open_at(&path).unwrap();
        db.set_config("protection.reversible", "allow").unwrap();
        let (memory, _) = db.add_memory(&crate::db::NewMemory {
            content: "Store the original shipping schedule", kind: "fact", project: Some("example"),
            tags: &[], source: "test", importance: 5, expires_at: None, metadata: None,
            scope: &MemoryScope::default(),
        }).unwrap();
        assert!(db.delete_memory(&memory.id).unwrap());
        db.conn.execute("UPDATE memories_archive SET archived_at='2001-01-01T00:00:00Z' WHERE id=?1", [&memory.id]).unwrap();
        db.remove_expired().unwrap();
        assert_eq!(db.restore_archived(&memory.id).unwrap().unwrap().content, memory.content);
    }
    cleanup(&path);
}

#[test]
fn an_expired_memory_is_archived_and_can_be_restored() {
    let path = temp_db_path("expired-archived");
    {
        let db = Database::open_at(&path).expect("db");
        let (root_cause, _) = db
            .add_memory(&crate::db::NewMemory { content: "The updater read the manifest before checking its signature", kind: "bug", project: Some("proj"), tags: &[], source: "test", importance: 5, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("add");
        let expire = |id: &str| {
            db.conn.execute("UPDATE memories SET expires_at='2020-01-01T00:00:00+00:00' WHERE id=?1", rusqlite::params![id]).unwrap();
        };
        expire(&root_cause.id);
        assert_eq!(db.remove_expired().unwrap(), 1);
        assert!(db.get_memory(&root_cause.id).unwrap().is_none(), "an expired memory leaves the memories");
        let archived = db.list_archived(None, 10).unwrap();
        assert_eq!(archived.len(), 1, "the expired memory was not archived");
        assert_eq!((archived[0]["id"].as_str(), archived[0]["reason"].as_str()), (Some(root_cause.id.as_str()), Some("expired")));

        // The next pass leaves it there, and a restored memory stays: its past expiry is dropped.
        db.remove_expired().unwrap();
        let restored = db.restore_archived(&root_cause.id).unwrap().expect("restored");
        assert_eq!(restored.expires_at, None);
        assert_eq!(db.remove_expired().unwrap(), 0);
        assert!(db.get_memory(&root_cause.id).unwrap().is_some(), "a restored memory expired again");

        // Kept 90 days in the archive, not for good.
        expire(&root_cause.id);
        db.remove_expired().unwrap();
        let long_ago = (chrono::Utc::now() - chrono::Duration::days(91)).to_rfc3339();
        db.conn.execute("UPDATE memories_archive SET archived_at=?1 WHERE id=?2", rusqlite::params![long_ago, root_cause.id]).unwrap();
        db.remove_expired().unwrap();
        assert!(db.restore_archived(&root_cause.id).unwrap().is_none(), "an expired memory stayed in the archive past 90 days");

        // A temporary secret does not outlive its date, not even in the archive.
        let now = chrono::Utc::now().to_rfc3339();
        db.conn
            .execute(
                "INSERT INTO memories (id,content,kind,project,tags,source,importance,expires_at,metadata,embedding,content_hash,created_at,updated_at,access_count)
                 VALUES ('temporary-key','temporary key','credential','proj','[]','test',5,'2020-01-01T00:00:00+00:00',NULL,NULL,'temporary-key',?1,?1,0)",
                rusqlite::params![now],
            )
            .unwrap();
        assert_eq!(db.remove_expired().unwrap(), 1);
        assert!(db.list_archived(None, 10).unwrap().is_empty(), "an expired credential was archived");
    }
    cleanup(&path);
}

/// A search or a listing removed expired memories on its way, though both
/// are announced as reads. They now leave the expired memory where it is
/// and do not show it.
#[test]
fn a_read_hides_an_expired_memory_without_removing_it() {
    let path = temp_db_path("expired-hidden");
    {
        let db = Database::open_at(&path).expect("db");
        let (gone, _) = add(&db, "The launch coupon SPRING is valid for one week", "fact", "proj");
        let (kept, _) = add(&db, "The coupon field of an invoice accepts twenty characters", "fact", "proj");
        db.conn
            .execute("UPDATE memories SET expires_at='2020-01-01T00:00:00+00:00' WHERE id=?1", rusqlite::params![gone.id])
            .unwrap();

        let found: Vec<String> = db.search("launch coupon", 10, None, None, None, None).expect("search").into_iter().map(|hit| hit.memory.id).collect();
        assert!(!found.contains(&gone.id), "an expired memory surfaced in search");
        assert!(found.contains(&kept.id));
        let (listed, total) = db.list_memories(Some("proj"), None, None, 10, 0).expect("list");
        assert_eq!(listed.iter().map(|memory| memory.id.as_str()).collect::<Vec<_>>(), [kept.id.as_str()]);
        assert_eq!(total, 1);
        let stored: i64 = db.conn.query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0)).unwrap();
        assert_eq!(stored, 2, "a read removed the expired memory");
    }
    cleanup(&path);
}

/// Nothing warned that a memory was about to leave: the recall of a session
/// now lists what expires within 14 days, of the project or global.
#[test]
fn a_recall_announces_what_expires_soon() {
    let path = temp_db_path("expiring-soon");
    {
        let db = Database::open_at(&path).expect("db");
        let in_days = |days: i64| (chrono::Utc::now() + chrono::Duration::days(days)).to_rfc3339();
        let dated = |content: &str, project: Option<&str>, days: i64| {
            let expiry = in_days(days);
            db.add_memory(&crate::db::NewMemory { content, kind: "fact", project, tags: &[], source: "test", importance: 5, expires_at: Some(&expiry), metadata: None, scope: &MemoryScope::default() })
                .expect("add")
                .0
        };
        let soon = dated("The staging certificate is renewed by hand until the migration", Some("proj"), 5);
        dated("The beta flag stays on for the whole quarter", Some("proj"), 60);
        dated("The partner sandbox key rotates every Monday", Some("other"), 3);
        dated("The shared mailbox moves to the new tenant", None, 2);
        let recalled = |compact: bool| {
            db.recall(&crate::db::RecallRequest { project: Some("proj"), working_dir: None, hints: None, mode: super::RecallMode::Safe, explain: false, compact, scope: &MemoryScope::default() }).expect("recall")
        };
        let compact = recalled(true);
        let text = compact["compact"].as_str().expect("compact");
        let section = text.split("--- expiring within 14 days").nth(1).unwrap_or_else(|| panic!("no expiring section in:\n{text}"));
        let section = section.split("\n---").next().unwrap_or(section);
        assert!(section.contains("staging certificate") && section.contains("shared mailbox"), "{section}");
        assert!(!section.contains("beta flag") && !section.contains("partner sandbox"), "{section}");
        assert!(section.contains(&format!("expires:{}", &soon.expires_at.as_deref().expect("expiry")[..10])), "{section}");

        let full = recalled(false);
        let listed: Vec<&str> = full["expiring_soon"].as_array().expect("expiring_soon").iter().filter_map(|memory| memory["id"].as_str()).collect();
        assert_eq!(listed.len(), 2);
        assert!(listed.contains(&soon.id.as_str()));
    }
    cleanup(&path);
}

/// A database opened by this version after an older one: the archive table
/// gains its `expires_at` column, and what it held is still restored.
#[test]
fn an_archive_written_by_an_older_version_is_upgraded() {
    let path = temp_db_path("archive-upgrade");
    {
        let db = Database::open_at(&path).expect("db");
        db.conn
            .execute_batch(
                "DROP TABLE memories_archive;
                 CREATE TABLE memories_archive (
                     id TEXT PRIMARY KEY, content TEXT NOT NULL, kind TEXT NOT NULL, project TEXT,
                     tags TEXT NOT NULL DEFAULT '[]', source TEXT NOT NULL DEFAULT '', importance INTEGER NOT NULL DEFAULT 3,
                     metadata TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, archived_at TEXT NOT NULL,
                     reason TEXT NOT NULL, replaced_by TEXT
                 );
                 INSERT INTO memories_archive (id,content,kind,project,created_at,updated_at,archived_at,reason)
                 VALUES ('old1','An original archived before the upgrade','note','proj','2026-09-01T10:00:00+00:00','2026-09-01T10:00:00+00:00','2026-09-02T10:00:00+00:00','capsule');",
            )
            .unwrap();
    }
    {
        let db = Database::open_at(&path).expect("reopen");
        let restored = db.restore_archived("old1").unwrap().expect("restored");
        assert!(restored.content.contains("before the upgrade"));
        assert_eq!(restored.expires_at, None);
    }
    cleanup(&path);
}

/// The text and its full-text entry were two separate writes, the second
/// one unchecked: a failure in between left the search on the old text.
#[test]
fn a_failed_index_write_leaves_the_memory_as_it_was() {
    let path = temp_db_path("atomic-write");
    {
        let db = Database::open_at(&path).expect("db");
        let (mem, _) = add(&db, "The export job runs on the cron host", "fact", "proj");
        let (other, _) = add(&db, "The login page uses the new session cookie", "fact", "proj");
        db.conn.execute_batch("DROP TABLE memories_fts").unwrap();

        assert!(db.update_memory_full(&mem.id, &crate::db::MemoryEdit { content: Some("The export job runs on the queue host"), ..Default::default() }).is_err());
        let stored: String = db.conn.query_row("SELECT content FROM memories WHERE id=?1", rusqlite::params![mem.id], |r| r.get(0)).unwrap();
        assert_eq!(stored, "The export job runs on the cron host", "the text changed without its index entry");

        assert!(db.delete_memory(&other.id).is_err());
        let left: i64 = db.conn.query_row("SELECT COUNT(*) FROM memories WHERE id=?1", rusqlite::params![other.id], |r| r.get(0)).unwrap();
        assert_eq!(left, 1, "the row went without its index entry");

        assert!(db.add_memory(&crate::db::NewMemory { content: "A third memory about the billing export", kind: "fact", project: Some("proj"), tags: &[], source: "test", importance: 3, expires_at: None, metadata: None, scope: &MemoryScope::default() }).is_err());
        let third: i64 = db.conn.query_row("SELECT COUNT(*) FROM memories WHERE content LIKE 'A third memory%'", [], |r| r.get(0)).unwrap();
        assert_eq!(third, 0, "a row was written without its index entry");
    }
    cleanup(&path);
}

/// An update still finds the memory by its new words, and no longer by the
/// ones it lost.
#[test]
fn an_update_moves_the_index_entry_with_the_text() {
    let path = temp_db_path("fts-follows");
    {
        let db = Database::open_at(&path).expect("db");
        let (mem, _) = add(&db, "The export job runs on the zebracron host", "fact", "proj");
        db.update_memory_full(&mem.id, &crate::db::MemoryEdit { content: Some("The export job runs on the okapiqueue host"), ..Default::default() }).unwrap();
        let hits = |word: &str| -> i64 {
            db.conn
                .query_row("SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH ?1", rusqlite::params![word], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(hits("zebracron"), 0);
        assert_eq!(hits("okapiqueue"), 1);
        let entries: i64 = db.conn.query_row("SELECT COUNT(*) FROM memories_fts", [], |r| r.get(0)).unwrap();
        assert_eq!(entries, 1, "one entry per memory");
    }
    cleanup(&path);
}

/// A deletion removed the hourly episode that cited the memory, not the
/// daily and monthly summaries built on that episode; an expiry removed no
/// episode at all.
#[test]
fn a_deleted_or_expired_memory_leaves_no_summary_behind() {
    let path = temp_db_path("forget-episodes");
    {
        let db = Database::open_at(&path).expect("db");
        let (deleted, _) = add(&db, "The partner contract mentions the Lisbon office", "fact", "proj");
        let (expired, _) = add(&db, "The trial coupon is valid for the launch week", "fact", "proj");
        let (kept, _) = add(&db, "The invoice template has a new footer", "fact", "proj");
        for (prefix, memory) in [("d", &deleted), ("x", &expired), ("k", &kept)] {
            seed_episode(&db, &format!("{prefix}-hour"), "interval", "hourly summary", &format!("[\"{}\"]", memory.id), "[]");
            seed_episode(&db, &format!("{prefix}-day"), "daily", "daily summary", "[]", &format!("[\"{prefix}-hour\"]"));
            seed_episode(&db, &format!("{prefix}-month"), "longterm", "monthly summary", "[]", &format!("[\"{prefix}-day\"]"));
        }

        assert!(db.delete_memory(&deleted.id).unwrap());
        assert_eq!(episode_ids(&db), ["k-day", "k-hour", "k-month", "x-day", "x-hour", "x-month"]);

        db.conn
            .execute("UPDATE memories SET expires_at='2020-01-01T00:00:00+00:00' WHERE id=?1", rusqlite::params![expired.id])
            .unwrap();
        assert_eq!(db.remove_expired().unwrap(), 1);
        assert!(db.get_memory(&expired.id).unwrap().is_none());
        assert_eq!(episode_ids(&db), ["k-day", "k-hour", "k-month"]);
        let fts: i64 = db.conn.query_row("SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH 'coupon'", [], |r| r.get(0)).unwrap();
        assert_eq!(fts, 0, "the expired memory is still indexed");
    }
    cleanup(&path);
}

/// The graph lane added the neighbours of the best results by id, whatever
/// the project and kind the search asked for.
#[test]
fn a_filtered_search_keeps_its_filters_through_the_graph() {
    let path = temp_db_path("graph-filters");
    {
        let db = Database::open_at(&path).expect("db");
        let (alpha_bug, _) = add(&db, "The billing export crashes on an empty invoice list", "bug", "alpha");
        let (beta_note, _) = add(&db, "Quarterly planning notes for the mobile team", "note", "beta");
        let (alpha_decision, _) = add(&db, "Roadmap priorities agreed for the next quarter", "decision", "alpha");
        for target in [&beta_note.id, &alpha_decision.id] {
            db.conn
                .execute(
                    "INSERT OR REPLACE INTO memory_links (source_id,target_id,relation_type,created_at) VALUES (?1,?2,'relates_to','2026-09-01T10:00:00+00:00')",
                    rusqlite::params![alpha_bug.id, target],
                )
                .unwrap();
        }
        let query = "billing export crashes on an empty invoice list";
        let unfiltered = db.search(query, 10, None, None, None, None).expect("search");
        assert!(unfiltered.iter().any(|hit| hit.memory.id == beta_note.id), "the link must bring the neighbour in without a filter");

        let in_project = db.search(query, 10, Some("alpha"), None, None, None).expect("project search");
        assert!(in_project.iter().any(|hit| hit.memory.id == alpha_bug.id));
        assert!(in_project.iter().all(|hit| hit.memory.project.as_deref() == Some("alpha")), "another project came through the graph");

        let of_kind = db.search(query, 10, Some("alpha"), Some("bug"), None, None).expect("kind search");
        assert!(of_kind.iter().any(|hit| hit.memory.id == alpha_bug.id));
        assert!(of_kind.iter().all(|hit| hit.memory.kind == "bug"), "another kind came through the graph");
    }
    cleanup(&path);
}

/// A sealed row read back from the store is never sealed again, even when
/// its ciphertext does not open here (key replaced, database from another
/// machine) or is gone: sealing the masked label would destroy the secret
/// for good and pass the label for the value.
#[test]
fn an_update_never_reseals_a_credential_it_cannot_open() {
    let path = temp_db_path("no-reseal");
    {
        let db = Database::open_at(&path).expect("db");
        let (foreign, _) = add(&db, "Compte A : demo@example.com / password: synthetic_foreign_value", "credential", "proj");
        let (lost, _) = add(&db, "Compte B : demo@example.com / password: synthetic_lost_value", "credential", "proj");
        let from_another_key = serde_json::json!({ "enc": "Y2lwaGVydGV4dCBmcm9tIGFub3RoZXIga2V5IGFuZCBtYWNoaW5l", "sealed": true }).to_string();
        db.conn.execute("UPDATE memories SET metadata=?1 WHERE id=?2", rusqlite::params![from_another_key, foreign.id]).unwrap();
        db.conn.execute("UPDATE memories SET metadata='{}' WHERE id=?1", rusqlite::params![lost.id]).unwrap();
        let metadata = |id: &str| -> String { db.conn.query_row("SELECT metadata FROM memories WHERE id=?1", rusqlite::params![id], |r| r.get(0)).unwrap() };

        for id in [&foreign.id, &lost.id] {
            db.update_memory_full(id, &crate::db::MemoryEdit { tags: Some(&["compte".to_string()]), importance: Some(4), ..Default::default() }).expect("tag update");
        }
        let kept: serde_json::Value = serde_json::from_str(&metadata(&foreign.id)).unwrap();
        assert_eq!(kept["enc"], "Y2lwaGVydGV4dCBmcm9tIGFub3RoZXIga2V5IGFuZCBtYWNoaW5l", "the ciphertext of another key was replaced");
        assert!(db.credential_clear_text(&foreign.id).is_err(), "a credential that cannot be opened must say so");
        let still_lost: serde_json::Value = serde_json::from_str(&metadata(&lost.id)).unwrap();
        assert!(still_lost.get("enc").is_none(), "a masked label was sealed as if it were the secret");
        assert!(db.credential_clear_text(&lost.id).is_err());
    }
    cleanup(&path);
}

/// As capsules: a merge has no expiry, so it leaves temporary memories alone.
#[test]
fn gc_merge_leaves_temporary_memories_alone() {
    let path = temp_db_path("gc-expiry");
    {
        let db = Database::open_at(&path).expect("db");
        for i in 0..10 {
            seed_old(&db, &format!("e{i}"), &format!("Todo {i}: fix the export. Detail {i} explains why the cursor skips lines."), "todo", 1, "[]");
        }
        let expiry = (chrono::Utc::now() + chrono::Duration::days(30)).to_rfc3339();
        db.conn.execute("UPDATE memories SET expires_at=?1 WHERE id LIKE 'e%'", rusqlite::params![expiry]).unwrap();
        db.run_gc(&crate::gc::GcConfig::default(), false).expect("gc");
        let remaining: i64 = db.conn.query_row("SELECT COUNT(*) FROM memories WHERE id LIKE 'e%'", [], |r| r.get(0)).unwrap();
        assert_eq!(remaining, 10, "temporary memories were merged");
        assert!(db.list_archived(None, 50).unwrap().is_empty());
    }
    cleanup(&path);
}

// ─── November 2026 audit: without the embedding model ────────────────────

/// A model that could not be loaded stopped the whole process (`panic!`
/// with `panic = "abort"`): no search, even by words.
#[test]
fn a_search_goes_on_by_words_when_the_model_is_down() {
    let path = temp_db_path("words-only");
    {
        let db = Database::open_at(&path).expect("db");
        let (wanted, _) = add(&db, "The quokkaledger export runs on the cron host every night", "fact", "proj");
        add(&db, "The login page uses the new session cookie", "fact", "proj");

        let _outage = crate::embedding::outage::start();
        let (found, confidence) = db
            .search_at(chrono::Utc::now(), "quokkaledger export on the cron host", 10, None, None, None, None)
            .expect("a search without the model is still a search");
        assert!(found.iter().any(|hit| hit.memory.id == wanted.id), "the words of the query find the memory");
        assert_eq!(confidence.degraded, Some(super::SearchConfidence::WORDS_ONLY));
        assert!(confidence.abstain, "without a cosine the search never claims to be sure");
        assert_eq!(confidence.top_cosine, 0.0);
        let said = serde_json::to_value(&confidence).unwrap();
        assert_eq!(said["degraded"], super::SearchConfidence::WORDS_ONLY);

        let (nothing, verdict) = db
            .search_at(chrono::Utc::now(), "zyxwvutsrq unmatched nonsense token", 10, Some("proj"), None, None, None)
            .expect("search");
        assert!(nothing.is_empty());
        assert!(verdict.degraded.is_some(), "an empty answer by words says it searched by words");
    }
    cleanup(&path);
}

/// With the model there, the verdict carries no warning.
#[test]
fn a_normal_search_says_nothing_of_a_degraded_mode() {
    let path = temp_db_path("not-degraded");
    {
        let db = Database::open_at(&path).expect("db");
        add(&db, "The wombatqueue worker retries a failed job three times", "fact", "proj");
        let (_, confidence) = db
            .search_at(chrono::Utc::now(), "wombatqueue worker retries", 10, None, None, None, None)
            .expect("search");
        assert_eq!(confidence.degraded, None);
        assert!(serde_json::to_value(&confidence).unwrap().get("degraded").is_none());
    }
    cleanup(&path);
}

/// A memory waiting for its vector made `Database::open` embed it at once:
/// without the model the database could no longer be opened at all.
#[test]
fn a_database_opens_without_the_model_and_keeps_what_waits_for_a_vector() {
    let path = temp_db_path("open-without-model");
    let waiting = {
        let db = Database::open_at(&path).expect("db");
        let (memory, _) = add(&db, "The numbatcache key includes the tenant id", "fact", "proj");
        db.conn.execute("UPDATE memories SET embedding=NULL", []).unwrap();
        memory.id
    };
    {
        let _outage = crate::embedding::outage::start();
        let db = Database::open_at(&path).expect("the database opens without the model");
        let kept = db.get_memory(&waiting).unwrap().expect("the memory is still there");
        assert!(kept.content.contains("numbatcache"));
        let (listed, total) = db.list_memories(Some("proj"), None, None, 10, 0).unwrap();
        assert_eq!((listed.len(), total), (1, 1));
        let (found, _) = db.search_at(chrono::Utc::now(), "numbatcache tenant id", 5, None, None, None, None).expect("search");
        assert!(found.iter().any(|hit| hit.memory.id == waiting));
        assert!(db.backfill_embeddings().is_err(), "a backfill without the model says so instead of pretending");
    }
    cleanup(&path);
}

/// An import embedded each memory on the spot, so it stopped with the model.
#[test]
fn an_import_without_the_model_keeps_the_memories_for_a_later_vector() {
    let path = temp_db_path("import-without-model");
    {
        let db = Database::open_at(&path).expect("db");
        let _outage = crate::embedding::outage::start();
        let imported = db
            .import_batch(&[("The bilbyrouter sends EU traffic to Frankfurt".to_string(), "fact".to_string(), Some("proj".to_string()), Vec::new(), "test".to_string())])
            .expect("import");
        assert_eq!(imported, 1);
        let without_vector: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM memories WHERE content LIKE '%bilbyrouter%' AND embedding IS NULL", [], |r| r.get(0))
            .unwrap();
        assert_eq!(without_vector, 1, "kept, to be embedded once the model is back");
    }
    cleanup(&path);
}

/// A recall whose hints were searched by words says so, as a search does:
/// it is the first tool an agent calls.
#[test]
fn a_recall_says_when_its_hints_were_searched_without_the_model() {
    let path = temp_db_path("recall-without-model");
    {
        let db = Database::open_at(&path).expect("db");
        add(&db, "The bandicootmailer queue is drained every five minutes", "fact", "proj");
        let recall = |hints: Option<&str>| {
            db.recall(&crate::db::RecallRequest { project: Some("proj"), working_dir: None, hints, mode: super::RecallMode::Safe, explain: false, compact: true, scope: &MemoryScope::default() }).expect("recall")
        };
        let normal = recall(Some("bandicootmailer queue drained"));
        assert!(normal.get("warning").is_none(), "{normal}");

        let _outage = crate::embedding::outage::start();
        let degraded = recall(Some("bandicootmailer queue drained every"));
        assert_eq!(degraded["warning"], super::SearchConfidence::WORDS_ONLY);
        assert!(degraded["compact"].as_str().expect("compact").starts_with("! embedding model unavailable"), "{degraded}");
        assert!(degraded["compact"].as_str().unwrap().contains("bandicootmailer"), "the words still find the memory");
        // Nothing was searched: nothing to warn about.
        assert!(recall(None).get("warning").is_none());
    }
    cleanup(&path);
}

/// Episodes are ranked on their words when the query has no vector.
#[test]
fn episodes_are_searched_by_words_without_the_model() {
    let path = temp_db_path("episodes-without-model");
    {
        let db = Database::open_at(&path).expect("db");
        seed_episode(&db, "e-hour", "interval", "The dunnartbilling migration moved invoices to the new ledger", "[]", "[]");
        let _outage = crate::embedding::outage::start();
        let hits = db.search_episodes("dunnartbilling migration invoices", 5, None).expect("episodes");
        assert_eq!(hits.len(), 1);
    }
    cleanup(&path);
}

/// The recall that opens a session showed three cut lines: its budget
/// counted whole texts, its critical memories were the 30 latest of every
/// project, a pinned memory was not printed and an extracted skill led.
#[test]
fn a_recall_shows_what_matters_for_the_project() {
    let path = temp_db_path("recall-project");
    {
        let db = Database::open_at(&path).expect("db");
        let scope = MemoryScope::default();
        let add = |content: &str, kind: &str, project: Option<&str>, tags: &[&str], importance: i32| {
            let tags: Vec<String> = tags.iter().map(|tag| tag.to_string()).collect();
            db.add_memory(&crate::db::NewMemory { content, kind, project, tags: &tags, source: "test", importance, expires_at: None, metadata: None, scope: &scope })
                .expect("add")
                .0
        };
        let distinct = |label: &str, index: usize, words: usize| {
            (0..words).map(|word| format!("{label}{index}x{word}")).collect::<Vec<_>>().join(" ")
        };
        add("Les factures de MonApp sont numérotées par exercice comptable.", "decision", Some("monapp"), &[], 5);
        for index in 0..35 {
            add(&format!("ailleurs {}", distinct("reglage", index, 8)), "fact", Some("autre"), &[], 5);
        }
        for index in 0..8 {
            add(&format!("longue-note {}", distinct("detail", index, 110)), "note", Some("monapp"), &[], 3);
        }
        let pinned = add("Les montants sont toujours affichés hors taxes.", "preference", None, &["pinned"], 3);
        add("Quand l'utiliser : binaire, local, build, base.", "skill", Some("monapp"), &["skill", "auto"], 4);

        let recalled = |project: Option<&str>, compact: bool| {
            db.recall(&crate::db::RecallRequest { project, working_dir: None, hints: None, mode: super::RecallMode::Safe, explain: false, compact, scope: &scope }).expect("recall")
        };
        let full = recalled(Some("monapp"), false);
        let critical = full["critical_memories"].to_string();
        assert!(critical.contains("numérotées par exercice"), "the project's own critical memory is recalled: {critical}");

        let compact = recalled(Some("monapp"), true);
        let text = compact["compact"].as_str().expect("compact");
        assert_eq!(text.matches("longue-note").count(), 8, "a cut line costs what it prints:\n{text}");
        assert!(text.contains("--- pinned ---") && text.contains("hors taxes"), "{text}");
        assert!(compact["memory_ids"].as_array().expect("ids").iter().any(|id| id == pinned.id.as_str()));
        assert!(!text.contains("Quand l'utiliser"), "an extracted skill is found by a search, not recalled:\n{text}");

        let nowhere = recalled(None, false)["critical_memories"].to_string();
        assert!(!nowhere.contains("ailleurs"), "no project opened: no other project's memory: {nowhere}");
    }
    cleanup(&path);
}

/// A near-duplicate of a memory hidden as superseded was merged into it:
/// the add answered "merged" and stayed out of every search.
#[test]
fn an_add_is_not_merged_into_a_superseded_memory() {
    let path = temp_db_path("merge-superseded");
    {
        let db = Database::open_at(&path).expect("db");
        let scope = MemoryScope::default();
        let hidden_tags = vec!["superseded".to_string()];
        let text = "Billing exports run every night on the wombat worker host";
        let memory = |tags| crate::db::NewMemory { content: text, kind: "fact", project: Some("proj"), tags, source: "test", importance: 3, expires_at: None, metadata: None, scope: &scope };
        let (hidden, _) = db.add_memory(&memory(&hidden_tags)).expect("add");
        let (visible, was_merged) = db.add_explicit_memory(&memory(&[])).expect("add again");
        assert!(!was_merged, "a hidden memory takes no new add");
        assert_ne!(visible.id, hidden.id);
        assert!(visible.tags.is_empty());
    }
    cleanup(&path);
}

/// A near-duplicate added again kept the merged memory's kind and expiry:
/// a note re-added as a decision by the agent stayed a note and still expired.
#[test]
fn an_explicit_merging_add_takes_the_kind_and_expiry_it_asks_for() {
    let path = temp_db_path("merge-kind-expiry");
    {
        let db = Database::open_at(&path).expect("db");
        let text = "Billing exports run every night on the dunnart worker host";
        let scope = MemoryScope::default();
        let memory = |kind, expires_at| crate::db::NewMemory { content: text, kind, project: Some("proj"), tags: &[], source: "test", importance: 3, expires_at, metadata: None, scope: &scope };
        let (first, _) = db.add_memory(&memory("note", Some("2030-01-01T00:00:00Z"))).expect("add");
        let (merged, was_merged) = db.add_explicit_memory(&memory("decision", None)).expect("add again");
        assert!(was_merged);
        assert_eq!(merged.id, first.id);
        assert_eq!(merged.kind, "decision");
        assert_eq!(merged.expires_at, None, "no expiry asked: none kept");

        let (dated, _) = db.add_explicit_memory(&memory("decision", Some("2031-06-01T00:00:00Z"))).expect("add with expiry");
        assert_eq!(dated.expires_at.as_deref(), Some("2031-06-01T00:00:00Z"));

        // The agent's bulk add is explicit too.
        let item = |kind: &str| super::BulkItem {
            content: text.to_string(),
            kind: kind.to_string(),
            project: Some("proj".to_string()),
            tags: None,
            source: "test".to_string(),
            importance: None,
            expires_at: None,
            metadata: None,
            session_id: None,
            thread_id: None,
            window_id: None,
        };
        let (_, merged_count, _) = db.add_explicit_memories_bulk(&[item("todo")]).expect("bulk");
        assert_eq!(merged_count, 1);
        let bulk = db.get_memory(&first.id).expect("get").expect("memory");
        assert_eq!((bulk.kind.as_str(), bulk.expires_at), ("todo", None));
    }
    cleanup(&path);
}

/// What MemoryPilot writes by itself (the distillation of a session goes
/// through `add_memories_bulk`) is not the agent's word: a merge keeps the
/// kind and the expiry of the memory it merges into.
#[test]
fn a_distilled_merge_keeps_the_kind_and_expiry_of_the_memory() {
    let path = temp_db_path("merge-distilled");
    {
        let db = Database::open_at(&path).expect("db");
        let text = "Billing exports run every night on the dunnart worker host";
        let (first, _) = db
            .add_explicit_memory(&crate::db::NewMemory { content: text, kind: "decision", project: Some("proj"), tags: &[], source: "test", importance: 3, expires_at: Some("2030-01-01T00:00:00Z"), metadata: None, scope: &MemoryScope::default() })
            .expect("add");
        let distilled = super::BulkItem {
            content: text.to_string(),
            kind: "fact".to_string(),
            project: Some("proj".to_string()),
            tags: Some(vec!["distilled".to_string()]),
            source: "session-ingest".to_string(),
            importance: None,
            expires_at: None,
            metadata: None,
            session_id: None,
            thread_id: None,
            window_id: None,
        };
        let (_, merged_count, _) = db.add_memories_bulk(&[distilled]).expect("distill");
        assert_eq!(merged_count, 1);
        let kept = db.get_memory(&first.id).expect("get").expect("memory");
        assert_eq!(kept.kind, "decision", "the distillation does not change the kind");
        assert_eq!(kept.expires_at.as_deref(), Some("2030-01-01T00:00:00Z"), "nor removes the expiry");
        assert!(kept.tags.contains(&"distilled".to_string()), "the merge itself still happens");
    }
    cleanup(&path);
}

/// Expiries were stored as typed and compared as text: a date that does
/// not parse was kept, another offset or `datetime('now')` (a space where
/// RFC 3339 has a `T`) expired memories at the wrong time.
#[test]
fn expiries_are_checked_stored_in_utc_and_compared_as_dates() {
    use super::RecallStore;
    let path = temp_db_path("expiry-format");
    {
        let db = Database::open_at(&path).expect("db");
        let add = |content: &str, expires_at: &str| {
            db.add_memory(&crate::db::NewMemory { content, kind: "fact", project: Some("proj"), tags: &[], source: "test", importance: 5, expires_at: Some(expires_at), metadata: None, scope: &MemoryScope::default() })
        };
        let error = add("The okapi freeze ends next week", "next tuesday").expect_err("not a date");
        assert!(error.contains("Invalid expires_at 'next tuesday'"), "{error}");
        let (day, _) = add("The okapi freeze ends on new year's eve", "2030-12-31").expect("date");
        assert_eq!(day.expires_at.as_deref(), Some("2030-12-31T00:00:00Z"));
        let (offset, _) = add("The quokka audit ends at two in the morning", "2031-01-01T02:00:00+02:00").expect("offset");
        assert_eq!(offset.expires_at.as_deref(), Some("2031-01-01T00:00:00Z"));

        // Rows written before: another offset, and UTC with a T.
        let now = chrono::Utc::now();
        let east = chrono::FixedOffset::east_opt(5 * 3600).expect("offset");
        let past_east = (now - chrono::Duration::minutes(1)).with_timezone(&east).to_rfc3339();
        let past_utc = (now - chrono::Duration::seconds(5)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        for (id, expires_at) in [("legacy-east", past_east), ("legacy-utc", past_utc)] {
            db.conn
                .execute(
                    "INSERT INTO memories (id,content,kind,project,tags,source,importance,expires_at,metadata,embedding,content_hash,created_at,updated_at,access_count)
                     VALUES (?1,?1,'fact','proj','[]','test',5,?2,NULL,NULL,?1,?3,?3,0)",
                    rusqlite::params![id, expires_at, now.to_rfc3339()],
                )
                .expect("legacy row");
        }
        let important: Vec<String> = db.important_memories(5, Some("proj"), 50).expect("important").into_iter().map(|m| m.id).collect();
        assert!(!important.iter().any(|id| id.starts_with("legacy-")), "expired rows are not recalled: {important:?}");
        assert!(important.contains(&day.id) && important.contains(&offset.id));
        assert_eq!(db.remove_expired().expect("cleanup"), 2, "both expired rows are removed");
        assert!(db.get_memory(&day.id).expect("get").is_some(), "a future expiry is kept");
    }
    cleanup(&path);
}

/// An add merged into an expired duplicate: the new memory took the old
/// one's place and was removed with it at the next cleanup.
#[test]
fn an_add_is_not_merged_into_an_expired_duplicate() {
    let path = temp_db_path("dedup-expired");
    {
        let db = Database::open_at(&path).expect("db");
        let text = "The wombat release train leaves every second Thursday";
        let (old, _) = add(&db, text, "fact", "proj");
        let past = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        db.conn
            .execute("UPDATE memories SET expires_at=?1 WHERE id=?2", rusqlite::params![past, old.id])
            .expect("expire");
        let (fresh, merged) = add(&db, text, "fact", "proj");
        assert!(!merged, "merged into an expired memory");
        assert_ne!(fresh.id, old.id);
        assert_eq!(fresh.expires_at, None);
        let (similar, merged) = add(&db, "The wombat release train leaves every second Thursday morning", "fact", "proj");
        assert!(merged && similar.id == fresh.id, "a live duplicate is still merged into");
    }
    cleanup(&path);
}

/// Reads of the memory store dropped the rows that failed while the
/// statement ran (`.ok()`, `.flatten()`): an I/O or decoding error became
/// "no duplicate" or a shorter list instead of an error.
#[test]
fn store_reads_report_failing_rows_instead_of_dropping_them() {
    use super::{MemoryStore, RecallStore};
    let path = temp_db_path("row-errors");
    {
        let db = Database::open_at(&path).expect("db");
        let (memory, _) = add(&db, "The numbat build cache lives on the shared volume", "fact", "proj");
        db.add_memory(&crate::db::NewMemory { content: "The bilby lint rules live in the root config", kind: "fact", project: None, tags: &[], source: "test", importance: 3, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("global memory");
        db.conn.execute("UPDATE memories SET importance=5, tags='[\"pinned\"]' WHERE id=?1", rusqlite::params![memory.id]).expect("pin");
        // Every read of `memories` now fails while the statement runs, not when it is prepared.
        db.conn
            .execute_batch(
                "ALTER TABLE memories RENAME TO memories_kept;
                 CREATE VIEW memories AS SELECT * FROM memories_kept WHERE json(content || '{') IS NOT NULL;",
            )
            .expect("failing view");
        assert!(db.find_by_content_hash(&super::content_hash(&memory.content), Some("proj")).is_err());
        assert!(db.recent_memories(Some("proj"), 10).is_err());
        assert!(db.recent_memories(None, 10).is_err());
        assert!(db.recent_project_contents("proj", 7, 10).is_err());
        assert!(db.important_memories(1, None, 10).is_err());
        assert!(db.pinned_memories().is_err());
    }
    cleanup(&path);
}

/// Maintenance read its rows with `.flatten()` / `filter_map(|r| r.ok())`:
/// a failing row made GC, capsules, bulk delete, reports and stats work on
/// part of the data and answer as if all was well.
#[test]
fn maintenance_reports_failing_rows_instead_of_skipping_them() {
    let path = temp_db_path("maintenance-row-errors");
    {
        let db = Database::open_at(&path).expect("db");
        let old = (chrono::Utc::now() - chrono::Duration::days(400)).to_rfc3339();
        for (index, kind) in ["note", "fact", "note"].into_iter().enumerate() {
            let (memory, _) = add(&db, &format!("The quoll deploy note number {index} about the staging host"), kind, "proj");
            db.conn
                .execute("UPDATE memories SET importance=1, updated_at=?1, created_at=?1 WHERE id=?2", rusqlite::params![old, memory.id])
                .expect("age");
        }
        db.conn
            .execute_batch(
                "ALTER TABLE memories RENAME TO memories_kept;
                 CREATE VIEW memories AS SELECT * FROM memories_kept WHERE json(content || '{') IS NOT NULL;",
            )
            .expect("failing view");
        assert!(db.run_gc(&crate::gc::GcConfig::default(), true).is_err(), "gc");
        assert!(db.compact_to_capsules(14, 3).is_err(), "capsules");
        assert!(db.bulk_delete_candidates(Some("note"), None, None, None, None).is_err(), "bulk delete");
        assert!(db.memory_health_report().is_err(), "health report");
        assert!(db.dedupe_report(Some("proj"), 0.8).is_err(), "dedupe report");
        assert!(db.dedupe_report(None, 0.8).is_err(), "dedupe report, every project");
        assert!(db.stats().is_err(), "stats");
        assert!(db.backfill_embeddings_force().is_err(), "backfill");
    }
    cleanup(&path);
}

#[test]
fn historical_retrieval_handles_late_entry_and_missing_vectors() {
    let path = temp_db_path("historical-retrieval");
    {
        let _offline = crate::embedding::outage::start();
        let db = Database::open_at(&path).unwrap();
        let facts = [
            "En février 2025 le rendez-vous du club de lecture était le mercredi.",
            "Depuis avril 2025, le club de lecture se retrouve le vendredi.",
            "In March 2024 the team met in the east atrium for planning.",
            "In August 2024 the team moved planning meetings to the west terrace.",
        ];
        for fact in facts.iter().rev() {
            add(&db, fact, "fact", "garden");
        }
        add(&db, "In February 2024 planning was in another project.", "fact", "other");
        for (index, query) in [
            "Quel jour le club de lecture se réunissait-il avant avril 2025 ?",
            "Quel jour le club de lecture se réunit-il depuis avril 2025 ?",
            "Where did planning meetings take place before August 2024?",
            "Where did planning meetings take place after the August 2024 move?",
        ].iter().enumerate() {
            let (hits, verdict) = crate::reranking::without_cross_rerank(||
                db.search_at(chrono::Utc::now(), query, 1, Some("garden"), None, None, None)
            ).unwrap();
            assert_eq!(hits.first().map(|hit|hit.memory.content.as_str()),Some(facts[index]),"{query}");
            assert!(verdict.abstain && verdict.degraded.is_some());
        }
        let (_, missing) = db.search_at(chrono::Utc::now(), "planning before March 2020", 1, Some("garden"), None, None, None).unwrap();
        assert!(missing.abstain);
    }
    cleanup(&path);
}

// ─── December 2026: a hit found by its words must not be refused unread ──

/// A long note answers a query made of bare names. The vector of a note that
/// speaks of everything stays under the cosine floor, and the shortcuts
/// skipped the cross-encoder: the right note came first and the search still
/// claimed to know nothing.
#[test]
fn a_hit_that_wins_by_its_words_is_read_before_it_is_refused() {
    let path = temp_db_path("words-first");
    {
        let db = Database::open_at(&path).expect("db");
        let (wanted, _) = add(&db, WORDS_FIRST_NOTE, "fact", "harbor");
        for other in [
            "The bakery changed its opening hours for the winter season.",
            "Ines prefers the blue bicycle for the ride to the station.",
            "The choir rehearses on Thursdays in the old chapel.",
            "Water the ferns twice a week and keep them out of the sun.",
        ] {
            add(&db, other, "fact", "harbor");
        }
        db.backfill_embeddings().expect("vectors");
        let ask = |query: &str| db.search_at(chrono::Utc::now(), query, 10, None, None, None, None).expect("search");
        let check = |hits: &[super::SearchResult], read: &super::SearchConfidence| {
            assert_eq!(hits[0].memory.id, wanted.id);
            assert!(read.cross_score.is_some(), "the cross-encoder was skipped: {read:?}");
            assert!(!read.abstain && read.reason.is_none(), "{read:?}");
        };

        let (hits, unread) = crate::reranking::without_cross_rerank(|| ask(WORDS_FIRST_QUERY));
        assert_eq!(hits[0].memory.id, wanted.id);
        assert!(unread.top_cosine > 0.0 && unread.top_cosine < super::SearchConfidence::abstain_cosine(), "{unread:?}");
        assert_eq!(unread.reason, Some(super::Refusal::LowSimilarity));

        let (hits, read) = ask(WORDS_FIRST_QUERY);
        check(&hits, &read);

        let late = crate::reranking::with_rerank_budget(std::time::Duration::ZERO, || ask(WORDS_FIRST_QUERY)).1;
        assert_eq!(late.reason, Some(super::Refusal::OutOfBudget), "{late:?}");

        let (_, off_topic) = ask("passport renewal appointment");
        assert!(off_topic.abstain && off_topic.reason.is_some(), "{off_topic:?}");

        // A replaced memory close to the query leads the fusion, then leaves:
        // the doubt is about the note that is served.
        let (old, _) = add(&db, WORDS_FIRST_QUERY, "note", "harbor");
        db.conn.execute("UPDATE memories SET tags='[\"superseded\"]' WHERE id=?1", [&old.id]).unwrap();
        db.backfill_embeddings().expect("vectors");
        let (hits, read) = ask(WORDS_FIRST_QUERY);
        assert!(hits.iter().all(|hit| hit.memory.id != old.id));
        check(&hits, &read);
    }
    cleanup(&path);
}

/// The cross-encoder reads the start of a note. A literal passage further
/// down must not be refused for what it did not read.
#[test]
fn a_literal_passage_deep_in_a_note_is_not_denied() {
    let path = temp_db_path("deep-passage");
    {
        let db = Database::open_at(&path).expect("db");
        let passage = "the spare key of the boathouse hangs behind the third oar on the left";
        let note = format!("{} Also, {passage}.", WORDS_FIRST_NOTE.repeat(3));
        let (wanted, _) = add(&db, &note, "fact", "harbor");
        add(&db, "The choir rehearses on Thursdays in the old chapel.", "fact", "harbor");
        add(&db, "Water the ferns twice a week and keep them out of the sun.", "fact", "harbor");
        db.backfill_embeddings().expect("vectors");
        let (hits, verdict) = crate::reranking::with_forced_rerank(|| {
            db.search_at(chrono::Utc::now(), passage, 10, None, None, None, None)
        }).expect("search");
        assert_eq!(hits[0].memory.id, wanted.id);
        assert_ne!(verdict.reason, Some(super::Refusal::RejectedByReranker), "{verdict:?}");
    }
    cleanup(&path);
}

const WORDS_FIRST_QUERY: &str = "Nordelio Mirova";
const WORDS_FIRST_NOTE: &str = "Week of the 12th. Called the plumber about the leak in room 4, he comes on Friday. \
The linen supplier raised its prices, ask for another offer before spring. Paid the insurance. \
The breakfast room needs two new tables. Lena is on holiday from the 20th, Marc covers the desk. \
Nordelio sent the quote: nine Mirova access points, 2,840 euros, valid until the end of the month. \
The tax form is in the green folder. Replace the batteries of the smoke detectors, order candles and check the garden lights. \
The bakery delivers at seven from now on. Two guests complained about the noise of the lift.";
