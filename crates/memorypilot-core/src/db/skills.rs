//! Procedural memory: reusable "skills" mined from recurring procedures.
//!
//! Agents keep re-describing the same procedure ("déploiement Docix :
//! cd apps/web && npm run build puis wrangler pages deploy ..."), spread
//! over several memories written on different days. A skill folds such a
//! cluster into one actionable card: when to use it, the ordered steps,
//! the pitfalls, and where it came from.
//!
//! Fully local and deterministic, no LLM:
//! 1. candidates = memories with procedural signals (commands, step
//!    markers, procedure verbs), never transcripts / credentials;
//! 2. cluster per project by cosine (stored embeddings, union-find);
//! 3. keep clusters that recur (>= 3 memories, or >= 2 on distinct days);
//! 4. extract steps / pitfalls extractively from the members' sentences;
//! 5. upsert as `kind = "skill"` memories, matched to previous runs by
//!    source overlap so ids stay stable and re-runs are near no-ops.

use std::collections::{HashMap, HashSet};

use rusqlite::params;
use serde_json::{json, Value};

use super::{Database, MemoryScope};

include!("skill_rules.rs");

const AUTO_INTERVAL_SECS: i64 = 24 * 3600;
const AUTO_LAST_RUN_KEY: &str = "last_skill_extract_at";

