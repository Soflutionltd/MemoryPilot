//! An integration test process keeps the one-way production switch isolated.
use memorypilot_core::db::{self, Database, MemoryEdit, MemoryScope, NewMemory};

#[test]
fn an_add_cannot_replace_or_expire_a_protected_memory() {
    db::require_explicit_maintenance();
    let dir = std::env::temp_dir().join(format!("mp-protection-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let db = Database::open_at(&dir.join("memory.db")).unwrap();
    let record = NewMemory {
        content: "Store one original note for the archive test.",
        kind: "fact",
        project: Some("example"),
        tags: &[],
        source: "test",
        importance: 5,
        expires_at: None,
        metadata: None,
        scope: &MemoryScope::default(),
    };
    let (original, _) = db.add_explicit_memory(&record).unwrap();
    let duplicate = NewMemory {
        expires_at: Some("2020-01-01T00:00:00Z"),
        importance: 1,
        ..record
    };
    let (kept, merged) = db.add_explicit_memory(&duplicate).unwrap();
    assert!(merged);
    assert_eq!(kept.id, original.id);
    assert_eq!(kept.importance, 5);
    assert!(kept.expires_at.is_none());
    let edit = MemoryEdit {
        content: Some("Changed with approval."),
        ..MemoryEdit::default()
    };
    let updated = db.update_memory_full(&original.id, &edit).unwrap().unwrap();
    assert_eq!(
        updated.metadata.unwrap()["previous_versions"][0]["content"],
        original.content
    );
    assert!(db.replace_unlocked_text(&original.id, "Blocked").is_err());
    db.set_config("protection.replace", "off").unwrap();
    let other = Database::open_at(&dir.join("memory.db")).unwrap();
    other
        .update_memory_full(
            &original.id,
            &MemoryEdit {
                tags: Some(&["pinned".into()]),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(db.replace_unlocked_text(&original.id, "Blocked").is_err());
    assert_eq!(
        db.get_memory(&original.id).unwrap().unwrap().content,
        "Changed with approval."
    );
    drop(other);
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}
