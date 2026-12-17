use super::{Database, Memory};
use rusqlite::{params, OptionalExtension};

impl Memory {
    pub fn requires_strict_protection(&self) -> bool {
        self.importance >= 5
            || self
                .metadata
                .as_ref()
                .and_then(|meta| meta["importance_before_supersede"].as_i64())
                .is_some_and(|level| level >= 5)
            || self.kind == "credential"
            || self
                .tags
                .iter()
                .any(|tag| matches!(tag.as_str(), "pinned" | "critical"))
    }
}

impl Database {
    pub fn reversible_only(&self) -> Result<bool, String> {
        match self.protection_value("reversible")?.as_deref() {
            None | Some("ask") => Ok(false),
            Some("allow") => Ok(true),
            _ => Err("Invalid memory protection profile.".into()),
        }
    }

    pub fn reversible_write<T>(&self, write: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        self.atomically(|| {
            if !self.reversible_only()? {
                return Err("Memory protection changed. Try again.".into());
            }
            write()
        })
    }

    pub fn protection_value(&self, key: &str) -> Result<Option<String>, String> {
        self.conn
            .query_row(
                "SELECT value FROM config WHERE key=?1",
                [format!("protection.{key}")],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())
    }

    // One persistent budget shared by every connection and every automatic path.
    pub(super) fn charge_removal(&self) -> Result<(), String> {
        let now = chrono::Utc::now().timestamp();
        let stored = self
            .protection_value("recent_removals")?
            .unwrap_or_else(|| "[]".into());
        let mut stamps: Vec<i64> =
            serde_json::from_str(&stored).map_err(|_| "Invalid removal ledger")?;
        stamps.retain(|stamp| *stamp > now - 86400);
        if stamps.len() >= 10 || stamps.iter().filter(|stamp| **stamp > now - 600).count() >= 3 {
            return Err("Automatic removal limit reached. No memory was removed.".into());
        }
        stamps.push(now);
        self.set_config(
            "protection.recent_removals",
            &serde_json::to_string(&stamps).map_err(|error| error.to_string())?,
        )
    }

    pub fn removal_target(
        &self,
        id: &str,
    ) -> Result<(&'static str, String, Option<String>), String> {
        let memory = self.get_memory(id)?.ok_or("Memory not found")?;
        if memory.requires_strict_protection() {
            return Ok(("critical", memory.updated_at, None));
        }
        if let Some(other_id) = memory
            .metadata
            .as_ref()
            .and_then(|meta| meta["superseded_by"].as_str())
        {
            if other_id != id
                && memory.tags.iter().any(|tag| tag == "superseded")
                && self.get_memory(other_id)?.is_some_and(|other| {
                    other.project == memory.project
                        && other.kind != "credential"
                        && other.created_at >= memory.created_at
                        && !other.tags.iter().any(|tag| tag == "superseded")
                })
            {
                return Ok(("replaced", memory.updated_at, Some(other_id.to_owned())));
            }
        }
        let other: Option<String> = self.conn.query_row(
            "SELECT id FROM memories WHERE id<>?1 AND project IS ?2 AND kind=?3 AND content=?4
             AND (expires_at IS NULL OR julianday(expires_at)>julianday('now')) ORDER BY id LIMIT 1",
            params![id,memory.project,memory.kind,memory.content], |row| row.get(0))
            .optional().map_err(|error| error.to_string())?;
        Ok((
            if other.is_some() {
                "duplicate"
            } else {
                "single"
            },
            memory.updated_at,
            other,
        ))
    }

    pub fn remove_checked(
        &self,
        id: &str,
        target: &(&str, String, Option<String>),
        expected_mode: &str,
        authenticated: bool,
    ) -> Result<(), String> {
        self.atomically(|| {
            let current = self.removal_target(id)?;
            if &current != target {
                return Err("Memory changed. Request a new decision.".into());
            }
            if self.reversible_only()? {
                if self.get_memory(id)?.ok_or("Memory not found")?.kind == "credential" {
                    return Err("Permanent deletion is disabled.".into());
                }
                if !self.archive_and_delete(id, "manual_delete", current.2.as_deref())? {
                    return Err("Memory not found".into());
                }
                return Ok(());
            }
            let default = if current.0 == "critical" {
                "ask"
            } else {
                "allow"
            };
            let mode = self.protection_value(current.0)?;
            if mode.as_deref().unwrap_or(default) != expected_mode
                || !matches!(expected_mode, "ask" | "allow")
                || (!authenticated && (current.0 == "critical" || expected_mode != "allow"))
            {
                return Err("Removal denied by protection policy.".into());
            }
            if !authenticated {
                self.charge_removal()?;
            }
            let memory = self.get_memory(id)?.ok_or("Memory not found")?;
            let removed = if memory.kind == "credential" {
                self.delete_memory(id)?
            } else {
                self.archive_and_delete(id, "manual_delete", current.2.as_deref())?
            };
            if !removed {
                return Err("Memory not found".into());
            }
            Ok(())
        })
    }
}
