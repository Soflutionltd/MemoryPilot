//! Memory rows: add (with dedup), update, delete, get, list, bulk import, v1 migration.

use super::*;

/// Who adds a memory, which decides what a merge into a near-duplicate
/// keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddMode {
    /// Asked by the agent or the user: the kind and the expiry given win
    /// (no expiry given removes the merged memory's one).
    Explicit,
    /// Written by MemoryPilot itself (distillation, compaction, imports):
    /// the merged memory keeps its kind, and its expiry unless one is given.
    Automatic,
}

/// A memory to add.
#[derive(Clone, Copy)]
pub struct NewMemory<'a> {
    pub content: &'a str,
    pub kind: &'a str,
    pub project: Option<&'a str>,
    pub tags: &'a [String],
    pub source: &'a str,
    pub importance: i32,
    pub expires_at: Option<&'a str>,
    pub metadata: Option<&'a serde_json::Value>,
    pub scope: &'a MemoryScope,
}

/// The fields of a memory to rewrite; `None` leaves a field as it is.
/// `expires_at`: `Some(None)` removes the expiry, `Some(Some(date))` sets it.
#[derive(Clone, Copy, Default)]
pub struct MemoryEdit<'a> {
    pub content: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub tags: Option<&'a [String]>,
    pub importance: Option<i32>,
    pub expires_at: Option<Option<&'a str>>,
    pub metadata: Option<&'a serde_json::Value>,
}

impl Database {
    // ─── DEDUP ────────────────────────────────────────

