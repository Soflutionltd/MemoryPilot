use super::*;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

include!("../../../../../src/parse_since.rs");
fn date(raw: &str) -> Result<DateTime<Utc>> {
    if let Ok(date) = chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        return Ok(date.and_hms_opt(0, 0, 0).ok_or("Date overflow")?.and_utc());
    }
    Ok(DateTime::parse_from_rfc3339(raw)?.to_utc())
}
fn required<'a>(args: &'a Value, k: &str) -> Result<&'a str> {
    args[k]
        .as_str()
        .filter(|s| !s.trim().is_empty() && clean(s) == *s)
        .ok_or_else(|| "Invalid field".into())
}
fn check_note(note: &Value) -> Result<()> {
    required(note, "goal")?;
    required(note, "next")?;
    if note.to_string().len() > 4096
        || note.as_object().is_none_or(|o| {
            o.iter().any(|(k, v)| {
                !matches!(
                    k.as_str(),
                    "goal" | "next" | "decisions" | "open" | "completed"
                ) || v.as_str().is_none_or(|s| {
                    s.chars()
                        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
                        || clean(s) != s
                })
            })
        })
    {
        return Err("Invalid task note".into());
    }
    Ok(())
}
impl State {
    pub(super) fn activity(&mut self, base: &Transfer, table: &Relation) -> Result<()> {
        if table.name == "0.config" {
            base.visit(table, |row| {
                let key = text(&row[column(table, "key")?])?;
                if !key.starts_with("task_handoff:v1:") && !key.starts_with("task_history:v1:") {
                    return Ok(());
                }
                let raw = text(&row[column(table, "value")?])?;
                self.cards.insert(key.into(), raw.into());
                Ok(())
            })?;
        } else if table.name == "0.memory_changes" {
            base.visit(table, |row| {
                let mut item = json!({});
                for key in [
                    "at",
                    "action",
                    "memory_id",
                    "kind",
                    "project",
                    "source",
                    "replaced_by",
                ] {
                    let cell = &row[column(table, key)?];
                    if *cell != Cell::Null {
                        item[key] = json!(clean(text(cell)?));
                    }
                }
                self.changes.push(item);
                Ok(())
            })?;
        }
        Ok(())
    }
}
impl Session<'_> {
    pub(super) fn changes(&self, args: &Value, filter: Option<&Scope>) -> Result<Value> {
        let since = parse_since(
            required(args, "since")?,
            DateTime::<Utc>::from(std::time::SystemTime::now()),
        )?;
        let mut list = Vec::new();
        for change in &self.vault.state.changes {
            if date(required(change, "at")?)? <= since {
                continue;
            }
            let scope = change["project"]
                .as_str()
                .map_or(Scope::Global, |s| Scope::Project(s.into()));
            if !self.allowed(&scope, false)
                || filter.is_some_and(|s| s != &scope)
                || args["agents"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty() && !a.contains(&change["source"]))
            {
                continue;
            }
            let id = required(change, "memory_id")?;
            let mut item = change.clone();
            if let Some(record) = self.get(id).filter(|m| m.scope == scope && !m.archived) {
                item["content"] = json!(record.content.chars().take(200).collect::<String>());
            } else if self.vault.state.reserved.contains(id) && self.get(id).is_none() {
                continue;
            }
            if item["replaced_by"]
                .as_str()
                .is_some_and(|s| self.get(s).is_none())
            {
                item["replaced_by"] = Value::Null;
            }
            list.push(item);
        }
        list.sort_by_key(|r| r["at"].as_str().map(String::from));
        let total = list.len();
        list.truncate(args["limit"].as_u64().unwrap_or(100) as usize);
        Ok(json!({"total":total,"changes":list}))
    }
    pub(super) fn handoff(&mut self, args: &Value, scope: Option<&Scope>) -> Result<Value> {
        let Some(scope @ Scope::Project(project)) = scope else {
            return Err("Missing project".into());
        };
        let task = required(args, "task")?;
        let publishing = args.get("note").is_some();
        if !self.allowed(scope, publishing)
            || project.contains(':')
            || task.contains(':')
            || !valid(task)
            || publishing != args.get("expected_revision").is_some()
        {
            return Err("Invalid task".into());
        }
        let prefix = format!("task_handoff:v1:{project}:");
        let cards = &self.vault.state.cards;
        if matches!(task, "@briefing" | "@active") {
            if publishing || args.get("history").is_some() {
                return Err("Read-only list".into());
            }
            let mut items = Vec::new();
            let today = DateTime::<Utc>::from(std::time::SystemTime::now());
            for (k, v) in cards {
                let Some(name) = k.strip_prefix(&prefix) else {
                    continue;
                };
                let snapshot: Value = serde_json::from_str(v)?;
                if snapshot["origin"]["archived"] == true
                    || today - date(required(&snapshot, "updated_at")?)?
                        > chrono::Duration::days(30)
                {
                    continue;
                }
                check_note(&snapshot["note"])?;
                items.push(json!({"task":name,"note":snapshot["note"],"updated_at":snapshot["updated_at"],"revision":snapshot["revision"]}));
            }
            items.sort_by_key(|v| std::cmp::Reverse(v["updated_at"].as_str().map(String::from)));
            if task == "@active" {
                items.truncate(6);
                return Ok(json!({"active":items}));
            }
            let offset = args["offset"].as_u64().unwrap_or(0) as usize;
            let end = offset.saturating_add(10).min(items.len());
            return Ok(
                json!({"project":project,"active_count":items.len(),"items":items.get(offset..end).unwrap_or_default(),"next_offset":(end<items.len()).then_some(end)}),
            );
        }
        if args.get("offset").is_some()
            || task.starts_with('@')
            || publishing && args.get("history").is_some()
        {
            return Err("Invalid task arguments".into());
        }
        let key = format!("{prefix}{task}");
        let history_key = format!("task_history:v1:{project}:{task}");
        let current = cards
            .get(&key)
            .map(|s| serde_json::from_str::<Value>(s))
            .transpose()?;
        let revision = if let Some(value) = &current {
            check_note(&value["note"])?;
            date(required(value, "updated_at")?)?;
            value["revision"]
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or("Invalid revision")?
        } else {
            0
        };
        let mut previous = cards
            .get(&history_key)
            .map(|s| serde_json::from_str::<Vec<Value>>(s))
            .transpose()?
            .unwrap_or_default();
        for (i, snap) in previous.iter_mut().enumerate() {
            if snap["revision"].as_u64() != revision.checked_sub(i as u64 + 1) {
                return Err("Invalid history".into());
            }
            check_note(&snap["note"])?;
            date(required(snap, "updated_at")?)?;
        }
        if publishing {
            if args["expected_revision"] != revision {
                return Err("Stale revision".into());
            }
            check_note(&args["note"])?;
            let revision = revision.checked_add(1).ok_or("Revision overflow")?;
            let at = now();
            let mut origin = Value::Null;
            if let Some(last) = current {
                origin = last["origin"].clone();
                if origin.is_object() {
                    origin["edited"] = json!(true);
                }
                previous.insert(0, last);
                previous.truncate(4);
            }
            let snapshot =
                json!({"revision":revision,"note":args["note"],"updated_at":at,"origin":origin});
            self.vault.append(Event::Cards(vec![
                (key, snapshot.to_string()),
                (history_key, serde_json::to_string(&previous)?),
            ]))?;
            return Ok(json!({"revision":revision,"project":project,"task":task,"updated_at":at}));
        }
        let snapshot = current.unwrap_or(Value::Null);
        let mut reply = json!({"project":project,"task":task,"revision":revision,"updated_at":snapshot["updated_at"],"note":snapshot["note"]});
        if args["history"] == true {
            for item in &mut previous {
                if let Some(o) = item.as_object_mut() {
                    o.remove("origin");
                }
            }
            reply["previous"] = json!(previous);
        }
        Ok(reply)
    }
    pub(super) fn external(
        &mut self,
        args: &Value,
        filter: Option<Scope>,
        read: bool,
    ) -> Result<Value> {
        let mut pending = Vec::new();
        let today = DateTime::<Utc>::from(std::time::SystemTime::now()).date_naive();
        if read {
            for m in self.list(false).filter(|m| {
                m.kind == "external_request" && filter.as_ref().is_none_or(|s| *s == m.scope)
            }) {
                let details = self
                    .vault
                    .state
                    .details
                    .get(&m.id)
                    .ok_or("Missing request metadata")?;
                let meta: Value = serde_json::from_str(&details.meta)?;
                let mut request = meta["external"].clone();
                if !request.is_object() {
                    continue;
                }
                if request["status"] == "pending" {
                    request["waiting_days"] = json!((today
                        - date(required(&request, "sent_at")?)?.date_naive())
                    .num_days()
                    .max(0));
                } else if args["all"] != true {
                    continue;
                }
                let mut public = json!({"id":m.id,"project":mcp::document(m)["project"]});
                for key in [
                    "destination",
                    "subject",
                    "url",
                    "sent_at",
                    "status",
                    "last_reply_at",
                    "note",
                    "waiting_days",
                ] {
                    if let Some(s) = request[key].as_str() {
                        public[key] = json!(clean(s));
                    }
                }
                public["waiting_days"] = request["waiting_days"].clone();
                pending.push(public);
            }
            pending.sort_by_key(|r| r["sent_at"].as_str().map(String::from));
            return Ok(json!({"count":pending.len(),"requests":pending}));
        }
        let (mut record, mut details) = if let Some(id) = args["id"].as_str() {
            let mut record = self
                .get(id)
                .filter(|m| {
                    m.kind == "external_request"
                        && !m.archived
                        && filter.as_ref().is_none_or(|s| *s == m.scope)
                })
                .ok_or("Request unavailable")?
                .clone();
            record.revision = record.revision.checked_add(1).ok_or("Revision overflow")?;
            (
                record,
                self.vault
                    .state
                    .details
                    .get(id)
                    .ok_or("Missing request details")?
                    .clone(),
            )
        } else {
            (
                Memory {
                    id: new_id()?,
                    kind: "external_request".into(),
                    scope: filter.unwrap_or(Scope::Global),
                    content: String::new(),
                    revision: 1,
                    archived: false,
                    status: None,
                    superseded: false,
                },
                Details {
                    importance: 4,
                    source: self.app.clone(),
                    tags: BTreeSet::from(["external-request".into()]),
                    ..Details::default()
                },
            )
        };
        let mut meta: Value = serde_json::from_str(&details.meta)?;
        if !meta.is_object() {
            return Err("Invalid request".into());
        }
        if record.revision == 1 {
            meta["external"] = json!({"status":"pending","sent_at":now()});
        }
        let request = &mut meta["external"];
        if !request.is_object() {
            return Err("Invalid external request".into());
        }
        for key in [
            "destination",
            "subject",
            "sent_at",
            "details",
            "url",
            "status",
            "last_reply_at",
            "note",
        ] {
            if !args[key].is_null() {
                request[key] = json!(required(args, key)?);
            }
        }
        if !matches!(
            request["status"].as_str(),
            Some("pending" | "answered" | "closed")
        ) {
            return Err("Invalid status".into());
        }
        date(required(request, "sent_at")?)?;
        if let Some(raw) = request["last_reply_at"].as_str() {
            date(raw)?;
        }
        record.content = format!(
            "{}: {} [{}]\n{}\n{}",
            required(request, "destination")?,
            required(request, "subject")?,
            required(request, "status")?,
            request["details"].as_str().unwrap_or_default(),
            request["note"].as_str().unwrap_or_default()
        );
        details.updated = now();
        details.meta = meta.to_string();
        Ok(self.batch(vec![(record, details)])?["results"][0].clone())
    }
}
