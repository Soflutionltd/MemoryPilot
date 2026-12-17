//! Local Codex rollouts. Prefer display events to the model input (which
//! includes injected instructions). Never index reasoning or tool traffic.
use super::{
    fold_timestamp, hash_key, ConversationStore, Message, Role, SourceConversation, SyncReport,
};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

pub mod archives;

pub fn enabled() -> bool {
    crate::layout::beside_db_or(crate::layout::Area::State)
        .map(|p| p.join("codex-index.enabled"))
        .is_some_and(|p| p.is_file())
}

fn files() -> Vec<(PathBuf, String)> {
    let mut files = Vec::new();
    if !enabled() {
        return files;
    }
    let Some(home) = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|p| p.join(".codex")))
    else {
        return files;
    };
    let mut pending = vec![home.join("sessions")];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir()
                && entry
                    .file_name()
                    .to_string_lossy()
                    .bytes()
                    .all(|b| b.is_ascii_digit())
            {
                pending.push(path);
            } else if meta.is_file()
                && entry.file_name().to_string_lossy().starts_with("rollout-")
                && path.extension().is_some_and(|e| e == "jsonl")
            {
                files.push((
                    path,
                    format!("codex-v1:{}:{:?}", meta.len(), meta.modified().ok()),
                ));
            }
        }
    }
    files.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    files
}

pub(super) fn fingerprint() -> u64 {
    hash_key(&format!("{:?}", files()))
}

pub fn message(row: &Value) -> Option<(Role, String)> {
    let payload = &row["payload"];
    if row["type"] == "event_msg" {
        let role = match payload["type"].as_str()? {
            "user_message" => Role::User,
            "agent_message" if payload["phase"].is_null() || payload["phase"] == "final_answer" => {
                Role::Assistant
            }
            _ => return None,
        };
        return Some((role, payload["message"].as_str()?.to_owned()));
    }
    if row["type"] != "response_item" || payload["type"] != "message" {
        return None;
    }
    let role = match payload["role"].as_str()? {
        "user" => Role::User,
        "assistant" if payload["phase"].is_null() || payload["phase"] == "final_answer" => {
            Role::Assistant
        }
        _ => return None,
    };
    let text = payload["content"]
        .as_array()?
        .iter()
        .filter(|part| matches!(part["type"].as_str(), Some("input_text" | "output_text")))
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if text.trim().is_empty()
        || (role == Role::User
            && (text.trim_start().starts_with('<') || text.starts_with("# AGENTS.md instructions")))
    {
        return None;
    }
    Some((role, text))
}

fn index(
    store: &mut ConversationStore,
    path: &Path,
    version: &str,
    report: &mut SyncReport,
) -> Result<(), String> {
    let mut lines = BufReader::new(fs::File::open(path).map_err(|e| e.to_string())?).lines();
    let first = lines
        .next()
        .ok_or("Empty Codex session")?
        .map_err(|e| e.to_string())?;
    let header: Value = serde_json::from_str(&first).map_err(|_| "Invalid Codex session header")?;
    let meta = &header["payload"];
    if header["type"] != "session_meta" || !meta["source"]["subagent"].is_null() || meta["ephemeral"] == true || meta["private"] == true {
        return Ok(());
    }
    let id = meta["id"].as_str().ok_or("Missing Codex session id")?;
    if uuid::Uuid::parse_str(id).is_err()
        || !path
            .file_stem()
            .is_some_and(|name| name.to_string_lossy().ends_with(id))
    {
        return Err("Codex session identity mismatch".into());
    }
    if let Some(expected) = version.strip_prefix("codex-archive-v2:") {
        if expected != id || store.origin_version(id)?.is_some_and(|old| old != format!("codex-archive-v1:{id}")) {
            return Err("Archive identity changed or was already imported".into());
        }
    }
    report.origins_checked += 1;
    if store.origin_version(id)?.as_deref() == Some(version) {
        return Ok(());
    }
    let source = SourceConversation {
        origin_id: id.into(),
        root_id: id.into(),
        tool: "codex",
        title: None,
        workspace: meta["cwd"].as_str().map(String::from),
        created_at: header["timestamp"].as_str().and_then(fold_timestamp),
        version: version.into(),
        source_path: Some(path.to_string_lossy().into_owned()),
    };
    let mut messages = Vec::new();
    let mut days = BTreeSet::new();
    let mut twin: Option<(bool, Role, String)> = None;
    for (number, line) in lines.enumerate() {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let row: Value = serde_json::from_str(&line)
            .map_err(|_| format!("Incomplete Codex session {id} at line {}", number + 2))?;
        let Some((role, text)) = message(&row) else {
            continue;
        };
        let event = row["type"] == "event_msg";
        // Older and newer encodings can coexist in one rollout. Suppress
        // only a matching display/model pair and keep later repeated turns.
        if twin.as_ref().is_some_and(|(previous, side, body)| {
            *previous != event && *side == role && *body == text
        }) {
            twin = None;
            continue;
        }
        twin = Some((event, role, text.clone()));
        let at = row["timestamp"].as_str().and_then(fold_timestamp);
        if let Some(day) = at.as_deref().and_then(|v| v.get(..10)) {
            days.insert(day.to_owned());
        }
        messages.push(Message {
            role,
            text,
            at,
            key: number.to_string(),
            order: Some(number),
            actions: vec![],
        });
    }
    let mut seen: Vec<_> = messages.iter().map(|m| hash_key(&m.key)).collect();
    seen.sort_unstable();
    report.messages_written += store.apply_whole(
        &source,
        &messages,
        &seen,
        &days,
        &chrono::Utc::now().format("%F").to_string(),
        true,
    )?;
    report.origins_updated += 1;
    Ok(())
}

pub(super) fn sync(
    store: &mut ConversationStore,
    report: &mut SyncReport,
    over_budget: &dyn Fn(&mut SyncReport) -> bool,
) {
    for (path, version) in files() {
        if over_budget(report) {
            break;
        }
        if let Err(error) = index(store, &path, &version, report) {
            report.skipped.push(format!("Codex: {error}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rollout_indexes_once_and_excludes_internal_messages() {
        let id = uuid::Uuid::new_v4();
        let dir = std::env::temp_dir().join(id.to_string());
        fs::create_dir(&dir).unwrap();
        let path = dir.join(format!("rollout-{id}.jsonl"));
        let mut store = ConversationStore::open(&dir.join("index.db")).unwrap();
        fs::write(&path,format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"cwd\":\"/demo\"}}}}\n").to_owned()+r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Please fix the import of duplicate rows"}]}}
{"type":"event_msg","payload":{"type":"user_message","message":"Please fix the import of duplicate rows"}}
{"type":"event_msg","payload":{"type":"agent_reasoning","message":"private"}}
{"type":"event_msg","payload":{"type":"agent_message","phase":"commentary","message":"progress"}}
{"type":"event_msg","payload":{"type":"agent_message","phase":"final_answer","message":"Verified the duplicate row fix with the sample import and regression tests."}}
"#).unwrap();
        let mut report = SyncReport::default();
        for _ in 0..2 {
            index(&mut store, &path, "v1", &mut report).unwrap();
        }
        assert_eq!(report.origins_updated, 1);
        assert_eq!(report.messages_written, 2);
        use std::io::Write;
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(br#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Now handle a second imported format"}]}}
{"type":"response_item","payload":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"The second format also passes the regression tests."}]}}
"#).unwrap();
        index(&mut store, &path, "v2", &mut report).unwrap();
        assert_eq!(report.messages_written, 4);
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }
}
