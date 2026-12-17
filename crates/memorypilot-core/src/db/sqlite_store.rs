//! SQLite implementation of [`MemoryStore`], [`GraphStore`] and [`RecallStore`]: `memories`
//! rows, their `memories_fts` entries, the in-process ANN index, links,
//! knowledge triples and entities.

use super::*;
use std::collections::{HashMap, HashSet};

const MEMORY_COLUMNS: &str = "id,content,kind,project,tags,source,importance,expires_at,metadata,created_at,updated_at,last_accessed_at,access_count";

impl Database {
    /// An unscoped list includes every project. Restrict to global rows
    /// before taking the page, so another project's notes cannot displace them.
    pub(super) fn global_context_memories(&self, kind: &str, limit: usize) -> Result<Vec<Memory>, String> {
        let sql = format!(
            "SELECT {} FROM memories WHERE project IS NULL AND kind = ?1
             AND (expires_at IS NULL OR ifnull(julianday(expires_at) > julianday('now'), 1))
             AND instr(tags, '\"superseded\"') = 0
             ORDER BY updated_at DESC, id LIMIT ?2",
            MEMORY_COLUMNS
        );
        let failed = |error| format!("Global context: {}", error);
        let mut stmt = self.conn.prepare(&sql).map_err(failed)?;
        let rows = stmt.query_map(params![kind, limit as i64], |row| Ok(row_to_memory(row))).map_err(failed)?;
        rows.collect::<Result<_, _>>().map_err(failed)
    }

    /// Memories of `project` or global that expire within `days`, most
    /// important then soonest first. Without a project: the global ones.
    /// A credential is not listed.
    pub(super) fn expiring_memories(&self, project: Option<&str>, days: i64, limit: usize) -> Result<Vec<Memory>, String> {
        let sql = format!(
            "SELECT {} FROM memories
             WHERE expires_at IS NOT NULL AND kind != 'credential' AND instr(tags, '\"superseded\"') = 0
               AND julianday(expires_at) > julianday('now') AND julianday(expires_at) <= julianday('now') + ?2
               AND (project IS NULL OR project = ?1)
             ORDER BY importance DESC, julianday(expires_at), id LIMIT ?3",
            MEMORY_COLUMNS
        );
        let mut stmt = self.conn.prepare(&sql).map_err(|e| format!("Recall expiring: {}", e))?;
        let rows = stmt
            .query_map(params![project, days, limit as i64], |r| Ok(row_to_memory(r)))
            .map_err(|e| format!("Recall expiring: {}", e))?;
        rows.collect::<Result<_, _>>().map_err(|e| format!("Recall expiring: {}", e))
    }

    /// Runs `writes` as one unit: all of them are kept, or none. A savepoint,
    /// so it also works inside a transaction a caller already opened.
    pub(super) fn atomically<T>(&self, writes: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        self.conn
            .execute_batch("SAVEPOINT memory_write")
            .map_err(|e| format!("Write begin: {}", e))?;
        match writes() {
            Ok(value) => {
                self.conn
                    .execute_batch("RELEASE memory_write")
                    .map_err(|e| format!("Write commit: {}", e))?;
                Ok(value)
            }
            Err(error) => {
                if let Err(rollback) = self.conn.execute_batch("ROLLBACK TO memory_write; RELEASE memory_write") {
                    return Err(format!("{} (and the rollback failed: {})", error, rollback));
                }
                Err(error)
            }
        }
    }

    /// Deletes the row of a memory and its full-text entry. `false` when
    /// there was no such memory.
    fn remove_row(&self, id: &str) -> Result<bool, String> {
        self.conn
            .execute(
                "DELETE FROM memories_fts WHERE rowid IN (SELECT rowid FROM memories WHERE id=?1)",
                params![id],
            )
            .map_err(|e| format!("FTS delete: {}", e))?;
        self.conn
            .execute("DELETE FROM memories WHERE id=?1", params![id])
            .map(|affected| affected > 0)
            .map_err(|e| format!("Delete: {}", e))
    }

    /// Removes these memories as one unit: rows, full-text entries, the
    /// episodes built on them and, once written, their vectors. Returns how
    /// many existed.
    pub(super) fn remove_memories(&self, ids: &[String]) -> Result<usize, String> {
        if ids.is_empty() {
            return Ok(0);
        }
        let removed = self.atomically(|| {
            let mut removed: Vec<&str> = Vec::new();
            for id in ids {
                if self.remove_row(id)? {
                    removed.push(id);
                }
            }
            self.forget_in_episodes(&removed)?;
            Ok(removed)
        })?;
        if let Some(ann) = self.ann.as_ref() {
            for id in &removed {
                let _ = ann.remove(id);
            }
        }
        Ok(removed.len())
    }

