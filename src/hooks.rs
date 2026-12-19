//! Cursor Agent hooks (https://cursor.com/docs/agent/hooks).
//!
//! `MemoryPilot --hook session-start` : reads the hook payload on stdin and
//! answers `{"additional_context": "<compact recall>"}` so every new Cursor
//! conversation starts with the project's memories already loaded.
//!
//! `MemoryPilot --hook user-prompt` (Claude Code `UserPromptSubmit`) :
//! searches the store with the prompt the user just sent and injects the few
//! memories that answer it, in full, unless the ranker abstains. A memory
//! is injected once per session.
//!
//! `MemoryPilot --hook session-index` : the session is over; brings the
//! conversation index up to date in a detached `--hook-index` child, so
//! `find_conversation` sees it. Nothing is distilled into memories.
//!
//! `MemoryPilot --hook stop` : answers `{}` immediately, then hands the
//! transcript to a detached `MemoryPilot --hook-ingest` child that distills
//! only the lines added since the previous turn (anti-pollution, see
//! `ingest_session_transcript`). Opt-in: `--install-hooks --with-ingest`.
//!
//! `MemoryPilot --hook session-end` : the session is over; ingests the lines
//! the last `stop` did not cover (same incremental ingest), then indexes.
//!
//! `MemoryPilot --install-hooks [--with-ingest]` : merges the entries into
//! Cursor, Claude Code and Codex settings, keeping any hook the user already
//! has. Without `--with-ingest` the distilling hooks are removed.
//!
//! Hooks must never break Cursor: every failure path prints `{}` and exits 0.

mod handoff;

use crate::db::{Database, MemoryScope, RecallMode, SearchResult};
use serde_json::{json, Value};
use sha2::Digest;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Hard cap on the context injected at session start (~2k tokens).
const MAX_CONTEXT_CHARS: usize = 8000;
/// Hard cap on the memories injected for one prompt (~1k tokens).
const MAX_PROMPT_CONTEXT_CHARS: usize = 4000;
const MAX_PROMPT_MEMORY_CHARS: usize = 1200;
const MAX_PROMPT_MEMORIES: usize = 3;
/// Memories injected per session, all prompts together: past it the hook
/// stops searching. Bounds what the recall adds to a long conversation
/// (10 x 1,200 characters, about 3,000 tokens at most).
const MAX_SESSION_MEMORIES: usize = 10;
/// A hit is injected when it scores at least this share of the top hit.
/// Only the cross-encoder rerank (the default search mode) spreads the
/// scores enough for this to select: without it the fused ranks are flat
/// (0.04, 0.03, 0.03), so only the top hit is a candidate then.
const PROMPT_RELATIVE_SCORE: f64 = 0.6;
/// Shorter prompts ("ok", "vas-y") carry no topic to search for.
const PROMPT_MIN_WORDS: usize = 4;
const PROMPT_QUERY_CHARS: usize = 600;
const PROMPT_SEARCH_LIMIT: usize = 12;
/// The agent starts only once this hook has answered: the cross-encoder
/// gets this long, then the search goes on with what it has scored.
const PROMPT_RERANK_BUDGET: std::time::Duration = std::time::Duration::from_millis(1500);
/// One file per session: ids of the memories already injected in it.
const PROMPT_SEEN_DIR: &str = "prompt-injections";
const INDEX_LOCK_KEY: &str = "index-conversations";
/// Hard cap on the text sent to the distiller per turn.
const MAX_INGEST_BYTES: usize = 400_000;
const STATE_FILE: &str = "cursor-hooks-state.json";
/// Optional local receipts for clients that can identify the current thread.
const INJECTIONS_FILE: &str = "session-hook-injections.json";
/// Injections older than this are dropped when the file is rewritten.
const INJECTION_TRACE_TTL_HOURS: i64 = 24;
const LOG_FILE: &str = "cursor-hooks.log";
/// One marker per session id: Cursor also runs the Claude Code hooks, the
/// second session-start of the same session stands down.
const SESSION_MARKS_DIR: &str = "session-start-marks";
/// A same-session start after this delay (resume, compaction) is served again.
const SESSION_MARK_WINDOW_SECS: u64 = 120;
/// Marks older than this are swept.
const SESSION_MARK_TTL_SECS: u64 = 24 * 3600;
/// Stop and SessionEnd can fire together: ingests of one transcript queue up.
const INGEST_LOCK_WAIT_SECS: u64 = 120;
const INGEST_LOCK_STALE_SECS: u64 = 600;
/// A pid lock file found empty is being written by its owner for this long.
const LOCK_PID_GRACE_SECS: u64 = 5;

fn open_db() -> Result<Database, String> {
    match std::env::var("MEMORYPILOT_DB") {
        Ok(path) if !path.trim().is_empty() => Database::open_at(Path::new(&path)),
        _ => Database::open(),
    }
}

/// Where a hook file lives: next to `MEMORYPILOT_DB` when it is set (tests),
/// else in `area` of the layout (state/ or logs/), whose folder is created.
pub(crate) fn hook_path(area: memorypilot_core::layout::Area, name: &str) -> PathBuf {
    let path = match std::env::var("MEMORYPILOT_DB") {
        Ok(db) if !db.trim().is_empty() => Path::new(&db)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(name),
        _ => memorypilot_core::layout::path(area, name).unwrap_or_else(|| PathBuf::from(".").join(name)),
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    path
}

fn log(message: &str) {
    use std::io::Write;
    let path = hook_path(memorypilot_core::layout::Area::Logs, LOG_FILE);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(
            file,
            "{} {}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            message
        );
    }
}

fn read_stdin_json() -> Value {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    serde_json::from_str(&input).unwrap_or_else(|_| json!({}))
}

/// Cursor sends `workspace_roots`, Claude Code and Codex send `cwd`.
fn first_workspace_root(payload: &Value) -> Option<String> {
    payload
        .get("workspace_roots")
        .and_then(|v| v.as_array())
        .and_then(|roots| roots.iter().find_map(|r| r.as_str()))
        .map(String::from)
        .or_else(|| str_field(payload, "cwd"))
}

/// Cursor: `conversation_id`; Claude Code and Codex: `session_id`.
fn conversation_id(payload: &Value) -> Option<String> {
    str_field(payload, "conversation_id").or_else(|| str_field(payload, "session_id"))
}

/// A parent session does not prove delivery to a subagent. Never choose
/// between conflicting ids, or coerce a malformed id into a valid one.
fn start_identity(payload: &Value) -> Option<&str> {
    if payload.get("agent_id").is_some() {
        return None;
    }
    let id = match (payload.get("conversation_id"), payload.get("session_id")) {
        (Some(first), Some(second)) if first != second => return None,
        (Some(value), _) | (_, Some(value)) => value.as_str()?,
        _ => return None,
    };
    (!id.is_empty()
        && id.len() <= 128
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b)))
        .then_some(id)
}

/// Which agent called the hook: explicit `--agent`, else inferred from the
/// payload (only Cursor sends `workspace_roots` / `cursor_version`).
fn detect_agent(args: &[String], payload: &Value) -> String {
    if let Some(pos) = args.iter().position(|a| a == "--agent") {
        if let Some(agent) = args.get(pos + 1) {
            return agent.to_ascii_lowercase();
        }
    }
    if payload.get("cursor_version").is_some() || payload.get("workspace_roots").is_some() {
        "cursor".into()
    } else {
        "claude".into()
    }
}

fn str_field(payload: &Value, key: &str) -> Option<String> {
    payload
        .get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
}

/// Cursor also runs the hooks declared in `~/.claude/settings.json`
/// (third-party imports, on by default) next to its own `~/.cursor/hooks.json`:
/// the Claude Code entry must stand down there, or every Cursor conversation
/// gets the recall twice and is ingested twice.
fn is_cursor_running_foreign_hook(agent: &str, payload: &Value) -> bool {
    agent != "cursor"
        && (payload.get("cursor_version").is_some() || payload.get("workspace_roots").is_some())
}

// A persistent flag or a phrase in a prompt cannot authorize a transfer.
fn handoff_requested(args: &[String], event: &str, payload: &Value) -> bool {
    let operation = match event {
        "session-start" => "read",
        "user-prompt" | "handoff-stop" => "publish",
        _ => return false,
    };
    args.iter().any(|arg| arg == "--with-handoff")
        && payload.get("handoff_requested").and_then(Value::as_str) == Some(operation)
}

