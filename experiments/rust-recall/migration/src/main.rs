//! Offline source adapter, never linked by the native MCP.
use chacha20poly1305::aead::{rand_core::RngCore, OsRng};
use memorypilot_transfer::{Cell, Result, Row, Transfer};
use rusqlite::{
    backup::{Backup, StepResult},
    types::ValueRef,
    Connection, OpenFlags,
};
use std::{fs::OpenOptions, path::Path};
use zeroize::Zeroizing;
fn pin(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA temp_store=MEMORY; PRAGMA trusted_schema=OFF; BEGIN; SELECT count(*) FROM sqlite_schema;")?;
    Ok(db)
}
fn copy(db: Connection) -> Result<Connection> {
    let mut clone = Connection::open_in_memory()?;
    clone.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA trusted_schema=OFF;")?;
    if !matches!(Backup::new(&db, &mut clone)?.step(-1)?, StepResult::Done) {
        return Err("Incomplete backup".into());
    }
    drop(db);
    if clone.query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0))? != "ok"
        || clone.prepare("PRAGMA foreign_key_check")?.exists([])?
    {
        return Err("Source integrity check failed".into());
    }
    Ok(clone)
}
fn typed(row: &rusqlite::Row<'_>) -> Result<Row> {
    (0..row.as_ref().column_count())
        .map(|i| {
            Ok(match row.get_ref(i)? {
                ValueRef::Null => Cell::Null,
                ValueRef::Integer(n) => Cell::Int(n),
                ValueRef::Real(v) => Cell::RealBits(v.to_bits()),
                ValueRef::Text(s) => Cell::Text(s.to_owned()),
                ValueRef::Blob(b) => Cell::Blob(b.to_owned()),
            })
        })
        .collect()
}
fn query(db: &Connection, table: &str) -> Result<String> {
    if table.is_empty()
        || !table
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        return Err("Invalid source schema".into());
    }
    let without_rowid: bool = db.query_row(
        "SELECT wr FROM pragma_table_list WHERE schema='main' AND name=? AND type='table'",
        [table],
        |row| row.get(0),
    )?;
    let projection = if without_rowid {
        "*"
    } else {
        if db.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_xinfo(?) WHERE lower(name) IN ('_rowid_','__mp_rowid'))",[table],|row|row.get::<_,bool>(0))? {
            return Err("Reserved row identifier collision".into())
        }
        "_rowid_ AS __mp_rowid, *"
    };
    Ok(format!("SELECT {projection} FROM \"{table}\" NOT INDEXED"))
}
fn run() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() != 2 {
        return Err("Expected source directory and private test directory".into());
    }
    let root = Path::new(&args[0]);
    let first = pin(&root.join("memory.db"))?;
    let second = pin(&root.join("conversations.db"))?;
    let snapshots = [copy(first)?, copy(second)?];
    let mut key = Zeroizing::new([0u8; 32]);
    OsRng
        .try_fill_bytes(&mut *key)
        .map_err(|_| "Entropy unavailable")?;
    let path = Path::new(&args[1]).join(format!("rehearsal-{}.redb", std::process::id()));
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    // No persistent export. The file vanishes on close, even after an error.
    std::fs::remove_file(&path)?;
    let store = Transfer::from_file(file.try_clone()?, &key)?;
    let mut entries = Vec::new();
    let mut next = 1;
    for (index, db) in snapshots.iter().enumerate() {
        let mut tables=db.prepare("SELECT name FROM pragma_table_list WHERE schema='main' AND type='table' AND name NOT IN ('sqlite_schema','sqlite_stat1','sqlite_stat4') ORDER BY name")?;
        for name in tables.query_map([], |row| row.get::<_, String>(0))? {
            let name = name?;
            let mut statement = db.prepare(&query(db, &name)?)?;
            let fields = statement.column_names().map(String::from).collect();
            let mut cursor = statement.query([])?;
            let rows = std::iter::from_fn(|| match cursor.next() {
                Ok(Some(row)) => Some(typed(row)),
                Ok(None) => None,
                Err(e) => Some(Err(e.into())),
            });
            let entry = store.append(next, format!("{index}.{name}"), fields, rows)?;
            next += entry.chunks;
            entries.push(entry);
        }
    }
    store.seal(&entries)?;
    drop(store);
    let bytes = file.metadata()?.len();
    let store = Transfer::from_file(file.try_clone()?, &key)?;
    let reopened = store.manifest()?;
    if reopened != entries {
        return Err("Manifest mismatch".into());
    }
    let mut counts = serde_json::json!({});
    for entry in reopened {
        let (index, table) = entry.name.split_once('.').ok_or("Missing namespace")?;
        let db = &snapshots[index.parse::<usize>()?];
        let mut statement = db.prepare(&query(db, table)?)?;
        let mut rows = statement.query([])?;
        store.visit(&entry, |row| {
            if typed(rows.next()?.ok_or("Unexpected record")?)? != *row {
                return Err("Source mismatch".into());
            }
            Ok(())
        })?;
        if rows.next()?.is_some() {
            return Err("Missing record".into());
        }
        counts[entry.name] = serde_json::json!(entry.rows);
    }
    #[cfg(all(feature = "verified-search", target_os = "macos"))]
    if std::env::var_os("MP_PREPARE_STARTUP_COPY").is_some() {
        use memorypilot_transfer::vault::{personal, Vault};
        let folder = Path::new(&args[1]);
        let label = folder
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or("Missing rehearsal label")?;
        if !label.starts_with("mp-trial-")
            || !label
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        {
            return Err("Invalid rehearsal label".into());
        }
        let mut vault = Vault::provision(store, label)?;
        vault.set_full_default(true)?;
        let dest = options.open(folder.join("trial.redb"))?;
        let active = personal::provision_copy(dest.try_clone()?, label)?;
        let checkpoint = vault.rekey_into(active, &dest)?;
        use std::io::Write;
        let mut stamp = options.open(folder.join("trial.head"))?;
        stamp.write_all(&checkpoint)?;
        stamp.sync_all()?;
        println!(
            "{}",
            serde_json::json!({"memories":counts["0.memories"],"conversations":counts["1.conversations"]})
        );
        return Ok(());
    }
    let mut lookups = serde_json::json!({});
    for (name, field) in [
        ("0.memories", "id"),
        ("0.memory_revisions", "memory_id"),
        ("0.memory_links", "source_id"),
        ("0.memory_links", "target_id"),
        ("0.notebook_versions", "id"),
        ("1.conversations", "id"),
        ("1.segments", "conversation_id"),
    ] {
        let (index, table) = name.split_once('.').ok_or("Missing namespace")?;
        let db = &snapshots[index.parse::<usize>()?];
        let index = store.lookup(name, field)?;
        let mut statement = db.prepare(&format!("{} WHERE {field} = ?1", query(db, table)?))?;
        let mut checked = 0;
        for key in index.keys().take(3) {
            let mut rows = statement.query([std::str::from_utf8(key)?])?;
            checked += index.visit_key(key, |row| {
                if typed(rows.next()?.ok_or("Extra lookup record")?)? != *row {
                    return Err("Lookup mismatch".into());
                }
                Ok(())
            })?;
            if rows.next()?.is_some() {
                return Err("Incomplete lookup".into());
            }
        }
        lookups[format!("{name}.{field}")] =
            serde_json::json!({"keys":index.keys().count(),"checked_rows":checked});
    }
    let [memories, conversations] = snapshots;
    let thread_count =
        conversations.query_row("SELECT COUNT(*) FROM conversations", [], |row| {
            row.get::<_, i64>(0)
        })?;
    let mut sample = Vec::new();
    {
        let mut statement=conversations.prepare("SELECT conversation_id,id FROM segments WHERE role!='title' ORDER BY conversation_id,coalesce(at,''),id LIMIT 20")?;
        for entry in statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })? {
            sample.push(entry?)
        }
    }
    drop(conversations);
    let backup_path = Path::new(&args[1]).join(format!("backup-{}.redb", std::process::id()));
    let backup = options.open(&backup_path)?;
    std::fs::remove_file(backup_path)?;
    let access = verify_access(
        store,
        file,
        &key,
        &memories,
        backup,
        thread_count.try_into()?,
        &sample,
    )?;
    println!(
        "{}",
        serde_json::json!({"personal_check":cfg!(all(feature="verified-search",target_os="macos")) && std::env::var_os("MP_REHEARSE_PERSONAL").is_some(),"access":access,"lookups":lookups,"verified":counts,"encrypted_bytes":bytes})
    );
    Ok(())
}
fn main() {
    if let Err(e) = run() {
        if let Some(sql) = e.downcast_ref::<rusqlite::Error>() {
            eprintln!("Source error: {:?}", sql.sqlite_error_code());
        } else {
            eprintln!("Transfer failed: {e}");
        }
        std::process::exit(1)
    }
}

