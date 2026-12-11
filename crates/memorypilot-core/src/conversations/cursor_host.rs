//! Reads the conversations Cursor keeps in its agent host, read-only.
//!
//! Since its version 3.33 (December 2026) Cursor no longer writes its
//! agent conversations to `state.vscdb` (see `cursor`): each one has a
//! folder under `~/.grok/agent-host-daemon/sessions/<id>`, with a
//! `meta.json` (title, folders, dates) and a `session.sqlite`, whose table
//! `cursorDiskKV` holds
//! - `agentHost:turns:<n>`: the hash of each turn, once it is over. A turn
//!   is a protobuf message that names its request and its steps by hash;
//! - `agentHost:prompt:<n>`: the hash of each message sent to the model, in
//!   JSON. It grows while the agent works, and it is the only place that
//!   holds the last turn: Cursor writes a turn when the next one begins;
//! - `agentKv:blob:<hash>`: what those hashes stand for.
//!
//! The conversations that were in the old store were moved there with the
//! ids of their messages: one already indexed is recognised by them, and
//! nothing is indexed twice.

use super::text::{is_machine_prompt, typed_text};
use super::{actions, cursor, fold_timestamp, hash_key, Message, Role, SourceConversation};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// How the version of an origin read here begins: the old store, which may
/// still hold an earlier state of the same conversation, then leaves it.
pub const VERSION_PREFIX: &str = "host";
/// Raised when a session must be read again by a later reader. 2: the last
/// turn of some sub-agents was indexed twice.
const READER: &str = "2:";
/// The messages of the turn in progress are kept under keys that begin so,
/// until Cursor writes the turn.
pub const LIVE_PREFIX: &str = "live-";
/// The turn in progress is looked for in that many of the last messages
/// sent to the model.
const MAX_LIVE_MESSAGES: usize = 4_000;
/// The user's last request is looked for behind that many turns started by
/// a machine.
const MAX_MACHINE_TURNS: usize = 50;

/// The folder of the agent host. `MEMORYPILOT_CURSOR_HOST` names another
/// one; with only `MEMORYPILOT_CURSOR_STORE` set (a trial on a copy of the
/// old store), the host of this machine is left alone.
pub fn default_root() -> Option<PathBuf> {
    let path = match std::env::var_os("MEMORYPILOT_CURSOR_HOST") {
        Some(path) => PathBuf::from(path),
        None if std::env::var_os("MEMORYPILOT_CURSOR_STORE").is_some() => return None,
        None => dirs::home_dir()?.join(".grok/agent-host-daemon"),
    };
    path.join("sessions").is_dir().then_some(path)
}

pub struct HostSession {
    pub id: String,
    pub dir: PathBuf,
    /// Size and date of the store and of its journal.
    pub version: String,
    /// When the store was last written to.
    pub modified: std::time::SystemTime,
}

/// The sessions under `root`. Only sizes and dates are read: this runs
/// every few seconds.
pub fn list_sessions(root: &Path) -> Result<Vec<HostSession>, String> {
    let dir = root.join("sessions");
    let entries = std::fs::read_dir(&dir).map_err(|error| format!("Cursor sessions {}: {}", dir.display(), error))?;
    let mut sessions = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("Cursor sessions {}: {}", dir.display(), error))?;
        let dir = entry.path();
        // No store (yet): nothing was said in it.
        let Ok(store) = std::fs::metadata(dir.join("session.sqlite")) else { continue };
        let mut version = format!("{}{}", VERSION_PREFIX, READER);
        let mut modified = std::time::SystemTime::UNIX_EPOCH;
        for meta in [Some(store), std::fs::metadata(dir.join("session.sqlite-wal")).ok()].into_iter().flatten() {
            let at = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            let millis = at.duration_since(std::time::SystemTime::UNIX_EPOCH).map_or(0, |since| since.as_millis());
            version.push_str(&format!("{}:{};", meta.len(), millis));
            modified = modified.max(at);
        }
        sessions.push(HostSession { id: entry.file_name().to_string_lossy().into_owned(), dir, version, modified });
    }
    sessions.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(sessions)
}

