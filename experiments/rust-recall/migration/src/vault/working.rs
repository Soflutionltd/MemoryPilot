use super::*;
use serde_json::{json, Value};

#[derive(Default)]
pub(super) struct Working(Vec<Item>);
struct Item {
    key: Option<(String, String)>,
    scope: Scope,
    body: Value,
}
const FILTERS: [&str; 3] = ["session_id", "thread_id", "window_id"];

impl Session<'_> {
    pub(super) fn working(
        &mut self,
        action: &str,
        args: &Value,
        scope: Option<Scope>,
    ) -> Result<Value> {
        let shared = args["shared"] == true;
        let writing = action != "recall_working";
        let project = scope.clone().unwrap_or(Scope::Global);
        if !self.allowed(&project, writing) && (scope.is_some() || action == "remember_working") {
            return Err("Unavailable notebook".into());
        }
        let key = match (shared, args["notebook"].as_str()) {
            (true, None) => None,
            (false, None) if action == "remember_working" => Some((self.app.clone(), new_id()?)),
            (false, Some(id)) => {
                let key = Some((self.app.clone(), id.into()));
                if !self
                    .vault
                    .state
                    .working
                    .0
                    .iter()
                    .any(|i| i.key == key && self.allowed(&i.scope, false))
                {
                    return Err("Unknown notebook".into());
                }
                key
            }
            _ => return Err("Specify one notebook or shared=true".into()),
        };
        let matches = |item: &Item| {
            item.key == key
                && FILTERS
                    .iter()
                    .all(|field| args[*field].is_null() || item.body[*field] == args[*field])
        };
        let items = &self.vault.state.working.0;
        if action == "remember_working" {
            let content = args["content"].as_str().ok_or("Missing note")?;
            if clean(content) != content
                || restricted("note", content)
                || content.chars().count() > 4000
            {
                return Err("Invalid working note".into());
            }
            let mut body = json!({"id":new_id()?,"content":content,"project":args["project"],"importance":args["importance"].as_u64().unwrap_or(3),"tags":args.get("tags").cloned().unwrap_or(json!([])),"created_at":now()});
            for field in FILTERS {
                body[field] = args[field].clone();
            }
            if items.len() >= 256 {
                return Err("Working memory is full. Clear temporary notes explicitly.".into());
            }
            let items = &mut self.vault.state.working.0;
            items.push(Item {
                key: key.clone(),
                scope: project,
                body: body.clone(),
            });
            if let Some((_, id)) = key {
                body["notebook"] = json!(id);
            }
            return Ok(body);
        }
        if action == "clear_working" {
            let all = args["all"] == true;
            if all == (scope.is_some() || FILTERS.iter().any(|k| !args[*k].is_null())) {
                return Err("Choose all or a specific scope".into());
            }
            let indices = items
                .iter()
                .enumerate()
                .filter(|(_, i)| {
                    matches(i)
                        && scope.as_ref().is_none_or(|s| s == &i.scope)
                        && self.allowed(&i.scope, true)
                })
                .map(|(index, _)| index)
                .collect::<Vec<_>>();
            for &index in indices.iter().rev() {
                self.vault.state.working.0.remove(index);
            }
            let remaining = self
                .vault
                .state
                .working
                .0
                .iter()
                .filter(|i| i.key == key && self.allowed(&i.scope, false))
                .count();
            return Ok(json!({"removed":indices.len(),"remaining":remaining}));
        }
        let query = args["query"].as_str().unwrap_or_default().to_lowercase();
        let words = query
            .split_whitespace()
            .filter(|w| {
                w.len() >= 3 && !matches!(*w, "the" | "and" | "for" | "with" | "pour" | "les")
            })
            .collect::<Vec<_>>();
        let mut ranked = items
            .iter()
            .rev()
            .filter(|i| {
                matches(i)
                    && (i.scope == project || i.scope == Scope::Global)
                    && self.allowed(&i.scope, false)
            })
            .filter_map(|i| {
                let text = format!("{} {}", i.body["content"], i.body["tags"]).to_lowercase();
                let hits = words.iter().filter(|w| text.contains(**w)).count();
                (words.is_empty() || hits > 0).then_some((
                    hits,
                    i.body["importance"].as_u64(),
                    &i.body,
                ))
            })
            .collect::<Vec<_>>();
        ranked.sort_by_key(|r| std::cmp::Reverse((r.0, r.1)));
        let items = ranked
            .into_iter()
            .take(args["limit"].as_u64().unwrap_or(10).min(50) as usize)
            .map(|r| r.2)
            .collect::<Vec<_>>();
        Ok(json!({"count":items.len(),"items":items}))
    }
}
impl Working {
    pub(super) fn relocate(&mut self, old: &Scope, new: &Scope, name: &str) {
        for item in &mut self.0 {
            if &item.scope == old {
                item.scope.clone_from(new);
                item.body["project"] = json!(name);
            }
        }
    }
}