    /// Normalize text for comparison: lowercase, collapse whitespace, strip punctuation.
    pub(super) fn normalize(text: &str) -> String {
        text.to_lowercase()
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == ' ' {
                    c
                } else {
                    ' '
                }
            })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Jaccard similarity between two normalized strings (word-level).
    pub(super) fn similarity(a: &str, b: &str) -> f64 {
        let a_words: std::collections::HashSet<&str> = a.split_whitespace().collect();
        let b_words: std::collections::HashSet<&str> = b.split_whitespace().collect();
        if a_words.is_empty() && b_words.is_empty() {
            return 1.0;
        }
        let intersection = a_words.intersection(&b_words).count() as f64;
        let union = a_words.union(&b_words).count() as f64;
        if union == 0.0 {
            0.0
        } else {
            intersection / union
        }
    }

    // ─── CRUD ────────────────────────────────────────

    /// Add memory with dedup check. Returns (memory, was_merged). A merge
    /// keeps the kind and expiry of the memory merged into (automatic
    /// writes: distillation, compaction); see [`Self::add_explicit_memory`].
    pub fn add_memory(&self, memory: &NewMemory) -> Result<(Memory, bool), String> {
        self.add_memory_with_id(None, memory)
    }

    /// An add whose kind the caller chose: a merge takes the kind and the
    /// expiry it gives.
    pub fn add_explicit_memory(&self, memory: &NewMemory) -> Result<(Memory, bool), String> {
        self.add_memory_in(None, memory, AddMode::Explicit)
    }

    /// Same as [`Self::add_memory`] but lets the caller pin the row's
    /// primary key. Used by benchmarks (and only by benchmarks) so that
    /// the memory id is reproducible across runs — without it, the
    /// random UUID drives the deterministic id-based tie-break we now
    /// apply in `search`, which produced visible run-to-run variance
    /// on `--benchmark-fr`.
    pub fn add_memory_with_id(&self, explicit_id: Option<&str>, memory: &NewMemory) -> Result<(Memory, bool), String> {
        self.add_memory_in(explicit_id, memory, AddMode::Automatic)
    }

    fn maintain_after_add(&self) -> Result<usize, String> {
        if super::explicit_maintenance() {
            return self.atomically(|| self.expire_credentials());
        }
        self.cleanup_expired()
    }

    fn expire_credentials(&self) -> Result<usize, String> {
        // Expiring a temporary credential remains mandatory. Never purge the
        // archive or other memories as a side effect of an unrelated add.
        let mut query = self.conn.prepare(
            "SELECT id FROM memories WHERE kind='credential' AND julianday(expires_at) < julianday('now')"
        ).map_err(|error| error.to_string())?;
        let ids = query.query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?
            .collect::<Result<Vec<_>, _>>().map_err(|error| error.to_string())?;
        drop(query);
        if ids.is_empty() { Ok(0) } else { self.remove_memories(&ids) }
    }

    fn add_memory_in(&self, explicit_id: Option<&str>, memory: &NewMemory, mode: AddMode) -> Result<(Memory, bool), String> {
        let NewMemory { content, kind, project, tags, source, importance, expires_at, metadata, scope } = *memory;
        // Expired memories are archived on a write, never on a read.
        if let Err(error) = self.maintain_after_add() {
            eprintln!("[MemoryPilot] Expired memories not archived: {}", error);
        }
        let outcome = add_memory_to(
            self, explicit_id, content, kind, project, tags, source, importance, expires_at, metadata, scope, mode,
        )?;
        let memory = self.after_write(&outcome)?;
        if !outcome.merged {
            // Auto-compaction: trigger GC when memory count exceeds threshold
            self.maybe_auto_compact();
        }
        Ok((memory, outcome.merged))
    }

    /// What the local store schedules after a write: the embedding of new
    /// content, and sealing a credential now (the server runs for days, a
    /// credential must not wait for a restart in clear). Returns the memory
    /// as stored, sealing included.
    fn after_write(&self, outcome: &WriteOutcome) -> Result<Memory, String> {
        let memory = &outcome.memory;
        // A credential is sealed by the store before it is written: embed what
        // was stored (the masked label), never the secret.
        let stored_content = if memory.kind == "credential" {
            self.stored_content(&memory.id)?
        } else {
            memory.content.clone()
        };
        if outcome.content_changed {
            queue_embedding_job(
                &memory.id,
                &stored_content,
                &Self::embedding_input(&memory.kind, memory.project.as_deref(), &memory.created_at, &stored_content),
            );
        }
        if memory.kind == "credential" {
            // Rows written by older versions, or with the vault off then on.
            self.seal_credentials()?;
            return self
                .get_memory(&memory.id)?
                .ok_or_else(|| format!("Memory {} vanished while being sealed", memory.id));
        }
        Ok(memory.clone())
    }

    /// Trigger auto-compaction if memory count exceeds threshold.
    /// Debounced: runs max once per 5 minutes.
    pub(super) fn maybe_auto_compact(&self) {
        compaction::maybe_auto_compact(self);
    }

    /// Rewrites the fields `edit` gives (see [`MemoryEdit`]).
    pub fn update_memory_full(&self, id: &str, edit: &MemoryEdit) -> Result<Option<Memory>, String> {
        let MemoryEdit { content, kind, tags, importance, expires_at, metadata } = *edit;
        let Some(outcome) = update_memory_in(self, id, content, kind, tags, importance, expires_at, metadata)? else {
            return Ok(None);
        };
        Ok(Some(self.after_write(&outcome)?))
    }

    pub fn delete_memory(&self, id: &str) -> Result<bool, String> {
        self.atomically(|| {
            if !self.reversible_only()? {
                return self.remove_memory(id);
            }
            let Some(memory) = self.get_memory(id)? else { return Ok(false); };
            if memory.kind == "credential" {
                return Err("Permanent deletion is disabled.".into());
            }
            self.archive_and_delete(id, "manual_delete", None)
        })
    }

    /// Re-read the preference and the row inside the write transaction.
    pub fn replace_unlocked_text(&self, id: &str, content: &str) -> Result<Memory, String> {
        self.atomically(|| {
            if self.get_config("protection.replace").as_deref() != Some("off") {
                return Err("Text replacement needs authentication.".into());
            }
            let memory = self.get_memory(id)?.ok_or("Memory not found")?;
            if memory.requires_strict_protection() {
                return Err("This memory requires authentication.".into());
            }
            let edited = self.update_memory_full(id, &MemoryEdit { content: Some(content), ..Default::default() })?
                .ok_or("Memory not found")?;
            if edited.kind == "credential" {
                return Err("Changing the credential status requires authentication.".into());
            }
            Ok(edited)
        })
    }

    pub fn undo_policy(&self) -> Result<&'static str, String> {
        match self.protection_value("correction")?.as_deref() {
            None | Some("allow") => Ok("allow"),
            Some("ask") if self.reversible_only()? => Ok("allow"),
            Some("ask") => Ok("ask"),
            _ => Ok("deny"),
        }
    }

    /// Recheck policy and revision in the same SQLite snapshot as the archive.
    pub fn undo_recent_add(&self, id: &str, revision: &str, mode: &str) -> Result<(), String> {
        self.atomically(|| {
            if !matches!(mode, "ask" | "allow") || self.undo_policy()? != mode {
                return Err("Correction policy changed. Try again.".into());
            }
            let memory = self.get_memory(id)?.ok_or("Memory not found")?;
            if memory.updated_at != revision || memory.requires_strict_protection()
            {
                return Err("Changed, pinned or sensitive memories cannot be undone.".into());
            }
            if mode == "allow" { self.charge_removal()?; }
            if !self.archive_and_delete(id, "manual_delete", None)? {
                return Err("Could not archive this memory".into());
            }
            Ok(())
        })
    }

    /// Removes a memory that compaction folded into a summary, after copying
    /// the full row (sealed content and ciphertext included) into
    /// `memories_archive`: compaction never loses an original. Restore it
    /// with [`Self::restore_archived`].
    pub fn archive_and_delete(&self, id: &str, reason: &str, replaced_by: Option<&str>) -> Result<bool, String> {
        let copied = self
            .conn
            .execute(
                "INSERT OR REPLACE INTO memories_archive
                 (id,content,kind,project,tags,source,importance,expires_at,metadata,created_at,updated_at,archived_at,reason,replaced_by)
                 SELECT id,content,kind,project,tags,source,importance,expires_at,metadata,created_at,updated_at,?2,?3,?4
                 FROM memories WHERE id=?1",
                params![id, Utc::now().to_rfc3339(), reason, replaced_by],
            )
            .map_err(|e| format!("Archive: {}", e))?;
        if copied == 0 {
            return Ok(false);
        }
        self.remove_memory(id)
    }

    /// Archived originals, newest first (optionally those folded into `replaced_by`).
    pub fn list_archived(&self, replaced_by: Option<&str>, limit: usize) -> Result<Vec<serde_json::Value>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, content, kind, project, archived_at, reason, replaced_by FROM memories_archive
                 WHERE (?1 IS NULL OR replaced_by = ?1) ORDER BY archived_at DESC LIMIT ?2",
            )
            .map_err(|e| format!("Archive list: {}", e))?;
        let rows = stmt
            .query_map(params![replaced_by, limit as i64], |r| {
                let kind: String = r.get(2)?;
                let content: String = r.get(1)?;
                Ok(serde_json::json!({
                    "id": r.get::<_, String>(0)?,
                    "content": vault::read_content(&kind, content, None),
                    "kind": kind,
                    "project": r.get::<_, Option<String>>(3)?,
                    "archived_at": r.get::<_, String>(4)?,
                    "reason": r.get::<_, String>(5)?,
                    "replaced_by": r.get::<_, Option<String>>(6)?,
                }))
            })
            .map_err(|e| format!("Archive list: {}", e))?;
        Ok(rows.flatten().collect())
    }

    /// Puts an archived original back among the memories, as it was, save
    /// an expiry already past: restored, the memory would leave again at
    /// the next cleanup.
    pub fn restore_archived(&self, id: &str) -> Result<Option<Memory>, String> {
        let row = self.conn.query_row(
            "SELECT content,kind,project,tags,source,importance,metadata,created_at,expires_at FROM memories_archive WHERE id=?1",
            params![id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i32>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, Option<String>>(8)?,
                ))
            },
        );
        let Ok((content, kind, project, tags, source, importance, metadata, created_at, expires_at)) = row else {
            return Ok(None);
        };
        let mut memory = Memory {
            id: id.to_string(),
            content: content.clone(),
            kind,
            project,
            tags: serde_json::from_str(&tags).unwrap_or_default(),
            source,
            importance,
            expires_at,
            created_at,
            updated_at: Utc::now().to_rfc3339(),
            metadata: metadata.and_then(|m| serde_json::from_str(&m).ok()),
            last_accessed_at: None,
            access_count: 0,
        };
        if is_expired(&memory, Utc::now()) {
            memory.expires_at = None;
        }
        self.insert_memory(&memory, &content_hash(&content))?;
        report_link_failure(rebuild_memory_links(self, &memory), &memory.id);
        self.conn
            .execute("DELETE FROM memories_archive WHERE id=?1", params![id])
            .map_err(|e| format!("Archive restore: {}", e))?;
        let outcome = WriteOutcome { memory, merged: false, content_changed: true };
        self.after_write(&outcome).map(Some)
    }

    pub fn get_memory(&self, id: &str) -> Result<Option<Memory>, String> {
        self.fetch_memory(id)
    }

    /// [`get_memory`](Self::get_memory), also accepting the short id a
    /// compact recall shows on a cut line (at least 6 characters, unique).
    pub fn get_memory_by_id_or_prefix(&self, id: &str) -> Result<Option<Memory>, String> {
        if let Some(memory) = self.fetch_memory(id)? {
            return Ok(Some(memory));
        }
        let is_prefix = (6..36).contains(&id.len())
            && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
        if !is_prefix {
            return Ok(None);
        }
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM memories WHERE id LIKE ?1 || '%' LIMIT 2")
            .map_err(|e| format!("Prepare: {}", e))?;
        let matches: Vec<String> = stmt
            .query_map(params![id], |row| row.get(0))
            .map_err(|e| format!("Query: {}", e))?
            .flatten()
            .collect();
        match matches.as_slice() {
            [full] => self.fetch_memory(full),
            [] => Ok(None),
            _ => Err(format!("Ambiguous id prefix: {}", id)),
        }
    }

    // ─── BULK ADD ─────────────────────────────────────

    /// Add multiple memories in one call, with dedup per item. Returns (added, merged, skipped).
    pub fn add_memories_bulk(
        &self,
        items: &[BulkItem],
    ) -> Result<(Vec<Memory>, usize, usize), String> {
        self.add_memories_bulk_in(items, |_| AddMode::Automatic)
    }

    /// [`Self::add_memories_bulk`] with a mode per item: only an item whose
    /// kind the caller chose is explicit.
    pub fn add_memories_bulk_by_mode(
        &self,
        items: &[BulkItem],
        modes: &[AddMode],
    ) -> Result<(Vec<Memory>, usize, usize), String> {
        if items.len() != modes.len() {
            return Err(format!("{} memories for {} add modes", items.len(), modes.len()));
        }
        self.add_memories_bulk_in(items, |index| modes[index])
    }

    /// [`Self::add_memories_bulk`] for items the agent asked for: a merge
    /// takes their kind and expiry, as [`Self::add_explicit_memory`].
    pub fn add_explicit_memories_bulk(
        &self,
        items: &[BulkItem],
    ) -> Result<(Vec<Memory>, usize, usize), String> {
        self.add_memories_bulk_in(items, |_| AddMode::Explicit)
    }

    fn add_memories_bulk_in(
        &self,
        items: &[BulkItem],
        mode_of: impl Fn(usize) -> AddMode,
    ) -> Result<(Vec<Memory>, usize, usize), String> {
        let mut added: Vec<Memory> = Vec::new();
        let mut merged = 0usize;
        let mut skipped = 0usize;
        for (index, item) in items.iter().enumerate() {
            if item.content.trim().is_empty() {
                skipped += 1;
                continue;
            }
            let tags: Vec<String> = item.tags.clone().unwrap_or_default();
            let imp = item.importance.unwrap_or(3);
            let exp = item.expires_at.as_deref();
            match self.add_memory_in(None, &crate::db::NewMemory { content: &item.content, kind: &item.kind, project: item.project.as_deref(), tags: &tags, source: &item.source, importance: imp, expires_at: exp, metadata: item.metadata.as_ref(), scope: &item.scope() }, mode_of(index)) {
                Ok((mem, was_merged)) => {
                    if was_merged {
                        merged += 1;
                    } else {
                        added.push(mem);
                    }
                }
                Err(_) => {
                    skipped += 1;
                }
            }
        }
        Ok((added, merged, skipped))
    }

    // ─── LIST ─────────────────────────────────────────

    pub fn list_memories(
        &self,
        project: Option<&str>,
        kind: Option<&str>,
        exclude_kind: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<Memory>, i64), String> {
        let canonical_project = Self::canonical_project(project);
        self.list_memory_rows(canonical_project.as_deref(), kind, exclude_kind, limit, offset)
    }

    // ─── IMPORT / MIGRATE ─────────────────────────────

    pub fn import_batch(
        &self,
        memories: &[ImportRow],
    ) -> Result<usize, String> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("Tx: {}", e))?;
        let mut count = 0;
        let mut without_vector: Vec<(String, String)> = Vec::new();
        for (content, kind, project, tags, source) in memories {
            // As any other write: a value is masked, and a text whose value
            // cannot be masked is left to the vault (sealed at next start).
            let cleaned = if kind == "credential" { None } else { Some(vault::without_secret_values(content)) };
            let kind: &str = if matches!(cleaned, Some(None)) { "credential" } else { kind };
            let content: &str = match &cleaned {
                Some(Some(text)) => text,
                _ => content,
            };
            let exists: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM memories WHERE content=?1)",
                    params![content],
                    |r| r.get(0),
                )
                .unwrap_or(false);
            if exists {
                continue;
            }
            let canonical_project = project.as_deref().and_then(Self::canonical_project_name);
            let id = Uuid::new_v4().to_string();
            let now = Utc::now().to_rfc3339();
            let tags_json = serde_json::to_string(tags).unwrap_or_else(|_| "[]".into());
            // Without the model the memory is imported all the same, and
            // handed to the background worker once the import is written.
            let emb_blob = crate::embedding::embed_text(content).ok().map(|emb| crate::embedding::vec_to_blob(&emb));
            if emb_blob.is_none() {
                without_vector.push((id.clone(), content.to_string()));
            }
            tx.execute(
                "INSERT INTO memories (id,content,kind,project,tags,source,importance,embedding,created_at,updated_at,access_count) VALUES (?1,?2,?3,?4,?5,?6,3,?7,?8,?9,0)",
                params![id, content, kind, canonical_project.as_deref(), tags_json, source, emb_blob, now, now],
            ).map_err(|e| format!("Import: {}", e))?;
            let rowid = tx.last_insert_rowid();
            let fts_content = Self::fts_index_content(content);
            tx.execute(
                "INSERT INTO memories_fts (rowid,content,tags,kind,project) VALUES (?1,?2,?3,?4,?5)",
                params![rowid, fts_content, tags_json, kind, canonical_project.as_deref().unwrap_or("")],
            ).map_err(|e| format!("FTS: {}", e))?;
            if let Some(p) = canonical_project.as_deref() {
                let _ = tx.execute(
                    "INSERT OR IGNORE INTO projects (name,path,created_at) VALUES (?1,'',?2)",
                    params![p, now],
                );
            }
            count += 1;
        }
        tx.commit().map_err(|e| format!("Commit: {}", e))?;
        for (id, content) in &without_vector {
            queue_embedding_job(id, content, content);
        }
        Ok(count)
    }

    pub fn migrate_from_v1(&self) -> Result<usize, String> {
        // v1 files: at the root before --migrate-layout, in archive/v1 after.
        let root = crate::layout::root().ok_or("No home")?;
        let v1_dir = if root.join("global.json").exists() { root } else { crate::layout::dir_in(&root, crate::layout::Area::Archive).join("v1") };
        let mut batch: Vec<ImportRow> = Vec::new();

        // Load global.json
        let global_path = v1_dir.join("global.json");
        if global_path.exists() {
            if let Ok(content) = std::fs::read_to_string(&global_path) {
                if let Ok(store) = serde_json::from_str::<serde_json::Value>(&content) {
                    if let Some(memories) = store.get("memories").and_then(|v| v.as_array()) {
                        for m in memories {
                            parse_v1_memory(m, None, &mut batch);
                        }
                    }
                }
            }
        }
        // Load projects/*.json
        let projects_dir = v1_dir.join("projects");
        if projects_dir.exists() {
            if let Ok(entries) = std::fs::read_dir(&projects_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("json") {
                        continue;
                    }
                    let proj_name = path
                        .file_stem()
                        .and_then(|n| n.to_str())
                        .unwrap_or("unknown")
                        .to_string();
                    if let Ok(content) = std::fs::read_to_string(&path) {
                        if let Ok(store) = serde_json::from_str::<serde_json::Value>(&content) {
                            if let Some(memories) = store.get("memories").and_then(|v| v.as_array())
                            {
                                for m in memories {
                                    parse_v1_memory(m, Some(proj_name.clone()), &mut batch);
                                }
                            }
                        }
                    }
                }
            }
        }
        self.import_batch(&batch)
    }
}

