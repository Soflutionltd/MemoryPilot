//! macOS launchd entry point. Never send a key to another executable.
use super::*;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::OpenOptionsExt;
use std::process::{Child, Command, Stdio};

include!("localvault.rs");

fn cipher(home: &Path, reference: &Value) -> Fallible<XChaCha20Poly1305> {
    let value=Hub::connect(home,"MemoryPilot recovery")?.password(reference)?;
    let key = Zeroizing::new(<[u8; 32]>::from(Sha256::digest(value.as_bytes())));
    XChaCha20Poly1305::new_from_slice(&*key).map_err(|_| "Invalid key".into())
}

fn execute_daily() -> Fallible<()> {
    let home = dirs::home_dir().ok_or("Missing home")?;
    let root = home.join(".MemoryPilot/config/daily-recovery");
    let lock = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(root.join("lock"))?;
    lock.try_lock()?;
    let state = root.join("last-verified.json");
    let today = chrono::Local::now().format("%F").to_string();
    if state.try_exists()? && serde_json::from_slice::<Value>(&fs::read(&state)?)?["date"] == today
    {
        return Ok(());
    }
    let cloud = home.join("Library/Mobile Documents/com~apple~CloudDocs/MemoryPilot");
    if !cloud.is_dir() || cloud.canonicalize()? != cloud {
        return Err("Unavailable cloud folder".into());
    }
    let reference: Value = serde_json::from_slice(&fs::read(root.join("reference.json"))?)?;
    let key = cipher(&home, &reference)?;
    let version = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let folder = cloud.join(&version);
    let saved = save(
        [
            &layout::memory_db().ok_or("Missing memory")?,
            &layout::conversations_db().ok_or("Missing index")?,
        ],
        &folder,
        &key,
    )?;
    let verified = recover(&folder, None, &key)?;
    if verified.created != saved.created || verified.images != saved.images {
        return Err("Verification failed".into());
    }
    let status = json!({"date":today,"version":version,"snapshot":saved.created,"memories":saved.images[0].rows,"conversations":saved.images[1].rows});
    let pending = root.join(format!("{version}.pending"));
    let mut file = create(&pending)?;
    serde_json::to_writer(&mut file, &status)?;
    file.sync_all()?;
    fs::rename(pending, state)?;
    sync_dir(&root)
}

pub fn run() -> i32 {
    // The errors are fixed sentences or system errors, never a vault answer.
    match execute_daily() {
        Ok(()) => 0,
        Err(error) => {
            eprintln!(
                "{} MemoryPilot daily backup failed: {}. The next hourly run tries again.",
                chrono::Utc::now(),
                error
            );
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_ambiguous_moved_or_archived_items() {
        let item = json!({"account_id":"a","vault_id":"b","id":"c","title":"Test","has_password":true,"archived":false,"deleted":false});
        assert!(matches_item(&json!([item]), &item));
        assert!(!matches_item(&json!([item, item]), &item));
        for key in [
            "vault_id",
            "id",
            "account_id",
            "title",
            "archived",
            "deleted",
            "has_password",
        ] {
            let mut changed = item.clone();
            changed[key] = Value::Null;
            assert!(!matches_item(&json!([changed]), &item));
        }
    }
}
