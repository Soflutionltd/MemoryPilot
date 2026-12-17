//! Explicit archive catch-up. Inventory does not read message bodies or open a writer.
use super::*;
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use std::collections::HashSet;

#[derive(Default, Serialize)]
pub struct Inventory {
    pub candidates: usize,
    pub imported: usize,
    pub indexed: usize,
    pub excluded: usize,
    pub invalid: usize,
    pub failed: usize,
    pub busy: usize,
    pub empty: usize,
}

fn identity(path: &Path) -> Result<Option<String>, String> {
    let file = fs::File::open(path).map_err(|e| e.to_string())?;
    let header = BufReader::new(file)
        .lines()
        .next()
        .ok_or("Missing header")?
        .map_err(|e| e.to_string())?;
    let row: Value = serde_json::from_str(&header).map_err(|_| "Invalid header")?;
    if row["type"] != "session_meta" {
        return Err("Expected session header".into());
    }
    let meta = &row["payload"];
    if !meta["source"]["subagent"].is_null() || meta["ephemeral"] == true || meta["private"] == true
    {
        return Ok(None);
    }
    let id = meta["id"].as_str().ok_or("Missing identity")?;
    if uuid::Uuid::parse_str(id).is_err()
        || !path
            .file_stem()
            .is_some_and(|stem| stem.to_string_lossy().ends_with(id))
    {
        return Err("Invalid identity".into());
    }
    Ok(Some(id.into()))
}

fn scan(
    folder: &Path,
    known: &mut HashSet<String>,
    mut writer: Option<&mut ConversationStore>,
) -> Result<Inventory, String> {
    let mut counts = Inventory::default();
    let mut files = std::collections::BTreeMap::new();
    if fs::symlink_metadata(folder)
        .map_err(|e| e.to_string())?
        .file_type()
        .is_symlink()
    {
        return Err("Archive folder cannot be a symbolic link".into());
    }
    for item in fs::read_dir(folder).map_err(|e| e.to_string())? {
        let item = item.map_err(|e| e.to_string())?;
        let path = item.path();
        if !item.file_type().map_err(|e| e.to_string())?.is_file()
            || !item.file_name().to_string_lossy().starts_with("rollout-")
            || path.extension().is_none_or(|ext| ext != "jsonl")
        {
            continue;
        }
        match identity(&path) {
            Ok(Some(id)) if known.contains(&id) => counts.indexed += 1,
            Ok(Some(id)) => files.entry(id).or_insert_with(Vec::new).push(path),
            Ok(None) => counts.excluded += 1,
            Err(_) => counts.invalid += 1,
        }
    }
    for (id, paths) in files {
        if paths.len() != 1 {
            counts.invalid += paths.len();
            continue;
        }
        counts.candidates += 1;
        if let Some(store) = writer.as_deref_mut() {
            let mut sync = SyncReport::default();
            let version = format!("codex-archive-v2:{id}");
            match index(store, &paths[0], &version, &mut sync) {
                Ok(()) if sync.origins_updated == 1 => {
                    counts.imported += 1;
                    known.insert(id);
                }
                outcome => {
                    counts.failed += 1;
                    let message = outcome.err().unwrap_or_default();
                    if message.contains("database is locked")
                        || message.contains("database is busy")
                    {
                        counts.busy += 1;
                    } else if message == "Empty archive" {
                        counts.empty += 1;
                    }
                }
            }
        }
    }
    Ok(counts)
}