/// What a write did, so the store's owner can schedule what follows it
/// (embedding, vault sealing, compaction).
#[derive(Debug, Clone)]
pub struct WriteOutcome {
    pub memory: Memory,
    /// Folded into an existing near-duplicate instead of inserted.
    pub merged: bool,
    /// The stored content changed: its embedding must be computed again.
    pub content_changed: bool,
}

/// A near-duplicate in the same project: same content hash, or a Jaccard
/// match among the 200 most recent memories.
fn find_duplicate<S: MemoryStore + ?Sized>(
    store: &S,
    content: &str,
    project: Option<&str>,
) -> Result<Option<Memory>, String> {
    // An expired memory is gone for the reader: a new add is not merged
    // into it (it would inherit its expiry and be removed with it). Nor
    // into a superseded one, which every search leaves out.
    let now = Utc::now();
    let takes_an_add = |mem: &Memory| !is_expired(mem, now) && !super::supersede::is_superseded(&mem.tags);
    if let Some(mem) = store.find_by_content_hash(&content_hash(content), project)?.filter(|mem| takes_an_add(mem)) {
        return Ok(Some(mem));
    }
    let norm = Database::normalize(content);
    for mem in store.recent_memories(project, 200)? {
        if !takes_an_add(&mem) {
            continue;
        }
        let mem_norm = Database::normalize(&mem.content);
        if Database::similarity(&norm, &mem_norm) >= DEDUP_THRESHOLD {
            return Ok(Some(mem));
        }
    }
    Ok(None)
}

