//! Strict defaults. These preferences are intentionally outside set_config's
//! allowlist so an ordinary configuration write cannot weaken protection.
use crate::{approval::local, db::Database};
use serde_json::{json, Value};

const RULES: [(&str, &str); 3] = [
    ("replace", "Require approval to replace a memory"),
    ("organize", "Require approval to merge or archive memories"),
    ("unpin", "Require approval to unpin a memory"),
];

const MODES: &[(&str, &str, &str)] = &[
    ("reversible", "Allow memory edits and archiving, block permanent deletion", "ask"),
    ("correction", "Undo a recent AI mistake", "allow"),
    ("replaced", "Archive a replaced memory", "allow"),
    ("duplicate", "Archive an exact duplicate", "allow"),
    ("single", "Archive one ordinary memory", "allow"),
    ("handoff", "Publish a task handoff", "allow"),
    ("rating", "Rate a memory", "allow"),
    ("replace", "Replace a memory", "ask"),
    ("organize", "Merge or archive in bulk", "ask"),
    ("unpin", "Unpin a memory", "ask"),
    ("critical", "Delete a protected memory", "ask"),
    ("bulk", "Delete several memories", "ask"),
    ("purge", "Purge expired items and trash", "ask"),
    ("settings", "Change rules through an agent", "ask"),
];

fn mandatory(rule: &str) -> bool {
    matches!(
        rule,
        "organize" | "critical" | "bulk" | "purge" | "settings"
    )
}

pub fn mode(db: &Database, rule: &str) -> &'static str {
    let Some((_, _, default)) = MODES.iter().find(|entry| entry.0 == rule) else {
        return "deny";
    };
    if rule == "correction" {
        return db.undo_policy().unwrap_or("deny");
    }
    let stored = match db.protection_value(rule) {
        Ok(None) => default,
        Ok(Some(value)) => match value.as_str() {
            "off" if rule == "organize" => "ask",
            "on" | "ask" => "ask",
            "off" | "allow" if !mandatory(rule) => "allow",
            _ => "deny",
        },
        Err(_) => "deny",
    };
    // Preserve individual preferences for when the profile is switched back.
    // A denial is never converted into permission.
    if stored == "ask" && matches!(rule, "organize" | "rating" | "handoff" | "replace" | "unpin")
        && db.reversible_only() == Ok(true)
    {
        return "allow";
    }
    stored
}

pub fn modes(db: &Database) -> Value {
    let mut settings = json!({});
    for (name, _, _) in MODES {
        settings[*name] = json!(mode(db, name));
    }
    if settings["reversible"] == "allow" && settings["critical"] == "deny" {
        settings["organize"] = json!("deny");
    }
    settings
}

fn enabled(db: &Database, rule: &str) -> bool {
    mode(db, rule) != "allow"
}
pub fn correction_mode(db: &Database) -> &'static str {
    mode(db, "correction")
}

pub fn rule_for(name: &str) -> Option<&'static str> {
    match name {
        "task_handoff" => Some("handoff"),
        "rate_memory" => Some("rating"),
        "update_memory" => Some("replace"),
        "unpin_memory" => Some("unpin"),
        "bulk_delete" => Some("bulk"),
        "cleanup_expired" | "run_gc" => Some("purge"),
        "merge_projects"
        | "consolidate_memories"
        | "archive_transcripts"
        | "compact_memories"
        | "supersede_outdated" => Some("organize"),
        "change_protection" => Some("settings"),
        _ => None,
    }
}

pub fn denied(db: &Database, name: &str) -> bool {
    let Some(rule) = rule_for(name) else {
        return false;
    };
    mode(db, rule) == "deny"
        || (matches!(rule, "organize" | "purge") && mode(db, "critical") == "deny")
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
    // Only the local dispatcher can reach this decision. Keep unknown writes,
    // irreversible session clears and changes to protection rules fail-closed.
    match name {
        "register_project" | "rename_project" | "set_config" | "kg_invalidate"
        | "rebuild_episodes" => db.reversible_only() != Ok(true),
        "task_handoff" => enabled(db, "handoff"),
        "rate_memory" => enabled(db, "rating"),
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
                if !memory.requires_strict_protection())
        }
        "merge_projects" | "consolidate_memories" | "archive_transcripts" => {
            enabled(db, "organize")
        }
        _ => true,
    }
}

pub fn change(db: &Database, args: &Value, approve: fn(&str) -> bool) -> Result<Value, String> {
    let Some(&(rule, label, _)) = MODES.iter().find(|entry| args["rule"] == entry.0) else {
        return Err("Unknown protection rule".into());
    };
    if rule == "reversible" && !matches!(args["mode"].as_str(), Some("allow" | "ask")) {
        return Err("Choose reversible edits or individual rules.".into());
    }
    let legacy = RULES.iter().any(|entry| entry.0 == rule);
    let desired = match (args.get("mode"), args.get("enabled")) {
        (Some(Value::String(value)), None)
            if matches!(value.as_str(), "ask" | "allow" | "deny") =>
        {
            value.as_str()
        }
        (None, Some(Value::Bool(value))) if legacy => {
            if *value {
                "ask"
            } else {
                "allow"
            }
        }
        _ => return Err("Invalid protection setting".into()),
    };
    let reversible_merge = rule == "organize" && db.reversible_only()?;
    if mandatory(rule) && desired == "allow" && !reversible_merge {
        return Err("Authentication is mandatory.".into());
    }
    if reversible_merge && desired == "allow" && mode(db, "critical") == "deny" {
        return Err("Project merges are blocked by the protected memory rule.".into());
    }
    let label = if reversible_merge { "Merge projects" } else { label };
    let reason = match (rule, desired) {
        ("reversible", "ask") => local("Return to individual rules and resume archive expiry").to_owned(),
        ("reversible", "allow") => local(label).to_owned(),
        _ => format!("{} · {}", local(label), local(desired)),
    };
    if !approve(&format!("MemoryPilot: {} · {}", local("Change a protection rule"), reason)) {
        return Err("Protection unchanged. Local system authentication is required.".into());
    }
    // Never persist an unconditional merge permission in individual mode.
    let stored = match (legacy, desired) {
        (true, "allow") if reversible_merge => "on",
        (true, "allow") => "off",
        (true, "ask") => "on",
        _ => desired,
    };
    db.set_config(&format!("protection.{rule}"), stored)?;
    Ok(state(db))
}
