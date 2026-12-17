//! Versioned schema migrations, tracked in `PRAGMA user_version`.
//!
//! Version 1 is the schema `init_schema` and `upgrade_schema` produce (they
//! stay idempotent and run first). Every later change is one entry here,
//! applied once, in order, each in its own transaction.

use super::*;
use rusqlite::TransactionBehavior;

const MIGRATIONS: &[(i32, &str)] = &[
    (1, ""),
    (
        2,
        "ALTER TABLE projects ADD COLUMN remote TEXT;
         CREATE INDEX idx_projects_remote ON projects(remote) WHERE remote IS NOT NULL;
         CREATE TABLE project_aliases (
             alias TEXT NOT NULL,
             kind TEXT NOT NULL CHECK (kind IN ('name', 'path', 'remote')),
             project TEXT NOT NULL,
             created_at TEXT NOT NULL,
             PRIMARY KEY (kind, alias)
         );
         CREATE INDEX idx_project_aliases_project ON project_aliases(project);",
    ),
    // The journal `changes_since` reads. Triggers write it, so no code path
    // escapes it. It holds no text of a memory: a deleted one leaves none.
    // Reads of a memory (access count) and its embedding are not changes.
    (
        3,
        "CREATE TABLE memory_changes (
             seq INTEGER PRIMARY KEY AUTOINCREMENT,
             at TEXT NOT NULL,
             action TEXT NOT NULL CHECK (action IN ('added', 'updated', 'superseded', 'archived', 'deleted')),
             memory_id TEXT NOT NULL,
             kind TEXT,
             project TEXT,
             source TEXT,
             replaced_by TEXT
         );
         CREATE INDEX idx_memory_changes_at ON memory_changes(at);
         CREATE TRIGGER memory_changes_added AFTER INSERT ON memories BEGIN
             INSERT INTO memory_changes (at, action, memory_id, kind, project, source)
             VALUES (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), 'added', NEW.id, NEW.kind, NEW.project, NEW.source);
         END;
         CREATE TRIGGER memory_changes_updated AFTER UPDATE OF content, kind, project, tags, importance ON memories
         WHEN OLD.content IS NOT NEW.content OR OLD.kind IS NOT NEW.kind OR OLD.project IS NOT NEW.project
              OR OLD.tags IS NOT NEW.tags OR OLD.importance IS NOT NEW.importance
         BEGIN
             INSERT INTO memory_changes (at, action, memory_id, kind, project, source)
             VALUES (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), 'updated', NEW.id, NEW.kind, NEW.project, NEW.source);
         END;
         CREATE TRIGGER memory_changes_superseded AFTER UPDATE OF metadata ON memories
         WHEN CASE WHEN json_valid(NEW.metadata) THEN json_extract(NEW.metadata, '$.superseded_by') END IS NOT NULL
              AND CASE WHEN json_valid(NEW.metadata) THEN json_extract(NEW.metadata, '$.superseded_by') END
                  IS NOT CASE WHEN json_valid(OLD.metadata) THEN json_extract(OLD.metadata, '$.superseded_by') END
         BEGIN
             INSERT INTO memory_changes (at, action, memory_id, kind, project, source, replaced_by)
             VALUES (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), 'superseded', NEW.id, NEW.kind, NEW.project, NEW.source,
                     json_extract(NEW.metadata, '$.superseded_by'));
         END;
         CREATE TRIGGER memory_changes_removed AFTER DELETE ON memories BEGIN
             INSERT INTO memory_changes (at, action, memory_id, kind, project, source, replaced_by)
             VALUES (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                     CASE WHEN EXISTS (SELECT 1 FROM memories_archive WHERE id = OLD.id) THEN 'archived' ELSE 'deleted' END,
                     OLD.id, OLD.kind, OLD.project, OLD.source,
                     (SELECT replaced_by FROM memories_archive WHERE id = OLD.id));
         END;",
    ),
    (4, include_str!("revisions.sql")),
    (5, "CREATE TABLE notebook_versions (
        seq INTEGER PRIMARY KEY, id TEXT NOT NULL, revision INTEGER NOT NULL,
        document TEXT NOT NULL CHECK(json_valid(document)), UNIQUE(id,revision));"),
];

/// The schema version this binary writes.
pub const SCHEMA_VERSION: i32 = MIGRATIONS[MIGRATIONS.len() - 1].0;

/// A database stamped with a schema this binary does not know was written by
/// a newer MemoryPilot: opening it would run this version's upgrades on
/// tables it cannot read correctly. It is refused before anything is written.
pub(super) fn refuse_newer_schema(conn: &Connection) -> Result<(), String> {
    let found: i32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|error| format!("Read schema version: {}", error))?;
    if found > SCHEMA_VERSION {
        return Err(format!(
            "this database was written by a newer MemoryPilot (schema {}, this version knows {}). {} {}",
            found,
            SCHEMA_VERSION,
            "Nothing was changed. Update MemoryPilot (`MemoryPilot update`),",
            "or put back a copy from the backups/memory folder."
        ));
    }
    Ok(())
}

impl Database {
    pub(super) fn schema_version(&self) -> Result<i32, String> {
        self.conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|error| format!("Read schema version: {}", error))
    }

    /// Applies the missing migrations and returns their versions.
    pub(super) fn apply_migrations(&self) -> Result<Vec<i32>, String> {
        let mut applied = Vec::new();
        for (version, sql) in MIGRATIONS {
            if self.schema_version()? >= *version {
                continue;
            }
            let transaction = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
                .map_err(|error| format!("Migration {} begin: {}", version, error))?;
            // Another process may have applied it while this one waited for the lock.
            let current: i32 = transaction
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .map_err(|error| format!("Migration {} version: {}", version, error))?;
            if current >= *version {
                continue;
            }
            transaction
                .execute_batch(sql)
                .map_err(|error| format!("Migration {}: {}", version, error))?;
            transaction
                .execute_batch(&format!("PRAGMA user_version = {}", version))
                .map_err(|error| format!("Migration {} stamp: {}", version, error))?;
            transaction
                .commit()
                .map_err(|error| format!("Migration {} commit: {}", version, error))?;
            applied.push(*version);
        }
        if applied.contains(&2) {
            self.refresh_project_remotes();
        }
        Ok(applied)
    }
}