fn verify_access(
    store: Transfer,
    file: std::fs::File,
    key: &[u8; 32],
    db: &Connection,
    backup: std::fs::File,
    thread_count: usize,
    sample: &[(String, i64)],
) -> Result<serde_json::Value> {
    use memorypilot_transfer::vault::{Change, Scope, Vault};
    use std::collections::{BTreeMap, BTreeSet};
    let mut expected = BTreeMap::<Scope, BTreeSet<String>>::new();
    for table in ["memories", "memories_archive"] {
        let mut stmt=db.prepare(&format!("SELECT project,id FROM {table} WHERE lower(trim(kind)) NOT IN ('secret','credential') AND (expires_at IS NULL OR julianday(expires_at)>julianday('now')) AND trim(content) NOT LIKE '🔒%'"))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let project = row
                .get::<_, Option<String>>(0)?
                .map_or(Scope::Global, Scope::Project);
            expected.entry(project).or_default().insert(row.get(1)?);
        }
    }
    let mut vault = Vault::provision(store, "owner")?;
    let reader_key = vault.connect("reader")?;
    let writer_key = vault.connect("writer")?;
    let summary_key = vault.connect("summary")?;
    if vault.session("owner", "unknown", &reader_key).is_ok() {
        return Err("Unregistered app accepted".into());
    }
    let mut checked = 0;
    let mut revisions = 0;
    let mut visible_links = 0;
    for (project, ids) in &expected {
        vault.grant("reader", project.clone(), Some(false))?;
        vault.grant("summary", project.clone(), Some(false))?;
        if vault.session("owner", "summary", &reader_key).is_ok() {
            return Err("App impersonation accepted".into());
        }
        if vault.session("stranger", "reader", &reader_key).is_ok() {
            return Err("Wrong user accepted".into());
        }
        {
            let session = vault.session("owner", "reader", &reader_key)?;
            let visible = session
                .list(false)
                .chain(session.list(true))
                .map(|m| m.id.clone())
                .collect::<BTreeSet<_>>();
            if &visible != ids {
                return Err("Access mismatch".into());
            }
            for m in session.list(false) {
                revisions += session.revisions(&m.id).ok_or("Missing revisions")?.len();
                visible_links += session.related(&m.id).len();
                if session
                    .related(&m.id)
                    .iter()
                    .any(|other| !ids.contains(&other.id) || other.archived)
                {
                    return Err("Out-of-scope relationship".into());
                }
            }
            checked += ids.len();
        }
        vault.grant("reader", project.clone(), None)?;
        if vault.session("owner", "reader", &reader_key).is_ok() {
            return Err("Revocation failed".into());
        }
    }
    vault.set_full_default(true)?;
    let full_key = vault.connect("all-projects")?;
    if vault.session("owner", "reader", &reader_key).is_ok() {
        return Err("Default bypassed revocation".into());
    }
    let full = vault.session("owner", "all-projects", &full_key)?;
    let visible = full
        .list(false)
        .chain(full.list(true))
        .map(|m| &m.id)
        .collect::<BTreeSet<_>>();
    if visible != expected.values().flatten().collect::<BTreeSet<_>>() {
        return Err("Full access mismatch".into());
    }
    let scope = Scope::Project("rehearsal-private".into());
    if expected.contains_key(&scope) {
        return Err("Test scope collision".into());
    }
    vault.grant("writer", scope.clone(), Some(true))?;
    let (id, note_id) = {
        let mut session = vault.session("owner", "writer", &writer_key)?;
        let id = session.add(scope, "note", "first")?;
        session.change(&id, 1, Change::Replace("second"))?;
        session.change(&id, 2, Change::Archive)?;
        let note=session.notes(&serde_json::json!({"action":"create","project":"rehearsal-private","title":"Sample","body":"local only"}))?;
        (id, note["id"].clone())
    };
    let request = serde_json::json!({"action":"read","id":note_id});
    drop(vault);
    let mut vault = Vault::open(Transfer::from_file(file.try_clone()?, key)?, "owner")?;
    {
        let mut summary = vault.session("owner", "summary", &summary_key)?;
        if summary.notes(&request).is_ok()
            || summary.get(&id).is_some()
            || summary.list(false).count() + summary.list(true).count() != checked
        {
            return Err("Summary scope mismatch".into());
        }
    }
    vault
        .session("owner", "writer", &writer_key)?
        .change(&id, 3, Change::Restore)?;
    drop(vault);
    let mut vault = Vault::open(Transfer::from_file(file, key)?, "owner")?;
    let mut full = vault.session("owner", "all-projects", &full_key)?;
    if full.get(&id).is_none() || full.notes(&request)?["body"] != "local only" {
        return Err("Full access failed after reopening".into());
    }
    full.change(&id, 4, Change::Replace("confirmed"))?;
    #[cfg(feature = "verified-search")]
    let searches = probe_search(&mut vault, &full_key, &writer_key)?;
    #[cfg(not(feature = "verified-search"))]
    let searches = serde_json::Value::Null;
    let mut writer = vault.session("owner", "writer", &writer_key)?;
    if writer.notes(&request)?["body"] != "local only"
        || writer.list(false).count() != 1
        || writer
            .get(&id)
            .is_none_or(|m| m.archived || m.content != "confirmed")
        || writer.revisions(&id).map(|visible| visible.len()) != Some(5)
    {
        return Err("Recovery mismatch".into());
    }
    if !writer.conversation_ids()?.is_empty() {
        return Err("Conversation scope mismatch".into());
    }
    #[cfg(all(feature = "verified-search", target_os = "macos"))]
    if std::env::var_os("MP_REHEARSE_PERSONAL").is_some() {
        use memorypilot_transfer::vault::personal;
        use std::os::unix::fs::OpenOptionsExt;
        let anonymous = |tag: &str| -> Result<std::fs::File> {
            let path = std::env::temp_dir().join(format!("mp-check-{}-{tag}", OsRng.next_u64()));
            let file = OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .mode(0o600)
                .open(&path)?;
            std::fs::remove_file(path)?;
            Ok(file)
        };
        let target = anonymous("daily")?;
        let rotated = personal::save_version(&vault, &target)?;
        let copy = personal::recover_version(target, "owner", rotated)?;
        let live = anonymous("active")?;
        let active = personal::provision_copy(live.try_clone()?, "owner")?;
        let active_head = copy.rekey_into(active, &live)?;
        drop(copy);
        let mut reopened = personal::reopen(live.try_clone()?, "owner", active_head)?;
        let identity = reopened.session("owner", "all-projects", &full_key)?;
        if identity.get(&id).is_none_or(|m| m.content != "confirmed")
            || identity.conversation_ids()?.len() != thread_count
        {
            return Err("Personal recovery mismatch".into());
        }
        let host = std::sync::Arc::new(std::sync::Mutex::new(reopened));
        personal::attach(&host)?;
        let mut live_peer =
            memorypilot_transfer::vault::mcp::Peer::new("owner", "writer", writer_key);
        let mut guard = host.lock().map_err(|_| "Host lock")?;
        live_peer.call(
            &mut guard,
            None,
            "update_memory",
            &serde_json::json!({"id":id,"content":"isolated edit"}),
        )?;
        if live_peer
            .call(
                &mut guard,
                None,
                "delete_memory",
                &serde_json::json!({"id":id,"archive":false}),
            )
            .is_ok()
        {
            return Err("Purge was permitted".into());
        }
        let edited_head = guard.checkpoint();
        drop(guard);
        drop(host);
        let mut resumed = personal::reopen(live, "owner", edited_head)?;
        let identity = resumed.session("owner", "all-projects", &full_key)?;
        if identity
            .get(&id)
            .is_none_or(|m| m.content != "isolated edit" || m.archived)
            || identity.revisions(&id).map(|items| items.len()) != Some(6)
            || identity.conversation_ids()?.len() != thread_count
        {
            return Err("Personal edit lost after reopening".into());
        }
    }
    let checkpoint = vault.backup(&backup)?;
    drop(vault);
    let mut recovered = Vault::restore(Transfer::from_file(backup, key)?, "owner", checkpoint)?;
    let full = recovered.session("owner", "all-projects", &full_key)?;
    if full.get(&id).is_none_or(|m| m.content != "confirmed")
        || full.conversation_ids()?.len() != thread_count
    {
        return Err("Recovery mismatch".into());
    }
    let mut pages = std::collections::BTreeMap::new();
    for (thread, message) in sample {
        let offset = pages.entry(thread).or_insert(0);
        let page = full.read_conversation(thread, None, None, *offset, 1)?;
        if page
            .messages
            .first()
            .is_none_or(|row| row["message_id"] != *message)
        {
            return Err("Conversation order mismatch".into());
        }
        *offset += 1;
    }
    let report = recovered.daily_briefing(24)?;
    let groups = report["projects"]
        .as_object()
        .ok_or("Briefing missing")?
        .len();
    #[cfg(feature = "verified-search")]
    let native_tools = {
        use memorypilot_transfer::vault::mcp::Peer;
        use serde_json::{json, Value};
        let mut peer = Peer::new("owner", "all-projects", full_key);
        let shared = std::sync::Mutex::new(recovered);
        let request = |seq: usize, name: &str, args: Value| json!({"jsonrpc":"2.0","id":seq,"method":"tools/call","params":{"name":name,"arguments":args}});
        let calls = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            request(3, "delete_memory", json!({"id":id,"archive":false})),
            request(4, "protection_status", json!({})),
            request(5, "get_memory", json!({"id":id})),
        ];
        let input = calls
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let mut output = Vec::new();
        peer.serve(&shared, None, input.as_bytes(), &mut output)?;
        let replies = std::str::from_utf8(&output)?
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let read = |index: usize| -> Result<Value> {
            Ok(serde_json::from_str(
                replies[index]["result"]["content"][0]["text"]
                    .as_str()
                    .ok_or("Missing MCP response")?,
            )?)
        };
        if replies.len() != calls.len()
            || replies[2]["result"]["isError"] != true
            || read(3)? != json!({"reversible":true,"permanent_deletion":false})
            || read(4)?["content"] != "confirmed"
        {
            return Err("Restored MCP protection mismatch".into());
        }
        let mut guard = shared.lock().map_err(|_| "Vault lock")?;
        guard.bind_v1(
            memorypilot_transfer::vault::Scope::Global,
            br#"{"memories":[{"content":"synthetic legacy import for rehearsal"}]}"#,
        )?;
        let mut invoke = |name: &str, args: Value| peer.call(&mut guard, None, name, &args);
        let project = format!("rehearsal-{}", OsRng.next_u64());
        invoke(
            "register_project",
            json!({"name":project,"path":format!("/{}",project)}),
        )?;
        let batch = invoke(
            "add_memories",
            json!({"memories":[{"content":"first rehearsal decision","project":project,"kind":"decision"},{"content":"second rehearsal record","project":project}]}),
        )?;
        if batch["results"].as_array().map(Vec::len) != Some(2) {
            return Err("Restored batch mismatch".into());
        }
        invoke(
            "remember_working",
            json!({"project":project,"content":"temporary rehearsal note"}),
        )?;
        invoke("recall", json!({"project":project,"compact":true}))?;
        let handoff = json!({"project":project,"task":"review","note":{"goal":"verify","next":"read"},"expected_revision":0});
        invoke("task_handoff", handoff.clone())?;
        if invoke("task_handoff", handoff).is_ok() {
            return Err("Stale revision accepted".into());
        }
        let args = json!({"tool":"gemini","conversation_id":project,"project":project,"messages":[{"id":"one","role":"human","text":"remember this private decision forever"}]});
        for count in [1, 0] {
            if invoke("ingest_conversation", args.clone())?["new_messages"] != count {
                return Err("Duplicate import".into());
            }
        }
        if invoke(
            "search_in_conversation",
            json!({"conversation_id":format!("gemini:{project}"),"query":"decison"}),
        )?["matches"][0]["role"]
            != "user"
        {
            return Err("Restored conversation mismatch".into());
        }
        invoke("get_memory_health", json!({}))?;
        invoke("compact_memories", json!({"preview":true}))?;
        invoke("cleanup_expired", json!({}))?;
        for count in [1, 0] {
            if invoke("memory_admin", json!({"action":"migrate_v1"}))?["imported"] != count {
                return Err("Legacy rehearsal failed".into());
            }
        }
        let episodes = invoke("list_episodes", json!({}))?;
        if let Some(first) = episodes["episodes"][0]["id"].as_str() {
            let detail = invoke("get_episode", json!({"id":first}))?;
            if detail["memories"].as_array().is_none_or(Vec::is_empty) {
                return Err("Missing sources".into());
            }
        }
        invoke(
            "recall_episode",
            json!({"query":"rehearsal","drill_down":true}),
        )?;
        invoke("pending_external", json!({}))?;
        let renamed = format!("{project}-renamed");
        let dest = format!("{project}-merged");
        invoke(
            "rename_project",
            json!({"old_name":project,"new_name":renamed}),
        )?;
        invoke(
            "register_project",
            json!({"name":dest,"path":format!("/{dest}")}),
        )?;
        if invoke("merge_projects", json!({"source":renamed,"target":dest}))?["memories"] != 2 {
            return Err("Restored merge mismatch".into());
        }
        if invoke(
            "search_in_conversation",
            json!({"conversation_id":format!("gemini:{project}"),"query":"decision"}),
        )?["matches"][0]["role"]
            != "user"
        {
            return Err("Lost conversation".into());
        }
        guard.bind_linter("all-projects", &dest)?;
        peer.call(
            &mut guard,
            None,
            "toggle_auto_lint",
            &json!({"enabled":true}),
        )?;
        guard.bind_approval(|_, _, _| true);
        peer.call(
            &mut guard,
            None,
            "change_protection",
            &json!({"rule":"replace","mode":"allow"}),
        )?;
        if peer
            .call(
                &mut guard,
                None,
                "change_protection",
                &json!({"rule":"purge","mode":"allow"}),
            )
            .is_ok()
        {
            return Err("Unsafe policy".into());
        }
        guard.bind_credential("all-projects",memorypilot_transfer::vault::Scope::Project(dest),"fixture",&json!({"item_id":"fixture","account_id":"acct","vault_id":"test","title":"Example"}),|title|Ok(json!({"items":[{"id":"fixture","title":title,"account_id":"acct","vault_id":"test","archived":false,"deleted":false,"has_password":true}]})))?;
        if peer.call(
            &mut guard,
            None,
            "reveal_secret",
            &json!({"id":"fixture","reason":"verify binding"}),
        )?["arguments"]["item_id"]
            != "fixture"
        {
            return Err("Credential binding mismatch".into());
        }
        replies[1]["result"]["tools"]
            .as_array()
            .ok_or("Missing MCP inventory")?
            .iter()
            .map(|tool| tool["name"].clone())
            .collect::<Vec<_>>()
    };
    #[cfg(not(feature = "verified-search"))]
    let native_tools = Vec::<String>::new();
    Ok(
        serde_json::json!({"native_tools":native_tools,"restored":true,"conversations":thread_count,"pages":sample.len(),"briefing_groups":groups,"searches":searches,"scopes":expected.len(),"records":checked,"reopens":2,"versions":revisions,"links":visible_links,"full_access_verified":true}),
    )
}

