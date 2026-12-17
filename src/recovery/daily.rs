//! macOS launchd entry point. Never send a key to another executable.
use super::*;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::OpenOptionsExt;
use std::process::{Child, Command, Stdio};

struct Hub(Child);
impl Drop for Hub {
    fn drop(&mut self) {
        self.0.stdin.take();
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Hub {
    fn request(&mut self, method: &str, params: Value, id: u64) -> Fallible<Value> {
        let mut body = json!({"jsonrpc":"2.0","method":method,"params":params});
        if id != 0 {
            body["id"] = json!(id);
        }
        let input = self.0.stdin.as_mut().ok_or("Hub input unavailable")?;
        writeln!(input, "{body}")?;
        input.flush()?;
        if id == 0 {
            return Ok(Value::Null);
        }
        let mut output = BufReader::new(self.0.stdout.as_mut().ok_or("Hub output unavailable")?);
        loop {
            let mut line = Zeroizing::new(String::new());
            if output.by_ref().take(2_000_000).read_line(&mut line)? == 0 {
                return Err("Hub closed".into());
            }
            let mut response: Value = serde_json::from_str(&line)?;
            if response["id"] == id {
                if response.get("error").is_some() {
                    return Err("Hub refused".into());
                }
                return Ok(response["result"].take());
            }
        }
    }

    fn vault(&mut self, tool: &str, args: Value, id: u64) -> Fallible<Value> {
        let mut response=self.request("tools/call",json!({"name":"mcphub_call","arguments":{"server":"localvault","tool":tool,"arguments":args,"bypass_cache":true}}),id)?;
        if response["isError"] == true {
            return Err("Vault refused".into());
        }
        let Value::String(raw) = response["content"][0]["text"].take() else {
            return Err("Missing vault response".into());
        };
        let record: Value = serde_json::from_str(&Zeroizing::new(raw))?;
        if record["ok"] != true {
            return Err("Vault unavailable".into());
        }
        Ok(record)
    }
}

fn matches_item(items: &Value, reference: &Value) -> bool {
    let Some([item]) = items.as_array().map(Vec::as_slice) else {
        return false;
    };
    ["account_id", "vault_id", "id", "title"].iter().all(|key| {
        reference[*key].as_str().is_some_and(|s| !s.is_empty()) && reference[*key] == item[*key]
    }) && item["has_password"] == true
        && item["archived"] == false
        && item["deleted"] == false
}

fn cipher(home: &Path, reference: &Value) -> Fallible<XChaCha20Poly1305> {
    let program = home.join(".local/bin/McpHub");
    if !Command::new("/usr/bin/codesign").args(["--verify","--strict",r#"-R=anchor apple generic and identifier "com.soflution.mcphub" and certificate leaf[subject.OU] = "TB8CC687M3""#]).arg(&program).status()?.success(){return Err("Invalid signature".into());}
    let mut hub = Hub(Command::new(program)
        .arg("stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?);
    hub.request("initialize",json!({"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"MemoryPilot recovery","version":"1"}}),1)?;
    hub.request("notifications/initialized", json!({}), 0)?;
    let listing = hub.vault("search_items", json!({"query":reference["title"]}), 2)?;
    if !matches_item(&listing["items"], reference) {
        return Err("Incorrect vault identity".into());
    }
    let mut field = hub.vault(
        "get_field",
        json!({"field":"password","item_id":reference["id"]}),
        3,
    )?;
    let Value::String(value) = field["value"].take() else {
        return Err("Missing password".into());
    };
    let value = Zeroizing::new(value);
    if field["item_id"] != reference["id"]
        || field["field"] != "password"
        || value.len() != 64
        || !value.bytes().all(|v| v.is_ascii_alphanumeric())
    {
        return Err("Incorrect key format".into());
    }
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
    if execute_daily().is_ok() {
        0
    } else {
        eprintln!(
            "{} MemoryPilot daily backup failed. Check iCloud access and the vault.",
            chrono::Utc::now()
        );
        1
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
