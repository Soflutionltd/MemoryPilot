//! The REST API against a real Postgres (`scripts/test-postgres.sh`), called
//! without the HTTP layer. Each test works in tenants it creates.

use memorypilot_server::api::{Api, Request, Response};
use memorypilot_server::{MasterKey, Permission, PgAdmin, PgConnection, PgPool, TenantLimits};
use serde_json::{json, Value};
use uuid::Uuid;

const NEEDS_POSTGRES: &str = "needs Postgres with pgvector: scripts/test-postgres.sh";

fn plain() -> PgConnection {
    let url = std::env::var("MEMORYPILOT_TEST_PG_URL")
        .unwrap_or_else(|_| panic!("MEMORYPILOT_TEST_PG_URL is not set ({})", NEEDS_POSTGRES));
    PgConnection::plain(&url).expect("url")
}

/// One tenant with one space, a key with every permission and a read-only key.
struct App {
    api: Api,
    tenant: Uuid,
    full: String,
    reader: String,
}

fn app() -> App {
    let mut admin = PgAdmin::connect(&plain()).expect("admin connection");
    admin.migrate().expect("migrations");
    let tenant = admin
        .create_tenant(&format!("api-{}", Uuid::new_v4()))
        .expect("tenant");
    let space = admin.create_space(tenant, "app").expect("space");
    let mut key = |permissions: &[Permission]| {
        admin
            .create_api_key(tenant, space, "test", permissions)
            .expect("key")
            .secret
    };
    App {
        full: key(&Permission::ALL),
        reader: key(&[Permission::Read]),
        api: Api::new(PgPool::new(plain(), 2)),
        tenant,
    }
}

impl App {
    fn call(
        &self,
        method: &str,
        url: &str,
        key: Option<&str>,
        subject: Option<&str>,
        body: &str,
    ) -> Response {
        let authorization = key.map(|key| format!("Bearer {}", key));
        let mut headers = Vec::new();
        if let Some(authorization) = &authorization {
            headers.push(("authorization", authorization.as_str()));
        }
        if let Some(subject) = subject {
            headers.push(("x-memorypilot-subject", subject));
        }
        self.api.handle(&Request {
            method,
            url,
            headers: &headers,
            body: body.as_bytes(),
        })
    }

    fn send(&self, method: &str, url: &str, subject: Option<&str>, body: Value) -> Response {
        let body = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        self.call(method, url, Some(&self.full), subject, &body)
    }

    fn add(&self, subject: Option<&str>, content: &str) -> String {
        let response = self.send(
            "POST",
            "/v1/memories",
            subject,
            json!({ "content": content, "kind": "fact" }),
        );
        assert_eq!(response.status, 201, "{}", response.body);
        id_of(&response)
    }

    fn listed(&self, subject: Option<&str>) -> Vec<String> {
        let response = self.send("GET", "/v1/memories", subject, Value::Null);
        assert_eq!(response.status, 200, "{}", response.body);
        let mut contents: Vec<String> = response.body["memories"]
            .as_array()
            .expect("memories")
            .iter()
            .map(|memory| memory["content"].as_str().expect("content").to_string())
            .collect();
        contents.sort();
        contents
    }
}

fn id_of(response: &Response) -> String {
    response.body["memory"]["id"]
        .as_str()
        .expect("memory id")
        .to_string()
}

fn error_of(response: &Response) -> &str {
    response.body["error"].as_str().unwrap_or("")
}

#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn health_is_open_and_every_route_needs_a_live_key() {
    let app = app();
    assert_eq!(app.call("GET", "/health", None, None, "").status, 200);
    for authorization in [None, Some("garbage"), Some("mpk_short")] {
        let response = app.call("GET", "/v1/memories", authorization, None, "");
        assert_eq!(response.status, 401, "{:?}", authorization);
    }
    let basic = format!("Basic {}", app.full);
    let raw = app.api.handle(&Request {
        method: "GET",
        url: "/v1/memories",
        headers: &[("Authorization", basic.as_str())],
        body: b"",
    });
    assert_eq!(raw.status, 401, "only Bearer");
    assert_eq!(
        app.call("GET", "/v1/nothing", Some(&app.full), None, "")
            .status,
        404
    );
    assert_eq!(
        app.call("PUT", "/v1/memories", Some(&app.full), None, "")
            .status,
        404
    );
}

/// An add that names no kind was an explicit one: the kind inferred from
/// its text replaced the kind of the memory it merged into.
#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn an_add_without_a_kind_keeps_the_kind_of_the_memory_it_merges_into() {
    let app = app();
    let content = "Le bug de synchronisation est corrigé : le client relit son jeton avant chaque appel réseau.";
    let created = app.send(
        "POST",
        "/v1/memories",
        None,
        json!({ "content": content, "project": "sync", "kind": "architecture" }),
    );
    assert_eq!(created.status, 201, "{}", created.body);
    let again = app.send("POST", "/v1/memories", None, json!({ "content": content, "project": "sync" }));
    assert_eq!(again.body["merged"], true, "{}", again.body);
    assert_eq!(again.body["memory"]["kind"], "architecture");
    let chosen = app.send(
        "POST",
        "/v1/memories",
        None,
        json!({ "content": content, "project": "sync", "kind": "decision" }),
    );
    assert_eq!(chosen.body["memory"]["kind"], "decision", "a kind the caller sent wins");
}