pub fn catch_up(apply: bool) -> Result<Inventory, String> {
    if !enabled() {
        return Err("Codex indexing is disabled".into());
    }
    let root = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".codex")))
        .ok_or("Missing Codex directory")?;
    let path = crate::layout::conversations_db().ok_or("Missing index")?;
    let reader = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| e.to_string())?;
    let mut known = reader
        .prepare(
            "SELECT id FROM origins UNION SELECT id FROM conversations
                  EXCEPT SELECT o.id FROM origins o JOIN conversations c ON o.id=c.id
                  WHERE o.version='codex-archive-v1:'||o.id AND o.conversation_id=o.id
                  AND c.tool='codex' AND o.is_main=1",
        )
        .and_then(|mut statement| {
            statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<HashSet<String>>>()
        })
        .map_err(|e| e.to_string())?;
    drop(reader);
    let mut writer = if apply {
        Some(ConversationStore::open_default()?)
    } else {
        None
    };
    scan(&root.join("archived_sessions"), &mut known, writer.as_mut())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn archive_inventory_only_and_idempotent_ingestion() {
        let folder = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&folder).unwrap();
        let id = uuid::Uuid::new_v4();
        let child = uuid::Uuid::new_v4();
        let event = serde_json::json!({"type":"event_msg","payload":{"type":"user_message","message":format!("{} end-marker","Long message with many ordinary words. ".repeat(1100))}});
        fs::write(
            folder.join(format!("rollout-{id}.jsonl")),
            format!(
                "{}\n{event}\n",
                serde_json::json!({"type":"session_meta","payload":{"id":id.to_string()}})
            ),
        )
        .unwrap();
        fs::write(folder.join(format!("rollout-{child}.jsonl")),serde_json::json!({"type":"session_meta","payload":{"id":child.to_string(),"source":{"subagent":"test"}}}).to_string()).unwrap();
        fs::write(folder.join("rollout-corrupt.jsonl"), "bad").unwrap();
        let mut known = HashSet::new();
        let info = scan(&folder, &mut known, None).unwrap();
        assert_eq!(
            (info.candidates, info.excluded, info.invalid, info.imported),
            (1, 1, 1, 0)
        );
        let mut store = ConversationStore::open(&folder.join("index.db")).unwrap();
        assert_eq!(
            scan(&folder, &mut known, Some(&mut store))
                .unwrap()
                .imported,
            1
        );
        assert_eq!(
            scan(&folder, &mut known, Some(&mut store)).unwrap().indexed,
            1
        );
        let matches: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM segments WHERE text LIKE '%end-marker%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(matches, 1);
        drop(store);
        fs::remove_dir_all(folder).unwrap();
    }
    #[test]
    fn short_archived_turns_are_searchable_and_v1_repairs_are_additive() {
        let folder = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&folder).unwrap();
        let mut store = ConversationStore::open(&folder.join("index.db")).unwrap();
        let mut known = HashSet::new();
        for legacy in [false, true] {
            let id = uuid::Uuid::new_v4().to_string();
            let path = folder.join(format!("rollout-{id}.jsonl"));
            let header = serde_json::json!({"type":"session_meta","payload":{"id":id}});
            let event = serde_json::json!({"type":"event_msg","payload":{"type":"user_message","message":"amber"}});
            fs::write(&path, format!("{header}\n{event}\n")).unwrap();
            if legacy {
                index(
                    &mut store,
                    &path,
                    &format!("codex-archive-v1:{id}"),
                    &mut SyncReport::default(),
                )
                .unwrap();
            }
            assert_eq!(
                scan(&folder, &mut known, Some(&mut store))
                    .unwrap()
                    .imported,
                1
            );
            let found:i64=store.conn.query_row("SELECT count(*) FROM segments s JOIN segments_fts f ON f.rowid=s.id WHERE origin_id=?1 AND segments_fts MATCH 'amber'",[&id],|row|row.get(0)).unwrap();
            assert_eq!(found, 1);
            assert!(index(
                &mut store,
                &path,
                &format!("codex-archive-v2:{id}"),
                &mut SyncReport::default()
            )
            .is_err());
        }
        let empty = uuid::Uuid::new_v4().to_string();
        fs::write(
            folder.join(format!("rollout-{empty}.jsonl")),
            serde_json::json!({"type":"session_meta","payload":{"id":empty}}).to_string(),
        )
        .unwrap();
        assert_eq!(
            scan(&folder, &mut known, Some(&mut store)).unwrap().empty,
            1
        );
        assert!(store.origin_version(&empty).unwrap().is_none());
        drop(store);
        fs::remove_dir_all(folder).unwrap();
    }
}
