#![recursion_limit = "256"]
/// MemoryPilot v4.0 — God-Tier MCP memory server.
/// Hybrid search (BM25 + fastembed RRF), Temporal Knowledge Graph, GC, Project Brain, File Watcher, HTTP server.
/// (c) SOFLUTION LTD — Apache 2.0 License
mod active_session;
mod briefing;
mod approval;
mod caller;
mod correction;
mod panel;
mod notes;
mod conversations_cli;
mod hooks;
#[cfg(feature = "http")]
mod http;
mod isolated;
mod migrate_layout;
mod protection;
mod protocol;
mod relay;
mod recovery;
mod service;
mod tools;
mod update;
mod watcher;

use memorypilot_core::{
    db, embedding, gc, graph, reader, reranking, verify, working_memory,
};
use protocol::{JsonRpcRequest, JsonRpcResponse};
use serde_json::json;
use std::io::{self, BufRead, Write};

use std::sync::{Arc, Mutex, OnceLock};

pub static WATCHER_STATE: OnceLock<Arc<Mutex<watcher::FileWatcherState>>> = OnceLock::new();

const VERSION: &str = env!("CARGO_PKG_VERSION");
const SERVER_NAME: &str = "MemoryPilot";

/// Flags of the agents management that moved to McpHub. Without this, an old
/// script calling one of them would start a stdio server and wait on stdin.
const REMOVED_AGENTS_FLAGS: [&str; 8] = [
    "--setup-agents",
    "--sync-agents",
    "--uninstall-agents",
    "--update-plugins",
    "--add-skill",
    "--update-skills",
    "--auto-update",
    "--rollback-update",
];