#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn memories_round_trip_through_the_api() {
    let app = app();
    let content = "Invoices are rounded to the cent with banker's rounding";
    let created = app.send(
        "POST",
        "/v1/memories",
        None,
        json!({ "content": content, "project": "billing", "tags": ["money"] }),
    );
    assert_eq!(created.status, 201, "{}", created.body);
    assert_eq!(created.body["merged"], false);
    let id = id_of(&created);
    assert_eq!(created.body["memory"]["source"], "api");

    let again = app.send(
        "POST",
        "/v1/memories",
        None,
        json!({ "content": content, "project": "billing" }),
    );
    assert_eq!(
        (again.status, id_of(&again)),
        (200, id.clone()),
        "a duplicate merges"
    );
    assert_eq!(again.body["merged"], true);

    let fetched = app.send("GET", &format!("/v1/memories/{}", id), None, Value::Null);
    assert_eq!(fetched.status, 200);
    assert_eq!(fetched.body["memory"]["content"], content);

    let listed = app.send(
        "GET",
        "/v1/memories?project=billing&limit=5",
        None,
        Value::Null,
    );
    assert_eq!(
        (listed.status, listed.body["total"].clone()),
        (200, json!(1))
    );
    let other_project = app.send("GET", "/v1/memories?project=other%20one", None, Value::Null);
    assert_eq!(other_project.body["total"], 0);

    let edited = app.send(
        "PATCH",
        &format!("/v1/memories/{}", id),
        None,
        json!({ "content": "Invoices are rounded half up to the cent", "importance": 5 }),
    );
    assert_eq!(edited.status, 200, "{}", edited.body);
    assert_eq!(edited.body["memory"]["importance"], 5);

    let found = app.send(
        "POST",
        "/v1/search",
        None,
        json!({ "query": "how are invoices rounded", "limit": 3 }),
    );
    assert_eq!(found.status, 200, "{}", found.body);
    assert_eq!(found.body["results"][0]["memory"]["id"], json!(id));
    assert!(found.body["confidence"].is_object());

    let deleted = app.send("DELETE", &format!("/v1/memories/{}", id), None, Value::Null);
    assert_eq!(deleted.status, 200);
    assert_eq!(
        app.send("GET", &format!("/v1/memories/{}", id), None, Value::Null)
            .status,
        404
    );
    assert_eq!(
        app.send("DELETE", &format!("/v1/memories/{}", id), None, Value::Null)
            .status,
        404
    );
    assert_eq!(
        app.send(
            "PATCH",
            &format!("/v1/memories/{}", id),
            None,
            json!({ "importance": 2 })
        )
        .status,
        404
    );
}

/// A memory posted without an expiry was dated by what its text looked like
/// (a bug: 90 days, a todo: 30), even when its kind was given.
#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn a_memory_expires_only_when_the_caller_gives_a_date() {
    let app = app();
    let no_expiry = |response: &Response| {
        response.body["memory"]
            .get("expires_at")
            .is_none_or(|value| value.is_null())
    };
    let inferred = app.send(
        "POST",
        "/v1/memories",
        None,
        json!({
            "content": "Root cause of the update error: the manifest was read before its signature, fixed by checking first.",
            "importance": 5
        }),
    );
    assert_eq!(inferred.status, 201, "{}", inferred.body);
    assert_eq!(inferred.body["memory"]["kind"], "bug");
    assert!(no_expiry(&inferred), "{}", inferred.body);
    let chosen = app.send(
        "POST",
        "/v1/memories",
        None,
        json!({
            "content": "We need to keep the export on the old schema until the quarter closes.",
            "kind": "decision"
        }),
    );
    assert_eq!(chosen.status, 201, "{}", chosen.body);
    assert!(no_expiry(&chosen), "{}", chosen.body);
    let dated = app.send(
        "POST",
        "/v1/memories",
        None,
        json!({ "content": "The launch coupon is valid for one week.", "expires_at": "2030-01-01T00:00:00Z" }),
    );
    assert_eq!(dated.status, 201, "{}", dated.body);
    assert!(
        dated.body["memory"]["expires_at"]
            .as_str()
            .is_some_and(|at| at.starts_with("2030-01-01")),
        "{}",
        dated.body
    );
}

#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn key_permissions_are_enforced() {
    let app = app();
    let id = app.add(None, "The staging cluster restarts every Sunday night");
    let reader = Some(app.reader.as_str());
    assert_eq!(
        app.call("GET", &format!("/v1/memories/{}", id), reader, None, "")
            .status,
        200
    );
    assert_eq!(
        app.call(
            "POST",
            "/v1/search",
            reader,
            None,
            r#"{"query":"staging restart"}"#
        )
        .status,
        200
    );
    for (method, url, body) in [
        (
            "POST",
            "/v1/memories".to_string(),
            r#"{"content":"Readers cannot write"}"#,
        ),
        (
            "PATCH",
            format!("/v1/memories/{}", id),
            r#"{"importance":1}"#,
        ),
        ("DELETE", format!("/v1/memories/{}", id), ""),
    ] {
        let response = app.call(method, &url, reader, None, body);
        assert_eq!(response.status, 403, "{} {}", method, url);
        assert!(error_of(&response).contains("'write'"));
    }
    let as_end_user = app.call("GET", "/v1/memories", reader, Some("alice"), "");
    assert_eq!(as_end_user.status, 403);
    assert!(error_of(&as_end_user).contains("'subjects'"));
}

#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn end_users_see_their_memories_and_the_shared_ones_but_change_only_theirs() {
    let app = app();
    let shared = app.add(None, "Support answers within one business day");
    let alices = app.add(Some("alice"), "Alice prefers invoices in English");
    app.add(Some("bob"), "Bob works from Lisbon");

    assert_eq!(
        app.listed(Some("alice")),
        [
            "Alice prefers invoices in English",
            "Support answers within one business day"
        ]
    );
    assert_eq!(
        app.listed(Some("bob")),
        [
            "Bob works from Lisbon",
            "Support answers within one business day"
        ]
    );
    assert_eq!(
        app.listed(None),
        ["Support answers within one business day"]
    );

    let bob = Some("bob");
    assert_eq!(
        app.send("GET", &format!("/v1/memories/{}", alices), bob, Value::Null)
            .status,
        404
    );
    assert_eq!(
        app.send(
            "PATCH",
            &format!("/v1/memories/{}", alices),
            bob,
            json!({ "importance": 1 })
        )
        .status,
        404
    );
    assert_eq!(
        app.send(
            "DELETE",
            &format!("/v1/memories/{}", alices),
            bob,
            Value::Null
        )
        .status,
        404
    );
    let edit_shared = app.send(
        "PATCH",
        &format!("/v1/memories/{}", shared),
        bob,
        json!({ "content": "Bob rewrote this" }),
    );
    assert_eq!(edit_shared.status, 403, "{}", edit_shared.body);
    assert_eq!(
        app.send(
            "DELETE",
            &format!("/v1/memories/{}", shared),
            bob,
            Value::Null
        )
        .status,
        403
    );
    assert!(app
        .listed(None)
        .contains(&"Support answers within one business day".to_string()));

    let found = app.send(
        "POST",
        "/v1/search",
        bob,
        json!({ "query": "invoices in English" }),
    );
    assert!(
        found.body["results"]
            .as_array()
            .expect("results")
            .iter()
            .all(|result| result["memory"]["id"] != json!(alices)),
        "search never returns another end user's memory"
    );
    assert_eq!(
        app.send("GET", "/v1/memories", Some(""), Value::Null)
            .status,
        400
    );
}

