//! macOS host-only unlock. No key material or reference enters the MCP tool list.
use super::{Digest, File, Result as Fallible, Sha256, Transfer, Vault, Zeroizing};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
include!("../../../../../src/recovery/localvault.rs");

/// Scoped metadata only. The authorized caller requests the field from LocalVault.
pub fn lookup_login(title: &str) -> Fallible<Value> {
    let home = dirs::home_dir().ok_or("No home directory")?;
    let mut hub = Hub::connect(&home, "MemoryPilot login lookup")?;
    hub.vault("search_items", json!({"query":title}), 2)
}
const ACTIVE_TITLE: &str = "MemoryPilot native vault";
fn verify_personal(listing: &Value, reference: &Value) -> Fallible<()> {
    verify_reference(listing, reference, ACTIVE_TITLE)
}
const BACKUP_TITLE: &str = "MemoryPilot Recovery 01";
fn verify_reference(listing: &Value, reference: &Value, title: &str) -> Fallible<()> {
    let matches = listing["vaults"]
        .as_array()
        .ok_or("Locked or unavailable vault")?
        .iter()
        .filter(|v| {
            v["account_id"] == reference["account_id"]
                && v["id"] == reference["vault_id"]
                && v["role"] == "owner"
                && v["kind"] == "personal"
                && v["autofill_only"] == false
        })
        .count();
    if matches != 1
        || reference["title"] != title
        || ["vault_id", "account_id", "id"]
            .iter()
            .any(|k| reference[*k].as_str().is_none_or(str::is_empty))
    {
        return Err("Expected one personal owner vault and an active key reference".into());
    }
    Ok(())
}
fn open_existing(
    file: File,
    owner: &str,
    reference: &Value,
    checkpoint: [u8; 32],
    unlock: impl FnOnce() -> Fallible<Zeroizing<String>>,
) -> Fallible<Vault> {
    if !file.metadata()?.is_file() || file.metadata()?.len() == 0 {
        return Err("Existing vault required".into());
    }
    let password = unlock()?;
    if password.len() != 64 || !password.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err("Incorrect key format".into());
    }
    let key = derive(&password, owner, reference)?;
    Vault::restore(Transfer::from_file(file, &key)?, owner, checkpoint)
}
fn derive(password: &str, owner: &str, reference: &Value) -> Fallible<Zeroizing<[u8; 32]>> {
    let mut sha = Sha256::new();
    sha.update(b"MemoryPilot/native-vault/active/v1");
    for s in [
        owner,
        reference["account_id"].as_str().ok_or("Missing account")?,
        reference["vault_id"].as_str().ok_or("Missing vault")?,
        reference["id"].as_str().ok_or("Missing item")?,
        password,
    ] {
        sha.update((s.len() as u64).to_le_bytes());
        sha.update(s.as_bytes());
    }
    Ok(Zeroizing::new(sha.finalize().into()))
}
/// The host holds the expected checkpoint separately from the vault file.
pub fn unlock(file: File, owner: &str, reference: &Value, checkpoint: [u8; 32]) -> Fallible<Vault> {
    open_existing(file, owner, reference, checkpoint, || {
        let home = dirs::home_dir().ok_or("No home directory")?;
        let mut hub = Hub::connect(&home, "MemoryPilot native vault")?;
        let listing = hub.vault("list_vaults", json!({}), 4)?;
        verify_personal(&listing, reference)?;
        hub.password(reference)
    })
}
fn reference(backup: bool) -> Fallible<Value> {
    let root = dirs::home_dir()
        .ok_or("Missing home")?
        .join(".MemoryPilot/config");
    let path = if backup {
        "daily-recovery/reference.json"
    } else {
        "native-vault-reference.json"
    };
    Ok(serde_json::from_slice(&std::fs::read(root.join(path))?)?)
}
fn key_for(owner: &str, backup: bool) -> Fallible<Zeroizing<[u8; 32]>> {
    let item = reference(backup)?;
    let home = dirs::home_dir().ok_or("Missing home")?;
    let mut hub = Hub::connect(&home, "MemoryPilot native recovery")?;
    verify_reference(
        &hub.vault("list_vaults", json!({}), 4)?,
        &item,
        if backup { BACKUP_TITLE } else { ACTIVE_TITLE },
    )?;
    if backup {
        let password = hub.password(&item)?;
        let mut hash = Sha256::new();
        hash.update(b"MemoryPilot/native-vault/backup/v1");
        hash.update(password.as_bytes());
        hash.update(owner.as_bytes());
        return Ok(Zeroizing::new(hash.finalize().into()));
    }
    derive(&hub.password(&item)?, owner, &item)
}
/// Only for a newly created host-owned file. Never initialize on unlock failure.
pub fn provision_copy(file: File, owner: &str) -> Fallible<Transfer> {
    if !file.metadata()?.is_file() || file.metadata()?.len() != 0 {
        return Err("New file required".into());
    }
    let key = key_for(owner, false)?;
    Transfer::from_file(file, &key)
}
pub fn reopen(file: File, owner: &str, head: [u8; 32]) -> Fallible<Vault> {
    let reference = reference(false)?;
    unlock(file, owner, &reference, head)
}
pub fn save_version(vault: &Vault, file: &File) -> Fallible<[u8; 32]> {
    let key = key_for(&vault.state.owner, true)?;
    vault.export_version(file, &key)
}
pub fn recover_version(file: File, owner: &str, head: [u8; 32]) -> Fallible<Vault> {
    if !file.metadata()?.is_file() || file.metadata()?.len() == 0 {
        return Err("Missing backup".into());
    }
    let key = key_for(owner, true)?;
    Vault::restore(Transfer::from_file(file, &key)?, owner, head)
}
// The completion marker is written only after a fully verified, synced image.
// Incomplete versions are never selected for recovery or overwritten.
fn marker_cipher(key: &[u8; 32]) -> super::XChaCha20Poly1305 {
    use super::KeyInit;
    super::XChaCha20Poly1305::new(key.into())
}
fn read_version(path: &Path, prefix: &str, owner: &str, key: &[u8; 32]) -> Fallible<Option<Vault>> {
    use super::Aead;
    use std::fs::{self, OpenOptions};
    use std::os::unix::fs::OpenOptionsExt;
    let verify = || -> Fallible<[u8; 32]> {
        let marker = path.join("verified");
        if marker.canonicalize()? != marker || marker.metadata()?.len() != 72 {
            return Err("Invalid checkpoint".into());
        }
        let stamp: [u8; 72] = fs::read(marker)?
            .try_into()
            .map_err(|_| "Invalid checkpoint")?;
        let head: [u8; 32] = marker_cipher(key)
            .decrypt(
                super::XNonce::from_slice(&stamp[..24]),
                super::Payload {
                    msg: &stamp[24..],
                    aad: prefix.as_bytes(),
                },
            )
            .map_err(|_| "Unauthenticated recovery marker")?
            .try_into()
            .map_err(|_| "Invalid checkpoint")?;
        Ok(head)
    };
    let expected = verify();
    let image = path.join("memory.redb");
    if !image.try_exists()? {
        return Ok(None);
    }
    if image.canonicalize()? != image {
        return Err("Invalid recovery path".into());
    }
    // redb opens writable handles. Validate a private, unlinked copy, never the published image.
    let mut input = File::open(image)?;
    let scratch = std::env::temp_dir().join(super::new_id()?);
    let mut copy = OpenOptions::new()
        .mode(0o600)
        .read(true)
        .write(true)
        .create_new(true)
        .open(&scratch)?;
    fs::remove_file(scratch)?;
    std::io::copy(&mut input, &mut copy)?;

    let head = match expected {
        Ok(head) => head,
        Err(error) => {
            // A damaged marker can be skipped only with independent proof of the key.
            let store = Transfer::from_file(copy, key)?;
            store.manifest().map_err(|_| error)?;
            return Ok(None);
        }
    };
    let restored =
        Transfer::from_file(copy, key).and_then(|store| Vault::restore(store, owner, head));
    Ok(restored.ok())
}
/// Recover to an anonymous local image. No write to the source or active vault.
pub fn recover_daily(path: &Path, day: &str, owner: &str) -> Fallible<Vault> {
    let prefix = format!("native-{day}-");
    if chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").is_err()
        || !path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.starts_with(&prefix))
        || path.canonicalize()? != path
    {
        return Err("Invalid recovery folder".into());
    }
    let key = key_for(owner, true)?;
    read_version(path, &prefix, owner, &key)?
        .ok_or_else(|| "Damaged or incomplete recovery image".into())
}
fn publish(
    root: &Path,
    day: &str,
    vault: &super::recovery::Snapshot,
    key: &[u8; 32],
) -> Fallible<bool> {
    use std::fs::{self, OpenOptions};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if !root.is_dir()
        || root.canonicalize()? != root
        || chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").is_err()
    {
        return Err("Invalid recovery location".into());
    }
    use super::{Aead, AeadCore};
    let lock = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(root.join(".native-daily.lock"))?;
    lock.try_lock()?;
    let prefix = format!("native-{day}-");
    for folder in fs::read_dir(root)? {
        let folder = folder?;
        if !folder.file_type()?.is_dir()
            || !folder.file_name().to_string_lossy().starts_with(&prefix)
        {
            continue;
        }
        let path = folder.path();
        let marker = path.join("verified");
        if marker.try_exists()? {
            if read_version(&path, &prefix, &vault.owner, key)?.is_some() {
                return Ok(false);
            }
            eprintln!("MemoryPilot retained a damaged image and will verify a new version.");
        }
    }
    let path = root.join(format!("{prefix}{}", super::new_id()?));
    fs::DirBuilder::new().mode(0o700).create(&path)?;
    let mut options = OpenOptions::new();
    options.create_new(true).read(true).write(true).mode(0o600);
    let image = options.open(path.join("memory.redb"))?;
    let head = vault.export_version(&image, key)?;
    image.sync_all()?;
    drop(image);
    let mut stamp = options.open(path.join("pending"))?;
    let nonce = super::XChaCha20Poly1305::generate_nonce(&mut super::OsRng);
    let sealed = marker_cipher(key)
        .encrypt(
            &nonce,
            super::Payload {
                msg: &head,
                aad: prefix.as_bytes(),
            },
        )
        .map_err(|_| "Cannot seal checkpoint")?;
    stamp.write_all(nonce.as_slice())?;
    stamp.write_all(&sealed)?;
    stamp.sync_all()?;
    fs::rename(path.join("pending"), path.join("verified"))?;
    File::open(path)?.sync_all()?;
    File::open(root)?.sync_all()?;
    Ok(true)
}
fn today() -> String {
    chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now())
        .format("%Y-%m-%d")
        .to_string()
}
fn cloud_root() -> Fallible<std::path::PathBuf> {
    let cloud = dirs::home_dir()
        .ok_or("Missing home")?
        .join("Library/Mobile Documents/com~apple~CloudDocs/MemoryPilot");
    if cloud.canonicalize()? != cloud {
        return Err("Invalid cloud directory".into());
    }
    Ok(cloud)
}
fn daily(vault: &std::sync::Mutex<Vault>, day: &str, cloud: &Path) -> Fallible<bool> {
    let snapshot = vault.lock().map_err(|_| "Vault lock")?.snapshot()?;
    let key = key_for(&snapshot.owner, true)?;
    publish(cloud, day, &snapshot, &key)
}
/// The live service and the isolated launch test use distinct destinations.
pub(super) fn start(vault: Vault) -> Fallible<std::sync::Arc<std::sync::Mutex<Vault>>> {
    schedule(vault, None)
}
type Trial = (
    std::path::PathBuf,
    std::sync::mpsc::SyncSender<Option<(String, bool)>>,
);
fn schedule(
    vault: Vault,
    trial: Option<Trial>,
) -> Fallible<std::sync::Arc<std::sync::Mutex<Vault>>> {
    let vault = std::sync::Arc::new(std::sync::Mutex::new(vault));
    attach(&vault)?;
    let handle = std::sync::Arc::downgrade(&vault);
    std::thread::Builder::new()
        .name("native-daily".into())
        .spawn(move || {
            let mut verified = None;
            while let Some(active) = handle.upgrade() {
                let day = today();
                if verified.as_ref() != Some(&day) {
                    let attempt = trial
                        .as_ref()
                        .map_or_else(cloud_root, |t| Ok(t.0.clone()))
                        .and_then(|root| daily(&active, &day, &root));
                    if let Some((_, notify)) = &trial {
                        let _ = notify.send(attempt.ok().map(|created| (day, created)));
                        break;
                    }
                    match attempt {
                        Ok(_) => verified = Some(day),
                        Err(_) => eprintln!(
                            "MemoryPilot daily backup unavailable. Check iCloud and LocalVault."
                        ),
                    }
                }
                drop(active);
                std::thread::sleep(std::time::Duration::from_secs(900));
            }
        })?;
    Ok(vault)
}
/// Only a purpose-built copy can have this authenticated owner.
fn open_trial(folder: &Path) -> Fallible<(&str, Vault)> {
    use std::os::unix::fs::MetadataExt;
    let label = folder
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("Missing trial label")?;
    if !label.starts_with("mp-trial-")
        || !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        || folder.canonicalize()? != folder
        || folder.metadata()?.mode() & 0o077 != 0
    {
        return Err("Not a private trial".into());
    }
    let path = folder.join("trial.redb");
    if path.canonicalize()? != path || path.metadata()?.nlink() != 1 {
        return Err("Invalid trial path".into());
    }
    let head: [u8; 32] = std::fs::read(folder.join("trial.head"))?
        .try_into()
        .map_err(|_| "Invalid checkpoint")?;
    let vault = reopen(
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)?,
        label,
        head,
    )?;
    Ok((label, vault))
}