fn main() {
    #[cfg(all(target_os = "macos", not(test)))]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--local-approval")) {
        approval::run_window();
    }
    db::require_explicit_maintenance();
    protocol::install_panic_hook();
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--daily-briefing") {
        let hours = match &args[2..] {
            [] => 36,
            [value] => value.parse().unwrap_or(0),
            _ => 0,
        };
        match briefing::run(hours) {
            Ok(report) => println!("{report}"),
            Err(error) => { eprintln!("Daily briefing: {error}"); std::process::exit(2); }
        }
        return;
    }
    if args.iter().any(|arg| arg == "--isolated-stdio" || arg == "--isolated-review") {
        if args.len() != 2 {
            eprintln!("Private stdio cannot be combined with other options");
            std::process::exit(2);
        }
        if let Err(message) = isolated::run(args[1] == "--isolated-review") {
            eprintln!("Private stdio: {message}");
            std::process::exit(1);
        }
        return;
    }
    #[cfg(target_os = "macos")]
    if args.len() == 2 && args[1] == "--daily-recovery" {
        std::process::exit(recovery::daily::run());
    }
    if args.get(1).map(String::as_str) == Some("--codex-archives") {
        let apply = match &args[2..] {
            [] => false,
            [flag] if flag == "--apply" => true,
            _ => { eprintln!("Expected --codex-archives [--apply]"); std::process::exit(2); }
        };
        match memorypilot_core::conversations::codex::archives::catch_up(apply) {
            Ok(report) => {
                println!("{}", json!(report));
                if report.invalid > 0 || report.failed > 0 { std::process::exit(1); }
            }
            Err(error) => { eprintln!("Archive inventory: {error}"); std::process::exit(1); }
        }
        return;
    }
    if args.get(1).map(String::as_str) == Some("--recovery") {
        std::process::exit(recovery::run(&args[2..]));
    }
    if args.iter().any(|a| a == "--version" || a == "-v") {
        println!("MemoryPilot v{}", VERSION);
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return;
    }
    if args.get(1).map(String::as_str) == Some("update") {
        let check_only = args.iter().any(|a| a == "--check");
        std::process::exit(update::run_cli(check_only));
    }
    if let Some(pos) = args.iter().position(|a| a == "--self-test") {
        let Some(path) = args.get(pos + 1) else {
            eprintln!("✗ --self-test needs a database path");
            std::process::exit(2);
        };
        match db::Database::check_schema_at(std::path::Path::new(path)) {
            Ok(count) => println!("MemoryPilot self-test ok ({} memories)", count),
            Err(e) => {
                eprintln!("✗ self-test: {}", e);
                std::process::exit(1);
            }
        }
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "--hook") {
        hooks::run_hook(args.get(pos + 1).map(String::as_str).unwrap_or(""), &args);
        return;
    }
    if args.iter().any(|a| a == "--hook-ingest") {
        hooks::run_ingest(&args);
        return;
    }
    if args.iter().any(|a| a == "--hook-index") {
        hooks::run_index();
        return;
    }
    if args
        .iter()
        .any(|a| a == "--install-hooks" || a == "--install-cursor-hooks")
    {
        hooks::install_hooks(&args);
        return;
    }
    if args.iter().any(|a| a == "--service") {
        std::process::exit(service::run_cli(&args));
    }
    if args.iter().any(|a| a == "--migrate-layout") {
        std::process::exit(migrate_layout::run(&args));
    }
    if let Some(flag) = args.iter().find(|a| REMOVED_AGENTS_FLAGS.contains(&a.as_str())) {
        eprintln!(
            "{} was removed in this version: rules, skills and plugins are now managed by McpHub (McpHub agents ...). Your files in ~/.MemoryPilot/agents are untouched.",
            flag
        );
        std::process::exit(2);
    }
    // A command run by hand that embeds waits for the model, a first
    // download included: a server answers by words meanwhile, a command
    // would only fail.
    let embeds = args.iter().any(|a| a == "--backfill" || a == "--backfill-force" || a.starts_with("--benchmark") || a == "--index-conversations")
        && !args.iter().any(|a| a == "--no-embed");
    if embeds && !memorypilot_core::embedding::is_cached() {
        if let Err(error) = memorypilot_core::embedding::prefetch() {
            eprintln!("[MemoryPilot] Embedding model not downloaded: {}", error);
        }
    }
    if args.iter().any(|a| a == "--index-conversations") {
        conversations_cli::run_index(&args);
        return;
    }
    if args.iter().any(|a| a == "--add-known-secret") {
        // The value comes on stdin only: never on a command line or in a log.
        let mut value = String::new();
        if io::Read::read_to_string(&mut io::stdin(), &mut value).is_err() {
            eprintln!("✗ no value on stdin");
            std::process::exit(1);
        }
        let Some(path) = memorypilot_core::secrets::known_secrets_path() else {
            eprintln!("✗ Cannot find home directory");
            std::process::exit(1);
        };
        match memorypilot_core::secrets::add_known_secret(&value, &path) {
            Ok(print) => println!("✓ Empreinte {} ajoutée aux secrets connus.", print),
            Err(error) => {
                eprintln!("✗ {}", error);
                std::process::exit(1);
            }
        }
        return;
    }
    if args.iter().any(|a| a == "--archive-cursor") {
        conversations_cli::run_archive(&args);
        return;
    }
    if args.iter().any(|a| a == "--redact-conversations") {
        conversations_cli::run_redact(&args);
        return;
    }
    if args.iter().any(|a| a == "--find-conversation") {
        conversations_cli::run_find(&args);
        return;
    }
    if args.iter().any(|a| a == "--benchmark-conversations") {
        conversations_cli::run_benchmark(&args);
        return;
    }
    if args.iter().any(|a| a == "--migrate") {
        run_migrate();
        return;
    }
    if args.iter().any(|a| a == "--backfill-force") {
        run_backfill_force();
        return;
    }
    if args.iter().any(|a| a == "--backfill") {
        run_backfill();
        return;
    }
    if args.iter().any(|a| a == "--benchmark-recall") {
        run_benchmark_recall(&args);
        return;
    }
    if args.iter().any(|a| a == "--benchmark-search") {
        run_benchmark_search(&args);
        return;
    }
    if args.iter().any(|a| a == "--benchmark-longmemeval") {
        run_benchmark_longmemeval(&args);
        return;
    }
    if args.iter().any(|a| a == "--benchmark-usage") {
        run_benchmark_usage();
        return;
    }
    if let Some(index) = args.iter().position(|a| a == "--benchmark-decision") {
        run_benchmark_decision(args.get(index + 1), args.iter().any(|a| a == "--verified"));
        return;
    }
    if args.iter().any(|a| a == "--benchmark-fr") {
        run_benchmark_fr(&args);
        return;
    }
    if args.iter().any(|a| a == "--benchmark-episodic") {
        run_benchmark_episodic(&args);
        return;
    }
    if args.iter().any(|a| a == "--footprint") {
        println!("{}", serde_json::to_string_pretty(&tools::footprint()).unwrap_or_default());
        return;
    }
    if args.iter().any(|a| a == "--benchmark-latency") {
        run_benchmark_latency(&args);
        return;
    }
    if args.iter().any(|a| a == "--benchmark-concurrency") {
        run_benchmark_concurrency(&args);
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "--seal-backup") {
        let mut failed = false;
        for path in args.iter().skip(pos + 1).filter(|a| !a.starts_with("--")) {
            match db::seal_backup_file(std::path::Path::new(path)) {
                Ok(n) => println!("✓ {}: {} credential(s) sealed", path, n),
                Err(e) => {
                    eprintln!("✗ {}: {}", path, e);
                    failed = true;
                }
            }
        }
        std::process::exit(if failed { 1 } else { 0 });
    }
    #[cfg(target_os = "macos")]
    if args.iter().any(|a| a == "--restore-vault-key") {
        // The key comes on stdin only: never on a command line or in a log.
        let mut encoded = String::new();
        if io::stdin().read_line(&mut encoded).is_err() {
            eprintln!("✗ no key on stdin");
            std::process::exit(1);
        }
        let db_path = memorypilot_core::layout::memory_db().unwrap_or_default();
        match db::restore_vault_key(encoded.trim(), &db_path) {
            Ok((opened, total)) => println!("✓ Clé remise dans le Trousseau : elle ouvre {}/{} identifiants.", opened, total),
            Err(e) => {
                eprintln!("✗ {}", e);
                std::process::exit(1);
            }
        }
        return;
    }
    if args.iter().any(|a| a == "--reseal-recovered") {
        // Recovered texts come on stdin only (JSON object id → text).
        let apply = args.iter().any(|a| a == "--apply");
        let mut input = String::new();
        if io::Read::read_to_string(&mut io::stdin(), &mut input).is_err() {
            eprintln!("✗ nothing on stdin");
            std::process::exit(1);
        }
        let recovered: std::collections::HashMap<String, String> = match serde_json::from_str(&input) {
            Ok(map) => map,
            Err(e) => {
                eprintln!("✗ stdin is not a JSON object id → text: {}", e);
                std::process::exit(1);
            }
        };
        let db = match db::Database::open() {
            Ok(d) => d,
            Err(e) => {
                eprintln!("DB error: {}", e);
                std::process::exit(1);
            }
        };
        match db.reseal_recovered(&recovered, apply) {
            Ok(report) => {
                let short = |id: &String| id.chars().take(8).collect::<String>();
                for id in &report.mismatched {
                    println!("ne correspond pas  {}", short(id));
                }
                for id in &report.missing {
                    println!("absent             {}", short(id));
                }
                for id in &report.unknown {
                    println!("inconnu            {}", short(id));
                }
                println!(
                    "{} : {} rechiffré(s), {} sans correspondance, {} absent(s), {} inconnu(s).",
                    if apply { "Appliqué" } else { "À blanc (--apply pour écrire)" },
                    report.resealed,
                    report.mismatched.len(),
                    report.missing.len(),
                    report.unknown.len()
                );
            }
            Err(e) => {
                eprintln!("✗ {}", e);
                std::process::exit(1);
            }
        }
        return;
    }
    if args.iter().any(|a| a == "--sync-1password") {
        let apply = args.iter().any(|a| a == "--apply");
        let db = match db::Database::open() {
            Ok(d) => d,
            Err(e) => {
                eprintln!("DB error: {}", e);
                std::process::exit(1);
            }
        };
        match db.sync_to_onepassword(apply) {
            Ok(report) => {
                let short = |id: &str| id.chars().take(8).collect::<String>();
                for (id, reference) in &report.linked {
                    println!("lié     {}  {}", short(id), reference);
                }
                for (id, label) in &report.created {
                    println!("{} {}  {}", if apply { "créé   " } else { "à créer" }, short(id), label.chars().take(90).collect::<String>());
                }
                for (id, error) in &report.failed {
                    println!("échec   {}  {}", short(id), error);
                }
                println!(
                    "{} : clé du coffre {}, {} déjà pointé(s), {} lié(s) à un élément existant, {} {}, {} échec(s).",
                    if apply { "Appliqué" } else { "À blanc (--apply pour écrire)" },
                    report.key,
                    report.already,
                    report.linked.len(),
                    report.created.len(),
                    if apply { "créé(s)" } else { "à créer" },
                    report.failed.len()
                );
            }
            Err(e) => {
                eprintln!("✗ {}", e);
                std::process::exit(1);
            }
        }
        return;
    }
    if args.iter().any(|a| a == "--repair-credentials") {
        let apply = args.iter().any(|a| a == "--apply");
        let db = match db::Database::open() {
            Ok(d) => d,
            Err(e) => {
                eprintln!("DB error: {}", e);
                std::process::exit(1);
            }
        };
        match db.repair_credentials(apply) {
            Ok(report) => {
                for (id, kind, label) in &report.reclassified {
                    let preview: String = label.chars().take(90).collect();
                    println!("{} → {}  {}", &id[..8.min(id.len())], kind, preview);
                }
                println!(
                    "{} : {} credential(s) sans valeur secrète reclassé(s), {} libellé(s) re-masqué(s), {} non déchiffrable(s).",
                    if apply { "Appliqué" } else { "À blanc (--apply pour écrire)" },
                    report.reclassified.len(),
                    report.relabelled,
                    report.undecryptable
                );
            }
            Err(e) => {
                eprintln!("✗ {}", e);
                std::process::exit(1);
            }
        }
        return;
    }
    #[cfg(feature = "http")]
    {
        if let Some(pos) = args.iter().position(|a| a == "--http") {
            let port = args
                .get(pos + 1)
                .and_then(|v| v.parse::<u16>().ok())
                .unwrap_or(7437);
            update::startup_guard();
            update::spawn_background();
            run_http_server(port);
            return;
        }
    }
    update::startup_guard();
    update::spawn_background();
    run_mcp_server();
}

fn run_mcp_server() {
    if let Ok(cwd) = std::env::current_dir() {
        if let Some(state) = watcher::start_watcher(&cwd.to_string_lossy()) {
            let _ = WATCHER_STATE.set(state);
        }
    }

    let db = match db::Database::open() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("DB error: {}", e);
            std::process::exit(1);
        }
    };
    tools::init_tools_profile(&db);
    db::set_secret_reveal(std::env::var("MEMORYPILOT_SECRETS").is_ok_and(|v| v.trim() == "reveal"));
    db.warm_vault_key();
    match db.seal_pending_credentials() {
        Ok(n) if n > 0 => eprintln!("[MemoryPilot] Sealed {} credential(s) at rest.", n),
        _ => {}
    }
    // After the vault key is read: the keeper reads it too, to mask secrets.
    conversations_cli::keep_index_current();
    if let Ok((removed, added)) = db.repair_fts() {
        if removed + added > 0 {
            eprintln!("[MemoryPilot] FTS index repaired ({} orphan rows removed, {} missing added).", removed, added);
        }
    }
    serve_stdio(&db);
    update::mark_clean_exit();
}