    /// Deletes every episode built from these memories, and every summary
    /// built on those episodes, up to the top level: a deleted memory must
    /// not live on in a daily or monthly summary. The next rollup rebuilds
    /// them from what is left. One read of the episodes, whatever the number
    /// of memories.
    fn forget_in_episodes(&self, memory_ids: &[&str]) -> Result<(), String> {
        if memory_ids.is_empty() {
            return Ok(());
        }
        let episodes: Vec<(String, Vec<String>, Vec<String>)> = {
            let mut stmt = self
                .conn
                .prepare_cached("SELECT id, source_ids, child_ids FROM episodes")
                .map_err(|e| format!("Episodes of a memory: {}", e))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
                .map_err(|e| format!("Episodes of a memory: {}", e))?;
            let mut episodes = Vec::new();
            for row in rows {
                let (id, sources, children) = row.map_err(|e| format!("Episodes of a memory: {}", e))?;
                let ids_of = |json: &str| serde_json::from_str::<Vec<String>>(json).map_err(|e| format!("Episode {}: unreadable id list: {}", id, e));
                episodes.push((id.clone(), ids_of(&sources)?, ids_of(&children)?));
            }
            episodes
        };
        let gone: HashSet<&str> = memory_ids.iter().copied().collect();
        let mut doomed: HashSet<&str> = episodes
            .iter()
            .filter(|(_, sources, _)| sources.iter().any(|source| gone.contains(source.as_str())))
            .map(|(id, _, _)| id.as_str())
            .collect();
        loop {
            let parents: Vec<&str> = episodes
                .iter()
                .filter(|(id, _, children)| !doomed.contains(id.as_str()) && children.iter().any(|child| doomed.contains(child.as_str())))
                .map(|(id, _, _)| id.as_str())
                .collect();
            if parents.is_empty() {
                break;
            }
            doomed.extend(parents);
        }
        for episode_id in doomed {
            self.conn
                .execute("DELETE FROM episodes WHERE id=?1", params![episode_id])
                .map_err(|e| format!("Episode delete: {}", e))?;
        }
        Ok(())
    }
}

impl MemoryStore for Database {
    fn insert_memory(&self, memory: &Memory, content_hash: &str) -> Result<(), String> {
        let sealed = vault::seal_for_write(memory, true)?;
        let sealed_hash = sealed.as_ref().map(|m| super::content_hash(&m.content));
        let memory = sealed.as_ref().unwrap_or(memory);
        let content_hash = sealed_hash.as_deref().unwrap_or(content_hash);
        let tags_json = serde_json::to_string(&memory.tags).unwrap_or_else(|_| "[]".into());
        let meta_json = memory
            .metadata
            .as_ref()
            .map(|m| serde_json::to_string(m).unwrap_or_default());
        let fts_content = Self::fts_index_content(&memory.content);
        self.atomically(|| {
            self.conn.execute(
                "INSERT INTO memories (id,content,kind,project,tags,source,importance,expires_at,metadata,embedding,content_hash,created_at,updated_at,access_count)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,NULL,?10,?11,?12,0)",
                params![memory.id, memory.content, memory.kind, memory.project.as_deref(), tags_json, memory.source, memory.importance, memory.expires_at.as_deref(), meta_json, content_hash, memory.created_at, memory.updated_at],
            ).map_err(|e| format!("Insert: {}", e))?;
            let rowid = self.conn.last_insert_rowid();
            self.conn.execute(
                "INSERT INTO memories_fts (rowid,content,tags,kind,project) VALUES (?1,?2,?3,?4,?5)",
                params![rowid, fts_content, tags_json, memory.kind, memory.project.as_deref().unwrap_or("")],
            ).map_err(|e| format!("FTS insert: {}", e))?;
            Ok(())
        })
    }

    fn fetch_memory(&self, id: &str) -> Result<Option<Memory>, String> {
        let mut stmt = self
            .conn
            .prepare(&format!("SELECT {} FROM memories WHERE id=?1", MEMORY_COLUMNS))
            .map_err(|e| format!("Prepare: {}", e))?;
        let mut rows = stmt
            .query(params![id])
            .map_err(|e| format!("Query: {}", e))?;
        match rows.next().map_err(|e| format!("Next: {}", e))? {
            Some(row) => Ok(Some(row_to_memory(row))),
            None => Ok(None),
        }
    }

    fn stored_content(&self, id: &str) -> Result<String, String> {
        self.conn
            .query_row("SELECT content FROM memories WHERE id=?1", params![id], |r| r.get(0))
            .map_err(|e| format!("Update read: {}", e))
    }

    fn write_memory(&self, memory: &Memory, content_hash: &str, content_changed: bool) -> Result<(), String> {
        let sealed = vault::seal_for_write(memory, false)?;
        let sealed_hash = sealed.as_ref().map(|m| super::content_hash(&m.content));
        let memory = sealed.as_ref().unwrap_or(memory);
        let content_hash = sealed_hash.as_deref().unwrap_or(content_hash);
        let tags_json = serde_json::to_string(&memory.tags).unwrap_or_else(|_| "[]".into());
        let metadata_json = memory
            .metadata
            .as_ref()
            .map(|value| serde_json::to_string(value).unwrap_or_default());
        let fts_content = Self::fts_index_content(&memory.content);
        self.atomically(|| {
            // The index entry goes first, while the row still tells its rowid.
            self.conn
                .execute(
                    "DELETE FROM memories_fts WHERE rowid IN (SELECT rowid FROM memories WHERE id=?1)",
                    params![memory.id],
                )
                .map_err(|e| format!("FTS update: {}", e))?;
            let updated = if content_changed {
                self.conn.execute(
                    "UPDATE memories SET content=?1,kind=?2,tags=?3,importance=?4,expires_at=?5,metadata=?6,updated_at=?7,embedding=NULL,content_hash=?8 WHERE id=?9",
                    params![memory.content, memory.kind, tags_json, memory.importance, memory.expires_at, metadata_json, memory.updated_at, content_hash, memory.id],
                )
            } else {
                self.conn.execute(
                    "UPDATE memories SET content=?1,kind=?2,tags=?3,importance=?4,expires_at=?5,metadata=?6,updated_at=?7 WHERE id=?8",
                    params![memory.content, memory.kind, tags_json, memory.importance, memory.expires_at, metadata_json, memory.updated_at, memory.id],
                )
            }
            .map_err(|e| format!("Update: {}", e))?;
            if updated > 0 {
                self.conn
                    .execute(
                        "INSERT INTO memories_fts (rowid,content,tags,kind,project) SELECT rowid,?2,?3,?4,?5 FROM memories WHERE id=?1",
                        params![memory.id, fts_content, tags_json, memory.kind, memory.project.as_deref().unwrap_or("")],
                    )
                    .map_err(|e| format!("FTS update: {}", e))?;
            }
            Ok(())
        })
    }

