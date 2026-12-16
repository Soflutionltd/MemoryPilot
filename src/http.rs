//! MemoryPilot v4.0 — Optional HTTP Server.
//! Multi-threaded worker pool — each worker owns its own DB connection.
//! Supports both REST API and MCP Streamable HTTP transport (POST/GET /mcp).
//! Feature-gated behind `http` feature flag.

#[cfg(feature = "http")]
use std::sync::Arc;

/// Access token: MEMORYPILOT_HTTP_TOKEN, else ~/.MemoryPilot/http.token
/// (created on first start, 64 hex chars, mode 600). Every endpoint except
/// /health requires it, as `Authorization: Bearer <token>` or in the path
/// (`/mcp/<token>`, for clients such as claude.ai custom connectors that
/// cannot send headers). Mandatory: behind a tunnel every request looks
/// like it comes from localhost.
#[cfg(feature = "http")]
fn load_or_create_token() -> Result<String, String> {
    if let Ok(t) = std::env::var("MEMORYPILOT_HTTP_TOKEN") {
        if t.trim().len() >= 24 {
            return Ok(t.trim().to_string());
        }
        return Err("MEMORYPILOT_HTTP_TOKEN must be at least 24 characters".into());
    }
    let path = memorypilot_core::layout::path(memorypilot_core::layout::Area::Config, "http.token").ok_or("No home")?;
    if let Ok(t) = std::fs::read_to_string(&path) {
        if t.trim().len() >= 24 {
            return Ok(t.trim().to_string());
        }
    }
    use chacha20poly1305::aead::{KeyInit, OsRng};
    let bytes = chacha20poly1305::XChaCha20Poly1305::generate_key(&mut OsRng);
    let token: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
    // A new installation has no config folder yet.
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).map_err(|e| format!("write token: {}", e))?;
    }
    write_token(&path, &token)?;
    eprintln!("[MemoryPilot] New HTTP access token written to {}", path.display());
    Ok(token)
}

/// Writes the token to a new file created readable by its owner only
/// (0600): written first and restricted after, it was readable by every
/// local user in between. A previous file (too short) is replaced.
#[cfg(feature = "http")]
fn write_token(path: &std::path::Path, token: &str) -> Result<(), String> {
    use std::io::Write;
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("write token: {}", e)),
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|e| format!("write token: {}", e))?;
    file.write_all(token.as_bytes()).map_err(|e| format!("write token: {}", e))
}

/// Largest request body read, in bytes: a bigger one is refused (413)
/// instead of being read whole into memory.
#[cfg(feature = "http")]
const MAX_BODY_BYTES: u64 = 16 * 1024 * 1024;

/// The body as text, refused past `limit` bytes.
#[cfg(feature = "http")]
fn read_limited(reader: impl std::io::Read, limit: u64) -> Result<String, BodyError> {
    use std::io::Read;
    let mut body = String::new();
    reader
        .take(limit + 1)
        .read_to_string(&mut body)
        .map_err(|e| BodyError::Unreadable(e.to_string()))?;
    if body.len() as u64 > limit {
        return Err(BodyError::TooLarge);
    }
    Ok(body)
}

#[cfg(feature = "http")]
#[derive(Debug)]
enum BodyError {
    TooLarge,
    Unreadable(String),
}

#[cfg(feature = "http")]
impl BodyError {
    fn status(&self) -> u16 {
        match self {
            BodyError::TooLarge => 413,
            BodyError::Unreadable(_) => 400,
        }
    }

    fn message(&self) -> String {
        match self {
            BodyError::TooLarge => format!("Body larger than {} bytes", MAX_BODY_BYTES),
            BodyError::Unreadable(error) => format!("Failed to read body: {}", error),
        }
    }
}

/// The request body, at most `MAX_BODY_BYTES`.
#[cfg(feature = "http")]
fn read_body(request: &mut tiny_http::Request) -> Result<String, BodyError> {
    if request.body_length().is_some_and(|length| length as u64 > MAX_BODY_BYTES) {
        return Err(BodyError::TooLarge);
    }
    read_limited(request.as_reader(), MAX_BODY_BYTES)
}