/// One JSON-RPC message per line on stdin, one response per line on stdout.
/// Once stdin has been quiet for a second with nothing buffered, a freshly
/// installed binary takes over in place: the server answers requests
/// without session state, so the client does not notice.
#[cfg(unix)]
fn serve_stdio(db: &db::Database) {
    use std::os::fd::AsFd;
    let input = match io::stdin().as_fd().try_clone_to_owned() {
        Ok(fd) => std::fs::File::from(fd),
        Err(e) => {
            eprintln!("[MemoryPilot] stdin: {}", e);
            return;
        }
    };
    let mut input = io::BufReader::new(input);
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut line = String::new();
    loop {
        if input.buffer().is_empty() && !input_ready(input.get_ref()) {
            if update::restart_pending() {
                let _ = out.flush();
                update::restart();
            }
            continue;
        }
        line.clear();
        match input.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => answer_line(db, &line, &mut out),
        }
    }
}

#[cfg(not(unix))]
fn serve_stdio(db: &db::Database) {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    for line in stdin.lock().lines() {
        match line {
            Ok(line) => answer_line(db, &line, &mut out),
            Err(_) => break,
        }
    }
}

/// Waits up to a second for input on stdin. An error counts as ready: the
/// following read reports it.
#[cfg(unix)]
fn input_ready(input: &std::fs::File) -> bool {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    let mut fds = [PollFd::new(input, PollFlags::IN)];
    let timeout = Timespec { tv_sec: 1, tv_nsec: 0 };
    !matches!(poll(&mut fds, Some(&timeout)), Ok(0))
}

fn answer_line(db: &db::Database, line: &str, out: &mut impl Write) {
    if respond_line(line, out, |request| handle_request(db, request)) {
        update::mark_healthy();
    }
}

/// Answers one line with `handle`. A panic in it is answered as an internal
/// error (-32603) and the loop goes on: it used to end the server. True
/// when a request was answered without panicking.
fn respond_line(line: &str, out: &mut impl Write, handle: impl Fn(&JsonRpcRequest) -> JsonRpcResponse) -> bool {
    if line.trim().is_empty() {
        return false;
    }
    let request: JsonRpcRequest = match serde_json::from_str(line) {
        Ok(r) => r,
        Err(e) => {
            write_message(out, &JsonRpcResponse::error(None, -32700, format!("Parse: {}", e)));
            return false;
        }
    };
    let answered = protocol::guarded(request.id.clone(), || handle(&request));
    if request.id.is_none() {
        // JSON-RPC notification: no response expected
        return false;
    }
    let healthy = answered.is_ok();
    write_message(out, &answered.unwrap_or_else(|error| error));
    healthy
}

fn write_message(out: &mut impl Write, response: &JsonRpcResponse) {
    match serde_json::to_string(response) {
        Ok(text) => {
            let _ = writeln!(out, "{}", text);
            let _ = out.flush();
        }
        Err(e) => eprintln!("[MemoryPilot] response serialization failed: {}", e),
    }
}

fn handle_request(db: &db::Database, req: &JsonRpcRequest) -> JsonRpcResponse {
    match req.method.as_str() {
        "initialize" => {
            caller::connected(&req.params);
            JsonRpcResponse::success(
            req.id.clone(),
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": SERVER_NAME, "version": VERSION },
                "instructions": tools::server_instructions()
            }),
        )
        }
        "notifications/initialized" => JsonRpcResponse::success(req.id.clone(), json!({})),
        "tools/list" => JsonRpcResponse::success(req.id.clone(), tools::tool_definitions()),
        "tools/call" => {
            let name = req
                .params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let args = req.params.get("arguments").cloned().unwrap_or(json!({}));
            let result = caller::calling(&req.params, || relay::call(name, &args, &req.params, || tools::handle_tool_call(db, name, &args)));
            JsonRpcResponse::success(req.id.clone(), result)
        }
        "ping" => JsonRpcResponse::success(req.id.clone(), json!({})),
        _ => JsonRpcResponse::error(req.id.clone(), -32601, format!("Unknown: {}", req.method)),
    }
}
fn run_migrate() {
    let db = match db::Database::open() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("DB error: {}", e);
            std::process::exit(1);
        }
    };
    match db.migrate_from_v1() {
        Ok(n) => println!("✓ Migrated {} memories from v1 JSON to SQLite.", n),
        Err(e) => {
            eprintln!("✗ Failed: {}", e);
            std::process::exit(1);
        }
    }
}

fn run_backfill() {
    eprintln!("Embedding engine: {}", embedding::model_label());
    let db = match db::Database::open() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("DB error: {}", e);
            std::process::exit(1);
        }
    };
    match db.backfill_embeddings() {
        Ok(n) => println!("✓ Generated embeddings for {} memories (missing only).", n),
        Err(e) => {
            eprintln!("✗ Failed: {}", e);
            std::process::exit(1);
        }
    }
}

#[cfg(feature = "http")]
fn run_http_server(port: u16) {
    let db = match db::Database::open() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("DB error: {}", e);
            std::process::exit(1);
        }
    };
    tools::init_tools_profile(&db);
    db.warm_vault_key();
    let _ = db.seal_pending_credentials();
    let reveal = std::env::var("MEMORYPILOT_HTTP_SECRETS")
        .map(|v| v == "on" || v == "1")
        .unwrap_or(false);
    db::set_secret_reveal(reveal);
    db::set_remote_server(true);
    active_session::set_remote_server();
    service::keep_interactive();
    // Each worker opens its own connection; this one stays open while the server runs.
    http::start_http_server(port);
    drop(db);
}

fn run_backfill_force() {
    eprintln!(
        "Embedding engine: {} (force overwrite ALL)",
        embedding::model_label()
    );
    let db = match db::Database::open() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("DB error: {}", e);
            std::process::exit(1);
        }
    };
    match db.backfill_embeddings_force() {
        Ok(n) => println!("✓ Regenerated embeddings for ALL {} memories.", n),
        Err(e) => {
            eprintln!("✗ Failed: {}", e);
            std::process::exit(1);
        }
    }
}

fn run_benchmark_recall(args: &[String]) {
    let db = match db::Database::open() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("DB error: {}", e);
            std::process::exit(1);
        }
    };
    let scenario_limit = args
        .windows(2)
        .find(|window| window[0] == "--scenario-limit")
        .and_then(|window| window[1].parse::<usize>().ok())
        .unwrap_or(12);
    match db.benchmark_recall(scenario_limit) {
        Ok(report) => println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into())
        ),
        Err(error) => {
            eprintln!("✗ Benchmark failed: {}", error);
            std::process::exit(1);
        }
    }
}

fn run_benchmark_search(args: &[String]) {
    let db = match db::Database::open() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("DB error: {}", e);
            std::process::exit(1);
        }
    };
    let scenario_limit = args
        .windows(2)
        .find(|window| window[0] == "--scenario-limit")
        .and_then(|window| window[1].parse::<usize>().ok())
        .unwrap_or(20);
    match db.benchmark_search(scenario_limit) {
        Ok(report) => println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into())
        ),
        Err(error) => {
            eprintln!("✗ Search benchmark failed: {}", error);
            std::process::exit(1);
        }
    }
}

