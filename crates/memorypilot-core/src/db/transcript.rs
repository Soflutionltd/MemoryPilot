use uuid::Uuid;

use super::{BulkItem, Database, MemoryScope, TranscriptAddReport};

include!("distillation.rs");

/// Long fenced code blocks and agent self-narration are the bulk of a raw
/// transcript but almost never what a later recall needs (the distilled
/// memories keep the decisions; the repo keeps the code). They are trimmed
/// before chunking: a code block keeps its first ~220 characters plus a
/// marker, narration sentences ("Let me check…", "Je vais regarder…") are
/// dropped. Line structure ("user:" / "assistant:") is preserved.
/// `MEMORYPILOT_TRANSCRIPT_COMPACT=off` disables it.
pub(crate) fn compact_raw_transcript(content: &str) -> String {
    if std::env::var("MEMORYPILOT_TRANSCRIPT_COMPACT")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "off" | "0" | "false"))
        .unwrap_or(false)
    {
        return content.to_string();
    }
    const CODE_KEEP: usize = 220;
    const CODE_MAX: usize = 420;

    // 1. Fenced code blocks (may span lines).
    let mut out = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(start) = rest.find("```") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 3..];
        let (block, tail, closed) = match after.find("```") {
            Some(end) => (&rest[start..start + 3 + end + 3], &after[end + 3..], true),
            None => (&rest[start..], "", false),
        };
        let chars = block.chars().count();
        if chars > CODE_MAX {
            let kept: String = block.chars().take(CODE_KEEP).collect();
            out.push_str(kept.trim_end());
            out.push_str(&format!(" … [code omis : {} caractères]", chars - CODE_KEEP));
            if closed {
                out.push_str(" ```");
            }
        } else {
            out.push_str(block);
        }
        rest = tail;
    }
    out.push_str(rest);

    // 2. Agent narration sentences, line by line.
    const NARRATION: &[&str] = &[
        "let me ", "now i ", "now let", "i'm going to", "i am going to", "i'm realizing",
        "i'm thinking", "i'll ", "i will ", "i need to ", "i should ", "okay, so", "okay, let",
        "alright", "let's check", "let's see", "let's look", "je vais ", "voyons", "maintenant je",
    ];
    let mut result = String::with_capacity(out.len());
    for (index, line) in out.split('\n').enumerate() {
        if index > 0 {
            result.push('\n');
        }
        let mut kept: Vec<&str> = Vec::new();
        let mut start = 0;
        let bytes = line.as_bytes();
        for i in 0..bytes.len() {
            let end_of_sentence = matches!(bytes[i], b'.' | b'!' | b'?')
                && (i + 1 == bytes.len() || bytes[i + 1] == b' ');
            if end_of_sentence || i + 1 == bytes.len() {
                let sentence = &line[start..=i];
                let trimmed = sentence.trim_start();
                // Keep the role prefix ("assistant: Let me...") but drop the narration after it.
                let (prefix, body) = match trimmed.find(": ") {
                    Some(p) if p <= 10 && trimmed[..p].chars().all(|c| c.is_ascii_alphabetic()) => {
                        (&trimmed[..p + 2], &trimmed[p + 2..])
                    }
                    _ => ("", trimmed),
                };
                let lower = body.trim_start().to_lowercase();
                if NARRATION.iter().any(|n| lower.starts_with(n)) && !body.contains('`') {
                    if !prefix.is_empty() {
                        kept.push(prefix.trim_end());
                    }
                } else {
                    kept.push(sentence.trim());
                }
                start = i + 1;
            }
        }
        result.push_str(&kept.join(" "));
    }
    result
}

impl Database {
    fn split_transcript_chunks(content: &str, chunk_size: usize) -> Vec<String> {
        crate::splitter::split_memory_text(content, chunk_size)
    }