    fn remove_memory(&self, id: &str) -> Result<bool, String> {
        self.remove_memories(&[id.to_string()]).map(|removed| removed > 0)
    }

    fn list_memory_rows(
        &self,
        project: Option<&str>,
        kind: Option<&str>,
        exclude_kind: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<Memory>, i64), String> {
        // A listing removes nothing: an expired memory is only left out.
        let mut conditions: Vec<String> =
            vec!["(expires_at IS NULL OR ifnull(julianday(expires_at) > julianday('now'), 1))".to_string()];
        let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

        if let Some(p) = project {
            conditions.push(format!("project = ?{}", param_values.len() + 1));
            param_values.push(Box::new(p.to_string()));
        }
        if let Some(k) = kind {
            conditions.push(format!("kind = ?{}", param_values.len() + 1));
            param_values.push(Box::new(k.to_string()));
        }
        if let Some(ek) = exclude_kind {
            conditions.push(format!("kind != ?{}", param_values.len() + 1));
            param_values.push(Box::new(ek.to_string()));
        }

        let where_clause = format!(" WHERE {}", conditions.join(" AND "));

        let count_sql = format!("SELECT COUNT(*) FROM memories{}", where_clause);
        let param_refs: Vec<&dyn rusqlite::types::ToSql> =
            param_values.iter().map(|p| p.as_ref()).collect();
        let total: i64 = self
            .conn
            .query_row(&count_sql, param_refs.as_slice(), |r| r.get(0))
            .map_err(|e| format!("Count: {}", e))?;

        let data_sql = format!(
            "SELECT {} FROM memories{} ORDER BY updated_at DESC, id LIMIT ?{} OFFSET ?{}",
            MEMORY_COLUMNS,
            where_clause,
            param_values.len() + 1,
            param_values.len() + 2
        );
        param_values.push(Box::new(limit as i64));
        param_values.push(Box::new(offset as i64));
        let param_refs2: Vec<&dyn rusqlite::types::ToSql> =
            param_values.iter().map(|p| p.as_ref()).collect();

        let mut stmt = self
            .conn
            .prepare(&data_sql)
            .map_err(|e| format!("List: {}", e))?;
        let memories: Vec<Memory> = stmt
            .query_map(param_refs2.as_slice(), |r| Ok(row_to_memory(r)))
            .map_err(|e| format!("List query: {}", e))?
            .collect::<Result<_, _>>()
            .map_err(|e| format!("List query: {}", e))?;
        Ok((memories, total))
    }

    fn find_by_content_hash(&self, content_hash: &str, project: Option<&str>) -> Result<Option<Memory>, String> {
        use rusqlite::OptionalExtension;
        let failed = |e: rusqlite::Error| format!("Dedup (hash): {}", e);
        let found = if let Some(p) = project {
            self.conn
                .prepare(&format!("SELECT {} FROM memories WHERE content_hash=?1 AND project=?2 LIMIT 1", MEMORY_COLUMNS))
                .map_err(failed)?
                .query_row(params![content_hash, p], |r| Ok(row_to_memory(r)))
                .optional()
        } else {
            self.conn
                .prepare(&format!("SELECT {} FROM memories WHERE content_hash=?1 AND project IS NULL LIMIT 1", MEMORY_COLUMNS))
                .map_err(failed)?
                .query_row(params![content_hash], |r| Ok(row_to_memory(r)))
                .optional()
        };
        found.map_err(failed)
    }

    fn recent_memories(&self, project: Option<&str>, limit: usize) -> Result<Vec<Memory>, String> {
        if let Some(p) = project {
            let mut stmt = self
                .conn
                .prepare(&format!("SELECT {} FROM memories WHERE project=?1 ORDER BY updated_at DESC LIMIT ?2", MEMORY_COLUMNS))
                .map_err(|e| format!("Dedup: {}", e))?;
            let rows = stmt
                .query_map(params![p, limit as i64], |r| Ok(row_to_memory(r)))
                .map_err(|e| format!("Dedup: {}", e))?;
            rows.collect::<Result<_, _>>().map_err(|e| format!("Dedup: {}", e))
        } else {
            let mut stmt = self
                .conn
                .prepare(&format!("SELECT {} FROM memories WHERE project IS NULL ORDER BY updated_at DESC LIMIT ?1", MEMORY_COLUMNS))
                .map_err(|e| format!("Dedup: {}", e))?;
            let rows = stmt
                .query_map(params![limit as i64], |r| Ok(row_to_memory(r)))
                .map_err(|e| format!("Dedup: {}", e))?;
            rows.collect::<Result<_, _>>().map_err(|e| format!("Dedup: {}", e))
        }
    }
}

