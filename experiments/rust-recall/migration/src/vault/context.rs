use super::*;
use serde_json::{json, Value};

#[derive(Default)]
pub(super) struct Episodes(BTreeMap<String, Episode>);
struct Episode {
    scope: Scope,
    sources: Vec<String>,
    children: Vec<String>,
    body: Value,
    vector: Option<Vec<u8>>,
    revisions: BTreeMap<String, u64>,
}
impl Episodes {
    pub(super) fn freeze(&mut self, records: &BTreeMap<String, Vec<Memory>>) {
        for episode in self.0.values_mut() {
            for id in &episode.sources {
                if let Some(record) = records.get(id).and_then(|versions| versions.last()) {
                    episode.revisions.insert(id.clone(), record.revision);
                }
            }
        }
    }
    pub(super) fn vector(&self, id: &str) -> Option<Vec<u8>> {
        self.0.get(id)?.vector.clone()
    }
    pub(super) fn same(&self, scopes: &BTreeSet<Scope>, summaries: &[rollup::Summary]) -> bool {
        self.0
            .values()
            .filter(|e| scopes.contains(&e.scope))
            .count()
            == summaries.len()
            && summaries.iter().all(|s| self.0.contains_key(&s.id))
    }
    pub(super) fn replace(&mut self, scopes: BTreeSet<Scope>, summaries: Vec<rollup::Summary>) {
        self.0.retain(|_, e| !scopes.contains(&e.scope));
        for row in summaries {
            let sources = row
                .sources
                .iter()
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            let body = json!({"id":row.id,"project":project_name(&row.scope),"title":row.title,"summary":row.summary,"level":row.level,"start_at":row.start,"end_at":row.end,"created_at":row.created,"updated_at":row.created,"memory_count":row.count,"salience":row.salience,"source_ids":sources,"child_ids":row.children,"entities":row.entities});
            self.0.insert(
                row.id,
                Episode {
                    scope: row.scope,
                    sources,
                    children: row.children,
                    body,
                    vector: Some(row.vector),
                    revisions: row.sources.into_iter().collect(),
                },
            );
        }
    }
}
impl Episodes {
    pub(super) fn read(&mut self, base: &Transfer, table: &Relation) -> Result<()> {
        base.visit(table,|row|{
        let get=|key|->Result<&Cell>{Ok(&row[column(table,key)?])};
        let id=text(get("id")?)?;
        let sources:Vec<String>=serde_json::from_str(text(get("source_ids")?)?)?;
        let children:Vec<String>=serde_json::from_str(text(get("child_ids")?)?)?;
        let scope=scope(get("project")?)?;
        let mut body=json!({"id":id,"source_ids":sources,"child_ids":children,"project":project_name(&scope)});
        for key in ["level","title","summary","start_at","end_at","created_at","updated_at"]{body[key]=json!(clean(text(get(key)?)?));}
        body["entities"]=serde_json::from_str(&clean(text(get("entities")?)?))?;
        for key in ["memory_count","salience"]{body[key]=match get(key)?{Cell::Int(n)=>json!(n),Cell::RealBits(n)=>json!(f64::from_bits(*n)),_=>return Err("Invalid episode field".into())};}
        let vector=match get("embedding")? {
            Cell::Blob(bytes)=>Some(bytes.clone()),Cell::Null=>None,_=>return Err("Invalid episode vector".into())
        };
        if self.0.insert(id.into(),Episode{scope,sources,children,body,vector,revisions:BTreeMap::new()}).is_some(){return Err("Duplicate episode".into());}
        Ok(())
    })
    }
}
fn project_name(scope: &Scope) -> Option<&str> {
    match scope {
        Scope::Project(name) => Some(name),
        Scope::Global => None,
    }
}
impl Session<'_> {
    fn visible_episode(&self, e: &Episode, depth: usize) -> bool {
        if depth > 2
            || !self.allowed(&e.scope, false)
            || (e.sources.is_empty() && e.children.is_empty())
        {
            return false;
        }
        e.sources.iter().all(|id| {
            self.get(id).is_some_and(|m| {
                m.reliable()
                    && m.scope == e.scope
                    && e.revisions.get(id).is_none_or(|r| *r == m.revision)
            })
        }) && e.children.iter().all(|id| {
            self.vault
                .state
                .episodes
                .0
                .get(id)
                .is_some_and(|c| c.scope == e.scope && self.visible_episode(c, depth + 1))
        })
    }
    fn drill(&self, root: &Episode) -> Result<Vec<Value>> {
        if !self.visible_episode(root, 0) {
            return Err("Episode unavailable".into());
        }
        let mut pending = vec![root];
        let mut seen = BTreeSet::new();
        let mut rows = Vec::new();
        while let Some(node) = pending.pop() {
            for id in &node.sources {
                if seen.insert(id) {
                    rows.push(mcp::document(self.get(id).ok_or("Source expired")?));
                }
            }
            for child in &node.children {
                pending.push(
                    self.vault
                        .state
                        .episodes
                        .0
                        .get(child)
                        .ok_or("Missing child")?,
                );
            }
        }
        Ok(rows)
    }
    pub(super) fn recall_episode(
        &self,
        args: &Value,
        filter: Option<&Scope>,
        engine: Option<&rust_recall_lab::VerifiedEngine>,
    ) -> Result<Value> {
        let query = args["query"].as_str().ok_or("Missing query")?;
        if query.len() > 4096 || query.trim().is_empty() {
            return Err("Invalid query".into());
        }
        let terms = query
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| t.len() >= 3)
            .map(str::to_ascii_lowercase)
            .filter(|t| {
                !matches!(
                    t.as_str(),
                    "the"
                        | "and"
                        | "for"
                        | "with"
                        | "what"
                        | "when"
                        | "pour"
                        | "les"
                        | "des"
                        | "une"
                )
            })
            .collect::<Vec<_>>();
        let mut vector = None;
        let mut hits = Vec::new();
        for e in self
            .vault
            .state
            .episodes
            .0
            .values()
            .filter(|e| filter.is_none_or(|s| &e.scope == s) && self.visible_episode(e, 0))
        {
            let body = &e.body;
            let haystack = format!("{} {} {}", body["title"], body["summary"], body["entities"])
                .to_ascii_lowercase();
            let lexical = terms
                .iter()
                .filter(|t| haystack.contains(t.as_str()))
                .count() as f64
                / terms.len().max(1) as f64;
            let mut dense = 0.0;
            if let (Some(model), Some(bytes)) =
                (engine, e.vector.as_ref().filter(|v| v.len() == 772))
            {
                if vector.is_none() {
                    vector = Some(model.query_vector(query)?);
                }
                dense = maintenance::cosine(vector.as_deref().ok_or("Missing vector")?, bytes)?
                    .max(0.0) as f64;
            }
            if dense == 0.0 && lexical == 0.0 {
                continue;
            }
            let score = 0.7 * dense
                + 0.3 * lexical
                + (body["salience"].as_f64().ok_or("Invalid salience")? / 10.0).min(0.15);
            let mut sources = vec!["episodic"];
            if dense > 0.0 {
                sources.push("episodic_vector");
            }
            if lexical > 0.0 {
                sources.push("episodic_lexical");
            }
            hits.push((score, e, sources));
        }
        hits.sort_by(|a, b| b.0.total_cmp(&a.0));
        let mut episodes = Vec::new();
        for (score, e, sources) in hits
            .into_iter()
            .take(args["limit"].as_u64().unwrap_or(5).min(20) as usize)
        {
            if !self.visible_episode(e, 0) {
                continue;
            }
            let mut row =
                json!({"episode":e.body,"score":(score*1000.0).round()/1000.0,"sources":sources});
            if args["drill_down"] == true {
                row["memories"] = json!(self.drill(e)?);
            }
            episodes.push(row);
        }
        Ok(json!({"query":query,"count":episodes.len(),"episodes":episodes}))
    }
    pub(super) fn episodes(&self, args: &Value, filter: Option<&Scope>) -> Result<Value> {
        let episodes = &self.vault.state.episodes.0;
        if let Some(id) = args["id"].as_str() {
            let episode = episodes
                .get(id)
                .filter(|e| self.visible_episode(e, 0))
                .ok_or("Unavailable episode")?;
            return Ok(json!({"episode":episode.body,"memories":self.drill(episode)?}));
        }
        let mut list = episodes
            .values()
            .filter(|e| {
                filter.is_none_or(|s| &e.scope == s)
                    && args["level"].as_str().is_none_or(|l| e.body["level"] == l)
                    && self.visible_episode(e, 0)
            })
            .map(|e| &e.body)
            .collect::<Vec<_>>();
        list.sort_by_key(|e| std::cmp::Reverse(e["end_at"].as_str()));
        list.truncate(args["limit"].as_u64().unwrap_or(20) as usize);
        Ok(json!({"count":list.len(),"episodes":list}))
    }
    pub(super) fn describe(&self, m: &Memory) -> Value {
        let mut body = mcp::document(m);
        if let Some(d) = self.vault.state.details.get(&m.id) {
            body["importance"] = json!(d.importance);
            body["tags"] = json!(d.tags);
            body["source"] = json!(d.source);
            body["created_at"] = json!(d.created);
            body["updated_at"] = json!(d.updated);
        }
        body
    }
    pub(super) fn context(
        &mut self,
        action: &str,
        args: &Value,
        filter: Option<Scope>,
    ) -> Result<Value> {
        if filter.as_ref().is_some_and(|s| !self.allowed(s, false)) {
            return Err("Unknown project".into());
        }
        if args["mode"]
            .as_str()
            .is_some_and(|mode| !matches!(mode, "safe" | "default" | "full"))
        {
            return Err("Invalid mode".into());
        }
        let mut response = json!({"mode":"safe","project":filter.as_ref().and_then(project_name),"memories":[],"omitted":0});
        if let Some(prompt) = self.prompt(filter.as_ref().unwrap_or(&Scope::Global)) {
            response["global_prompt"] = json!(prompt);
        }
        if args["notebook"].is_string() || args["shared"] == true {
            response["working"] = self.working("recall_working", args, filter.clone())?;
        }
        if args["episodes_only"] == true {
            return self.episodes(args, filter.as_ref());
        }
        let hints = args["hints"].as_str().unwrap_or_default().to_lowercase();
        let mut rows = Vec::new();
        for m in self.list(false).filter(|m| {
            m.reliable()
                && (m.scope == Scope::Global || Some(&m.scope) == filter.as_ref())
                && m.kind != "transcript"
        }) {
            let d = self.vault.state.details.get(&m.id);
            let pinned = d.is_some_and(|d| d.tags.contains("pinned"));
            let importance = d.map_or(3, |d| d.importance);
            let text = m.content.to_lowercase();
            let hits = hints
                .split_whitespace()
                .filter(|w| w.len() > 2 && text.contains(*w))
                .count();
            let feedback = if let Some(d) = d {
                let meta: Value = serde_json::from_str(&d.meta)?;
                let f = &meta["native_feedback"];
                f["positive"]
                    .as_i64()
                    .unwrap_or(0)
                    .cmp(&f["negative"].as_i64().unwrap_or(0))
            } else {
                std::cmp::Ordering::Equal
            };
            let score = (
                pinned,
                importance >= 5,
                hits,
                m.kind == "preference",
                importance,
                feedback,
                d.map(|d| d.updated.as_str()),
            );
            rows.push((score, m));
        }
        rows.sort_by_key(|r| std::cmp::Reverse(r.0));
        let budget = if args["compact"]
            .as_bool()
            .unwrap_or_else(|| self.preference("compact_default") == Some("true"))
        {
            8192
        } else if action == "get_project_brain" {
            args["max_tokens"].as_u64().unwrap_or(2048).min(32768) as usize
        } else {
            32768
        };
        let mut remaining = budget
            .checked_sub(response.to_string().len() + 16)
            .ok_or("Requested context budget is too small")?;
        let mut records = Vec::new();
        let total = rows.len();
        for ((pinned, _, matches, ..), m) in rows {
            let mut row = json!({"id":m.id,"kind":m.kind,"project":project_name(&m.scope),"content":m.content});
            if args["explain"] == true {
                row["reason"] = json!({"pinned":pinned,"matching_words":matches});
            }
            let size = row.to_string().len() + 1;
            if size <= remaining {
                remaining -= size;
                records.push(row);
            }
        }
        response["omitted"] = json!(total - records.len());
        response["memories"] = Value::Array(records);
        Ok(response)
    }
    pub(super) fn export(
        &self,
        action: &str,
        args: &Value,
        filter: Option<&Scope>,
    ) -> Result<Value> {
        let keys = ["session_id", "thread_id", "window_id"];
        let session = action == "export_session";
        if session && keys.iter().all(|k| args[*k].is_null()) {
            return Err("Specify a session".into());
        }
        let mut rows = Vec::new();
        for m in self
            .list(false)
            .filter(|m| filter.is_none_or(|s| m.scope == *s))
        {
            if session {
                let Some(details) = self.vault.state.details.get(&m.id) else {
                    continue;
                };
                let meta: Value = serde_json::from_str(&details.meta)?;
                if keys
                    .iter()
                    .any(|k| !args[*k].is_null() && args[*k] != meta[*k])
                {
                    continue;
                }
            }
            rows.push(self.describe(m));
        }
        rows.sort_by_key(|r| r["created_at"].as_str().map(String::from));
        match args["format"].as_str().unwrap_or("markdown") {
            "json" => Ok(Value::Array(rows)),
            "markdown" => {
                let mut md = if session {
                    format!("---\ncount: {}\n---\n\n# Session\n", rows.len())
                } else {
                    "# MemoryPilot\n".into()
                };
                for row in rows {
                    md.push_str(&format!(
                        "\n## {} ({})\n\n",
                        row["kind"].as_str().ok_or("Missing kind")?,
                        row["id"].as_str().ok_or("Missing id")?
                    ));
                    for line in row["content"].as_str().ok_or("Missing content")?.lines() {
                        md.push_str("    ");
                        md.push_str(line);
                        md.push('\n');
                    }
                }
                Ok(Value::String(md))
            }
            _ => Err("Invalid format".into()),
        }
    }
}
impl Episodes {
    pub(super) fn relocate(&mut self, old: &Scope, new: &Scope, name: &str) {
        for item in self.0.values_mut() {
            if &item.scope == old {
                item.scope.clone_from(new);
                item.body["project"] = json!(name);
            }
        }
    }
}