/// How many replaced texts a memory keeps in `metadata.previous_versions`.
const MAX_PREVIOUS_VERSIONS: usize = 5;

/// `metadata` with the existing text appended to `previous_versions` (newest last).
fn with_previous_version(metadata: Option<serde_json::Value>, existing: &Memory) -> serde_json::Value {
    let mut meta = match metadata {
        Some(value @ serde_json::Value::Object(_)) => value,
        Some(other) => serde_json::json!({ "previous_metadata": other }),
        None => serde_json::json!({}),
    };
    let mut versions = meta
        .get("previous_versions")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    versions.push(serde_json::json!({ "content": existing.content, "until": Utc::now().to_rfc3339() }));
    let excess = versions.len().saturating_sub(MAX_PREVIOUS_VERSIONS);
    versions.drain(..excess);
    meta["previous_versions"] = serde_json::Value::Array(versions);
    meta
}

/// Whether the memory's expiry is past at `now`. A stored expiry that
/// does not parse (written before expiries were checked) does not expire,
/// as in the SQL filters.
pub(super) fn is_expired(memory: &Memory, now: chrono::DateTime<Utc>) -> bool {
    let Some(expires_at) = memory.expires_at.as_deref() else {
        return false;
    };
    let at = chrono::DateTime::parse_from_rfc3339(expires_at)
        .map(|at| at.with_timezone(&Utc))
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(expires_at, "%Y-%m-%d %H:%M:%S").map(|at| at.and_utc()))
        .or_else(|_| chrono::NaiveDate::parse_from_str(expires_at, "%Y-%m-%d").map(|day| day.and_time(chrono::NaiveTime::MIN).and_utc()));
    at.is_ok_and(|at| at <= now)
}