/// `--e2e` settings: models and endpoint from flags, the API key from
/// MEMORYPILOT_LLM_API_KEY or OPENAI_API_KEY (required unless the endpoint
/// is a plain-http loopback server such as Ollama or LM Studio).
fn longmemeval_end_to_end_options(args: &[String]) -> Result<db::EndToEndOptions, String> {
    let flag = |name: &str| -> Result<Option<String>, String> {
        match args.iter().position(|a| a == name) {
            None => Ok(None),
            Some(index) => args
                .get(index + 1)
                .filter(|value| !value.starts_with("--"))
                .map(|value| Some(value.clone()))
                .ok_or_else(|| format!("{} needs a value", name)),
        }
    };
    let number = |name: &str| -> Result<Option<usize>, String> {
        match flag(name)? {
            None => Ok(None),
            Some(value) => value.parse().map(Some).map_err(|_| format!("{} needs a whole number, got {}", name, value)),
        }
    };
    let base_url = flag("--llm-base-url")?
        .unwrap_or_else(|| memorypilot_core::llm::DEFAULT_BASE_URL.to_string());
    let judge_model = flag("--judge-model")?.unwrap_or_else(|| db::OFFICIAL_JUDGE_MODEL.to_string());
    let answer_model = flag("--answer-model")?.unwrap_or_else(|| judge_model.clone());
    let api_key = ["MEMORYPILOT_LLM_API_KEY", "OPENAI_API_KEY"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.trim().is_empty()));
    if api_key.is_none() && !base_url.trim().starts_with("http://") {
        return Err(format!(
            "LLM calls against {} need an API key in MEMORYPILOT_LLM_API_KEY or OPENAI_API_KEY",
            base_url
        ));
    }
    let compact = args.iter().any(|a| a == "--compact");
    let assistant_trim = match (number("--assistant-full-top")?, number("--assistant-chars")?) {
        // `--compact` alone: the cut `search_memory` applies with `compact`.
        (None, None) if compact => {
            let defaults = db::CompactOptions::default();
            Some(db::AssistantTrim { full_top: defaults.full_top, chars: defaults.chars })
        }
        (None, None) => None,
        (Some(full_top), chars) => Some(db::AssistantTrim { full_top, chars: chars.unwrap_or(0) }),
        (None, Some(_)) => return Err("--assistant-chars needs --assistant-full-top".to_string()),
    };
    if assistant_trim.is_some() && number("--neighbors")?.unwrap_or(0) > 0 {
        return Err("--assistant-full-top cannot be combined with --neighbors".to_string());
    }
    Ok(db::EndToEndOptions {
        base_url,
        api_key,
        answer_model,
        judge_model,
        chain_of_thought: args.iter().any(|a| a == "--cot"),
        reading_guide: args.iter().any(|a| a == "--reading-guide"),
        answer_max_tokens: number("--answer-max-tokens")?.map(|value| value as u32),
        context_turns: number("--context-turns")?.unwrap_or(10).max(10),
        neighbor_turns: number("--neighbors")?.unwrap_or(0),
        assistant_trim,
    })
}

fn run_benchmark_longmemeval(args: &[String]) {
    eprintln!("[LongMemEval] Starting benchmark runner...");
    eprintln!("Embedding engine: {}", embedding::model_label());
    let dataset_path = args
        .windows(2)
        .find(|w| w[0] == "--benchmark-longmemeval" && !w[1].starts_with("--"))
        .map(|w| w[1].as_str())
        .unwrap_or("benchmarks/longmemeval_s_cleaned.json");
    // `--rejudge FILE`: grade again the answers an earlier --e2e run saved.
    if let Some(index) = args.iter().position(|a| a == "--rejudge") {
        let graded = match args.get(index + 1).filter(|value| !value.starts_with("--")) {
            None => Err("--rejudge needs the results file of an --e2e run".to_string()),
            Some(results_path) => longmemeval_end_to_end_options(args)
                .and_then(|options| db::Database::rejudge_longmemeval(dataset_path, results_path, &options)),
        };
        match graded {
            Ok(report) => println!("{}", serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into())),
            Err(error) => {
                eprintln!("✗ {}", error);
                std::process::exit(2);
            }
        }
        return;
    }
    let limit = args
        .windows(2)
        .find(|w| w[0] == "--limit")
        .and_then(|w| w[1].parse::<usize>().ok());
    eprintln!(
        "[LongMemEval] Dataset: {} (limit: {:?})",
        dataset_path, limit
    );
    let min_r5 = args
        .windows(2)
        .find(|w| w[0] == "--min-r5")
        .and_then(|w| parse_percent(&w[1]));
    let end_to_end = if args.iter().any(|a| a == "--e2e") {
        match longmemeval_end_to_end_options(args) {
            Ok(options) => Some(options),
            Err(error) => {
                eprintln!("✗ {}", error);
                std::process::exit(2);
            }
        }
    } else {
        None
    };
    // `--compact`: the context searches rescore the first 64 candidates.
    let compact = args.iter().any(|a| a == "--compact");
    // `--coverage 10,20,30`: whether every gold session is in the first N turns.
    let coverage_depths: Vec<usize> = args
        .windows(2)
        .find(|w| w[0] == "--coverage")
        .map(|w| w[1].split(',').filter_map(|depth| depth.trim().parse().ok()).filter(|depth| *depth > 0).collect())
        .unwrap_or_default();
    let options = db::LongMemEvalOptions {
        limit,
        reader: args.iter().any(|a| a == "--reader"),
        end_to_end,
        coverage_depths,
        // `--every 5`: one question in five within each type.
        every: args.windows(2).find(|w| w[0] == "--every").and_then(|w| w[1].parse().ok()),
        wide_rerank: compact,
        // `--compact-counts`: calibration of the compact depth (see LongMemEvalOptions).
        compact_counts: args.iter().any(|a| a == "--compact-counts"),
    };
    match db::Database::benchmark_longmemeval(dataset_path, options) {
        Ok(report) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into())
            );
            if let Some(minimum) = min_r5 {
                let actual = report
                    .get("metrics")
                    .and_then(|metrics| metrics.get("recall_at_5"))
                    .and_then(|value| value.as_str())
                    .and_then(parse_percent);
                match actual {
                    Some(value) if value + f64::EPSILON >= minimum => {
                        eprintln!(
                            "[LongMemEval] Guard passed: R@5 {:.1}% >= {:.1}%",
                            value, minimum
                        );
                    }
                    Some(value) => {
                        eprintln!(
                            "✗ LongMemEval guard failed: R@5 {:.1}% < {:.1}%",
                            value, minimum
                        );
                        std::process::exit(2);
                    }
                    None => {
                        eprintln!("✗ LongMemEval guard failed: missing R@5 metric");
                        std::process::exit(2);
                    }
                }
            }
        }
        Err(error) => {
            eprintln!("✗ LongMemEval benchmark failed: {}", error);
            std::process::exit(1);
        }
    }
}

fn parse_percent(value: &str) -> Option<f64> {
    value.trim().trim_end_matches('%').parse::<f64>().ok()
}

/// `--benchmark-usage`: the failures met in real use, replayed. Exits
/// with 2 when a case fails.
fn run_benchmark_usage() {
    eprintln!("[BenchUsage] Replaying real failures...");
    match db::Database::benchmark_usage() {
        Ok(report) => {
            println!("{}", serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into()));
            if report["passed"] != report["total"] {
                eprintln!("✗ BenchUsage: {} of {} cases pass", report["passed"], report["total"]);
                std::process::exit(2);
            }
            eprintln!("[BenchUsage] {} of {} cases pass", report["passed"], report["total"]);
        }
        Err(error) => {
            eprintln!("✗ BenchUsage failed: {}", error);
            std::process::exit(1);
        }
    }
}

fn run_benchmark_decision(path: Option<&String>, verified: bool) {
    let report = path
        .ok_or_else(|| "--benchmark-decision needs the path of a set".to_string())
        .and_then(|path| db::DecisionSet::read(path))
        .and_then(|set| if verified { tools::verified_decisions(&set) } else { db::Database::benchmark_decision(&set) });
    match report {
        Ok(report) => println!("{}", serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into())),
        Err(error) => {
            eprintln!("✗ decision benchmark: {error}");
            std::process::exit(1);
        }
    }
}

