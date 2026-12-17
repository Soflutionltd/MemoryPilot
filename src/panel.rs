//! A short-lived loopback listener. No MCP token, memory content, or external assets.
use crate::{approval, db::Database, protection};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tiny_http::{Header, Method, Request, Response, Server};

static PANEL: Mutex<Option<(Instant, String)>> = Mutex::new(None);

pub fn open() -> Result<String, String> {
    let mut panel = PANEL.lock().map_err(|_| "Panel unavailable")?;
    if let Some((deadline, url)) = panel.as_ref() {
        if *deadline > Instant::now() + Duration::from_secs(5) {
            return Ok(url.clone());
        }
    }
    let server = Server::http("127.0.0.1:0").map_err(|error| error.to_string())?;
    let host = server
        .server_addr()
        .to_ip()
        .ok_or("Missing local address")?
        .to_string();
    let url = format!("http://{host}/");
    let deadline = Instant::now() + Duration::from_secs(600);
    std::thread::Builder::new().name("protection".into()).spawn(move || {
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            let Ok(Some(mut request)) = server.recv_timeout(left) else { break };
            let (status, mime, body) = route(&mut request, &host);
            let mut response = Response::from_string(body).with_status_code(status);
            for (name,value) in [
                ("Content-Type",mime), ("Cache-Control","no-store"), ("X-Content-Type-Options","nosniff"),
                ("X-Frame-Options","DENY"), ("Referrer-Policy","no-referrer"),
                ("Content-Security-Policy","default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"),
                ("Permissions-Policy","camera=(), microphone=(), geolocation=()"),
            ] {
                response.add_header(Header::from_bytes(name,value).expect("static header"));
            }
            let _ = request.respond(response);
        }
    }).map_err(|error| error.to_string())?;
    *panel = Some((deadline, url.clone()));
    Ok(url)
}

fn route(request: &mut Request, host: &str) -> (u16, &'static str, String) {
    const JSON: &str = "application/json";
    let header = |name| {
        request
            .headers()
            .iter()
            .find(|h| h.field.equiv(name))
            .map(|h| h.value.as_str())
    };
    let refused = (403, JSON, "{}".to_owned());
    if header("Host") != Some(host)
        || !request
            .remote_addr()
            .is_some_and(|peer| peer.ip().is_loopback())
    {
        return refused;
    }
    match (request.method(), request.url()) {
        (&Method::Get, "/favicon.ico") => (204, "image/x-icon", String::new()),
        (&Method::Get, "/") => (
            200,
            "text/html; charset=utf-8",
            include_str!("../static/protection/index.html").into(),
        ),
        (&Method::Get, "/panel.css") => (
            200,
            "text/css",
            include_str!("../static/protection/panel.css").into(),
        ),
        (&Method::Get, "/panel.js") => (
            200,
            "text/javascript",
            include_str!("../static/protection/panel.js").into(),
        ),
        (&Method::Post, "/rules") => {
            if header("Origin") != Some(format!("http://{host}").as_str())
                || header("Content-Type") != Some(JSON)
                || header("X-MemoryPilot") != Some("panel")
                || !matches!(request.body_length(), Some(2..=256))
            {
                return refused;
            }
            let Ok(args) = serde_json::from_reader::<_, serde_json::Value>(request.as_reader())
            else {
                return refused;
            };
            let Ok(db) = Database::open() else {
                return (503, JSON, "{}".into());
            };
            if args == serde_json::json!({}) {
                return (200, JSON, protection::modes(&db).to_string());
            }
            match protection::change(&db, &args, approval::verify) {
                Ok(_) => (200, JSON, protection::modes(&db).to_string()),
                Err(_) => refused,
            }
        }
        _ => (404, JSON, "{}".into()),
    }
}
