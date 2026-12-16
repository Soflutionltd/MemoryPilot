//! One engine per machine.
//!
//! Every agent starts its own MemoryPilot over stdio, and each of those
//! processes would load the models for itself, then free them after a quiet
//! while and load them again. When the HTTP server of this installation
//! runs, the stdio process hands it the calls that need the models: they
//! are loaded once, and every agent keeps them warm for the others.
//!
//! The call goes to this machine only, with the installation's token, to a
//! process checked to be the MemoryPilot server of the same version. With
//! no such server, or when it does not answer, the call runs here as it
//! always did.

use serde_json::{json, Value};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// `_meta` key of a relayed call: who the stdio process answers for.
pub const RELAY_META: &str = "com.soflution.memorypilot/relay";

/// The tools that run the models: a search, a recall, a write that is
/// embedded. Anything else is as fast here and stays here, and so does what
/// belongs to this process (working memory, the file watcher, settings).
const RELAYED: &[&str] = &[
    "search_memory",
    "recall",
    "recall_episode",
    "get_project_brain",
    "find_conversation",
    "search_in_conversation",
    "add_memory",
    "undo_add",
    "add_memories",
];

/// A local server that is there accepts the connection at once.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
/// The longest a relayed write may take (a batch is embedded and linked).
const WRITE_TIMEOUT: Duration = Duration::from_secs(120);
/// A read that takes longer than this is run here instead: a server that
/// stopped answering must not hold every search of every agent.
const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// A server that runs says so at once.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(2);
/// How long what is known of the running server is trusted.
const SERVER_CHECK_EVERY: Duration = Duration::from_secs(30);

/// The server calls go to, or the fact that there is none, and when that
/// was last checked.
struct Known {
    server: Option<(u16, String)>,
    checked: Instant,
}

static KNOWN: Mutex<Option<Known>> = Mutex::new(None);

fn disabled() -> bool {
    std::env::var("MEMORYPILOT_RELAY").is_ok_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "off" | "0" | "false"))
        // A server asked to show secrets in clear answers differently from one that masks them.
        || std::env::var("MEMORYPILOT_SECRETS").is_ok_and(|value| value.trim() == "reveal")
}

/// The tool a call runs: `memory_admin` only carries another one.
fn effective<'a>(name: &'a str, args: &'a Value) -> &'a str {
    if name == "memory_admin" {
        args.get("action").and_then(|action| action.as_str()).unwrap_or(name)
    } else {
        name
    }
}

/// Whether this call is handed to the running server when there is one.
fn is_relayed(name: &str, args: &Value) -> bool {
    let tool = effective(name, args);
    // A recall also reads the working memory, which lives in this process.
    RELAYED.contains(&tool) && (tool != "recall" || crate::working_memory::is_empty())
}

fn agent(answer_within: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        // Straight to this machine: a proxy named by the environment would
        // be handed the token and the call.
        .proxy(None)
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(answer_within))
        .build()
        .into()
}

/// The version the server on `port` reports, when it is a MemoryPilot.
fn server_version(port: u16, token: &str) -> Option<String> {
    let body = agent(HEALTH_TIMEOUT)
        .get(format!("http://127.0.0.1:{}/health", port))
        .header("Authorization", format!("Bearer {}", token))
        .call()
        .ok()?
        .body_mut()
        .read_to_string()
        .ok()?;
    let health: Value = serde_json::from_str(&body).ok()?;
    (health["server"] == "MemoryPilot").then(|| health["version"].as_str().map(String::from)).flatten()
}