impl GraphStore for Database {
    fn ensure_project(&self, name: &str) -> Result<(), String> {
        Database::ensure_project(self, name)
    }

    fn replace_entities(&self, memory_id: &str, entities: &[(String, String)]) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM memory_entities WHERE memory_id = ?1", params![memory_id])
            .map_err(|e| format!("Entities: {}", e))?;
        for (kind, value) in entities {
            self.conn
                .execute(
                    "INSERT OR IGNORE INTO memory_entities (memory_id, entity_kind, entity_value) VALUES (?1, ?2, ?3)",
                    params![memory_id, kind, value],
                )
                .map_err(|e| format!("Entities: {}", e))?;
        }
        Ok(())
    }

    fn memories_with_entity(
        &self,
        kind: &str,
        value: &str,
        exclude_id: &str,
        project: Option<&str>,
        any_project: bool,
        limit: usize,
    ) -> Result<Vec<(String, String)>, String> {
        let read = |sql: &str, values: &[&dyn rusqlite::ToSql]| -> rusqlite::Result<Vec<(String, String)>> {
            let mut stmt = self.conn.prepare(sql)?;
            let rows = stmt.query_map(values, |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect()
        };
        let limit = limit as i64;
        match project {
            Some(project_name) => read(
                "SELECT DISTINCT m.id, m.kind FROM memory_entities e
                 JOIN memories m ON e.memory_id = m.id
                 WHERE e.entity_kind = ?1
                   AND e.entity_value = ?2
                   AND e.memory_id != ?3
                   AND (?4 = 1 OR m.project = ?5 OR m.project IS NULL)
                 LIMIT ?6",
                params![kind, value, exclude_id, i64::from(any_project), project_name, limit],
            ),
            None => read(
                "SELECT DISTINCT m.id, m.kind FROM memory_entities e
                 JOIN memories m ON e.memory_id = m.id
                 WHERE e.entity_kind = ?1
                   AND e.entity_value = ?2
                   AND e.memory_id != ?3
                   AND m.project IS NULL
                 LIMIT ?4",
                params![kind, value, exclude_id, limit],
            ),
        }
        .map_err(|e| format!("Related memories: {}", e))
    }

    fn replace_links(&self, memory_id: &str, links: &[(String, String, String)]) -> Result<(), String> {
        self.conn
            .execute(
                "DELETE FROM memory_links WHERE source_id = ?1 OR target_id = ?1",
                params![memory_id],
            )
            .map_err(|e| format!("Links: {}", e))?;
        let created_at = Utc::now().to_rfc3339();
        for (source, target, relation) in links {
            self.conn
                .execute(
                    "INSERT OR IGNORE INTO memory_links (source_id, target_id, relation_type, created_at) VALUES (?1, ?2, ?3, ?4)",
                    params![source, target, relation, &created_at],
                )
                .map_err(|e| format!("Links: {}", e))?;
        }
        Ok(())
    }
}

/// What SQLite's `lower()` makes of the values a lowercased `word` stands
/// for. It folds ASCII letters only: "Éclair" stays "Éclair", and a word
/// lowercased by Rust ("éclair") never equalled it, so an entity written
/// with an accented capital was never related to anything. Each letter
/// outside ASCII is therefore tried in both cases: up to four such letters,
/// sixteen forms. A word with five or more (Cyrillic, Greek) keeps two
/// forms, as typed and with a capital first letter.
fn stored_forms(word: &str) -> Vec<String> {
    let capital = |c: char| -> Option<char> {
        let mut upper = c.to_uppercase();
        match (upper.next(), upper.next()) {
            (Some(upper), None) if upper != c && !upper.is_ascii() => Some(upper),
            _ => None,
        }
    };
    let foldable: Vec<usize> = word.chars().enumerate().filter(|(_, c)| capital(*c).is_some()).map(|(index, _)| index).collect();
    let with_capitals = |chosen: &[usize]| -> String {
        word.chars().enumerate().map(|(index, c)| if chosen.contains(&index) { capital(c).unwrap_or(c) } else { c }).collect()
    };
    if foldable.len() > 4 {
        let first: Vec<usize> = foldable.iter().copied().filter(|index| *index == 0).collect();
        let mut forms = vec![word.to_string()];
        if !first.is_empty() {
            forms.push(with_capitals(&first));
        }
        return forms;
    }
    (0..1usize << foldable.len())
        .map(|mask| {
            let chosen: Vec<usize> = foldable.iter().enumerate().filter(|(bit, _)| mask & (1 << bit) != 0).map(|(_, index)| *index).collect();
            with_capitals(&chosen)
        })
        .collect()
}

fn placeholders(count: usize) -> String {
    (1..=count).map(|i| format!("?{}", i)).collect::<Vec<_>>().join(",")
}