#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn another_tenant_sees_nothing_through_the_api() {
    let (first, second) = (app(), app());
    let id = first.add(None, "Deployments freeze on Fridays");
    assert_eq!(
        second
            .send("GET", &format!("/v1/memories/{}", id), None, Value::Null)
            .status,
        404
    );
    assert_eq!(
        second
            .send("DELETE", &format!("/v1/memories/{}", id), None, Value::Null)
            .status,
        404
    );
    assert!(second.listed(None).is_empty());
    let found = second.send(
        "POST",
        "/v1/search",
        None,
        json!({ "query": "deployments freeze" }),
    );
    assert_eq!(found.body["results"], json!([]));
}

#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn invalid_input_is_refused_with_a_reason() {
    let app = app();
    let cases: [(&str, &str, &str, u16); 11] = [
        ("POST", "/v1/memories", "not json", 400),
        ("POST", "/v1/memories", r#"{"content":"   "}"#, 400),
        (
            "POST",
            "/v1/memories",
            r#"{"content":"x","colour":"red"}"#,
            400,
        ),
        (
            "POST",
            "/v1/memories",
            r#"{"content":"x","kind":"poem"}"#,
            400,
        ),
        (
            "POST",
            "/v1/memories",
            r#"{"content":"x","kind":"credential"}"#,
            422,
        ),
        (
            "POST",
            "/v1/memories",
            r#"{"content":"x","importance":9}"#,
            400,
        ),
        (
            "POST",
            "/v1/memories",
            r#"{"content":"x","expires_at":"tomorrow"}"#,
            400,
        ),
        (
            "POST",
            "/v1/memories",
            r#"{"content":"x","metadata":[1]}"#,
            400,
        ),
        ("POST", "/v1/search", r#"{"query":"x","limit":500}"#, 400),
        ("GET", "/v1/memories?limit=1000", "", 400),
        ("GET", "/v1/memories?kind=poem", "", 400),
    ];
    for (method, url, body, status) in cases {
        let response = app.call(method, url, Some(&app.full), None, body);
        assert_eq!(
            response.status, status,
            "{} {} {}: {}",
            method, url, body, response.body
        );
        assert!(!error_of(&response).is_empty(), "a reason is given");
        assert!(
            !error_of(&response).contains("Postgres"),
            "no database detail"
        );
    }
    // A secret in a note is masked where it stands, never stored, and the
    // note is kept (since v4.14.0; it used to be refused with a 422).
    let secret = app.call(
        "POST",
        "/v1/memories",
        Some(&app.full),
        None,
        r#"{"content":"Staging password: Zq8!vT3#pLm2"}"#,
    );
    assert_eq!(secret.status, 201, "{}", secret.body);
    let stored = secret.body["memory"]["content"].as_str().unwrap_or_default();
    assert!(!secret.body.to_string().contains("Zq8!vT3#pLm2"), "the secret is not stored: {}", secret.body);
    assert!(stored.starts_with("Staging password: "), "the note is kept: {}", secret.body);
    let too_long = json!({ "content": "a".repeat(64 * 1024 + 1) }).to_string();
    assert_eq!(
        app.call("POST", "/v1/memories", Some(&app.full), None, &too_long)
            .status,
        400
    );
    let kept = app.listed(None);
    assert_eq!(kept.len(), 1, "only the masked note was stored: {:?}", kept);
    assert_eq!(kept[0], stored);
}

const MODERN: &str = "2026-07-28";

impl App {
    fn mcp(&self, key: &str, headers: &[(&str, &str)], body: Value) -> Response {
        let authorization = format!("Bearer {}", key);
        let mut all = vec![("Authorization", authorization.as_str())];
        all.extend_from_slice(headers);
        let body = body.to_string();
        self.api.handle(&Request {
            method: "POST",
            url: "/mcp",
            headers: &all,
            body: body.as_bytes(),
        })
    }

    /// A legacy request (no `_meta` version), as sent after `initialize`.
    fn legacy(&self, key: &str, method: &str, params: Value) -> Response {
        self.mcp(
            key,
            &[],
            json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }),
        )
    }

    fn legacy_tool(&self, key: &str, subject: Option<&str>, name: &str, arguments: Value) -> Value {
        let mut headers = Vec::new();
        if let Some(subject) = subject {
            headers.push(("X-MemoryPilot-Subject", subject));
        }
        let response = self.mcp(
            key,
            &headers,
            json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                    "params": { "name": name, "arguments": arguments } }),
        );
        assert_eq!(response.status, 200, "{}", response.body);
        response.body["result"].clone()
    }

    /// A modern request: version and capabilities in `_meta`, mirrored in headers.
    fn modern(&self, method: &str, mut params: Value, headers: &[(&str, &str)]) -> Response {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": MODERN,
            "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "1" },
            "io.modelcontextprotocol/clientCapabilities": {},
        });
        self.mcp(
            &self.full,
            headers,
            json!({ "jsonrpc": "2.0", "id": "m-1", "method": method, "params": params }),
        )
    }
}

fn tool_text(result: &Value) -> Value {
    let text = result["content"][0]["text"].as_str().expect("text content");
    serde_json::from_str(text).unwrap_or_else(|_| json!(text))
}