#[cfg(feature = "http")]
fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Returns the route with the token stripped, or None if unauthorized.
#[cfg(feature = "http")]
fn authorize(request: &tiny_http::Request, token: &str) -> Option<String> {
    let url = request.url();
    let path = url.split('?').next().unwrap_or(url);
    if path == "/health" {
        return Some(path.to_string());
    }
    let bearer = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Authorization"))
        .and_then(|h| h.value.as_str().strip_prefix("Bearer ").map(|t| t.trim().to_string()));
    if let Some(b) = bearer {
        if constant_time_eq(&b, token) {
            return Some(path.to_string());
        }
    }
    // /mcp/<token> or /tools/call/<token>
    let (route, last) = path.rsplit_once('/')?;
    if !route.is_empty() && constant_time_eq(last, token) {
        return Some(route.to_string());
    }
    None
}

#[cfg(feature = "http")]
pub fn start_http_server(port: u16) {
    let token = match load_or_create_token() {
        Ok(t) => Arc::new(t),
        Err(e) => {
            eprintln!("[MemoryPilot] HTTP server not started: {}", e);
            return;
        }
    };
    let mut actual_port = port;
    let mut server_result = None;
    for attempt in 0..10u16 {
        let try_port = port.saturating_add(attempt);
        let addr = format!("127.0.0.1:{}", try_port);
        match tiny_http::Server::http(&addr) {
            Ok(s) => {
                actual_port = try_port;
                server_result = Some(s);
                break;
            }
            Err(e) => {
                if attempt < 9 {
                    eprintln!(
                        "[MemoryPilot] Port {} in use, trying {}...",
                        try_port,
                        try_port + 1
                    );
                } else {
                    eprintln!(
                        "[MemoryPilot] HTTP server failed to start (ports {}-{} all in use): {}",
                        port, try_port, e
                    );
                    return;
                }
            }
        }
    }
    let server = Arc::new(server_result.unwrap());
    // The prompt hook asks this server instead of loading the models again:
    // it finds the process and the port here. A server opened on another
    // database (MEMORYPILOT_DB, a test or a trial) does not answer for the
    // installation: it would give the hooks the memories of that database.
    let on_another_database = std::env::var("MEMORYPILOT_DB").is_ok_and(|path| !path.trim().is_empty());
    if let Some(path) = memorypilot_core::layout::path(memorypilot_core::layout::Area::State, crate::hooks::SERVER_PORT_FILE).filter(|_| !on_another_database) {
        let written = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|_| std::fs::write(&path, crate::hooks::server_address_line(std::process::id(), actual_port)));
        if let Err(error) = written {
            eprintln!("[MemoryPilot] Port not written to {}: {}", path.display(), error);
        }
    }

    crate::conversations_cli::keep_index_current();

    eprintln!(
        "[MemoryPilot] HTTP server listening on http://127.0.0.1:{}",
        actual_port
    );
    eprintln!(
        "[MemoryPilot] MCP Streamable HTTP endpoint: http://localhost:{}/mcp",
        actual_port
    );

    // Requests being served: an installed update restarts the server in
    // place only when none is in progress.
    static IN_FLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    struct InFlight;
    impl InFlight {
        fn enter() -> Self {
            IN_FLIGHT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Self
        }
    }
    impl Drop for InFlight {
        fn drop(&mut self) {
            IN_FLIGHT.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    crate::update::spawn_idle_restarter(|| IN_FLIGHT.load(std::sync::atomic::Ordering::SeqCst) == 0);

    let num_workers = 4;
    let mut handles = Vec::new();
    for i in 0..num_workers {
        let srv = Arc::clone(&server);
        let token = Arc::clone(&token);
        handles.push(std::thread::spawn(move || {
            let local_db = match crate::db::Database::open() {
                Ok(d) => d,
                Err(e) => { eprintln!("[HTTP worker {}] DB open failed: {}", i, e); return; }
            };
            for mut request in srv.incoming_requests() {
                let _in_flight = InFlight::enter();
                let origin = request.headers().iter()
                    .find(|h| h.field.equiv("Origin"))
                    .map(|h| h.value.as_str().to_string());
                let Some(route) = authorize(&request, &token) else {
                    let _ = request.respond(
                        tiny_http::Response::from_string(r#"{"error":"unauthorized"}"#)
                            .with_status_code(401)
                            .with_header(content_type_json()),
                    );
                    continue;
                };
                let dispatched = guarded_response(|| match (request.method(), route.as_str()) {
                    (&tiny_http::Method::Get, "/health") => handle_health(),
                    (&tiny_http::Method::Post, "/tools/call") => handle_tool_call(&local_db, &mut request),
                    (&tiny_http::Method::Post, crate::hooks::PROMPT_ROUTE) => handle_prompt_hook(&local_db, &mut request),
                    (&tiny_http::Method::Post, "/mcp") => handle_mcp_post(&local_db, &mut request),
                    (&tiny_http::Method::Get, "/mcp") => handle_mcp_sse(),
                    (&tiny_http::Method::Delete, "/mcp") => handle_mcp_session_delete(),
                    (&tiny_http::Method::Options, _) => cors_preflight(),
                    _ => {
                        let body = r#"{"error":"Not found. Endpoints: POST /mcp (MCP Streamable HTTP), POST /tools/call (REST), GET /health"}"#;
                        tiny_http::Response::from_string(body)
                            .with_status_code(404)
                            .with_header(content_type_json())
                    }
                });
                let healthy = dispatched.is_ok();
                let response = add_cors_headers(dispatched.unwrap_or_else(|error| error), origin.as_deref());
                let _ = request.respond(response);
                if healthy {
                    crate::update::mark_healthy();
                }
            }
        }));
    }

    for h in handles {
        let _ = h.join();
    }
}

#[cfg(feature = "http")]
type HttpResponse = tiny_http::Response<std::io::Cursor<Vec<u8>>>;

/// Runs one request's handler. A panic is answered 500 with a JSON-RPC
/// internal error (-32603) and the worker goes on serving: it used to
/// end the worker thread, one of four. `Err` holds that answer.
#[cfg(feature = "http")]
fn guarded_response(handle: impl FnOnce() -> HttpResponse) -> Result<HttpResponse, HttpResponse> {
    crate::protocol::catch_request(handle).map_err(|panic| {
        let error = crate::protocol::JsonRpcResponse::error(
            None,
            crate::protocol::INTERNAL_ERROR,
            format!("Internal error: {}", crate::protocol::panic_message(panic.as_ref())),
        );
        internal_error_response(&error)
    })
}

#[cfg(feature = "http")]
fn internal_error_response(error: &crate::protocol::JsonRpcResponse) -> HttpResponse {
    tiny_http::Response::from_string(serde_json::to_string(error).unwrap())
        .with_status_code(500)
        .with_header(content_type_json())
}

#[cfg(feature = "http")]
fn handle_health() -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    let body = serde_json::json!({
        "status": "ok",
        "server": "MemoryPilot",
        "version": env!("CARGO_PKG_VERSION"),
        "embedding_engine": crate::embedding::model_label(),
    });
    tiny_http::Response::from_string(serde_json::to_string_pretty(&body).unwrap())
        .with_header(content_type_json())
}

/// The prompt hook of an agent, answered with the models this server has
/// loaded: `{"context": <text or null>}`.
#[cfg(feature = "http")]
fn handle_prompt_hook(
    db: &crate::db::Database,
    request: &mut tiny_http::Request,
) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    let body = match read_body(request) {
        Ok(body) => body,
        Err(error) => {
            return tiny_http::Response::from_string(serde_json::json!({ "error": error.message() }).to_string())
                .with_status_code(error.status())
                .with_header(content_type_json())
        }
    };
    let payload = serde_json::from_str::<serde_json::Value>(&body).map_err(|error| format!("Invalid JSON: {}", error));
    match payload {
        Ok(payload) => {
            let context = memorypilot_core::stages::log_slow("user-prompt hook", crate::tools::slow_request(), || {
                crate::hooks::prompt_context_in(db, &payload)
            });
            let answer = serde_json::json!({ "context": context });
            tiny_http::Response::from_string(answer.to_string()).with_header(content_type_json())
        }
        Err(error) => tiny_http::Response::from_string(serde_json::json!({ "error": error }).to_string())
            .with_status_code(400)
            .with_header(content_type_json()),
    }
}