/// An expiry as stored: RFC 3339 in UTC (`2026-12-31T00:00:00Z`). Takes
/// an RFC 3339 date-time, kept as given when it is already in UTC, or a
/// date (`2026-12-31`, midnight UTC); anything else is refused. Expiries
/// were stored as typed and compared as text, so another offset or a space
/// for the `T` expired a memory at the wrong time.
pub fn normalize_expiry(input: &str) -> Result<String, String> {
    let text = input.trim();
    let at = match chrono::DateTime::parse_from_rfc3339(text) {
        Ok(at) if at.offset().local_minus_utc() == 0 => return Ok(text.to_string()),
        Ok(at) => at.with_timezone(&Utc),
        Err(_) => chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
            .map(|day| day.and_time(chrono::NaiveTime::MIN).and_utc())
            .map_err(|_| {
                format!(
                    "Invalid expires_at '{}': give an RFC 3339 date-time (2026-12-31T18:00:00Z) or a date (2026-12-31)",
                    input
                )
            })?,
    };
    Ok(at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true))
}

/// Links are derived data: a failure leaves the memory stored, unlinked
/// until its next write, and is printed.
fn report_link_failure(rebuilt: Result<(), String>, memory_id: &str) {
    if let Err(error) = rebuilt {
        eprintln!("[MemoryPilot] Links of memory {} not rebuilt: {}", memory_id, error);
    }
}