/// The conversation each sub-agent works for, by the sub-agent's id.
pub fn parents(root: &Path) -> Result<HashMap<String, String>, String> {
    const PREFIX: &str = "agentHostDaemon:subagentChild:";
    let path = root.join("data.sqlite");
    if !path.exists() {
        return Ok(HashMap::new());
    }
    let failed = |error: rusqlite::Error| format!("Cursor sub-agents: {}", error);
    let conn = cursor::open(&path)?;
    let mut statement = conn.prepare("SELECT key, value FROM ItemTable WHERE key >= ?1 AND key < ?2").map_err(failed)?;
    let rows = statement
        .query_map([PREFIX, "agentHostDaemon:subagentChild;"], |row| Ok((row.get::<_, String>(0)?, bytes_of(row, 1)?)))
        .map_err(failed)?;
    let mut parents = HashMap::new();
    for row in rows {
        let (key, value) = row.map_err(failed)?;
        let parent = key[PREFIX.len()..].split(':').next().unwrap_or_default();
        let child = String::from_utf8_lossy(&value);
        let child = child.trim().trim_matches('"');
        if !parent.is_empty() && !child.is_empty() && child != parent {
            parents.insert(child.to_string(), parent.to_string());
        }
    }
    Ok(parents)
}

/// The conversation the user had, up the chain of sub-agents.
pub fn root_of(parents: &HashMap<String, String>, id: &str) -> String {
    let mut root = id;
    for _ in 0..8 {
        match parents.get(root) {
            Some(parent) => root = parent,
            None => break,
        }
    }
    root.to_string()
}

#[derive(Deserialize)]
struct Meta {
    title: Option<String>,
    origin: Option<String>,
    #[serde(rename = "createdAtMs")]
    created_at: Option<i64>,
    #[serde(rename = "workspacePaths")]
    workspaces: Option<Vec<String>>,
}

/// What a session holds that was not read before.
pub struct Reading {
    pub conversation: SourceConversation,
    /// The turns that are over, oldest first.
    pub messages: Vec<Message>,
    /// The turn in progress, or the last one: Cursor has not written it yet.
    pub live: Vec<Message>,
    /// What begins the keys of `live`: another request has another one.
    pub live_key: Option<String>,
    /// Every turn read so far, to pass back as `seen` next time.
    pub seen: Vec<u64>,
    /// Turns that are there but could not be read. They are not `seen`.
    pub unreadable: usize,
    /// The conversation comes from the first store.
    pub moved: bool,
}