/// Entry point for local events from native clients and external adapters.
pub fn run_hook(event: &str, args: &[String]) {
    let payload = read_stdin_json();
    let agent = detect_agent(args, &payload);
    if is_cursor_running_foreign_hook(&agent, &payload) {
        println!("{}", json!({}));
        return;
    }
    if matches!(event, "session-start" | "sessionStart" | "SessionStart" | "user-prompt" | "userPromptSubmit" | "UserPromptSubmit") {
        // Claude Code starts a session (or reopens one) without a word
        // said: only a request means there is something to index that day.
        let said = agent != "claude" || matches!(event, "user-prompt" | "userPromptSubmit" | "UserPromptSubmit");
        note_active_conversation(&agent, &payload, said);
    }
    let context=if handoff_requested(args, event, &payload) {
        let outcome=memorypilot_core::layout::memory_db().ok_or_else(||"Missing database path".to_owned())
            .and_then(|path| Database::open_handoff(&path))
            .and_then(|db|handoff::exchange(&db,&agent,event,&payload));
        match outcome {
            Ok(text) if event == "session-start" => text,
            Ok(_) => String::new(),
            Err(error)=>{
                log(if error.starts_with("Task handoff conflict"){"handoff: stale revision, kept latest card"}else{"handoff: skipped unavailable or unsafe turn"});
                String::new()
            }
        }
    } else {String::new()};
    let output = match event {
        "session-start" | "sessionStart" | "SessionStart" => {
            if !claim_session_start(&hook_path(memorypilot_core::layout::Area::State, SESSION_MARKS_DIR), &payload) {
                println!("{}", json!({}));
                return;
            }
            let recall=session_start_context(&payload);
            let start=if context.is_empty(){recall}else{Some(truncate_chars(&format!("{}\n{}",context,recall.unwrap_or_default()),MAX_CONTEXT_CHARS))};
            match start {
                // Cursor: top-level `additional_context`. Claude Code and
                // Codex: `hookSpecificOutput.additionalContext`.
                Some(context) if agent == "cursor" => json!({ "additional_context": context }),
                Some(context) => json!({
                    "hookSpecificOutput": {
                        "hookEventName": "SessionStart",
                        "additionalContext": context
                    }
                }),
                None => json!({}),
            }
        }
        "user-prompt" | "userPromptSubmit" | "UserPromptSubmit" => {
            // Cursor has no per-prompt context injection.
            let prompt=if !context.is_empty(){Some(context)}else if agent=="claude" {prompt_context(&payload)}else{None};
            if agent=="cursor" {json!({"continue":true})}else{match prompt {
                Some(context) => json!({
                    "hookSpecificOutput": {
                        "hookEventName": "UserPromptSubmit",
                        "additionalContext": context
                    }
                }),
                None => json!({}),
            }
        }}
        "handoff-stop"=>json!({}),
        "stop" | "Stop" => {
            spawn_ingest(&payload);
            json!({})
        }
        "session-end" | "sessionEnd" | "SessionEnd" => {
            spawn_ingest(&payload);
            spawn_detached(&["--hook-index"], "session-end: index");
            json!({})
        }
        "session-index" => {
            spawn_detached(&["--hook-index"], "session-index");
            json!({})
        }
        other => {
            log(&format!("unknown hook event '{}'", other));
            json!({})
        }
    };
    println!("{}", output);
    if output.get("additional_context").is_some()
        || output.pointer("/hookSpecificOutput/hookEventName").and_then(Value::as_str) == Some("SessionStart")
    {
        if let (Some(workspace), Some(id)) = (first_workspace_root(&payload), start_identity(&payload)) {
            let path = hook_path(memorypilot_core::layout::Area::State, INJECTIONS_FILE);
            record_injection(&path, &workspace, &agent, id);
        }
    }
}

/// Leaves the trace `find_conversation` reads to know which conversation
/// its caller is in.
fn note_active_conversation(agent: &str, payload: &Value, said: bool) {
    let Some(conversation) = conversation_id(payload) else { return };
    crate::active_session::record(
        &crate::active_session::state_path(),
        &conversation,
        first_workspace_root(payload).as_deref(),
        agent,
        &crate::active_session::own_ancestors(),
        chrono::Utc::now(),
    );
    // The index is told a session ran today, to say so if it never reads
    // it. Only track Codex when its local source has been enabled.
    if !said || !(matches!(agent, "cursor" | "claude") || (agent=="codex" && memorypilot_core::conversations::codex::enabled())) {
        return;
    }
    if let Ok(store) = memorypilot_core::conversations::ConversationStore::open_default() {
        if let Err(error) = store.record_activity(&conversation, agent, first_workspace_root(payload).as_deref(), chrono::Utc::now()) {
            log(&format!("activity: {}", error));
        }
    }
}

fn age_secs(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    Some(modified.elapsed().map(|d| d.as_secs()).unwrap_or(0))
}

/// True when this hook should serve the session start: no session id, or
/// the first claim of `session_id` + `source` within the window. The
/// marker is created atomically, so two hooks firing together cannot both win.
fn claim_session_start(dir: &Path, payload: &Value) -> bool {
    let Some(session) = start_identity(payload) else {
        return true;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return true;
    }
    let source = str_field(payload, "source").unwrap_or_default();
    let digest = sha2::Sha256::digest(format!("{}|{}", session, source).as_bytes());
    let name: String = digest.iter().take(16).map(|b| format!("{:02x}", b)).collect();
    let mark = dir.join(name);
    let create = || std::fs::OpenOptions::new().write(true).create_new(true).open(&mark).is_ok();
    if create() {
        sweep_old_marks(dir);
        return true;
    }
    match age_secs(&mark) {
        Some(age) if age < SESSION_MARK_WINDOW_SECS => false,
        _ => std::fs::remove_file(&mark).is_ok() && create(),
    }
}

fn sweep_old_marks(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if age_secs(&entry.path()).is_some_and(|age| age > SESSION_MARK_TTL_SECS) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Runs `MemoryPilot <args>` detached, without waiting or failing the hook.
fn spawn_detached(args: &[&str], label: &str) {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            log(&format!("{}: current_exe failed: {}", label, error));
            return;
        }
    };
    let spawned = std::process::Command::new(exe)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if let Err(error) = spawned {
        log(&format!("{}: spawn failed: {}", label, error));
    }
}

fn session_start_context(payload: &Value) -> Option<String> {
    let working_dir = first_workspace_root(payload);
    let db = match open_db() {
        Ok(db) => db,
        Err(error) => {
            log(&format!("session-start: db open failed: {}", error));
            return None;
        }
    };
    let scope = MemoryScope {
        session_id: str_field(payload, "session_id"),
        thread_id: conversation_id(payload),
        window_id: None,
    };
    let recalled = db.recall(&crate::db::RecallRequest { project: None, working_dir: working_dir.as_deref(), hints: None, mode: RecallMode::Safe, explain: false, compact: true, scope: &scope });
    match recalled {
        Ok(ctx) => {
            let text = ctx
                .get("compact")
                .and_then(|v| v.as_str())
                .map(String::from)
                .unwrap_or_else(|| ctx.to_string());
            Some(format!(
                "MemoryPilot (your persistent memory, loaded at session start):\n{}",
                truncate_chars(&text, MAX_CONTEXT_CHARS)
            ))
        }
        Err(error) => {
            log(&format!("session-start: recall failed: {}", error));
            None
        }
    }
}

/// How a prompt nobody typed begins, once the blocks the harness wraps
/// around it are taken off: a sub-agent report, an event of another
/// session or of the CI, the summary that opens a compacted conversation.
const MACHINE_PROMPT_OPENINGS: &[&str] = &[
    "<task-notification",
    "<side-sessions-event",
    "<ci-monitor-event",
    "This session is being continued from a previous conversation",
];

/// The search query for a prompt, or `None` when it carries no topic:
/// a slash command, fewer than `PROMPT_MIN_WORDS` words, or a message
/// written by a machine.
fn prompt_query(prompt: &str) -> Option<String> {
    let prompt = prompt.trim();
    if prompt.starts_with('/') || prompt.split_whitespace().count() < PROMPT_MIN_WORDS {
        return None;
    }
    let typed = memorypilot_core::conversations::text::typed_text(prompt);
    if MACHINE_PROMPT_OPENINGS.iter().any(|opening| typed.starts_with(opening)) {
        return None;
    }
    Some(prompt.chars().take(PROMPT_QUERY_CHARS).collect())
}

/// The hits worth injecting, best first: of the opened project or global,
/// not yet injected in this session, close enough to the top hit. Sealed
/// credentials and raw transcripts never go in.
fn pick_prompt_memories<'a>(results: &'a [SearchResult], project: Option<&str>, seen: &[String]) -> Vec<&'a SearchResult> {
    let Some(top_score) = results.first().map(|hit| hit.score) else {
        return Vec::new();
    };
    let in_scope = |hit: &SearchResult| match (hit.memory.project.as_deref(), project) {
        (None, _) => true,
        (Some(of_memory), Some(opened)) => of_memory.eq_ignore_ascii_case(opened),
        (Some(_), None) => false,
    };
    results
        .iter()
        .filter(|hit| hit.score >= top_score * PROMPT_RELATIVE_SCORE)
        .filter(|hit| in_scope(hit))
        .filter(|hit| !matches!(hit.memory.kind.as_str(), "credential" | "transcript"))
        .filter(|hit| !seen.contains(&hit.memory.id))
        .take(MAX_PROMPT_MEMORIES)
        .collect()
}

fn render_prompt_memories(picked: &[&SearchResult]) -> String {
    let mut text = String::from("MemoryPilot: memories related to this message (full text; get_memory(id) for the metadata):");
    for hit in picked {
        let memory = &hit.memory;
        text.push_str(&format!(
            "\n\n[{} · {} · {} · id:{}]\n{}",
            memory.kind,
            memory.project.as_deref().unwrap_or("global"),
            memory.updated_at.chars().take(10).collect::<String>(),
            memory.id.chars().take(8).collect::<String>(),
            truncate_chars(memory.content.trim(), MAX_PROMPT_MEMORY_CHARS),
        ));
    }
    truncate_chars(&text, MAX_PROMPT_CONTEXT_CHARS)
}

/// Where the ids injected in `session` are kept.
fn prompt_seen_path(session: &str) -> PathBuf {
    let digest = sha2::Sha256::digest(session.as_bytes());
    let name: String = digest.iter().take(16).map(|b| format!("{:02x}", b)).collect();
    hook_path(memorypilot_core::layout::Area::State, PROMPT_SEEN_DIR).join(format!("{}.json", name))
}

/// How many more memories this session may get, `already` being injected.
fn session_budget_left(already: usize) -> usize {
    MAX_SESSION_MEMORIES.saturating_sub(already)
}

