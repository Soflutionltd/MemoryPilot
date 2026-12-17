//! Maintenance: expiry, GC, capsules, bulk delete, health and dedupe reports, embedding backfill, stats and config.

use super::*;

#[cfg(test)]
#[path = "ann_recovery_tests.rs"]
mod ann_recovery_tests;

/// How long a memory the lifecycle removed (expired, bulk-deleted) stays in
/// the archive, where `restore_archived` can bring it back.
pub(super) const REMOVED_ARCHIVE_RETENTION_DAYS: i64 = 90;

struct BackfillJob {
    id: String,
    content: String,
    kind: String,
    project: Option<String>,
    created_at: String,
    previous: Option<Vec<u8>>,
    embed_text: String,
}

impl Database {
    pub(super) fn hygiene_report(&self) -> Result<crate::gc::HygieneReport, String> {
        let stale_threshold = (Utc::now() - chrono::Duration::days(30)).to_rfc3339();
        Ok(crate::gc::HygieneReport {
            projects_missing_path: self.count_rows("SELECT COUNT(*) FROM projects WHERE trim(path) = ''", [])?,
            memory_project_mismatches: self.count_rows("SELECT COUNT(*) FROM memories m WHERE m.project IS NOT NULL AND NOT EXISTS (SELECT 1 FROM projects p WHERE p.name = m.project)", [])?,
            never_accessed_memories: self.count_rows("SELECT COUNT(*) FROM memories WHERE access_count = 0", [])?,
            stale_low_value_memories: self.count_rows("SELECT COUNT(*) FROM memories WHERE importance <= 2 AND access_count = 0 AND updated_at < ?1", params![stale_threshold])?,
            orphan_entities: self.count_rows("SELECT COUNT(*) FROM memory_entities WHERE memory_id NOT IN (SELECT id FROM memories)", [])?,
            orphan_links: self.count_rows("SELECT COUNT(*) FROM memory_links WHERE source_id NOT IN (SELECT id FROM memories) OR target_id NOT IN (SELECT id FROM memories)", [])?,
            credential_memories: self.count_rows("SELECT COUNT(*) FROM memories WHERE kind = 'credential'", [])?,
            global_memories: self.count_rows("SELECT COUNT(*) FROM memories WHERE project IS NULL", [])?,
        })
    }