/// Reads what is new in a session: the turns whose hash is not in `seen`
/// (sorted), and the turn in progress. A turn the old store gave is
/// recognised by the id of its request, which is then in `seen`.
pub fn read(session: &HostSession, root_id: String, seen: &[u64]) -> Result<Reading, String> {
    let meta_path = session.dir.join("meta.json");
    let meta: Meta = std::fs::read(&meta_path)
        .map_err(|error| error.to_string())
        .and_then(|raw| serde_json::from_slice(&raw).map_err(|error| error.to_string()))
        .map_err(|error| format!("Cursor session {}: {}", meta_path.display(), error))?;
    let store_path = session.dir.join("session.sqlite");
    // Without a journal nobody is writing: opened so that SQLite does not
    // create one in Cursor's folder.
    let journal = std::fs::metadata(session.dir.join("session.sqlite-wal")).is_ok_and(|meta| meta.len() > 0);
    let conn = if journal { cursor::open(&store_path)? } else { cursor::open_immutable(&store_path)? };
    // One state of the store for the whole reading, while Cursor writes.
    let conn = conn.unchecked_transaction().map_err(|error| format!("Cursor session {}: {}", session.id, error))?;
    let store = Store { conn: &conn, id: &session.id };

    let created_at = meta.created_at.and_then(millis);
    let turns = store.hashes("agentHost:turns:", usize::MAX)?;
    let mut reading = Reading {
        conversation: SourceConversation {
            origin_id: session.id.clone(),
            root_id,
            tool: "cursor",
            title: meta.title.filter(|title| !title.trim().is_empty()),
            workspace: meta.workspaces.into_iter().flatten().find(|path| !path.trim().is_empty()),
            created_at: created_at.clone(),
            version: session.version.clone(),
            source_path: Some(store_path.to_string_lossy().into_owned()),
            branch: None,
        },
        messages: Vec::new(),
        live: Vec::new(),
        live_key: None,
        seen: seen.to_vec(),
        unreadable: 0,
        moved: meta.origin.is_some_and(|origin| origin.starts_with("migrated")),
    };
    let mut last_at = created_at;
    for (_, hash) in &turns {
        let mark = hash_key(hash);
        if seen.binary_search(&mark).is_ok() {
            continue;
        }
        let Some(turn) = store.turn(hash)? else {
            reading.unreadable += 1;
            continue;
        };
        reading.seen.push(mark);
        if turn.request.as_ref().is_some_and(|request| seen.binary_search(&hash_key(&request.id)).is_ok()) {
            continue;
        }
        last_at = turn.at.clone().or(last_at);
        store.messages(hash, turn, &last_at, &mut reading.messages)?;
    }
    reading.seen.sort_unstable();
    reading.seen.dedup();

    // The last turn the user asked for, and the ones a machine started since.
    let mut last = Vec::new();
    for (_, hash) in turns.iter().rev().take(MAX_MACHINE_TURNS) {
        let Some(turn) = store.turn(hash)? else { break };
        let asked = turn.request.as_ref().is_some_and(|request| !asked_by_machine(&request.text));
        last.push(turn);
        if asked {
            break;
        }
    }
    let modified = chrono::DateTime::<chrono::Utc>::from(session.modified);
    let now = modified.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    if let Some((key, messages)) = store.live(&last, &now)? {
        reading.live = messages;
        reading.live_key = Some(key);
    }
    Ok(reading)
}

/// A report or an event Cursor hands to the agent as if it were a request.
/// It opens with a notification, and what may follow in `user_query` is an
/// instruction of Cursor's own.
fn asked_by_machine(text: &str) -> bool {
    let opening = match text.trim_start().strip_prefix("<timestamp>").and_then(|rest| rest.split_once("</timestamp>")) {
        Some((_, rest)) => rest.trim_start(),
        None => text.trim_start(),
    };
    let typed = typed_text(text);
    opening.starts_with("<system_notification") || typed.is_empty() || is_machine_prompt(&typed)
}

struct Request {
    id: String,
    text: String,
}

struct Turn {
    /// `providerOptions.cursor.requestId` of its request in the messages
    /// sent to the model.
    request_id: Option<String>,
    request: Option<Request>,
    steps: Vec<String>,
    at: Option<String>,
}

struct Store<'a> {
    conn: &'a Connection,
    id: &'a str,
}

