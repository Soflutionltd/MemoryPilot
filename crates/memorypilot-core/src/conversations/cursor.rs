//! Reads Cursor's own chat store, read-only.
//!
//! Cursor keeps every agent conversation of every window in one SQLite
//! file (`globalStorage/state.vscdb`, table `cursorDiskKV`):
//! `composerData:<id>` holds a conversation's metadata and
//! `bubbleId:<id>:<bubble>` one message each (type 1 = user, 2 = agent).
//! The per-project `agent-transcripts` folders only hold a fraction of
//! them, so this store is the source of truth.

use super::{fold_timestamp, Message, Role, SourceConversation};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub fn default_store_path() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("MEMORYPILOT_CURSOR_STORE") {
        return Some(PathBuf::from(path));
    }
    let home = dirs::home_dir()?;
    let path = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Cursor/User/globalStorage/state.vscdb")
    } else if cfg!(target_os = "windows") {
        dirs::config_dir()?.join("Cursor/User/globalStorage/state.vscdb")
    } else {
        home.join(".config/Cursor/User/globalStorage/state.vscdb")
    };
    path.exists().then_some(path)
}

pub fn open(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(|error| format!("Cursor store open: {}", error))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|error| format!("Cursor store busy timeout: {}", error))?;
    Ok(conn)
}

/// Opens the store without ever taking a lock or reading its WAL: for a
/// full export, with Cursor closed. Nothing can be written through it.
pub fn open_immutable(path: &Path) -> Result<Connection, String> {
    let mut uri = String::from("file:");
    for byte in path.to_string_lossy().bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => uri.push(byte as char),
            _ => uri.push_str(&format!("%{:02X}", byte)),
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(|error| format!("Cursor store open: {}", error))
}

#[derive(Deserialize)]
struct ComposerData {
    #[serde(rename = "composerId")]
    composer_id: Option<String>,
    name: Option<String>,
    #[serde(rename = "createdAt")]
    created_at: Option<i64>,
    #[serde(rename = "lastUpdatedAt")]
    last_updated_at: Option<i64>,
    #[serde(rename = "workspaceIdentifier")]
    workspace: Option<WorkspaceIdentifier>,
    #[serde(rename = "subagentComposerIds", default)]
    subagent_ids: Vec<String>,
    #[serde(rename = "subComposerIds", default)]
    sub_ids: Vec<String>,
    #[serde(rename = "fullConversationHeadersOnly", default)]
    headers: Vec<BubbleHeader>,
}

#[derive(Deserialize)]
struct WorkspaceIdentifier {
    uri: Option<WorkspaceUri>,
}

#[derive(Deserialize)]
struct WorkspaceUri {
    #[serde(rename = "fsPath")]
    fs_path: Option<String>,
}

#[derive(Deserialize)]
struct BubbleHeader {
    #[serde(rename = "bubbleId")]
    bubble_id: String,
}

#[derive(Deserialize)]
struct Bubble {
    #[serde(rename = "type")]
    kind: Option<u8>,
    text: Option<String>,
    #[serde(rename = "createdAt")]
    created_at: Option<serde_json::Value>,
    #[serde(rename = "toolFormerData")]
    tool: Option<ToolCall>,
}

/// A bubble as the archive reads it: the text, and for a tool call only
/// its arguments (never its result, which holds file contents).
#[derive(Deserialize)]
struct FullBubble {
    #[serde(rename = "type")]
    kind: Option<u8>,
    text: Option<String>,
    #[serde(rename = "createdAt")]
    created_at: Option<serde_json::Value>,
    #[serde(rename = "toolFormerData")]
    tool: Option<ToolCall>,
}

#[derive(Deserialize)]
struct ToolCall {
    name: Option<String>,
    #[serde(default, deserialize_with = "text_or_json")]
    params: Option<String>,
    #[serde(default, rename = "rawArgs", deserialize_with = "text_or_json")]
    raw_args: Option<String>,
}

/// Arguments of a tool call: Cursor stores them as a JSON string, some
/// versions as the JSON itself. Either is read as its text; refusing the
/// second form dropped the whole message, text included, without a word.
fn text_or_json<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Ok(match Option::<serde_json::Value>::deserialize(deserializer)? {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(text)) => Some(text),
        Some(other) => Some(other.to_string()),
    })
}

/// Everything said in one composer, at full length.
#[derive(Default)]
pub struct Thread {
    pub messages: Vec<Message>,
    /// Arguments of the tool calls, for the folders they name.
    pub tool_arguments: Vec<String>,
    pub bubbles: usize,
    pub unreadable: usize,
}

