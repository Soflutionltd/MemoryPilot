//! Conversation index: finds a past conversation (Cursor, Claude Code,
//! Claude desktop agent sessions, and claude.ai or Gemini conversations an
//! importer pushes) from a vague, spoken description, and
//! the commits, files and projects it touched.
//!
//! Sources are read in place and read-only. Messages are indexed as
//! said; nothing is summarised into memories, which is what polluted
//! recall when transcripts were distilled automatically.

pub mod actions;
pub mod archive;
pub mod claude;
pub mod coverage;
pub mod cursor;
pub mod imported;
pub mod search;
pub mod store;
pub mod submissions;
pub mod text;

pub use search::{ConversationHit, ConversationMessage, SearchOptions};
pub use store::ConversationStore;

use std::time::{Duration, Instant};
#[cfg(test)]
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone)]
pub struct Message {
    pub key: String,
    pub role: Role,
    pub at: Option<String>,
    pub order: Option<usize>,
    pub text: String,
    /// What the agent did in this message, one line per tool call that
    /// reaches outside or changes something (see `actions`).
    pub actions: Vec<String>,
}

/// One conversation as a source describes it. `origin_id` is the unit
/// the source stores (a Cursor composer, a Claude session file);
/// `root_id` is the conversation the user had, which differs for Cursor
/// sub-agents.
#[derive(Debug, Clone)]
pub struct SourceConversation {
    pub origin_id: String,
    pub root_id: String,
    pub tool: &'static str,
    pub title: Option<String>,
    pub workspace: Option<String>,
    pub created_at: Option<String>,
    pub version: String,
    pub source_path: Option<String>,
}

/// Normalises a source timestamp to RFC 3339 UTC with milliseconds, so
/// that string order is time order.
pub fn fold_timestamp(raw: &str) -> Option<String> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|at| at.with_timezone(&chrono::Utc).to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

#[derive(Debug, Default, serde::Serialize)]
pub struct SyncReport {
    pub origins_checked: usize,
    pub origins_updated: usize,
    pub messages_written: usize,
    pub errors: Vec<String>,
    /// Files, folders or lines left out of the index, and why.
    pub skipped: Vec<String>,
    pub timed_out: bool,
    pub elapsed_ms: u128,
}

pub struct SyncOptions {
    pub budget: Option<Duration>,
}

/// Brings the index up to date with every source. Unchanged origins cost
/// one version comparison; changed ones only read their new messages.
pub fn sync(store: &mut ConversationStore, options: &SyncOptions) -> SyncReport {
    let started = Instant::now();
    let mut report = SyncReport::default();
    let over_budget = |report: &mut SyncReport| -> bool {
        let over = options.budget.is_some_and(|budget| started.elapsed() > budget);
        report.timed_out |= over;
        over
    };

    match cursor::default_store_path() {
        Some(path) => {
            if let Err(error) = sync_cursor(store, &path, &mut report, &over_budget) {
                report.errors.push(error);
            }
        }
        // Cursor's store is gone: its conversations come from their archive.
        None => {
            if let Some(dir) = archive::default_dir().filter(|dir| dir.is_dir()) {
                sync_archive(store, &dir, &mut report, &over_budget);
            }
        }
    }
    if !over_budget(&mut report) {
        sync_claude(store, &mut report, &over_budget);
    }
    report.elapsed_ms = started.elapsed().as_millis();
    store.record_sync(&report, chrono::Utc::now());
    report
}