pub fn verify_startup(folder: &Path, restore_day: Option<String>) -> Fallible<Value> {
    use std::os::unix::fs::DirBuilderExt;
    let (label, vault) = open_trial(folder)?;
    let manifest = vault.base.manifest()?;
    let root = cloud_root()?.join(label);
    let (active, day, created) = if let Some(date) = restore_day {
        let day = chrono::NaiveDate::parse_from_str(&date, "%Y-%m-%d")?.to_string();
        (
            std::sync::Arc::new(std::sync::Mutex::new(vault)),
            day,
            false,
        )
    } else {
        if !root.try_exists()? {
            std::fs::DirBuilder::new().mode(0o700).create(&root)?;
        }
        let (send, recv) = std::sync::mpsc::sync_channel(1);
        let active = schedule(vault, Some((root.clone(), send)))?;
        let (day, created) = recv
            .recv_timeout(std::time::Duration::from_secs(600))?
            .ok_or("Daily task failed")?;
        (active, day, created)
    };
    let prefix = format!("native-{day}-");
    let mut verified = 0;
    for row in std::fs::read_dir(root)? {
        let row = row?;
        if row.file_name().to_string_lossy().starts_with(&prefix)
            && row.path().join("verified").is_file()
        {
            let mut recovered = recover_daily(&row.path(), &day, label)?;
            let original = active.lock().map_err(|_| "Vault lock")?;
            if recovered.base.manifest()? != manifest
                || recovered.head.0 != original.head.0
                || recovered.full_default() != original.full_default()
                || recovered.head.1 == original.head.1
            {
                return Err("Rehearsal mismatch".into());
            }
            drop(original);
            let mut peer = super::mcp::Peer::new(label, "trial", recovered.connect("trial")?);
            let input=br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"protection_status","arguments":{}}}
"#;
            let mut output = Vec::new();
            peer.serve(
                &std::sync::Mutex::new(recovered),
                None,
                &input[..],
                &mut output,
            )?;
            let replies = serde_json::Deserializer::from_slice(&output)
                .into_iter::<Value>()
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if replies.len() != 2
                || replies[0]["result"]["protocolVersion"] != "2025-06-18"
                || replies[1]["id"] != 2
                || serde_json::from_str::<Value>(
                    replies[1]["result"]["content"][0]["text"]
                        .as_str()
                        .ok_or("No policy")?,
                )? != json!({"reversible":true,"permanent_deletion":false})
            {
                return Err("Restored MCP policy mismatch".into());
            }
            verified += 1;
        }
    }
    if verified != 1 {
        return Err("Expected one daily version".into());
    }
    Ok(json!({"mcp":true,"created":created,"verified":verified,"tables":manifest.len(),"day":day}))
}
/// Native stdio on an authenticated disposable copy only. Never publish its
/// test writes to iCloud or attach the installed server's profile.
pub fn serve_trial(folder: &Path) -> Fallible<()> {
    use rust_recall_lab::VerifiedEngine;
    use std::os::unix::fs::OpenOptionsExt;
    let (label, mut vault, model) = std::thread::scope(|scope| -> Fallible<_> {
        let loading = std::thread::Builder::new()
            .name("trial-models".into())
            .spawn_scoped(scope, || -> std::result::Result<_, String> {
                (|| -> Fallible<_> {
                    VerifiedEngine::open(
                        Path::new(&std::env::var("RECALL_JINA_DIR")?),
                        Path::new(&std::env::var("RECALL_RANK_TOKENIZER")?),
                        Path::new(&std::env::var("RECALL_RANK_WEIGHTS")?),
                    )
                })()
                .map_err(|error| error.to_string())
            })?;
        let (label, vault) = open_trial(folder)?;
        Ok((
            label,
            vault,
            loading.join().map_err(|_| "Model loader panicked")??,
        ))
    })?;
    if !vault.full_default() {
        return Err("Expected full trial access".into());
    }
    let directory = folder.to_owned();
    vault.checkpoint_writer = Some(Box::new(move |head| {
        let pending = directory.join("trial.head.pending");
        let mut stamp = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&pending)?;
        stamp.write_all(&head)?;
        stamp.sync_all()?;
        std::fs::rename(pending, directory.join("trial.head"))?;
        File::open(&directory)?.sync_all()?;
        Ok(())
    }));
    let mut peer = super::mcp::Peer::new(label, "trial-host", vault.connect("trial-host")?);
    let active = std::sync::Arc::new(std::sync::Mutex::new(vault));
    attach(&active)?;
    peer.serve(
        &active,
        Some(&model),
        std::io::stdin().lock(),
        std::io::stdout().lock(),
    )
}