    /// `(key, count)` rows of a `GROUP BY` query; a failing row is an error.
    fn counts<K: rusqlite::types::FromSql>(&self, sql: &str) -> Result<Vec<(K, i64)>, String> {
        let failed = |e: rusqlite::Error| format!("Counts: {}", e);
        let mut stmt = self.conn.prepare(sql).map_err(failed)?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, K>(0)?, r.get::<_, i64>(1)?))).map_err(failed)?;
        rows.collect::<Result<_, _>>().map_err(failed)
    }

    fn count_rows<P: rusqlite::Params>(&self, sql: &str, params: P) -> Result<usize, String> {
        let count: i64 = self.conn
            .query_row(sql, params, |row| row.get(0))
            .map_err(|error| format!("Maintenance count: {error}"))?;
        usize::try_from(count).map_err(|_| format!("Invalid maintenance count: {count}"))
    }

    fn database_size(&self) -> Result<u64, String> {
        let Some(path) = self.conn.path().filter(|path| !path.is_empty()) else {
            return Ok(0); // In-memory database.
        };
        std::fs::metadata(path).map(|metadata| metadata.len()).map_err(|error| format!("Database size: {error}"))
    }

    // ─── TTL / EXPIRATION ─────────────────────────────

    pub fn cleanup_expired(&self) -> Result<usize, String> {
        static LAST_CLEANUP: OnceLock<Mutex<std::time::Instant>> = OnceLock::new();
        let last = LAST_CLEANUP.get_or_init(|| {
            Mutex::new(std::time::Instant::now() - std::time::Duration::from_secs(120))
        });
        if let Ok(mut ts) = last.lock() {
            if ts.elapsed() < std::time::Duration::from_secs(60) {
                return Ok(0);
            }
            *ts = std::time::Instant::now();
        }
        self.remove_expired()
    }

    /// Moves what is past its expiry to the archive, now (`cleanup_expired`
    /// without its once-a-minute throttle). An expired credential is
    /// removed for good: a temporary secret does not outlive its date.
    pub(super) fn remove_expired(&self) -> Result<usize, String> {
        self.atomically(|| self.remove_expired_snapshot())
    }

    fn remove_expired_snapshot(&self) -> Result<usize, String> {
        // Copy and remove exactly the same set, even if another client updates an expiry.
        let now = Utc::now().to_rfc3339();
        self.conn
            .execute(
                "INSERT OR REPLACE INTO memories_archive
                 (id,content,kind,project,tags,source,importance,expires_at,metadata,created_at,updated_at,archived_at,reason,replaced_by)
                 SELECT id,content,kind,project,tags,source,importance,expires_at,metadata,created_at,updated_at,?1,'expired',NULL
                 FROM memories
                 WHERE expires_at IS NOT NULL AND julianday(expires_at) < julianday(?1) AND kind != 'credential'",
                params![now],
            )
            .map_err(|e| format!("Cleanup (archive): {}", e))?;
        let expired: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id FROM memories WHERE expires_at IS NOT NULL AND julianday(expires_at) < julianday(?1)")
                .map_err(|e| format!("Cleanup: {}", e))?;
            let rows = stmt
                .query_map(params![now], |r| r.get::<_, String>(0))
                .map_err(|e| format!("Cleanup: {}", e))?;
            rows.collect::<Result<Vec<_>, _>>().map_err(|e| format!("Cleanup: {}", e))?
        };
        // The same path as a deletion: index entries, vectors and the
        // episodes built on these memories go with them.
        let removed = self.remove_memories(&expired)?;
        if self.reversible_only()? {
            return Ok(removed);
        }
        // An original archived by compaction goes at its own expiry; what
        // the lifecycle removed is kept for the retention period.
        self.conn
            .execute(
                "DELETE FROM memories_archive
                 WHERE (reason NOT IN ('expired', 'bulk_delete', 'manual_delete') AND expires_at IS NOT NULL AND julianday(expires_at) < julianday(?1))
                    OR (reason IN ('expired', 'bulk_delete', 'manual_delete') AND julianday(archived_at) < julianday(?1) - ?2)",
                params![now, REMOVED_ARCHIVE_RETENTION_DAYS],
            )
            .map_err(|e| format!("Cleanup (archive): {}", e))?;
        Ok(removed)
    }

    // ─── GC & COMPRESSION ─────────────────────────────

    pub fn run_gc(
        &self,
        config: &crate::gc::GcConfig,
        dry_run: bool,
    ) -> Result<crate::gc::GcReport, String> {
        #[derive(Clone)]
        struct GcCandidate {
            id: String,
            content: String,
            project: Option<String>,
            importance: i32,
            age_days: i64,
            gc_score: f64,
        }

        let size_before = self.database_size()?;

        let mut expired_removed = 0;
        if !dry_run {
            expired_removed = self.cleanup_expired()?;
        }

        // Find mergeable candidates
        let now = chrono::Utc::now();
        let mut groups_merged = 0;
        let mut memories_compressed = 0;
        let mut preview_candidates: Vec<crate::gc::GcPreviewCandidate> = Vec::new();

        for kind in &config.compressible_kinds {
            let sql = "SELECT id, content, project, importance, updated_at FROM memories WHERE kind = ?1 AND tags NOT LIKE '%pinned%' AND expires_at IS NULL";
            {
                let mut stmt = self.conn.prepare(sql).map_err(|e| format!("GC prepare: {}", e))?;
                let rows = stmt.query_map(params![kind], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, i32>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                }).map_err(|e| format!("GC query: {}", e))?;
                {
                    let mut by_project: std::collections::HashMap<
                        Option<String>,
                        Vec<GcCandidate>,
                    > = std::collections::HashMap::new();
                    for row in rows {
                        let row = row.map_err(|e| format!("GC query: {}", e))?;
                        let updated_at = chrono::DateTime::parse_from_rfc3339(&row.4)
                            .unwrap_or_else(|_| chrono::Utc::now().into());
                        let age_days = (now - updated_at.with_timezone(&chrono::Utc)).num_days();

                        let score = crate::gc::gc_score(row.3, age_days, kind, config);
                        if score > 0.6
                            && row.3 < config.importance_threshold
                            && age_days >= config.age_days
                        {
                            by_project
                                .entry(row.2.clone())
                                .or_default()
                                .push(GcCandidate {
                                    id: row.0,
                                    content: row.1,
                                    project: row.2,
                                    importance: row.3,
                                    age_days,
                                    gc_score: score,
                                });
                        }
                    }

                    for (proj, mut items) in by_project {
                        if items.len() > 1 {
                            items.truncate(config.max_merge_group);
                            let contents: Vec<String> =
                                items.iter().map(|item| item.content.clone()).collect();
                            let merged_content =
                                crate::gc::merge_memories(&contents, kind, proj.as_deref());

                            let ids_to_delete: Vec<String> =
                                items.iter().map(|item| item.id.clone()).collect();
                            let gc_score_avg = items.iter().map(|item| item.gc_score).sum::<f64>()
                                / items.len() as f64;
                            let age_days_min =
                                items.iter().map(|item| item.age_days).min().unwrap_or(0);
                            let age_days_max =
                                items.iter().map(|item| item.age_days).max().unwrap_or(0);
                            let importance_min =
                                items.iter().map(|item| item.importance).min().unwrap_or(0);
                            let importance_max =
                                items.iter().map(|item| item.importance).max().unwrap_or(0);

                            preview_candidates.push(crate::gc::GcPreviewCandidate {
                                kind: kind.clone(),
                                project: proj
                                    .clone()
                                    .or_else(|| items.iter().find_map(|item| item.project.clone())),
                                memory_ids: ids_to_delete.clone(),
                                sample_contents: items
                                    .iter()
                                    .take(3)
                                    .map(|item| Self::preview_snippet(&item.content))
                                    .collect(),
                                confidence_score: (gc_score_avg * 100.0).round() / 100.0,
                                gc_score_avg: (gc_score_avg * 100.0).round() / 100.0,
                                age_days_min,
                                age_days_max,
                                importance_min,
                                importance_max,
                            });

                            if !dry_run {
                                let (merged, _) = self.add_memory(&crate::db::NewMemory { content: &merged_content, kind, project: proj.as_deref(), tags: &["merged".to_string()], source: "gc_compressor", importance: 3, expires_at: None, metadata: None, scope: &MemoryScope::default() })?;
                                for id in ids_to_delete {
                                    if id != merged.id && self.archive_and_delete(&id, "gc_merge", Some(&merged.id))? {
                                        memories_compressed += 1;
                                    }
                                }
                                groups_merged += 1;
                            } else {
                                memories_compressed += ids_to_delete.len();
                                groups_merged += 1;
                            }
                        }
                    }
                }
            }
        }

        let mut orphan_links_removed = 0;
        if !dry_run {
            orphan_links_removed += self
                .conn
                .execute(
                    "DELETE FROM memory_entities WHERE memory_id NOT IN (SELECT id FROM memories)",
                    [],
                )
                .map_err(|error| format!("GC orphan entities: {error}"))?;

            orphan_links_removed += self.conn.execute(
                "DELETE FROM memory_links WHERE source_id NOT IN (SELECT id FROM memories) OR target_id NOT IN (SELECT id FROM memories)",
                []
            ).map_err(|error| format!("GC orphan links: {error}"))?;
        }

        let size_after = self.database_size()?;
        let hygiene = self.hygiene_report()?;

        Ok(crate::gc::GcReport {
            expired_removed,
            groups_merged,
            memories_compressed,
            orphan_links_removed,
            db_size_before: size_before,
            db_size_after: size_after,
            preview_mode: dry_run,
            preview_candidates,
            hygiene,
        })
    }

    // ─── MEMORY CAPSULES ──────────────────────────────

    /// Compress old low-importance memories into dense capsules.
    /// Groups by project + age, merges into ~100-200 token summaries.
    /// Pinned memories are never compacted, nor are memories with an expiry:
    /// a summary without one would keep what was meant to go. Every original is kept in
    /// `memories_archive` (see `restore_archived`). Returns (capsules_created, memories_compressed).
    pub fn compact_to_capsules(
        &self,
        age_days: i64,
        importance_max: i32,
    ) -> Result<(usize, usize), String> {
        let now = chrono::Utc::now();
        let sql = "SELECT id, content, kind, project, importance, updated_at FROM memories WHERE kind NOT IN ('credential', 'architecture', 'transcript_chunk', 'external_request') AND importance <= ?1 AND tags NOT LIKE '%pinned%' AND expires_at IS NULL";
        let mut stmt = self
            .conn
            .prepare(sql)
            .map_err(|e| format!("Capsule prepare: {}", e))?;
        type CapsuleRow = (String, String, String, Option<String>, i32, String);
        let all_rows: Vec<CapsuleRow> = stmt
            .query_map(params![importance_max], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, i32>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })
            .map_err(|e| format!("Capsule query: {}", e))?
            .collect::<Result<_, _>>()
            .map_err(|e| format!("Capsule query: {}", e))?;

        let rows: Vec<&CapsuleRow> = all_rows
            .iter()
            .filter(|(_id, _content, _kind, _proj, _imp, updated_at)| {
                chrono::DateTime::parse_from_rfc3339(updated_at)
                    .map(|dt| (now - dt.with_timezone(&chrono::Utc)).num_days() >= age_days)
                    .unwrap_or(false)
            })
            .collect();

        if rows.len() < 3 {
            return Ok((0, 0));
        }

        // Group by project
        let mut by_project: std::collections::HashMap<
            Option<String>,
            Vec<(String, String, String)>,
        > = std::collections::HashMap::new();
        for (id, content, kind, project, _imp, _updated) in rows {
            by_project.entry(project.clone()).or_default().push((
                id.clone(),
                content.clone(),
                kind.clone(),
            ));
        }

        let mut capsules_created = 0usize;
        let mut memories_compressed = 0usize;

        for (project, items) in by_project {
            // Process in chunks of 10
            for chunk in items.chunks(10) {
                if chunk.len() < 2 {
                    continue;
                }
                let contents: Vec<String> = chunk.iter().map(|(_, c, _)| c.clone()).collect();
                let kinds: Vec<String> = chunk.iter().map(|(_, _, k)| k.clone()).collect();
                let capsule = crate::gc::capsule_summary(&contents, &kinds, project.as_deref());

                let (capsule_memory, _) = self.add_memory(&crate::db::NewMemory { content: &capsule, kind: "note", project: project.as_deref(), tags: &["capsule".to_string(), "compressed".to_string()], source: "auto_capsule", importance: 3, expires_at: None, metadata: None, scope: &MemoryScope::default() })?;
                for (id, _, _) in chunk {
                    if *id != capsule_memory.id && self.archive_and_delete(id, "capsule", Some(&capsule_memory.id))? {
                        memories_compressed += 1;
                    }
                }
                capsules_created += 1;
            }
        }

        Ok((capsules_created, memories_compressed))
    }

    // ─── BULK DELETE ──────────────────────────────────

    /// The memories a bulk delete with these filters removes, newest first.
    /// `project` "global" (or "none", "null") means the memories of no
    /// project; pinned memories are never part of it. Refused without a
    /// filter that narrows the set: a kind, a project, a tag or an age.
    pub fn bulk_delete_candidates(
        &self,
        kind: Option<&str>,
        project: Option<&str>,
        tag: Option<&str>,
        older_than_days: Option<i64>,
        importance_max: Option<i32>,
    ) -> Result<Vec<Memory>, String> {
        if kind.is_none() && project.is_none() && tag.is_none() && older_than_days.is_none() {
            return Err("At least one filter required (kind, project, tag, or older_than_days)".to_string());
        }
        if project.is_some_and(|name| name.trim().is_empty()) {
            return Err("project is empty: give a project name, or \"global\" for the memories of no project".to_string());
        }
        let mut conditions: Vec<String> = Vec::new();
        let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

        if let Some(k) = kind {
            conditions.push(format!("kind = ?{}", param_values.len() + 1));
            param_values.push(Box::new(k.to_string()));
        }
        if let Some(given) = project {
            // "global" names no project: it is a filter of its own, not the
            // absence of one.
            match Self::canonical_project(Some(given)) {
                Some(name) => {
                    conditions.push(format!("project = ?{}", param_values.len() + 1));
                    param_values.push(Box::new(name));
                }
                None => conditions.push("project IS NULL".to_string()),
            }
        }
        if let Some(imp) = importance_max {
            conditions.push(format!("importance <= ?{}", param_values.len() + 1));
            param_values.push(Box::new(imp));
        }
        if let Some(days) = older_than_days {
            let cutoff = (chrono::Utc::now() - chrono::Duration::days(days)).to_rfc3339();
            conditions.push(format!("updated_at < ?{}", param_values.len() + 1));
            param_values.push(Box::new(cutoff));
        }

        // Never bulk-delete pinned memories
        conditions.push("tags NOT LIKE '%pinned%'".to_string());

        let select_sql = format!("SELECT id FROM memories WHERE {} ORDER BY updated_at DESC, id", conditions.join(" AND "));
        let mut stmt = self
            .conn
            .prepare(&select_sql)
            .map_err(|e| format!("Bulk select: {}", e))?;
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            param_values.iter().map(|p| p.as_ref()).collect();
        let ids: Vec<String> = stmt
            .query_map(params_ref.as_slice(), |r| r.get::<_, String>(0))
            .map_err(|e| format!("Bulk query: {}", e))?
            .collect::<Result<_, _>>()
            .map_err(|e| format!("Bulk query: {}", e))?;

        // The tag is matched whole, in the parsed list.
        let mut candidates = Vec::new();
        let reversible = self.reversible_only()?;
        let exclude_critical = !reversible && !matches!(self.protection_value("critical")?.as_deref(), None | Some("ask"));
        for id in ids {
            let Some(memory) = self.get_memory(&id)? else { continue };
            if reversible && memory.kind == "credential" { continue; }
            if exclude_critical && memory.requires_strict_protection() { continue; }
            if tag.is_none_or(|wanted| memory.tags.iter().any(|t| t == wanted)) {
                candidates.push(memory);
            }
        }
        Ok(candidates)
    }

    /// Removes the memories [`Self::bulk_delete_candidates`] gives, only if
    /// they are still `expected` in number: the count the caller saw. Each
    /// one is kept in the archive (reason `bulk_delete`) for the retention
    /// period, a credential excepted.
    pub fn bulk_delete(
        &self,
        kind: Option<&str>,
        project: Option<&str>,
        tag: Option<&str>,
        older_than_days: Option<i64>,
        importance_max: Option<i32>,
        expected: usize,
    ) -> Result<usize, String> {
        self.atomically(|| {
            if !self.reversible_only()? && !matches!(self.protection_value("bulk")?.as_deref(), None | Some("ask")) {
                return Err("Bulk deletion denied by protection policy.".into());
            }
            let candidates = self.bulk_delete_candidates(kind, project, tag, older_than_days, importance_max)?;
            if candidates.len() != expected {
                return Err(format!(
                    "These filters now match {} memories, not {}: nothing was deleted. Call again without confirm to see them.",
                    candidates.len(),
                    expected
                ));
            }
            let mut deleted = 0;
            for memory in &candidates {
                let removed = if memory.kind == "credential" {
                    if self.reversible_only()? {
                        return Err("Permanent deletion is disabled.".into());
                    }
                    self.delete_memory(&memory.id)?
                } else {
                    self.archive_and_delete(&memory.id, "bulk_delete", None)?
                };
                if removed {
                    deleted += 1;
                }
            }
            Ok(deleted)
        })
    }

    // ─── MEMORY HEALTH REPORT ────────────────────────

    pub fn memory_health_report(&self) -> Result<serde_json::Value, String> {
        use serde_json::json;
        let now = chrono::Utc::now();

        let total = self.count_rows("SELECT COUNT(*) FROM memories", [])?;

        // By kind
        let by_kind: Vec<(String, i64)> =
            self.counts("SELECT kind, COUNT(*) FROM memories GROUP BY kind ORDER BY COUNT(*) DESC")?;

        // By project
        let by_project: Vec<(String, i64)> = self.counts("SELECT COALESCE(project, '(global)'), COUNT(*) FROM memories GROUP BY project ORDER BY COUNT(*) DESC")?;

        // By importance
        let by_importance: Vec<(i32, i64)> =
            self.counts("SELECT importance, COUNT(*) FROM memories GROUP BY importance ORDER BY importance DESC")?;

        // Pinned count
        let pinned = self.count_rows("SELECT COUNT(*) FROM memories WHERE tags LIKE '%\"pinned\"%'", [])?;

        // Stale memories (> 30 days, importance <= 2)
        let cutoff_30 = (now - chrono::Duration::days(30)).to_rfc3339();
        let stale = self.count_rows(
            "SELECT COUNT(*) FROM memories WHERE updated_at < ?1 AND importance <= 2", params![cutoff_30],
        )?;

        // Compression potential (compressible old memories)
        let compressible = self.count_rows(
            "SELECT COUNT(*) FROM memories WHERE updated_at < ?1 AND importance <= 3 AND kind NOT IN ('credential', 'architecture', 'transcript_chunk', 'external_request') AND tags NOT LIKE '%pinned%' AND expires_at IS NULL",
            params![cutoff_30],
        )?;

        // Average age in days
        let avg_age: f64 = self
            .conn
            .query_row(
                "SELECT COALESCE(AVG(julianday('now') - julianday(created_at)), 0.0) FROM memories",
                [],
                |r| r.get(0),
            )
            .map_err(|error| format!("Maintenance average age: {error}"))?;

        // Orphan entities and links
        let orphan_entities = self.count_rows(
            "SELECT COUNT(*) FROM memory_entities WHERE memory_id NOT IN (SELECT id FROM memories)", [],
        )?;
        let orphan_links = self.count_rows(
            "SELECT COUNT(*) FROM memory_links WHERE source_id NOT IN (SELECT id FROM memories) OR target_id NOT IN (SELECT id FROM memories)", [],
        )?;

        // DB size
        let db_size = self.database_size()?;

        // Capsule count
        let capsules = self.count_rows("SELECT COUNT(*) FROM memories WHERE tags LIKE '%\"capsule\"%'", [])?;

        Ok(json!({
            "total_memories": total,
            "pinned": pinned,
            "capsules": capsules,
            "stale_low_value": stale,
            "compression_potential": compressible,
            "orphan_entities": orphan_entities,
            "orphan_links": orphan_links,
            "avg_age_days": (avg_age * 10.0).round() / 10.0,
            "db_size_bytes": db_size,
            "db_size_mb": (db_size as f64 / 1_048_576.0 * 100.0).round() / 100.0,
            "by_kind": by_kind.into_iter().map(|(k, c)| json!({"kind": k, "count": c})).collect::<Vec<_>>(),
            "by_project": by_project.into_iter().map(|(p, c)| json!({"project": p, "count": c})).collect::<Vec<_>>(),
            "by_importance": by_importance.into_iter().map(|(i, c)| json!({"importance": i, "count": c})).collect::<Vec<_>>(),
            "projects": self.project_hygiene_report()?,
        }))
    }

    // ─── DEDUPE REPORT ───────────────────────────────

    pub fn dedupe_report(
        &self,
        project: Option<&str>,
        threshold: f64,
    ) -> Result<serde_json::Value, String> {
        use serde_json::json;
        let canonical_project = Self::canonical_project(project);
        let memories: Vec<(String, String, String, i32)> = if let Some(proj) =
            canonical_project.as_deref()
        {
            let mut stmt = self.conn.prepare("SELECT id, content, kind, importance FROM memories WHERE project = ?1 AND kind != 'credential' ORDER BY created_at DESC LIMIT 500")
                .map_err(|e| format!("Dedupe prepare: {}", e))?;
            let result: Vec<(String, String, String, i32)> = stmt
                .query_map(params![proj], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i32>(3)?,
                    ))
                })
                .map_err(|e| format!("Dedupe query: {}", e))?
                .collect::<Result<_, _>>()
                .map_err(|e| format!("Dedupe query: {}", e))?;
            result
        } else {
            let mut stmt = self.conn.prepare("SELECT id, content, kind, importance FROM memories WHERE kind != 'credential' ORDER BY created_at DESC LIMIT 500")
                .map_err(|e| format!("Dedupe prepare: {}", e))?;
            let result: Vec<(String, String, String, i32)> = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i32>(3)?,
                    ))
                })
                .map_err(|e| format!("Dedupe query: {}", e))?
                .collect::<Result<_, _>>()
                .map_err(|e| format!("Dedupe query: {}", e))?;
            result
        };

        let mut groups: Vec<serde_json::Value> = Vec::new();
        let mut seen: std::collections::HashSet<usize> = std::collections::HashSet::new();

        for i in 0..memories.len() {
            if seen.contains(&i) {
                continue;
            }
            let mut group: Vec<serde_json::Value> = Vec::new();
            let words_i: std::collections::HashSet<String> = memories[i]
                .1
                .split_whitespace()
                .map(|w: &str| {
                    w.trim_matches(|c: char| !c.is_alphanumeric())
                        .to_lowercase()
                })
                .filter(|w: &String| w.len() > 2)
                .collect();
            if words_i.is_empty() {
                continue;
            }

            for j in (i + 1)..memories.len() {
                if seen.contains(&j) {
                    continue;
                }
                let words_j: std::collections::HashSet<String> = memories[j]
                    .1
                    .split_whitespace()
                    .map(|w: &str| {
                        w.trim_matches(|c: char| !c.is_alphanumeric())
                            .to_lowercase()
                    })
                    .filter(|w: &String| w.len() > 2)
                    .collect();
                if words_j.is_empty() {
                    continue;
                }

                let intersection = words_i.intersection(&words_j).count();
                let union = words_i.union(&words_j).count();
                let jaccard = if union > 0 {
                    intersection as f64 / union as f64
                } else {
                    0.0
                };

                if jaccard >= threshold {
                    if group.is_empty() {
                        group.push(json!({
                            "id": memories[i].0,
                            "kind": memories[i].2,
                            "importance": memories[i].3,
                            "preview": crate::text::preview(&memories[i].1, 120),
                        }));
                    }
                    group.push(json!({
                        "id": memories[j].0,
                        "kind": memories[j].2,
                        "importance": memories[j].3,
                        "similarity": (jaccard * 100.0).round() / 100.0,
                        "preview": crate::text::preview(&memories[j].1, 120),
                    }));
                    seen.insert(j);
                }
            }

            if !group.is_empty() {
                seen.insert(i);
                groups.push(json!({
                    "group_size": group.len(),
                    "memories": group,
                }));
            }
        }

        Ok(json!({
            "threshold": threshold,
            "duplicate_groups": groups.len(),
            "total_duplicates": groups.iter().map(|g| g["group_size"].as_u64().unwrap_or(0)).sum::<u64>(),
            "groups": groups,
        }))
    }

    // ─── STATS ────────────────────────────────────────

    pub fn stats(&self) -> Result<serde_json::Value, String> {
        let total = self.count_rows("SELECT COUNT(*) FROM memories", [])?;
        let global = self.count_rows("SELECT COUNT(*) FROM memories WHERE project IS NULL", [])?;
        let projects = self.count_rows("SELECT COUNT(*) FROM projects", [])?;
        let expired = self.count_rows(
            "SELECT COUNT(*) FROM memories WHERE expires_at IS NOT NULL AND julianday(expires_at) < julianday(?1)",
            params![Utc::now().to_rfc3339()],
        )?;

        let mut by_kind = serde_json::Map::new();
        for (kind, count) in self.counts::<String>("SELECT kind, COUNT(*) FROM memories GROUP BY kind")? {
            by_kind.insert(kind, serde_json::json!(count));
        }
        let mut by_project = serde_json::Map::new();
        for (project, count) in
            self.counts::<String>("SELECT COALESCE(project,'__global__'), COUNT(*) FROM memories GROUP BY project")?
        {
            by_project.insert(project, serde_json::json!(count));
        }
        let size = self.database_size()?;
        let size_str = if size < 1024 {
            format!("{} B", size)
        } else if size < 1048576 {
            format!("{} KB", size / 1024)
        } else {
            format!("{:.1} MB", size as f64 / 1048576.0)
        };
        let hygiene = self.hygiene_report()?;

        Ok(
            serde_json::json!({ "total_memories": total, "global_memories": global, "projects": projects,
            "expired_pending": expired, "by_kind": by_kind, "by_project": by_project, "db_size": size_str,
            "hygiene": hygiene }),
        )
    }

    // ─── CONFIG ───────────────────────────────────────

    pub fn get_config(&self, key: &str) -> Option<String> {
        self.conn
            .query_row("SELECT value FROM config WHERE key=?1", params![key], |r| {
                r.get(0)
            })
            .ok()
    }

    pub fn set_config(&self, key: &str, value: &str) -> Result<(), String> {
        self.conn.execute("INSERT INTO config (key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=?2",
            params![key, value]).map_err(|e| format!("Config: {}", e))?;
        Ok(())
    }

    // ─── PROJECT CONTEXT ──────────────────────────────

    pub fn backfill_embeddings(&self) -> Result<usize, String> {
        self.backfill_embeddings_inner(false)
    }

    pub fn backfill_embeddings_force(&self) -> Result<usize, String> {
        self.backfill_embeddings_inner(true)
    }

    pub(super) fn backfill_embeddings_inner(&self, force: bool) -> Result<usize, String> {
        let sql = if force {
            "SELECT id, content, embedding, kind, project, created_at FROM memories"
        } else {
            "SELECT id, content, embedding, kind, project, created_at FROM memories WHERE embedding IS NULL"
        };
        let mut stmt = self
            .conn
            .prepare(sql)
            .map_err(|e| format!("Backfill prepare: {}", e))?;

        let rows = stmt
            .query_map([], |row| {
                let kind: String = row.get(3)?;
                let project: Option<String> = row.get(4)?;
                let created_at: String = row.get(5)?;
                let content: String = row.get(1)?;
                let embed_text =
                    Self::embedding_input(&kind, project.as_deref(), &created_at, &content);
                Ok(BackfillJob {
                    id: row.get(0)?,
                    content,
                    previous: row.get(2)?,
                    kind,
                    project,
                    created_at,
                    embed_text,
                })
            })
            .map_err(|e| format!("Backfill query: {}", e))?;

        let to_embed = rows.collect::<Result<Vec<_>, _>>().map_err(|error| format!("Backfill row: {error}"))?;
        drop(stmt);
        if to_embed.is_empty() {
            return Ok(0);
        }

        eprintln!("  Computing embeddings for {} memories...", to_embed.len());

        let texts: Vec<&str> = to_embed.iter().map(|job| job.embed_text.as_str()).collect();
        let embeddings = crate::embedding::embed_batch(&texts).map_err(|error| format!("Embeddings not computed: {}", error))?;
        self.store_backfill(&to_embed, &embeddings, force)
    }

    fn store_backfill(&self, jobs: &[BackfillJob], embeddings: &[Vec<f32>], force: bool) -> Result<usize, String> {
        if jobs.len() != embeddings.len() {
            return Err(format!("Backfill: {} vectors for {} memories", embeddings.len(), jobs.len()));
        }
        // Compare all encoder inputs and the old blob, including NULL. Even
        // a forced rebuild must not clobber a newer edit or worker result.
        let mut update = self.conn.prepare(
            "UPDATE memories SET embedding = ?1, content_hash = ?2
             WHERE id = ?3 AND content = ?4 AND kind = ?5 AND project IS ?6
               AND created_at = ?7 AND embedding IS ?8",
        ).map_err(|error| format!("Backfill prepare write: {error}"))?;
        let mut count = 0;
        for (job, emb) in jobs.iter().zip(embeddings) {
            let blob = crate::embedding::vec_to_blob(emb);
            let mut write = || update.execute(params![
                blob, content_hash(&job.content), job.id, job.content,
                job.kind, job.project, job.created_at, job.previous,
            ]).map_err(|error| format!("Backfill write: {error}"));
            count += match self.ann.as_ref() {
                Some(index) => index.add_if_written(&job.id, emb, &blob, write)?,
                None => write()?,
            };
        }
        if count > 0 {
            if let Some(ann) = self.ann.as_ref() {
                ann.persist()?;
            }
        }
        if force && count == jobs.len() {
            // Every vector now comes from the active model: record it so
            // the next `open_at` does not re-invalidate the corpus.
            self.set_config(EMBEDDING_MODEL_KEY, crate::embedding::model_label())?;
        }
        Ok(count)
    }
}
