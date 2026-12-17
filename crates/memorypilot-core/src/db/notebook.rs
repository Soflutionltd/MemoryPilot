use super::*;
use serde_json::{json, Value};

fn sql_error(_: rusqlite::Error) -> String {
    "database".into()
}

fn text_field<'a>(input: &'a Value, key: &str, max: usize) -> Result<&'a str, String> {
    let value = input[key].as_str().ok_or("invalid")?;
    if value.len() > max || value.contains('\0') || (key != "project" && value.trim().is_empty()) {
        return Err("invalid".into());
    }
    if !crate::secrets::findings(value).is_empty() {
        return Err("secret".into());
    }
    Ok(value)
}

impl Database {
    pub fn notebook(&self, args: &Value, source: Option<&str>) -> Result<Value, String> {
        let action = args["action"].as_str().ok_or("invalid")?;
        let id = args["id"].as_str().unwrap_or_default();
        let offset = args["offset"].as_u64().unwrap_or(0).min(i64::MAX as u64) as i64;
        let limit = args["limit"].as_u64().unwrap_or(40).clamp(1, 100) as i64;
        let load = |id: &str, rev: Option<i64>| -> Result<Value, String> {
            let raw:String=self.conn.query_row("SELECT document FROM notebook_versions WHERE id=?1 AND (?2 IS NULL OR revision=?2) ORDER BY revision DESC LIMIT 1",params![id,rev],|row|row.get(0)).map_err(|_|"missing")?;
            serde_json::from_str(&raw).map_err(|_| "database".into())
        };
        match action {
            "read" => load(id, args["revision"].as_i64()),
            "list" | "history" => {
                let query = args["query"].as_str().unwrap_or_default().to_lowercase();
                let project = args["project"].as_str();
                let mut statement=self.conn.prepare("SELECT document FROM notebook_versions n WHERE
 (?1='history' AND id=?2) OR (?1='list' AND revision=(SELECT MAX(revision) FROM notebook_versions WHERE id=n.id))
 ORDER BY seq DESC").map_err(sql_error)?;
                let rows = statement
                    .query_map(params![action, id], |row| row.get::<_, String>(0))
                    .map_err(sql_error)?;
                let mut notes = Vec::new();
                let mut projects = std::collections::BTreeSet::new();
                let mut counts = [0usize; 4];
                let mut found = 0i64;
                for raw in rows {
                    let mut item: Value =
                        serde_json::from_str(&raw.map_err(sql_error)?).map_err(|_| "database")?;
                    let body = item["body"].as_str().ok_or("database")?;
                    if action == "list" {
                        let name = item["project"].as_str().ok_or("database")?;
                        if !name.is_empty() {
                            projects.insert(name.to_owned());
                        }
                        let archived = item["archived"] == true;
                        let pinned = item["pinned"] == true;
                        let revisit = item["revisit"].as_str().is_some();
                        if archived {
                            counts[3] += 1;
                        } else {
                            counts[0] += 1;
                            counts[1] += usize::from(pinned);
                            counts[2] += usize::from(revisit);
                        }
                        if project.is_some_and(|p| p != name)
                            || !match args["view"].as_str() {
                                Some("archive") => archived,
                                Some("pinned") => pinned && !archived,
                                Some("revisit") => revisit && !archived,
                                _ => !archived,
                            }
                        {
                            continue;
                        }
                        if !query.is_empty()
                            && ![body, name, item["title"].as_str().unwrap_or_default()]
                                .iter()
                                .any(|text| text.to_lowercase().contains(&query))
                        {
                            continue;
                        }
                    }
                    found += 1;
                    if found <= offset || found - offset > limit {
                        continue;
                    }
                    let preview: String = body.chars().take(120).collect();
                    item.as_object_mut().ok_or("database")?.remove("body");
                    item["preview"] = json!(preview);
                    notes.push(item);
                }
                Ok(json!({"notes":notes,"projects":projects,"counts":counts,"total":found}))
            }
            "create" | "edit" => {
                let title = text_field(args, "title", 240)?;
                let body = text_field(args, "body", 65536)?;
                let project = if args.get("project").is_some() {
                    text_field(args, "project", 120)?.trim()
                } else {
                    ""
                };
                let now = Utc::now().to_rfc3339();
                let mut item = if action == "create" {
                    json!({"id":Uuid::new_v4().to_string(),"revision":0,"created":now,"source":source,"pinned":false,"archived":false,"revisit":null})
                } else {
                    let mut previous = load(id, None)?;
                    if previous["revision"] != args["revision"] {
                        return Err("conflict".into());
                    }
                    for flag in ["pinned", "archived"] {
                        previous[flag] = json!(args[flag].as_bool().ok_or("invalid")?);
                    }
                    if !args["revisit"].is_null() {
                        chrono::NaiveDate::parse_from_str(
                            args["revisit"].as_str().ok_or("invalid")?,
                            "%Y-%m-%d",
                        )
                        .map_err(|_| "invalid")?;
                    }
                    previous["revisit"] = args["revisit"].clone();
                    previous
                };
                let revision = item["revision"].as_i64().ok_or("invalid")? + 1;
                item["revision"] = json!(revision);
                item["updated"] = json!(now);
                item["title"] = json!(title);
                item["body"] = json!(body);
                item["project"] = json!(project);
                let changed=self.conn.execute("INSERT INTO notebook_versions(id,revision,document) VALUES(?1,?2,?3) ON CONFLICT(id,revision) DO NOTHING",params![item["id"].as_str(),revision,item.to_string()]).map_err(sql_error)?;
                if changed != 1 {
                    return Err("conflict".into());
                }
                Ok(item)
            }
            _ => Err("invalid".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn notes_are_independent_versioned_and_never_merged() {
        let folder = std::env::temp_dir().join(Uuid::new_v4().to_string());
        std::fs::create_dir(&folder).unwrap();
        let db = Database::open_at(&folder.join("notes.db")).unwrap();
        let input = json!({"action":"create","title":"A thought","project":"Sample","body":"Écrire demain"});
        let mut note = db.notebook(&input, Some("session")).unwrap();
        let other = db.notebook(&input, None).unwrap();
        assert_ne!(note["id"], other["id"]);
        assert_eq!(
            db.notebook(&json!({"action":"list","query":"éCRIRE"}), None)
                .unwrap()["total"],
            2
        );
        note["action"] = json!("edit");
        note["body"] = json!("New text");
        note["archived"] = json!(true);
        db.notebook(&note, None).unwrap();
        assert_eq!(db.notebook(&note, None).unwrap_err(), "conflict");
        assert_eq!(
            db.notebook(&json!({"action":"list"}), None).unwrap()["total"],
            1
        );
        assert_eq!(
            db.notebook(&json!({"action":"read","id":note["id"],"revision":1}), None)
                .unwrap()["body"],
            "Écrire demain"
        );
        assert_eq!(
            db.notebook(&json!({"action":"history","id":note["id"]}), None)
                .unwrap()["total"],
            2
        );
        assert_eq!(
            db.notebook(&json!({"action":"list","project":"Other"}), None)
                .unwrap()["total"],
            0
        );
        drop(db);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