#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn legacy_mcp_clients_initialize_list_and_call_tools() {
    let app = app();
    let init = app.legacy(
        &app.full,
        "initialize",
        json!({ "protocolVersion": "2025-06-18", "capabilities": {} }),
    );
    assert_eq!(init.status, 200, "{}", init.body);
    assert_eq!(init.body["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init.body["result"]["serverInfo"]["name"], "MemoryPilot");
    let old = app.legacy(
        &app.full,
        "initialize",
        json!({ "protocolVersion": "2024-11-05" }),
    );
    assert_eq!(
        old.body["result"]["protocolVersion"], "2025-11-25",
        "latest legacy offered"
    );

    let notification = app.mcp(
        &app.full,
        &[],
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );
    assert_eq!(
        (notification.status, notification.body.clone()),
        (202, Value::Null)
    );

    let names = |key: &str| -> Vec<String> {
        let listed = app.legacy(key, "tools/list", json!({}));
        listed.body["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .map(|tool| tool["name"].as_str().expect("name").to_string())
            .collect()
    };
    assert_eq!(names(&app.full).len(), 6);
    assert_eq!(
        names(&app.reader),
        ["search_memory", "list_memories", "get_memory"],
        "only what the key allows"
    );

    let added = app.legacy_tool(
        &app.full,
        None,
        "add_memory",
        json!({ "content": "Refunds are processed within five days", "kind": "fact" }),
    );
    assert_eq!(added["isError"], false, "{}", added);
    let id = tool_text(&added)["memory"]["id"]
        .as_str()
        .expect("id")
        .to_string();
    let found = app.legacy_tool(
        &app.reader,
        None,
        "search_memory",
        json!({ "query": "how long do refunds take" }),
    );
    assert_eq!(tool_text(&found)["results"][0]["memory"]["id"], json!(id));
    let edited = app.legacy_tool(
        &app.full,
        None,
        "update_memory",
        json!({ "id": id, "importance": 5 }),
    );
    assert_eq!(tool_text(&edited)["memory"]["importance"], 5);
    let listed = app.legacy_tool(&app.full, None, "list_memories", json!({ "limit": 5 }));
    assert_eq!(tool_text(&listed)["total"], 1);

    let refused = app.legacy_tool(&app.reader, None, "delete_memory", json!({ "id": id }));
    assert_eq!(refused["isError"], true);
    assert!(tool_text(&refused)
        .as_str()
        .expect("message")
        .contains("'write'"));
    let invalid = app.legacy_tool(
        &app.full,
        None,
        "add_memory",
        json!({ "content": "x", "importance": 9 }),
    );
    assert_eq!(
        invalid["isError"], true,
        "validation errors reach the model"
    );
    let deleted = app.legacy_tool(&app.full, None, "delete_memory", json!({ "id": id }));
    assert_eq!(deleted["isError"], false);
    let gone = app.legacy_tool(&app.full, None, "get_memory", json!({ "id": id }));
    assert_eq!(gone["isError"], true);

    let unknown_tool = app.legacy(
        &app.full,
        "tools/call",
        json!({ "name": "drop_everything" }),
    );
    assert_eq!(unknown_tool.body["error"]["code"], -32602);
    let unknown_method = app.legacy(&app.full, "resources/list", json!({}));
    assert_eq!(unknown_method.body["error"]["code"], -32601);

    let versioned = app.mcp(
        &app.full,
        &[("MCP-Protocol-Version", "2025-06-18")],
        json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }),
    );
    assert_eq!(versioned.status, 200);
    let unknown_version = app.mcp(
        &app.full,
        &[("MCP-Protocol-Version", "1999-01-01")],
        json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }),
    );
    assert_eq!(
        (
            unknown_version.status,
            unknown_version.body["error"]["code"].clone()
        ),
        (400, json!(-32022))
    );
}

#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn modern_mcp_requests_carry_their_version_and_matching_headers() {
    let app = app();
    let version = ("MCP-Protocol-Version", MODERN);
    let discovered = app.modern(
        "server/discover",
        json!({}),
        &[version, ("Mcp-Method", "server/discover")],
    );
    assert_eq!(discovered.status, 200, "{}", discovered.body);
    assert_eq!(discovered.body["result"]["resultType"], "complete");
    assert_eq!(discovered.body["result"]["supportedVersions"][0], MODERN);
    assert_eq!(
        discovered.body["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "MemoryPilot"
    );

    let call = json!({ "name": "add_memory", "arguments": { "content": "The office closes at six", "kind": "fact" } });
    let called = app.modern(
        "tools/call",
        call.clone(),
        &[
            version,
            ("Mcp-Method", "tools/call"),
            ("Mcp-Name", "add_memory"),
        ],
    );
    assert_eq!(called.status, 200, "{}", called.body);
    assert_eq!(called.body["result"]["isError"], false);
    let encoded = app.modern(
        "tools/call",
        json!({ "name": "list_memories", "arguments": {} }),
        &[
            version,
            ("Mcp-Method", "tools/call"),
            ("Mcp-Name", "=?base64?bGlzdF9tZW1vcmllcw==?="),
        ],
    );
    assert_eq!(encoded.body["result"]["isError"], false, "{}", encoded.body);

    let rejected = |response: Response, code: i64, what: &str| {
        assert_eq!(response.status, 400, "{}: {}", what, response.body);
        assert_eq!(
            response.body["error"]["code"], code,
            "{}: {}",
            what, response.body
        );
        assert_eq!(response.body["id"], "m-1", "{}", what);
    };
    rejected(
        app.modern(
            "tools/call",
            call.clone(),
            &[
                version,
                ("Mcp-Method", "tools/call"),
                ("Mcp-Name", "delete_memory"),
            ],
        ),
        -32020,
        "Mcp-Name differs",
    );
    rejected(
        app.modern(
            "tools/call",
            call.clone(),
            &[version, ("Mcp-Method", "tools/call")],
        ),
        -32020,
        "Mcp-Name missing",
    );
    rejected(
        app.modern(
            "tools/list",
            json!({}),
            &[version, ("Mcp-Method", "tools/call")],
        ),
        -32020,
        "Mcp-Method differs",
    );
    rejected(
        app.modern("tools/list", json!({}), &[("Mcp-Method", "tools/list")]),
        -32020,
        "version header missing",
    );

    let mut future = json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": "2030-01-01", "io.modelcontextprotocol/clientCapabilities": {} } });
    let unsupported = app.mcp(
        &app.full,
        &[
            ("MCP-Protocol-Version", "2030-01-01"),
            ("Mcp-Method", "ping"),
        ],
        json!({ "jsonrpc": "2.0", "id": "m-1", "method": "ping", "params": future.take() }),
    );
    assert!(unsupported.body["error"]["data"]["supported"]
        .as_array()
        .expect("supported")
        .contains(&json!(MODERN)));
    rejected(unsupported, -32022, "unsupported version");

    let no_capabilities = app.mcp(
        &app.full,
        &[version, ("Mcp-Method", "ping")],
        json!({ "jsonrpc": "2.0", "id": "m-1", "method": "ping", "params": { "_meta": { "io.modelcontextprotocol/protocolVersion": MODERN } } }),
    );
    rejected(no_capabilities, -32602, "clientCapabilities missing");

    let unknown = app.modern(
        "resources/list",
        json!({}),
        &[version, ("Mcp-Method", "resources/list")],
    );
    assert_eq!(
        (unknown.status, unknown.body["error"]["code"].clone()),
        (404, json!(-32601))
    );
}