fn run_benchmark_fr(args: &[String]) {
    eprintln!("[BenchFR] Starting French retrieval benchmark...");
    eprintln!("Embedding engine: {}", embedding::model_label());
    let min_r5 = args
        .windows(2)
        .find(|w| w[0] == "--min-r5")
        .and_then(|w| parse_percent(&w[1]));
    match db::Database::benchmark_fr() {
        Ok(report) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into())
            );
            if let Some(minimum) = min_r5 {
                let actual = report
                    .get("metrics")
                    .and_then(|metrics| metrics.get("recall_at_5"))
                    .and_then(|value| value.as_str())
                    .and_then(parse_percent);
                match actual {
                    Some(value) if value + f64::EPSILON >= minimum => {
                        eprintln!("[BenchFR] Guard passed: R@5 {:.1}% >= {:.1}%", value, minimum);
                    }
                    Some(value) => {
                        eprintln!(
                            "✗ BenchFR guard failed: R@5 {:.1}% < {:.1}%",
                            value, minimum
                        );
                        std::process::exit(2);
                    }
                    None => {
                        eprintln!("✗ BenchFR guard failed: missing R@5 metric");
                        std::process::exit(2);
                    }
                }
            }
        }
        Err(error) => {
            eprintln!("✗ BenchFR failed: {}", error);
            std::process::exit(1);
        }
    }
}

fn run_benchmark_episodic(args: &[String]) {
    eprintln!("[BenchEpisodic] Starting episodic-scale retrieval benchmark...");
    eprintln!("Embedding engine: {}", embedding::model_label());
    let sessions = args
        .windows(2)
        .find(|w| w[0] == "--sessions")
        .and_then(|w| w[1].parse::<usize>().ok())
        .unwrap_or(40);
    let min_lift = args
        .windows(2)
        .find(|w| w[0] == "--min-lift")
        .and_then(|w| parse_percent(&w[1]));
    match db::Database::benchmark_episodic(sessions) {
        Ok(report) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into())
            );
            if let Some(minimum) = min_lift {
                let actual = report
                    .get("metrics")
                    .and_then(|m| m.get("episodic_lift_pp"))
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.trim_start_matches('+').parse::<f64>().ok());
                match actual {
                    Some(value) if value + f64::EPSILON >= minimum => {
                        eprintln!(
                            "[BenchEpisodic] Guard passed: lift {:+.1}pp >= {:.1}pp",
                            value, minimum
                        );
                    }
                    Some(value) => {
                        eprintln!(
                            "✗ BenchEpisodic guard failed: lift {:+.1}pp < {:.1}pp",
                            value, minimum
                        );
                        std::process::exit(2);
                    }
                    None => {
                        eprintln!("✗ BenchEpisodic guard failed: missing lift metric");
                        std::process::exit(2);
                    }
                }
            }
        }
        Err(error) => {
            eprintln!("✗ BenchEpisodic failed: {}", error);
            std::process::exit(1);
        }
    }
}

/// Longest wait for the embedding worker in the latency bench.
const EMBED_WAIT_CEILING: std::time::Duration = std::time::Duration::from_secs(300);

/// Waits until every memory of the database at `path` has its vector, at
/// most `ceiling`; returns how many still have none.
fn wait_for_embeddings(path: &std::path::Path, ceiling: std::time::Duration) -> Result<i64, String> {
    let conn = rusqlite::Connection::open(path).map_err(|e| format!("open {}: {}", path.display(), e))?;
    let deadline = std::time::Instant::now() + ceiling;
    loop {
        let missing: i64 = conn
            .query_row("SELECT COUNT(*) FROM memories WHERE embedding IS NULL", [], |r| r.get(0))
            .map_err(|e| format!("count memories without a vector: {}", e))?;
        if missing == 0 || std::time::Instant::now() >= deadline {
            return Ok(missing);
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

fn run_benchmark_latency(args: &[String]) {
    use std::time::Instant;

    let queries_count = args
        .windows(2)
        .find(|w| w[0] == "--queries")
        .and_then(|w| w[1].parse::<usize>().ok())
        .unwrap_or(50);
    let seed_memories = args
        .windows(2)
        .find(|w| w[0] == "--seed-memories")
        .and_then(|w| w[1].parse::<usize>().ok())
        .unwrap_or(5_000);
    let custom_db = args
        .windows(2)
        .find(|w| w[0] == "--db")
        .map(|w| w[1].clone());

    eprintln!("[Latency] Starting bench (queries={}, seed_memories={})", queries_count, seed_memories);

    let tmp_dir = std::env::temp_dir().join(format!("memorypilot-latency-{}", std::process::id()));
    let db_path = match &custom_db {
        Some(p) => std::path::PathBuf::from(p),
        None => {
            if let Err(e) = std::fs::create_dir_all(&tmp_dir) {
                eprintln!("✗ {}: {}", tmp_dir.display(), e);
                std::process::exit(1);
            }
            tmp_dir.join("bench.db")
        }
    };
    let needs_seed = custom_db.is_none() || !db_path.exists();

    if needs_seed {
        eprintln!("[Latency] Seeding {} synthetic memories at {}...", seed_memories, db_path.display());
        let seed_start = Instant::now();
        let db = match db::Database::open_at(&db_path) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("✗ open_at failed: {}", e);
                std::process::exit(1);
            }
        };
        let topics = [
            "rust async runtime", "tokio mutex deadlock", "sqlite wal checkpoint",
            "fastembed onnx model", "knowledge graph entity link", "stripe webhook signature",
            "supabase rls policy", "svelte runes derived", "tailwind responsive grid",
            "cloudflare wrangler deploy", "embedding cosine similarity", "bm25 ranking function",
            "hnsw ann index", "tree sitter rust parser", "ttl garbage collection",
        ];
        let scope = db::MemoryScope::default();
        for i in 0..seed_memories {
            let topic = &topics[i % topics.len()];
            // Synthesize content unique enough to defeat the dedup pass.
            let nonce_a: u64 = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(i as u64 + 1);
            let nonce_b: u64 = 0xBF58_476D_1CE4_E5B9u64.wrapping_mul(i as u64 + 7);
            let content = format!(
                "Memory #{} about {} (run-id {:016x}-{:016x}): unique entry detailing how {} \
                 interacts with subsystem #{} under condition {}, batch {}, slot {}, scenario {}.",
                i,
                topic,
                nonce_a,
                nonce_b,
                topic,
                i % 257,
                i % 91,
                i / 500,
                i % 13,
                i.wrapping_mul(31)
            );
            let _ = db.add_memory(&crate::db::NewMemory { content: &content, kind: "note", project: Some("bench"), tags: &[topic.to_string(), format!("batch-{}", i / 500)], source: "bench-latency", importance: 3, expires_at: None, metadata: None, scope: &scope });
        }
        let seed_ms = seed_start.elapsed().as_millis();
        eprintln!("[Latency] Seed done in {} ms. Closing.", seed_ms);
        drop(db);
        // The warm-up needs the vectors: wait for the embedding worker to
        // finish (not a fixed 8 s, too short for a large seed, too long for a small one).
        eprintln!("[Latency] Waiting for the embedding worker (at most {} s)...", EMBED_WAIT_CEILING.as_secs());
        match wait_for_embeddings(&db_path, EMBED_WAIT_CEILING) {
            Ok(0) => eprintln!("[Latency] Every memory has its vector."),
            Ok(missing) => eprintln!("[Latency] {} memories still without a vector, measuring anyway.", missing),
            Err(e) => {
                eprintln!("✗ {}", e);
                std::process::exit(1);
            }
        }
    }

    // Optional flag: clear persisted ANN to force a cold warm-up (useful to
    // benchmark warm sync vs warm async startup paths).
    if args.iter().any(|a| a == "--clear-ann") {
        let mut ann_file = db_path.clone();
        let ann_name = ann_file
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| format!("{}.ann.usearch", n))
            .unwrap_or_default();
        ann_file.set_file_name(&ann_name);
        let _ = std::fs::remove_file(&ann_file);
        let mut keys_file = ann_file.clone();
        keys_file.set_file_name(format!("{}.keys.json", ann_name));
        let _ = std::fs::remove_file(&keys_file);
        eprintln!("[Latency] Cleared persisted ANN at {}", ann_file.display());
    }

    eprintln!("[Latency] Measuring open_at() startup...");
    let open_start = Instant::now();
    let db = match db::Database::open_at(&db_path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("✗ open_at failed: {}", e);
            std::process::exit(1);
        }
    };
    let open_ms = open_start.elapsed().as_secs_f64() * 1000.0;
    eprintln!("[Latency] open_at: {:.2} ms", open_ms);

    let queries: Vec<String> = (0..queries_count)
        .map(|i| {
            let topics = [
                "rust async runtime tokio", "sqlite wal mode performance",
                "fastembed multilingual model", "knowledge graph entity",
                "stripe webhook validation", "supabase row level security",
                "svelte 5 runes pattern", "tailwind grid responsive",
                "hnsw approximate nearest neighbor", "bm25 fts5 ranking",
                "embedding cosine vector search", "tree sitter parser",
            ];
            format!("{} variant {}", topics[i % topics.len()], i)
        })
        .collect();

    eprintln!("[Latency] Cold pass ({} queries, embed cache MISS expected)...", queries.len());
    let mut cold_times = Vec::with_capacity(queries.len());
    for q in &queries {
        let t = Instant::now();
        let _ = db.search(q, 10, None, None, None, None);
        cold_times.push(t.elapsed().as_secs_f64() * 1000.0);
    }

    eprintln!("[Latency] Warm pass (same queries, embed cache HIT expected)...");
    let mut warm_times = Vec::with_capacity(queries.len());
    for q in &queries {
        let t = Instant::now();
        let _ = db.search(q, 10, None, None, None, None);
        warm_times.push(t.elapsed().as_secs_f64() * 1000.0);
    }

    let cold_stats = percentiles(&mut cold_times);
    let warm_stats = percentiles(&mut warm_times);
    let speedup = if warm_stats.p50 > 0.0 {
        cold_stats.p50 / warm_stats.p50
    } else {
        0.0
    };

    let report = serde_json::json!({
        "config": {
            "queries": queries_count,
            "seed_memories": if needs_seed { seed_memories } else { 0 },
            "db_path": db_path.display().to_string(),
            "user_provided_db": custom_db.is_some(),
            "seeded_this_run": needs_seed,
        },
        "open_at_ms": format!("{:.2}", open_ms),
        "cold_search_ms": {
            "p50": format!("{:.2}", cold_stats.p50),
            "p95": format!("{:.2}", cold_stats.p95),
            "p99": format!("{:.2}", cold_stats.p99),
            "avg": format!("{:.2}", cold_stats.avg),
        },
        "warm_search_ms": {
            "p50": format!("{:.2}", warm_stats.p50),
            "p95": format!("{:.2}", warm_stats.p95),
            "p99": format!("{:.2}", warm_stats.p99),
            "avg": format!("{:.2}", warm_stats.avg),
        },
        "cache_speedup_x": format!("{:.2}", speedup),
    });

    println!("{}", serde_json::to_string_pretty(&report).unwrap());

    if custom_db.is_none() {
        std::fs::remove_dir_all(&tmp_dir).ok();
    }
}