impl Store<'_> {
    fn failed(&self, error: rusqlite::Error) -> String {
        format!("Cursor session {}: {}", self.id, error)
    }

    /// The numbered hashes under `prefix`, in order, the last `limit` ones.
    fn hashes(&self, prefix: &str, limit: usize) -> Result<Vec<(u64, String)>, String> {
        let upper = format!("{};", prefix.trim_end_matches(':'));
        let mut statement = self
            .conn
            .prepare_cached("SELECT key, value FROM cursorDiskKV WHERE key >= ?1 AND key < ?2 ORDER BY key DESC LIMIT ?3")
            .map_err(|error| self.failed(error))?;
        let rows = statement
            .query_map(rusqlite::params![prefix, upper, i64::try_from(limit).unwrap_or(i64::MAX)], |row| {
                Ok((row.get::<_, String>(0)?, bytes_of(row, 1)?))
            })
            .map_err(|error| self.failed(error))?;
        let mut hashes = Vec::new();
        for row in rows {
            let (key, value) = row.map_err(|error| self.failed(error))?;
            if let Ok(number) = key[prefix.len()..].parse() {
                hashes.push((number, hex(&value)));
            }
        }
        hashes.reverse();
        Ok(hashes)
    }

    fn blob(&self, hash: &str) -> Result<Option<Vec<u8>>, String> {
        let mut statement =
            self.conn.prepare_cached("SELECT value FROM cursorDiskKV WHERE key = ?1").map_err(|error| self.failed(error))?;
        statement
            .query_row([format!("agentKv:blob:{}", hash)], |row| bytes_of(row, 0))
            .optional()
            .map_err(|error| self.failed(error))
    }

    /// The role of a message sent to the model, from its first bytes: the
    /// result of a tool can be megabytes, and is not read.
    fn role(&self, hash: &str) -> Result<Option<&'static str>, String> {
        let mut statement =
            self.conn.prepare_cached("SELECT rowid FROM cursorDiskKV WHERE key = ?1").map_err(|error| self.failed(error))?;
        let row: Option<i64> =
            statement.query_row([format!("agentKv:blob:{}", hash)], |row| row.get(0)).optional().map_err(|error| self.failed(error))?;
        let Some(row) = row else { return Ok(None) };
        // `substr` would load the whole value first.
        let value = self.conn.blob_open("main", "cursorDiskKV", "value", row, true).map_err(|error| self.failed(error))?;
        let mut start = [0; 64];
        let length = value.len().min(start.len());
        value.read_at_exact(&mut start[..length], 0).map_err(|error| self.failed(error))?;
        let start: String = String::from_utf8_lossy(&start[..length]).split_whitespace().collect();
        Ok(["user", "assistant"].into_iter().find(|role| start.starts_with(&format!("{{\"role\":\"{}\"", role))))
    }

    fn turn(&self, hash: &str) -> Result<Option<Turn>, String> {
        let Some(blob) = self.blob(hash)? else { return Ok(None) };
        let Some(body) = fields(&blob).and_then(|all| all.into_iter().find_map(|(number, field)| (number == 1).then(|| field.bytes()).flatten())) else {
            return Ok(None);
        };
        let Some(body) = fields(body) else { return Ok(None) };
        let mut turn = Turn { request_id: None, request: None, steps: Vec::new(), at: None };
        let mut asked_at = None;
        for (number, field) in &body {
            match (number, field) {
                (1, Field::Bytes(hash)) if hash.len() == 32 => {
                    let Some(user) = self.blob(&hex(hash))? else { return Ok(None) };
                    let Some(user) = fields(&user).map(|user| {
                        asked_at = number_at(&user, 25);
                        Request { id: text_at(&user, 2).unwrap_or_default(), text: text_at(&user, 1).unwrap_or_default() }
                    }) else {
                        return Ok(None);
                    };
                    turn.request = Some(user);
                }
                (2, Field::Bytes(hash)) if hash.len() == 32 => turn.steps.push(hex(hash)),
                (3, Field::Bytes(id)) => turn.request_id = std::str::from_utf8(id).ok().map(str::to_string),
                (17, Field::Bytes(span)) => turn.at = fields(span).and_then(|span| number_at(&span, 3)),
                _ => {}
            }
        }
        turn.at = turn.at.or(asked_at);
        Ok(Some(turn))
    }

    /// The messages of a turn that is over.
    fn messages(&self, hash: &str, turn: Turn, at: &Option<String>, out: &mut Vec<Message>) -> Result<(), String> {
        let short = &hash[..16.min(hash.len())];
        if let Some(request) = turn.request {
            // What the agent does of it continues the user's last request.
            if !asked_by_machine(&request.text) {
                let key = if request.id.is_empty() { format!("turn-{}", short) } else { request.id };
                out.push(message(key, Role::User, at.clone(), request.text));
            }
        }
        for (index, step) in turn.steps.iter().enumerate() {
            let Some(blob) = self.blob(step)? else { continue };
            let Some((number, content)) = fields(&blob).and_then(|all| {
                all.into_iter().find_map(|(number, field)| Some((number, field.bytes()?.to_vec())))
            }) else {
                continue;
            };
            let mut step = message(format!("{}-{}", short, index), Role::Assistant, at.clone(), String::new());
            match number {
                1 => {
                    let Some(said) = fields(&content) else { continue };
                    step.text = text_at(&said, 1).unwrap_or_default();
                    step.at = number_at(&said, 3).or_else(|| number_at(&said, 2)).or(step.at);
                }
                2 => {
                    let Some(call) = fields(&content) else { continue };
                    step.at = number_at(&call, 59).or(step.at);
                    if let Some((name, arguments)) = tool_call(&call) {
                        step.actions.extend(actions::action_line(&name, &arguments));
                        step.files.extend(actions::edited_file(&name, &arguments));
                    }
                }
                _ => continue,
            }
            if !step.text.trim().is_empty() || !step.actions.is_empty() || !step.files.is_empty() {
                out.push(step);
            }
        }
        Ok(())
    }

    /// The turn Cursor has not written yet, from the messages sent to the
    /// model: the last request and what the agent did since. `None` when
    /// the last request is the one of a turn in `last`, the last written ones.
    fn live(&self, last: &[Turn], now: &str) -> Result<Option<(String, Vec<Message>)>, String> {
        let sent = self.hashes("agentHost:prompt:", MAX_LIVE_MESSAGES)?;
        let mut said: Vec<(u64, Value)> = Vec::new();
        for (number, hash) in sent.iter().rev() {
            let role = match self.role(hash)? {
                Some(role) => role,
                None => continue,
            };
            let Some(sent) = self.blob(hash)?.and_then(|raw| serde_json::from_slice::<Value>(&raw).ok()) else { continue };
            if role == "assistant" {
                said.push((*number, sent));
                continue;
            }
            let raw = text_of(&sent);
            // The context Cursor adds on its own is no request.
            if !raw.contains("<user_query>") {
                continue;
            }
            // Cursor may put its own blocks inside `user_query` too: taken off
            // as they are from the request of a written turn.
            let text = typed_text(&typed_text(&raw));
            if text.is_empty() || asked_by_machine(&raw) {
                continue;
            }
            let request_id = sent.pointer("/providerOptions/cursor/requestId").and_then(Value::as_str);
            // "ok" said twice is two requests: their ids tell, when known.
            if last.iter().any(|turn| match (request_id, turn.request_id.as_deref()) {
                (Some(sent), Some(written)) => sent == written,
                _ => turn.request.as_ref().is_some_and(|request| typed_text(&request.text) == text),
            }) {
                return Ok(None);
            }
            let asked_at = said_at(&raw).filter(|at| at.as_str() <= now).unwrap_or_else(|| now.to_string());
            let key = format!("{}{}", LIVE_PREFIX, &hash[..16.min(hash.len())]);
            let mut messages = vec![message(key.clone(), Role::User, Some(asked_at), text)];
            for (number, sent) in said.iter().rev() {
                let mut step = message(format!("{}-{}", key, number), Role::Assistant, Some(now.to_string()), text_of(sent));
                for (name, arguments) in calls_of(sent) {
                    step.actions.extend(actions::action_line(&name, &arguments));
                    step.files.extend(actions::edited_file(&name, &arguments));
                }
                if !step.text.trim().is_empty() || !step.actions.is_empty() || !step.files.is_empty() {
                    messages.push(step);
                }
            }
            return Ok(Some((key, messages)));
        }
        Ok(None)
    }
}