#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn the_mcp_endpoint_guards_its_transport() {
    let app = app();
    for method in ["GET", "DELETE"] {
        assert_eq!(
            app.call(method, "/mcp", Some(&app.full), None, "").status,
            405,
            "{}",
            method
        );
    }
    let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }).to_string();
    assert_eq!(app.call("POST", "/mcp", None, None, &ping).status, 401);
    let from_site = app.mcp(
        &app.full,
        &[("Origin", "https://evil.example")],
        json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }),
    );
    assert_eq!(from_site.status, 403);
    let allowed =
        Api::new(PgPool::new(plain(), 1)).with_allowed_origins(vec!["https://claude.ai".into()]);
    let authorization = format!("Bearer {}", app.full);
    let from_claude = allowed.handle(&Request {
        method: "POST",
        url: "/mcp",
        headers: &[
            ("Authorization", authorization.as_str()),
            ("Origin", "https://claude.ai"),
        ],
        body: ping.as_bytes(),
    });
    assert_eq!(from_claude.status, 200, "{}", from_claude.body);

    assert_eq!(
        app.call("POST", "/mcp", Some(&app.full), None, "{not json")
            .body["error"]["code"],
        -32700
    );
    let batch = app.call(
        "POST",
        "/mcp",
        Some(&app.full),
        None,
        &format!("[{}]", ping),
    );
    assert_eq!(
        (batch.status, batch.body["error"]["code"].clone()),
        (400, json!(-32600))
    );
}

#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn mcp_tools_act_for_the_end_user_named_by_the_request() {
    let app = app();
    let added = app.legacy_tool(
        &app.full,
        Some("alice"),
        "add_memory",
        json!({ "content": "Alice is allergic to peanuts", "kind": "fact" }),
    );
    assert_eq!(added["isError"], false, "{}", added);
    let alices = app.legacy_tool(&app.full, Some("alice"), "list_memories", json!({}));
    assert_eq!(tool_text(&alices)["total"], 1);
    let bobs = app.legacy_tool(&app.full, Some("bob"), "list_memories", json!({}));
    assert_eq!(tool_text(&bobs)["total"], 0);
    let reader_as_alice = app.legacy_tool(&app.reader, Some("alice"), "list_memories", json!({}));
    assert_eq!(
        reader_as_alice["isError"], true,
        "acting for an end user needs 'subjects'"
    );
}

fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response
        .headers
        .iter()
        .find(|(field, _)| field.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn rate_and_memory_limits_apply_per_tenant() {
    let (app, other) = (app(), app());
    let mut admin = PgAdmin::connect(&plain()).expect("admin connection");
    let tight = TenantLimits {
        requests_per_minute: Some(3),
        max_memories: Some(1),
    };
    assert!(admin.set_limits(app.tenant, tight).expect("limits"));
    assert!(
        !admin.set_limits(Uuid::new_v4(), tight).expect("limits"),
        "unknown tenant"
    );

    let listed = app.send("GET", "/v1/memories", None, Value::Null);
    assert_eq!(listed.status, 200);
    assert_eq!(header(&listed, "X-RateLimit-Limit"), Some("3"));
    assert_eq!(header(&listed, "X-RateLimit-Remaining"), Some("2"));
    app.add(None, "The first memory fits the quota");
    let over_quota = app.send(
        "POST",
        "/v1/memories",
        None,
        json!({ "content": "The second does not" }),
    );
    assert_eq!(over_quota.status, 403, "{}", over_quota.body);
    assert!(error_of(&over_quota).contains("quota"));

    let throttled = app.send("GET", "/v1/memories", None, Value::Null);
    assert_eq!(throttled.status, 429);
    assert_eq!(header(&throttled, "Retry-After"), Some("20"));
    let mcp_throttled = app.legacy(&app.full, "ping", json!({}));
    assert_eq!(mcp_throttled.status, 429, "MCP shares the key's rate");

    let elsewhere = other.send("GET", "/v1/memories", None, Value::Null);
    assert_eq!(elsewhere.status, 200, "another tenant keeps its own limits");
    assert_eq!(header(&elsewhere, "X-RateLimit-Limit"), Some("600"));
}

#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn usage_is_metered_and_changes_are_audited_by_id_only() {
    let app = app();
    app.send("GET", "/v1/memories", None, Value::Null);
    let id = app.add(Some("alice"), "Alice moved to Porto last spring");
    app.send(
        "POST",
        "/v1/search",
        None,
        json!({ "query": "where does Alice live" }),
    );
    let edited = app.send(
        "PATCH",
        &format!("/v1/memories/{}", id),
        Some("alice"),
        json!({ "importance": 4 }),
    );
    assert_eq!(edited.status, 200, "{}", edited.body);
    let deleted = app.legacy_tool(
        &app.full,
        Some("alice"),
        "delete_memory",
        json!({ "id": id }),
    );
    assert_eq!(deleted["isError"], false, "{}", deleted);
    assert_eq!(
        app.send("GET", "/v1/memories/missing", None, Value::Null)
            .status,
        404
    );

    let usage = app.api.drain_usage();
    assert_eq!(usage.len(), 1, "{:?}", usage);
    assert_eq!(
        (usage[0].requests, usage[0].writes, usage[0].searches),
        (6, 3, 1)
    );
    assert!(app.api.drain_usage().is_empty());

    let mut admin = PgAdmin::connect(&plain()).expect("admin connection");
    admin.record_usage(&usage).expect("record");
    admin.record_usage(&usage).expect("record again");
    let stored = admin.usage(app.tenant, 7).expect("usage");
    assert_eq!(stored.len(), 1);
    assert_eq!(
        (stored[0].requests, stored[0].writes, stored[0].searches),
        (12, 6, 2),
        "added up"
    );

    let audit = admin.audit_log(app.tenant, 20).expect("audit");
    let actions: Vec<&str> = audit.iter().map(|entry| entry.action.as_str()).collect();
    assert_eq!(
        actions,
        [
            "memory.delete",
            "memory.update",
            "memory.create",
            "key.create",
            "key.create"
        ]
    );
    let created = &audit[2];
    assert_eq!(created.target.as_deref(), Some(id.as_str()));
    assert_eq!(
        (
            created.actor.as_str(),
            created.key.is_some(),
            created.subject.is_some()
        ),
        ("key", true, true)
    );
    assert_eq!((audit[3].actor.as_str(), audit[3].key), ("admin", None));
    assert!(
        audit
            .iter()
            .all(|entry| !entry.target.as_deref().unwrap_or("").contains("Porto")),
        "ids only"
    );

    let url = std::env::var("MEMORYPILOT_TEST_PG_URL").expect("url");
    let mut client = postgres::Client::connect(&url, postgres::NoTls).expect("raw connection");
    client
        .batch_execute("SET ROLE memorypilot_app")
        .expect("app role");
    let mut tx = client.transaction().expect("tx");
    tx.execute(
        "SELECT set_config('app.tenant_id', $1, true)",
        &[&app.tenant.to_string()],
    )
    .expect("tenant");
    assert!(
        tx.query("SELECT action FROM audit_log", &[]).is_err(),
        "the application never reads the audit log"
    );
}