#[cfg(feature = "verified-search")]
fn probe_search(
    vault: &mut memorypilot_transfer::vault::Vault,
    full: &memorypilot_transfer::vault::Application,
    writer: &memorypilot_transfer::vault::Application,
) -> Result<serde_json::Value> {
    use memorypilot_transfer::vault::{Change, Scope, SearchCache};
    use rust_recall_lab::VerifiedEngine;
    let initializing = std::time::Instant::now();
    let engine = VerifiedEngine::open(
        Path::new(&std::env::var("RECALL_JINA_DIR")?),
        Path::new(&std::env::var("RECALL_RANK_TOKENIZER")?),
        Path::new(&std::env::var("RECALL_RANK_WEIGHTS")?),
    )?;
    let load_ms = initializing.elapsed().as_millis();
    let mut cache = SearchCache::default();
    let cases: Vec<[String; 4]> =
        serde_json::from_str(include_str!("../../fixtures/contrast.json"))?;
    let question = &cases[0][1];
    let mut inserter = memorypilot_transfer::vault::mcp::Peer::new(
        "owner",
        "probe-ingest",
        vault.connect("probe-ingest")?,
    );
    let insert = |vault: &mut memorypilot_transfer::vault::Vault,
                  peer: &mut memorypilot_transfer::vault::mcp::Peer,
                  cases: &[[String; 4]]|
     -> Result<Vec<String>> {
        let items=cases.iter().map(|c|serde_json::json!({"project":"rehearsal-evidence","content":c[0],"kind":"fact"})).collect::<Vec<_>>();
        let added = peer.call(
            vault,
            Some(&engine),
            "add_memories",
            &serde_json::json!({"memories":items}),
        )?;
        added["results"]
            .as_array()
            .ok_or("Missing results")?
            .iter()
            .map(|r| {
                r["id"]
                    .as_str()
                    .map(String::from)
                    .ok_or_else(|| "Missing ID".into())
            })
            .collect()
    };
    let writing = std::time::Instant::now();
    let probes = insert(vault, &mut inserter, &cases)?;
    let write_ms = writing.elapsed().as_millis();
    let id = probes[0].clone();
    let session = vault.session("owner", "all-projects", full)?;
    let mut times = Vec::new();
    for _ in 0..2 {
        let start = std::time::Instant::now();
        let reply = session.search(&mut cache, &engine, question, None, None, 5)?;
        times.push(start.elapsed().as_millis());
        if reply["passage"]["id"] != id {
            return Err("Probe evidence mismatch".into());
        }
    }
    let after_write = std::time::Instant::now();
    vault.connect("unrelated-connection")?;
    let session = vault.session("owner", "all-projects", full)?;
    if session.search(&mut cache, &engine, question, None, None, 5)?["passage"]["id"] != id {
        return Err("Cache changed after unrelated write".into());
    }
    let unrelated_ms = after_write.elapsed().as_millis();
    let mut latency = Vec::new();

    let mut evidence = Vec::new();
    let mut exact = Vec::new();
    for (expected, [_, positive, negative, answer]) in probes.iter().zip(&cases) {
        for q in [positive, negative] {
            let start = std::time::Instant::now();
            let response = session.search(&mut cache, &engine, q, None, None, 5)?;
            latency.push(start.elapsed().as_millis());
            if q == positive {
                exact.push(
                    response["passage"]["id"] == *expected
                        && response["passage"]["text"].as_str().is_some_and(|text| {
                            text.to_lowercase().contains(&answer.to_lowercase())
                        }),
                );
            }
            evidence.push(if response["confidence"]["abstain"] == true {
                0
            } else if response["passage"]["id"] == *expected {
                1
            } else {
                -1
            });
        }
    }
    let preparation = latency.remove(0);
    latency.sort_unstable();
    let count = session.list(false).filter(|m| m.reliable()).count();
    let mut peer = memorypilot_transfer::vault::mcp::Peer::new(
        "owner",
        "benchmark-reader",
        vault.connect("benchmark-reader")?,
    );
    if peer.call(vault, Some(&engine), "repair_index", &serde_json::json!({}))?["indexed"] != count
    {
        return Err("Rebuilt index mismatch".into());
    }
    for action in ["benchmark_recall", "benchmark_search"] {
        let report = peer.call(
            vault,
            Some(&engine),
            action,
            &serde_json::json!({"scenario_limit":2}),
        )?;
        if report["scenario_count"] != 2 {
            return Err("Incomplete native probes".into());
        }
    }
    let limited = vault.session("owner", "writer", writer)?;
    let reply = limited.search(&mut cache, &engine, question, None, None, 5)?;
    if reply["eligible"] != 1 || reply.to_string().contains(&id) {
        return Err("Cross-scope search leakage".into());
    }

    let summary = inserter.call(
        vault,
        Some(&engine),
        "rebuild_episodes",
        &serde_json::json!({"project":"rehearsal-evidence"}),
    )?;
    if summary["total"].as_u64().unwrap_or_default() == 0 {
        return Err("No episodes generated".into());
    }
    let mut session = vault.session("owner", "all-projects", full)?;
    session.change(&id, 1, Change::Archive)?;
    for extra in probes.iter().skip(1) {
        session.change(extra, 1, Change::Archive)?;
    }
    let hidden = session.search(
        &mut cache,
        &engine,
        question,
        Some(&Scope::Project("rehearsal-evidence".into())),
        None,
        5,
    )?;
    if hidden["eligible"] != 0 {
        return Err("Archived result".into());
    }
    let mut suites = Vec::new();
    let mut held_out = Vec::new();
    for fixture in [
        include_str!("../../fixtures/reader.json"),
        include_str!("../../fixtures/fresh.json"),
        include_str!("../../fixtures/relations.json"),
        include_str!("../../fixtures/field-check.json"),
        include_str!("../../fixtures/blind-next.json"),
        include_str!("../../fixtures/transfer-check.json"),
    ] {
        let extra: Vec<[String; 4]> = serde_json::from_str(fixture)?;
        let ids = insert(vault, &mut inserter, &extra)?;
        let mut session = vault.session("owner", "all-projects", full)?;
        let mut reader_times = Vec::new();
        let mut matched = Vec::new();
        let (mut correct, mut unsupported, mut responses) = (0, 0, 0);
        for (matched_index, (expected, [_, positive, negative, answer])) in
            ids.iter().zip(&extra).enumerate()
        {
            for q in [positive, negative] {
                let start = std::time::Instant::now();
                let hit = session.search(&mut cache, &engine, q, None, None, 5)?;
                reader_times.push(start.elapsed().as_millis());
                if hit["confidence"]["abstain"] != true {
                    responses += 1;
                    if q == negative {
                        unsupported += 1;
                    } else if hit["passage"]["id"] == *expected
                        && hit["passage"]["text"]
                            .as_str()
                            .is_some_and(|t| t.to_lowercase().contains(&answer.to_lowercase()))
                    {
                        matched.push(matched_index);
                        correct += 1;
                    }
                }
            }
        }
        let unseen: &[&str] = match suites.len() {
            1 => &[
                include_str!("../../fixtures/followup.json"),
                include_str!("../../fixtures/reserved.json"),
            ],
            2 => &[
                include_str!("../../fixtures/relations-blind.json"),
                include_str!("../../fixtures/relations-extra.json"),
            ],
            _ => &[],
        };
        for source in unseen {
            let queries: Vec<(String, Option<String>)> = serde_json::from_str(source)?;
            if ids.len() != queries.len() {
                return Err("Misaligned evaluation".into());
            }
            let mut timings = Vec::new();
            let (mut answered, mut positives, mut verified) = (0, 0, 0);
            for (id, (query, key)) in ids.iter().zip(queries) {
                let start = std::time::Instant::now();
                let hit = session.search(&mut cache, &engine, &query, None, None, 5)?;
                timings.push(start.elapsed().as_millis());
                positives += usize::from(key.is_some());
                if hit["confidence"]["abstain"] != true {
                    answered += 1;
                    if hit["passage"]["id"] == *id
                        && key.is_some_and(|k| {
                            hit["passage"]["text"]
                                .as_str()
                                .is_some_and(|s| s.to_lowercase().contains(&k.to_lowercase()))
                        })
                    {
                        verified += 1
                    }
                }
            }
            timings.sort_unstable();
            held_out.push(serde_json::json!({"ms":timings,"answers":answered,"expected":positives,"correct":verified}));
        }
        for key in ids {
            session.change(&key, 1, Change::Archive)?;
        }
        reader_times.sort_unstable();
        suites.push(serde_json::json!({"matched":matched,"exact":correct,"responses":responses,"unsupported":unsupported,"ms":reader_times}));
    }
    let refreshed = inserter.call(
        vault,
        Some(&engine),
        "rebuild_episodes",
        &serde_json::json!({"project":"rehearsal-evidence"}),
    )?;
    if refreshed["total"] != 0 {
        return Err("Archived source entered episodes".into());
    }
    Ok(
        serde_json::json!({"load_ms":load_ms,"documents":count,"write_ms":write_ms,"held_out":held_out,"reader":suites[0],"fresh":suites[1],"relations":suites[2],"field":suites[3],"next":suites[4],"transfer":suites[5],"unrelated_ms":unrelated_ms,"cold_warm_ms":times,"repeat_ms":preparation,"sorted_ms":latency,"evidence":evidence,"exact":exact}),
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn backup_preserves_sparse_rowids_and_composite_keys() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE documents(body TEXT); INSERT INTO documents(rowid,body) VALUES(42,'test');
        CREATE TABLE edges(a TEXT,b TEXT,PRIMARY KEY(a,b)) WITHOUT ROWID;
        INSERT INTO edges VALUES('a','b');
        CREATE TABLE collision(_rowid_ TEXT);")?;
        let clone = copy(db)?;
        assert_eq!(
            clone.query_row(&query(&clone, "documents")?, [], |r| r.get::<_, i64>(0))?,
            42
        );
        assert_eq!(clone.prepare(&query(&clone, "edges")?)?.column_count(), 2);
        let path = std::env::temp_dir().join(format!("mp-edge-check-{}", std::process::id()));
        let file = std::fs::File::create_new(&path)?;
        std::fs::remove_file(path)?;
        let store = Transfer::from_file(file.try_clone()?, &[7; 32])?;
        let mut stmt = clone.prepare(&query(&clone, "edges")?)?;
        let mut cursor = stmt.query([])?;
        let row = typed(cursor.next()?.ok_or("Missing edge")?)?;
        let relation = store.append(
            1,
            "edges".into(),
            vec!["a".into(), "b".into()],
            std::iter::once(Ok(row)),
        )?;
        store.seal(&[relation])?;
        drop(store);
        let reopened = Transfer::from_file(file, &[7; 32])?;
        let lookup = reopened.lookup("edges", "a")?;
        assert_eq!(
            lookup.visit_key(b"a", |r| {
                assert!(*r == vec![Cell::Text(b"a".to_vec()), Cell::Text(b"b".to_vec())]);
                Ok(())
            })?,
            1
        );
        assert!(query(&clone, "collision").is_err());
        assert!(query(&clone, "unknown").is_err());
        assert!(query(&clone, "documents;").is_err());
        Ok(())
    }
}