/// The running server of this installation, of this very version: an older
/// or newer one may not know a tool, or answer it differently.
fn running_server() -> Option<(u16, String)> {
    if let Some(known) = KNOWN.lock().ok()?.as_ref().filter(|known| known.checked.elapsed() < SERVER_CHECK_EVERY) {
        return known.server.clone();
    }
    // Asked without holding the lock: a server slow to answer its health
    // check delays this call, not every other one.
    let server = crate::hooks::running_server().filter(|(port, token)| server_version(*port, token).as_deref() == Some(env!("CARGO_PKG_VERSION")));
    let mut known = KNOWN.lock().ok()?;
    let had_one = known.as_ref().is_some_and(|known| known.server.is_some());
    match (&server, had_one) {
        (Some((port, _)), false) => eprintln!("[MemoryPilot] searches and writes go to the local server on port {}: its models stay loaded", port),
        (None, true) => eprintln!("[MemoryPilot] the local server is gone: searches and writes run in this process again"),
        _ => {}
    }
    *known = Some(Known { server: server.clone(), checked: Instant::now() });
    server
}

/// Forgets the server: the next call looks for it again.
fn forget_server() {
    if let Ok(mut known) = KNOWN.lock() {
        *known = Some(Known { server: None, checked: Instant::now() });
    }
}

/// The `tools/call` sent on: the caller's own `_meta` (a hub's, if any),
/// plus the agent and the conversation only this process can tell.
fn relayed_params(params: &Value) -> Value {
    let mut params = params.clone();
    let mut relay = serde_json::Map::new();
    if let Some(agent) = crate::caller::agent() {
        relay.insert("client".into(), json!(agent));
    }
    if let Some(conversation) = crate::active_session::calling_conversation() {
        relay.insert("conversation_id".into(), json!(conversation));
    }
    // The files this agent works on weigh on a search; the server watches none.
    relay.insert("boost_keywords".into(), json!(crate::tools::local_boost_keywords()));
    if !params.get("_meta").is_some_and(Value::is_object) {
        params["_meta"] = json!({});
    }
    params["_meta"][RELAY_META] = Value::Object(relay);
    params
}

/// Why a relayed call has no result.
#[derive(Debug, PartialEq)]
struct Failure {
    /// False when the server was never handed the call (nothing listens
    /// there any more): it cannot have done anything.
    reached: bool,
    message: String,
}

/// Sends one `tools/call` to the server and returns its result.
fn send(port: u16, token: &str, params: &Value, answer_within: Duration) -> Result<Value, Failure> {
    let reached = |message: String| Failure { reached: true, message };
    let request = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params });
    let mut response = agent(answer_within)
        .post(format!("http://127.0.0.1:{}/mcp", port))
        .header("Authorization", format!("Bearer {}", token))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .send(request.to_string())
        .map_err(|error| Failure {
            reached: !matches!(
                &error,
                ureq::Error::ConnectionFailed | ureq::Error::Timeout(ureq::Timeout::Connect)
            ) && !matches!(&error, ureq::Error::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused),
            message: error.to_string(),
        })?;
    let body = response.body_mut().read_to_string().map_err(|error| reached(error.to_string()))?;
    let mut answer: Value = serde_json::from_str(&body).map_err(|error| reached(format!("unreadable answer: {}", error)))?;
    match answer.get_mut("result").map(Value::take) {
        Some(result) if result.is_object() => Ok(result),
        _ => Err(reached(answer["error"]["message"].as_str().unwrap_or("answer without a result").to_string())),
    }
}