fn load_seen(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// Route of the running HTTP server that answers a prompt hook.
pub(crate) const PROMPT_ROUTE: &str = "/hooks/user-prompt";
/// File of the state folder where the running HTTP server writes its port.
pub(crate) const SERVER_PORT_FILE: &str = "http.port";
/// A local server that is there accepts the connection at once.
const SERVER_CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
/// Below the 10 s the agents give a prompt hook.
const SERVER_ANSWER_TIMEOUT: Duration = Duration::from_secs(8);
/// A failure after this long leaves no time to search again in this process.
const SERVER_FALLBACK_WINDOW: Duration = Duration::from_secs(1);

/// What the running server said of a prompt.
enum ServerAnswer {
    /// It searched: its context, or none.
    Answered(Option<String>),
    /// No server, or not one that knows the route: search in this process.
    Unreachable,
    /// It was asked and failed too late to search again.
    Failed,
}

/// Asks the HTTP server of this installation, when one runs: its models are
/// loaded, a process started for one prompt loads them again.
fn ask_running_server(payload: &Value) -> ServerAnswer {
    // A test or a trial on its own database is not what the server holds.
    if std::env::var("MEMORYPILOT_DB").is_ok_and(|path| !path.trim().is_empty()) {
        return ServerAnswer::Unreachable;
    }
    match running_server() {
        Some((port, token)) => ask_server_at(port, &token, payload),
        None => ServerAnswer::Unreachable,
    }
}

/// The HTTP server of this installation, when one runs: its port and the
/// token it expects. None on another database (`MEMORYPILOT_DB`).
pub(crate) fn running_server() -> Option<(u16, String)> {
    if std::env::var("MEMORYPILOT_DB").is_ok_and(|path| !path.trim().is_empty()) {
        return None;
    }
    let read = |area, name| memorypilot_core::layout::path(area, name).and_then(|path| std::fs::read_to_string(path).ok());
    let (pid, port) = read(memorypilot_core::layout::Area::State, SERVER_PORT_FILE).and_then(|raw| server_address(&raw))?;
    // The file outlives a server that stopped, and its port may then belong
    // to any program: the token and the call go to a MemoryPilot server
    // that is still running, or nowhere.
    if !is_running_server(pid) {
        return None;
    }
    let token = read(memorypilot_core::layout::Area::Config, "http.token").map(|raw| raw.trim().to_string()).filter(|token| !token.is_empty())?;
    Some((port, token))
}

/// What the running server wrote in its port file: its process and its port.
pub(crate) fn server_address_line(pid: u32, port: u16) -> String {
    format!("{} {}", pid, port)
}

fn server_address(raw: &str) -> Option<(u32, u16)> {
    let (pid, port) = raw.trim().split_once(' ')?;
    Some((pid.parse().ok()?, port.parse().ok()?))
}

/// Whether this command line is a MemoryPilot HTTP server.
fn is_server_command(command: &str) -> bool {
    let mut words = command.split_whitespace();
    let program = words.next().unwrap_or("");
    Path::new(program).file_name().is_some_and(|name| name == "MemoryPilot") && words.any(|word| word == "--http")
}

/// Whether the process the port file names still runs, as a MemoryPilot
/// HTTP server (a process number is reused once its process is gone).
fn is_running_server(pid: u32) -> bool {
    if cfg!(windows) {
        return false;
    }
    std::process::Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .is_some_and(|output| is_server_command(&String::from_utf8_lossy(&output.stdout)))
}

fn ask_server_at(port: u16, token: &str, payload: &Value) -> ServerAnswer {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        // Straight to this machine: a proxy named by the environment would
        // be handed the token and the prompt.
        .proxy(None)
        .timeout_connect(Some(SERVER_CONNECT_TIMEOUT))
        .timeout_global(Some(SERVER_ANSWER_TIMEOUT))
        .build()
        .into();
    let asked = std::time::Instant::now();
    let answer = agent
        .post(format!("http://127.0.0.1:{}{}", port, PROMPT_ROUTE))
        .header("Authorization", format!("Bearer {}", token))
        .header("Content-Type", "application/json")
        .send(payload.to_string())
        .map_err(|error| error.to_string())
        .and_then(|mut response| response.body_mut().read_to_string().map_err(|error| error.to_string()))
        .and_then(|body| serde_json::from_str::<Value>(&body).map_err(|error| error.to_string()))
        .and_then(|body| match body.get("context") {
            // As long as what this process would have written itself, no more.
            Some(Value::String(context)) => Ok(Some(truncate_chars(context, MAX_PROMPT_CONTEXT_CHARS))),
            Some(Value::Null) => Ok(None),
            _ => Err("answer without a context field".to_string()),
        });
    match answer {
        Ok(context) => ServerAnswer::Answered(context),
        Err(error) if asked.elapsed() < SERVER_FALLBACK_WINDOW => {
            log(&format!("user-prompt: server on port {} not used ({}), searching here", port, error));
            ServerAnswer::Unreachable
        }
        Err(error) => {
            log(&format!("user-prompt: server on port {} failed after {} ms: {}", port, asked.elapsed().as_millis(), error));
            ServerAnswer::Failed
        }
    }
}

/// Memories that answer the prompt the user just sent, or `None`: no topic
/// in the prompt, nothing the ranker trusts, or all of it already injected.
fn prompt_context(payload: &Value) -> Option<String> {
    // No topic: no search, here or in the server.
    prompt_query(&str_field(payload, "prompt")?)?;
    match ask_running_server(payload) {
        ServerAnswer::Answered(context) => return context,
        ServerAnswer::Failed => return None,
        ServerAnswer::Unreachable => {}
    }
    let db = match open_db() {
        Ok(db) => db,
        Err(error) => {
            log(&format!("user-prompt: db open failed: {}", error));
            return None;
        }
    };
    prompt_context_in(&db, payload)
}

/// [`prompt_context`] on an open database: this process's, or the one a
/// worker of the HTTP server holds.
pub(crate) fn prompt_context_in(db: &Database, payload: &Value) -> Option<String> {
    let query = prompt_query(&str_field(payload, "prompt")?)?;
    let seen_path = conversation_id(payload).map(|session| prompt_seen_path(&session));
    let mut seen = seen_path.as_deref().map(load_seen).unwrap_or_default();
    let budget = session_budget_left(seen.len());
    if budget == 0 {
        return None;
    }
    let project = first_workspace_root(payload).and_then(|dir| db.detect_project(&dir).ok().flatten());
    let found = memorypilot_core::reranking::with_rerank_budget(PROMPT_RERANK_BUDGET, || {
        db.search_at(chrono::Utc::now(), &query, PROMPT_SEARCH_LIMIT, None, None, None, None)
    });
    let (results, confidence) = match found {
        Ok(found) => found,
        Err(error) => {
            log(&format!("user-prompt: search failed: {}", error));
            return None;
        }
    };
    // The ranker skips the cross-encoder when its top hit is already sure:
    // the scores are then flat fused ranks, which vouch for that hit only.
    let reranked = confidence.cross_score.is_some();
    let candidates = if reranked { &results[..] } else { &results[..results.len().min(1)] };
    let mut picked = if confidence.abstain { Vec::new() } else { pick_prompt_memories(candidates, project.as_deref(), &seen) };
    picked.truncate(budget);
    // One line per searched prompt, without its text: what the gate decided.
    log(&format!(
        "user-prompt: project={} confidence={} cosine={:.2} margin={:.2} refusal={} hits={} injected={}",
        project.as_deref().unwrap_or("-"),
        confidence.level,
        confidence.top_cosine,
        confidence.margin,
        confidence.reason.map_or("-", crate::db::Refusal::as_str),
        results.len(),
        picked.len()
    ));
    if picked.is_empty() {
        return None;
    }
    if let Some(path) = seen_path {
        seen.extend(picked.iter().map(|hit| hit.memory.id.clone()));
        if let Some(dir) = path.parent() {
            if std::fs::create_dir_all(dir).is_ok() {
                sweep_old_marks(dir);
            }
        }
        if let Err(error) = std::fs::write(&path, serde_json::to_string(&seen).unwrap_or_default()) {
            log(&format!("user-prompt: cannot record injected ids: {}", error));
        }
    }
    Some(render_prompt_memories(&picked))
}

/// Entry point for `--hook-index`: full catch-up of the conversation index,
/// one run at a time (a run already in progress covers this session too, or
/// the next session end does).
pub fn run_index() {
    let Some(_lock) = IngestLock::try_acquire(INDEX_LOCK_KEY) else {
        log("index: another run in progress, skipped");
        return;
    };
    memorypilot_core::secrets::ensure_known_secrets();
    crate::conversations_cli::run_index(&[]);
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct InjectionTrace {
    version: u8,
    injections: Vec<Injection>,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Injection {
    workspace: String,
    conversation_sha256: String,
    at_ms: i64,
}

/// v2: Unix milliseconds and lowercase SHA-256 of UTF-8
/// `session-start:v2\0<agent>\0<id>`. No prompt, transcript or raw id.
/// Legacy readers only accept strings at the top level, so cannot mistake
/// another thread's receipt for a workspace-wide injection.
fn record_injection(path: &Path, workspace: &str, agent: &str, id: &str) {
    if !Path::new(workspace).is_absolute() || !Database::valid_handoff_client(agent) {
        return;
    }
    // Best effort: never delay the hook behind another window's write.
    let Some(_guard) = IngestLock::try_acquire_at(path.with_extension("json.lock")) else { return };
    let mut trace = std::fs::read(path).ok()
        .and_then(|bytes| serde_json::from_slice::<InjectionTrace>(&bytes).ok())
        .filter(|trace| trace.version == 2)
        .unwrap_or_else(|| InjectionTrace { version: 2, injections: Vec::new() });
    let now = chrono::Utc::now().timestamp_millis();
    let ttl = chrono::Duration::hours(INJECTION_TRACE_TTL_HOURS).num_milliseconds();
    let digest = sha2::Sha256::digest(format!("session-start:v2\0{agent}\0{id}").as_bytes());
    let conversation_sha256: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    trace.injections.retain(|entry| {
        entry.conversation_sha256 != conversation_sha256
            && entry.conversation_sha256.len() == 64
            && entry.conversation_sha256.bytes().all(|b| b.is_ascii_hexdigit())
            && (0..ttl).contains(&now.saturating_sub(entry.at_ms))
    });
    trace.injections.push(Injection { workspace: workspace.into(), conversation_sha256, at_ms: now });
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    if let Ok(bytes) = serde_json::to_vec(&trace) {
        if std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path)).is_err() {
            let _ = std::fs::remove_file(tmp);
        }
    }
}

fn spawn_ingest(payload: &Value) {
    let Some(transcript) = str_field(payload, "transcript_path") else {
        log("stop: no transcript_path in payload");
        return;
    };
    let conversation = conversation_id(payload).unwrap_or_default();
    let root = first_workspace_root(payload).unwrap_or_default();
    // Detached child: the agent gets its answer immediately, the distillation
    // (embedding model load + dedup) runs in the background.
    spawn_detached(&["--hook-ingest", &transcript, &conversation, &root], "stop");
}

/// Exclusive lock file, removed on drop.
struct IngestLock(PathBuf);

impl IngestLock {
    fn path(key: &str) -> PathBuf {
        let digest = sha2::Sha256::digest(key.as_bytes());
        let name: String = digest.iter().take(16).map(|b| format!("{:02x}", b)).collect();
        hook_path(memorypilot_core::layout::Area::State, &format!("ingest-{}.lock", name))
    }

    /// The lock, or `None` at once when a live run holds it. The file holds
    /// the owner's pid: a run that exited or was killed without dropping the
    /// lock is replaced at once, a long one is never taken for stale.
    fn try_acquire(key: &str) -> Option<IngestLock> {
        Self::try_acquire_at(Self::path(key))
    }

    fn try_acquire_at(path: PathBuf) -> Option<IngestLock> {
        use std::io::Write;
        for _ in 0..2 {
            if let Ok(mut file) = std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                let _ = write!(file, "{}", std::process::id());
                return Some(IngestLock(path));
            }
            let owner = std::fs::read_to_string(&path).ok().and_then(|raw| raw.trim().parse::<u32>().ok());
            let held = match owner {
                Some(pid) => crate::update::process_alive(pid),
                // Created, pid not written yet: the owner is starting.
                None => age_secs(&path).is_some_and(|age| age < LOCK_PID_GRACE_SECS),
            };
            if held {
                return None;
            }
            let _ = std::fs::remove_file(&path);
        }
        None
    }

    fn acquire(transcript: &str) -> Option<IngestLock> {
        Self::acquire_at(Self::path(transcript))
    }

    /// Waits for the lock at `path` (up to `INGEST_LOCK_WAIT_SECS`).
    fn acquire_at(path: PathBuf) -> Option<IngestLock> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(INGEST_LOCK_WAIT_SECS);
        loop {
            if std::fs::OpenOptions::new().write(true).create_new(true).open(&path).is_ok() {
                return Some(IngestLock(path));
            }
            if age_secs(&path).is_some_and(|age| age > INGEST_LOCK_STALE_SECS) {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            if std::time::Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }
}

impl Drop for IngestLock {
    fn drop(&mut self) {
        // A pid lock taken over by another run is no longer ours to remove.
        let owner = std::fs::read_to_string(&self.0).ok().and_then(|raw| raw.trim().parse::<u32>().ok());
        if owner.is_none_or(|pid| pid == std::process::id()) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

/// Entry point for `--hook-ingest <transcript> <conversation_id> <workspace_root>`.
pub fn run_ingest(args: &[String]) {
    let Some(pos) = args.iter().position(|a| a == "--hook-ingest") else {
        return;
    };
    let transcript = args.get(pos + 1).cloned().unwrap_or_default();
    let conversation = args.get(pos + 2).cloned().unwrap_or_default();
    let root = args.get(pos + 3).cloned().unwrap_or_default();
    if transcript.is_empty() {
        return;
    }
    let Some(_lock) = IngestLock::acquire(&transcript) else {
        log(&format!("ingest {}: another ingest still running, skipped", conversation));
        return;
    };
    memorypilot_core::secrets::ensure_known_secrets();
    match ingest_new_lines(&transcript, &conversation, &root) {
        Ok(summary) => log(&format!("ingest {}: {}", conversation, summary)),
        Err(error) => log(&format!("ingest {} failed: {}", conversation, error)),
    }
}

fn state_key(transcript: &str) -> String {
    transcript.to_string()
}

fn state_path() -> PathBuf {
    hook_path(memorypilot_core::layout::Area::State, STATE_FILE)
}

/// The cursor of every transcript. A file that does not parse is moved
/// aside (`<file>.corrupt-<time>`) and said through `note`: reading it as
/// an empty table set every cursor back to zero without a word.
fn load_state_at(path: &Path, note: &dyn Fn(&str)) -> Result<HashMap<String, usize>, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(format!("read {}: {}", path.display(), error)),
    };
    match serde_json::from_str(&raw) {
        Ok(state) => Ok(state),
        Err(error) => {
            let aside = path.with_extension(format!("json.corrupt-{}", chrono::Local::now().format("%Y%m%d-%H%M%S%.3f")));
            std::fs::rename(path, &aside).map_err(|e| format!("{} is corrupt ({}) and could not be moved aside: {}", path.display(), error, e))?;
            note(&format!(
                "ingest state {} is corrupt ({}): kept as {}, every transcript starts over (duplicates are merged)",
                path.display(),
                error,
                aside.display()
            ));
            Ok(HashMap::new())
        }
    }
}

/// Sets the cursor of `key` in the state file. The file is shared by every
/// transcript while each ingest holds only its transcript's lock: the read,
/// change and write happen under `lock` so that two ingests do not lose
/// each other's cursor, and the temporary file is this process's own.
fn save_cursor_at(path: &Path, lock: &Path, key: &str, cursor: usize, note: &dyn Fn(&str)) -> Result<(), String> {
    let _guard = IngestLock::acquire_at(lock.to_path_buf()).ok_or_else(|| format!("{} stays locked", lock.display()))?;
    let mut state = load_state_at(path, note)?;
    state.insert(key.to_string(), cursor);
    let serialized = serde_json::to_string_pretty(&state).map_err(|e| e.to_string())?;
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serialized).map_err(|e| format!("write {}: {}", tmp.display(), e))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("replace {}: {}", path.display(), e)
    })
}

