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
    let access = verify_access(store, file, &key, &snapshots[0])?;
    println!(
        "{}",
        serde_json::json!({"access":access,"lookups":lookups,"verified":counts,"encrypted_bytes":bytes})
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
    let mut writer = vault.session("owner", "writer", &writer_key)?;
    if writer.notes(&request)?["body"] != "local only"
        || writer.list(false).count() != 1
        || writer
            .get(&id)
            .is_none_or(|m| m.archived || m.content != "confirmed")
        || writer.revisions(&id).map(<[_]>::len) != Some(5)
    {
        return Err("Recovery mismatch".into());
    }
    Ok(
        serde_json::json!({"scopes":expected.len(),"records":checked,"reopens":2,"versions":revisions,"links":visible_links,"full_access_verified":true}),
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