#[cfg(feature = "http")]
fn local_prompt_allowed(request: &tiny_http::Request) -> bool {
    // authorize() has already verified the bearer. Do not invite desktop
    // prompts from browser origins, URL credentials or forwarded sessions.
    request.remote_addr().is_some_and(|peer| peer.ip().is_loopback())
        && matches!(request.url(), "/mcp" | "/tools/call")
        && request.headers().iter().any(|header| header.field.equiv("Authorization"))
        && !request.headers().iter().any(|header| {
            let field = header.field.as_str().as_str();
            field.eq_ignore_ascii_case("origin")
                || field.eq_ignore_ascii_case("forwarded")
                || field.to_ascii_lowercase().starts_with("x-forwarded-")
        })
}

#[cfg(feature = "http")]
fn invoke(db: &crate::db::Database, name: &str, args: &serde_json::Value, local: bool) -> serde_json::Value {
    if local {
        crate::tools::handle_tool_call(db, name, args)
    } else {
        crate::tools::remote_tool_call(db, name, args)
    }
}

#[cfg(feature = "http")]
fn handle_tool_call(
    db: &crate::db::Database,
    request: &mut tiny_http::Request,
) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    let body = match read_body(request) {
        Ok(body) => body,
        Err(error) => {
            let err = serde_json::json!({ "error": error.message() });
            return tiny_http::Response::from_string(serde_json::to_string(&err).unwrap())
                .with_status_code(error.status())
                .with_header(content_type_json());
        }
    };

    let parsed: serde_json::Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            let err = serde_json::json!({"error": format!("Invalid JSON: {}", e)});
            return tiny_http::Response::from_string(serde_json::to_string(&err).unwrap())
                .with_status_code(400)
                .with_header(content_type_json());
        }
    };

    let name = parsed.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let args = parsed
        .get("arguments")
        .cloned()
        .unwrap_or(serde_json::json!({}));

    if name.is_empty() {
        let err = serde_json::json!({"error": "Missing 'name' field. Expected: {\"name\": \"tool_name\", \"arguments\": {...}}"});
        return tiny_http::Response::from_string(serde_json::to_string(&err).unwrap())
            .with_status_code(400)
            .with_header(content_type_json());
    }

    let result = invoke(db, name, &args, local_prompt_allowed(request));
    tiny_http::Response::from_string(serde_json::to_string_pretty(&result).unwrap())
        .with_header(content_type_json())
}

