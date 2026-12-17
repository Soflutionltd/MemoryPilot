//! Only the trusted host supplies v1 snapshots. No client-selected file paths.
use super::*;
use serde_json::{json, Value};

#[derive(Default)]
pub(super) struct Import(BTreeMap<Scope, Vec<Value>>);
impl Vault {
    pub fn bind_v1(&mut self, scope: Scope, snapshot: &[u8]) -> Result<()> {
        if !permitted(&scope) || snapshot.len() > 32 * 1024 * 1024 {
            return Err("Invalid legacy scope or size".into());
        }
        let mut document = serde_json::from_slice::<Value>(snapshot)?;
        let Value::Array(rows) = document
            .get_mut("memories")
            .ok_or("Missing memories")?
            .take()
        else {
            return Err("Invalid legacy snapshot".into());
        };
        if self.state.legacy.0.contains_key(&scope) {
            return Err("Snapshot already bound".into());
        }
        self.state.legacy.0.insert(scope, rows);
        Ok(())
    }
}
impl Session<'_> {
    pub(super) fn migrate_v1(&mut self) -> Result<Value> {
        let state = &self.vault.state;
        let mut known = BTreeSet::new();
        for revisions in state.records.values() {
            for m in revisions.iter().filter(|m| self.allowed(&m.scope, true)) {
                known.insert((m.scope.clone(), Sha256::digest(m.content.as_bytes())));
            }
        }
        let mut items = Vec::new();
        let mut skipped = 0;
        let mut bound = false;
        for (scope, rows) in &state.legacy.0 {
            if !self.allowed(scope, true) {
                continue;
            }
            bound = true;
            let name = match scope {
                Scope::Project(p) => Some(p.as_str()),
                Scope::Global => None,
            };
            for row in rows {
                let content = row["content"].as_str().ok_or("Missing legacy content")?;
                let kind = match row
                    .get("kind")
                    .or_else(|| row.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("fact")
                {
                    "context" => "fact",
                    "architecture" => "decision",
                    "component" | "workflow" => "pattern",
                    k => k,
                };
                if !known.insert((scope.clone(), Sha256::digest(content.as_bytes()))) {
                    skipped += 1;
                    continue;
                }
                let args = json!({"content":content,"kind":kind,"project":name,"tags":row.get("tags").cloned().unwrap_or(json!([])),"source":row["source"].as_str().unwrap_or("v1-import")});
                mcp::validate("add_memory", &args)?;
                let (mut m, details) = self.addition(&args)?;
                if m.scope != *scope {
                    return Err("Legacy scope collision".into());
                }
                m.status = Some("unverified".into());
                items.push((m, details));
            }
        }
        if !bound {
            return Err("No authorized v1 snapshot".into());
        }
        let imported = items.len();
        if imported > 0 {
            self.batch(items)?;
        }
        Ok(json!({"imported":imported,"skipped":skipped,"status":"unverified"}))
    }
}
impl Import {
    pub(super) fn bound(&self, s: &Scope) -> bool {
        self.0.contains_key(s)
    }
}
