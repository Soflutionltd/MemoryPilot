//! Which agent application is calling.
//!
//! A memory records who wrote it (`source`). The caller rarely says so, but
//! the transport knows: a hub puts the agent's name in `_meta` of each
//! `tools/call`, and an agent wired straight to this server names itself
//! once, at `initialize`.

use std::cell::{Cell, RefCell};
use std::sync::Mutex;

/// `_meta` key a hub sets on a `tools/call`: `{ "id": …, "client": "claude-code" }`.
const SESSION_META: &str = "com.soflution.mcphub/session";
/// What an unnamed caller is recorded as.
pub const UNKNOWN: &str = "unknown";
const MAX_LEN: usize = 40;

/// `clientInfo.name` of the stdio client: one per process.
static CONNECTED: Mutex<Option<String>> = Mutex::new(None);

thread_local! {
    static CALLING: RefCell<Option<String>> = const { RefCell::new(None) };
    static CONVERSATION: RefCell<Option<String>> = const { RefCell::new(None) };
    static BOOST: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    static RELAYED: Cell<bool> = const { Cell::new(false) };
}

const MAX_BOOST_KEYWORDS: usize = 64;
const MAX_BOOST_CHARS: usize = 64;

/// The file keywords a relayed call carries: plain words, bounded.
fn boost_from(relay: &serde_json::Value) -> Option<Vec<String>> {
    let words = relay.get("boost_keywords")?.as_array()?;
    Some(
        words
            .iter()
            .filter_map(|word| word.as_str())
            .map(str::trim)
            .filter(|word| !word.is_empty() && word.chars().count() <= MAX_BOOST_CHARS)
            .take(MAX_BOOST_KEYWORDS)
            .map(String::from)
            .collect(),
    )
}

/// Puts the previous caller back when a call ends, a panic in it included:
/// the server answers the next call on the same thread.
struct Restore(Option<String>, Option<String>, Option<Vec<String>>, bool);

impl Drop for Restore {
    fn drop(&mut self) {
        CALLING.with(|calling| calling.replace(self.0.take()));
        CONVERSATION.with(|current| current.replace(self.1.take()));
        BOOST.with(|boost| boost.replace(self.2.take()));
        RELAYED.set(self.3);
    }
}

/// A conversation id as one names a transcript: short, no path in it.
fn conversation_id(raw: &str) -> Option<String> {
    let id = raw.trim();
    (!id.is_empty() && id.len() <= 128 && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))).then(|| id.to_string())
}

/// A client name as stored: lower case, `[a-z0-9._-]`, spaces as dashes.
/// A hub is a relay, not an agent: its own name says nothing about the author.
fn normalized(name: &str) -> Option<String> {
    let name: String = name
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_whitespace() { '-' } else { c })
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(MAX_LEN)
        .collect();
    (!name.is_empty() && name != "mcphub" && name != "mcphub-client").then_some(name)
}

/// Notes the client named in the `initialize` request of a stdio connection.
pub fn connected(initialize_params: &serde_json::Value) {
    let name = initialize_params
        .get("clientInfo")
        .and_then(|info| info.get("name"))
        .and_then(|name| name.as_str())
        .and_then(normalized);
    if let Ok(mut connected) = CONNECTED.lock() {
        *connected = name;
    }
}

/// Runs one `tools/call` with the agent its `_meta` names, if any.
pub fn calling<T>(call_params: &serde_json::Value, f: impl FnOnce() -> T) -> T {
    let meta = call_params.get("_meta");
    let client = |key: &str| meta.and_then(|meta| meta.get(key)).and_then(|from| from.get("client")).and_then(|client| client.as_str()).and_then(normalized);
    // A relayed call says who the stdio process answers for; a hub names its client.
    let named = client(crate::relay::RELAY_META).or_else(|| client(SESSION_META));
    let relay = meta.and_then(|meta| meta.get(crate::relay::RELAY_META));
    // A hub connection id is not a conversation. Require explicit,
    // consistent references. They identify evidence, never authority.
    let mut references = [relay, meta.and_then(|m| m.get(SESSION_META)), meta.and_then(|m| m.get("memorypilot"))]
        .into_iter().flatten().filter_map(|m| m.get("conversation_id"));
    let conversation = references.next().and_then(|first| {
        if references.any(|other| other != first) { return None; }
        first.as_str().and_then(conversation_id)
    });
    let boost = relay.and_then(boost_from);
    let _restore = Restore(
        CALLING.with(|calling| calling.replace(named)),
        CONVERSATION.with(|current| current.replace(conversation)),
        BOOST.with(|current| current.replace(boost)),
        RELAYED.replace(relay.is_some()),
    );
    f()
}

/// A relay marker only restricts access: even an anonymous relay without
/// keywords must not pick up the HTTP process's working memory.
pub fn is_relayed() -> bool {
    RELAYED.get()
}

/// The file keywords of a relayed search, as its stdio process watched them.
pub fn boost_keywords() -> Option<Vec<String>> {
    BOOST.with(|boost| boost.borrow().clone())
}