impl RecallStore for Database {
    fn full_text_candidates(
        &self,
        fts_query: &str,
        project: Option<&str>,
        kind: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Memory>, String> {
        let mut conditions = vec!["memories_fts MATCH ?1".to_string()];
        let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(fts_query.to_string())];
        if let Some(p) = project {
            conditions.push(format!("m.project = ?{}", param_values.len() + 1));
            param_values.push(Box::new(p.to_string()));
        }
        if let Some(k) = kind {
            conditions.push(format!("m.kind = ?{}", param_values.len() + 1));
            param_values.push(Box::new(k.to_string()));
        }
        let sql = format!(
            "SELECT m.id,m.content,m.kind,m.project,m.tags,m.source,m.importance,m.expires_at,m.metadata,m.created_at,m.updated_at,m.last_accessed_at,m.access_count,
                    bm25(memories_fts, 8.0, 5.0, 2.0, 4.0) AS bm25_score
             FROM memories_fts f
             JOIN memories m ON m.rowid = f.rowid
             WHERE {}
             ORDER BY bm25_score ASC
             LIMIT {}",
            conditions.join(" AND "),
            limit
        );
        let mut stmt = self.conn.prepare(&sql).map_err(|e| format!("Search prepare: {}", e))?;
        let param_refs: Vec<&dyn rusqlite::types::ToSql> = param_values.iter().map(|p| p.as_ref()).collect();
        let rows = stmt
            .query_map(param_refs.as_slice(), |row| Ok(row_to_memory(row)))
            .map_err(|e| format!("Search: {}", e))?;
        Ok(rows.flatten().collect())
    }

