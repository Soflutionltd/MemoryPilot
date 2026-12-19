//! Explicit local notebook. No external resources, no MCP credentials in the browser.
use crate::{approval, db::Database, protection};
use serde_json::{json, Value};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tiny_http::{Header, Method, Request, Response, Server};

static WINDOW: Mutex<Option<(Instant, String)>> = Mutex::new(None);

pub fn open() -> Result<String, String> {
    let mut slot = WINDOW.lock().map_err(|_| "Notebook unavailable")?;
    if let Some((deadline, url)) = slot.as_ref() {
        if *deadline > Instant::now() + Duration::from_secs(60) {
            return Ok(url.clone());
        }
    }
    let server = Server::http("127.0.0.1:0").map_err(|e| e.to_string())?;
    let host = server
        .server_addr()
        .to_ip()
        .ok_or("Missing address")?
        .to_string();
    let url = format!("http://{host}/notes");
    let deadline = Instant::now() + Duration::from_secs(8 * 3600);
    std::thread::Builder::new()
        .name("notes".into())
        .spawn(move || serve(server, deadline, &host))
        .map_err(|error| error.to_string())?;
    *slot = Some((deadline, url.clone()));
    Ok(url)
}

#[derive(Default)]
struct Session {
    browser: Option<zeroize::Zeroizing<String>>,
    last_request: Option<Instant>,
}

impl Session {
    fn allow(&mut self, action: &str, browser: &str, verify: fn(&str) -> bool) -> bool {
        if browser.len() != 64 || !browser.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return false;
        }
        if action == "unlock" {
            if self
                .last_request
                .is_some_and(|at| at.elapsed() < Duration::from_secs(30))
            {
                return false;
            }
            self.last_request = Some(Instant::now());
            if !verify(approval::local("Unlock Notes")) {
                return false;
            }
            self.browser = Some(zeroize::Zeroizing::new(browser.to_owned()));
        }
        let Some(stored) = &self.browser else {
            return false;
        };
        let same = stored
            .bytes()
            .zip(browser.bytes())
            .fold(0u8, |diff, (left, right)| diff | (left ^ right))
            == 0;
        if same && action == "lock" {
            self.browser = None;
        }
        same
    }
}

fn serve(server: Server, deadline: Instant, host: &str) {
    let mut session = Session::default();
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let Ok(Some(mut request)) = server.recv_timeout(left) else {
            break;
        };
        let (status, mime, body) = route(&mut request, host, &mut session);
        let mut response = Response::from_string(body).with_status_code(status);
        for (name,value) in [
 ("Content-Type",mime),("Cache-Control","no-store"),("X-Content-Type-Options","nosniff"),
 ("X-Frame-Options","DENY"),("Referrer-Policy","no-referrer"),("Cross-Origin-Resource-Policy","same-origin"),
 ("Content-Security-Policy","default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"),
 ("Permissions-Policy","camera=(), microphone=(), geolocation=()")]{response.add_header(Header::from_bytes(name,value).expect("static header"));}
        let _ = request.respond(response);
    }
}

fn route(request: &mut Request, host: &str, session: &mut Session) -> (u16, &'static str, String) {
    const JSON: &str = "application/json";
    let header = |name| {
        request
            .headers()
            .iter()
            .find(|h| h.field.equiv(name))
            .map(|h| h.value.as_str())
    };
    let refused = (403, JSON, "{}".to_string());
    if header("Host") != Some(host) || !request.remote_addr().is_some_and(|p| p.ip().is_loopback())
    {
        return refused;
    }
    match (request.method(), request.url()) {
        (&Method::Get, "/notes") => (
            200,
            "text/html; charset=utf-8",
            include_str!("../static/notes/index.html").into(),
        ),
        (&Method::Get, "/notes.css") => (
            200,
            "text/css",
            include_str!("../static/notes/notes.css").into(),
        ),
        (&Method::Get, "/notes.js") => (
            200,
            "text/javascript",
            include_str!("../static/notes/notes.js").into(),
        ),
        (&Method::Post, "/notes") => {
            if header("Origin") != Some(format!("http://{host}").as_str())
                || header("X-MemoryPilot") != Some("notes")
                || header("Content-Type") != Some(JSON)
                || !matches!(request.body_length(), Some(2..=400000))
            {
                return refused;
            }
            let browser =
                zeroize::Zeroizing::new(header("X-Notes-Session").unwrap_or_default().to_owned());
            let Ok(args) = serde_json::from_reader::<_, Value>(request.as_reader()) else {
                return refused;
            };
            let action = args["action"].as_str().unwrap_or_default();
            if !session.allow(action, &browser, approval::verify) {
                return refused;
            }
            if matches!(action, "unlock" | "lock") {
                return (200, JSON, "{}".into());
            }
            let Some(path) = memorypilot_core::layout::memory_db() else {
                return refused;
            };
            let Ok(db) = Database::open_handoff(&path) else {
                return (503, JSON, "{}".into());
            };
            match local(&db, &args) {
                Ok(payload) => (200, JSON, payload.to_string()),
                Err(code) => (400, JSON, json!({"error":code}).to_string()),
            }
        }
        _ => (404, JSON, "{}".into()),
    }
}

