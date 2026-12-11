//! Only synthetic memories in a fresh database, including the alert paths.

use super::*;
use serde_json::{json, Value};

fn with_db(check: impl FnOnce(&Database, &Path)) {
    let folder = std::env::temp_dir().join(format!("memorypilot-recall-pins-{}", Uuid::new_v4()));
    std::fs::create_dir(&folder).expect("test folder");
    let db = Database::open_at(&folder.join("pins.db")).expect("database");
    check(&db, &folder);
    drop(db);
    std::fs::remove_dir_all(folder).expect("remove test database");
}

fn pin(id: &str, project: Option<&str>) -> Memory {
    let now = Utc::now().to_rfc3339();
    Memory {
        id: id.into(),
        content: format!("Orchard orchard blossom {id}"),
        kind: "note".into(),
        project: project.map(String::from),
        tags: vec!["pinned".into()],
        source: "test".into(),
        importance: 5,
        expires_at: None,
        created_at: now.clone(),
        updated_at: now,
        metadata: Some(json!({"thread_id": "shared-thread"})),
        last_accessed_at: None,
        access_count: 0,
    }
}

fn insert(db: &Database, memory: Memory) {
    db.insert_memory(&memory, &content_hash(&memory.content)).expect("insert");
}

fn recall(db: &Database, project: Option<&str>, compact: bool, hints: Option<&str>) -> Value {
    let scope = MemoryScope { thread_id: Some("shared-thread".into()), ..Default::default() };
    let answer = db.recall(&RecallRequest {
        project, working_dir: None, hints, mode: RecallMode::Safe, compact, explain: true, scope: &scope,
    }).expect("recall");
    let diagnostics = &answer["explain"];
    let selected = diagnostics["selected_memories"].as_array().expect("selection");
    let ids: Vec<_> = selected.iter().map(|item| item["id"].as_str().expect("id")).collect();
    assert_eq!(answer["memory_ids"], json!(ids));
    assert_eq!(ids.iter().collect::<std::collections::HashSet<_>>().len(), ids.len());
    assert_eq!(diagnostics["selected_count"], ids.len());
    let counts = diagnostics["category_counts"].as_object().expect("categories");
    assert_eq!(counts.values().map(|value| value.as_u64().expect("count")).sum::<u64>(), ids.len() as u64);
    answer
}

#[test]
fn recall_pins_are_project_local_even_with_shared_hints_threads_and_alerts() {
    with_db(|db, _| {
        insert(db, pin("shared-rule", None));
        insert(db, pin("local-rule", Some("orchard")));
        let mut foreign = pin("foreign-rule", Some("meadow"));
        foreign.kind = "snippet".into();
        foreign.expires_at = Some((Utc::now() + chrono::Duration::days(1)).to_rfc3339());
        insert(db, foreign);
        for compact in [false, true] {
            for project in [Some("Orchard"), None, Some("  ")] {
                let answer = recall(db, project, compact, Some("orchard blossom"));
                let rendered = answer.to_string();
                let known = project == Some("Orchard");
                assert!(!rendered.contains("foreign-rule") && !rendered.contains("meadow"), "{rendered}");
                assert!(rendered.contains("shared-rule"));
                assert_eq!(rendered.contains("local-rule"), known);
                assert_eq!(answer["stats"]["pinned_omitted"], 0);
                assert_eq!(answer["explain"]["category_counts"]["pinned"], if known { 2 } else { 1 });
                assert!(answer["explain"]["selected_memories"].as_array().unwrap()
                    .iter().all(|item| item["selection_source"] == "pinned"));
            }
        }
        let scope = MemoryScope { thread_id: Some("shared-thread".into()), ..Default::default() };
        let context = db.get_project_context(None, None, RecallMode::Safe, &scope).expect("context");
        assert!(!context.to_string().contains("foreign-rule"));
    });
}

#[test]
fn recall_pins_follow_the_folder_unless_the_requested_project_conflicts() {
    with_db(|db, folder| {
        let working_dir = folder.to_str().expect("folder");
        db.register_project("orchard", working_dir, None).expect("project");
        insert(db, pin("shared-rule", None));
        insert(db, pin("local-rule", Some("orchard")));
        insert(db, pin("other-rule", Some("meadow")));
        let read = |project| db.recall(&RecallRequest {
            project, working_dir: Some(working_dir), hints: None, mode: RecallMode::Safe, compact: false,
            explain: false, scope: &MemoryScope::default(),
        }).expect("recall");
        let detected = read(None);
        assert_eq!(detected["project"], "orchard");
        assert!(detected.to_string().contains("local-rule"));
        let ambiguous = read(Some("meadow"));
        assert_eq!(ambiguous["project"], "none");
        assert_eq!(ambiguous["memory_ids"], json!(["shared-rule"]));
        assert_eq!(ambiguous["stats"]["pinned_omitted"], 0);
    });
}

