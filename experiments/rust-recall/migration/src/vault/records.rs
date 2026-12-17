use super::*;
use serde_json::Value;
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Details {
    pub importance: i64,
    pub tags: BTreeSet<String>,
    pub source: String,
    pub created: String,
    pub updated: String,
    pub meta: String,
}
impl Default for Details {
    fn default() -> Self {
        Self {
            importance: 3,
            tags: BTreeSet::new(),
            source: String::new(),
            created: now(),
            updated: now(),
            meta: "{}".into(),
        }
    }
}
impl Details {
    pub(super) fn from_row(relation: &Relation, row: &[Cell], meta: &Value) -> Result<Self> {
        let field = |k: &str| relation.fields.iter().position(|v| v == k).map(|p| &row[p]);
        let string = |k: &str| -> Result<String> {
            match field(k) {
                None | Some(Cell::Null) => Ok(String::new()),
                Some(cell) => Ok(clean(text(cell)?)),
            }
        };
        let tags = string("tags")?;
        Ok(Self {
            importance: match field("importance") {
                Some(Cell::Int(n)) => *n,
                None | Some(Cell::Null) => 3,
                _ => return Err("Invalid importance".into()),
            },
            tags: if tags.is_empty() {
                BTreeSet::new()
            } else {
                serde_json::from_str(&tags)?
            },
            source: string("source")?,
            created: string("created_at")?,
            updated: string("updated_at")?,
            meta: if meta.is_null() {
                "{}".into()
            } else {
                meta.to_string()
            },
        })
    }
}
impl State {
    pub(super) fn load_project(&mut self, base: &Transfer, relation: &Relation) -> Result<()> {
        match relation.name.as_str() {
            "0.projects" => base.visit(relation, |row| {
                let get = |key| -> Result<&str> {
                    let v = &row[column(relation, key)?];
                    if *v == Cell::Null {
                        Ok("")
                    } else {
                        text(v)
                    }
                };
                self.projects.insert(
                    get("name")?.into(),
                    (get("path")?.into(), clean(get("description")?)),
                );
                Ok(())
            })?,
            "0.project_aliases" => base.visit(relation, |row| {
                if text(&row[column(relation, "kind")?])? == "name" {
                    self.aliases.insert(
                        text(&row[column(relation, "alias")?])?.into(),
                        text(&row[column(relation, "project")?])?.into(),
                    );
                }
                Ok(())
            })?,
            _ => {}
        }
        Ok(())
    }
}
#[cfg(feature = "verified-search")]
mod actions {
    use super::*;
    use serde_json::json;
    impl Session<'_> {
        pub(in crate::vault) fn selected(&self, args: &Value) -> Result<Option<Scope>> {
            let projects = &self.vault.state.projects;
            let named = args["project"].as_str().map(|name| {
                self.vault
                    .state
                    .aliases
                    .get(name)
                    .map_or(name, String::as_str)
            });
            let dir = args["working_dir"].as_str().map(std::path::Path::new);
            let mut matched = None;
            if let Some(dir) = dir {
                if !dir.is_absolute()
                    || dir
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                {
                    return Err("Invalid project path".into());
                }
                let mut options = projects
                    .iter()
                    .filter(|(_, (root, _))| !root.is_empty() && dir.starts_with(root));
                let best = options
                    .clone()
                    .map(|(_, (root, _))| root.len())
                    .max()
                    .ok_or("Unknown project")?;
                let mut roots = options.by_ref().filter(|(_, (root, _))| root.len() == best);
                let name = roots.next().ok_or("Unknown project")?.0.as_str();
                if roots.next().is_some() || named.is_some_and(|s| s != name) {
                    return Err("Ambiguous project".into());
                }
                matched = Some(name);
            }
            Ok(named
                .or(matched)
                .map(|s| Scope::Project(s.into()))
                .or_else(|| args.get("project").map(|_| Scope::Global)))
        }
        pub(in crate::vault) fn project_command(
            &mut self,
            action: &str,
            args: &Value,
        ) -> Result<Value> {
            let key = if action == "register_project" {
                "name"
            } else {
                "project"
            };
            let name = args[key].as_str().ok_or("Missing project")?;
            let scope = Scope::Project(name.into());
            if !valid(name)
                || !self.allowed(&scope, true)
                || self.vault.state.aliases.contains_key(name)
            {
                return Err("Invalid project".into());
            }
            if action == "register_project" {
                let path = args["path"].as_str().unwrap_or_default();
                let description = args["description"].as_str().unwrap_or_default();
                // Routing is lexical only. Never dereference a client path.
                let normalized = std::path::PathBuf::from(path.to_lowercase());
                if !path.is_empty()
                    && (normalized.parent().is_none()
                        || self.vault.state.projects.values().any(|(root, _)| {
                            let prior = std::path::PathBuf::from(root.to_lowercase());
                            !root.is_empty()
                                && (normalized.starts_with(&prior)
                                    || prior.starts_with(&normalized))
                        }))
                {
                    return Err("Overlapping project root".into());
                }
                if (!path.is_empty()
                    && (!std::path::Path::new(path).is_absolute()
                        || path.split('/').any(|p| p == "..")))
                    || clean(description) != description
                    || self.vault.state.projects.contains_key(name)
                {
                    return Err("Invalid or existing project".into());
                }
                self.vault.append(Event::Project {
                    name: name.into(),
                    path: path.into(),
                    description: description.into(),
                })?;
            } else {
                let alias = args["alias"].as_str().ok_or("Missing alias")?;
                let state = &self.vault.state;
                if !valid(alias)
                    || !state.projects.contains_key(name)
                    || state.projects.contains_key(alias)
                    || state.aliases.contains_key(alias)
                    || self.vault.scopes()?.contains(&Scope::Project(alias.into()))
                    || !self.allowed(&Scope::Project(alias.into()), true)
                {
                    return Err("Invalid or reserved alias".into());
                }
                self.vault.append(Event::Alias {
                    name: name.into(),
                    alias: alias.into(),
                })?;
            }
            Ok(json!({"project":name,"ok":true}))
        }
        pub(in crate::vault) fn batch(&mut self, items: Vec<(Memory, Details)>) -> Result<Value> {
            self.indexed_batch(items, None)
        }
        pub(in crate::vault) fn indexed_batch(
            &mut self,
            items: Vec<(Memory, Details)>,
            model: Option<&rust_recall_lab::VerifiedEngine>,
        ) -> Result<Value> {
            let mut ids = BTreeSet::new();
            let mut deadlines = Vec::new();
            if items.is_empty() {
                return Err("Invalid batch size".into());
            }
            for (m, details) in &items {
                if !ids.insert(m.id.clone())
                    || !self.allowed(&m.scope, true)
                    || !permitted(&m.scope)
                    || !valid(&m.kind)
                    || restricted(&m.kind, &m.content)
                    || m.content.trim().is_empty()
                    || m.content.len() > 65536
                    || clean(&m.content) != m.content
                    || !(1..=5).contains(&details.importance)
                {
                    return Err("Invalid or unauthorized record".into());
                }
                if self.vault.state.reserved.contains(&m.id) {
                    let previous = self.get(&m.id).ok_or("Unavailable record")?;
                    if !self.allowed(&previous.scope, true)
                        || previous.revision.checked_add(1) != Some(m.revision)
                    {
                        return Err("Stale revision".into());
                    }
                } else if m.revision != 1 {
                    return Err("Invalid initial revision".into());
                } else if let Some(raw) =
                    serde_json::from_str::<Value>(&details.meta)?["_expires_at"].as_str()
                {
                    let date = chrono::DateTime::parse_from_rfc3339(raw)?.to_utc();
                    if date <= chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now()) {
                        return Err("Expiration must be in the future".into());
                    }
                    deadlines.push((m.id.clone(), std::time::SystemTime::from(date)));
                }
            }
            let entries = items
                .iter()
                .map(|(m, _)| json!({"id":m.id,"revision":m.revision,"archived":m.archived}))
                .collect::<Vec<_>>();
            let app = self.app.clone();
            let mut queue = items.into_iter();
            let mut events = Vec::new();
            let mut deadlines = deadlines.into_iter().collect::<BTreeMap<_, _>>();
            while queue.len() > 0 {
                let items = queue.by_ref().take(500).collect::<Vec<_>>();
                let times = items
                    .iter()
                    .filter_map(|(m, _)| deadlines.remove_entry(&m.id))
                    .collect::<Vec<_>>();
                let mut vectors = Vec::new();
                if let Some(engine) = model {
                    for (m, _) in &items {
                        if m.reliable() {
                            vectors.push((
                                m.id.clone(),
                                m.revision,
                                engine.document_vector(&m.content)?,
                            ));
                        }
                    }
                }
                events.push(if times.is_empty() {
                    Event::Batch {
                        app: app.clone(),
                        items,
                    }
                } else {
                    Event::TimedBatch {
                        app: app.clone(),
                        items,
                        deadlines: times,
                    }
                });
                if !vectors.is_empty() {
                    events.push(Event::Embeddings(vectors));
                }
            }
            self.vault.append_many(events)?;
            Ok(json!({"count":entries.len(),"results":entries}))
        }
        pub(in crate::vault) fn addition(&self, args: &Value) -> Result<(Memory, Details)> {
            let kind = args["kind"].as_str().unwrap_or("fact");
            let content = args["content"].as_str().ok_or("Missing content")?;
            let scope = self.selected(args)?.unwrap_or(Scope::Global);
            let mut meta = json!({});
            for key in ["session_id", "thread_id", "window_id"] {
                if let Some(value) = args[key].as_str() {
                    meta[key] = json!(value);
                }
            }
            if let Some(raw) = args["expires_at"].as_str() {
                meta["_expires_at"] = json!(chrono::DateTime::parse_from_rfc3339(raw)?
                    .to_utc()
                    .to_rfc3339());
            }
            if !args["metadata"].is_null() {
                return Err("Unsupported metadata".into());
            }
            let tags = args.get("tags").cloned().unwrap_or(json!([]));
            if let Some(reported) = args["source"].as_str() {
                meta["declared_source"] = json!(clean(reported));
            }
            let details = Details {
                tags: serde_json::from_value(tags)?,
                source: self.app.clone(),
                importance: args["importance"].as_i64().unwrap_or(3),
                meta: meta.to_string(),
                ..Details::default()
            };
            Ok((
                Memory {
                    id: new_id()?,
                    kind: kind.into(),
                    scope,
                    content: content.into(),
                    revision: 1,
                    archived: false,
                    status: None,
                    superseded: false,
                },
                details,
            ))
        }
        pub(in crate::vault) fn lifecycle(&mut self, name: &str, args: &Value) -> Result<Value> {
            let id = args["id"].as_str().ok_or("Missing id")?;
            let mut m = self
                .get(id)
                .filter(|m| !m.archived)
                .ok_or("Unavailable")?
                .clone();
            let mut details = self
                .vault
                .state
                .details
                .get(id)
                .cloned()
                .unwrap_or_default();
            let mut meta: Value = serde_json::from_str(&details.meta)?;
            if !meta.is_object() {
                return Err("Invalid metadata".into());
            }
            match name {
                "pin_memory" => {
                    details.tags.insert("pinned".into());
                }
                "unpin_memory" => {
                    details.tags.remove("pinned");
                }
                "unsupersede" => {
                    if !m.superseded {
                        return Err("Not superseded".into());
                    }
                    m.superseded = false;
                    details.tags.remove("superseded");
                    details.tags.insert("unsuperseded".into());
                    if let Some(n) = meta["importance_before_supersede"].as_i64() {
                        details.importance = n;
                    }
                    meta["superseded_by"] = Value::Null;
                    meta["unsuperseded"] = json!(true);
                }
                "resolve_memory" => {
                    let status = args["status"].as_str().ok_or("Missing status")?;
                    m.status = match status {
                        "open" => None,
                        "resolved" | "verified" | "unverified" => Some(status.into()),
                        _ => return Err("Invalid status".into()),
                    };
                    meta["status"] = json!(m.status);
                    for k in ["commit", "note"] {
                        meta[k] = if status == "open" {
                            Value::Null
                        } else {
                            args[k].clone()
                        };
                    }
                }
                "rate_memory" | "rate_skill" => {
                    if name == "rate_memory" && self.selected(args)?.as_ref() != Some(&m.scope) {
                        return Err("Invalid project".into());
                    }
                    if name == "rate_skill" && m.kind != "skill" {
                        return Err("Not a skill".into());
                    }
                    let vote = args[if name == "rate_skill" {
                        "success"
                    } else {
                        "useful"
                    }]
                    .as_bool();
                    let key = "native_feedback";
                    if args["reset"] == true && vote.is_none() {
                        meta[key] = Value::Null;
                    } else if let Some(vote) = vote.filter(|_| args["reset"] != true) {
                        let field = if vote { "positive" } else { "negative" };
                        meta[key][field] = json!(meta[key][field]
                            .as_u64()
                            .unwrap_or(0)
                            .checked_add(1)
                            .ok_or("Feedback overflow")?);
                        meta[key]["note"] = args["note"].clone();
                        if name == "rate_skill" {
                            let count = if vote { "used" } else { "failed" };
                            meta[count] = json!(meta[count]
                                .as_u64()
                                .unwrap_or(0)
                                .checked_add(1)
                                .ok_or("Feedback overflow")?);
                            meta["last_note"] = args["note"].clone();
                            meta["last_used"] = json!(now());
                            details.importance =
                                super::super::skills::feedback_importance(&meta).into();
                        }
                    } else {
                        return Err("Expected a vote or reset".into());
                    }
                }
                _ => return Err("Invalid action".into()),
            }
            m.revision = m.revision.checked_add(1).ok_or("Revision overflow")?;
            details.updated = now();
            details.meta = meta.to_string();
            let mut reply = json!({"id":id,"revision":m.revision,"pinned":details.tags.contains("pinned"),"status":m.status,"superseded":m.superseded});
            if name == "rate_skill" {
                reply["reliability"] = json!(super::super::skills::reliability(&meta));
            }
            if matches!(name, "rate_memory" | "rate_skill") {
                reply["feedback"] = meta["native_feedback"].clone();
                if let Some(obj) = reply["feedback"].as_object_mut() {
                    obj.remove("note");
                }
            }
            self.batch(vec![(m, details)])?;
            Ok(reply)
        }
    }
}
