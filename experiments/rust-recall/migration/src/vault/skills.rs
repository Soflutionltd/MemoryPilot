use super::{new_id, now, Details, Memory, Result, Scope, Session};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
struct Database;
include!("../../../../../crates/memorypilot-core/src/db/similarity.rs");
include!("../../../../../crates/memorypilot-core/src/db/skill_rules.rs");

impl Session<'_> {
    pub(super) fn extract(&mut self, filter: Option<&Scope>, apply: bool) -> Result<Value> {
        let state = &self.vault.state;
        let mut candidates = Vec::new();
        let mut existing = Vec::new();
        for m in self
            .list(false)
            .filter(|m| m.reliable() && filter.is_none_or(|s| *s == m.scope))
        {
            let details = state.details.get(&m.id).ok_or("Missing provenance")?;
            if m.kind == SKILL_KIND {
                let meta: Value = serde_json::from_str(&details.meta)?;
                if meta["auto"] == true {
                    let ids: HashSet<String> = serde_json::from_value(meta["source_ids"].clone())?;
                    existing.push((m, details, meta, ids));
                }
                continue;
            }
            if !SOURCE_KINDS.contains(&m.kind.as_str())
                || procedural_score(&m.content) < MIN_PROCEDURAL_SCORE
                || details.tags.contains("distilled") && m.status.as_deref() != Some("verified")
            {
                continue;
            }
            let Some(blob) = state.vectors.get(&m.id) else {
                continue;
            };
            if blob.len() != 772 {
                return Err("Invalid embedding".into());
            }
            let scale = f32::from_le_bytes(blob[..4].try_into()?);
            if !scale.is_finite() || scale <= 0. {
                return Err("Invalid scale".into());
            }
            chrono::DateTime::parse_from_rfc3339(&details.created)?;
            candidates.push(Candidate {
                id: m.id.clone(),
                project: match &m.scope {
                    Scope::Project(name) => name.clone(),
                    Scope::Global => String::new(),
                },
                content: m.content.clone(),
                created_at: details.created.clone(),
                vector: blob[4..].iter().map(|b| *b as i8 as f32 * scale).collect(),
            });
        }
        let drafts = Database::skill_drafts(&candidates);
        let mut matches = HashSet::new();
        let mut writes = Vec::new();
        let mut proposals = Vec::new();
        for draft in drafts {
            let scope = if draft.project.is_empty() {
                Scope::Global
            } else {
                Scope::Project(draft.project)
            };
            let prior = existing
                .iter()
                .filter(|(m, _, _, _)| m.scope == scope)
                .map(|row| {
                    (
                        draft
                            .source_ids
                            .iter()
                            .filter(|id| row.3.contains(*id))
                            .count(),
                        row,
                    )
                })
                .filter(|(n, row)| *n > 0 && n * 2 >= row.3.len().min(draft.source_ids.len()))
                .max_by_key(|r| r.0);
            let (mut record, mut details, mut meta) = if let Some((_, (m, d, meta, _))) = prior {
                if !matches.insert(m.id.clone())
                    || m.content == draft.content
                    || d.tags.contains("pinned")
                    || d.tags.contains("critical")
                {
                    continue;
                }
                let mut next = (*m).clone();
                next.revision = next.revision.checked_add(1).ok_or("Revision overflow")?;
                (next, (*d).clone(), meta.clone())
            } else {
                (
                    Memory {
                        id: new_id()?,
                        scope,
                        content: String::new(),
                        kind: SKILL_KIND.into(),
                        revision: 1,
                        archived: false,
                        status: None,
                        superseded: false,
                    },
                    Details {
                        importance: 4,
                        source: self.app.clone(),
                        tags: ["skill".into(), "auto".into()].into_iter().collect(),
                        ..Details::default()
                    },
                    json!({}),
                )
            };
            record.content = draft.content;
            proposals.push(json!({"title":draft.title,"sources":draft.source_ids,"occurrences":draft.occurrences}));
            meta["auto"] = json!(true);
            meta["title"] = json!(draft.title);
            meta["first_seen"] = json!(draft.first_seen);
            meta["last_seen"] = json!(draft.last_seen);
            meta["source_ids"] = json!(draft.source_ids);
            meta["occurrences"] = json!(draft.occurrences);
            details.meta = meta.to_string();
            details.updated = now();
            writes.push((record, details));
        }
        let written = if apply && !writes.is_empty() {
            self.batch(writes)?["count"].clone()
        } else {
            json!(0)
        };
        Ok(json!({"proposals":proposals,"written":written,"candidates":candidates.len()}))
    }
}