/// Chunks ingested per hook run. A long backlog (first run on an old
/// conversation, missed hooks) continues on the next run: nothing is
/// skipped, the cursor only moves past what was ingested.
const MAX_CHUNKS_PER_RUN: usize = 8;

/// Splits `lines` into consecutive ranges of at most `max` bytes each
/// (a single longer line is its own range).
fn chunk_ranges(lines: &[&str], max: usize) -> Vec<std::ops::Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = 0usize;
    let mut size = 0usize;
    for (index, line) in lines.iter().enumerate() {
        let len = line.len() + 1;
        if size > 0 && size + len > max {
            ranges.push(start..index);
            start = index;
            size = 0;
        }
        size += len;
    }
    if start < lines.len() {
        ranges.push(start..lines.len());
    }
    ranges
}

fn ingest_new_lines(transcript: &str, conversation: &str, root: &str) -> Result<String, String> {
    let raw = std::fs::read_to_string(transcript)
        .map_err(|e| format!("read '{}': {}", transcript, e))?;
    let lines: Vec<&str> = raw.lines().collect();

    let state_file = state_path();
    let state_lock = state_file.with_extension("lock");
    let key = state_key(transcript);
    let already = load_state_at(&state_file, &log)?.get(&key).copied().unwrap_or(0).min(lines.len());
    if already == lines.len() {
        return Ok("nothing new".into());
    }

    let db = open_db()?;
    let project = if root.is_empty() {
        None
    } else {
        db.detect_project(root).ok().flatten()
    };
    let scope = MemoryScope {
        session_id: None,
        thread_id: (!conversation.is_empty()).then(|| conversation.to_string()),
        window_id: None,
    };
    let tags = vec![
        "session-ingest".to_string(),
        "distilled".to_string(),
        "cursor-hook".to_string(),
    ];
    let source = format!("cursor-hook:{}", conversation);

    let (mut candidates, mut added, mut merged, mut skipped) = (0, 0, 0, 0);
    let mut cursor = already;
    for range in chunk_ranges(&lines[already..], MAX_INGEST_BYTES).into_iter().take(MAX_CHUNKS_PER_RUN) {
        let end = already + range.end;
        let text = cursor_jsonl_to_transcript(&lines[already + range.start..end].join("\n"));
        // Only a single line longer than the budget is cut, and it is said.
        if text.len() > MAX_INGEST_BYTES {
            eprintln!("[MemoryPilot] Transcript line over {} bytes: only its end is ingested.", MAX_INGEST_BYTES);
        }
        let text = truncate_bytes(&text, MAX_INGEST_BYTES);
        if !text.trim().is_empty() {
            let report = db.ingest_session_transcript(&text, project.as_deref(), &tags, &source, &scope, false)?;
            candidates += report.distilled_candidates;
            added += report.distilled_added;
            merged += report.distilled_merged;
            skipped += report.distilled_skipped;
        }
        cursor = end;
        save_cursor_at(&state_file, &state_lock, &key, cursor, &log)?;
    }
    Ok(format!(
        "project={} lines={}..{}{} candidates={} added={} merged={} skipped={}",
        project.as_deref().unwrap_or("global"),
        already,
        cursor,
        if cursor < lines.len() { format!(" (continues next run, {} lines left)", lines.len() - cursor) } else { String::new() },
        candidates,
        added,
        merged,
        skipped
    ))
}