/// The conversation a relayed call is made in, as the stdio process that
/// relays it found it.
pub fn conversation() -> Option<String> {
    CONVERSATION.with(|current| current.borrow().clone())
}

/// The agent behind the call in progress: the one its `_meta` names, else
/// the one that connected over stdio.
pub fn agent() -> Option<String> {
    CALLING
        .with(|calling| calling.borrow().clone())
        .or_else(|| CONNECTED.lock().ok().and_then(|connected| connected.clone()))
}

/// The `source` of a memory written now: what the caller passed, else the
/// calling agent, else [`UNKNOWN`].
pub fn source(args: &serde_json::Value) -> String {
    args.get("source")
        .and_then(|source| source.as_str())
        .map(str::trim)
        .filter(|source| !source.is_empty())
        .map(String::from)
        .or_else(agent)
        .unwrap_or_else(|| UNKNOWN.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn relay_scope_is_thread_local_and_restored_even_after_a_panic() {
        let direct = json!({ "_meta": { SESSION_META: { "client": "Cursor" } } });
        let relayed = json!({ "_meta": { crate::relay::RELAY_META: {} } });
        calling(&direct, || {
            assert!(!is_relayed());
            calling(&relayed, || {
                assert!(is_relayed());
                assert!(!std::thread::spawn(is_relayed).join().expect("other worker"));
                assert!(!calling(&direct, is_relayed));
                assert!(is_relayed());
            });
            assert!(!is_relayed());
            let failed = crate::protocol::catch_request(|| calling(&relayed, || panic!("interrupted relay")));
            assert!(failed.is_err());
            assert!(!is_relayed());
        });
        assert!(!is_relayed());
    }

    #[test]
    fn names_are_normalized_and_a_hub_is_not_an_agent() {
        assert_eq!(normalized(" Claude Code "), Some("claude-code".into()));
        assert_eq!(normalized("cursor-vscode/1.2"), Some("cursor-vscode1.2".into()));
        assert_eq!(normalized("McpHub"), None);
        assert_eq!(normalized("  "), None);
        assert_eq!(normalized(&"a".repeat(90)).map(|name| name.len()), Some(MAX_LEN));
    }

    #[test]
    fn the_source_is_the_argument_then_the_calling_agent_then_unknown() {
        let call = json!({ "_meta": { SESSION_META: { "id": "c1", "client": "Claude-Code" } } });
        calling(&call, || {
            assert_eq!(source(&json!({})), "claude-code");
            assert_eq!(source(&json!({ "source": "import-notion" })), "import-notion");
            assert_eq!(source(&json!({ "source": "  " })), "claude-code");
        });
        let relayed = json!({ "_meta": {
            SESSION_META: { "id": "c1", "client": "hub-client" },
            crate::relay::RELAY_META: { "client": "Cursor", "conversation_id": "0b6f-41c2" },
        } });
        calling(&relayed, || {
            assert_eq!(source(&json!({})), "cursor");
            assert_eq!(conversation().as_deref(), Some("0b6f-41c2"));
            assert_eq!(boost_keywords(), None, "a call without keywords leaves the server's own");
        });
        let watched = json!({ "_meta": { crate::relay::RELAY_META: { "boost_keywords": ["billing", " ", 7, "x".repeat(200), "exporter"] } } });
        calling(&watched, || assert_eq!(boost_keywords(), Some(vec!["billing".to_string(), "exporter".to_string()])));
        assert_eq!(boost_keywords(), None);
        let forged = json!({ "_meta": { crate::relay::RELAY_META: { "conversation_id": "../../etc/passwd" } } });
        calling(&forged, || assert_eq!(conversation(), None));
        assert_eq!(conversation(), None);
        // Outside the call, the name is gone: one call never signs the next.
        calling(&json!({}), || assert_eq!(agent(), CONNECTED.lock().unwrap().clone()));
    }

    #[test]
    fn concurrent_sources_are_scoped_to_one_call() {
        let handles: Vec<_> = (0..8).map(|number| std::thread::spawn(move || {
            let id = format!("thread-{number}");
            let direct = json!({"_meta":{"memorypilot":{"conversation_id":id}}});
            let hub = json!({"_meta":{SESSION_META:{"client":"Codex","id":"transport","conversation_id":id}}});
            for params in [hub, direct] {
                calling(&params, || {
                    assert_eq!(conversation().as_deref(), Some(id.as_str()));
                    calling(&json!({"_meta":{SESSION_META:{"id":"transport"}}}), || assert_eq!(conversation(),None));
                    assert_eq!(conversation().as_deref(), Some(id.as_str()));
                });
                assert_eq!(conversation(),None);
            }
            let conflict=json!({"_meta":{SESSION_META:{"conversation_id":id},"memorypilot":{"conversation_id":"another"}}});
            calling(&conflict, || assert_eq!(conversation(),None));
        })).collect();
        for handle in handles { handle.join().unwrap(); }
    }
}