#[test]
fn recall_rejects_invalid_pins_before_budget_and_preserves_global_notes() {
    with_db(|db, _| {
        for kind in ["preference", "pattern", "decision"] {
            let mut obsolete = pin(&format!("obsolete-{kind}"), None);
            obsolete.kind = kind.into();
            obsolete.tags.push("superseded".into());
            insert(db, obsolete);
            let mut current = pin(&format!("current-{kind}"), None);
            current.tags.clear();
            current.kind = kind.into();
            current.importance = 3;
            current.metadata = None;
            insert(db, current);
        }
        let mut expired = pin("expired-rule", None);
        expired.expires_at = Some("2020-01-01T23:59:59-05:00".into());
        expired.content.push_str(&"a".repeat(3000));
        insert(db, expired);
        let mut closed = pin("finished-task", None);
        closed.kind = "todo".into();
        closed.metadata = Some(json!({"status":"resolved"}));
        insert(db, closed);
        let mut hidden = pin("hidden-account", None);
        hidden.kind = "credential".into();
        insert(db, hidden);
        let mut active = pin("living-note", None);
        active.content.push_str(&"b".repeat(500));
        active.metadata = Some(json!({"status":"verified"}));
        insert(db, active);
        assert!(db.pinned_memories().expect("store pins").iter()
            .all(|memory| memory.id != "expired-rule" && !memory.id.starts_with("obsolete-")));
        for compact in [false, true] {
            let answer = recall(db, None, compact, None);
            let rendered = answer.to_string();
            for hidden in ["expired-rule", "obsolete-", "finished-task", "hidden-account"] {
                assert!(!rendered.contains(hidden), "{rendered}");
            }
            for visible in ["living-note", "current-preference", "current-pattern", "current-decision"] {
                assert!(rendered.contains(visible), "{rendered}");
            }
            assert_eq!(answer["stats"]["pinned_omitted"], 0);
            assert_eq!(answer["explain"]["selected_count"], 4);
        }
        assert!(db.get_memory("expired-rule").expect("fetch").is_some(), "recall never deletes");
    });
}

fn pending(id: &str, project: Option<&str>) -> Memory {
    let mut request = pin(id, project);
    request.kind = EXTERNAL_REQUEST_KIND.into();
    request.metadata = Some(json!({
        "external": {
            "destination": "Example support", "subject": id,
            "sent_at": "2025-01-01", "status": "pending"
        }
    }));
    request
}

#[test]
fn recall_counts_only_eligible_omissions_and_reports_every_delivered_alert() {
    with_db(|db, folder| {
        let prompt = folder.join("instructions.md");
        std::fs::write(&prompt, "Keep the garden map.").expect("prompt");
        db.set_config("global_prompt_path", prompt.to_str().unwrap()).expect("prompt path");
        let soon = (Utc::now() + chrono::Duration::days(2)).to_rfc3339();
        for index in 0..16 {
            let mut entry = pin(&format!("kept-{index}"), None);
            entry.content = format!("{index:0200}");
            if index == 0 {
                entry.expires_at = Some(soon.clone());
            }
            insert(db, entry);
        }
        let mut omitted = pending("omitted-request", None);
        omitted.importance = 1;
        omitted.expires_at = Some(soon.clone());
        insert(db, omitted);
        insert(db, pending("foreign-request", Some("meadow")));
        let mut waiting = pending("waiting-request", None);
        waiting.tags.clear();
        insert(db, waiting);
        let mut expiring = pin("expiry-warning", None);
        expiring.tags.clear();
        expiring.expires_at = Some(soon);
        insert(db, expiring);
        for compact in [false, true] {
            let answer = recall(db, None, compact, None);
            let rendered = answer.to_string();
            assert!(rendered.contains("Keep the garden map."));
            assert!(!rendered.contains("omitted-request") && !rendered.contains("foreign-request"));
            assert_eq!(answer["stats"]["pinned_omitted"], 1);
            let explain = &answer["explain"];
            assert_eq!(explain["selected_count"], 18);
            assert_eq!(explain["category_counts"]["pinned"], 16);
            assert_eq!(explain["category_counts"]["waiting"], 1);
            assert_eq!(explain["category_counts"]["expiring"], 1);
            assert_eq!(explain["budget_chars_used"], explain["budget_chars_limit"]);
        }
    });
}
