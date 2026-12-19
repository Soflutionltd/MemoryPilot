//! An undo receipt belongs to one fresh insertion. Never store it with the
//! memory: a read, a caller-supplied source, or a duplicate is not authorship.
use crate::db::{Database, Memory};
use chacha20poly1305::aead::{KeyInit, OsRng};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(15 * 60);
struct Receipt {
    digest: [u8; 32],
    created: Instant,
    revision: String,
}
static RECEIPTS: LazyLock<Mutex<HashMap<String, Receipt>>> = LazyLock::new(Default::default);

pub fn issue(memory: &Memory) -> Option<String> {
    if memory.requires_strict_protection() {
        return None;
    }
    let mut receipts = RECEIPTS.lock().ok()?;
    receipts.retain(|_, entry| entry.created.elapsed() < WINDOW);
    if receipts.len() >= 4096 {
        return None;
    }
    let key = chacha20poly1305::XChaCha20Poly1305::generate_key(&mut OsRng);
    let code: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
    receipts.insert(
        memory.id.clone(),
        Receipt {
            digest: Sha256::digest(code.as_bytes()).into(),
            created: Instant::now(),
            revision: memory.updated_at.clone(),
        },
    );
    Some(code)
}

pub fn undo(db: &Database, args: &Value, approve: fn(&str) -> bool) -> Result<(), String> {
    let id = args["id"].as_str().ok_or("Missing memory ID")?;
    let code = args["receipt"]
        .as_str()
        .filter(|s| s.len() == 64)
        .ok_or("Missing or invalid receipt")?;
    let digest: [u8; 32] = Sha256::digest(code.as_bytes()).into();
    let valid = |entry: &Receipt| entry.created.elapsed() < WINDOW && entry.digest == digest;
    let invalid = "Receipt expired, already used or not issued for this memory";
    let revision = RECEIPTS
        .lock()
        .map_err(|_| invalid)?
        .get(id)
        .filter(|r| valid(r))
        .ok_or(invalid)?
        .revision
        .clone();
    let mode = crate::protection::correction_mode(db);
    match mode {
        "allow" => (),
        "ask"
            if approve(&format!(
                "MemoryPilot: {} ({id})",
                crate::approval::local("Undo one recent addition")
            )) =>
        {}
        _ => return Err("Correction denied. No memory was changed.".into()),
    }
    let mut receipts = RECEIPTS.lock().map_err(|_| invalid)?;
    if !receipts.get(id).is_some_and(valid) {
        return Err(invalid.into());
    }
    db.undo_recent_add(id, &revision, mode)?;
    receipts.remove(id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{MemoryEdit, MemoryScope, NewMemory};
    use serde_json::json;

    #[test]
    fn only_a_fresh_unchanged_addition_can_be_undone_once() {
        let dir = std::env::temp_dir().join(format!("mp-correction-receipts-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let db = Database::open_at(&dir.join("memory.db")).unwrap();
        let insert = |content: &str| {
            let (memory, merged) = db
                .add_memory(&NewMemory {
                    content,
                    kind: "fact",
                    project: None,
                    tags: &[],
                    source: "test",
                    importance: 3,
                    expires_at: None,
                    metadata: None,
                    scope: &MemoryScope::default(),
                })
                .unwrap();
            assert!(!merged);
            json!({"id":memory.id,"receipt":issue(&memory).unwrap()})
        };
        let request = insert("An accidental new note for Monday.");
        let id = request["id"].as_str().unwrap();
        let mut wrong = request.clone();
        wrong["receipt"] = json!("0".repeat(64));
        assert!(undo(&db, &wrong, |_| true).is_err());
        db.set_config("protection.correction", "deny").unwrap();
        assert!(undo(&db, &request, |_| panic!("denied")).is_err());
        db.set_config("protection.correction", "ask").unwrap();
        assert!(undo(&db, &request, |_| false).is_err());
        assert!(db.get_memory(id).unwrap().is_some());
        undo(&db, &request, |_| true).unwrap();
        assert!(db.get_memory(id).unwrap().is_none());
        assert!(db.restore_archived(id).unwrap().is_some());
        assert!(undo(&db, &request, |_| true).is_err());
        db.set_config("protection.reversible", "allow").unwrap();
        let reversible = insert("The other temporary addition belongs to Friday.");
        undo(&db, &reversible, |_| panic!("unexpected local prompt")).unwrap();
        assert!(db.restore_archived(reversible["id"].as_str().unwrap()).unwrap().is_some());
        db.set_config("protection.reversible", "ask").unwrap();
        db.set_config("protection.correction", "allow").unwrap();
        let changed = insert("A revision makes an undo invalid.");
        db.update_memory_full(
            changed["id"].as_str().unwrap(),
            &MemoryEdit {
                content: Some("An important correction."),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(undo(&db, &changed, |_| true).is_err());
        let pinned = insert("Pinned guidance for a separate project.");
        db.update_memory_full(
            pinned["id"].as_str().unwrap(),
            &MemoryEdit {
                tags: Some(&["pinned".into()]),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(undo(&db, &pinned, |_| true).is_err());
        let expired = insert("The time window ends here.");
        RECEIPTS
            .lock()
            .unwrap()
            .get_mut(expired["id"].as_str().unwrap())
            .unwrap()
            .created -= WINDOW;
        assert!(undo(&db, &expired, |_| true).is_err());
        let fresh = insert("Release notes are scheduled tomorrow.");
        undo(&db, &fresh, |_| panic!("automatic")).unwrap();
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