fn approve(app: &str, rule: &str, mode: &str) -> bool {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let Ok(_lock) = LOCK.try_lock() else {
        return false;
    };
    if [app, rule, mode].iter().any(|s| {
        s.is_empty()
            || s.len() > 128
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    }) {
        return false;
    }
    let Some(home) = dirs::home_dir() else {
        return false;
    };
    let program = home.join(".local/bin/MemoryPilot");
    if !Command::new("/usr/bin/codesign").args(["--verify","--strict",r#"-R=anchor apple generic and identifier "MemoryPilot" and certificate leaf[subject.OU] = "TB8CC687M3""#]).arg(&program).status().is_ok_and(|s|s.success()){return false}
    let Ok(mut child) = Command::new(program)
        .arg("--local-approval")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let sent = child
        .stdin
        .take()
        .is_some_and(|mut pipe| write!(pipe, "MemoryPilot: {app} / {rule} / {mode}").is_ok());
    let start = std::time::Instant::now();
    while sent && start.elapsed().as_secs() < 70 {
        match child.try_wait() {
            Ok(Some(status)) => {
                return status.success()
                    && child
                        .wait_with_output()
                        .is_ok_and(|o| o.stdout == b"approved\n")
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(100)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}
pub fn attach(vault: &std::sync::Arc<std::sync::Mutex<Vault>>) -> Fallible<()> {
    vault
        .lock()
        .map_err(|_| "Vault lock")?
        .bind_approval(approve);
    super::panel::Panel::attach(vault, |write| {
        approve(
            "MemoryPilot",
            "access",
            if write { "change" } else { "read" },
        )
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_complete_verified_days_count() -> Fallible<()> {
        let dir = std::env::temp_dir()
            .canonicalize()?
            .join(super::super::new_id()?);
        std::fs::create_dir(&dir)?;
        let file = File::create_new(dir.join("active"))?;
        let store = Transfer::from_file(file, &[1; 32])?;
        store.seal(&[])?;
        let vault = Vault::provision(store, "owner")?.snapshot()?;
        std::fs::create_dir(dir.join("native-2026-01-01-incomplete"))?;
        assert!(publish(&dir, "2026-01-01", &vault, &[2; 32])?);
        assert!(!publish(&dir, "2026-01-01", &vault, &[2; 32])?);
        assert!(publish(&dir, "2026-01-01", &vault, &[3; 32]).is_err());
        let damaged = std::fs::read_dir(&dir)?
            .filter_map(|row| row.ok())
            .map(|row| row.path().join("memory.redb"))
            .find(|path| path.is_file())
            .ok_or("Missing image")?;
        std::fs::write(&damaged, b"synthetic corruption")?;
        assert!(publish(&dir, "2026-01-01", &vault, &[2; 32])?);
        assert_eq!(std::fs::read(damaged)?, b"synthetic corruption");
        assert!(publish(&dir, "2026-01-02", &vault, &[2; 32])?);
        let marker = std::fs::read_dir(&dir)?
            .filter_map(|row| row.ok())
            .find(|row| {
                row.file_name()
                    .to_string_lossy()
                    .starts_with("native-2026-01-02-")
            })
            .ok_or("Missing version")?
            .path()
            .join("verified");
        std::fs::write(&marker, b"damaged")?;
        assert!(publish(&dir, "2026-01-02", &vault, &[2; 32])?);
        assert_eq!(std::fs::read(marker)?, b"damaged");
        drop(vault);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[test]
    fn unavailable_never_creates_a_vault_or_falls_back() -> Fallible<()> {
        let reference =
            json!({"account_id":"owner","vault_id":"personal","id":"active","title":ACTIVE_TITLE});
        let mut listing = json!({"vaults":[{"account_id":"owner","id":"personal","role":"owner","kind":"personal","autofill_only":false}]});
        verify_personal(&listing, &reference)?;
        listing["vaults"][0]["kind"] = json!("shared");
        assert!(verify_personal(&listing, &reference).is_err());
        let path = std::env::temp_dir().join(format!("mp-active-key-{}", std::process::id()));
        let f = File::create_new(&path)?;
        std::fs::remove_file(path)?;
        assert!(
            open_existing(f.try_clone()?, "owner", &reference, [0; 32], || panic!(
                "empty file must fail first"
            ))
            .is_err()
        );
        assert_eq!(f.metadata()?.len(), 0);
        let fake = || Zeroizing::new("x".repeat(64));
        let key = derive(&fake(), "owner", &reference)?;
        assert_ne!(*key, <[u8; 32]>::from(Sha256::digest(fake().as_bytes())));
        let base = Transfer::from_file(f.try_clone()?, &key)?;
        base.seal(&[])?;
        let mut vault = Vault::provision(base, "owner")?;
        vault.set_full_default(true)?;
        let pass = vault.connect("agent")?;
        let id = vault.session("owner", "agent", &pass)?.add(
            super::super::Scope::Global,
            "fact",
            "sample",
        )?;
        let checkpoint = vault.head.1;
        drop(vault);
        assert!(
            open_existing(f.try_clone()?, "owner", &reference, checkpoint, || Err(
                "Locked".into()
            ))
            .is_err()
        );
        assert!(
            open_existing(f.try_clone()?, "owner", &reference, checkpoint, || Ok(
                Zeroizing::new("y".repeat(64))
            ))
            .is_err()
        );
        let mut reopened = open_existing(f, "owner", &reference, checkpoint, || Ok(fake()))?;
        assert_eq!(
            reopened
                .session("owner", "agent", &pass)?
                .get(&id)
                .unwrap()
                .content,
            "sample"
        );
        Ok(())
    }
}