    fn vector_candidates(
        &self,
        query_embedding: &[f32],
        project: Option<&str>,
        kind: Option<&str>,
        only_ids: Option<&[String]>,
    ) -> Result<Vec<(Memory, Option<f32>)>, String> {
        let mut vec_conditions = Vec::new();
        let mut vec_params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        if let Some(p) = project {
            vec_conditions.push(format!("project = ?{}", vec_params.len() + 1));
            vec_params.push(Box::new(p.to_string()));
        }
        if let Some(k) = kind {
            vec_conditions.push(format!("kind = ?{}", vec_params.len() + 1));
            vec_params.push(Box::new(k.to_string()));
        }
        if let Some(ids) = only_ids {
            let placeholders = (1..=ids.len())
                .map(|i| format!("?{}", vec_params.len() + i))
                .collect::<Vec<_>>()
                .join(",");
            vec_conditions.push(format!("id IN ({})", placeholders));
            for id in ids {
                vec_params.push(Box::new(id.clone()));
            }
        }
        let vec_where = if vec_conditions.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", vec_conditions.join(" AND "))
        };
        let vec_sql = format!("SELECT {},embedding FROM memories {}", MEMORY_COLUMNS, vec_where);
        let rconn = self.read_conn();
        let mut stmt = rconn.prepare(&vec_sql).map_err(|e| format!("Vector Search: {}", e))?;
        let vec_refs: Vec<&dyn rusqlite::types::ToSql> = vec_params.iter().map(|p| p.as_ref()).collect();
        let mut rows = stmt.query(vec_refs.as_slice()).map_err(|e| format!("Vector Search: {e}"))?;
        let mut candidates = Vec::new();
        let mut malformed = 0;
        while let Some(row) = rows.next().map_err(|e| format!("Vector Search row: {e}"))? {
            let value = row.get_ref(13).map_err(|e| format!("Vector Search column: {e}"))?;
            // A malformed legacy row must not abort the other lanes. As before,
            // it can still be retrieved by text. NULL means a pending vector.
            let Ok(blob) = value.as_blob_or_null() else {
                malformed += 1;
                continue;
            };
            let score = blob.map(|bytes| crate::embedding::similarity_with_blob(query_embedding, bytes));
            candidates.push((row_to_memory(row), score));
        }
        if malformed > 0 {
            eprintln!("[MemoryPilot] skipped {malformed} non-binary embeddings in vector search");
        }
        Ok(candidates)
    }

    fn vector_shortlist(
        &self,
        query: &[f32],
        project: &str,
        lexical: &HashMap<String, usize>,
        historical: bool,
    ) -> Result<Option<store::VectorRows>, String> {
        // Keep the full scan's projection, plan and tie order. Only decode
        // text, metadata and tags for rows that can still enter fusion.
        let connection = self.read_conn();
        let tx = connection.unchecked_transaction().map_err(|e| e.to_string())?;
        // Small projects cost less to decode directly. Probe the covering project index.
        let large: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM memories WHERE project=?1 LIMIT 1 OFFSET 255)",
            [project],
            |row| row.get(0),
        ).map_err(|e| e.to_string())?;
        if !large {
            return Ok(None);
        }
        let sql = format!("SELECT {MEMORY_COLUMNS},embedding,rowid FROM memories WHERE project = ?1");
        let mut scan = tx.prepare(&sql).map_err(|e| e.to_string())?;
        let mut rows = scan.query([project]).map_err(|e| e.to_string())?;
        let mut ranked = Vec::new();
        let mut mandatory = Vec::new();
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let Ok(value) = row.get_ref(13) else { return Ok(None) };
            let Ok(blob) = value.as_blob_or_null() else { return Ok(None) };
            let score = blob.map(|bytes| crate::embedding::similarity_with_blob(query, bytes));
            if score.is_some_and(|s| !s.is_finite()) {
                return Ok(None);
            }
            let ordinal = ranked.len();
            let entry = (ordinal, row.get::<_, i64>(14).map_err(|e| e.to_string())?, score);
            let Some(id) = row.get_ref(0).ok().and_then(|value| value.as_str().ok()) else {
                return Ok(None);
            };
            if lexical.contains_key(id) || row.get::<_, i32>(6).unwrap_or(3) > 5
                || historical && (row.get_ref(2).ok().and_then(|v| v.as_str().ok()) == Some("credential")
                    || row.get_ref(1).ok().and_then(|v| v.as_str().ok())
                        .is_none_or(crate::temporal::boundary::may_have_year))
            {
                mandatory.push(entry);
            }
            ranked.push(entry);
        }
        if ranked.len() > 100 {
            ranked.select_nth_unstable_by(100, |a, b| {
                b.2.unwrap_or(0.0).partial_cmp(&a.2.unwrap_or(0.0))
                    .unwrap_or(std::cmp::Ordering::Equal).then(a.0.cmp(&b.0))
            });
            ranked.truncate(100);
            ranked.extend(mandatory);
            ranked.sort_unstable_by_key(|row| row.0);
            ranked.dedup_by_key(|row| row.0);
        }
        let mut fetch = tx.prepare(&format!("SELECT {MEMORY_COLUMNS} FROM memories WHERE rowid=?1 AND project=?2"))
            .map_err(|e| e.to_string())?;
        let mut candidates = Vec::with_capacity(ranked.len());
        for (_, rowid, score) in ranked {
            let memory = fetch.query_row(rusqlite::params![rowid, project], |row| Ok(row_to_memory(row)))
                .map_err(|e| e.to_string())?;
            candidates.push((memory, score));
        }
        Ok(Some(candidates))
    }

    fn approximate_neighbours(&self, query_embedding: &[f32], limit: usize) -> Vec<(String, f32)> {
        self.ann
            .as_ref()
            .map(|index| index.search(query_embedding, limit))
            .unwrap_or_default()
    }

    fn approximate_index_len(&self) -> usize {
        self.ann.as_ref().map(|index| index.len()).unwrap_or(0)
    }

    fn link_relations(&self, target_ids: Option<&[&String]>) -> Vec<(String, String)> {
        let mut rows_data: Vec<(String, String)> = Vec::new();
        match target_ids {
            None => {
                if let Ok(mut stmt) = self.conn.prepare("SELECT target_id, relation_type FROM memory_links") {
                    if let Ok(rows) = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))) {
                        rows_data.extend(rows.flatten());
                    }
                }
            }
            Some(ids) => {
                if ids.is_empty() {
                    return rows_data;
                }
                let sql = format!(
                    "SELECT target_id, relation_type FROM memory_links WHERE target_id IN ({})",
                    placeholders(ids.len())
                );
                if let Ok(mut stmt) = self.conn.prepare(&sql) {
                    let param_refs: Vec<&dyn rusqlite::types::ToSql> =
                        ids.iter().map(|id| id as &dyn rusqlite::types::ToSql).collect();
                    if let Ok(rows) = stmt.query_map(param_refs.as_slice(), |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    }) {
                        rows_data.extend(rows.flatten());
                    }
                }
            }
        }
        rows_data
    }

    /// Read through the indexes on the lowercased columns: without them
    /// each of the three was a scan of its whole table, for every word of
    /// the query (24 ms a word measured on a store of 21,665 entities,
    /// 0.02 ms with them). The order is the one those scans gave, by value,
    /// now asked for: the same terms come back.
    fn related_terms(&self, word: &str) -> Vec<String> {
        let forms = stored_forms(word);
        let marks = placeholders(forms.len());
        let mut terms = Vec::new();
        for sql in [
            format!("SELECT DISTINCT object FROM knowledge_triples WHERE lower(subject) IN ({marks}) AND valid_to IS NULL ORDER BY object LIMIT 3"),
            format!("SELECT DISTINCT subject FROM knowledge_triples WHERE lower(object) IN ({marks}) AND valid_to IS NULL ORDER BY subject LIMIT 3"),
            format!(
                "SELECT DISTINCT b.entity_value FROM memory_entities a \
                 JOIN memory_entities b ON a.memory_id = b.memory_id AND a.entity_value != b.entity_value \
                 WHERE lower(a.entity_value) IN ({marks}) ORDER BY b.entity_value LIMIT 4"
            ),
        ] {
            if let Ok(mut stmt) = self.conn.prepare(&sql) {
                if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(forms.iter()), |r| r.get::<_, String>(0)) {
                    terms.extend(rows.flatten());
                }
            }
        }
        terms
    }

    fn adjacency_pairs(&self, ids: &[String]) -> HashSet<(String, String)> {
        let mut adj = HashSet::new();
        if ids.is_empty() {
            return adj;
        }
        let marks = placeholders(ids.len());
        let link_sql = format!(
            "SELECT source_id, target_id FROM memory_links WHERE source_id IN ({0}) AND target_id IN ({0})",
            marks
        );
        let entity_sql = format!(
            "SELECT DISTINCT a.memory_id, b.memory_id FROM memory_entities a \
             JOIN memory_entities b ON a.entity_value = b.entity_value AND a.entity_kind = b.entity_kind AND a.memory_id != b.memory_id \
             WHERE a.entity_kind != 'date' AND a.memory_id IN ({0}) AND b.memory_id IN ({0})",
            marks
        );
        let params: Vec<&dyn rusqlite::types::ToSql> = ids.iter().map(|id| id as &dyn rusqlite::types::ToSql).collect();
        for sql in [link_sql, entity_sql] {
            if let Ok(mut stmt) = self.conn.prepare(&sql) {
                if let Ok(rows) = stmt.query_map(params.as_slice(), |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
                    adj.extend(rows.flatten());
                }
            }
        }
        adj
    }

    fn triple_counts(&self, ids: &[&String]) -> HashMap<String, (i64, i64)> {
        let mut counts = HashMap::new();
        if ids.is_empty() {
            return counts;
        }
        // A single IN list can exceed SQLite's variable limit and silently
        // discard all expiry penalties. Large scopes use one grouped scan.
        if ids.len() > 900 {
            let sql = "SELECT source_memory_id, SUM(valid_to IS NULL), SUM(valid_to IS NOT NULL)
                       FROM knowledge_triples WHERE source_memory_id IS NOT NULL
                       GROUP BY source_memory_id";
            if let Ok(mut statement) = self.conn.prepare(sql) {
                if let Ok(rows) = statement.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, (row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)))
                }) {
                    counts.extend(rows.flatten());
                    if !counts.is_empty() {
                        let requested: HashSet<_> = ids.iter().copied().collect();
                        counts.retain(|id, _| requested.contains(id));
                    }
                }
            }
            return counts;
        }
        let sql = format!(
            "SELECT source_memory_id, \
             SUM(CASE WHEN valid_to IS NULL THEN 1 ELSE 0 END), \
             SUM(CASE WHEN valid_to IS NOT NULL THEN 1 ELSE 0 END) \
             FROM knowledge_triples WHERE source_memory_id IN ({}) GROUP BY source_memory_id",
            placeholders(ids.len())
        );
        if let Ok(mut stmt) = self.conn.prepare(&sql) {
            let param_refs: Vec<&dyn rusqlite::types::ToSql> =
                ids.iter().map(|id| id as &dyn rusqlite::types::ToSql).collect();
            if let Ok(rows) = stmt.query_map(param_refs.as_slice(), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
            }) {
                for row in rows.flatten() {
                    counts.insert(row.0, (row.1, row.2));
                }
            }
        }
        counts
    }

    fn memory_vectors(&self, ids: &[&String]) -> HashMap<String, Vec<f32>> {
        let mut vectors = HashMap::new();
        if ids.is_empty() {
            return vectors;
        }
        let sql = format!(
            "SELECT id, embedding FROM memories WHERE embedding IS NOT NULL AND id IN ({})",
            placeholders(ids.len())
        );
        let rconn = self.read_conn();
        let Ok(mut stmt) = rconn.prepare(&sql) else {
            return vectors;
        };
        let params: Vec<&dyn rusqlite::types::ToSql> =
            ids.iter().map(|id| *id as &dyn rusqlite::types::ToSql).collect();
        let expected_dim = crate::embedding::vector_dim();
        if let Ok(rows) = stmt.query_map(params.as_slice(), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        }) {
            for (id, blob) in rows.flatten() {
                let vector = crate::embedding::blob_to_vec(&blob);
                if vector.len() == expected_dim {
                    vectors.insert(id, vector);
                }
            }
        }
        vectors
    }

    fn memory_date_values(&self, ids: &[&String]) -> HashMap<String, Vec<String>> {
        let mut values: HashMap<String, Vec<String>> = HashMap::new();
        // Chunked to stay under SQLite's default variable limit.
        for chunk in ids.chunks(400) {
            let sql = format!(
                "SELECT memory_id, entity_value FROM memory_entities WHERE entity_kind = 'date' AND memory_id IN ({})",
                placeholders(chunk.len())
            );
            let Ok(mut stmt) = self.conn.prepare(&sql) else {
                continue;
            };
            let params: Vec<&dyn rusqlite::types::ToSql> =
                chunk.iter().map(|id| *id as &dyn rusqlite::types::ToSql).collect();
            let rows: Vec<(String, String)> = match stmt.query_map(params.as_slice(), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            }) {
                Ok(rows) => rows.flatten().collect(),
                Err(_) => continue,
            };
            for (id, value) in rows {
                values.entry(id).or_default().push(value);
            }
        }
        values
    }

    fn graph_neighbours(&self, ids: &[String], depth: u32) -> Result<HashSet<String>, String> {
        crate::graph::traverse_graph(&self.conn, ids, depth)
    }

    fn project_path(&self, project: &str) -> Option<String> {
        let mut stmt = self.conn.prepare("SELECT path FROM projects WHERE name=?1").ok()?;
        stmt.query_row(params![project], |r| r.get::<_, String>(0)).ok()
    }

    fn project_entities(&self, project: &str, kinds: &[&str], limit: usize) -> Vec<String> {
        if kinds.is_empty() {
            return Vec::new();
        }
        let kind_filter = if kinds.len() == 1 {
            "e.entity_kind = ?2".to_string()
        } else {
            format!(
                "e.entity_kind IN ({})",
                (0..kinds.len()).map(|i| format!("?{}", i + 2)).collect::<Vec<_>>().join(", ")
            )
        };
        let sql = format!(
            "SELECT DISTINCT entity_value FROM memory_entities e JOIN memories m ON e.memory_id = m.id WHERE m.project = ?1
             AND (m.expires_at IS NULL OR ifnull(julianday(m.expires_at) > julianday('now'), 1))
             AND instr(m.tags, '\"superseded\"') = 0 AND {} LIMIT {}",
            kind_filter, limit
        );
        let mut params: Vec<&dyn rusqlite::types::ToSql> = vec![&project as &dyn rusqlite::types::ToSql];
        params.extend(kinds.iter().map(|kind| kind as &dyn rusqlite::types::ToSql));
        let Ok(mut stmt) = self.conn.prepare(&sql) else {
            return Vec::new();
        };
        let values = match stmt.query_map(params.as_slice(), |r| r.get::<_, String>(0)) {
            Ok(rows) => rows.flatten().collect(),
            Err(_) => Vec::new(),
        };
        values
    }

    fn recent_project_contents(&self, project: &str, days: u32, limit: usize) -> Result<Vec<String>, String> {
        let sql = format!(
            "SELECT content, kind, metadata FROM memories WHERE project = ?1 AND updated_at > datetime('now', ?2)
             AND (expires_at IS NULL OR ifnull(julianday(expires_at) > julianday('now'), 1))
             AND instr(tags, '\"superseded\"') = 0 ORDER BY updated_at DESC LIMIT {}",
            limit
        );
        let failed = |e: rusqlite::Error| format!("Recent project contents: {}", e);
        let mut stmt = self.conn.prepare(&sql).map_err(failed)?;
        let window = format!("-{} days", days);
        let rows = stmt
            .query_map(params![project, window], |r| {
                let metadata: Option<String> = r.get(2)?;
                let metadata: Option<serde_json::Value> = metadata.and_then(|m| serde_json::from_str(&m).ok());
                Ok(vault::read_content(&r.get::<_, String>(1)?, r.get(0)?, metadata.as_ref()))
            })
            .map_err(failed)?;
        rows.collect::<Result<_, _>>().map_err(failed)
    }

    fn important_memories(&self, min_importance: i32, project: Option<&str>, limit: usize) -> Result<Vec<Memory>, String> {
        let sql = format!(
            "SELECT {} FROM memories WHERE importance >= ?1 \
             AND (project IS NULL OR project = ?2) \
             AND (expires_at IS NULL OR ifnull(julianday(expires_at) > julianday('now'), 1)) \
             AND instr(tags, '\"superseded\"') = 0 \
             ORDER BY importance DESC, updated_at DESC, id LIMIT {}",
            MEMORY_COLUMNS, limit
        );
        let mut stmt = self.conn.prepare(&sql).map_err(|e| format!("Recall critical: {}", e))?;
        let rows = stmt
            .query_map(params![min_importance, project], |r| Ok(row_to_memory(r)))
            .map_err(|e| format!("Recall critical: {}", e))?;
        rows.collect::<Result<_, _>>().map_err(|e| format!("Recall critical: {}", e))
    }

    fn pinned_memories(&self) -> Result<Vec<Memory>, String> {
        // Tags are a JSON array of strings: match the whole tag, quotes
        // included, so `unpinned` is not taken for `pinned`.
        let sql = format!(
            "SELECT {} FROM memories WHERE instr(tags, '\"pinned\"') > 0 AND instr(tags, '\"superseded\"') = 0
             AND (expires_at IS NULL OR ifnull(julianday(expires_at) > julianday('now'), 1))
             ORDER BY importance DESC, updated_at DESC, id",
            MEMORY_COLUMNS
        );
        let mut stmt = self.conn.prepare(&sql).map_err(|e| format!("Recall pinned: {}", e))?;
        let rows = stmt
            .query_map([], |r| Ok(row_to_memory(r)))
            .map_err(|e| format!("Recall pinned: {}", e))?;
        rows.collect::<Result<_, _>>().map_err(|e| format!("Recall pinned: {}", e))
    }

    fn memory_count(&self, kind: Option<&str>) -> i64 {
        match kind {
            Some(k) => self
                .conn
                .query_row("SELECT COUNT(*) FROM memories WHERE kind = ?1", params![k], |r| r.get(0))
                .unwrap_or(0),
            None => self
                .conn
                .query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0))
                .unwrap_or(0),
        }
    }

    fn project_count(&self) -> i64 {
        self.conn
            .query_row("SELECT COUNT(*) FROM projects", [], |r| r.get(0))
            .unwrap_or(0)
    }

    fn expire_memories(&self) {
        let _ = self.cleanup_expired();
    }

    fn record_access(&self, ids: &[String]) {
        // Deferred to the embed worker so the hot search path never holds
        // the WAL writer lock; it drains the queue every ~2 s in one UPDATE.
        for id in ids {
            queue_access_update(id.clone());
        }
    }
}
