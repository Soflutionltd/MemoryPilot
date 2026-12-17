//! Only the host can supply a repository or a prompt. Registering a project
//! through MCP is never authority to access a path on the host filesystem.
use super::*;
use crate::{facts, verify};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(super) struct Resources {
    roots: BTreeMap<Scope, PathBuf>,
    prompts: BTreeMap<Scope, String>,
    files: BTreeMap<Scope, Vec<String>>,
}
impl Vault {
    pub fn bind_repository(&mut self, project: &str, path: &Path) -> Result<()> {
        let path = path.canonicalize()?;
        if !valid(project)
            || verify::repo_root(path.to_str().ok_or("Invalid repository")?).as_deref()
                != Some(&path)
        {
            return Err("Not a repository root".into());
        }
        let scope = Scope::Project(project.into());
        self.state.resources.files.remove(&scope);
        self.state.resources.roots.insert(scope, path);
        Ok(())
    }
    pub fn bind_prompt(&mut self, scope: Scope, prompt: &str) -> Result<()> {
        if !permitted(&scope)
            || prompt.trim().is_empty()
            || prompt.len() > 65536
            || clean(prompt) != prompt
        {
            return Err("Invalid prompt".into());
        }
        self.state.resources.prompts.insert(scope, prompt.into());
        Ok(())
    }
    pub fn recent_files(&mut self, project: &str, paths: &[String]) -> Result<()> {
        let scope = Scope::Project(project.into());
        if !self.state.resources.roots.contains_key(&scope)
            || paths.len() > 64
            || paths.iter().any(|name| {
                !valid(name)
                    || Path::new(name)
                        .components()
                        .any(|c| !matches!(c, std::path::Component::Normal(_)))
            })
        {
            return Err("Invalid file scope".into());
        }
        self.state.resources.files.insert(scope, paths.to_vec());
        Ok(())
    }
}
impl Session<'_> {
    pub(super) fn prompt(&self, scope: &Scope) -> Option<&str> {
        let resources = &self.vault.state.resources;
        [scope, &Scope::Global]
            .into_iter()
            .filter(|s| self.allowed(s, false))
            .find_map(|s| resources.prompts.get(s).map(String::as_str))
    }
    pub(super) fn repository(
        &self,
        action: &str,
        id: &str,
        scope: Option<&Scope>,
    ) -> Result<Value> {
        let resources = &self.vault.state.resources;
        if action == "get_global_prompt" {
            return Ok(
                json!({"prompt":self.prompt(scope.unwrap_or(&Scope::Global)).ok_or("Prompt unavailable")?}),
            );
        }
        let memory = if action == "verify_memory" {
            Some(self.get(id).ok_or("Unavailable")?)
        } else {
            None
        };
        let scope = memory
            .map(|m| &m.scope)
            .or(scope)
            .ok_or("Project required")?;
        if !self.allowed(scope, false) {
            return Err("Unavailable".into());
        }
        if let Some(record) = memory {
            if matches!(record.status.as_deref(), Some("resolved" | "verified")) {
                return Ok(json!({"status":record.status,"recorded":true}));
            }
        }
        let Some(root) = resources.roots.get(scope) else {
            if memory.is_some() {
                return Ok(json!({"status":"unverifiable","reason":"No authorized repository"}));
            }
            return Err("Repository not attached".into());
        };
        if root.canonicalize()? != *root {
            return Err("Repository moved".into());
        }
        if action == "get_file_context" {
            let paths = resources
                .files
                .get(scope)
                .ok_or("File history unavailable")?;
            let records = self
                .list(false)
                .filter(|m| {
                    m.reliable() && m.scope == *scope && paths.iter().any(|p| m.content.contains(p))
                })
                .take(20)
                .map(mcp::document)
                .collect::<Vec<_>>();
            return Ok(json!({"files":paths,"memories":records}));
        }
        if action == "project_facts" {
            let facts = facts::project_facts(root).ok_or("Project facts unavailable")?;
            let mut report = facts.full.clone();
            redact(&mut report);
            return Ok(report);
        }
        let memory = memory.ok_or("Missing memory")?;
        let info = self
            .vault
            .state
            .details
            .get(id)
            .ok_or("Missing provenance")?;
        let since = chrono::DateTime::parse_from_rfc3339(&info.updated)?;
        if verify::disabled() {
            return Ok(json!({"status":"unverifiable","reason":"Git checks disabled"}));
        }
        let history = verify::snapshot(root).ok_or("Git unavailable")?;
        let anchors = verify::anchors(&memory.content, root, &history.files);
        let changes = verify::touching(&history, &anchors, since);
        let fixes = verify::fix_matches(&history, &memory.content, since, 8);
        let status = if fixes
            .iter()
            .any(|fix| changes.iter().any(|change| change.sha == fix.sha))
        {
            "likely_resolved"
        } else if !fixes.is_empty() {
            "possibly_resolved"
        } else if !changes.is_empty() {
            "changed_since"
        } else if anchors.is_empty() {
            "unverifiable"
        } else {
            "no_change_found"
        };
        let commits = fixes
            .iter()
            .chain(&changes)
            .take(8)
            .map(|c| json!({"sha":c.sha,"subject":clean(&c.subject),"date":c.date.to_rfc3339()}))
            .collect::<Vec<_>>();
        Ok(json!({"status":status,"since":info.updated,"commits":commits}))
    }
}
fn redact(value: &mut Value) {
    match value {
        Value::String(s) => *s = clean(s),
        Value::Array(a) => a.iter_mut().for_each(redact),
        Value::Object(o) => o.values_mut().for_each(redact),
        _ => {}
    }
}
impl Resources {
    pub(super) fn detach(&mut self, s: &Scope) {
        self.roots.remove(s);
        self.prompts.remove(s);
        self.files.remove(s);
    }
}