/// Runs a `tools/call`: on the running server of this installation when
/// the tool uses the models and there is one, else with `local`.
///
/// A read that the server fails is run here. A write is run here only when
/// the server was never handed it; once it was, running it again could
/// store it twice, so its failure is reported instead.
pub fn call(name: &str, args: &Value, params: &Value, local: impl FnOnce() -> Value) -> Value {
    if disabled() || !is_relayed(name, args) {
        return local();
    }
    let Some((port, token)) = running_server() else {
        return local();
    };
    let tool = effective(name, args);
    let reads = crate::tools::only_reads(tool);
    let asked = Instant::now();
    match send(port, &token, &relayed_params(params), if reads { READ_TIMEOUT } else { WRITE_TIMEOUT }) {
        Ok(result) => result,
        Err(failure) => {
            forget_server();
            if reads || !failure.reached {
                eprintln!("[MemoryPilot] local server on port {} not used for {} ({}), running it here", port, tool, failure.message);
                return local();
            }
            eprintln!("[MemoryPilot] local server on port {} failed {} after {} ms: {}", port, tool, asked.elapsed().as_millis(), failure.message);
            crate::protocol::tool_error(&format!(
                "The local MemoryPilot server did not confirm this {} ({}). It may have been stored: check with search_memory before sending it again.",
                tool, failure.message
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};

    /// A one-request HTTP server answering `body` to whatever it receives,
    /// after `delay`; gives back the request it read.
    fn answer_once(body: &'static str, delay: Duration) -> (u16, std::thread::JoinHandle<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        let served = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut head = String::new();
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("header");
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().expect("length");
                }
                if line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            let mut sent = vec![0u8; length];
            reader.read_exact(&mut sent).expect("body");
            std::thread::sleep(delay);
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
            format!("{}\n{}", head, String::from_utf8_lossy(&sent))
        });
        (port, served)
    }

    #[test]
    fn only_the_tools_that_run_the_models_are_relayed() {
        assert!(is_relayed("search_memory", &json!({})));
        assert!(is_relayed("memory_admin", &json!({ "action": "search_memory" })));
        for stays in ["remember_working", "recall_working", "get_memory", "update_memory", "delete_memory", "reveal_secret", "set_config", "changes_since"] {
            assert!(!is_relayed(stays, &json!({})), "{}", stays);
            assert!(!is_relayed("memory_admin", &json!({ "action": stays })), "{}", stays);
        }
    }

    #[test]
    fn a_call_reaches_the_server_with_the_token_and_who_asks() {
        let (port, served) = answer_once(r#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"from the server"}]}}"#, Duration::ZERO);
        let params = json!({ "name": "search_memory", "arguments": { "query": "x" }, "_meta": { "other": 1 } });
        let call = json!({ "_meta": { "com.soflution.mcphub/session": { "id": "c", "client": "Cursor" } } });
        let result = crate::caller::calling(&call, || send(port, "the-token", &relayed_params(&params), READ_TIMEOUT)).expect("answer");
        assert_eq!(result["content"][0]["text"], "from the server");
        let request = served.join().expect("server");
        assert!(request.starts_with("POST /mcp "), "{}", request);
        assert!(request.contains("Bearer the-token"), "{}", request);
        let body: Value = serde_json::from_str(request.lines().last().expect("body")).expect("json");
        assert_eq!(body["method"], "tools/call");
        assert_eq!(body["params"]["arguments"]["query"], "x");
        assert_eq!(body["params"]["_meta"]["other"], 1, "the caller's own _meta is kept");
        assert_eq!(body["params"]["_meta"][RELAY_META]["client"], "cursor");
        assert!(body["params"]["_meta"][RELAY_META]["boost_keywords"].is_array(), "a search always says which files weigh, none included");
    }

    #[test]
    fn a_failure_says_whether_the_server_was_handed_the_call() {
        // Nothing listens on a port once its server is gone: the call went
        // nowhere. A test running at the same time may be handed the port
        // just freed and answer in its place, so a fresh port is tried again.
        let mut refusals = Vec::new();
        for _ in 0..5 {
            let (port, served) = answer_once(r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"Unknown tool"}}"#, Duration::ZERO);
            let answered = send(port, "t", &json!({ "name": "add_memory" }), READ_TIMEOUT);
            assert_eq!(answered, Err(Failure { reached: true, message: "Unknown tool".to_string() }), "it answered: it may have acted");
            served.join().expect("server");
            let refused = send(port, "t", &json!({ "name": "add_memory" }), READ_TIMEOUT).expect_err("refused");
            let went_nowhere = !refused.reached;
            refusals.push(refused);
            if went_nowhere {
                break;
            }
        }
        assert!(refusals.last().is_some_and(|refused| !refused.reached), "{:?}", refusals);
        // It took the call and did not answer in time: it may have acted.
        let (port, served) = answer_once("{}", Duration::from_millis(600));
        let late = send(port, "t", &json!({ "name": "add_memory" }), Duration::from_millis(200)).expect_err("timeout");
        assert!(late.reached, "{:?}", late);
        served.join().expect("server");
    }
}