    pub fn add_transcript(
        &self,
        content: &str,
        project: Option<&str>,
        tags: &[String],
        source: &str,
        scope: &MemoryScope,
        distill: bool,
    ) -> Result<TranscriptAddReport, String> {
        let transcript_id = Uuid::new_v4().to_string();
        let compacted = compact_raw_transcript(content);
        let chunks = Self::split_transcript_chunks(&compacted, 2000);

        let transcript_items = chunks
            .iter()
            .enumerate()
            .map(|(index, chunk)| BulkItem {
                content: chunk.clone(),
                kind: "transcript".to_string(),
                project: project.map(String::from),
                tags: Some(tags.to_vec()),
                source: source.to_string(),
                importance: Some(3),
                expires_at: None,
                metadata: Some(serde_json::json!({
                    "transcript_id": transcript_id,
                    "chunk_index": index,
                    "total_chunks": chunks.len()
                })),
                session_id: scope.session_id.clone(),
                thread_id: scope.thread_id.clone(),
                window_id: scope.window_id.clone(),
            })
            .collect::<Vec<_>>();

        let (chunk_added, chunk_merged, chunk_skipped) =
            match self.add_memories_bulk(&transcript_items) {
                Ok((added, merged, skipped)) => (added.len(), merged, skipped),
                Err(error) => return Err(error),
            };

        let distilled_items = if distill {
            Self::distill_transcript_memories(content, project, tags, source, &transcript_id, scope)
        } else {
            Vec::new()
        };
        let distilled_candidates = distilled_items.len();
        let (distilled_added, distilled_merged, distilled_skipped) = if distilled_items.is_empty() {
            (0, 0, 0)
        } else {
            match self.add_memories_bulk(&distilled_items) {
                Ok((added, merged, skipped)) => (added.len(), merged, skipped),
                Err(error) => return Err(error),
            }
        };

        Ok(TranscriptAddReport {
            transcript_id,
            chunks_total: chunks.len(),
            chunk_added,
            chunk_merged,
            chunk_skipped,
            distilled_candidates,
            distilled_added,
            distilled_merged,
            distilled_skipped,
        })
    }

    pub fn ingest_session_transcript(
        &self,
        content: &str,
        project: Option<&str>,
        tags: &[String],
        source: &str,
        scope: &MemoryScope,
        store_raw_transcript: bool,
    ) -> Result<TranscriptAddReport, String> {
        if store_raw_transcript {
            return self.add_transcript(content, project, tags, source, scope, true);
        }

        let transcript_id = Uuid::new_v4().to_string();
        let distilled_items = Self::distill_transcript_memories(
            content,
            project,
            tags,
            source,
            &transcript_id,
            scope,
        );
        let distilled_candidates = distilled_items.len();
        let (distilled_added, distilled_merged, distilled_skipped) = if distilled_items.is_empty() {
            (0, 0, 0)
        } else {
            match self.add_memories_bulk(&distilled_items) {
                Ok((added, merged, skipped)) => (added.len(), merged, skipped),
                Err(error) => return Err(error),
            }
        };

        Ok(TranscriptAddReport {
            transcript_id,
            chunks_total: 0,
            chunk_added: 0,
            chunk_merged: 0,
            chunk_skipped: 0,
            distilled_candidates,
            distilled_added,
            distilled_merged,
            distilled_skipped,
        })
    }
}