/// Adds a memory to any store: a secret value forces the credential kind,
/// a near-duplicate is merged into instead (latest content unless it is the
/// same statement, highest importance, union of tags), a new memory gets its project, entities and
/// links. Embedding and sealing are left to the caller ([`WriteOutcome`]).
#[allow(clippy::too_many_arguments)]
pub fn add_memory_to<S: MemoryStore + GraphStore + ?Sized>(
    store: &S,
    explicit_id: Option<&str>,
    content: &str,
    kind: &str,
    project: Option<&str>,
    tags: &[String],
    source: &str,
    importance: i32,
    expires_at: Option<&str>,
    metadata: Option<&serde_json::Value>,
    scope: &MemoryScope,
    mode: AddMode,
) -> Result<WriteOutcome, String> {
    // A note that holds a secret value keeps its kind and stays findable:
    // the value alone is masked and not kept. Only a value that cannot be
    // masked still sends the whole text to the vault.
    let cleaned = if kind == "credential" { None } else { Some(vault::without_secret_values(content)) };
    let forced_credential = matches!(cleaned, Some(None));
    let content: &str = match &cleaned {
        Some(Some(text)) => text,
        _ => content,
    };
    let kind = if forced_credential { "credential" } else { kind };
    let expires_owned = expires_at.map(normalize_expiry).transpose()?;
    let expires_at = expires_owned.as_deref();
    let canonical_project = Database::canonical_project(project);
    let mut scoped_metadata = Database::apply_scope_to_metadata(metadata, scope);
    // A ciphertext is written by the vault only: one sent by a caller would
    // pass a text in clear for a sealed credential.
    if let Some(object) = scoped_metadata.as_mut().and_then(|meta| meta.as_object_mut()) {
        object.remove("enc");
        object.remove("sealed");
        // reveal_secret reads an `op://` location: only the 1Password migration writes one.
        if object.get("location").and_then(|v| v.as_str()).is_some_and(|l| l.trim_start().starts_with("op://")) {
            object.remove("location");
        }
    }
    if let Some(existing) = find_duplicate(store, content, canonical_project.as_deref())? {
        if super::explicit_maintenance() {
            // A caller cannot turn an ordinary add into an overwrite, unpin,
            // metadata replacement or expiry change through deduplication.
            if content != existing.content {
                return Err(format!("Similar memory {} exists. Use update_memory with local authentication.", existing.id));
            }
            return Ok(WriteOutcome { memory: existing, merged: true, content_changed: false });
        }
        // Merge. The new text replaces the old one unless it is the same
        // statement (same words in the same order, case and punctuation
        // aside): a near-duplicate that changes a figure, a date or a name
        // ("30 jours" -> "60 jours") or drops a word ("n'est pas activée" ->
        // "est activée") is a correction, and the latest statement wins. The
        // replaced text is kept in `metadata.previous_versions`, so nothing
        // is lost.
        // A credential is read masked: keeping it means not rewriting it.
        let same_statement = Database::normalize(content) == Database::normalize(&existing.content);
        let replaces = existing.kind != "credential" && content != existing.content && !same_statement;
        let new_content = if replaces {
            Some(content)
        } else if existing.kind == "credential" {
            None
        } else {
            Some(existing.content.as_str())
        };
        let new_importance = importance.max(existing.importance);
        let mut merged_tags: Vec<String> = existing.tags.clone();
        for t in tags {
            if !merged_tags.contains(t) {
                merged_tags.push(t.clone());
            }
        }
        let mut merged_metadata = Database::merge_metadata(existing.metadata.as_ref(), scoped_metadata.as_ref());
        if replaces {
            merged_metadata = Some(with_previous_version(merged_metadata, &existing));
        }
        // An explicit add says what the memory is and how long it lives:
        // its kind and expiry (none included) win over the merged one's. An
        // automatic one keeps them (an expiry it gives still applies). A
        // credential stays one, its value is never turned back into text.
        let (merged_kind, merged_expiry) = match mode {
            AddMode::Explicit if existing.kind != "credential" => (Some(kind), Some(expires_at)),
            AddMode::Explicit => (None, Some(expires_at)),
            AddMode::Automatic => (forced_credential.then_some("credential"), expires_at.map(Some)),
        };
        let updated = update_memory_in(
            store,
            &existing.id,
            new_content,
            merged_kind,
            Some(&merged_tags),
            Some(new_importance),
            merged_expiry,
            merged_metadata.as_ref(),
        )?;
        return Ok(match updated {
            Some(outcome) => WriteOutcome { merged: true, ..outcome },
            None => WriteOutcome { memory: existing, merged: true, content_changed: false },
        });
    }

    let id = explicit_id
        .map(|value| value.to_string())
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let now = Utc::now().to_rfc3339();
    let mem = Memory {
        id,
        content: content.into(),
        kind: kind.into(),
        project: canonical_project,
        tags: tags.to_vec(),
        source: source.into(),
        importance: importance.clamp(1, 5),
        expires_at: expires_at.map(String::from),
        created_at: now.clone(),
        updated_at: now,
        metadata: scoped_metadata,
        last_accessed_at: None,
        access_count: 0,
    };
    store.insert_memory(&mem, &content_hash(content))?;
    if let Some(proj) = mem.project.as_deref() {
        if let Err(error) = store.ensure_project(proj) {
            eprintln!("[MemoryPilot] Project {} not registered: {}", proj, error);
        }
    }
    report_link_failure(rebuild_memory_links(store, &mem), &mem.id);
    Ok(WriteOutcome { memory: mem, merged: false, content_changed: true })
}

