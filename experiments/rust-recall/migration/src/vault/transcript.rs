//! Imported text is untrusted. Derived claims stay unverified until accepted.
use super::{clean, new_id, now, Details, Memory, Result, Scope, Session};
use serde::Deserialize;
use serde_json::{json, Value};

struct Database;
struct MemoryScope {
    session_id: Option<String>,
    thread_id: Option<String>,
    window_id: Option<String>,
}
include!("../../../../../crates/memorypilot-core/src/db/bulk_item.rs");
include!("../../../../../crates/memorypilot-core/src/db/distillation.rs");

impl Session<'_> {
    fn distill(
        &self,
        content: &str,
        project: &Scope,
        tag_list: &[String],
        origin: &str,
        args: &Value,
    ) -> Result<Vec<(Memory, Details)>> {
        let text = |key: &str| args[key].as_str().map(String::from);
        let scope = MemoryScope {
            session_id: text("session_id"),
            thread_id: text("thread_id"),
            window_id: text("window_id"),
        };
        let name = match project {
            Scope::Project(name) => Some(name.as_str()),
            Scope::Global => None,
        };
        let mut items = Vec::new();
        for candidate in Database::distill_transcript_memories(
            content, name, tag_list, &self.app, origin, &scope,
        ) {
            if self
                .list(false)
                .any(|m| &m.scope == project && m.content == candidate.content)
            {
                continue;
            }
            let mut meta = candidate.metadata.ok_or("Missing provenance")?;
            meta["session_id"] = json!(candidate.session_id);
            meta["thread_id"] = json!(candidate.thread_id);
            meta["window_id"] = json!(candidate.window_id);
            meta["status"] = json!("unverified");
            let record = Memory {
                id: new_id()?,
                kind: candidate.kind,
                scope: project.clone(),
                content: candidate.content,
                revision: 1,
                archived: false,
                status: Some("unverified".into()),
                superseded: false,
            };
            let details = Details {
                source: self.app.clone(),
                importance: candidate.importance.unwrap_or(3) as i64,
                tags: candidate.tags.unwrap_or_default().into_iter().collect(),
                meta: meta.to_string(),
                ..Details::default()
            };
            items.push((record, details));
        }
        Ok(items)
    }
    pub(super) fn transcript(&mut self, action: &str, args: &Value, scope: Scope) -> Result<Value> {
        if !self.allowed(&scope, true) {
            return Err("Unauthorized import".into());
        }
        let source = args["content"].as_str().ok_or("Missing transcript")?;
        let body = clean(source);
        let tags: Vec<String> =
            serde_json::from_value(args.get("tags").cloned().unwrap_or(json!([])))?;
        let origin = new_id()?;
        let mut items = if args["distill"] != false {
            self.distill(&body, &scope, &tags, &origin, args)?
        } else {
            Vec::new()
        };
        let extracted = items.len();
        if action == "add_transcript" || args["distill_only"] == false {
            let chunks = crate::chunker::split_text_chunks(&body, 2000);
            for (index, chunk) in chunks.iter().enumerate() {
                let mut raw = args.clone();
                raw["kind"] = json!("transcript");
                raw["content"] = json!(chunk);
                let (record, mut d) = self.addition(&raw)?;
                let mut meta: Value = serde_json::from_str(&d.meta)?;
                meta["transcript_id"] = json!(origin);
                meta["chunk_index"] = json!(index);
                meta["chunk_count"] = json!(chunks.len());
                d.meta = meta.to_string();
                items.push((record, d));
            }
        }
        let count = items.len();
        if count > 0 {
            self.batch(items)?;
        }
        Ok(json!({"transcript_id":origin,"chunks":count-extracted,"pending_review":extracted}))
    }
    pub(super) fn archive_transcripts(&mut self, args: &Value) -> Result<Value> {
        let age = args["min_age_days"].as_i64().unwrap_or(120);
        if age < 30 {
            return Err("Minimum age is 30 days".into());
        }
        let today = chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now());
        let mut writes = Vec::new();
        let mut archived = 0;
        for m in self
            .list(false)
            .filter(|m| m.kind == "transcript" && self.allowed(&m.scope, true))
        {
            let mut d = self
                .vault
                .state
                .details
                .get(&m.id)
                .ok_or("Missing provenance")?
                .clone();
            if d.tags.contains("pinned")
                || d.tags.contains("critical")
                || d.importance >= 5
                || (today - chrono::DateTime::parse_from_rfc3339(&d.created)?.to_utc()).num_days()
                    < age
            {
                continue;
            }
            if args["distill"] == true {
                let meta: Value = serde_json::from_str(&d.meta)?;
                writes.extend(self.distill(&m.content, &m.scope, &[], &m.id, &meta)?);
            }
            let mut archived_record = m.clone();
            archived_record.archived = true;
            archived_record.revision = m.revision.checked_add(1).ok_or("Revision overflow")?;
            d.updated = now();
            writes.push((archived_record, d));
            archived += 1;
        }
        let pending = writes.len() - archived;
        let apply = args["apply"] == true;
        if apply && !writes.is_empty() {
            self.batch(writes)?;
        }
        Ok(
            json!({"applied":apply,"matched":archived,"pending_review":pending,"permanent_deletions":0}),
        )
    }
}