/// MCP Streamable HTTP — POST /mcp
/// Receives JSON-RPC requests, routes them through the same handler as stdio.
/// Returns application/json with the JSON-RPC response.
#[cfg(feature = "http")]
fn handle_mcp_post(
    db: &crate::db::Database,
    request: &mut tiny_http::Request,
) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    let body = match read_body(request) {
        Ok(body) => body,
        Err(error) => {
            let err = crate::protocol::JsonRpcResponse::error(None, -32700, error.message());
            return tiny_http::Response::from_string(serde_json::to_string(&err).unwrap())
                .with_status_code(error.status())
                .with_header(content_type_json());
        }
    };

    let parsed: crate::protocol::JsonRpcRequest = match serde_json::from_str(&body) {
        Ok(r) => r,
        Err(e) => {
            let err = crate::protocol::JsonRpcResponse::error(
                None,
                -32700,
                format!("Parse error: {}", e),
            );
            return tiny_http::Response::from_string(serde_json::to_string(&err).unwrap())
                .with_status_code(400)
                .with_header(content_type_json());
        }
    };

    let is_notification = parsed.id.is_none();
    // A panic is answered to the request's own id.
    let response = match crate::protocol::guarded(parsed.id.clone(), || handle_mcp_request(db, &parsed, !is_notification && local_prompt_allowed(request))) {
        Ok(response) => response,
        Err(error) if !is_notification => return internal_error_response(&error),
        Err(_) => crate::protocol::JsonRpcResponse::success(None, serde_json::Value::Null),
    };

    if is_notification {
        return tiny_http::Response::from_string("")
            .with_status_code(202)
            .with_header(content_type_json());
    }

    tiny_http::Response::from_string(serde_json::to_string(&response).unwrap())
        .with_header(content_type_json())
}

/// Route a JSON-RPC request through the MCP handler (same logic as stdio).
#[cfg(feature = "http")]
fn handle_mcp_request(
    db: &crate::db::Database,
    req: &crate::protocol::JsonRpcRequest,
    local: bool,
) -> crate::protocol::JsonRpcResponse {
    use serde_json::json;
    match req.method.as_str() {
        "initialize" => crate::protocol::JsonRpcResponse::success(
            req.id.clone(),
            json!({
                "protocolVersion": req
                    .params
                    .get("protocolVersion")
                    .and_then(|v| v.as_str())
                    .filter(|v| matches!(*v, "2024-11-05" | "2025-03-26" | "2025-06-18"))
                    .unwrap_or("2025-03-26"),
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "MemoryPilot", "version": env!("CARGO_PKG_VERSION") },
                "instructions": crate::tools::server_instructions()
            }),
        ),
        "notifications/initialized" => {
            crate::protocol::JsonRpcResponse::success(req.id.clone(), json!({}))
        }
        "tools/list" => crate::protocol::JsonRpcResponse::success(
            req.id.clone(),
            crate::tools::tool_definitions(),
        ),
        "tools/call" => {
            let name = req
                .params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let args = req.params.get("arguments").cloned().unwrap_or(json!({}));
            let result = crate::caller::calling(&req.params, || invoke(db, name, &args, local));
            crate::protocol::JsonRpcResponse::success(req.id.clone(), result)
        }
        "ping" => crate::protocol::JsonRpcResponse::success(req.id.clone(), json!({})),
        _ => crate::protocol::JsonRpcResponse::error(
            req.id.clone(),
            -32601,
            format!("Unknown method: {}", req.method),
        ),
    }
}