fn hash_key(key: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in key.bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn sync_cursor(
    store: &mut ConversationStore,
    path: &std::path::Path,
    report: &mut SyncReport,
    over_budget: &dyn Fn(&mut SyncReport) -> bool,
) -> Result<(), String> {
    let conn = cursor::open(path)?;
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let mut composers = cursor::list_composers(&conn)?;
    // Main conversations first, so sub-agents attach to a titled row.
    composers.sort_by_key(|c| c.conversation.origin_id != c.conversation.root_id);
    for composer in &composers {
        if over_budget(report) {
            return Ok(());
        }
        report.origins_checked += 1;
        let source = &composer.conversation;
        let is_main = source.origin_id == source.root_id;
        if store.origin_version(&source.origin_id)?.as_deref() == Some(source.version.as_str()) {
            // Read before and nothing in it: opened, never written in.
            if is_main && store.seen_hashes(&source.origin_id)?.is_empty() {
                store.forget_silent_days(&source.root_id, &Default::default(), &today)?;
            }
            continue;
        }
        let ids = cursor::bubble_ids(&conn, &source.origin_id)?;
        let mut seen = store.seen_hashes(&source.origin_id)?;
        seen.sort_unstable();
        let fresh: Vec<String> = ids
            .iter()
            .filter(|id| seen.binary_search(&hash_key(id)).is_err())
            .cloned()
            .collect();
        let messages = cursor::read_messages(&conn, composer, &fresh)?;
        // The last turn may still be streaming: its messages stay unseen
        // so the next sync reads their final text. Without a request in
        // the batch, the whole batch continues the stored last turn.
        let turn_start = messages.iter().rposition(|m| m.role == Role::User).unwrap_or(0);
        let open_turn: Vec<u64> = messages[turn_start..].iter().map(|m| hash_key(&m.key)).collect();
        let mut all_seen: Vec<u64> = ids
            .iter()
            .map(|id| hash_key(id))
            .filter(|hash| !open_turn.contains(hash))
            .collect();
        all_seen.sort_unstable();
        all_seen.dedup();
        report.messages_written += store.apply(source, is_main, &messages, &all_seen)?;
        report.origins_updated += 1;
        // Cursor notes a session when the window opens: one where nothing
        // was ever written is not a conversation the index lost.
        if is_main && ids.is_empty() {
            store.forget_silent_days(&source.root_id, &Default::default(), &today)?;
        }
    }
    Ok(())
}

/// Indexes the archived Cursor conversations under the ids and message
/// keys the live store gave them, so nothing already indexed is doubled.
pub fn sync_archive(
    store: &mut ConversationStore,
    dir: &std::path::Path,
    report: &mut SyncReport,
    over_budget: &dyn Fn(&mut SyncReport) -> bool,
) {
    let (conversations, errors) = archive::read_archive(dir);
    report.errors.extend(errors);
    for conversation in &conversations {
        let mut read = false;
        for (source, messages) in &conversation.threads {
            if over_budget(report) {
                return;
            }
            report.origins_checked += 1;
            match store.origin_version(&source.origin_id) {
                Ok(Some(version)) if version == source.version => continue,
                Ok(_) => {}
                Err(error) => {
                    report.errors.push(error);
                    continue;
                }
            }
            let mut seen: Vec<u64> = messages.iter().map(|message| hash_key(&message.key)).collect();
            seen.sort_unstable();
            match store.apply(source, source.origin_id == source.root_id, messages, &seen) {
                Ok(written) => {
                    report.messages_written += written;
                    report.origins_updated += 1;
                    read = true;
                }
                Err(error) => report.errors.push(error),
            }
        }
        // Once, when the conversation enters the index: a project given to
        // it since (a rename, a merge) is never overwritten by the archive.
        if read {
            if let Err(error) = store.set_identity(&conversation.id, conversation.project.as_deref(), conversation.workspace.as_deref(), true) {
                report.errors.push(error);
            }
        }
    }
}

fn sync_claude(
    store: &mut ConversationStore,
    report: &mut SyncReport,
    over_budget: &dyn Fn(&mut SyncReport) -> bool,
) {
    sync_claude_roots(store, &claude::default_roots(), report, over_budget);
}

fn sync_claude_roots(
    store: &mut ConversationStore,
    roots: &[std::path::PathBuf],
    report: &mut SyncReport,
    over_budget: &dyn Fn(&mut SyncReport) -> bool,
) {
    if roots.is_empty() {
        return;
    }
    let titles = claude::desktop_titles(roots);
    let (files, skipped) = claude::list_sessions(roots);
    report.skipped.extend(skipped);
    let known: std::collections::HashSet<String> = files.iter().map(|file| file.id.clone()).collect();
    for file in &files {
        if over_budget(report) {
            return;
        }
        report.origins_checked += 1;
        let origin = if file.id.is_empty() { None } else { Some(file.id.as_str()) };
        if let Some(origin) = origin {
            match store.origin_version(origin) {
                Ok(Some(version)) if version == file.version => continue,
                Ok(_) => {}
                Err(error) => {
                    report.errors.push(error);
                    continue;
                }
            }
        }
        let session = match claude::read_session(file, &titles, &known) {
            Ok(session) => session,
            Err(error) => {
                report.errors.push(error);
                continue;
            }
        };
        if session.unreadable_lines > 0 {
            report.skipped.push(format!(
                "Claude session {}: {} lines are not JSON and were left out",
                file.path.display(),
                session.unreadable_lines
            ));
        }
        let source = &session.conversation;
        if origin.is_none() {
            match store.origin_version(&source.origin_id) {
                Ok(Some(version)) if version == source.version => continue,
                Ok(_) => {}
                Err(error) => {
                    report.errors.push(error);
                    continue;
                }
            }
        }
        let mut seen: Vec<u64> = session.messages.iter().map(|m| hash_key(&m.key)).collect();
        seen.sort_unstable();
        match store.apply(source, true, &session.messages, &seen) {
            Ok(written) => {
                report.messages_written += written;
                report.origins_updated += 1;
            }
            Err(error) => {
                report.errors.push(error);
                continue;
            }
        }
        let kept: std::collections::HashSet<&str> = session.messages.iter().map(|m| m.key.as_str()).collect();
        if let Err(error) = store.prune_origin(source, &kept) {
            report.errors.push(error);
        }
        // The file was read to its end: a day it says nothing on was a
        // session opened and left, not a conversation the index lost.
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        if let Err(error) = store.forget_silent_days(&source.root_id, &session.days, &today) {
            report.errors.push(error);
        }
    }
}

/// Embeds pending messages in batches until none are left or the budget
/// runs out. Returns how many were embedded.
pub fn embed_pending(store: &mut ConversationStore, budget: Option<Duration>) -> Result<usize, String> {
    let started = Instant::now();
    let mut done = 0;
    loop {
        if budget.is_some_and(|b| started.elapsed() > b) {
            return Ok(done);
        }
        let batch = store.pending_embeddings(32)?;
        if batch.is_empty() {
            return Ok(done);
        }
        let texts: Vec<&str> = batch.iter().map(|(_, text)| text.as_str()).collect();
        let vectors = crate::embedding::embed_batch(&texts);
        if vectors.len() != batch.len() {
            return Err(format!("Embedding batch returned {} vectors for {} texts", vectors.len(), batch.len()));
        }
        let rows: Vec<(i64, Vec<u8>)> = batch
            .iter()
            .zip(vectors.iter())
            .map(|((id, _), vector)| (*id, crate::embedding::quantize_to_blob(vector)))
            .collect();
        store.store_embeddings(&rows)?;
        done += rows.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(kind: &str, uuid: &str, session: &str, at: &str, text: &str) -> String {
        let content = if kind == "user" {
            serde_json::json!(text)
        } else {
            serde_json::json!([{ "type": "text", "text": text }])
        };
        format!(
            "{}\n",
            serde_json::json!({
                "type": kind, "uuid": uuid, "sessionId": session, "cwd": "/work/courly",
                "timestamp": at, "message": { "content": content }
            })
        )
    }

    /// A session resumed from another starts with the lines of that one,
    /// under its id. It used to be indexed under that id: its own id
    /// stayed unknown, and both files took turns on one origin.
    #[test]
    fn a_resumed_claude_session_is_indexed_under_its_own_id() {
        let dir = std::env::temp_dir().join(format!("mp-resumed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first_dir = dir.join("projects/-work-courly-worktree");
        let resumed_dir = dir.join("projects/-work-courly");
        std::fs::create_dir_all(&first_dir).unwrap();
        std::fs::create_dir_all(&resumed_dir).unwrap();
        let earlier = [
            line("user", "u1", "first", "2026-11-16T17:29:03Z", "Prépare la page des tarifs de Courly"),
            line("assistant", "a1", "first", "2026-11-16T17:30:00Z", "La page des tarifs est prête avec les trois forfaits, le mensuel, l'annuel et l'offre équipe."),
        ]
        .concat();
        std::fs::write(first_dir.join("first.jsonl"), &earlier).unwrap();
        let own = [
            line("user", "u2", "resumed", "2026-11-19T09:00:00Z", "Ajoute le paiement par virement SEPA"),
            line("assistant", "a2", "resumed", "2026-11-19T09:02:00Z", "Le virement SEPA est branché sur le tunnel de paiement, avec le mandat signé à la commande."),
        ]
        .concat();
        // Copied history, one line that is not JSON, then its own turns;
        // the last line is still being written.
        let resumed = format!("{}{{not json\n{}{{\"type\":\"user\"", earlier, own);
        std::fs::write(resumed_dir.join("resumed.jsonl"), resumed).unwrap();

        let mut store = ConversationStore::open(&dir.join("conversations.db")).unwrap();
        // The index as the former reader left it: the resumed session's
        // messages filed under the session it resumed.
        let (files, _) = claude::list_sessions(&[dir.join("projects")]);
        let resumed_file = files.iter().find(|file| file.id == "resumed").unwrap();
        let mut misfiled = claude::read_session(resumed_file, &HashMap::new(), &Default::default()).unwrap();
        misfiled.conversation.origin_id = "first".into();
        misfiled.conversation.root_id = "first".into();
        misfiled.conversation.version = "old".into();
        store.apply(&misfiled.conversation, true, &misfiled.messages, &[]).unwrap();
        // Seen running on a day it said something, and on one it did not.
        let day = |raw: &str| chrono::DateTime::parse_from_rfc3339(raw).unwrap().with_timezone(&chrono::Utc);
        store.record_activity("resumed", "claude", None, day("2026-11-19T09:00:00Z")).unwrap();
        store.record_activity("resumed", "claude", None, day("2026-11-21T10:00:00Z")).unwrap();

        let mut report = SyncReport::default();
        sync_claude_roots(&mut store, &[dir.join("projects")], &mut report, &|_| false);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.skipped.len(), 1, "{:?}", report.skipped);
        assert!(report.skipped[0].contains("resumed.jsonl: 1 lines are not JSON"), "{}", report.skipped[0]);

        let segments = |conversation: &str| -> Vec<String> {
            let mut statement = store
                .conn
                .prepare("SELECT source_key FROM segments WHERE conversation_id = ?1 AND role IN ('user', 'assistant') ORDER BY at")
                .unwrap();
            statement.query_map([conversation], |row| row.get(0)).unwrap().map(Result::unwrap).collect()
        };
        assert_eq!(segments("first"), ["claude-code:first:u1", "claude-code:first:u1#answer"]);
        assert_eq!(segments("resumed"), ["claude-code:resumed:u2", "claude-code:resumed:u2#answer"]);
        let count = |conversation: &str| -> i64 {
            store.conn.query_row("SELECT message_count FROM conversations WHERE id = ?1", [conversation], |row| row.get(0)).unwrap()
        };
        assert_eq!((count("first"), count("resumed")), (2, 2));
        let found = store.search_within("resumed", "virement SEPA", 5, false).unwrap().expect("the resumed session is known");
        assert!(!found.is_empty());

        let days: Vec<String> = {
            let mut statement = store.conn.prepare("SELECT day FROM activity WHERE conversation_id = 'resumed'").unwrap();
            statement.query_map([], |row| row.get(0)).unwrap().map(Result::unwrap).collect()
        };
        assert_eq!(days, ["2026-11-19"], "a day the session said nothing on is not reported as lost");

        // Nothing changed: no file is read again.
        let mut again = SyncReport::default();
        sync_claude_roots(&mut store, &[dir.join("projects")], &mut again, &|_| false);
        assert_eq!((again.origins_checked, again.origins_updated), (2, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Cursor notes a session as soon as its window opens. One that was
    /// never written in used to be reported as a day lost by the index.
    #[test]
    fn an_empty_cursor_window_is_not_reported_as_lost() {
        let dir = std::env::temp_dir().join(format!("mp-empty-cursor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cursor_path = dir.join("state.vscdb");
        {
            let cursor = rusqlite::Connection::open(&cursor_path).unwrap();
            cursor.execute_batch("CREATE TABLE cursorDiskKV (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB)").unwrap();
            for (id, at) in [("empty", 1795195628061i64), ("busy", 1795195628061)] {
                let data = serde_json::json!({ "composerId": id, "createdAt": at, "lastUpdatedAt": at + 1 });
                cursor
                    .execute("INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)", rusqlite::params![format!("composerData:{}", id), data.to_string()])
                    .unwrap();
            }
            cursor
                .execute("INSERT INTO cursorDiskKV (key, value) VALUES ('bubbleId:busy:b1', '{}')", [])
                .unwrap();
        }
        let mut store = ConversationStore::open(&dir.join("conversations.db")).unwrap();
        let day = chrono::DateTime::parse_from_rfc3339("2026-11-20T17:27:08Z").unwrap().with_timezone(&chrono::Utc);
        store.record_activity("empty", "cursor", None, day).unwrap();
        store.record_activity("busy", "cursor", None, day).unwrap();
        let days = |store: &ConversationStore| -> Vec<String> {
            let mut statement = store.conn.prepare("SELECT conversation_id FROM activity ORDER BY 1").unwrap();
            statement.query_map([], |row| row.get(0)).unwrap().map(Result::unwrap).collect()
        };

        let mut report = SyncReport::default();
        sync_cursor(&mut store, &cursor_path, &mut report, &|_| false).unwrap();
        assert_eq!(days(&store), ["busy"], "a window with bubbles may still hold a lost day");

        // A window read before this fix, unchanged since, is cleared too.
        store.record_activity("empty", "cursor", None, day).unwrap();
        let mut again = SyncReport::default();
        sync_cursor(&mut store, &cursor_path, &mut again, &|_| false).unwrap();
        assert_eq!(again.origins_updated, 0);
        assert_eq!(days(&store), ["busy"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