fn message(key: String, role: Role, at: Option<String>, text: String) -> Message {
    Message { key, role, at, order: None, text, actions: Vec::new(), files: Vec::new() }
}

fn text_of(sent: &Value) -> String {
    match sent.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The tool calls of a message sent to the model, named as in a turn.
fn calls_of(sent: &Value) -> Vec<(String, Value)> {
    let Some(parts) = sent.get("content").and_then(Value::as_array) else { return Vec::new() };
    parts
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("tool-call"))
        .filter_map(|part| {
            let name = part.get("toolName")?.as_str()?;
            let arguments = part.get("args").cloned().unwrap_or(Value::Null);
            let Some(tool) = arguments.get("toolName").and_then(Value::as_str).filter(|_| name == "CallDynamicTool") else {
                return Some((name.to_string(), arguments));
            };
            let server = arguments.get("namespace").and_then(Value::as_str).unwrap_or_default();
            Some((dynamic_name(server, tool), arguments.get("arguments").cloned().unwrap_or(Value::Null)))
        })
        .collect()
}

/// Cursor's own tools keep their name, the others are named after their server.
fn dynamic_name(server: &str, tool: &str) -> String {
    match server {
        "" | "cursor" => tool.to_string(),
        server => format!("mcp__{}__{}", server, tool),
    }
}