/// Converts Cursor's agent-transcript JSONL into the `USER: … / ASSISTANT: …`
/// one-line-per-message format the distiller segments on. Tool calls and
/// non-text blocks are dropped, `<user_query>` wrappers stripped, obvious
/// secrets redacted.
///
/// Only the agent's FINAL answer of each turn is kept: every assistant text
/// written between tool calls is working narration ("I'm checking…",
/// "Since he wants…") and polluted the store in production. The last
/// assistant text before the next user message (or the end of the file,
/// the stop hook fires once the turn is over) is the answer.
pub fn cursor_jsonl_to_transcript(jsonl: &str) -> String {
    let mut out = String::new();
    let mut pending_answer: Option<String> = None;
    let flush = |out: &mut String, answer: &mut Option<String>| {
        if let Some(text) = answer.take() {
            out.push_str("ASSISTANT: ");
            out.push_str(&text);
            out.push('\n');
        }
    };
    for line in jsonl.lines() {
        let Ok(obj) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        // Claude Code marks injected/meta lines (command output, caveats).
        if obj.get("isMeta").and_then(|v| v.as_bool()) == Some(true)
            || obj.get("isSidechain").and_then(|v| v.as_bool()) == Some(true)
        {
            continue;
        }
        // Cursor: {role, message:{content}}. Claude Code: {type, message:{role,
        // content}}. Codex rollout: {type:"response_item", payload:{type:
        // "message", role, content}}.
        let message = obj
            .get("payload")
            .filter(|p| p.get("type").and_then(|t| t.as_str()) == Some("message"))
            .or_else(|| obj.get("message"))
            .cloned()
            .unwrap_or(Value::Null);
        let raw_role = obj
            .get("role")
            .and_then(|v| v.as_str())
            .or_else(|| message.get("role").and_then(|v| v.as_str()));
        let role = match raw_role {
            Some("user") => "USER",
            Some("assistant") => "ASSISTANT",
            _ => continue,
        };
        let content = message.get("content").cloned().unwrap_or(Value::Null);
        let mut text = String::new();
        match content {
            Value::String(s) => text.push_str(&s),
            Value::Array(blocks) => {
                for block in blocks {
                    let kind = block.get("type").and_then(|v| v.as_str());
                    if matches!(kind, Some("text") | Some("input_text") | Some("output_text")) {
                        if let Some(t) = block.get("text").and_then(|v| v.as_str()) {
                            if !text.is_empty() {
                                text.push(' ');
                            }
                            text.push_str(t);
                        }
                    }
                }
            }
            _ => {}
        }
        // Cursor injects system blocks (<mcp_meta_tools>, rules, reminders)
        // as "user" messages: from users keep only what they typed.
        let cleaned = if role == "USER" {
            let queries = extract_tag_contents(&text, "user_query");
            if !queries.is_empty() {
                queries.join(" ")
            } else if text.trim_start().starts_with('<') {
                continue;
            } else {
                text
            }
        } else {
            text
        };
        let flattened = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        if flattened.is_empty() {
            continue;
        }
        let redacted = redact_secrets(&flattened);
        if role == "ASSISTANT" {
            pending_answer = Some(redacted);
            continue;
        }
        flush(&mut out, &mut pending_answer);
        out.push_str("USER: ");
        out.push_str(&redacted);
        out.push('\n');
    }
    flush(&mut out, &mut pending_answer);
    out
}

fn extract_tag_contents(text: &str, tag: &str) -> Vec<String> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        match after.find(&close) {
            Some(end) => {
                out.push(after[..end].trim().to_string());
                rest = &after[end + close.len()..];
            }
            None => {
                out.push(after.trim().to_string());
                break;
            }
        }
    }
    out
}

/// Redacts credentials before anything reaches the store: the same
/// filter as the conversation index (`memorypilot_core::secrets`).
pub fn redact_secrets(text: &str) -> String {
    memorypilot_core::secrets::redact(text).into_owned()
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(max).collect();
    cut.push_str("\n…");
    cut
}

/// Keeps the most recent part of the text when it exceeds `max` bytes.
fn truncate_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_string()
}

fn is_memorypilot_command(command: Option<&str>) -> bool {
    command
        .map(|c| c.contains("MemoryPilot") && c.contains("--hook"))
        .unwrap_or(false)
}

/// The JSON object in `path`, or `default` when the file does not exist.
/// A file that exists but cannot be read or parsed, or whose root is not
/// an object, is an error: taking it for `default` and writing that back
/// erased the user's settings.
fn read_json_or(path: &Path, default: Value) -> Result<Value, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(default),
        Err(error) => return Err(format!("cannot read {}: {}", path.display(), error)),
    };
    let value: Value = serde_json::from_str(&raw).map_err(|error| {
        format!("{} is not valid JSON ({}): fix or move it, nothing was written", path.display(), error)
    })?;
    if !value.is_object() {
        return Err(format!("{} does not hold a JSON object: fix or move it, nothing was written", path.display()));
    }
    Ok(value)
}

/// Writes `value` to `path` through a temporary file renamed over it, after
/// a dated copy of the previous file (`<name>.<YYYYMMDD-HHMMSS>.bak`): a
/// single `.json.bak` was overwritten by the next install.
pub(crate) fn write_json_with_backup(path: &Path, value: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    if path.exists() {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S%.3f");
        let backup = path.with_file_name(format!("{}.{}.bak", name, stamp));
        std::fs::copy(path, &backup).map_err(|e| format!("backup of {} to {}: {}", path.display(), backup.display(), e))?;
    }
    let rendered = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = path.with_file_name(format!(".{}.{}.tmp", name, std::process::id()));
    std::fs::write(&tmp, rendered).map_err(|e| format!("write {}: {}", tmp.display(), e))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("replace {}: {}", path.display(), e)
    })
}

/// The object under `key` of the object `value`, created when missing.
fn ensure_object<'a>(value: &'a mut Value, key: &str) -> Result<&'a mut serde_json::Map<String, Value>, String> {
    let root = value.as_object_mut().ok_or_else(|| "the settings root is not a JSON object".to_string())?;
    let slot = root.entry(key.to_string()).or_insert_with(|| json!({}));
    if slot.is_null() {
        *slot = json!({});
    }
    slot.as_object_mut()
        .ok_or_else(|| format!("\"{}\" is not a JSON object: fix or move it, nothing was written", key))
}

/// The hooks one agent gets: `(event, --hook argument, matcher, timeout)`.
/// Every event MemoryPilot ever installed is listed, with `None` for the
/// ones this agent does not get, so a reinstall also removes them.
/// The distilling hooks (`stop`, `session-end`) come only with `with_ingest`.
/// Indexing must never enable a task transfer.
fn wanted_hooks(agent: &str, with_ingest: bool, index_codex: bool) -> Vec<(&'static str, Option<&'static str>, &'static str, u64)> {
    let indexed = index_codex || agent != "codex";
    let session_end = match (with_ingest, indexed) {
        (true, _) => Some("session-end"),
        (false, true) => Some("session-index"),
        (false, false) => None,
    };
    let stop = with_ingest.then_some("stop");
    if agent == "cursor" {
        return vec![
            ("sessionStart", Some("session-start"), "", 20),
            ("beforeSubmitPrompt", None, "", 5),
            ("afterAgentResponse", None, "", 5),
            ("stop", stop, "", 10),
            ("sessionEnd", session_end, "", 10),
        ];
    }
    vec![
        ("SessionStart", Some("session-start"), "startup|resume|clear|compact", 20),
        ("UserPromptSubmit", (agent == "claude").then_some("user-prompt"), "", 10),
        ("Stop", stop, if agent=="codex" {""} else {"*"}, 10),
        ("SessionEnd", session_end, if agent=="codex" {""} else {"*"}, 10),
    ]
}

/// Cursor format: `hooks.<event> = [{command, timeout}]`.
fn install_cursor(exe: &str, home: &Path, with_ingest: bool, index_codex: bool) -> Result<PathBuf, String> {
    let path = home.join(".cursor").join("hooks.json");
    let mut config = read_json_or(&path, json!({ "version": 1, "hooks": {} }))?;
    if config.get("version").is_none() {
        config["version"] = json!(1);
    }
    let hooks = ensure_object(&mut config, "hooks")?;
    for (event, arg, _, timeout) in wanted_hooks("cursor", with_ingest, index_codex) {
        let mut entries: Vec<Value> = hooks.get(event).and_then(|list| list.as_array()).cloned().unwrap_or_default();
        entries.retain(|h| !is_memorypilot_command(h.get("command").and_then(|c| c.as_str())));
        if let Some(arg) = arg {
            entries.push(json!({
                "command": format!("\"{}\" --hook {} --agent cursor", exe, arg),
                "timeout": timeout
            }));
        }
        if entries.is_empty() {
            hooks.remove(event);
        } else {
            hooks.insert(event.into(), Value::Array(entries));
        }
    }
    write_json_with_backup(&path, &config)?;
    Ok(path)
}

