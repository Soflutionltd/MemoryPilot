//! What changed in the store since a date.
//!
//! `memory_changes` is written by triggers on `memories` (migration 3), so
//! every path that adds, edits or removes a memory is recorded, whatever
//! the code that did it. A row names the memory, never its text: a deleted
//! memory leaves no copy of what it said.

use super::*;
use chrono::DateTime;

/// Characters of a memory shown with its change.
const SNIPPET_CHARS: usize = 200;

/// One recorded change, oldest first in a listing.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct MemoryChange {
    pub at: String,
    /// `added`, `updated`, `superseded`, `archived` or `deleted`.
    pub action: String,
    pub memory_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// The agent that wrote the memory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The memory that took its place, for `superseded` and `archived`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replaced_by: Option<String>,
    /// The start of the memory as it reads now; absent once it is gone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// The conversation the memory was written in, when it was noted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
}

/// The journal's timestamp format: UTC, milliseconds, `Z`. Fixed width, so
/// two of them compare as text.
pub fn journal_time(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn snippet(content: &str) -> String {
    let mut cut: String = content.chars().take(SNIPPET_CHARS).collect();
    if content.chars().count() > SNIPPET_CHARS {
        cut.push('…');
    }
    cut
}

impl Database {
    /// Changes recorded after `since`, oldest first, at most `limit` (the
    /// latest ones when there are more), with the total found. `project`
    /// and `sources` (the authors, compared without case) narrow them.
    pub fn changes_since(
        &self,
        since: DateTime<Utc>,
        project: Option<&str>,
        sources: &[String],
        limit: usize,
    ) -> Result<(Vec<MemoryChange>, usize), String> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT c.at, c.action, c.memory_id, c.kind, c.project, c.source, c.replaced_by, m.content, m.metadata, m.kind
                 FROM memory_changes c LEFT JOIN memories m ON m.id = c.memory_id
                 WHERE c.at > ?1 AND (?2 IS NULL OR c.project = ?2)
                 ORDER BY c.seq",
            )
            .map_err(|error| format!("Changes: {}", error))?;
        let rows = statement
            .query_map(params![journal_time(since), project], |row| {
                let content: Option<String> = row.get(7)?;
                let metadata: Option<String> = row.get(8)?;
                let kind: Option<String> = row.get(9)?;
                let metadata = metadata.and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
                let conversation_id = metadata.as_ref().and_then(|metadata| metadata["origin"]["conversation_id"].as_str().map(String::from));
                // As every other read shows it: a credential by its masked label.
                let content = content.map(|raw| vault::read_content(kind.as_deref().unwrap_or_default(), raw, metadata.as_ref()));
                Ok(MemoryChange {
                    at: row.get(0)?,
                    action: row.get(1)?,
                    memory_id: row.get(2)?,
                    kind: row.get(3)?,
                    project: row.get(4)?,
                    source: row.get(5)?,
                    replaced_by: row.get(6)?,
                    content: content.as_deref().map(snippet),
                    conversation_id,
                })
            })
            .map_err(|error| format!("Changes: {}", error))?;
        let mut changes = Vec::new();
        for row in rows {
            let change = row.map_err(|error| format!("Changes: {}", error))?;
            let wanted = sources.is_empty()
                || change.source.as_deref().is_some_and(|author| sources.iter().any(|source| source.eq_ignore_ascii_case(author)));
            if wanted {
                changes.push(change);
            }
        }
        let total = changes.len();
        if total > limit {
            changes.drain(..total - limit);
        }
        Ok((changes, total))
    }
}

// The event log is independent of the current text. Only a live, same-project
// row unlocks its versions; the caller must explicitly request each page.
impl Database {
    pub fn revision_page(
        &self,
        id: &str,
        before: Option<i64>,
        limit: usize,
        revision: Option<i64>,
    ) -> Result<serde_json::Value, String> {
        if !(1..=10).contains(&limit) || before.is_some_and(|seq| seq <= 0) || revision.is_some_and(|seq| seq <= 0) {
            return Err("Invalid revision cursor or page size".into());
        }
        let mut statement=self.conn.prepare(
            "SELECT r.seq,r.recorded_at,r.effective_at,r.kind,r.content,r.source,r.origin,r.status,r.successor,r.event
             FROM memory_revisions r JOIN memories m ON m.id=r.memory_id
             WHERE r.memory_id=?1 AND m.kind NOT IN ('credential','transcript')
             AND r.project IS m.project AND (?2 IS NULL OR r.seq<?2) AND (?3 IS NULL OR r.seq=?3)
             ORDER BY r.seq DESC LIMIT ?4").map_err(|error| error.to_string())?;
        let rows = statement
            .query_map(params![id, before, revision, limit as i64 + 1], |row| {
                let text: String = row.get(4)?;
                let clean = crate::secrets::redact(&text);
                let origin: Option<String> = row.get(6)?;
                let body = if revision.is_some() {
                    clean.into_owned()
                } else {
                    snippet(&clean)
                };
                Ok(
                    serde_json::json!({"revision":row.get::<_,i64>(0)?,"recorded_at":row.get::<_,String>(1)?,
                "effective_at":row.get::<_,String>(2)?,"kind":row.get::<_,String>(3)?,
                "text":body,"original_source":row.get::<_,String>(5)?,
                "provenance":if origin.is_some(){"reference_only"}else{"no_explicit_conversation_reference"},
                "conversation_id":origin,"status":row.get::<_,Option<String>>(7)?,
                "replaced_by":row.get::<_,Option<String>>(8)?,"event":row.get::<_,String>(9)?}),
                )
            })
            .map_err(|error| error.to_string())?;
        let mut entries = rows.collect::<Result<Vec<_>, _>>().map_err(|error| error.to_string())?;
        let next = if entries.len() > limit {
            entries.truncate(limit);
            entries.last().and_then(|entry| entry["revision"].as_i64())
        } else {
            None
        };
        Ok(
            serde_json::json!({"id":id,"history":entries,"next_before":next,"preview":revision.is_none(),"untrusted_history":true}),
        )
    }
}