#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn an_end_user_is_exported_then_erased_with_everything_they_own() {
    let app = app();
    app.add(Some("alice"), "Alice prefers green tea in the morning");
    app.add(Some("alice"), "Alice lives in Lyon near the river");
    app.add(Some("bob"), "Bob collects old maps of Corsica");
    app.add(None, "The team stand-up is at nine every weekday");

    let export = app.send("GET", "/v1/subject/export", Some("alice"), Value::Null);
    assert_eq!(export.status, 200, "{}", export.body);
    let mut contents: Vec<&str> = export.body["memories"]
        .as_array()
        .expect("memories")
        .iter()
        .map(|memory| memory["content"].as_str().expect("content"))
        .collect();
    contents.sort();
    assert_eq!(
        contents,
        [
            "Alice lives in Lyon near the river",
            "Alice prefers green tea in the morning"
        ],
        "only her own memories, never the shared ones"
    );
    assert!(export.body["facts"].is_array());
    let alice_id = export.body["end_user_id"].as_str().expect("id").to_string();

    let no_subject = app.send("DELETE", "/v1/subject", None, Value::Null);
    assert_eq!(no_subject.status, 400, "{}", no_subject.body);
    let reader = app.call(
        "DELETE",
        "/v1/subject",
        Some(&app.reader),
        Some("alice"),
        "",
    );
    assert_eq!(reader.status, 403, "{}", reader.body);
    let reader_export = app.call(
        "GET",
        "/v1/subject/export",
        Some(&app.reader),
        Some("alice"),
        "",
    );
    assert_eq!(reader_export.status, 403, "{}", reader_export.body);

    let erased = app.send("DELETE", "/v1/subject", Some("alice"), Value::Null);
    assert_eq!(erased.status, 200, "{}", erased.body);
    assert_eq!(erased.body["deleted_memories"], json!(2));
    assert_eq!(erased.body["end_user_id"], json!(alice_id));

    for (method, url) in [("GET", "/v1/subject/export"), ("DELETE", "/v1/subject")] {
        let gone = app.send(method, url, Some("alice"), Value::Null);
        assert_eq!(gone.status, 404, "{} {}: {}", method, url, gone.body);
    }
    let unknown = app.send("GET", "/v1/subject/export", Some("carol"), Value::Null);
    assert_eq!(unknown.status, 404, "export never creates an end user");

    assert_eq!(
        app.listed(Some("bob")),
        [
            "Bob collects old maps of Corsica",
            "The team stand-up is at nine every weekday"
        ]
    );
    assert_eq!(
        app.listed(None),
        ["The team stand-up is at nine every weekday"]
    );
    assert_eq!(
        app.listed(Some("alice")),
        ["The team stand-up is at nine every weekday"]
    );

    let mut admin = PgAdmin::connect(&plain()).expect("admin connection");
    let audit = admin.audit_log(app.tenant, 3).expect("audit");
    let actions: Vec<&str> = audit.iter().map(|entry| entry.action.as_str()).collect();
    assert_eq!(actions[..2], ["subject.delete", "subject.export"]);
    for entry in &audit[..2] {
        assert_eq!(entry.target.as_deref(), Some(alice_id.as_str()));
        assert_eq!(
            entry.subject.map(|id| id.to_string()),
            Some(alice_id.clone())
        );
    }
}

#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn a_tenant_is_exported_then_deleted_only_with_its_exact_name() {
    let mut admin = PgAdmin::connect(&plain()).expect("admin connection");
    admin.migrate().expect("migrations");
    let name = format!("leaving-{}", Uuid::new_v4());
    let tenant = admin.create_tenant(&name).expect("tenant");
    let space = admin.create_space(tenant, "app").expect("space");
    let key = admin
        .create_api_key(tenant, space, "test", &Permission::ALL)
        .expect("key")
        .secret;
    let pool = PgPool::new(plain(), 2);
    let api = Api::new(pool.clone());
    for (subject, content) in [
        (Some("dana"), "Dana is allergic to peanuts"),
        (None, "Office closes at six on Fridays"),
    ] {
        let authorization = format!("Bearer {}", key);
        let mut headers = vec![
            ("authorization", authorization.as_str()),
            ("content-type", "application/json"),
        ];
        if let Some(subject) = subject {
            headers.push(("x-memorypilot-subject", subject));
        }
        let body = json!({ "content": content }).to_string();
        let response = api.handle(&Request {
            method: "POST",
            url: "/v1/memories",
            headers: &headers,
            body: body.as_bytes(),
        });
        assert_eq!(response.status, 201, "{}", response.body);
    }

    let mut out = Vec::new();
    assert_eq!(admin.export_tenant(tenant, &mut out).expect("export"), 2);
    let lines: Vec<Value> = String::from_utf8(out)
        .expect("utf-8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("one JSON object per line"))
        .collect();
    let dana = lines
        .iter()
        .find(|line| line["end_user"] == json!("dana"))
        .expect("Dana's memory names her");
    assert_eq!(
        dana["memory"]["content"],
        json!("Dana is allergic to peanuts")
    );
    assert_eq!(dana["space"], json!(space.to_string()));
    assert_eq!(dana["space_name"], json!("app"));
    assert!(lines.iter().any(|line| line["end_user"].is_null()));

    assert!(admin.delete_tenant(tenant, "wrong name").is_err());
    assert!(admin.delete_tenant(Uuid::new_v4(), &name).is_err());
    assert_eq!(
        admin.list_api_keys(tenant).expect("keys").len(),
        1,
        "a refused delete keeps everything"
    );

    admin.delete_tenant(tenant, &name).expect("delete");
    assert!(admin.list_api_keys(tenant).expect("keys").is_empty());
    assert!(admin.audit_log(tenant, 10).expect("audit").is_empty());
    let mut out = Vec::new();
    assert_eq!(admin.export_tenant(tenant, &mut out).expect("export"), 0);
    let authorization = format!("Bearer {}", key);
    let headers = [("authorization", authorization.as_str())];
    let response = api.handle(&Request {
        method: "GET",
        url: "/v1/memories",
        headers: &headers,
        body: b"",
    });
    assert_eq!(
        response.status, 401,
        "the deleted tenant's keys no longer work"
    );
}

