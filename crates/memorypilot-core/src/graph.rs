include!("corpus.rs");

pub fn traverse_graph(
    conn: &rusqlite::Connection,
    root_ids: &[String],
    max_depth: u32,
) -> Result<HashSet<String>, String> {
    if root_ids.is_empty() || max_depth == 0 {
        return Ok(HashSet::new());
    }

    let mut stmt_fwd = conn
        .prepare("SELECT target_id FROM memory_links WHERE source_id = ?1")
        .map_err(|e| format!("traverse prepare fwd: {}", e))?;
    let mut stmt_rev = conn
        .prepare("SELECT source_id FROM memory_links WHERE target_id = ?1")
        .map_err(|e| format!("traverse prepare rev: {}", e))?;

    let mut current_level: HashSet<String> = root_ids.iter().cloned().collect();
    let mut all_visited: HashSet<String> = current_level.clone();

    for _ in 0..max_depth {
        let mut next_level = HashSet::new();

        for id in &current_level {
            if let Ok(rows) =
                stmt_fwd.query_map(rusqlite::params![id], |row| row.get::<_, String>(0))
            {
                for r in rows.flatten() {
                    if all_visited.insert(r.clone()) {
                        next_level.insert(r);
                    }
                }
            }

            if let Ok(rows) =
                stmt_rev.query_map(rusqlite::params![id], |row| row.get::<_, String>(0))
            {
                for r in rows.flatten() {
                    if all_visited.insert(r.clone()) {
                        next_level.insert(r);
                    }
                }
            }
        }

        if next_level.is_empty() {
            break;
        }
        current_level = next_level;
    }

    Ok(all_visited)
}

/// Infer relationship type between two memories based on their kinds.
pub fn infer_relation(source_kind: &str, target_kind: &str) -> &'static str {
    match (source_kind, target_kind) {
        ("bug", "decision") | ("bug", "architecture") => "resolved_by",
        ("decision", "bug") => "resolves",
        ("bug", "snippet") => "fixed_by",
        ("snippet", "bug") => "fixes",
        ("decision", "architecture") | ("decision", "pattern") => "implements",
        ("architecture", "decision") => "decided_by",
        ("todo", _) => "depends_on",
        (_, "todo") => "blocks",
        _ => "relates_to",
    }
}
