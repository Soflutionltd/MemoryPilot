use super::*;
#[derive(Serialize, Deserialize)]
pub(super) struct Move {
    source: String,
    target: String,
    path: Option<String>,
    notes: Vec<(usize, String)>,
    cards: Vec<(String, String)>,
}
impl State {
    pub(super) fn relocate(&mut self, change: Move) {
        let Move {
            source,
            target,
            path,
            notes,
            cards,
        } = change;
        let old = Scope::Project(source.clone());
        let new = Scope::Project(target.clone());
        let previous = self.projects.remove(&source).unwrap_or_default();
        let entry = self.projects.entry(target.clone()).or_insert(previous);
        if let Some(path) = path {
            entry.0 = path;
        }
        if source == target {
            #[cfg(feature = "verified-search")]
            {
                self.controls.detach(&old);
                self.resources.detach(&old);
            }
            return;
        }
        for name in self.aliases.values_mut() {
            if *name == source {
                name.clone_from(&target);
            }
        }
        self.aliases.insert(source.clone(), target.clone());
        for rows in self.records.values_mut() {
            for m in rows {
                if m.scope == old {
                    m.scope.clone_from(&new);
                }
            }
        }
        for item in &mut self.changes {
            if item["project"] == source {
                item["project"] = serde_json::json!(target);
            }
        }
        for (index, raw) in notes {
            self.notes[index] = raw;
        }
        for (from, to) in cards {
            if let Some(value) = self.cards.remove(&from) {
                self.cards.insert(to, value);
            }
        }
        for grants in self.limits.values_mut().chain(self.access.values_mut()) {
            if let Some(right) = grants.remove(&old) {
                grants.insert(new.clone(), right);
            }
        }
        self.moves.push((old.clone(), new.clone()));
        if let Some(archive) = self.conversations.get_mut() {
            archive.relocate(&old, &new);
        }
        #[cfg(feature = "verified-search")]
        {
            self.working.relocate(&old, &new, &target);
            self.episodes.relocate(&old, &new, &target);
            self.resources.detach(&old);
            self.controls.detach(&old);
        }
    }
}
#[cfg(feature = "verified-search")]
impl Session<'_> {
    pub(super) fn move_project(
        &mut self,
        merge: bool,
        args: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        use serde_json::{json, Value};
        let argument = |key: &str| {
            args[key]
                .as_str()
                .filter(|v| valid(v) && !v.contains([':', '/', '\\']) && clean(v) == *v)
                .map(str::to_owned)
        };
        let source = argument(if merge { "source" } else { "old_name" }).ok_or("Invalid source")?;
        let target = argument(if merge { "target" } else { "new_name" }).ok_or("Invalid target")?;
        let old = Scope::Project(source.clone());
        let new = Scope::Project(target.clone());
        if !self.allowed(&old, true) || !self.allowed(&new, true) {
            return Err("Project access denied".into());
        }
        let state = &self.vault.state;
        let path = args["new_path"].as_str().map(str::to_owned);
        if state.aliases.contains_key(&source)
            || state.aliases.contains_key(&target)
            || (source == target && (merge || path.is_none()))
        {
            return Err("Ambiguous move".into());
        }
        let mut scopes = self.vault.scopes()?;
        scopes.extend(self.vault.conversations()?.scopes());
        if !scopes.contains(&old) || (source != target && scopes.contains(&new) != merge) {
            return Err("Project not found or destination occupied".into());
        }
        if source != target && (state.legacy.bound(&old) || state.legacy.bound(&new)) {
            return Err("Finish legacy import before moving projects".into());
        }
        if merge
            && state
                .access
                .values()
                .chain(state.limits.values())
                .any(|rights| rights.get(&old) != rights.get(&new))
        {
            return Err("Cannot merge different access policies".into());
        }
        if let Some(raw) = &path {
            let root = std::path::PathBuf::from(raw.to_lowercase());
            if !root.is_absolute()
                || root.parent().is_none()
                || raw.split('/').any(|p| matches!(p, ".." | "."))
                || state.projects.iter().any(|(name, (dir, _))| {
                    let prior = std::path::PathBuf::from(dir.to_lowercase());
                    *name != source
                        && !dir.is_empty()
                        && (prior.starts_with(&root) || root.starts_with(prior))
                })
            {
                return Err("Unsafe project root".into());
            }
        }
        let mut cards = Vec::new();
        for kind in ["task_handoff", "task_history"] {
            let prefix = format!("{kind}:v1:{source}:");
            for key in state.cards.keys() {
                if let Some(task) = key.strip_prefix(&prefix) {
                    let dest = format!("{kind}:v1:{target}:{task}");
                    if dest != *key && state.cards.contains_key(&dest) {
                        return Err("Task name collision".into());
                    }
                    cards.push((key.clone(), dest));
                }
            }
        }
        let mut notes = Vec::new();
        for (i, raw) in state.notes.iter().enumerate() {
            let mut item: Value = serde_json::from_str(raw)?;
            if item["project"] == source {
                item["project"] = json!(target);
                notes.push((i, item.to_string()));
            }
        }
        let preview = args["dry_run"] == true;
        let count = state
            .records
            .values()
            .filter(|versions| versions.last().is_some_and(|m| m.scope == old))
            .count();
        let report = json!({"source":source,"target":target,"memories":count,"note_versions":notes.len(),"cards":cards.len(),"dry_run":preview});
        if !preview {
            self.vault.append(Event::Move(Move {
                source,
                target,
                path,
                notes,
                cards,
            }))?;
        }
        Ok(report)
    }
}