/// MCP Streamable HTTP — GET /mcp
/// Opens a server-to-client SSE stream. For stateless servers like MemoryPilot,
/// we send a keepalive comment and hold the connection.
#[cfg(feature = "http")]
fn handle_mcp_sse() -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    let body = ": MemoryPilot SSE stream\nretry: 5000\n\n";
    tiny_http::Response::from_string(body)
        .with_header(
            "Content-Type: text/event-stream"
                .parse::<tiny_http::Header>()
                .unwrap(),
        )
        .with_header(
            "Cache-Control: no-cache"
                .parse::<tiny_http::Header>()
                .unwrap(),
        )
        .with_header(
            "X-Accel-Buffering: no"
                .parse::<tiny_http::Header>()
                .unwrap(),
        )
}

/// MCP Streamable HTTP — DELETE /mcp
/// Session termination. We're stateless, so just acknowledge.
#[cfg(feature = "http")]
fn handle_mcp_session_delete() -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    tiny_http::Response::from_string("")
        .with_status_code(200)
        .with_header(content_type_json())
}

#[cfg(feature = "http")]
fn cors_preflight() -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    tiny_http::Response::from_string("")
        .with_status_code(204)
        .with_header(content_type_json())
}

#[cfg(feature = "http")]
fn content_type_json() -> tiny_http::Header {
    "Content-Type: application/json".parse().unwrap()
}

#[cfg(feature = "http")]
fn is_localhost_origin(origin: &str) -> bool {
    let lower = origin.to_lowercase();
    lower == "http://localhost"
        || lower.starts_with("http://localhost:")
        || lower == "http://127.0.0.1"
        || lower.starts_with("http://127.0.0.1:")
}

#[cfg(feature = "http")]
fn add_cors_headers(
    response: tiny_http::Response<std::io::Cursor<Vec<u8>>>,
    origin: Option<&str>,
) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    let allowed_origin = match origin {
        Some(o) if is_localhost_origin(o) => o.to_string(),
        _ => "http://localhost".to_string(),
    };
    response
        .with_header(
            format!("Access-Control-Allow-Origin: {}", allowed_origin)
                .parse::<tiny_http::Header>()
                .unwrap(),
        )
        .with_header(
            "Access-Control-Allow-Methods: GET, POST, DELETE, OPTIONS"
                .parse::<tiny_http::Header>()
                .unwrap(),
        )
        .with_header(
            "Access-Control-Allow-Headers: Content-Type, Authorization, MCP-Protocol-Version, MCP-Session-Id"
                .parse::<tiny_http::Header>()
                .unwrap(),
        )
}

#[cfg(all(test, feature = "http"))]
mod tests {
    use super::*;

    fn body(response: HttpResponse) -> serde_json::Value {
        serde_json::from_slice(&response.into_reader().into_inner()).expect("json body")
    }

    #[test]
    fn a_body_past_the_limit_is_refused() {
        assert_eq!(read_limited(std::io::Cursor::new(vec![b'a'; 10]), 10).expect("at the limit").len(), 10);
        assert!(matches!(read_limited(std::io::Cursor::new(vec![b'a'; 11]), 10), Err(BodyError::TooLarge)));
        assert_eq!(BodyError::TooLarge.status(), 413);
    }

    #[cfg(unix)]
    #[test]
    fn the_token_file_is_created_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("mp-http-token-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("http.token");
        std::fs::write(&path, "short").expect("old token");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("0644");
        write_token(&path, "0123456789abcdef0123456789abcdef").expect("token");
        let mode = std::fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "mode {mode:o}");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "0123456789abcdef0123456789abcdef");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_panicking_handler_is_answered_500_with_an_internal_error() {
        let Err(failed) = guarded_response(|| panic!("tool exploded")) else {
            panic!("the panic must be answered as an error");
        };
        assert_eq!(failed.status_code().0, 500);
        let error = body(failed);
        assert_eq!(error["error"]["code"], -32603);
        assert!(error["error"]["message"].as_str().expect("message").contains("tool exploded"));
        assert!(guarded_response(handle_health).is_ok());
    }
}