/// Rewrites the given fields of a memory in any store, guarding a
/// credential's secret against its masked copy; `None` when the memory
/// does not exist. `expires_at`: `None` keeps the expiry, `Some(None)`
/// removes it. Embedding and sealing are left to the caller.
#[allow(clippy::too_many_arguments)]
pub fn update_memory_in<S: MemoryStore + GraphStore + ?Sized>(
    store: &S,
    id: &str,
    content: Option<&str>,
    kind: Option<&str>,
    tags: Option<&[String]>,
    importance: Option<i32>,
    expires_at: Option<Option<&str>>,
    metadata: Option<&serde_json::Value>,
) -> Result<Option<WriteOutcome>, String> {
    let mut existing = match store.fetch_memory(id)? {
        Some(m) => m,
        None => return Ok(None),
    };
    if existing.kind == "credential" {
        // Reads are masked: work on what is stored, never on the masked copy.
        existing.content = store.stored_content(id)?;
    }
    let sealed = existing.kind == "credential" && existing.content.starts_with(vault::SEAL_PREFIX);
    if let (Some(text), true) = (content, existing.kind == "credential") {
        let masked = text.contains("••••");
        // Sealed: a 🔒 label edit keeps the ciphertext. Not sealed: the stored text is the secret.
        if sealed && masked && text.starts_with(vault::SEAL_PREFIX) && !vault::label_is_masked(text) {
            return Err(format!(
                "Memory {} is a sealed credential and this label mixes its mask (••••) with a value in clear: send the full text with the real values to change the secret, or a label without values.",
                id
            ));
        }
        let loses_secret = if sealed {
            masked && !text.starts_with(vault::SEAL_PREFIX)
        } else {
            masked || text.starts_with(vault::SEAL_PREFIX)
        };
        if loses_secret {
            return Err(format!(
                "Memory {} is a credential and this text is its masked copy (••••): saving it would replace the secret with the mask. Send the full text with the real values{}.",
                id,
                if sealed { ", or keep the 🔒 prefix to edit the label only" } else { "" }
            ));
        }
    }
    let now = Utc::now().to_rfc3339();
    let requested_kind = kind.unwrap_or(&existing.kind);
    if existing.kind == "credential" && requested_kind != "credential" && content.is_none() {
        // Reads would then return the value: that is a reveal without confirmation.
        return Err(format!(
            "Memory {} is a credential: changing its kind alone would expose its value. Send the new text with it (reveal_secret first if needed, the user confirms).",
            id
        ));
    }
    let new_content = content.unwrap_or(existing.content.as_str());
    // As at creation: the value is masked, the memory keeps its kind.
    let cleaned = if requested_kind == "credential" { None } else { Some(vault::without_secret_values(new_content)) };
    let new_kind = if matches!(cleaned, Some(None)) { "credential" } else { requested_kind };
    let new_content: &str = match &cleaned {
        Some(Some(text)) => text,
        _ => new_content,
    };
    let new_tags = tags
        .map(|t| t.to_vec())
        .unwrap_or_else(|| existing.tags.clone());
    let new_imp = importance.unwrap_or(existing.importance).clamp(1, 5);
    let new_exp = match expires_at {
        Some(requested) => requested.map(normalize_expiry).transpose()?,
        None => existing.expires_at.clone(),
    };
    let mut new_metadata = metadata.cloned().or_else(|| existing.metadata.clone());
    if super::explicit_maintenance() && existing.kind != "credential"
        && new_kind != "credential" && new_content != existing.content
    {
        new_metadata = Some(with_previous_version(new_metadata, &existing));
    }
    if new_kind == "credential" && metadata.is_some() {
        // Replacing the metadata must not drop the ciphertext of the secret.
        if let Some(old) = existing.metadata.as_ref().and_then(|m| m.as_object()) {
            let target = new_metadata.get_or_insert_with(|| serde_json::json!({}));
            if !target.is_object() {
                *target = serde_json::json!({ "previous_metadata": target.clone() });
            }
            if let Some(object) = target.as_object_mut() {
                for key in ["enc", "sealed"] {
                    if let Some(value) = old.get(key) {
                        object.insert(key.into(), value.clone());
                    }
                }
            }
        }
    }
    if new_kind != "credential" {
        // No longer a credential: drop the ciphertext of the old secret.
        if let Some(object) = new_metadata.as_mut().and_then(|m| m.as_object_mut()) {
            object.remove("enc");
            object.remove("sealed");
        }
    }
    // Leaving the vault swaps the stored masked label for the clear text: hash and embedding must follow.
    let leaves_vault = existing.kind == "credential" && new_kind != "credential";
    // Also true with no new text: an older note that held a value in clear is masked on any update.
    let content_changed = new_content != existing.content || leaves_vault;

    let mem = Memory {
        id: id.into(),
        content: new_content.into(),
        kind: new_kind.into(),
        project: existing.project,
        tags: new_tags,
        source: existing.source,
        importance: new_imp,
        expires_at: new_exp,
        created_at: existing.created_at,
        updated_at: now,
        metadata: new_metadata,
        last_accessed_at: existing.last_accessed_at,
        access_count: existing.access_count,
    };
    store.write_memory(&mem, &content_hash(&mem.content), content_changed)?;
    report_link_failure(rebuild_memory_links(store, &mem), &mem.id);
    Ok(Some(WriteOutcome { memory: mem, merged: false, content_changed }))
}