impl Database {
    /// Archive old raw transcripts. The raw chunks are written to a JSONL
    /// file under `~/.MemoryPilot/archive/` (nothing is lost, re-importable)
    /// and removed from the live index, where they are noise for recall.
    /// Optional `distill` first extracts rule-based memories (off by default:
    /// on long agent logs the heuristics mostly pick up tool chatter).
    /// Dry run by default.
    pub fn archive_transcripts(
        &self,
        min_age_days: i64,
        distill: bool,
        apply: bool,
    ) -> Result<serde_json::Value, String> {
        let age = min_age_days.max(30);
        let cutoff = (chrono::Utc::now() - chrono::Duration::days(age)).to_rfc3339();
        type Row = (String, String, Option<String>, String, String, i64, Option<String>, String);
        let rows: Vec<Row> = {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT id, content, project, tags, source, importance, metadata, created_at
                     FROM memories
                     WHERE kind = 'transcript' AND created_at < ?1
                       AND tags NOT LIKE '%pinned%'
                     ORDER BY created_at",
                )
                .map_err(|e| format!("archive prepare: {}", e))?;
            let rows = stmt
                .query_map(rusqlite::params![cutoff], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                })
                .map_err(|e| format!("archive query: {}", e))?;
            rows.flatten().collect()
        };

        let mut groups: std::collections::BTreeMap<String, Vec<(i64, usize)>> =
            std::collections::BTreeMap::new();
        for (i, row) in rows.iter().enumerate() {
            let meta: serde_json::Value = row
                .6
                .as_deref()
                .and_then(|m| serde_json::from_str(m).ok())
                .unwrap_or(serde_json::Value::Null);
            let tid = meta
                .get("transcript_id")
                .and_then(|v| v.as_str())
                .map(String::from)
                .unwrap_or_else(|| row.0.clone());
            let index = meta.get("chunk_index").and_then(|v| v.as_i64()).unwrap_or(0);
            groups.entry(tid).or_default().push((index, i));
        }

        let chars: usize = rows.iter().map(|r| r.1.len()).sum();
        let mut distilled = 0usize;
        let mut added = 0usize;
        if distill {
            for (tid, parts) in groups.iter_mut() {
                parts.sort_by_key(|p| p.0);
                let first = &rows[parts[0].1];
                let tags: Vec<String> = serde_json::from_str::<Vec<String>>(&first.3)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|t| t != "pinned")
                    .collect();
                let text = parts.iter().map(|p| rows[p.1].1.as_str()).collect::<Vec<_>>().join(" ");
                let items = Self::distill_transcript_memories(
                    &text,
                    first.2.as_deref(),
                    &tags,
                    "transcript-archive",
                    tid,
                    &MemoryScope::default(),
                );
                distilled += items.len();
                if apply && !items.is_empty() {
                    added += self.add_memories_bulk(&items)?.0.len();
                }
            }
        }

        let mut archive_file: Option<String> = None;
        if apply && !rows.is_empty() {
            let dir = crate::layout::dir(crate::layout::Area::Archive).ok_or("No home")?;
            std::fs::create_dir_all(&dir).map_err(|e| format!("archive dir: {}", e))?;
            let path = dir.join(format!(
                "transcripts-{}.jsonl",
                chrono::Utc::now().format("%Y%m%d-%H%M%S")
            ));
            let mut out = String::new();
            for r in &rows {
                out.push_str(
                    &serde_json::json!({
                        "id": r.0, "content": r.1, "project": r.2, "tags": r.3,
                        "source": r.4, "importance": r.5, "metadata": r.6, "created_at": r.7,
                    })
                    .to_string(),
                );
                out.push('\n');
            }
            std::fs::write(&path, out).map_err(|e| format!("archive write: {}", e))?;
            for r in &rows {
                self.delete_memory(&r.0)?;
            }
            archive_file = Some(path.display().to_string());
        }

        Ok(serde_json::json!({
            "applied": apply,
            "older_than_days": age,
            "transcripts": groups.len(),
            "chunks": rows.len(),
            "chars": chars,
            "distilled_candidates": distilled,
            "distilled_added": added,
            "archive_file": archive_file,
        }))
    }
}

#[cfg(test)]
mod compact_tests {
    use super::compact_raw_transcript;

    #[test]
    fn long_code_block_is_trimmed_short_one_kept() {
        let long = format!("Voici : ```rust {} ``` fin.", "let x = 1; ".repeat(80));
        let out = compact_raw_transcript(&long);
        assert!(out.contains("[code omis"));
        assert!(out.len() < long.len() / 2);
        let short = "Commande : ```npm run build``` ok.";
        assert_eq!(compact_raw_transcript(short), short);
    }

    #[test]
    fn narration_dropped_facts_kept() {
        let text = "assistant: Let me check the build. The build uses `cargo build --release`. Je vais regarder les logs. Le binaire est dans target/release.";
        let out = compact_raw_transcript(text);
        assert!(!out.contains("Let me check"));
        assert!(!out.contains("Je vais regarder"));
        assert!(out.contains("cargo build --release"));
        assert!(out.contains("Le binaire est dans target/release."));
        assert!(out.starts_with("assistant:"));
    }

    #[test]
    fn line_structure_preserved() {
        let text = "user: Salut.\nassistant: Let me look. Voici la réponse.";
        let out = compact_raw_transcript(text);
        assert_eq!(out.lines().count(), 2);
        assert!(out.lines().nth(1).unwrap().contains("Voici la réponse."));
    }
}