fn local(db: &Database, args: &Value) -> Result<Value, String> {
    match args["action"].as_str() {
        Some("edit") => {
            let previous = db.notebook(&json!({"action":"read","id":args["id"]}), None)?;
            if previous["revision"] != args["revision"] {
                return Err("conflict".into());
            }
            let mut rules = Vec::new();
            if ["body", "title", "project"]
                .iter()
                .any(|key| args[*key] != previous[*key])
            {
                rules.push("replace");
            }
            if previous["pinned"] == true && args["pinned"] != true {
                rules.push("unpin");
            }
            if previous["archived"] != args["archived"] {
                rules.push("organize");
            }
            if rules
                .iter()
                .any(|rule| protection::mode(db, rule) == "deny")
                || (rules.iter().any(|rule| protection::mode(db, rule) == "ask")
                    && !approval::verify(approval::local("Update a note")))
            {
                return Err("denied".into());
            }
        }
        Some("source") => {
            let item = db.notebook(&json!({"action":"read","id":args["id"]}), None)?;
            let source = item["source"].as_str().ok_or("missing")?;
            let offset = args["offset"].as_u64().unwrap_or(0).min(1_000_000) as usize;
            let store = memorypilot_core::conversations::ConversationStore::open_default()
                .map_err(|_| "missing")?;
            let (messages, next) = store
                .read(source, None, offset, 25)
                .map_err(|_| "missing")?;
            if messages.is_empty() {
                return Err("missing".into());
            }
            return Ok(json!({"messages":messages,"next":next}));
        }
        _ => {}
    }
    db.notebook(args, None)
}

pub fn tool(db: &Database, args: &Value) -> Result<Value, String> {
    match args["action"].as_str() {
        Some("open") => Ok(json!({"url":open()?})),
        Some("create") => {
            let note = db.notebook(args, crate::caller::conversation().as_deref())?;
            Ok(json!({"id":note["id"],"title":note["title"],"project":note["project"]}))
        }
        Some("list") => {
            let mut scoped = args.clone();
            scoped["limit"] = json!(args["limit"].as_u64().unwrap_or(5).min(10));
            let mut page = db.notebook(&scoped, None)?;
            page.as_object_mut()
                .ok_or("invalid")?
                .retain(|key, _| matches!(key.as_str(), "notes" | "total"));
            Ok(page)
        }
        Some("read") => db.notebook(args, None),
        _ => Err("invalid".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn notebook_is_local_and_no_agent_can_overwrite_a_note() {
        let path = std::env::temp_dir().join(format!("notes-tools-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        let db = Database::open_at(&path.join("memory.db")).unwrap();
        let create =
            json!({"action":"create","title":"Demo","body":"Test idea","project":"Example App"});
        #[cfg(feature = "http")]
        assert_eq!(
            crate::tools::remote_tool_call(&db, "notes", &create)["isError"],
            true
        );
        let response = crate::tools::handle_tool_call(&db, "notes", &create);
        let saved: Value =
            serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(saved["project"], "Example App");
        assert!(saved.get("body").is_none());
        assert!(tool(&db, &json!({"action":"edit","id":saved["id"]})).is_err());
        assert_eq!(
            tool(&db, &json!({"action":"list","query":"Test idea"})).unwrap()["total"],
            1
        );
        drop(db);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn reversible_note_edits_keep_history_and_respect_denials() {
        let dir = std::env::temp_dir().join(format!("mp-note-policy-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let db = Database::open_at(&dir.join("memory.db")).unwrap();
        db.set_config("protection.reversible", "allow").unwrap();
        let input = json!({"action":"create","title":"Sample","body":"First version"});
        let mut note = db.notebook(&input, None).unwrap();
        note["action"] = json!("edit");
        note["body"] = json!("Second version");
        note["archived"] = json!(true);
        db.set_config("protection.organize", "deny").unwrap();
        assert_eq!(local(&db, &note).unwrap_err(), "denied");
        db.set_config("protection.organize", "ask").unwrap();
        local(&db, &note).unwrap();
        let original = json!({"action":"read","id":note["id"],"revision":1});
        assert_eq!(db.notebook(&original, None).unwrap()["body"], "First version");
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn notebook_unlock_is_explicit_scoped_and_rate_limited() {
        let mut session = Session::default();
        let browser = "a".repeat(64);
        for action in ["list", "source", "read", "history", "create", "edit"] {
            assert!(!session.allow(action, &browser, approval::verify));
        }
        assert!(session.allow("unlock", &browser, |_| true));
        assert!(!session.allow("unlock", &browser, approval::verify));
        assert!(!session.allow("read", &"b".repeat(64), approval::verify));
        assert!(session.allow("read", &browser, approval::verify));
        assert!(session.allow("lock", &browser, approval::verify));
        assert!(!session.allow("read", &browser, approval::verify));
        assert!(!Session::default().allow("unlock", &browser, |_| false));
    }
}
