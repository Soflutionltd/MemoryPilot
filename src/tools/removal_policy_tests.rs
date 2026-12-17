use super::*;

#[test]
fn reversible_removal_shares_a_persistent_budget_and_rechecks_policy() {
    let dir = std::env::temp_dir().join(format!("mp-removal-budget-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let db = Database::open_at(&dir.join("memory.db")).unwrap();
    let other = Database::open_at(&dir.join("memory.db")).unwrap();
    let add = |content: &str, importance: i32| {
        let reply = handle_tool_call(
            &db,
            "add_memory",
            &json!({
                "content": content, "kind":"fact", "importance":importance, "project":"sample"
            }),
        );
        let item: Value =
            serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
        item["id"].as_str().unwrap().to_owned()
    };
    let remove = |id: &str| {
        guarded_call(
            &other,
            "delete_memory",
            &json!({"id":id,"archive":true}),
            Some(|_| panic!("automatic")),
        )
    };
    let special = add("This is an important vaulted fact.", 5);
    assert_eq!(
        guarded_call(
            &db,
            "delete_memory",
            &json!({"id":special,"archive":true}),
            Some(|_| false)
        )["isError"],
        true
    );
    assert!(db.get_memory(&special).unwrap().is_some());
    let first = add("The pier has a blue gate.", 2);
    let target = db.removal_target(&first).unwrap();
    assert_eq!(target.0, "single");
    db.set_config("protection.single", "deny").unwrap();
    assert!(db.remove_checked(&first, &target, "allow", false).is_err());
    assert_eq!(remove(&first)["isError"], true);
    db.set_config("protection.single", "allow").unwrap();
    assert_eq!(
        guarded_call(
            &db,
            "delete_memory",
            &json!({"id":first,"archive":true}),
            None
        )["isError"],
        true
    );
    assert_ne!(remove(&first)["isError"], true);
    assert!(db.restore_archived(&first).unwrap().is_some());
    for content in [
        "Stable invoice layout for print.",
        "Public library closing hours.",
    ] {
        let id = add(content, 2);
        assert_ne!(remove(&id)["isError"], true);
        assert!(db.get_memory(&id).unwrap().is_none());
    }
    assert_eq!(remove(&first)["isError"], true);
    assert!(db.get_memory(&first).unwrap().is_some());
    let earlier = chrono::Utc::now().timestamp() - 3600;
    db.set_config(
        "protection.recent_removals",
        &json!(vec![earlier; 10]).to_string(),
    )
    .unwrap();
    assert_eq!(remove(&first)["isError"], true);
    assert!(db.get_memory(&first).unwrap().is_some());
    db.set_config("protection.critical", "deny").unwrap();
    let eligible = db
        .bulk_delete_candidates(None, Some("sample"), None, None, None)
        .unwrap();
    assert!(eligible.iter().all(|item| item.id != special));
    assert!(db
        .bulk_delete(None, Some("sample"), None, None, None, eligible.len() + 1)
        .is_err());
    assert!(db.get_memory(&special).unwrap().is_some());
    for rule in ["organize", "settings", "critical", "bulk", "purge"] {
        assert!(
            crate::protection::change(&db, &json!({"rule":rule,"mode":"allow"}), |_| panic!(
                "mandatory"
            ))
            .is_err()
        );
    }
    assert!(
        crate::protection::change(&db, &json!({"rule":"single","mode":"ask"}), |_| false).is_err()
    );
    assert_eq!(crate::protection::mode(&db, "single"), "allow");
    assert!(!crate::protection::requires_owner(
        &db,
        "task_handoff",
        &json!({})
    ));
    assert!(!crate::protection::requires_owner(
        &db,
        "rate_memory",
        &json!({})
    ));
    drop(other);
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn replacement_is_bound_to_a_live_successor_and_original_importance() {
    let dir = std::env::temp_dir().join(format!("mp-successor-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let db = Database::open_at(&dir.join("memory.db")).unwrap();
    let add = |content: &str| {
        let reply = handle_tool_call(
            &db,
            "add_memory",
            &json!({"content":content,"kind":"fact","importance":2,"project":"sample"}),
        );
        let item: Value =
            serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
        item["id"].as_str().unwrap().to_owned()
    };
    let old = add("The previous office was on Oak Street.");
    let new = add("This is the current shipping address in the capital.");
    let mark = |importance: i32| {
        db.update_memory_full(
            &old,
            &crate::db::MemoryEdit {
                tags: Some(&["superseded".to_owned()]),
                metadata: Some(
                    &json!({"superseded_by":new,"importance_before_supersede":importance}),
                ),
                ..Default::default()
            },
        )
        .unwrap();
    };
    mark(5);
    assert_eq!(db.removal_target(&old).unwrap().0, "critical");
    mark(2);
    let target = db.removal_target(&old).unwrap();
    assert_eq!(target.0, "replaced");
    assert_eq!(target.2.as_ref(), Some(&new));
    db.archive_and_delete(&new, "manual_delete", None).unwrap();
    assert!(db.remove_checked(&old, &target, "allow", false).is_err());
    assert!(db.get_memory(&old).unwrap().is_some());
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn reversible_profile_allows_edits_without_permanent_removal() {
    let dir = std::env::temp_dir().join(format!("mp-reversible-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let db = Database::open_at(&dir.join("memory.db")).unwrap();
    let profile = json!({"rule":"reversible","mode":"allow"});
    assert!(crate::protection::change(&db, &profile, |_| false).is_err());
    assert!(!db.reversible_only().unwrap());
    crate::protection::change(&db, &profile, |_| true).unwrap();
    let silent = |name: &str, args: &Value| {
        guarded_call(&db, name, args, Some(|_| panic!("unexpected prompt")))
    };
    let add = |content: &str| {
        let reply = silent(
            "add_memory",
            &json!({"content":content,"kind":"fact","importance":5,"project":"sample"}),
        );
        let item: Value =
            serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
        item["id"].as_str().unwrap().to_owned()
    };
    let id = add("The project begins on Monday.");
    assert_ne!(silent("pin_memory", &json!({"id":id}))["isError"], true);
    let edit = json!({"id":id,"content":"Start on Friday.","kind":"decision","importance":5,"tags":["pinned","critical"],"expires_at":null,"project":"example"});
    assert_eq!(
        guarded_call(&db, "update_memory", &edit, None)["isError"],
        true
    );
    assert_ne!(
        silent(
            "memory_admin",
            &json!({"action":"update_memory","args":edit})
        )["isError"],
        true
    );
    let revised = db.get_memory(&id).unwrap().unwrap();
    assert_eq!(revised.content, "Start on Friday.");
    assert_eq!(revised.project.as_deref(), Some("example"));
    assert_eq!(revised.kind, "decision");
    assert_ne!(
        silent(
            "update_memory",
            &json!({"id":id,"content":"Start on Tuesday."})
        )["isError"],
        true
    );
    assert_eq!(
        silent("update_memory", &json!({"id":id,"kind":"transcript"}))["isError"],
        true
    );
    assert_ne!(
        silent("resolve_memory", &json!({"id":id,"status":"verified"}))["isError"],
        true
    );
    assert_ne!(silent("delete_memory", &json!({"id":id}))["isError"], true);
    assert!(db.get_memory(&id).unwrap().is_none());
    for name in ["cleanup_expired", "run_gc"] {
        assert_eq!(silent(name, &json!({"dry_run":false}))["isError"], true);
    }
    assert!(db.restore_archived(&id).unwrap().is_some());
    assert_ne!(silent("unpin_memory", &json!({"id":id}))["isError"], true);
    let other = add("The gate is on the west side.");
    assert_eq!(
        silent("bulk_delete", &json!({"project":"sample","confirm":2}))["isError"],
        true
    );
    assert_ne!(
        silent("bulk_delete", &json!({"project":"sample","confirm":1}))["isError"],
        true
    );
    assert!(db.restore_archived(&other).unwrap().is_some());
    crate::protection::change(&db, &json!({"rule":"reversible","mode":"ask"}), |_| true).unwrap();
    assert!(db.reversible_write(|| Ok(())).is_err());
    assert_eq!(
        guarded_call(&db, "update_memory", &edit, Some(|_| false))["isError"],
        true
    );
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}