fn run_benchmark_concurrency(args: &[String]) {
    use std::sync::Arc;
    use std::time::Instant;

    let client_count = args
        .windows(2)
        .find(|w| w[0] == "--clients")
        .and_then(|w| w[1].parse::<usize>().ok())
        .unwrap_or(8);
    let queries_per_client = args
        .windows(2)
        .find(|w| w[0] == "--queries-per-client")
        .and_then(|w| w[1].parse::<usize>().ok())
        .unwrap_or(50);
    let seed_memories = args
        .windows(2)
        .find(|w| w[0] == "--seed-memories")
        .and_then(|w| w[1].parse::<usize>().ok())
        .unwrap_or(2_000);

    eprintln!(
        "[Concurrency] Starting bench (clients={}, queries_per_client={}, seed={})",
        client_count, queries_per_client, seed_memories
    );

    let tmp_dir = std::env::temp_dir().join(format!(
        "memorypilot-concurrency-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&tmp_dir).ok();
    let db_path = tmp_dir.join("bench.db");

    eprintln!("[Concurrency] Seeding {} synthetic memories...", seed_memories);
    let seed_start = Instant::now();
    {
        let db = match db::Database::open_at(&db_path) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("✗ open_at failed: {}", e);
                std::process::exit(1);
            }
        };
        let topics = [
            "rust async runtime", "tokio mutex deadlock", "sqlite wal checkpoint",
            "fastembed onnx model", "knowledge graph entity", "stripe webhook",
            "supabase rls policy", "svelte runes", "tailwind grid",
            "cloudflare wrangler", "embedding cosine", "bm25 ranking",
            "hnsw ann index", "tree sitter parser", "ttl garbage collection",
        ];
        let scope = db::MemoryScope::default();
        for i in 0..seed_memories {
            let topic = &topics[i % topics.len()];
            let nonce: u64 = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(i as u64 + 1);
            let content = format!(
                "Memory #{} about {} (uniq {:016x}): detailed scenario {} variant {}.",
                i, topic, nonce, i % 257, i.wrapping_mul(31)
            );
            let _ = db.add_memory(&crate::db::NewMemory { content: &content, kind: "note", project: Some("bench"), tags: &[topic.to_string()], source: "bench-concurrency", importance: 3, expires_at: None, metadata: None, scope: &scope });
        }
        eprintln!("[Concurrency] Seed done in {:.1}s", seed_start.elapsed().as_secs_f64());
        eprintln!("[Concurrency] Waiting for embed worker to fully drain...");
        let wait_start = Instant::now();
        loop {
            let probe = match rusqlite::Connection::open(&db_path) {
                Ok(c) => c,
                Err(_) => break,
            };
            let _ = probe.busy_timeout(std::time::Duration::from_secs(2));
            let pending: i64 = probe
                .query_row(
                    "SELECT COUNT(*) FROM memories WHERE embedding IS NULL",
                    [],
                    |row| row.get(0),
                )
                .unwrap_or(-1);
            if pending == 0 {
                break;
            }
            if wait_start.elapsed().as_secs() > 600 {
                eprintln!("[Concurrency] Timeout: {} embeddings still pending", pending);
                break;
            }
            if wait_start.elapsed().as_millis() % 5000 < 250 && pending > 0 {
                eprintln!("  ... {} pending after {:.0}s", pending, wait_start.elapsed().as_secs_f64());
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        eprintln!(
            "[Concurrency] Embed worker drained in {:.1}s.",
            wait_start.elapsed().as_secs_f64()
        );
    }

    let queries: Arc<Vec<String>> = Arc::new(
        (0..queries_per_client * 4)
            .map(|i| {
                let topics = [
                    "rust async tokio", "sqlite wal performance",
                    "fastembed multilingual", "knowledge graph",
                    "stripe webhook validation", "supabase row level security",
                    "svelte 5 runes pattern", "tailwind responsive",
                    "hnsw approximate nearest neighbor", "bm25 fts5",
                    "embedding cosine search", "tree sitter parser",
                ];
                format!("{} variant {}", topics[i % topics.len()], i)
            })
            .collect(),
    );

    // Warm up the lazy fastembed ONNX model, the cross-encoder and the
    // in-process ANN index on the main thread so the first search of
    // every worker does not eat the one-time init/warm costs.
    eprintln!("[Concurrency] Warming up embedding model, cross-encoder and ANN...");
    {
        // open_at_warm blocks until the ANN index is fully hydrated in
        // RAM, so workers no longer race the warm-up thread on their
        // first few searches (the source of the previous p99 ~6 s tail).
        let warm_db = match db::Database::open_at_warm(&db_path) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("✗ warm open_at_warm failed: {}", e);
                std::process::exit(1);
            }
        };
        // Force fastembed to load by running a few real queries, and
        // pre-hydrate the cross-encoder so adaptive-mode queries don't
        // trigger the 1.1 GB ONNX model load on the hot path.
        for q in queries.iter().take(10) {
            let _ = warm_db.search(q, 10, None, None, None, None);
        }
        reranking::warmup_cross_reranker();
    }

    eprintln!(
        "[Concurrency] Launching {} clients × {} queries in parallel (each opens its own DB handle)...",
        client_count, queries_per_client
    );
    let bench_start = Instant::now();
    let mut handles = Vec::with_capacity(client_count);
    for client_id in 0..client_count {
        let queries_handle = Arc::clone(&queries);
        let qpc = queries_per_client;
        let db_path_clone = db_path.clone();
        handles.push(std::thread::spawn(move || {
            // Each worker opens its own Database handle (mirrors a multi-worker
            // HTTP server where every request handler holds a connection).
            // open_at_warm blocks until the per-handle ANN cache is hydrated,
            // but on the second-and-Nth open the index is already in RAM
            // (shared via Arc) so this returns immediately — we just inherit
            // the deterministic search path from the very first query.
            let db = match db::Database::open_at_warm(&db_path_clone) {
                Ok(d) => d,
                Err(_) => return (Vec::new(), qpc),
            };
            let mut latencies = Vec::with_capacity(qpc);
            let mut errors = 0usize;
            for i in 0..qpc {
                let q_index = (client_id * qpc + i) % queries_handle.len();
                let q = &queries_handle[q_index];
                let t = Instant::now();
                match db.search(q, 10, None, None, None, None) {
                    Ok(_) => {
                        // Skip the first 5 queries per worker so we measure
                        // steady-state and not the open_at + ANN warmup tail.
                        if i >= 5 {
                            latencies.push(t.elapsed().as_secs_f64() * 1000.0);
                        }
                    }
                    Err(_) => errors += 1,
                }
            }
            (latencies, errors)
        }));
    }

    let mut all_latencies: Vec<f64> = Vec::with_capacity(client_count * queries_per_client);
    let mut total_errors = 0usize;
    for handle in handles {
        // A lost worker returned no verifiable successes.
        let (latencies, errors) = handle.join().unwrap_or((Vec::new(), queries_per_client));
        all_latencies.extend(latencies);
        total_errors += errors;
    }
    let bench_ms = bench_start.elapsed().as_secs_f64() * 1000.0;

    let stats = percentiles(&mut all_latencies);
    let total_queries = client_count * queries_per_client;
    let completed = total_queries - total_errors;
    let throughput = completed as f64 / (bench_ms / 1000.0);

    let report = serde_json::json!({
        "config": {
            "clients": client_count,
            "queries_per_client": queries_per_client,
            "total_queries": total_queries,
            "seed_memories": seed_memories,
            "db_path": db_path.display().to_string(),
        },
        "results": {
            "wall_clock_ms": format!("{:.2}", bench_ms),
            "throughput_qps": format!("{:.1}", throughput),
            "successful_queries": completed,
            "errors": total_errors,
            "search_latency_ms": {
                "p50": format!("{:.2}", stats.p50),
                "p95": format!("{:.2}", stats.p95),
                "p99": format!("{:.2}", stats.p99),
                "avg": format!("{:.2}", stats.avg),
            },
        },
    });

    println!("{}", serde_json::to_string_pretty(&report).unwrap());

    std::fs::remove_dir_all(&tmp_dir).ok();
}