/// When a request was typed, to the minute: `<timestamp>Friday, Dec 11,
/// 2026, 2:12 AM (UTC+1)</timestamp>`.
fn said_at(raw: &str) -> Option<String> {
    let (_, rest) = raw.split_once("<timestamp>")?;
    let (said, _) = rest.split_once("</timestamp>")?;
    let (local, zone) = said.trim().split_once(" (UTC")?;
    let local = chrono::NaiveDateTime::parse_from_str(local.trim(), "%A, %b %d, %Y, %I:%M %p").ok()?;
    let zone = zone.trim_end_matches(')');
    let minutes = match zone {
        "" => 0,
        zone => {
            let (hours, minutes) = zone.split_once(':').unwrap_or((zone, "0"));
            let hours: i64 = hours.replace('\u{2212}', "-").parse().ok()?;
            let minutes: i64 = minutes.parse().ok()?;
            hours * 60 + if zone.starts_with(['-', '\u{2212}']) { -minutes } else { minutes }
        }
    };
    fold_timestamp(&(local - chrono::Duration::minutes(minutes)).and_utc().to_rfc3339())
}

/// The name and the arguments of a tool call of a turn. Only the calls that
/// reach outside or change a file are read; the others say nothing a later
/// question asks about.
fn tool_call(call: &[(u64, Field)]) -> Option<(String, Value)> {
    let (number, content) = call.iter().find_map(|(number, field)| match field {
        Field::Bytes(bytes) if *number != 57 => Some((*number, *bytes)),
        _ => None,
    })?;
    let request = fields(content)?.into_iter().find_map(|(number, field)| (number == 1).then(|| field.bytes()).flatten())?;
    let request = fields(request)?;
    let first = text_at(&request, 1);
    match number {
        1 => Some(("Shell".to_string(), json!({ "command": first? }))),
        3 => Some(("Delete".to_string(), json!({ "path": first? }))),
        12 => Some(("Edit".to_string(), json!({ "path": first? }))),
        18 => Some(("WebSearch".to_string(), json!({ "query": first? }))),
        37 => Some(("WebFetch".to_string(), json!({ "url": first? }))),
        15 => {
            let tool = text_at(&request, 5)?;
            let server = text_at(&request, 4).unwrap_or_default();
            let mut arguments = Map::new();
            for (number, field) in &request {
                if let (2, Field::Bytes(entry)) = (number, field) {
                    let entry = fields(entry)?;
                    arguments.insert(text_at(&entry, 1)?, entry_value(&entry, 0));
                }
            }
            Some((dynamic_name(&server, &tool), Value::Object(arguments)))
        }
        _ => None,
    }
}