impl Database {
    fn skill_candidates(&self, project: Option<&str>) -> Result<Vec<Candidate>, String> {
        let kinds = SOURCE_KINDS
            .iter()
            .map(|kind| format!("'{}'", kind))
            .collect::<Vec<_>>()
            .join(",");
        let mut sql = format!(
            "SELECT id, project, content, created_at, embedding FROM memories
             WHERE embedding IS NOT NULL AND kind IN ({}) AND length(content) >= 60
               AND (expires_at IS NULL OR ifnull(julianday(expires_at) > julianday(?1), 1))",
            kinds
        );
        let now = chrono::Utc::now().to_rfc3339();
        let canonical = project.and_then(Self::canonical_project_name);
        if canonical.is_some() {
            sql.push_str(" AND project = ?2");
        }
        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|error| format!("skills prepare: {}", error))?;
        let map_row = |row: &rusqlite::Row| -> rusqlite::Result<Candidate> {
            let blob: Vec<u8> = row.get(4)?;
            Ok(Candidate {
                id: row.get(0)?,
                project: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                content: row.get(2)?,
                created_at: row.get(3)?,
                vector: crate::embedding::blob_to_vec(&blob),
            })
        };
        let rows: Vec<Candidate> = match canonical.as_deref() {
            Some(p) => stmt
                .query_map(params![now, p], map_row)
                .map_err(|error| format!("skills query: {}", error))?
                .flatten()
                .collect(),
            None => stmt
                .query_map(params![now], map_row)
                .map_err(|error| format!("skills query: {}", error))?
                .flatten()
                .collect(),
        };
        let dim = crate::embedding::vector_dim();
        Ok(rows
            .into_iter()
            .filter(|c| {
                c.vector.len() == dim && procedural_score(&c.content) >= MIN_PROCEDURAL_SCORE
            })
            .collect())
    }

    /// Mine recurring procedures and upsert them as `skill` memories.
    /// `apply = false` only reports what would be written.
    pub fn extract_skills(&self, apply: bool, project: Option<&str>) -> Result<Value, String> {
        let candidates = self.skill_candidates(project)?;

        let drafts=Self::skill_drafts(&candidates);
        // Existing auto skills, matched by source overlap for stable ids.
        let mut existing: Vec<(String, HashSet<String>, bool)> = Vec::new();
        {
            let mut sql =
                "SELECT id, metadata, tags, project FROM memories WHERE kind = 'skill'".to_string();
            let canonical = project.and_then(Self::canonical_project_name);
            if canonical.is_some() {
                sql.push_str(" AND project = ?1");
            }
            let mut stmt = self
                .conn
                .prepare(&sql)
                .map_err(|error| format!("skills existing: {}", error))?;
            let map_row =
                |row: &rusqlite::Row| -> rusqlite::Result<(String, Option<String>, String)> {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                };
            let rows: Vec<(String, Option<String>, String)> = match canonical.as_deref() {
                Some(p) => stmt
                    .query_map(params![p], map_row)
                    .map_err(|e| e.to_string())?
                    .flatten()
                    .collect(),
                None => stmt
                    .query_map([], map_row)
                    .map_err(|e| e.to_string())?
                    .flatten()
                    .collect(),
            };
            for (id, metadata, tags) in rows {
                let meta: Value = metadata
                    .as_deref()
                    .and_then(|m| serde_json::from_str(m).ok())
                    .unwrap_or(Value::Null);
                if meta.get("auto").and_then(|v| v.as_bool()) != Some(true) {
                    continue; // hand-written skills are never touched
                }
                let sources: HashSet<String> = meta
                    .get("source_ids")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let pinned = tags.contains("pinned");
                existing.push((id, sources, pinned));
            }
        }

        let mut matched: HashSet<usize> = HashSet::new();
        let (mut added, mut updated, mut unchanged) = (0usize, 0usize, 0usize);
        let mut report_skills = Vec::new();
        for draft in &drafts {
            let draft_set: HashSet<String> = draft.source_ids.iter().cloned().collect();
            let best = existing
                .iter()
                .enumerate()
                .filter(|(i, _)| !matched.contains(i))
                .map(|(i, (_, sources, _))| {
                    let inter = sources.intersection(&draft_set).count() as f64;
                    let union = sources.union(&draft_set).count().max(1) as f64;
                    (i, inter / union)
                })
                .filter(|(_, jaccard)| *jaccard >= 0.34)
                .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));

            let metadata = json!({
                "auto": true,
                "title": draft.title,
                "source_ids": draft.source_ids,
                "occurrences": draft.occurrences,
                "first_seen": draft.first_seen,
                "last_seen": draft.last_seen,
            });
            let tags = vec!["skill".to_string(), "auto".to_string()];
            let mut id = None;
            let mut action = "add";
            if let Some((index, _)) = best {
                matched.insert(index);
                let existing_id = existing[index].0.clone();
                let current = self.get_memory(&existing_id)?;
                let same = current
                    .as_ref()
                    .map(|m| m.content == draft.content)
                    .unwrap_or(false);
                // Keep usage feedback (rate_skill) across re-extractions.
                let mut metadata = metadata.clone();
                let mut importance = 4;
                if let Some(prev) = current.as_ref().and_then(|m| m.metadata.as_ref()) {
                    for key in ["used", "failed", "last_used", "last_note"] {
                        if let Some(v) = prev.get(key) {
                            metadata[key] = v.clone();
                        }
                    }
                    importance = feedback_importance(prev);
                }
                let mut tags = tags.clone();
                if importance <= 2 {
                    tags.push("unreliable".to_string());
                }
                action = if same { "unchanged" } else { "update" };
                if apply && !same {
                    self.update_memory_full(&existing_id, &crate::db::MemoryEdit { content: Some(&draft.content), kind: Some(SKILL_KIND), tags: Some(&tags), importance: Some(importance), metadata: Some(&metadata), ..Default::default() })?;
                }
                if same {
                    unchanged += 1;
                } else {
                    updated += 1;
                }
                id = Some(existing_id);
            } else {
                if apply {
                    let (memory, _) = self.add_memory(&crate::db::NewMemory { content: &draft.content, kind: SKILL_KIND, project: if draft.project.is_empty() {
                            None
                        } else {
                            Some(draft.project.as_str())
                        }, tags: &tags, source: "memorypilot-skills", importance: 4, expires_at: None, metadata: Some(&metadata), scope: &MemoryScope::default() })?;
                    id = Some(memory.id);
                }
                added += 1;
            }
            report_skills.push(json!({
                "id": id,
                "action": action,
                "project": draft.project,
                "title": draft.title,
                "occurrences": draft.occurrences,
                "last_seen": draft.last_seen,
            }));
        }

        let mut removed = 0usize;
        for (index, (id, _, pinned)) in existing.iter().enumerate() {
            if matched.contains(&index) || *pinned {
                continue;
            }
            if apply {
                self.delete_memory(id)?;
            }
            removed += 1;
        }

        Ok(json!({
            "applied": apply,
            "candidates_scanned": candidates.len(),
            "skills": drafts.len(),
            "added": added,
            "updated": updated,
            "unchanged": unchanged,
            "removed_stale": removed,
            "items": report_skills,
        }))
    }

    /// Compact listing of skills (auto and hand-written).
    pub fn list_skills(&self, project: Option<&str>, limit: usize) -> Result<Value, String> {
        let (memories, total) =
            self.list_memories(project, Some(SKILL_KIND), None, limit.max(1), 0)?;
        let items: Vec<Value> = memories
            .iter()
            .map(|m| {
                let meta = m.metadata.clone().unwrap_or(Value::Null);
                json!({
                    "id": m.id,
                    "project": m.project,
                    "title": meta.get("title").and_then(|v| v.as_str())
                        .map(String::from)
                        .unwrap_or_else(|| title_of(&m.content)),
                    "occurrences": meta.get("occurrences"),
                    "last_seen": meta.get("last_seen"),
                    "auto": meta.get("auto").and_then(|v| v.as_bool()).unwrap_or(false),
                    "used": meta.get("used").and_then(|v| v.as_i64()).unwrap_or(0),
                    "failed": meta.get("failed").and_then(|v| v.as_i64()).unwrap_or(0),
                    "reliability": reliability(&meta),
                })
            })
            .collect();
        let mut items = items;
        items.sort_by(|a, b| {
            let key = |v: &Value| {
                (
                    v["reliability"].as_f64().unwrap_or(0.5),
                    v["occurrences"].as_i64().unwrap_or(0),
                )
            };
            key(b).partial_cmp(&key(a)).unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(json!({ "total": total, "skills": items }))
    }

    /// Usage feedback: the agent followed this skill and it worked (or not).
    /// Counters live in metadata and survive re-extraction; reliability
    /// orders `list_skills`, and repeated failures demote the skill
    /// (importance 2, tag `unreliable`) so recall stops pushing it.
    pub fn rate_skill(&self, id: &str, success: bool, note: Option<&str>) -> Result<Value, String> {
        let Some(memory) = self.get_memory(id)? else {
            return Err(format!("Skill not found: {}", id));
        };
        if memory.kind != SKILL_KIND {
            return Err(format!("Memory {} is a '{}', not a skill", id, memory.kind));
        }
        let mut meta = memory.metadata.clone().unwrap_or_else(|| json!({}));
        if !meta.is_object() {
            meta = json!({});
        }
        let key = if success { "used" } else { "failed" };
        let count = meta.get(key).and_then(|v| v.as_i64()).unwrap_or(0) + 1;
        meta[key] = json!(count);
        meta["last_used"] = json!(chrono::Utc::now().to_rfc3339());
        if let Some(n) = note.filter(|n| !n.trim().is_empty()) {
            meta["last_note"] = json!(clip(n, 300));
        }
        let importance = feedback_importance(&meta);
        let mut tags: Vec<String> = memory.tags.iter().filter(|t| t.as_str() != "unreliable").cloned().collect();
        if importance <= 2 {
            tags.push("unreliable".to_string());
        }
        self.update_memory_full(id, &crate::db::MemoryEdit { tags: Some(&tags), importance: Some(importance), metadata: Some(&meta), ..Default::default() })?;
        Ok(json!({
            "id": id,
            "used": meta.get("used").and_then(|v| v.as_i64()).unwrap_or(0),
            "failed": meta.get("failed").and_then(|v| v.as_i64()).unwrap_or(0),
            "reliability": reliability(&meta),
            "importance": importance,
            "unreliable": importance <= 2,
        }))
    }

    /// Full skill card plus short excerpts of the memories it came from.
    pub fn get_skill(&self, id: &str) -> Result<Option<Value>, String> {
        let Some(memory) = self.get_memory(id)? else {
            return Ok(None);
        };
        if memory.kind != SKILL_KIND {
            return Err(format!("Memory {} is a '{}', not a skill", id, memory.kind));
        }
        let meta = memory.metadata.clone().unwrap_or(Value::Null);
        let mut sources = Vec::new();
        if let Some(ids) = meta.get("source_ids").and_then(|v| v.as_array()) {
            for source_id in ids.iter().filter_map(|v| v.as_str()).take(10) {
                if let Some(source) = self.get_memory(source_id)? {
                    sources.push(json!({
                        "id": source.id,
                        "kind": source.kind,
                        "created_at": source.created_at,
                        "excerpt": clip(&source.content, 240),
                    }));
                }
            }
        }
        Ok(Some(json!({
            "id": memory.id,
            "project": memory.project,
            "content": memory.content,
            "metadata": meta,
            "sources": sources,
        })))
    }

    /// Daily automatic pass, throttled through the `config` table.
    pub(super) fn maybe_extract_skills(&self) {
        if std::env::var("MEMORYPILOT_SKILLS")
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "off" | "0" | "false"
                )
            })
            .unwrap_or(false)
        {
            return;
        }
        let now = chrono::Utc::now().timestamp();
        let last: i64 = self
            .conn
            .query_row(
                "SELECT value FROM config WHERE key=?1",
                params![AUTO_LAST_RUN_KEY],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .and_then(|raw| raw.parse().ok())
            .unwrap_or(0);
        if now - last < AUTO_INTERVAL_SECS {
            return;
        }
        let _ = self.conn.execute(
            "INSERT OR REPLACE INTO config (key, value) VALUES (?1, ?2)",
            params![AUTO_LAST_RUN_KEY, now.to_string()],
        );
        if let Ok(report) = self.extract_skills(true, None) {
            let added = report["added"].as_u64().unwrap_or(0);
            let updated = report["updated"].as_u64().unwrap_or(0);
            if added + updated > 0 {
                eprintln!(
                    "[MemoryPilot] Skills: {} new, {} updated from recurring procedures.",
                    added, updated
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn procedural_score_detects_commands_and_steps() {
        assert!(
            procedural_score(
                "Déploiement : cd apps/web && npm run build puis npx wrangler pages deploy"
            ) >= 3
        );
        assert!(procedural_score("Antoine préfère le café sans sucre") < MIN_PROCEDURAL_SCORE);
    }

    #[test]
    fn segments_split_steps_and_keep_code() {
        let parts = segments("Commande : `cd a && npm run build` puis `npx wrangler pages deploy`. NE PAS utiliser notegenius.");
        assert!(parts.iter().any(|p| p.contains("npm run build")));
        assert!(parts.iter().any(|p| p.contains("wrangler pages deploy")));
        assert!(parts.iter().any(|p| p.contains("NE PAS")));
    }

    #[test]
    fn strip_volatile_drops_dates_and_versions() {
        assert_eq!(strip_volatile("Déploiement du 2026-03-06"), "Déploiement");
        assert_eq!(strip_volatile("Slate 0.3.135 publiée"), "Slate publiée");
        assert_eq!(
            strip_volatile("PhotoPilot v1.5.17 publié"),
            "PhotoPilot publié"
        );
    }

    #[test]
    fn title_prefers_bracket_label() {
        assert_eq!(
            title_of("[CompressKit - Fix qpdf] Décision : signer"),
            "CompressKit - Fix qpdf"
        );
        assert_eq!(
            title_of("Déploiement Docix : projet docix"),
            "Déploiement Docix"
        );
    }
}