/// Claude Code and Codex format: `hooks.<Event> = [{matcher, hooks:[{type,
/// command, timeout}]}]`. Other settings and hooks are preserved.
fn install_matcher_style(exe: &str, path: &Path, agent: &str, with_ingest: bool, index_codex: bool) -> Result<PathBuf, String> {
    let mut config = read_json_or(path, json!({}))?;
    let hooks = ensure_object(&mut config, "hooks")?;
    for (event, arg, matcher, timeout) in wanted_hooks(agent, with_ingest, index_codex) {
        let mut groups: Vec<Value> = hooks.get(event).and_then(|list| list.as_array()).cloned().unwrap_or_default();
        // Drop our previous entries, then groups left empty.
        for group in groups.iter_mut() {
            if let Some(inner) = group.get_mut("hooks").and_then(|h| h.as_array_mut()) {
                inner.retain(|h| !is_memorypilot_command(h.get("command").and_then(|c| c.as_str())));
            }
        }
        groups.retain(|g| {
            g.get("hooks")
                .and_then(|h| h.as_array())
                .map(|h| !h.is_empty())
                .unwrap_or(true)
        });
        if let Some(arg) = arg {
            let mut group = json!({
                "hooks": [{
                    "type": "command",
                    "command": format!("\"{}\" --hook {} --agent {}", exe, arg, agent),
                    "timeout": timeout
                }]
            });
            // UserPromptSubmit takes no matcher.
            if !matcher.is_empty() {
                group["matcher"] = json!(matcher);
            }
            groups.push(group);
        }
        if groups.is_empty() {
            hooks.remove(event);
        } else {
            hooks.insert(event.into(), Value::Array(groups));
        }
    }
    write_json_with_backup(path, &config)?;
    Ok(path.to_path_buf())
}