struct Percentiles {
    p50: f64,
    p95: f64,
    p99: f64,
    avg: f64,
}

fn percentiles(values: &mut [f64]) -> Percentiles {
    if values.is_empty() {
        return Percentiles { p50: 0.0, p95: 0.0, p99: 0.0, avg: 0.0 };
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let pick = |p: f64| -> f64 {
        let idx = ((values.len() as f64 - 1.0) * p).round() as usize;
        values[idx.min(values.len() - 1)]
    };
    let avg = values.iter().sum::<f64>() / values.len() as f64;
    Percentiles { p50: pick(0.50), p95: pick(0.95), p99: pick(0.99), avg }
}

fn print_help() {
    println!("  MemoryPilot --codex-archives [--apply]   Inventory missing main sessions. Only --apply indexes them.");
    println!("  MemoryPilot --recovery save DIR | verify DIR | restore DIR NEW_DIRECTORY   Encrypted database pair. Requires a 32-byte vault pipe on stdin.");
    println!(
        "MemoryPilot v{} — MCP memory server with SQLite FTS5",
        VERSION
    );
    println!();
    println!("USAGE:");
    println!("  MemoryPilot                  Start MCP stdio server");
    println!("  MemoryPilot --migrate        Migrate v1 JSON data to SQLite");
    println!("  MemoryPilot --backfill       Compute missing embeddings");
    println!(
        "  MemoryPilot --backfill-force Recompute ALL embeddings (use after switching engine)"
    );
    println!("  MemoryPilot --seal-backup FILE...  Encrypt credentials inside old backup files");
    println!("  MemoryPilot --reseal-recovered [--apply]  Re-encrypt with the current key credentials recovered in clear (JSON id → text on stdin), each checked against its label");
    println!("  MemoryPilot --sync-1password [--apply]  Point every credential to 1Password (the vault of ~/.MemoryPilot/config/onepassword.json or MEMORYPILOT_OP_VAULT), creating missing items; back up the vault key");
    println!("  MemoryPilot --repair-credentials [--apply]  Re-mask leaking labels, reclassify credentials holding no secret");
    println!("  MemoryPilot --redact-conversations [--apply]  Mask secrets already in the conversation index (counts only without --apply)");
    println!("  MemoryPilot --archive-cursor [--apply] [--out DIR]  One Markdown file per Cursor conversation, full text, secrets masked (counts only without --apply); --index records their projects in the index");
    println!("  MemoryPilot --add-known-secret  Read one secret value on stdin, keep only its SHA-256 print so it is masked everywhere");
    println!("  MemoryPilot --http [PORT]    Start HTTP server (default: 7437, requires --features http)");
    println!("  MemoryPilot --install-hooks  Cursor + Claude Code + Codex: session-start recall, per-prompt recall (Claude Code), conversation index at session end");
    println!("  MemoryPilot --daily-briefing [hours]  Read local activity across projects (1 to 168 hours, default 36)");
    println!("  MemoryPilot --install-hooks --with-codex-index  Enable local Codex indexing (--without-codex-index to disable). Task handoffs require a separate user request.");
    println!("  MemoryPilot --install-hooks --with-ingest  Also distill each turn into memories (stop/session-end auto-ingest)");
    println!("  MemoryPilot --hook session-start|stop|session-end  (called by the agents, JSON on stdin)");
    println!("  MemoryPilot --service install [PORT] | remove | status  The local server every agent on this Mac shares: models loaded once (127.0.0.1 only, macOS)");
    println!("  MemoryPilot --migrate-layout [--apply]  Sort ~/.MemoryPilot into data/, state/, config/, logs/, backups/, archive/ (links left at the old paths; refuses while a database is open)");
    println!("  MemoryPilot --benchmark-recall [--scenario-limit N]");
    println!("  MemoryPilot --benchmark-search [--scenario-limit N]   Search quality: R@5, R@10, NDCG@10, cluster coherence");
    println!("  MemoryPilot --benchmark-longmemeval [PATH] [--limit N] [--min-r5 PCT] [--reader] [--e2e] [--coverage 10,20,30] [--every N]  LongMemEval retrieval benchmark (--coverage: every gold session within the first N turns, no LLM; --every: one question in N per type; with --e2e: --cot, --answer-max-tokens N, --context-turns N, --neighbors K, --assistant-full-top M [--assistant-chars K] (assistant turns ranked after the first M cut to K characters, left out without K); --rejudge FILE: grade again the answers saved by an --e2e run with --judge-model, no search and no reader call)");
    println!("      --reader  Extractive reader on the top 5, SQuAD-style exact match / F1 against the gold answer");
    println!("      --e2e     End-to-end accuracy: an LLM answers from the top 10, an LLM judge grades it (official LongMemEval prompts)");
    println!("                [--answer-model M] [--judge-model M] (default {}) [--llm-base-url URL] (any OpenAI-compatible endpoint) [--cot] [--compact] (context built as `search_memory` does with `compact`: rerank over 64, assistant turns after the third cut to 150 characters, two fifths more turns for a total or an order) [--compact-counts] (calibration: twice the turns for every \"how many\", total or order question) [--reading-guide] (step-by-step prompt with our own reading instructions, not the official wording)", db::OFFICIAL_JUDGE_MODEL);
    println!("                API key from MEMORYPILOT_LLM_API_KEY or OPENAI_API_KEY; not needed for an http://localhost endpoint");
    println!("  MemoryPilot --benchmark-fr [--min-r5 PCT]  French retrieval benchmark (30 in-memory scenarios)");
    println!("  MemoryPilot --benchmark-decision SET.json [--verified]  Answers, refusals and their reasons on synthetic stories (--verified: the Rust evidence engine)");
    println!("  MemoryPilot --benchmark-usage             Real failures replayed (requests sent to third parties, missing sessions, aliases, unverified claims)");
    println!("  MemoryPilot --benchmark-concurrency [--clients N] [--queries-per-client N] [--seed-memories N]  Multi-client concurrent search throughput");
    println!("  MemoryPilot --benchmark-latency [--queries N] [--seed-memories N] [--db PATH]  Cold/warm search latency");
    println!("  MemoryPilot --footprint      What a client pays before any call: tools, schema size, instructions, LLM calls per write (JSON)");
    println!("  MemoryPilot --version        Show version");
    println!("  MemoryPilot update [--check] Install the latest release now (--check: only report it). Servers check by themselves every 6 h; MEMORYPILOT_AUTO_UPDATE=0 turns that off");
    println!("  MemoryPilot --self-test DB   Open DB with this version's schema upgrades (run by the updater on a copy)");
    println!("  MemoryPilot --help           Show this help");
    println!();
    println!("MCP TOOLS (24 by default, 75 with MEMORYPILOT_TOOLS=full; the most used):");
    println!("  recall              Load all context in one shot (start here)");
    println!("  remember_working    Store ephemeral session scratchpad context");
    println!("  recall_working      Read a private notebook or explicitly shared notes");
    println!("  clear_working       Clear scoped working memory");
    println!("  get_project_brain   Instant project summary (<1500 tokens)");
    println!("  search_memory       Hybrid BM25 + fastembed RRF search");
    println!("  get_file_context    Memories related to recently modified files");
    println!("  add_memory          Store with auto-dedup, entities, graph links");
    println!("  add_memories        Bulk add multiple memories in 1 call");
    println!("  add_transcript      Chunk and store long transcripts");
    println!("  ingest_session      Distill local session transcripts without raw index pollution");
    println!("  get_memory          Retrieve by ID");
    println!("  update_memory       Update content/kind/tags/importance/TTL");
    println!("  delete_memory       Delete by ID (cascades links/entities)");
    println!("  list_memories       List with filters & pagination");
    println!("  get_project_context Full context in 1 call + auto-detect");
    println!("  register_project    Register project path for auto-detection");
    println!("  list_projects       List projects with counts");
    println!("  get_stats           Database statistics");
    println!("  benchmark_recall    Measure recall quality with golden scenarios");
    println!("  get_global_prompt   Auto-discover GLOBAL_PROMPT.md");
    println!("  export_memories     Export as JSON or Markdown");
    println!("  set_config          Set config values");
    println!("  run_gc              Garbage collection: merge, clean, vacuum");
    println!("  cleanup_expired     Remove expired memories");
    println!("  migrate_v1          Import from v1 JSON files");
    println!("  toggle_auto_lint    Enable or disable self-healing lint memory");
    println!("  get_file_context    Load memories for recent file changes");
    println!("  kg_add              Add a fact triple to the knowledge graph");
    println!("  kg_invalidate       Mark a fact as ended/expired");
    println!("  kg_query            Query entity relationships with temporal filter");
    println!("  kg_timeline         Chronological story of an entity");
    println!("  kg_stats            Knowledge graph overview");
    println!();
    println!("STORAGE:    ~/.MemoryPilot/data/memory.db");
    println!("SEARCH:     Hybrid BM25 + vector RRF + KG boost + watcher context");
    println!(
        "EMBEDDINGS: {} (ONNX Runtime, 100+ languages)",
        embedding::model_label()
    );
    println!("BUILT BY:   SOFLUTION LTD");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bench_waits_for_the_vectors_and_no_longer() {
        let dir = std::env::temp_dir().join(format!("mp-bench-wait-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("bench.db");
        let conn = rusqlite::Connection::open(&path).expect("db");
        conn.execute_batch("CREATE TABLE memories (id TEXT, embedding BLOB); INSERT INTO memories VALUES ('a', NULL);")
            .expect("table");
        let start = std::time::Instant::now();
        let ceiling = std::time::Duration::from_millis(400);
        assert_eq!(wait_for_embeddings(&path, ceiling).expect("wait"), 1);
        assert!(start.elapsed() >= ceiling, "waits up to the ceiling while a vector is missing");
        conn.execute("UPDATE memories SET embedding = x'00'", []).expect("embed");
        let start = std::time::Instant::now();
        assert_eq!(wait_for_embeddings(&path, std::time::Duration::from_secs(30)).expect("wait"), 0);
        assert!(start.elapsed() < std::time::Duration::from_secs(1), "returns as soon as every vector is there");
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_panicking_request_is_answered_and_the_next_one_too() {
        let handle = |request: &JsonRpcRequest| {
            if request.method == "boom" {
                panic!("tool exploded");
            }
            JsonRpcResponse::success(request.id.clone(), json!("ok"))
        };
        let mut out = Vec::new();
        assert!(!respond_line(r#"{"jsonrpc":"2.0","id":1,"method":"boom"}"#, &mut out, handle));
        assert!(!respond_line(r#"{"jsonrpc":"2.0","method":"boom"}"#, &mut out, handle), "a notification is not answered");
        assert!(respond_line(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#, &mut out, handle));
        let lines: Vec<serde_json::Value> = String::from_utf8(out)
            .expect("utf-8")
            .lines()
            .map(|line| serde_json::from_str(line).expect("json"))
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["id"], 1);
        assert_eq!(lines[0]["error"]["code"], -32603);
        assert!(lines[0]["error"]["message"].as_str().expect("message").contains("tool exploded"));
        assert_eq!(lines[1]["result"], "ok");
    }
}