/// Reads every bubble of a composer in one pass over its key range.
pub fn read_thread(conn: &Connection, composer: &Composer) -> Result<Thread, String> {
    let position: HashMap<&str, usize> = composer
        .header_order
        .iter()
        .enumerate()
        .map(|(index, id)| (id.as_str(), index))
        .collect();
    let base = composer.conversation.created_at.clone();
    let prefix = format!("bubbleId:{}:", composer.conversation.origin_id);
    let upper = format!("bubbleId:{};", composer.conversation.origin_id);
    let mut statement = conn
        .prepare("SELECT key, value FROM cursorDiskKV WHERE key >= ?1 AND key < ?2")
        .map_err(|error| format!("Cursor thread: {}", error))?;
    let mut rows = statement
        .query([&prefix, &upper])
        .map_err(|error| format!("Cursor thread: {}", error))?;
    let mut thread = Thread::default();
    while let Some(row) = rows.next().map_err(|error| format!("Cursor thread: {}", error))? {
        let key: String = row.get(0).map_err(|error| format!("Cursor thread: {}", error))?;
        let Some(id) = key.strip_prefix(&prefix) else { continue };
        thread.bubbles += 1;
        let Some(value) = raw_value(row, 1).map_err(|error| format!("Cursor thread: {}", error))? else {
            thread.unreadable += 1;
            continue;
        };
        let Ok(bubble) = serde_json::from_slice::<FullBubble>(&value) else {
            thread.unreadable += 1;
            continue;
        };
        if let Some(tool) = bubble.tool {
            // Arguments are a few hundred bytes; a pasted file is not a path.
            thread.tool_arguments.extend(
                [tool.params, tool.raw_args].into_iter().flatten().filter(|arguments| arguments.len() <= 4_096),
            );
        }
        let role = match bubble.kind {
            Some(1) => Role::User,
            Some(2) => Role::Assistant,
            _ => continue,
        };
        let Some(text) = bubble.text.filter(|t| !t.trim().is_empty()) else { continue };
        let at = bubble.created_at.as_ref().and_then(timestamp_of).or_else(|| base.clone());
        thread.messages.push(Message { key: id.to_string(), role, at, order: position.get(id).copied(), text, actions: Vec::new(), files: Vec::new() });
    }
    thread.messages.sort_by(|a, b| {
        let rank = |m: &Message| (m.order.unwrap_or(usize::MAX), m.at.clone(), m.key.clone());
        rank(a).cmp(&rank(b))
    });
    Ok(thread)
}