/// Entry point for `--install-hooks [--with-ingest]` (alias
/// `--install-cursor-hooks`): Cursor always, Claude Code and Codex when their
/// config folder exists.
pub fn install_hooks(args: &[String]) {
    // Legacy install options now control only the existing conversation index.
    let index_codex = !args.iter().any(|arg| matches!(arg.as_str(), "--without-codex-index" | "--without-handoff"))
        && (args.iter().any(|arg| matches!(arg.as_str(), "--with-codex-index" | "--with-handoff"))
            || memorypilot_core::conversations::codex::enabled());
    let with_ingest = args.iter().any(|a| a == "--with-ingest");
    let exe = match std::env::current_exe().and_then(|p| p.canonicalize()) {
        Ok(exe) => exe.to_string_lossy().to_string(),
        Err(error) => {
            eprintln!("Cannot resolve MemoryPilot path: {}", error);
            std::process::exit(1);
        }
    };
    let Some(home) = dirs::home_dir() else {
        eprintln!("Cannot find home directory");
        std::process::exit(1);
    };
    let mut results = vec![("Cursor", install_cursor(&exe, &home, with_ingest, index_codex))];
    if home.join(".claude").is_dir() {
        let path = home.join(".claude").join("settings.json");
        results.push(("Claude Code", install_matcher_style(&exe, &path, "claude", with_ingest, index_codex)));
    }
    if home.join(".codex").is_dir() {
        let path = home.join(".codex").join("hooks.json");
        results.push(("Codex", install_matcher_style(&exe, &path, "codex", with_ingest, index_codex)));
    }
    let mut failed = false;
    for (agent, result) in results {
        match result {
            Ok(path) => println!("{} hooks installed in {}", agent, path.display()),
            Err(error) => {
                failed = true;
                eprintln!("{} hooks failed: {}", agent, error);
            }
        }
    }
    if !failed {
        let marker=hook_path(memorypilot_core::layout::Area::State,"codex-index.enabled");
        let change=if index_codex {std::fs::write(&marker,b"1")} else if marker.exists(){std::fs::remove_file(&marker)}else{Ok(())};
        if let Err(error)=change{eprintln!("Could not update Codex index settings: {error}");failed=true;}
    }
    if failed {
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_hooks_need_an_explicit_request_for_each_event() {
        let args = ["--with-handoff".to_string()];
        for payload in [
            json!({}),
            json!({"prompt":"continue", "handoff_requested":false}),
            json!({"last_assistant_message":"done", "handoff_requested":"true"}),
            json!({"prompt":"handoff_requested=true"}),
        ] {
            for event in ["session-start", "user-prompt", "handoff-stop"] {
                assert!(!handoff_requested(&args, event, &payload));
            }
        }
        let read = json!({"handoff_requested":"read"});
        let publish = json!({"handoff_requested":"publish"});
        assert!(!handoff_requested(&[], "session-start", &read));
        assert!(handoff_requested(&args, "session-start", &read));
        assert!(!handoff_requested(&args, "session-start", &publish));
        for event in ["user-prompt", "handoff-stop"] {
            assert!(!handoff_requested(&args, event, &read));
            assert!(handoff_requested(&args, event, &publish));
        }
        assert!(!handoff_requested(&args, "session-index", &publish));
    }

    fn hit(id: &str, kind: &str, project: Option<&str>, score: f64) -> SearchResult {
        SearchResult {
            memory: crate::db::Memory {
                id: id.into(),
                content: format!("contenu de {id}"),
                kind: kind.into(),
                project: project.map(String::from),
                tags: Vec::new(),
                source: "test".into(),
                importance: 3,
                expires_at: None,
                created_at: "2026-11-01T10:00:00+00:00".into(),
                updated_at: "2026-11-02T10:00:00+00:00".into(),
                metadata: None,
                last_accessed_at: None,
                access_count: 0,
            },
            score,
            sources: Vec::new(),
        }
    }

    #[test]
    fn index_lock_is_held_by_a_live_owner_only() {
        let path = std::env::temp_dir().join(format!("mp-index-lock-{}.lock", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let lock = IngestLock::try_acquire_at(path.clone()).expect("free lock");
        assert_eq!(std::fs::read_to_string(&path).expect("pid"), std::process::id().to_string());
        assert!(IngestLock::try_acquire_at(path.clone()).is_none(), "held by this live process");
        drop(lock);
        assert!(!path.exists(), "released on drop");

        // An owner that exited without dropping the lock (process::exit, kill).
        std::fs::write(&path, u32::MAX.to_string()).expect("dead owner");
        let lock = IngestLock::try_acquire_at(path.clone()).expect("a dead owner's lock is replaced at once");

        // Taken over by another run meanwhile: not ours to remove any more.
        std::fs::write(&path, "1").expect("other owner");
        drop(lock);
        assert!(path.exists(), "another owner's lock is left alone");
        let _ = std::fs::remove_file(&path);
    }

    /// A one-request HTTP server on a free local port, answering `status`
    /// and `body`; returns its port and what it received.
    fn one_answer_server(status: &'static str, body: &'static str) -> (u16, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let served = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut received = Vec::new();
            let mut chunk = [0u8; 4096];
            // Headers, then the body its Content-Length announces.
            loop {
                let read = stream.read(&mut chunk).expect("read");
                received.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&received).to_string();
                if let Some((head, sent)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|value| value.trim().parse::<usize>().unwrap_or(0)))
                        .unwrap_or(0);
                    if sent.len() >= length {
                        break;
                    }
                }
                if read == 0 {
                    break;
                }
            }
            let answer = format!("HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", status, body.len(), body);
            stream.write_all(answer.as_bytes()).expect("write");
            String::from_utf8_lossy(&received).to_string()
        });
        (port, served)
    }

    #[test]
    fn the_running_server_answers_the_prompt_hook() {
        let payload = json!({ "prompt": "how is the update server deployed", "session_id": "s1" });

        let (port, served) = one_answer_server("200 OK", r#"{"context":"Relevant memories"}"#);
        assert!(matches!(ask_server_at(port, "secret-token", &payload), ServerAnswer::Answered(Some(context)) if context == "Relevant memories"));
        let received = served.join().expect("server");
        assert!(received.starts_with(&format!("POST {} ", PROMPT_ROUTE)), "{received}");
        assert!(received.to_ascii_lowercase().contains("authorization: bearer secret-token"), "{received}");
        assert!(received.contains("how is the update server deployed"), "the payload goes as it came: {received}");

        let (port, served) = one_answer_server("200 OK", r#"{"context":null}"#);
        assert!(matches!(ask_server_at(port, "secret-token", &payload), ServerAnswer::Answered(None)), "nothing to inject is an answer, not a failure");
        served.join().expect("server");
    }

    #[test]
    fn the_token_goes_to_a_running_memorypilot_server_only() {
        assert_eq!(server_address(&server_address_line(4242, 7437)), Some((4242, 7437)));
        assert_eq!(server_address("7437"), None, "a port without its process is not trusted");
        assert_eq!(server_address("x 7437"), None);
        assert_eq!(server_address(""), None);

        assert!(is_server_command("/Users/someone/.local/bin/MemoryPilot --http 7437"));
        assert!(!is_server_command("/Users/someone/.local/bin/MemoryPilot --hook user-prompt --agent claude"));
        assert!(!is_server_command("/usr/bin/python3 -m http.server --http 7437"));
        assert!(!is_server_command("/tmp/NotMemoryPilot --http 7437"));
        assert!(!is_server_command(""));

        // This test process is alive and is not a server; no process has this number.
        assert!(!is_running_server(std::process::id()));
        assert!(!is_running_server(u32::MAX - 1));
    }

    #[test]
    fn a_long_answer_of_the_server_is_cut_as_a_local_one() {
        let long = "x".repeat(MAX_PROMPT_CONTEXT_CHARS * 3);
        let body: &'static str = Box::leak(json!({ "context": long }).to_string().into_boxed_str());
        let (port, served) = one_answer_server("200 OK", body);
        let payload = json!({ "prompt": "how is the update server deployed", "session_id": "s1" });
        let ServerAnswer::Answered(Some(context)) = ask_server_at(port, "secret-token", &payload) else {
            panic!("no answer");
        };
        assert!(context.chars().count() <= MAX_PROMPT_CONTEXT_CHARS + 16, "{} characters", context.chars().count());
        served.join().expect("server");
    }

    #[test]
    fn a_server_that_cannot_answer_leaves_the_search_to_this_process() {
        let payload = json!({ "prompt": "how is the update server deployed", "session_id": "s1" });

        // An older server without the route, a refused token, an answer of another shape.
        for (status, body) in [("404 Not Found", r#"{"error":"Not found"}"#), ("401 Unauthorized", r#"{"error":"unauthorized"}"#), ("200 OK", r#"{"status":"ok"}"#)] {
            let (port, served) = one_answer_server(status, body);
            assert!(matches!(ask_server_at(port, "secret-token", &payload), ServerAnswer::Unreachable), "{status} {body}");
            served.join().expect("server");
        }

        // Nothing listens on the port the file names (a server that stopped).
        let free_port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            listener.local_addr().expect("addr").port()
        };
        assert!(matches!(ask_server_at(free_port, "secret-token", &payload), ServerAnswer::Unreachable));
    }

    /// A sub-agent report, another session's message or a compaction summary
    /// reaches the hook as a prompt: a quarter of the injections answered one.
    #[test]
    fn a_prompt_written_by_a_machine_is_not_searched() {
        for prompt in [
            "<task-notification>\n<task-id>a1</task-id>\n<result>The build of the billing exporter passed.</result>\n</task-notification>",
            "<side-sessions-event>The session that audits the storage layer ended its turn.</side-sessions-event>",
            "<ci-monitor-event>The checks of the pull request failed on the lint job.</ci-monitor-event>",
            "This session is being continued from a previous conversation that ran out of context. The summary below covers it.",
            "<system-reminder>The date is known.</system-reminder>\n<task-notification>The export of the invoices ended.</task-notification>",
        ] {
            assert_eq!(prompt_query(prompt), None, "{}", prompt);
        }
        let typed = "pourquoi le hook reçoit un <task-notification> à chaque fin de sous-agent ?";
        assert_eq!(prompt_query(typed).as_deref(), Some(typed));
        let wrapped = "<system-reminder>The date is known.</system-reminder>\ncomment est déployé le site en production ?";
        assert!(prompt_query(wrapped).is_some());
    }

    #[test]
    fn prompt_without_a_topic_is_not_searched() {
        assert_eq!(prompt_query("ok vas-y"), None);
        assert_eq!(prompt_query("   "), None);
        assert_eq!(prompt_query("/code-review ultra sur la branche courante"), None);
        assert_eq!(
            prompt_query("  comment est déployé le site en production ?  ").as_deref(),
            Some("comment est déployé le site en production ?")
        );
        let long = "mot ".repeat(1000);
        assert_eq!(prompt_query(&long).expect("query").chars().count(), PROMPT_QUERY_CHARS);
    }

    #[test]
    fn prompt_memories_stay_in_scope_and_are_injected_once() {
        let results = vec![
            hit("a", "decision", Some("MonApp"), 1.0),
            hit("b", "fact", Some("autre-projet"), 0.95),
            hit("c", "credential", Some("monapp"), 0.9),
            hit("d", "preference", None, 0.8),
            hit("e", "transcript", None, 0.75),
            hit("f", "fact", Some("monapp"), 0.7),
            hit("g", "fact", Some("monapp"), 0.65),
            hit("h", "fact", Some("monapp"), 0.3),
        ];
        let ids = |picked: Vec<&SearchResult>| picked.iter().map(|hit| hit.memory.id.clone()).collect::<Vec<_>>();

        assert_eq!(ids(pick_prompt_memories(&results, Some("monapp"), &[])), ["a", "d", "f"], "project or global, three at most");
        assert_eq!(ids(pick_prompt_memories(&results, Some("monapp"), &["a".into(), "d".into()])), ["f", "g"], "already injected ones are skipped");
        assert_eq!(ids(pick_prompt_memories(&results, None, &[])), ["d"], "no project detected: global only");
        assert!(pick_prompt_memories(&[], Some("monapp"), &[]).is_empty());
        assert_eq!(session_budget_left(0), MAX_SESSION_MEMORIES);
        assert_eq!(session_budget_left(MAX_SESSION_MEMORIES - 1), 1);
        assert_eq!(session_budget_left(MAX_SESSION_MEMORIES), 0);
        assert_eq!(session_budget_left(MAX_SESSION_MEMORIES + 5), 0, "a session past the cap gets nothing more");

        let text = render_prompt_memories(&pick_prompt_memories(&results, Some("monapp"), &[]));
        assert!(text.contains("[decision · MonApp · 2026-11-02 · id:a]\ncontenu de a"));
        assert!(text.contains("[preference · global · 2026-11-02 · id:d]"));
    }

    #[test]
    fn install_drops_the_distilling_hooks_unless_asked() {
        let dir = std::env::temp_dir().join(format!("mp-install-hooks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("settings.json");
        let commands = |path: &Path, event: &str| -> Vec<String> {
            read_json_or(path, json!({})).expect("settings")["hooks"][event]
                .as_array()
                .map(|groups| {
                    groups
                        .iter()
                        .flat_map(|g| g["hooks"].as_array().cloned().unwrap_or_default())
                        .filter_map(|h| h["command"].as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default()
        };

        std::fs::write(&path, r#"{"hooks":{"Stop":[{"matcher":"*","hooks":[{"type":"command","command":"other-tool --notify"}]}]}}"#).expect("write");
        install_matcher_style("/bin/MemoryPilot", &path, "claude", true, false).expect("install with ingest");
        assert_eq!(commands(&path, "Stop"), ["other-tool --notify", "\"/bin/MemoryPilot\" --hook stop --agent claude"]);
        assert_eq!(commands(&path, "SessionEnd"), ["\"/bin/MemoryPilot\" --hook session-end --agent claude"]);

        install_matcher_style("/bin/MemoryPilot", &path, "claude", false, false).expect("install");
        assert_eq!(commands(&path, "Stop"), ["other-tool --notify"], "ours is removed, the user's stays");
        assert_eq!(commands(&path, "SessionEnd"), ["\"/bin/MemoryPilot\" --hook session-index --agent claude"]);
        assert_eq!(commands(&path, "UserPromptSubmit"), ["\"/bin/MemoryPilot\" --hook user-prompt --agent claude"]);
        assert_eq!(commands(&path, "SessionStart").len(), 1);
        let config = read_json_or(&path, json!({})).expect("settings");
        assert!(config["hooks"]["UserPromptSubmit"][0].get("matcher").is_none());

        let codex = dir.join("hooks.json");
        install_matcher_style("/bin/MemoryPilot", &codex, "codex", false, false).expect("codex");
        let config = read_json_or(&codex, json!({})).expect("codex hooks");
        let events: Vec<&String> = config["hooks"].as_object().expect("hooks").keys().collect();
        assert_eq!(events, ["SessionStart"], "Codex sessions are not indexed and get no per-prompt recall");
        install_matcher_style("/bin/MemoryPilot", &codex, "codex", false, true).unwrap();
        install_matcher_style("/bin/MemoryPilot", &codex, "codex", false, true).unwrap();
        let config=read_json_or(&codex,json!({})).unwrap();
        assert_eq!(commands(&codex, "SessionStart"), [r#""/bin/MemoryPilot" --hook session-start --agent codex"#]);
        assert_eq!(commands(&codex, "SessionEnd"), [r#""/bin/MemoryPilot" --hook session-index --agent codex"#]);
        assert!(config["hooks"].get("Stop").is_none());
        assert!(config["hooks"].get("UserPromptSubmit").is_none());
        for agent in ["cursor", "claude", "codex"] {
            for ingest in [false, true] {
                for (_, hook, _, _) in wanted_hooks(agent, ingest, true) {
                    assert_ne!(hook, Some("handoff-stop"));
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The ingest state is one file for every transcript: concurrent ingests
    /// of different transcripts lost each other's cursor (and shared one
    /// temporary file), and a corrupt file reset every cursor silently.
    #[test]
    fn ingest_cursors_survive_concurrent_writers_and_a_corrupt_file() {
        let dir = std::env::temp_dir().join(format!("mp-ingest-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join(STATE_FILE);
        let lock = dir.join("state.lock");
        let quiet = |_: &str| {};

        let writers: Vec<_> = (0..8)
            .map(|writer| {
                let (path, lock) = (path.clone(), lock.clone());
                std::thread::spawn(move || {
                    for cursor in 1..=25 {
                        save_cursor_at(&path, &lock, &format!("transcript-{writer}"), cursor, &|_: &str| {}).expect("save");
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().expect("writer");
        }
        let state = load_state_at(&path, &quiet).expect("state");
        assert_eq!(state.len(), 8, "a cursor was lost: {state:?}");
        assert!(state.values().all(|cursor| *cursor == 25), "{state:?}");

        std::fs::write(&path, "{\"transcript-0\": 4").expect("corrupt");
        let notes = std::sync::Mutex::new(Vec::new());
        let state = load_state_at(&path, &|note: &str| notes.lock().unwrap().push(note.to_string())).expect("read");
        assert!(state.is_empty());
        assert_eq!(notes.lock().unwrap().len(), 1, "the reset is said");
        let kept: Vec<String> = std::fs::read_dir(&dir)
            .expect("list")
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .filter(|name| name.contains(".corrupt-"))
            .collect();
        assert_eq!(kept.len(), 1, "the corrupt file is kept aside");
        assert_eq!(std::fs::read_to_string(dir.join(&kept[0])).expect("kept"), "{\"transcript-0\": 4");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A settings file that does not parse, or whose root is an array, used
    /// to be read as `{}` (or to panic) and written back: the user's
    /// settings were gone. Now nothing is written and the error says why.
    #[test]
    fn install_leaves_an_unreadable_settings_file_alone() {
        let dir = std::env::temp_dir().join(format!("mp-install-broken-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("settings.json");
        let entries = |dir: &Path| std::fs::read_dir(dir).expect("list").count();

        for broken in [r#"{"model":"opus", "hooks": {"#, r#"[{"model":"opus"}]"#, r#"{"hooks":[1]}"#] {
            std::fs::write(&path, broken).expect("write");
            let error = install_matcher_style("/bin/MemoryPilot", &path, "claude", false, false).expect_err("must refuse");
            assert!(error.contains("nothing was written"), "{error}");
            assert_eq!(std::fs::read_to_string(&path).expect("read"), broken, "the file is left as it was");
            assert_eq!(entries(&dir), 1, "no backup, no temporary file");
        }
        let cursor_home = dir.join("home");
        std::fs::create_dir_all(cursor_home.join(".cursor")).expect("cursor dir");
        std::fs::write(cursor_home.join(".cursor").join("hooks.json"), "[]").expect("write");
        assert!(install_cursor("/bin/MemoryPilot", &cursor_home, false, false).is_err(), "an array root is refused");

        // A valid file: a dated backup is kept, the new content replaces it.
        std::fs::write(&path, r#"{"model":"opus"}"#).expect("write");
        install_matcher_style("/bin/MemoryPilot", &path, "claude", false, false).expect("install");
        let config = read_json_or(&path, json!({})).expect("settings");
        assert_eq!(config["model"], "opus", "other settings are kept");
        let backups: Vec<String> = std::fs::read_dir(&dir)
            .expect("list")
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .filter(|name| name.starts_with("settings.json.") && name.ends_with(".bak"))
            .collect();
        assert_eq!(backups.len(), 1, "{backups:?}");
        assert_eq!(std::fs::read_to_string(dir.join(&backups[0])).expect("backup"), r#"{"model":"opus"}"#);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chunk_ranges_cover_every_line_in_order() {
        let lines: Vec<String> = (0..1000).map(|i| format!("line {i} {}", "x".repeat(i % 50))).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let ranges = chunk_ranges(&refs, 4_000);
        assert!(ranges.len() > 1);
        let mut next = 0;
        for range in &ranges {
            assert_eq!(range.start, next, "gap or overlap");
            assert!(range.end > range.start);
            let bytes: usize = refs[range.clone()].iter().map(|l| l.len() + 1).sum();
            assert!(bytes <= 4_000 || range.len() == 1);
            next = range.end;
        }
        assert_eq!(next, refs.len());
        let long = "y".repeat(10_000);
        assert_eq!(chunk_ranges(&["a", &long, "b"], 4_000), vec![0..1, 1..2, 2..3]);
    }

    #[test]
    fn converts_cursor_jsonl() {
        let jsonl = r#"{"role":"user","message":{"content":[{"type":"text","text":"<user_query>\nOn garde Postgres pour la prod.\n</user_query>"}]}}
{"role":"assistant","message":{"content":[{"type":"text","text":"I'm checking the config first."},{"type":"tool_use","name":"x"}]}}
{"role":"assistant","message":{"content":[{"type":"text","text":"D'accord.\nJe note."}]}}
not json
{"role":"tool","message":{"content":"ignored"}}
{"role":"user","message":{"content":[{"type":"text","text":"<mcp_meta_tools>\nDo not call mcp_auth in parallel.\n</mcp_meta_tools>"}]}}"#;
        let out = cursor_jsonl_to_transcript(jsonl);
        assert_eq!(
            out,
            "USER: On garde Postgres pour la prod.\nASSISTANT: D'accord. Je note.\n"
        );
    }

    #[test]
    fn redacts_obvious_secrets() {
        let out = redact_secrets("clé sk-aB3xY9kL2mN8pQ4rS7tU1v et IBAN GB53REVO23012063435124 ok");
        assert!(!out.contains("sk-aB3x"));
        assert!(!out.contains("GB53REVO"));
        assert!(out.contains("[secret masked: openai "));
        assert!(out.contains("[secret masked: iban "));
        assert!(out.ends_with(" ok"));
        // Glued to `token=` or inside JSON quotes: the old space-only split missed both.
        let glued = redact_secrets(r#"token=ghp_aB3xY9kL2mN8pQ4rS7tU1vW5zA6bC0dE2fGh {"key":"ghp_aB3xY9kL2mN8pQ4rS7tU1vW5zA6bC0dE2fGh"}"#);
        assert!(!glued.contains("ghp_aB3x"), "{}", glued);
        assert_eq!(redact_secrets("MemoryPilot est un serveur MCP"), "MemoryPilot est un serveur MCP");
    }

    #[test]
    fn converts_claude_code_and_codex_jsonl() {
        let jsonl = r#"{"type":"user","message":{"role":"user","content":"On passe sur Resend pour les emails."}}
{"type":"user","isMeta":true,"message":{"role":"user","content":"Caveat: ignored"}}
{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"x"}]}}
{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Noté."},{"type":"tool_use","name":"Bash"}]}}
{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Codex ok."}]}}"#;
        assert_eq!(
            cursor_jsonl_to_transcript(jsonl),
            // "Noté." is mid-turn narration: only the turn's last answer stays.
            "USER: On passe sur Resend pour les emails.\nASSISTANT: Codex ok.\n"
        );
    }

    #[test]
    fn agent_narration_is_filtered() {
        use crate::db::Database;
        assert!(Database::is_agent_narration("checking licenses confirms no gpl in the runtime."));
        assert!(Database::is_agent_narration("that leaves 4 remaining high-severity issues."));
        assert!(Database::is_agent_narration("je vais vérifier le build maintenant."));
        assert!(!Database::is_agent_narration("better-auth 1.7 keeps identical string keys, so 2fa data stays readable."));
        assert!(!Database::is_agent_narration("le déploiement passe par launchctl kickstart."));
    }

    #[test]
    fn detects_agent_from_payload() {
        assert_eq!(detect_agent(&[], &json!({"workspace_roots": ["/x"]})), "cursor");
        assert_eq!(detect_agent(&[], &json!({"cwd": "/x"})), "claude");
        let args = vec!["--agent".to_string(), "codex".to_string()];
        assert_eq!(detect_agent(&args, &json!({})), "codex");
    }

    #[test]
    fn claude_hook_stands_down_inside_cursor() {
        let cursor_payload = json!({"cursor_version": "3.20.1", "workspace_roots": ["/x"]});
        assert!(is_cursor_running_foreign_hook("claude", &cursor_payload));
        assert!(!is_cursor_running_foreign_hook("cursor", &cursor_payload));
        assert!(!is_cursor_running_foreign_hook("claude", &json!({"session_id": "s", "cwd": "/x"})));
    }

    #[test]
    fn session_start_is_served_once_per_session() {
        let dir = std::env::temp_dir().join(format!("mp-session-marks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let payload = json!({"session_id": "abc", "source": "startup"});
        assert!(claim_session_start(&dir, &payload));
        assert!(!claim_session_start(&dir, &payload), "same session twice");
        assert!(!claim_session_start(&dir, &json!({"conversation_id": "abc", "source": "startup"})));
        assert!(claim_session_start(&dir, &json!({"session_id": "abc", "source": "compact"})));
        assert!(claim_session_start(&dir, &json!({"session_id": "other"})));
        assert!(claim_session_start(&dir, &json!({})), "no id: always served");
        assert!(claim_session_start(&dir, &json!({})));
        for ambiguous in [
            json!({"session_id": "abc", "conversation_id": "other"}),
            json!({"session_id": "abc", "conversation_id": null}),
            json!({"session_id": "abc", "agent_id": "child"}),
            json!({"session_id": "  "}),
            json!({"session_id": "not an id"}),
        ] {
            assert_eq!(start_identity(&ambiguous), None);
            assert!(claim_session_start(&dir, &ambiguous));
            assert!(claim_session_start(&dir, &ambiguous));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_start_receipts_preserve_two_windows_without_recording_their_ids() {
        let dir = std::env::temp_dir().join(format!("mp-receipts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(INJECTIONS_FILE);
        let workspace = dir.to_str().unwrap();
        std::fs::write(&path, json!({workspace: chrono::Utc::now().to_rfc3339()}).to_string()).unwrap();
        for id in ["window-one", "window-two", "window-one"] {
            let payload = json!({"session_id": id, "prompt": "private text"});
            record_injection(&path, workspace, "claude", start_identity(&payload).unwrap());
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("window-") && !raw.contains("private text"));
        let trace: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(trace["version"], 2);
        assert!(trace.as_object().unwrap().values().all(|field| !field.is_string()), "old readers skip v2");
        let receipts = trace["injections"].as_array().unwrap();
        assert_eq!(receipts.len(), 2);
        assert_ne!(receipts[0]["conversation_sha256"], receipts[1]["conversation_sha256"]);
        assert_eq!(receipts[1]["conversation_sha256"], "3bc81dfac0c82777b1380e8d89b19bf4ff08a65ff18bedfd6e5f06fa10cd6e47");
        assert_eq!(receipts[1]["workspace"], workspace);
        assert!(receipts[1]["at_ms"].is_u64());
        record_injection(&path, workspace, "cursor", "window-one");
        let trace: InjectionTrace = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(trace.injections.len(), 3, "ids are namespaced by agent");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncate_bytes_keeps_tail_on_char_boundary() {
        let out = truncate_bytes("ééééé", 5);
        assert!(out.len() <= 5 && out.chars().all(|c| c == 'é'));
    }
}