/// The value of an entry of a `google.protobuf.Struct`.
fn entry_value(entry: &[(u64, Field)], depth: usize) -> Value {
    entry
        .iter()
        .find_map(|(number, field)| (*number == 2).then(|| field.bytes()).flatten())
        .map_or(Value::Null, |value| struct_value(value, depth))
}

fn struct_value(bytes: &[u8], depth: usize) -> Value {
    if depth > 12 {
        return Value::Null;
    }
    let Some(value) = fields(bytes) else { return Value::Null };
    match value.first() {
        Some((2, Field::Number(bits))) => {
            let number = f64::from_bits(*bits);
            if number.fract() == 0.0 && number.abs() < 1e15 { json!(number as i64) } else { json!(number) }
        }
        Some((3, Field::Bytes(text))) => json!(String::from_utf8_lossy(text)),
        Some((4, Field::Number(flag))) => json!(*flag != 0),
        Some((5, Field::Bytes(object))) => {
            let entries = fields(object).unwrap_or_default();
            Value::Object(
                entries
                    .iter()
                    .filter_map(|(_, entry)| fields(entry.bytes()?))
                    .filter_map(|entry| Some((text_at(&entry, 1)?, entry_value(&entry, depth + 1))))
                    .collect(),
            )
        }
        Some((6, Field::Bytes(list))) => {
            let items = fields(list).unwrap_or_default();
            Value::Array(items.iter().filter_map(|(_, item)| Some(struct_value(item.bytes()?, depth + 1))).collect())
        }
        _ => Value::Null,
    }
}

/// One field of a protobuf message. Fixed 32-bit ones are not used here.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Field<'a> {
    /// A varint, or the bits of a fixed 64-bit number.
    Number(u64),
    Bytes(&'a [u8]),
}

impl<'a> Field<'a> {
    fn bytes(&self) -> Option<&'a [u8]> {
        match self {
            Field::Bytes(bytes) => Some(bytes),
            Field::Number(_) => None,
        }
    }
}

/// The fields of a protobuf message, or `None` when it is not one.
fn fields(bytes: &[u8]) -> Option<Vec<(u64, Field<'_>)>> {
    let mut found = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let tag = varint(&mut rest)?;
        match tag & 7 {
            0 => found.push((tag >> 3, Field::Number(varint(&mut rest)?))),
            1 => {
                let (number, after) = rest.split_first_chunk::<8>()?;
                found.push((tag >> 3, Field::Number(u64::from_le_bytes(*number))));
                rest = after;
            }
            2 => {
                let length = usize::try_from(varint(&mut rest)?).ok()?;
                let (content, after) = rest.split_at_checked(length)?;
                found.push((tag >> 3, Field::Bytes(content)));
                rest = after;
            }
            5 => rest = rest.get(4..)?,
            _ => return None,
        }
    }
    Some(found)
}

fn varint(rest: &mut &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let (byte, after) = rest.split_first()?;
        *rest = after;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

fn text_at(message: &[(u64, Field)], wanted: u64) -> Option<String> {
    let bytes = message.iter().find_map(|(number, field)| (*number == wanted).then(|| field.bytes()).flatten())?;
    std::str::from_utf8(bytes).ok().map(str::to_string)
}

/// A date in milliseconds, as the index writes it.
fn number_at(message: &[(u64, Field)], wanted: u64) -> Option<String> {
    message.iter().find_map(|(number, field)| match field {
        Field::Number(value) if *number == wanted && *value > 0 => millis(i64::try_from(*value).ok()?),
        _ => None,
    })
}

fn millis(millis: i64) -> Option<String> {
    chrono::DateTime::from_timestamp_millis(millis).map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{:02x}", byte)).collect()
}

fn bytes_of(row: &rusqlite::Row, index: usize) -> rusqlite::Result<Vec<u8>> {
    use rusqlite::types::ValueRef;
    Ok(match row.get_ref(index)? {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => bytes.to_vec(),
        _ => Vec::new(),
    })
}
