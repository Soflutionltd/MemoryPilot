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
        || reference["title"] != ACTIVE_TITLE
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
#[cfg(test)]
mod tests {
    use super::*;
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