#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn a_credential_is_sealed_and_the_secret_never_leaves_the_api() {
    let master = MasterKey::generate().expect("rng");
    let mut admin = PgAdmin::connect(&plain()).expect("admin connection");
    admin.migrate().expect("migrations");
    admin.set_master_key(master.clone());
    let tenant = admin
        .create_tenant(&format!("sealed-{}", Uuid::new_v4()))
        .expect("tenant");
    let space = admin.create_space(tenant, "app").expect("space");
    let key = admin
        .create_api_key(tenant, space, "test", &Permission::ALL)
        .expect("key")
        .secret;
    let api = Api::new(PgPool::new(plain(), 2).with_master_key(master));
    let authorization = format!("Bearer {}", key);
    let headers = [
        ("authorization", authorization.as_str()),
        ("content-type", "application/json"),
    ];
    let body = json!({
        "content": "Staging password: Zq8!vT3#pLm2",
        "kind": "credential"
    })
    .to_string();
    let created = api.handle(&Request {
        method: "POST",
        url: "/v1/memories",
        headers: &headers,
        body: body.as_bytes(),
    });
    assert_eq!(created.status, 201, "{}", created.body);
    let content = created.body["memory"]["content"].as_str().expect("content");
    assert!(content.contains("••••"), "{content}");
    assert!(!content.contains("Zq8"), "{content}");
    assert!(created.body["memory"]["metadata"].get("enc").is_none());
    assert!(!created.body.to_string().contains("Zq8"));

    let id = created.body["memory"]["id"].as_str().expect("id");
    let listed = api.handle(&Request {
        method: "GET",
        url: "/v1/memories",
        headers: &headers,
        body: b"",
    });
    assert_eq!(listed.status, 200, "{}", listed.body);
    assert!(!listed.body.to_string().contains("Zq8"));
    assert!(listed.body.to_string().contains(id));
}

#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn oauth_issues_one_token_per_end_user_with_pkce() {
    let app = app();
    let api = Api::new(PgPool::new(plain(), 2)).with_public_url("http://127.0.0.1:8080".into());
    let metadata = api.handle(&Request {
        method: "GET",
        url: "/.well-known/oauth-authorization-server",
        headers: &[],
        body: b"",
    });
    assert_eq!(metadata.status, 200, "{}", metadata.body);
    assert_eq!(
        metadata.body["code_challenge_methods_supported"],
        json!(["S256"])
    );

    let registered = api.handle(&Request {
        method: "POST",
        url: "/register",
        headers: &[("content-type", "application/json")],
        body: br#"{"client_name":"Claude","redirect_uris":["http://127.0.0.1/cb"]}"#,
    });
    assert_eq!(registered.status, 201, "{}", registered.body);
    let client_id = registered.body["client_id"].as_str().expect("client_id");

    let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
    let form = format!(
        "client_id={}&redirect_uri=http%3A%2F%2F127.0.0.1%2Fcb&state=xyz&code_challenge={}&code_challenge_method=S256&api_key={}&subject=alice",
        client_id, challenge, app.full
    );
    let consent = api.handle(&Request {
        method: "POST",
        url: "/oauth/authorize",
        headers: &[("content-type", "application/x-www-form-urlencoded")],
        body: form.as_bytes(),
    });
    assert_eq!(consent.status, 302, "{}", consent.body);
    let location = consent
        .headers
        .iter()
        .find(|(name, _)| *name == "Location")
        .map(|(_, value)| value.as_str())
        .expect("Location");
    assert!(location.contains("state=xyz"), "{location}");
    let code = location
        .split("code=")
        .nth(1)
        .and_then(|rest| rest.split('&').next())
        .expect("code");

    let wrong = api.handle(&Request {
        method: "POST",
        url: "/oauth/token",
        headers: &[("content-type", "application/x-www-form-urlencoded")],
        body: format!(
            "grant_type=authorization_code&code={code}&redirect_uri=http%3A%2F%2F127.0.0.1%2Fcb&code_verifier=wrong-verifier&client_id={client_id}"
        )
        .as_bytes(),
    });
    assert_eq!(wrong.status, 400, "{}", wrong.body);

    let token = api.handle(&Request {
        method: "POST",
        url: "/oauth/token",
        headers: &[("content-type", "application/x-www-form-urlencoded")],
        body: format!(
            "grant_type=authorization_code&code={code}&redirect_uri=http%3A%2F%2F127.0.0.1%2Fcb&code_verifier={verifier}&client_id={client_id}"
        )
        .as_bytes(),
    });
    assert_eq!(token.status, 200, "{}", token.body);
    let access = token.body["access_token"]
        .as_str()
        .expect("token")
        .to_string();
    assert!(access.starts_with("mpt_"));

    let authorization = format!("Bearer {}", access);
    let created = api.handle(&Request {
        method: "POST",
        url: "/v1/memories",
        headers: &[
            ("authorization", authorization.as_str()),
            ("content-type", "application/json"),
        ],
        body: br#"{"content":"Alice prefers green tea in the morning"}"#,
    });
    assert_eq!(created.status, 201, "{}", created.body);
    let listed = api.handle(&Request {
        method: "GET",
        url: "/v1/memories",
        headers: &[("authorization", authorization.as_str())],
        body: b"",
    });
    assert_eq!(listed.status, 200, "{}", listed.body);
    assert_eq!(listed.body["count"], json!(1));

    let reused = api.handle(&Request {
        method: "POST",
        url: "/oauth/token",
        headers: &[("content-type", "application/x-www-form-urlencoded")],
        body: format!(
            "grant_type=authorization_code&code={code}&redirect_uri=http%3A%2F%2F127.0.0.1%2Fcb&code_verifier={verifier}&client_id={client_id}"
        )
        .as_bytes(),
    });
    assert_eq!(reused.status, 400, "a code is single use");
}

/// RFC 7636 appendix B. Same pair as `oauth_issues_one_token_per_end_user_with_pkce`.
fn oauth_access_token(api: &Api, api_key: &str, subject: &str) -> String {
    let registered = api.handle(&Request {
        method: "POST",
        url: "/register",
        headers: &[("content-type", "application/json")],
        body: br#"{"client_name":"Claude","redirect_uris":["http://127.0.0.1/cb"]}"#,
    });
    assert_eq!(registered.status, 201, "{}", registered.body);
    let client_id = registered.body["client_id"].as_str().expect("client_id");
    let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
    let form = format!(
        "client_id={}&redirect_uri=http%3A%2F%2F127.0.0.1%2Fcb&state=xyz&code_challenge={}&code_challenge_method=S256&api_key={}&subject={}",
        client_id, challenge, api_key, subject
    );
    let consent = api.handle(&Request {
        method: "POST",
        url: "/oauth/authorize",
        headers: &[("content-type", "application/x-www-form-urlencoded")],
        body: form.as_bytes(),
    });
    assert_eq!(consent.status, 302, "{}", consent.body);
    let location = consent
        .headers
        .iter()
        .find(|(name, _)| *name == "Location")
        .map(|(_, value)| value.as_str())
        .expect("Location");
    let code = location
        .split("code=")
        .nth(1)
        .and_then(|rest| rest.split('&').next())
        .expect("code");
    let token = api.handle(&Request {
        method: "POST",
        url: "/oauth/token",
        headers: &[("content-type", "application/x-www-form-urlencoded")],
        body: format!(
            "grant_type=authorization_code&code={code}&redirect_uri=http%3A%2F%2F127.0.0.1%2Fcb&code_verifier={verifier}&client_id={client_id}"
        )
        .as_bytes(),
    });
    assert_eq!(token.status, 200, "{}", token.body);
    token.body["access_token"]
        .as_str()
        .expect("token")
        .to_string()
}

