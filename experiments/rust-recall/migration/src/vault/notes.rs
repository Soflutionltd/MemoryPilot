use super::*;
use serde_json::{json, Value};

fn field<'a>(item: &'a Value, name: &str) -> Result<&'a str> {
    item[name].as_str().ok_or("Invalid note field".into())
}
fn project(name: &str) -> Scope {
    if name.is_empty() {
        Scope::Global
    } else {
        Scope::Project(name.into())
    }
}
fn decode(raw: &str) -> Result<Value> {
    let note: Value = serde_json::from_str(raw)?;
    for key in ["id", "project", "title", "body"] {
        field(&note, key)?;
    }
    note["revision"].as_u64().ok_or("Invalid note revision")?;
    Ok(note)
}
impl State {
    pub(super) fn load_notes(&mut self, base: &Transfer, relation: &Relation) -> Result<()> {
        let id = column(relation, "id")?;
        let revision = column(relation, "revision")?;
        let document = column(relation, "document")?;
        base.visit(relation, |row| {
            let raw = text(&row[document])?;
            let note = decode(raw)?;
            if note["id"] != text(&row[id])?
                || !matches!(row[revision],Cell::Int(n) if note["revision"]==n)
            {
                return Err("Invalid notebook reference".into());
            }
            self.notes.push(raw.into());
            Ok(())
        })
    }
}
impl Session<'_> {
    /// Local owner edits use a separate channel. Agents cannot replace existing notes.
    pub fn notes(&mut self, args: &Value) -> Result<Value> {
        let action = field(args, "action")?;
        if action == "create" {
            let title = field(args, "title")?;
            let body = field(args, "body")?;
            let name = if args.get("project").is_some() {
                field(args, "project")?.trim()
            } else {
                ""
            };
            if !self.allowed(&project(name), true)
                || name.len() > 120
                || title.len() > 240
                || body.len() > 65536
                || title.trim().is_empty()
                || body.trim().is_empty()
                || [title, body, name]
                    .iter()
                    .any(|s| s.contains('\0') || clean(s) != *s)
            {
                return Err("Invalid or unauthorized note".into());
            }
            let id = new_id()?;
            let now =
                chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now()).to_rfc3339();
            let note = json!({"id":id,"project":name,"title":title,"body":body,"revision":1,"created":now,"updated":now,"pinned":false,"archived":false,"revisit":null,"source":null});
            self.vault.append(Event::Note(note.to_string()))?;
            return Ok(json!({"id":id,"title":title,"project":name}));
        }
        if !matches!(action, "list" | "read") {
            return Err("Unsupported note operation".into());
        }
        let mut seen = BTreeSet::new();
        let mut notes = Vec::new();
        let mut total = 0;
        let offset = args["offset"].as_u64().unwrap_or(0);
        let limit = args["limit"].as_u64().unwrap_or(5).clamp(1, 10);
        let query = args["query"].as_str().unwrap_or_default().to_lowercase();
        let mut current_scope = None;
        for raw in self.vault.state.notes.iter().rev() {
            let mut item = decode(raw)?;
            let id = field(&item, "id")?;
            let name = field(&item, "project")?;
            let scope = project(name);
            if action == "read" {
                if field(args, "id")? != id {
                    continue;
                }
                let latest = current_scope.get_or_insert_with(|| scope.clone());
                if *latest != scope || !self.allowed(&scope, false) {
                    break;
                }
                if args.get("revision").is_some_and(|r| *r != item["revision"]) {
                    continue;
                }
            } else if !seen.insert(id.to_owned()) || !self.allowed(&scope, false) {
                continue;
            }
            item["source"] = Value::Null;
            for k in ["title", "body"] {
                item[k] = json!(clean(field(&item, k)?));
            }
            if action == "read" {
                return Ok(item);
            }
            let archived = item["archived"] == true;
            let show = match args["view"].as_str() {
                Some("archive") => archived,
                Some("pinned") => !archived && item["pinned"] == true,
                Some("revisit") => !archived && item["revisit"].is_string(),
                _ => !archived,
            };
            if !show
                || args["project"]
                    .as_str()
                    .is_some_and(|p| item["project"] != p)
                || !["title", "body", "project"].iter().any(|k| {
                    item[k]
                        .as_str()
                        .is_some_and(|s| s.to_lowercase().contains(&query))
                })
            {
                continue;
            }
            total += 1u64;
            if total > offset && total - offset <= limit {
                item["preview"] =
                    json!(field(&item, "body")?.chars().take(120).collect::<String>());
                item.as_object_mut()
                    .ok_or("Malformed document")?
                    .remove("body");
                notes.push(item);
            }
        }
        if action == "read" {
            return Err("Unavailable".into());
        }
        Ok(json!({"notes":notes,"total":total}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn notebook_permissions_and_archive_views() -> Result<()> {
        let path = std::env::temp_dir().join(format!("mp-notebook-{}", std::process::id()));
        let f = File::create_new(&path)?;
        std::fs::remove_file(path)?;
        let base = Transfer::from_file(f.try_clone()?, &[5; 32])?;
        base.seal(&[])?;
        let mut vault = Vault::provision(base, "owner")?;
        let key = vault.connect("agent")?;
        vault.grant("agent", Scope::Project("A".into()), Some(true))?;
        let mut session = vault.session("owner", "agent", &key)?;
        let item = session.notes(
            &json!({"action":"create","project":"A","title":"Test","body":"Écrire demain"}),
        )?;
        let page = session.notes(&json!({"action":"list","query":"éCRIRE"}))?;
        assert_eq!(page["total"], 1);
        assert!(page["notes"][0].get("body").is_none());
        assert_eq!(
            session.notes(&json!({"action":"list","view":"archive"}))?["total"],
            0
        );
        assert!(session
            .notes(&json!({"action":"edit","id":item["id"]}))
            .is_err());
        assert!(session
            .notes(&json!({"action":"create","title":"Test","body":"Personal"}))
            .is_err());
        drop(vault);
        let mut vault = Vault::open(Transfer::from_file(f, &[5; 32])?, "owner")?;
        let read = json!({"action":"read","id":item["id"]});
        assert_eq!(
            vault.session("owner", "agent", &key)?.notes(&read)?["body"],
            "Écrire demain"
        );
        vault.grant("agent", Scope::Project("B".into()), Some(true))?;
        vault.grant("agent", Scope::Project("A".into()), None)?;
        assert!(vault.session("owner", "agent", &key)?.notes(&read).is_err());
        Ok(())
    }
}
