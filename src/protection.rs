//! Strict defaults. These preferences are intentionally outside set_config's
//! allowlist so an ordinary configuration write cannot weaken protection.
use crate::{approval::local, db::Database};
use serde_json::{json, Value};

const RULES: [(&str, &str); 3] = [
    ("replace", "Require approval to replace a memory"),
    ("organize", "Require approval to merge or archive memories"),
    ("unpin", "Require approval to unpin a memory"),
];

fn enabled(db: &Database, rule: &str) -> bool {
    db.get_config(&format!("protection.{rule}")).as_deref() != Some("off")
}

pub fn correction_mode(db: &Database) -> &'static str {
    match db.get_config("protection.correction").as_deref() {
        None | Some("allow") => "allow",
        Some("ask") => "ask",
        _ => "deny",
    }
}

pub fn state(db: &Database) -> Value {
    let mut settings = json!({"delete":true, "change_protection":true});
    settings["correction"] = json!(correction_mode(db));
    for (name, _) in RULES {
        settings[name] = Value::Bool(enabled(db, name));
    }
    settings
}

pub fn requires_owner(db: &Database, name: &str, args: &Value) -> bool {
    match name {
        "unpin_memory" => enabled(db, "unpin"),
        "update_memory" if !enabled(db, "replace") => {
            let Some(id) = args["id"].as_str() else {
                return true;
            };
            let plain_edit = args["content"].is_string()
                && args.as_object().is_some_and(|fields| {
                    fields
                        .keys()
                        .all(|k| matches!(k.as_str(), "id" | "content"))
                });
            !plain_edit
                || !matches!(db.get_memory(id), Ok(Some(memory))
                if memory.kind != "credential" && !memory.tags.iter().any(|tag| tag == "pinned"))
        }
        "merge_projects" | "consolidate_memories" | "archive_transcripts" => {
            enabled(db, "organize")
        }
        _ => true,
    }
}

pub fn change(db: &Database, args: &Value, approve: fn(&str) -> bool) -> Result<Value, String> {
    if args["rule"] == "correction" {
        let mode = args["mode"]
            .as_str()
            .filter(|m| matches!(*m, "allow" | "ask" | "deny"))
            .ok_or("Invalid correction mode")?;
        if !approve(&format!(
            "MemoryPilot: {} {}",
            local("set recent AI corrections to"),
            local(mode)
        )) {
            return Err("Protection unchanged. Local system authentication is required.".into());
        }
        db.set_config("protection.correction", mode)?;
        return Ok(state(db));
    }
    let Some((name, label)) = RULES.iter().find(|(key, _)| args["rule"] == *key) else {
        return Err("Unknown or mandatory protection rule".into());
    };
    let required = args["enabled"]
        .as_bool()
        .ok_or("Expected a boolean for enabled")?;
    let change = if required { "Enable" } else { "Disable" };
    if !approve(&format!(
        "MemoryPilot: {} “{}”",
        local(change),
        local(label)
    )) {
        return Err("Protection unchanged. Local system authentication is required.".into());
    }
    db.set_config(
        &format!("protection.{name}"),
        if required { "on" } else { "off" },
    )?;
    Ok(state(db))
}