#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn oauth_token_cannot_read_another_tenant() {
    let (first, second) = (app(), app());
    let api = Api::new(PgPool::new(plain(), 2)).with_public_url("http://127.0.0.1:8080".into());
    let token_a = oauth_access_token(&api, &first.full, "alice");
    let token_b = oauth_access_token(&api, &second.full, "bob");
    let auth_a = format!("Bearer {}", token_a);
    let auth_b = format!("Bearer {}", token_b);

    let created = api.handle(&Request {
        method: "POST",
        url: "/v1/memories",
        headers: &[
            ("authorization", auth_a.as_str()),
            ("content-type", "application/json"),
        ],
        body: br#"{"content":"Tenant A payroll IBAN FR76"}"#,
    });
    assert_eq!(created.status, 201, "{}", created.body);
    let id = created.body["memory"]["id"].as_str().expect("id");

    let listed = api.handle(&Request {
        method: "GET",
        url: "/v1/memories",
        headers: &[("authorization", auth_b.as_str())],
        body: b"",
    });
    assert_eq!(listed.status, 200, "{}", listed.body);
    assert_eq!(listed.body["memories"], json!([]));
    assert!(!listed.body.to_string().contains("FR76"));

    assert_eq!(
        api.handle(&Request {
            method: "GET",
            url: &format!("/v1/memories/{id}"),
            headers: &[("authorization", auth_b.as_str())],
            body: b"",
        })
        .status,
        404
    );
    assert_eq!(
        api.handle(&Request {
            method: "DELETE",
            url: &format!("/v1/memories/{id}"),
            headers: &[("authorization", auth_b.as_str())],
            body: b"",
        })
        .status,
        404
    );

    let found = api.handle(&Request {
        method: "POST",
        url: "/v1/search",
        headers: &[
            ("authorization", auth_b.as_str()),
            ("content-type", "application/json"),
        ],
        body: br#"{"query":"payroll IBAN"}"#,
    });
    assert_eq!(found.status, 200, "{}", found.body);
    assert_eq!(found.body["results"], json!([]));

    let steal = api.handle(&Request {
        method: "GET",
        url: "/v1/memories",
        headers: &[
            ("authorization", auth_b.as_str()),
            ("x-memorypilot-subject", "alice"),
        ],
        body: b"",
    });
    assert_eq!(steal.status, 400, "{}", steal.body);
}

#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn an_access_token_cannot_be_traded_for_a_wider_one() {
    let app = app();
    let api = Api::new(PgPool::new(plain(), 2)).with_public_url("http://127.0.0.1:8080".into());
    let registered = api.handle(&Request {
        method: "POST",
        url: "/register",
        headers: &[("content-type", "application/json")],
        body: br#"{"client_name":"Claude","redirect_uris":["http://127.0.0.1/cb?app=1"]}"#,
    });
    assert_eq!(registered.status, 201, "{}", registered.body);
    let client_id = registered.body["client_id"].as_str().expect("client_id");
    let consent = |api_key: &str, subject: &str| {
        let form = format!(
            "client_id={}&redirect_uri=http%3A%2F%2F127.0.0.1%2Fcb%3Fapp%3D1&code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM&code_challenge_method=S256&api_key={}&subject={}",
            client_id, api_key, subject
        );
        api.handle(&Request {
            method: "POST",
            url: "/oauth/authorize",
            headers: &[("content-type", "application/x-www-form-urlencoded")],
            body: form.as_bytes(),
        })
    };

    let granted = consent(&app.full, "alice");
    assert_eq!(granted.status, 302, "{}", granted.body);
    let location = granted
        .headers
        .iter()
        .find(|(name, _)| *name == "Location")
        .map(|(_, value)| value.as_str())
        .expect("Location");
    assert!(
        location.starts_with("http://127.0.0.1/cb?app=1&code="),
        "the registered query is kept: {location}"
    );

    let alice = oauth_access_token(&api, &app.full, "alice");
    assert_eq!(
        consent(&alice, "").status,
        400,
        "no space-wide token from Alice's"
    );
    assert_eq!(
        consent(&alice, "bob").status,
        400,
        "no token for Bob from Alice's"
    );
}

#[test]
#[ignore = "needs Postgres with pgvector: scripts/test-postgres.sh"]
fn an_access_token_dies_with_its_key_and_its_end_user() {
    let mut admin = PgAdmin::connect(&plain()).expect("admin connection");
    admin.migrate().expect("migrations");
    let tenant = admin
        .create_tenant(&format!("api-{}", Uuid::new_v4()))
        .expect("tenant");
    let space = admin.create_space(tenant, "app").expect("space");
    let key = admin
        .create_api_key(tenant, space, "test", &Permission::ALL)
        .expect("key");
    let api = Api::new(PgPool::new(plain(), 2)).with_public_url("http://127.0.0.1:8080".into());
    let alice = oauth_access_token(&api, &key.secret, "alice");
    let bob = oauth_access_token(&api, &key.secret, "bob");
    let call = |method: &str, url: &str, token: &str| {
        let authorization = format!("Bearer {}", token);
        api.handle(&Request {
            method,
            url,
            headers: &[("authorization", authorization.as_str())],
            body: b"",
        })
        .status
    };

    assert_eq!(call("GET", "/v1/memories", &alice), 200);
    assert_eq!(call("DELETE", "/v1/subject", &alice), 200);
    assert_eq!(call("GET", "/v1/memories", &alice), 401, "erased end user");
    assert_eq!(call("GET", "/v1/memories", &bob), 200);

    assert!(admin.revoke_api_key(tenant, key.id).expect("revoke"));
    assert_eq!(call("GET", "/v1/memories", &bob), 401, "revoked API key");
}