/// The folder each composer was opened in, from Cursor's per-window state
/// (`workspaceStorage/<id>/`): `workspace.json` names the folder and
/// `state.vscdb` lists the composers of that window. Most composers carry
/// no workspace of their own.
pub fn workspace_folders(store_path: &Path) -> HashMap<String, String> {
    let mut folders = HashMap::new();
    // `<User>/globalStorage/state.vscdb` → `<User>/workspaceStorage`.
    let Some(storage) = store_path.parent().and_then(Path::parent).map(|user| user.join("workspaceStorage")) else {
        return folders;
    };
    let Ok(entries) = std::fs::read_dir(storage) else { return folders };
    for entry in entries.flatten() {
        let dir = entry.path();
        let Some(folder) = std::fs::read_to_string(dir.join("workspace.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|json| json.get("folder").and_then(|f| f.as_str()).map(str::to_string))
            .and_then(|uri| uri.strip_prefix("file://").map(percent_decode))
        else {
            continue;
        };
        let state = dir.join("state.vscdb");
        if !state.is_file() {
            continue;
        }
        let Ok(conn) = open_immutable(&state) else { continue };
        let listed: Option<String> = conn
            .query_row("SELECT value FROM ItemTable WHERE key = 'composer.composerData'", [], |row| {
                raw_value(row, 0).map(|value| value.and_then(|bytes| String::from_utf8(bytes).ok()))
            })
            .ok()
            .flatten();
        let Some(json) = listed.and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok()) else {
            continue;
        };
        let mut ids: Vec<String> = Vec::new();
        for composer in json.get("allComposers").and_then(|all| all.as_array()).into_iter().flatten() {
            ids.extend(composer.get("composerId").and_then(|id| id.as_str()).map(str::to_string));
        }
        for list in ["selectedComposerIds", "lastFocusedComposerIds"] {
            for id in json.get(list).and_then(|ids| ids.as_array()).into_iter().flatten() {
                ids.extend(id.as_str().map(str::to_string));
            }
        }
        for id in ids {
            folders.entry(id).or_insert_with(|| folder.clone());
        }
    }
    folders
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = (bytes[index] == b'%')
            .then(|| text.get(index + 1..index + 3))
            .flatten()
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match hex {
            Some(byte) => {
                out.push(byte);
                index += 3;
            }
            None => {
                out.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub struct Composer {
    pub conversation: SourceConversation,
    /// Bubble ids in display order, when Cursor still writes them
    /// (older conversations). Newer ones only carry `createdAt`.
    header_order: Vec<String>,
}

/// Every composer, with sub-agent and best-of-N composers pointed at the
/// conversation the user actually had.
/// Also returns how many composers could not be read (a form of the data
/// this reader does not know), so that none is left out without a word.
pub fn list_composers(conn: &Connection) -> Result<(Vec<Composer>, usize), String> {
    let mut statement = conn
        .prepare("SELECT value FROM cursorDiskKV WHERE key >= 'composerData:' AND key < 'composerData;'")
        .map_err(|error| format!("Cursor composers: {}", error))?;
    let rows = statement
        .query_map([], |row| raw_value(row, 0))
        .map_err(|error| format!("Cursor composers: {}", error))?;

    let mut composers = Vec::new();
    let mut unreadable = 0;
    let mut parent: HashMap<String, String> = HashMap::new();
    for row in rows {
        let value = match row {
            Ok(Some(value)) => value,
            Ok(None) => continue,
            Err(_) => {
                unreadable += 1;
                continue;
            }
        };
        let Ok(data) = serde_json::from_slice::<ComposerData>(&value) else {
            unreadable += 1;
            continue;
        };
        let Some(id) = data.composer_id.clone() else { continue };
        for child in data.subagent_ids.iter().chain(data.sub_ids.iter()) {
            parent.insert(child.clone(), id.clone());
        }
        let workspace = data
            .workspace
            .and_then(|w| w.uri)
            .and_then(|u| u.fs_path)
            .filter(|p| !p.is_empty());
        composers.push(Composer {
            conversation: SourceConversation {
                origin_id: id.clone(),
                root_id: id,
                tool: "cursor",
                title: data.name.filter(|n| !n.trim().is_empty()),
                workspace,
                created_at: data.created_at.and_then(millis_to_rfc3339),
                version: data.last_updated_at.or(data.created_at).unwrap_or(0).to_string(),
                source_path: None,
                branch: None,
            },
            header_order: data.headers.into_iter().map(|h| h.bubble_id).collect(),
        });
    }

    for composer in &mut composers {
        let mut root = composer.conversation.origin_id.clone();
        let mut hops = 0;
        while let Some(up) = parent.get(&root) {
            root = up.clone();
            hops += 1;
            if hops > 8 {
                break;
            }
        }
        composer.conversation.root_id = root;
    }
    Ok((composers, unreadable))
}

/// Bubble ids of one composer. Reads keys only (covering index), so it
/// stays cheap even for a conversation with hundreds of thousands of
/// tool-call bubbles.
pub fn bubble_ids(conn: &Connection, composer_id: &str) -> Result<Vec<String>, String> {
    let prefix = format!("bubbleId:{}:", composer_id);
    let upper = format!("bubbleId:{};", composer_id);
    let mut statement = conn
        .prepare("SELECT key FROM cursorDiskKV WHERE key >= ?1 AND key < ?2")
        .map_err(|error| format!("Cursor bubbles: {}", error))?;
    let rows = statement
        .query_map([&prefix, &upper], |row| row.get::<_, String>(0))
        .map_err(|error| format!("Cursor bubbles: {}", error))?;
    Ok(rows
        .filter_map(Result::ok)
        .filter_map(|key| key.strip_prefix(&prefix).map(str::to_string))
        .collect())
}

/// The readable messages among `ids`, in conversation order, and the ids of
/// the messages that are there but could not be read: those are not marked
/// as seen, and are reported.
pub fn read_messages(conn: &Connection, composer: &Composer, ids: &[String]) -> Result<(Vec<Message>, Vec<String>), String> {
    let position: HashMap<&str, usize> = composer
        .header_order
        .iter()
        .enumerate()
        .map(|(index, id)| (id.as_str(), index))
        .collect();
    let base = composer.conversation.created_at.clone();
    let mut statement = conn
        .prepare_cached("SELECT value FROM cursorDiskKV WHERE key = ?1")
        .map_err(|error| format!("Cursor bubble: {}", error))?;

    let mut messages = Vec::new();
    let mut unreadable = Vec::new();
    for id in ids {
        let key = format!("bubbleId:{}:{}", composer.conversation.origin_id, id);
        let value = match statement.query_row([&key], |row| raw_value(row, 0)) {
            Ok(value) => value,
            // Listed in the conversation, not stored (yet): nothing to read.
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(_) => {
                unreadable.push(id.clone());
                continue;
            }
        };
        let Some(value) = value else { continue };
        let Ok(bubble) = serde_json::from_slice::<Bubble>(&value) else {
            unreadable.push(id.clone());
            continue;
        };
        let role = match bubble.kind {
            Some(1) => Role::User,
            Some(2) => Role::Assistant,
            _ => continue,
        };
        // A tool call is a bubble of the agent without text.
        let call = bubble.tool.filter(|_| role == Role::Assistant).and_then(|tool| {
            let arguments = tool.params.or(tool.raw_args).unwrap_or_default();
            Some((tool.name?, serde_json::Value::String(arguments)))
        });
        let (actions, files): (Vec<String>, Vec<String>) = match &call {
            Some((name, arguments)) => (
                super::actions::action_line(name, arguments).into_iter().collect(),
                super::actions::edited_file(name, arguments).into_iter().collect(),
            ),
            None => Default::default(),
        };
        let text = bubble.text.filter(|t| !t.trim().is_empty()).unwrap_or_default();
        if text.is_empty() && actions.is_empty() && files.is_empty() {
            continue;
        }
        let at = bubble
            .created_at
            .as_ref()
            .and_then(timestamp_of)
            .or_else(|| base.clone());
        messages.push(Message {
            key: id.clone(),
            role,
            at,
            order: position.get(id.as_str()).copied(),
            text,
            actions,
            files,
        });
    }
    messages.sort_by(|a, b| {
        let rank = |m: &Message| (m.order.unwrap_or(usize::MAX), m.at.clone(), m.key.clone());
        rank(a).cmp(&rank(b))
    });
    Ok((messages, unreadable))
}

/// `cursorDiskKV.value` is declared BLOB but Cursor writes JSON as TEXT.
fn raw_value(row: &rusqlite::Row, index: usize) -> rusqlite::Result<Option<Vec<u8>>> {
    use rusqlite::types::ValueRef;
    Ok(match row.get_ref(index)? {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => Some(bytes.to_vec()),
        _ => None,
    })
}

fn timestamp_of(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(text) if !text.is_empty() => fold_timestamp(text),
        serde_json::Value::Number(number) => number.as_i64().and_then(millis_to_rfc3339),
        _ => None,
    }
}

fn millis_to_rfc3339(millis: i64) -> Option<String> {
    chrono::DateTime::from_timestamp_millis(millis).map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_arguments_stored_as_json_do_not_drop_the_message() {
        let dir = std::env::temp_dir().join(format!("memory-pilot-cursor-forms-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("folder");
        let path = dir.join("state.vscdb");
        let conn = Connection::open(&path).expect("store");
        conn.execute_batch("CREATE TABLE cursorDiskKV (key TEXT UNIQUE, value BLOB);").expect("table");
        let put = |key: &str, value: serde_json::Value| {
            conn.execute("INSERT INTO cursorDiskKV VALUES (?1, ?2)", rusqlite::params![key, value.to_string()]).expect("row");
        };
        put(
            "composerData:c1",
            serde_json::json!({ "composerId": "c1", "name": "Tickets", "createdAt": 1790000000000i64,
                "fullConversationHeadersOnly": [{ "bubbleId": "b1" }, { "bubbleId": "b2" }, { "bubbleId": "b3" }] }),
        );
        put("composerData:c2", serde_json::json!({ "composerId": "c2", "createdAt": "not a number" }));
        put("bubbleId:c1:b1", serde_json::json!({ "type": 1, "text": "Ouvre un ticket chez le fournisseur" }));
        put(
            "bubbleId:c1:b2",
            serde_json::json!({ "type": 2, "text": "Le ticket est ouvert.",
                "toolFormerData": { "name": "run_terminal_cmd", "params": { "command": "curl -X POST https://api.example.com/tickets" } } }),
        );
        put("bubbleId:c1:b3", serde_json::json!({ "type": "two", "text": "forme inconnue" }));

        let (composers, unreadable) = list_composers(&conn).expect("composers");
        assert_eq!((composers.len(), unreadable), (1, 1), "the composer that cannot be read is counted");
        let ids: Vec<String> = ["b1", "b2", "b3", "b4"].iter().map(|id| id.to_string()).collect();
        let (messages, unreadable) = read_messages(&conn, &composers[0], &ids).expect("messages");
        assert_eq!(unreadable, ["b3"], "listed but absent (b4) is not unreadable");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].text, "Le ticket est ouvert.");
        assert_eq!(messages[1].actions, ["run_terminal_cmd: curl -X POST https://api.example.com/tickets"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_store_under_a_folder_with_accents_and_spaces_opens() {
        let dir = std::env::temp_dir().join(format!("memory-pilot-cursor-é à #-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("folder");
        let path = dir.join("state.vscdb");
        Connection::open(&path)
            .and_then(|conn| conn.execute_batch("CREATE TABLE cursorDiskKV (key TEXT UNIQUE, value BLOB);"))
            .expect("store");

        let conn = open_immutable(&path).expect("open");
        assert!(list_composers(&conn).expect("composers").0.is_empty());
        assert!(conn.execute("INSERT INTO cursorDiskKV VALUES ('k', 'v')", []).is_err(), "nothing can be written");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
