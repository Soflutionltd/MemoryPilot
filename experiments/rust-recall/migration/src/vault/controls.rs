//! Host authority and reversible safeguards. MCP never chooses a vault or a
//! command to execute. Login values stay in the dedicated credential provider.
use super::*;
use serde_json::{json, Value};

pub type Approval = fn(&str, &str, &str) -> bool;
pub type Lookup = fn(&str) -> Result<Value>;
#[derive(Default)]
pub(super) struct Controls {
    approve: Option<Approval>,
    references: BTreeMap<(String, String), Reference>,
    lint: BTreeMap<String, Scope>,
    active: BTreeMap<(String, Scope), [u8; 32]>,
}
struct Reference {
    scope: Scope,
    account: String,
    vault: String,
    item_id: String,
    title: String,
    lookup: Lookup,
}
impl Controls {
    pub(super) fn detach(&mut self, old: &Scope) {
        self.references.retain(|_, r| &r.scope != old);
        self.lint.retain(|_, scope| scope != old);
        self.active.retain(|(_, scope), _| scope != old);
    }
}
impl Vault {
    pub fn bind_approval(&mut self, approval: Approval) {
        self.state.controls.approve = Some(approval);
    }
    pub fn bind_linter(&mut self, app: &str, project: &str) -> Result<()> {
        let scope = Scope::Project(project.to_owned());
        if self.rights(app, &scope) != Some(true) || !self.state.projects.contains_key(project) {
            return Err("Unauthorized watcher".into());
        }
        self.state.controls.lint.insert(app.into(), scope);
        Ok(())
    }
    pub fn bind_credential(
        &mut self,
        app: &str,
        scope: Scope,
        id: &str,
        reference: &Value,
        lookup: Lookup,
    ) -> Result<()> {
        let field = |key: &str| {
            reference[key]
                .as_str()
                .filter(|v| valid(v) && clean(v) == *v)
                .map(str::to_owned)
                .ok_or("Invalid credential binding")
        };
        if !valid(id) || self.rights(app, &scope).is_none() {
            return Err("Unauthorized reference".into());
        }
        let entry = Reference {
            scope,
            item_id: field("item_id")?,
            title: field("title")?,
            account: field("account_id")?,
            vault: field("vault_id")?,
            lookup,
        };
        self.state
            .controls
            .references
            .insert((app.into(), id.into()), entry);
        Ok(())
    }
}
fn lint_key(scope: &Scope) -> Result<String> {
    Ok(format!("lint:{}", serde_json::to_string(scope)?))
}
impl Session<'_> {
    pub(super) fn toggle_lint(&mut self, enabled: bool) -> Result<Value> {
        let scope = self
            .vault
            .state
            .controls
            .lint
            .get(&self.app)
            .ok_or("Local watcher not bound")?
            .clone();
        if !self.allowed(&scope, true) {
            return Err("Watcher access denied".into());
        }
        let key = lint_key(&scope)?;
        self.vault.append(Event::Preference {
            app: self.app.clone(),
            key,
            value: enabled.to_string(),
        })?;
        if !enabled {
            self.vault
                .state
                .controls
                .active
                .remove(&(self.app.clone(), scope));
        }
        Ok(json!({"enabled":enabled}))
    }
    /// Called only by the trusted watcher, never exposed as an MCP command.
    pub fn lint_observation(&mut self, project: &str, diagnostic: Option<&str>) -> Result<bool> {
        let scope = Scope::Project(project.into());
        if !self.allowed(&scope, true)
            || self.vault.state.controls.lint.get(&self.app) != Some(&scope)
        {
            return Err("Inactive watcher".into());
        }
        if self.preference(&lint_key(&scope)?) != Some("true") {
            return Ok(false);
        }
        let key = (self.app.clone(), scope);
        let Some(raw) = diagnostic else {
            self.vault.state.controls.active.remove(&key);
            return Ok(false);
        };
        if raw.trim().is_empty() || raw.len() > 16384 {
            return Err("Invalid diagnostic".into());
        }
        let content = clean(raw);
        let digest = Sha256::digest(content.as_bytes()).into();
        if self.vault.state.controls.active.get(&key) == Some(&digest) {
            return Ok(false);
        }
        let (mut record,details)=self.addition(&json!({"project":project,"content":content,"kind":"bug","importance":2,"tags":["auto_lint"]}))?;
        if record.scope != key.1 {
            return Err("Watcher project changed".into());
        }
        record.status = Some("unverified".into());
        self.batch(vec![(record, details)])?;
        self.vault.state.controls.active.insert(key, digest);
        Ok(true)
    }
    pub(super) fn credential(&self, id: &str, reason: &str) -> Result<Value> {
        if reason.trim().is_empty() || reason.len() > 512 || clean(reason) != reason {
            return Err("Reason required".into());
        }
        let entry = self
            .vault
            .state
            .controls
            .references
            .get(&(self.app.clone(), id.into()))
            .filter(|r| self.allowed(&r.scope, false))
            .ok_or("Credential not available")?;
        let listing = (entry.lookup)(&entry.title)?;
        let mut matches = listing["items"]
            .as_array()
            .ok_or("LocalVault unavailable")?
            .iter()
            .filter(|item| {
                item["id"] == entry.item_id
                    && item["account_id"] == entry.account
                    && item["vault_id"] == entry.vault
                    && item["title"] == entry.title
                    && item["archived"] == false
                    && item["deleted"] == false
                    && item["has_password"] == true
            });
        let item = matches.next().ok_or("No matching credential")?;
        if matches.next().is_some() {
            return Err("Ambiguous credential".into());
        }
        let key = item["id"]
            .as_str()
            .filter(|v| valid(v))
            .ok_or("Missing item ID")?;
        Ok(
            json!({"server":"localvault","tool":"get_field","arguments":{"item_id":key,"field":"password"}}),
        )
    }
    pub(super) fn protect(&mut self, args: &Value) -> Result<Value> {
        let rule = args["rule"].as_str().ok_or("Missing rule")?;
        let mode = match (args["mode"].as_str(), args["enabled"].as_bool()) {
            (Some(m @ ("allow" | "deny" | "ask")), None) => m,
            (None, Some(true)) => "ask",
            (None, Some(false)) => "allow",
            _ => return Err("Expected one mode".into()),
        };
        if !matches!(
            rule,
            "correction"
                | "replaced"
                | "duplicate"
                | "single"
                | "handoff"
                | "rating"
                | "replace"
                | "organize"
                | "unpin"
                | "critical"
                | "bulk"
                | "reversible"
                | "purge"
                | "settings"
        ) || (rule == "purge" && mode != "deny")
            || (rule == "settings" && mode != "ask")
            || (rule == "reversible" && mode != "allow")
        {
            return Err("Reversible protection cannot be disabled".into());
        }
        if !self
            .vault
            .state
            .controls
            .approve
            .is_some_and(|ask| ask(&self.app, rule, mode))
        {
            return Err("Local approval required".into());
        }
        self.vault.append(Event::Preference {
            app: self.app.clone(),
            key: format!("guard:{rule}"),
            value: mode.into(),
        })?;
        Ok(json!({"rule":rule,"mode":mode}))
    }
    pub(super) fn check_rule(&self, name: &str, args: &Value) -> Result<()> {
        let rule = match name {
            "update_memory" => "replace",
            "delete_memory" => "single",
            "undo_add" => "correction",
            "unpin_memory" => "unpin",
            "rate_memory" | "rate_skill" => "rating",
            "task_handoff" if args.get("note").is_some() => "handoff",
            "merge_projects" | "rename_project" | "restore_memory" | "pin_memory"
            | "resolve_memory" | "unsupersede" => "organize",
            "bulk_delete" | "cleanup_expired" | "compact_memories" | "archive_transcripts" => {
                "bulk"
            }
            "consolidate_memories" if args["apply"] == true => "duplicate",
            "supersede_outdated" if args["apply"] == true => "replaced",
            _ => return Ok(()),
        };
        if args["dry_run"] == true || args["preview"] == true {
            return Ok(());
        }
        if name == "delete_memory" && args["archive"] == false {
            return Err("Permanent deletion disabled".into());
        }
        let sensitive = args["id"]
            .as_str()
            .and_then(|id| self.vault.state.details.get(id))
            .is_some_and(|d| {
                d.importance == 5 || d.tags.contains("critical") || d.tags.contains("pinned")
            });
        for key in [Some(rule), sensitive.then_some("critical")]
            .into_iter()
            .flatten()
        {
            match self.preference(&format!("guard:{key}")) {
                None | Some("allow") => {}
                Some("ask")
                    if self
                        .vault
                        .state
                        .controls
                        .approve
                        .is_some_and(|ask| ask(&self.app, key, name)) => {}
                _ => return Err("Protected operation".into()),
            }
        }
        Ok(())
    }
}
