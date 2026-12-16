//! Encryption at rest for `credential` memories.
//!
//! The SQLite file used to hold logins, keys and tokens in clear. A
//! sealed credential now stores:
//!   - `content`  = "🔒 " + a masked label (secrets replaced by ••••), so
//!     search, FTS and embeddings still find "login admin La Villart";
//!   - `metadata.enc` = base64(nonce ‖ XChaCha20-Poly1305(original)).
//!
//! Reads never decrypt: every tool sees the masked label, and a serialized
//! credential carries a `secret` pointer (where the value lives, how to ask
//! for it) instead of the value. `reveal_secret` is the only way out, after
//! the user confirms in a native dialog; each request is audited without
//! the value. `MEMORYPILOT_SECRETS=reveal` restores transparent decryption.
//!
//! The 256-bit key lives in the macOS login Keychain (service
//! "MemoryPilot", account "credentials-key-v2"), created on first use through the
//! Keychain Services API. On other systems it falls back to a 0600 key file
//! next to the database. If no key can be obtained, nothing is sealed
//! (never lose data because of a missing key).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use chacha20poly1305::aead::{Aead, AeadCore, KeyInit, OsRng};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rusqlite::params;

use super::{queue_embedding_job, Database, Memory};
use crate::secrets::made_of_words;

pub const SEAL_PREFIX: &str = "🔒 ";
const KEYCHAIN_SERVICE: &str = "MemoryPilot";
const KEYCHAIN_ACCOUNT: &str = "credentials-key-v2";

static KEY: OnceLock<Option<[u8; 32]>> = OnceLock::new();

fn decode_key(text: &str) -> Option<[u8; 32]> {
    let bytes = B64.decode(text.trim()).ok()?;
    bytes.try_into().ok()
}

// Tests use a generated key instead (see `key`).
#[cfg(all(target_os = "macos", not(test)))]
fn load_or_create_key() -> Option<[u8; 32]> {
    // Keychain Services API directly: the key never appears on a command
    // line (visible to `ps`) as it would with /usr/bin/security -w.
    use security_framework::passwords::{get_generic_password, set_generic_password};
    if std::env::var("MEMORYPILOT_VAULT").map(|v| v == "off").unwrap_or(false) {
        return None;
    }
    // errSecItemNotFound: the only case where a new key may be created. A
    // refused or failed read must never replace the key that sealed the data.
    const ITEM_NOT_FOUND: i32 = -25300;
    match get_generic_password(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT) {
        Ok(found) => return decode_key(&String::from_utf8_lossy(&found)),
        Err(error) if error.code() == ITEM_NOT_FOUND => {}
        Err(error) => {
            eprintln!("[MemoryPilot] Vault: Keychain read failed ({}), key left untouched.", error.code());
            return None;
        }
    }
    let key = XChaCha20Poly1305::generate_key(&mut OsRng);
    let encoded = B64.encode(key);
    set_generic_password(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT, encoded.as_bytes()).ok()?;
    // Read back: only trust a key the Keychain actually returns.
    let check = get_generic_password(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT).ok()?;
    decode_key(&String::from_utf8_lossy(&check))
}

#[cfg(all(not(target_os = "macos"), not(test)))]
fn load_or_create_key() -> Option<[u8; 32]> {
    if std::env::var("MEMORYPILOT_VAULT").map(|v| v == "off").unwrap_or(false) {
        return None;
    }
    let path = crate::layout::path(crate::layout::Area::Config, "credentials.key")?;
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    load_or_create_key_file(&path)
}

/// A new file for this user only (0600 from its creation on Unix), holding
/// `text`. Fails when `path` exists.
#[cfg(any(not(target_os = "macos"), test))]
fn write_new_private_file(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

/// The key of the key file at `path`, created when missing. Several
/// processes may start at once: the key is written whole to a private draft,
/// then linked under the final name, which fails when another process got
/// there first. Every one of them then reads the same file, so none seals
/// with a key the others replaced. An existing file is never replaced, even
/// an unreadable one.
#[cfg(any(not(target_os = "macos"), test))]
fn load_or_create_key_file(path: &Path) -> Option<[u8; 32]> {
    if !path.exists() {
        let encoded = B64.encode(XChaCha20Poly1305::generate_key(&mut OsRng));
        let draft = path.with_extension(format!("{}.draft", uuid::Uuid::new_v4()));
        let linked = write_new_private_file(&draft, &encoded).and_then(|_| std::fs::hard_link(&draft, path));
        let _ = std::fs::remove_file(&draft);
        // A file system without hard links: exclusive creation of the file itself.
        if linked.is_err() && !path.exists() {
            let _ = write_new_private_file(path, &encoded);
        }
    }
    decode_key(&std::fs::read_to_string(path).ok()?)
}

fn key() -> Option<&'static [u8; 32]> {
    // Tests never touch the Keychain: an unsigned test binary reading the
    // item would make macOS show an access prompt and block.
    #[cfg(test)]
    {
        KEY.get_or_init(|| {
            let generated = XChaCha20Poly1305::generate_key(&mut OsRng);
            let mut key = [0u8; 32];
            key.copy_from_slice(&generated);
            Some(key)
        })
        .as_ref()
    }
    #[cfg(not(test))]
    {
        KEY.get_or_init(load_or_create_key).as_ref()
    }
}

/// The vault key if it already exists: never created, never prompted for
/// beyond a Keychain read.
fn existing_key() -> Option<[u8; 32]> {
    #[cfg(test)]
    {
        key().copied()
    }
    #[cfg(not(test))]
    {
        if let Some(found) = KEY.get() {
            return *found;
        }
        if std::env::var("MEMORYPILOT_VAULT").map(|v| v == "off").unwrap_or(false) {
            return None;
        }
        #[cfg(target_os = "macos")]
        let found = security_framework::passwords::get_generic_password(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT)
            .ok()
            .and_then(|bytes| decode_key(&String::from_utf8_lossy(&bytes)));
        #[cfg(not(target_os = "macos"))]
        let found = dirs::home_dir()
            .and_then(|_| crate::layout::path(crate::layout::Area::Config, "credentials.key"))
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| decode_key(&text));
        if let Some(key) = found {
            let _ = KEY.set(Some(key));
        }
        found
    }
}

/// Clear texts of the credentials of `db_path`, through a read-only
/// connection: used to recognise their values elsewhere, never stored.
/// Sealed credentials are left out when the key is unavailable.
/// How many credentials the database holds, and how many of them can be
/// read in clear right now (all of them unless the vault key is out of
/// reach). A filter fed with fewer than all would let the others through.
pub fn credentials_readable(db_path: &std::path::Path) -> Result<(usize, usize), String> {
    let conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("open {}: {}", db_path.display(), e))?;
    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM memories WHERE kind = 'credential'", [], |row| row.get(0))
        .map_err(|e| e.to_string())?;
    Ok((total as usize, credential_clear_texts(db_path)?.len()))
}

/// How many credentials the database holds and when one last changed: a
/// value that moves whenever a credential is stored, changed or removed.
pub(crate) fn credentials_signature(db_path: &std::path::Path) -> Result<(usize, String), String> {
    let conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("open {}: {}", db_path.display(), e))?;
    conn.query_row(
        "SELECT COUNT(*), COALESCE(MAX(updated_at), '') FROM memories WHERE kind = 'credential'",
        [],
        |row| Ok((row.get::<_, i64>(0)? as usize, row.get(1)?)),
    )
    .map_err(|e| e.to_string())
}

pub(crate) fn credential_clear_texts(db_path: &std::path::Path) -> Result<Vec<String>, String> {
    let conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("open {}: {}", db_path.display(), e))?;
    let mut stmt = conn
        .prepare("SELECT content, metadata FROM memories WHERE kind = 'credential'")
        .map_err(|e| e.to_string())?;
    let rows: Vec<(String, Option<String>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|e| e.to_string())?
        .flatten()
        .collect();
    let key = if rows.iter().any(|(content, _)| content.starts_with(SEAL_PREFIX)) { existing_key() } else { None };
    Ok(rows
        .into_iter()
        .filter_map(|(content, metadata)| {
            if !content.starts_with(SEAL_PREFIX) {
                return Some(content);
            }
            let metadata: serde_json::Value = serde_json::from_str(&metadata?).ok()?;
            decrypt_with(key.as_ref()?, metadata.get("enc")?.as_str()?)
        })
        .collect())
}

fn encrypt(plain: &str) -> Option<String> {
    Some(B64.encode(encrypt_bytes(key()?, plain.as_bytes())?))
}

pub(crate) fn decrypt(encoded: &str) -> Option<String> {
    decrypt_with(key()?, encoded)
}

fn decrypt_with(key: &[u8; 32], encoded: &str) -> Option<String> {
    String::from_utf8(decrypt_bytes(key, &B64.decode(encoded).ok()?)?).ok()
}

/// XChaCha20-Poly1305 of `plain` (24-byte nonce then ciphertext).
pub fn encrypt_bytes(key: &[u8; 32], plain: &[u8]) -> Option<Vec<u8>> {
    let cipher = XChaCha20Poly1305::new(key.into());
    let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
    let ct = cipher.encrypt(&nonce, plain).ok()?;
    let mut blob = nonce.to_vec();
    blob.extend_from_slice(&ct);
    Some(blob)
}

pub fn decrypt_bytes(key: &[u8; 32], blob: &[u8]) -> Option<Vec<u8>> {
    if blob.len() < 24 {
        return None;
    }
    let (nonce, ct) = blob.split_at(24);
    let cipher = XChaCha20Poly1305::new(key.into());
    cipher.decrypt(XNonce::from_slice(nonce), ct).ok()
}

/// Whether a credential row is already sealed, so that a write leaves it as
/// it is. A row read back from the store keeps its label and its ciphertext,
/// whatever key that ciphertext was made with: sealing it again would
/// replace the secret by its masked label. A new row is sealed only when it
/// carries a ciphertext: the 🔒 prefix alone is a text any caller can type
/// (and callers cannot supply a ciphertext, see `add_memory_to`).
///
/// An existing row counts as sealed when its 🔒 label holds no value in
/// clear, ciphertext or not (sealing a mask would lose the secret for good);
/// `🔒 Stripe: sk_live_…` typed on an update is a new secret to seal.
pub fn already_sealed(content: &str, metadata: Option<&serde_json::Value>, new_row: bool) -> bool {
    if !content.starts_with(SEAL_PREFIX) {
        return false;
    }
    if !new_row {
        return label_is_masked(content);
    }
    metadata
        .and_then(|meta| meta.get("enc"))
        .and_then(|enc| enc.as_str())
        .is_some_and(|enc| !enc.is_empty())
}

/// Whether a 🔒 label holds no value in clear: masking it changes nothing.
pub(crate) fn label_is_masked(content: &str) -> bool {
    let label = content.trim_start_matches(SEAL_PREFIX);
    let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    words(masked_label(label).trim_start_matches(SEAL_PREFIX)) == words(label)
}

/// Searchable masked label plus the ciphertext (base64) for `metadata.enc`.
pub fn seal_text(key: &[u8; 32], plain: &str) -> Option<(String, String)> {
    Some((masked_label(plain), B64.encode(encrypt_bytes(key, plain.as_bytes())?)))
}

/// Wraps a tenant data key with the server master key.
pub fn wrap_key(master: &[u8; 32], dek: &[u8; 32]) -> Option<Vec<u8>> {
    encrypt_bytes(master, dek)
}

pub fn unwrap_key(master: &[u8; 32], wrapped: &[u8]) -> Option<[u8; 32]> {
    decrypt_bytes(master, wrapped)?.try_into().ok()
}

static REVEAL: AtomicBool = AtomicBool::new(false);
static REMOTE: AtomicBool = AtomicBool::new(false);

/// Transparent decryption on read (off by default).
pub(crate) fn set_reveal(on: bool) {
    REVEAL.store(on, Ordering::Relaxed);
}

/// The HTTP server: nobody sits in front of the machine to confirm a reveal.
pub(crate) fn set_remote(on: bool) {
    REMOTE.store(on, Ordering::Relaxed);
}

pub(crate) fn reveal_enabled() -> bool {
    REVEAL.load(Ordering::Relaxed)
}

/// What a read returns for a stored credential: the masked label unless
/// transparent decryption was explicitly turned on.
pub(crate) fn read_content(kind: &str, raw: String, metadata: Option<&serde_json::Value>) -> String {
    if kind != "credential" {
        return raw;
    }
    if reveal_enabled() {
        return unseal(&raw, metadata).unwrap_or(raw);
    }
    shown_label(&raw)
}

/// A stored credential as shown: the label is masked again on every read, so
/// a label written by an older, looser mask never shows its secret.
fn shown_label(stored: &str) -> String {
    masked_label(stored.trim_start_matches(SEAL_PREFIX))
}

/// Sealed row → original text, whatever the read mode.
pub(crate) fn unseal(content: &str, metadata: Option<&serde_json::Value>) -> Option<String> {
    if !content.starts_with(SEAL_PREFIX) {
        return None;
    }
    decrypt(metadata?.get("enc")?.as_str()?)
}

/// Metadata as shown to clients: the ciphertext stays inside.
fn public_metadata(metadata: &serde_json::Value) -> serde_json::Value {
    let mut shown = metadata.clone();
    if let Some(object) = shown.as_object_mut() {
        object.remove("enc");
    }
    shown
}

/// Where the value of a credential lives, from what its label says.
fn secret_location(label: &str, metadata: Option<&serde_json::Value>) -> String {
    if let Some(location) = metadata.and_then(|m| m.get("location")).and_then(|v| v.as_str()) {
        return location.to_string();
    }
    if let Some(reference) = label.split_whitespace().find(|token| token.starts_with("op://")) {
        return reference.trim_end_matches(['.', ',', ';', ')']).to_string();
    }
    if label.to_lowercase().contains("1password") {
        return "1Password (see the label)".into();
    }
    if metadata.and_then(|m| m.get("sealed")).and_then(|v| v.as_bool()) == Some(true) {
        "MemoryPilot vault (encrypted)".into()
    } else {
        "MemoryPilot (not encrypted: no vault key)".into()
    }
}

fn secret_pointer(id: &str, label: &str, metadata: Option<&serde_json::Value>) -> serde_json::Value {
    serde_json::json!({
        "where": secret_location(label, metadata),
        "reveal": { "tool": "memory_admin", "action": "reveal_secret", "args": { "id": id, "reason": "why the value is needed" } },
        "note": "Search, recall and get never return the value. Use the location when you can; reveal_secret asks the user to confirm on screen.",
    })
}

/// The credentials among some memories, as pointers (recall lists carry no id).
pub(crate) fn secret_references<'a>(memories: impl Iterator<Item = &'a Memory>) -> Option<serde_json::Value> {
    let mut seen = std::collections::HashSet::new();
    let items: Vec<serde_json::Value> = memories
        .filter(|memory| memory.kind == "credential" && !reveal_enabled() && seen.insert(memory.id.clone()))
        .map(|memory| {
            let label = shown_label(&memory.content);
            serde_json::json!({ "id": memory.id, "where": secret_location(&label, memory.metadata.as_ref()), "label": label })
        })
        .collect();
    (!items.is_empty()).then(|| {
        serde_json::json!({
            "items": items,
            "reveal": "memory_admin reveal_secret {id, reason}: the user confirms on screen. Prefer the location.",
        })
    })
}

impl serde::Serialize for Memory {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let masked = self.kind == "credential" && !reveal_enabled();
        let content = if masked {
            std::borrow::Cow::Owned(shown_label(&self.content))
        } else {
            std::borrow::Cow::Borrowed(self.content.as_str())
        };
        let mut state = serializer.serialize_struct("Memory", 14)?;
        state.serialize_field("id", &self.id)?;
        state.serialize_field("content", content.as_ref())?;
        state.serialize_field("kind", &self.kind)?;
        state.serialize_field("project", &self.project)?;
        state.serialize_field("tags", &self.tags)?;
        state.serialize_field("source", &self.source)?;
        state.serialize_field("importance", &self.importance)?;
        match &self.expires_at {
            Some(expires_at) => state.serialize_field("expires_at", expires_at)?,
            None => state.skip_field("expires_at")?,
        }
        state.serialize_field("created_at", &self.created_at)?;
        state.serialize_field("updated_at", &self.updated_at)?;
        match &self.metadata {
            Some(metadata) => state.serialize_field("metadata", &public_metadata(metadata))?,
            None => state.skip_field("metadata")?,
        }
        if masked {
            state.serialize_field("secret", &secret_pointer(&self.id, &content, self.metadata.as_ref()))?;
        } else {
            state.skip_field("secret")?;
        }
        match &self.last_accessed_at {
            Some(at) => state.serialize_field("last_accessed_at", at)?,
            None => state.skip_field("last_accessed_at")?,
        }
        state.serialize_field("access_count", &self.access_count)?;
        state.end()
    }
}

/// How a reveal is confirmed: `dialog` (default on macOS) asks the user in a
/// native dialog an agent cannot click; `none` trusts the caller (audit only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevealConfirm {
    Dialog,
    None,
}

impl RevealConfirm {
    pub fn from_env() -> Result<Self, String> {
        match std::env::var("MEMORYPILOT_REVEAL_CONFIRM").ok().as_deref().map(str::trim) {
            None | Some("") | Some("dialog") => Ok(Self::Dialog),
            Some("none") => Ok(Self::None),
            Some(other) => Err(format!("MEMORYPILOT_REVEAL_CONFIRM={} is not valid: use dialog or none", other)),
        }
    }
}

#[cfg(target_os = "macos")]
const DIALOG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// The words of the confirmation dialog.
struct DialogTexts {
    asks: &'static str,
    project: &'static str,
    no_project: &'static str,
    reason: &'static str,
    #[cfg(any(target_os = "macos", test))]
    deny: &'static str,
    #[cfg(any(target_os = "macos", test))]
    reveal: &'static str,
}

const DIALOG_ENGLISH: DialogTexts = DialogTexts {
    asks: "An agent asks for the value of this secret:",
    project: "Project:",
    no_project: "none",
    reason: "Reason:",
    #[cfg(any(target_os = "macos", test))]
    deny: "Deny",
    #[cfg(any(target_os = "macos", test))]
    reveal: "Reveal",
};

const DIALOG_FRENCH: DialogTexts = DialogTexts {
    asks: "Un agent demande la valeur de ce secret :",
    project: "Projet :",
    no_project: "aucun",
    reason: "Motif :",
    #[cfg(any(target_os = "macos", test))]
    deny: "Refuser",
    #[cfg(any(target_os = "macos", test))]
    reveal: "Révéler",
};

/// English, unless `locale` (`fr_FR.UTF-8`, `fr-CA`...) is one the dialog is
/// translated into.
fn dialog_texts(locale: &str) -> &'static DialogTexts {
    if locale.trim().to_lowercase().starts_with("fr") {
        &DIALOG_FRENCH
    } else {
        &DIALOG_ENGLISH
    }
}

/// The user's locale: `LC_ALL`, `LC_MESSAGES`, `LANG`, then the macOS setting
/// (a server started by a desktop app has none of the variables).
pub fn user_locale() -> String {
    let from_environment = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|variable| std::env::var(variable).ok())
        .find(|value| !value.trim().is_empty() && value != "C" && value != "POSIX");
    if let Some(locale) = from_environment {
        return locale;
    }
    #[cfg(target_os = "windows")]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetUserDefaultLocaleName(buffer: *mut u16, count: i32) -> i32;
        }
        let mut buffer = [0u16; 85];
        // SAFETY: count is the writable length in UTF-16 code units.
        let count = unsafe { GetUserDefaultLocaleName(buffer.as_mut_ptr(), buffer.len() as i32) };
        if count > 1 {
            return String::from_utf16_lossy(&buffer[..count as usize - 1]);
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mut command = std::process::Command::new("/usr/bin/defaults");
        command.args(["read", "-g", "AppleLocale"]);
        if let Some(locale) = crate::connectors::run_with_timeout(command, None, std::time::Duration::from_secs(2)) {
            return locale;
        }
    }
    String::new()
}

#[cfg(target_os = "macos")]
fn ask_user(message: &str, texts: &DialogTexts) -> Result<bool, String> {
    let osascript = std::path::Path::new("/usr/bin/osascript");
    if !osascript.exists() {
        return Err("osascript not found: no way to ask for confirmation".into());
    }
    // The text goes through argv, never into the script: no AppleScript injection.
    let mut command = std::process::Command::new(osascript);
    command.args([
        "-e",
        "on run argv",
        "-e",
        "display dialog (item 1 of argv) with title \"MemoryPilot\" buttons {(item 2 of argv), (item 3 of argv)} default button 1 cancel button 1 with icon caution giving up after 55",
        "-e",
        "end run",
        "--",
        message,
        texts.deny,
        texts.reveal,
    ]);
    let answer = crate::connectors::run_with_timeout(command, None, DIALOG_TIMEOUT).unwrap_or_default();
    Ok(answer.contains(&format!("button returned:{}", texts.reveal)) && !answer.contains("gave up:true"))
}

#[cfg(not(target_os = "macos"))]
fn ask_user(_message: &str, _texts: &DialogTexts) -> Result<bool, String> {
    Err("no confirmation dialog on this system: set MEMORYPILOT_REVEAL_CONFIRM=none to allow reveals with audit only".into())
}

/// Where the audit of `db_path` goes: `logs/` for the user's own database,
/// next to the file for any other one (tests, `--db`, `MEMORYPILOT_DB`), so
/// a temporary database never writes into the real audit trail.
fn audit_dir(db_path: Option<&str>) -> Option<PathBuf> {
    let db_path = Path::new(db_path.filter(|path| !path.is_empty())?);
    let resolved = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let own = crate::layout::path(crate::layout::Area::Data, "memory.db");
    if own.is_some_and(|own| resolved(&own) == resolved(db_path)) {
        return crate::layout::dir(crate::layout::Area::Logs);
    }
    db_path.parent().map(Path::to_path_buf)
}

fn audit(db_path: Option<&str>, memory: &Memory, reason: &str, outcome: &str) {
    let Some(dir) = audit_dir(db_path) else {
        return;
    };
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let line = serde_json::json!({
        "at": chrono::Utc::now().to_rfc3339(),
        "id": memory.id,
        "project": memory.project,
        "label": memory.content,
        "reason": reason,
        "outcome": outcome,
    });
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("reveal-audit.log")) {
        let _ = writeln!(file, "{}", line);
    }
}

impl Database {
    /// Clear text of a credential, read straight from the row (no confirmation:
    /// callers are internal, `reveal_secret` is the tool entry point).
    pub(crate) fn credential_clear_text(&self, id: &str) -> Result<Option<String>, String> {
        let row: Option<(String, Option<String>)> = self
            .conn
            .query_row(
                "SELECT content, metadata FROM memories WHERE id=?1 AND kind='credential'",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        let Some((content, metadata)) = row else {
            return Ok(None);
        };
        if !content.starts_with(SEAL_PREFIX) {
            return Ok(Some(content));
        }
        let metadata: Option<serde_json::Value> = metadata.and_then(|m| serde_json::from_str(&m).ok());
        unseal(&content, metadata.as_ref())
            .map(Some)
            .ok_or_else(|| format!("Credential {} cannot be decrypted with this machine's key", id))
    }

    /// The value of a credential, after the user said yes. Every request is
    /// written to reveal-audit.log (see `audit_dir`), without the value.
    /// The value comes from 1Password when the credential points there, else
    /// from the local encrypted copy; the source is returned with it.
    pub fn reveal_secret(&self, id: &str, reason: &str, confirm: RevealConfirm) -> Result<(Memory, String, &'static str), String> {
        let reason = reason.trim();
        if reason.is_empty() {
            return Err("reason required: say why the value is needed".into());
        }
        let memory = self.get_memory(id)?.ok_or_else(|| format!("Not found: {}", id))?;
        if memory.kind != "credential" {
            return Err(format!("{} is a {}, not a credential: get_memory returns it in full", id, memory.kind));
        }
        if REMOTE.load(Ordering::Relaxed) && !reveal_enabled() {
            audit(self.conn.path(), &memory, reason, "refused_remote");
            return Err("Reveals are off on the HTTP server (MEMORYPILOT_HTTP_SECRETS=on allows them)".into());
        }
        // A location is metadata any caller could have edited: only an item of
        // the vault MemoryPilot was given is read, and the dialog shows which.
        let reference = match memory.metadata.as_ref().and_then(|m| m.get("location")).and_then(|v| v.as_str()) {
            Some(location) if location.starts_with("op://") => {
                let vault = crate::onepassword::vault()?;
                if !crate::onepassword::is_in_vault(location, &vault) {
                    audit(self.conn.path(), &memory, reason, "refused_location");
                    return Err(format!(
                        "{} points to a 1Password item outside the vault MemoryPilot uses ({}): not read",
                        id, vault
                    ));
                }
                Some(location.to_string())
            }
            _ => None,
        };
        if confirm == RevealConfirm::Dialog {
            let label = memory.content.trim_start_matches(SEAL_PREFIX);
            let texts = dialog_texts(&user_locale());
            let mut message = format!(
                "{}\n\n{}\n\n{} {}\n{} {}",
                texts.asks,
                label.chars().take(200).collect::<String>(),
                texts.project,
                memory.project.as_deref().unwrap_or(texts.no_project),
                texts.reason,
                reason.chars().take(300).collect::<String>(),
            );
            if let Some(reference) = &reference {
                message.push_str(&format!("\n1Password: {}", reference));
            }
            match ask_user(&message, texts) {
                Ok(true) => {}
                Ok(false) => {
                    audit(self.conn.path(), &memory, reason, "refused");
                    return Err("The user did not confirm (refused or no answer within 55 s)".into());
                }
                Err(error) => {
                    audit(self.conn.path(), &memory, reason, "no_dialog");
                    return Err(error);
                }
            }
        }
        let from_onepassword = reference.as_deref().and_then(|reference| crate::onepassword::read(reference).ok());
        let (value, source) = match from_onepassword {
            Some(value) => (value, "1password"),
            None => (
                self.credential_clear_text(id)?.ok_or_else(|| format!("Not found: {}", id))?,
                "memorypilot",
            ),
        };
        audit(self.conn.path(), &memory, reason, if confirm == RevealConfirm::Dialog { "revealed" } else { "revealed_unconfirmed" });
        Ok((memory, value, source))
    }
}


const SECRET_KEYWORDS: &[&str] = &[
    "password", "passwd", "pwd", "mdp", "pass", "passe", "token", "secret", "key", "clé", "cle",
];

/// Words announcing a password; the value usually follows within two tokens.
const PASSWORD_KEYWORDS: &[&str] = &["password", "passwd", "pwd", "mdp", "pass", "passe"];

/// After a password keyword, these say where the secret lives, not what it is.
const SECRET_REFERENCES: &[&str] = &[
    "1password", "op-sof", "trousseau", "keychain", "stocké", "stockée", "stored", "dans", "in", "via",
    "voir", "see", "env", "variable", "secret", "manager", "••••", "redacted", "masked", "masqué", "oublié",
    "reset", "réinitialisation", "requis", "required", "de", "du", "à", "a", "le", "la", "the", "is",
    "est", "no", "non", "aucun", "sans", "changé", "changed", "et", "and",
];

const PASSWORD_SYMBOLS: &[char] = &['!', '@', '#', '$', '%', '^', '&', '*', '?', '+', '=', '~', '§', '€', '£'];

fn is_email(core: &str) -> bool {
    match core.split_once('@') {
        Some((user, domain)) => {
            !user.is_empty()
                && domain.contains('.')
                && !domain.ends_with('.')
                && user.chars().chain(domain.chars()).all(|c| c.is_alphanumeric() || "._+-".contains(c))
        }
        None => false,
    }
}

/// Words naming a public identifier: the value next to them is looked up, not secret.
const IDENTIFIER_WORDS: &[&str] = &[
    "id", "ids", "sid", "uuid", "guid", "account", "zone", "tag", "team", "project", "projet", "folder",
    "dossier", "parent", "doc", "kv", "d1", "namespace", "bucket", "database", "commit", "sha", "hash",
    "ref", "item", "build", "workspace", "org", "ruleset", "rule", "compte", "identifiant", "zones",
];

/// Words that make a nearby identifier word irrelevant: the value is a secret.
const SECRET_CONTEXT_WORDS: &[&str] = &["bearer", "credential", "credentials", "apikey", "signing"];

/// Public object ids that only point at a resource (Stripe, Vercel).
const PUBLIC_ID_PREFIXES: &[&str] = &["acct_", "prod_", "price_", "plink_", "cus_", "sub_", "evt_", "we_", "prj_", "team_"];

/// Prefixes of known credential formats: secret whatever the surrounding words say.
const SECRET_PREFIXES: &[&str] = &[
    "sk-", "sk_", "rk_live_", "rk_test_", "whsec_", "ghp_", "gho_", "github_pat_", "glpat-", "sbp_", "xox", "AKIA", "AIza",
];

const FILE_EXTENSIONS: &[&str] = &[
    "p8", "p12", "pem", "pdf", "json", "rs", "ts", "js", "py", "dart", "swift", "svelte", "sql", "sh", "md", "txt",
    "png", "jpg", "jpeg", "webp", "svg", "zip", "dmg", "app", "csv", "yml", "yaml", "toml", "html", "css", "mp4",
    "mov", "log", "plist", "ipa", "apk", "aab", "tar", "gz", "icc", "icm",
];

/// More extensions, read strictly: the name before them must not look
/// like a value on its own (`Hx9!kLm2pQ.c`, `Zq8xW3kLp9RtYv2m.ini`). The
/// first list stays lenient because key files are named after their key
/// id (`AuthKey_77ZLGAGK7W.p8`), which is what one searches for.
const MORE_FILE_EXTENSIONS: &[&str] = &[
    "xlsx", "xls", "docx", "doc", "pptx", "ppt", "odt", "ods", "numbers", "pages", "gif", "heic", "mp3", "wav",
    "webm", "ttf", "otf", "woff", "woff2", "xml", "ini", "lock", "bak", "db", "sqlite", "tsx", "jsx", "kt", "go",
    "rb", "php", "java", "c", "h", "cpp",
];

/// A known prefix followed by a value: the prefix alone (`sk_live`, « AIza ») is a mention.
fn has_secret_prefix(core: &str) -> bool {
    SECRET_PREFIXES
        .iter()
        .any(|prefix| core.strip_prefix(prefix).is_some_and(|rest| rest.chars().filter(|c| c.is_alphanumeric()).count() >= 12))
        || (core.starts_with("eyJ") && core.matches('.').count() >= 2)
}

/// An amount or a measure (`19,99€/mois`, `~$20/mo`, `£500`, `~50-60ms`).
fn is_quantity(core: &str) -> bool {
    let core = core.trim_start_matches(['~', '≈', '<', '>', '+', '±']);
    let (amount, unit) = core.split_once('/').unwrap_or((core, ""));
    if !unit.chars().all(char::is_alphabetic) {
        return false;
    }
    let amount = amount.trim_matches(['$', '€', '£', '¥', '%']);
    let number = amount.trim_end_matches(char::is_alphabetic);
    amount.chars().count() - number.chars().count() <= 3
        && number.starts_with(|c: char| c.is_ascii_digit())
        && number.chars().all(|c| c.is_ascii_digit() || ".,-".contains(c))
}

/// A benchmark result or a conversion (`R@5=97.4%`, `R@5=62.4%->68.8%`, `80%=12MB`).
fn is_metric(core: &str) -> bool {
    let operators = ['=', '<', '>', ':'];
    let mut parts = core.split(operators).filter(|part| !part.is_empty());
    let first = parts.next().unwrap_or_default();
    core.contains(operators)
        && core.rsplit(operators).next().is_some_and(is_quantity)
        && (core.ends_with('%') || is_quantity(first))
}

/// An Apple app identifier, Team ID then bundle (`AB12CD345E.com.soflution.app`).
fn is_apple_app_id(core: &str) -> bool {
    let core = core.rsplit(':').next().unwrap_or(core); // `applinks:…`, `webcredentials:…`
    core.split_once('.').is_some_and(|(team, bundle)| {
        team.len() == 10
            && team.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            && bundle.contains('.')
            && bundle.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || ".-".contains(c))
    })
}

/// A package with its version (`mcp-remote@0.15.1`, `@scope/pkg@1.2.0`, `actions/checkout@v4`).
fn is_package_spec(core: &str) -> bool {
    let Some((name, version)) = core.rsplit_once('@') else { return false };
    let name = name.strip_prefix('@').unwrap_or(name);
    let version = version.trim_start_matches(['^', '~', 'v']);
    !name.is_empty()
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_./".contains(c))
        && version.starts_with(|c: char| c.is_ascii_digit())
        && version.chars().all(|c| c.is_ascii_alphanumeric() || ".-+".contains(c))
}

/// A GitHub security advisory id (`GHSA-gcqx-w48m-w2h4`): three groups of four
/// characters from GitHub's fixed alphabet.
fn is_advisory_id(core: &str) -> bool {
    let Some(groups) = core.strip_prefix("GHSA-") else { return false };
    let groups: Vec<&str> = groups.split('-').collect();
    groups.len() == 3
        && groups
            .iter()
            .all(|group| group.len() == 4 && group.chars().all(|c| "23456789cfghjmpqrvwx".contains(c)))
}

/// A name followed by a known extension. The name itself must not read
/// as a key: `a8Kf3xQ9mZ2pL7vN4wR8.json` is a key someone saved, not a
/// file worth finding by its name.
fn is_file_name(core: &str) -> bool {
    core.rsplit_once('.').is_some_and(|(stem, extension)| {
        let extension = extension.to_ascii_lowercase();
        if stem.is_empty() || has_secret_prefix(stem) || random_part(stem) {
            return false;
        }
        FILE_EXTENSIONS.contains(&extension.as_str())
            || (MORE_FILE_EXTENSIONS.contains(&extension.as_str()) && !looks_secret(stem))
    })
}

/// A version tag as names carry them (`V22`, `v7`, `v4`): a letter v and
/// one to four digits.
fn is_version_tag(part: &str) -> bool {
    part.strip_prefix(['v', 'V'])
        .is_some_and(|digits| (1..=4).contains(&digits.len()) && digits.chars().all(|c| c.is_ascii_digit()))
}

/// Words, numbers and version tags joined by separators
/// (`IdeeKdo_Selection_Cultura_V22`, `rapport-ventes-v4.16`): a name
/// someone gave, not a value drawn at random.
fn words_and_versions(core: &str) -> bool {
    let parts: Vec<&str> = core.split(['-', '_', '.', ':']).filter(|part| !part.is_empty()).collect();
    let named: Vec<&str> = parts.iter().copied().filter(|part| !is_version_tag(part)).collect();
    named.len() < parts.len() && !named.is_empty() && made_of_words(named.iter().copied()) && named.iter().any(|part| part.chars().filter(|c| c.is_alphabetic()).count() >= 3)
}

/// A long run of letters and digits that is not made of words: the random
/// part of a key, even in lowercase behind a prefix (`sbp_<40 hex>`).
fn random_part(core: &str) -> bool {
    !core.contains('/')
        && core.split(['-', '_', '.', ':']).any(|part| {
            part.chars().count() >= 20
                && part.chars().any(|c| c.is_ascii_digit())
                && part.chars().any(|c| c.is_alphabetic())
                && !made_of_words([part])
        })
}

/// Lowercase words of a label, split on punctuation and camelCase (`(zoneId` -> zone, id).
fn label_words(token: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut previous_lower = false;
    for c in token.chars() {
        if !c.is_alphanumeric() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            previous_lower = false;
            continue;
        }
        if c.is_uppercase() && previous_lower && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        current.extend(c.to_lowercase());
        previous_lower = c.is_lowercase() || c.is_ascii_digit();
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// True when the words just before `index` (same clause, five tokens at most)
/// announce an identifier ("Account ID CF:", "(zoneId", "KV FLIGHTS_KV id",
/// "compte Cloudflare de la cliente") and none of the words of the clause,
/// looked at further back, announces a secret ("le token du compte Cloudflare
/// de la cliente …" stays secret).
fn names_identifier(tokens: &[&str], index: usize) -> bool {
    const IDENTIFIER_REACH: usize = 5;
    const SECRET_REACH: usize = 8;
    let mut identifier = false;
    let mut secret = false;
    let mut seen_word = false;
    for (distance, token) in tokens[..index].iter().rev().take(SECRET_REACH).enumerate() {
        if seen_word && token.ends_with(['.', ';', ',']) {
            break;
        }
        for word in label_words(token) {
            seen_word = true;
            if SECRET_KEYWORDS.contains(&word.as_str()) || SECRET_CONTEXT_WORDS.contains(&word.as_str()) {
                secret = true;
            }
            if distance < IDENTIFIER_REACH && IDENTIFIER_WORDS.contains(&word.as_str()) {
                identifier = true;
            }
        }
    }
    identifier && !secret
}

/// Words joined by '+' or '/' (`BM25+vector`, `iOS+Android`): every part is
/// letters then at most digits, and one is a lowercase word of 4+ letters.
fn joined_words(core: &str) -> bool {
    let parts: Vec<&str> = core.split(['+', '/']).filter(|part| !part.is_empty()).collect();
    parts.len() >= 2
        && parts.iter().all(|part| {
            let letters = part.trim_end_matches(|c: char| c.is_ascii_digit());
            !letters.is_empty() && letters.chars().all(|c| c.is_ascii_alphabetic())
        })
        && parts
            .iter()
            .any(|part| part.len() >= 4 && part.chars().all(|c| c.is_ascii_lowercase()))
}

/// Byte range of the password in a URI with credentials
/// (`postgres://user:password@host`, also behind `NAME=`), if any.
pub(crate) fn uri_password_range(token: &str) -> Option<(usize, usize)> {
    let scheme_end = token.find("://")? + 3;
    let rest = &token[scheme_end..];
    // The userinfo ends at the last '@' before the first '/', '?' or '#'.
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let at = rest[..authority_end].rfind('@')?;
    let colon = rest[..at].find(':')?;
    let (start, end) = (scheme_end + colon + 1, scheme_end + at);
    (end > start).then_some((start, end))
}

/// The token with the password of its URI replaced by the mask.
fn mask_uri_password(token: &str) -> Option<String> {
    let (start, end) = uri_password_range(token)?;
    Some(format!("{}••••{}", &token[..start], &token[end..]))
}

pub(crate) fn looks_secret(token: &str) -> bool {
    let core = token.trim_matches(|c: char| !c.is_alphanumeric() && !PASSWORD_SYMBOLS.contains(&c));
    let is_path = core.starts_with("~/")
        || core.starts_with("./")
        || core.starts_with("../")
        || (core.starts_with('/') && core[1..].contains('/'));
    if is_email(core) || core.contains("://") || is_path {
        return false; // keep emails, URLs and file paths: they are what you search for
    }
    // A setting (`SameSite=Lax`, `max-age=60`, `API_KEY=…`): only its value can be secret.
    if let Some((key, value)) = core.split_once('=') {
        let setting_name = key.chars().count() >= 2 && key.chars().all(|c| c.is_alphabetic() || c == '-' || c == '_');
        let value = value.trim_matches(['"', '\'', '`']);
        if setting_name && !value.is_empty() {
            let name = key.to_lowercase();
            if ["id", "sid", "uuid", "guid"].iter().any(|word| name.ends_with(word)) {
                return has_secret_prefix(value); // `projectId=prj_…`, `CLOUDFLARE_ACCOUNT_ID=…`
            }
            // `license_key=<uuid>`, `client_secret=…`: the name says it, whatever the value looks
            // like, except a plain word (`key=roompilot` names a project).
            let names_password = ["password", "passwd", "pwd"].iter().any(|word| name.ends_with(word));
            let names_secret = ["key", "secret", "token"].iter().any(|word| name.ends_with(word));
            let plain_word = value.chars().all(|c| c.is_lowercase() || "-_:.".contains(c));
            let reference = value.starts_with(['$', '<', '(', '[', '•'])
                || ["env:", "op://", "secret:"].iter().any(|scheme| value.starts_with(scheme));
            if (names_password || (names_secret && !plain_word)) && !reference && value.chars().count() >= 8 {
                return true;
            }
            return looks_secret(value);
        }
    }
    if has_secret_prefix(core) {
        return true;
    }
    // Code, query strings, globs, prices, measures, metrics, package versions and file names.
    if core.contains(['(', ')', '[', ']', '{', '}', '<', '>', ',', '\'', '"', '`', '→'])
        || (core.contains('?') && core.contains('='))
        || core.starts_with("*.")
        || is_apple_app_id(core)
        || is_quantity(core)
        || is_metric(core)
        || is_package_spec(core)
        || is_advisory_id(core)
        || is_file_name(core)
        || PUBLIC_ID_PREFIXES.iter().any(|prefix| core.starts_with(prefix))
    {
        return false;
    }
    let len = core.chars().count();
    let digits = core.chars().filter(|c| c.is_ascii_digit()).count();
    let letters = core.chars().filter(|c| c.is_alphabetic()).count();
    let has_upper = core.chars().any(|c| c.is_uppercase());
    let has_lower = core.chars().any(|c| c.is_lowercase());
    let has_symbol = core.chars().any(|c| PASSWORD_SYMBOLS.contains(&c));
    let classes = [has_upper, has_lower, digits > 0, has_symbol].iter().filter(|b| **b).count();
    // Typical password ("Hx9!kLm2pQ", "0550…aA@!"): short but mixes a symbol, a digit
    // and another class. Words joined by '+' or '/' (`BM25+vector`), paths, decimals
    // (`targetQuality*0.15`) and long hyphenated names are not one.
    let chars: Vec<char> = core.chars().collect();
    let decimal = chars
        .windows(3)
        .any(|w| w[0].is_ascii_digit() && (w[1] == '.' || w[1] == ',') && w[2].is_ascii_digit());
    let password_like = len >= 8
        && has_symbol
        && digits > 0
        && letters >= 2
        && classes >= 3
        && !core.contains('/')
        && !decimal
        && core.matches('-').count() < 3
        && !joined_words(core);
    let separators = ['-', '_', '.', ':'];
    let word_like = made_of_words(core.split(separators).filter(|part| !part.is_empty())) || words_and_versions(core);
    // Long random token. Lowercase words joined by separators
    // (`multilingual-e5-small`, `x86_64-unknown-linux-musl`) and camelCase names are not keys.
    let separated = core.contains(separators);
    let random_token = len >= 16
        && digits > 0
        && letters > 0
        && !core.contains('/')
        && !decimal
        && !word_like
        && (!separated || (has_upper && has_lower));
    // A long random part behind a prefix, even in lowercase (`sbp_<40 hex>`, `glpat-…`).
    random_token || random_part(core) || password_like
}

/// True when the text holds a secret VALUE (key, token, password), not
/// merely talks about secrets ("secrets Cloudflare", "clé dans 1Password").
pub(crate) fn contains_secret_value(content: &str) -> bool {
    find_secret_value(content).is_some()
}

/// The first secret value of the text (best effort: the full text stays the reference).
pub(crate) fn find_secret_value(content: &str) -> Option<String> {
    let tokens: Vec<&str> = content.split_whitespace().collect();
    for (index, token) in tokens.iter().enumerate() {
        if let Some((start, end)) = uri_password_range(token) {
            let password = &token[start..end];
            if password != "••••" && !password.starts_with('$') && !password.starts_with('<') {
                return Some(password.to_string());
            }
        }
        if looks_secret(token) {
            let core = token.trim_matches(|c: char| !c.is_alphanumeric() && !PASSWORD_SYMBOLS.contains(&c));
            // Identifiers never hold a password symbol: "account: x@y.com Hx9!kLm2" stays secret.
            let identifier_shape = core.chars().all(|c| c.is_alphanumeric() || "-_.".contains(c));
            if identifier_shape && !has_secret_prefix(core) && names_identifier(&tokens, index) {
                continue;
            }
            return Some(core.to_string());
        }
        let lower = token.to_lowercase();
        let word = lower.trim_matches(|c: char| !c.is_alphanumeric());
        if !PASSWORD_KEYWORDS.contains(&word) {
            continue;
        }
        // "pass"/"passe" alone are also verbs ("le ViewModel passe targetQuality").
        let after_de = index > 0 && tokens[index - 1].to_lowercase() == "de";
        let verb_form = matches!(word, "pass" | "passe") && !after_de;
        let mut assigned = token.ends_with(':') || token.ends_with('=');
        let mut value: Option<&str> = None;
        for next in tokens[index + 1..].iter().take(3) {
            let trimmed = next.trim_matches(|c: char| c == ',' || c == ';');
            if matches!(trimmed, ":" | "=" | "/" | "-" | "→") {
                assigned = true;
                continue;
            }
            let cleaned = trimmed.trim_start_matches([':', '=']);
            if cleaned.len() != trimmed.len() {
                assigned = true;
            }
            if !cleaned.is_empty() {
                value = Some(cleaned);
            }
            break;
        }
        let Some(value) = value else { continue };
        let value_lower = value.to_lowercase();
        let bare = value_lower.trim_matches(|c: char| !c.is_alphanumeric() && c != '•');
        let is_reference = SECRET_REFERENCES.contains(&bare)
            || value_lower.starts_with("op://")
            || value_lower.starts_with('$')
            || value_lower.starts_with('<')
            || value_lower.starts_with('(')
            || value_lower.starts_with('•')
            || value_lower.starts_with('[');
        let core = value.trim_end_matches(['.', ',', ')']);
        if core.contains(',') && !core.chars().any(char::is_alphabetic) {
            continue; // screen coordinates ("mot de passe 402,519")
        }
        let mixed = core.chars().any(|c| c.is_ascii_digit() || PASSWORD_SYMBOLS.contains(&c))
            || (core.chars().any(|c| c.is_uppercase()) && core.chars().skip(1).any(|c| c.is_uppercase()) && core.chars().any(|c| c.is_lowercase()));
        if !is_reference && core.chars().count() >= 6 && (assigned || (mixed && !verb_form)) {
            return Some(core.to_string());
        }
    }
    None
}

/// What a memory that is not a credential stores for `content`: the text
/// as given when it holds no secret value, else the text with each value
/// replaced by the mask of `secrets.rs`, so that the note keeps its kind
/// and stays searchable. The value itself is not kept anywhere. `None`
/// when a value could not be masked: the caller then seals the whole
/// text, as before, rather than store it in clear.
pub(crate) fn without_secret_values(content: &str) -> Option<std::borrow::Cow<'_, str>> {
    if !contains_secret_value(content) && matches!(crate::secrets::redact(content), std::borrow::Cow::Borrowed(_)) {
        return Some(std::borrow::Cow::Borrowed(content));
    }
    // Two detectors read a text: the one of the conversation index
    // (`secrets.rs`) and the one of the vault. A value either of them
    // sees must not stay in a note anyone can search.
    let mut text = crate::secrets::redact(content).into_owned();
    for _ in 0..64 {
        if !contains_secret_value(&text) {
            return Some(std::borrow::Cow::Owned(text));
        }
        text = mask_first_value(&text)?;
    }
    None
}

/// `text` with the first value the vault sees masked where it stands. The
/// value is replaced in its own token only: a one-letter password in a
/// URI must not blank that letter in every other word. `None` when the
/// value cannot be placed.
fn mask_first_value(text: &str) -> Option<String> {
    let tokens: Vec<(usize, &str)> =
        text.split_whitespace().map(|token| (token.as_ptr() as usize - text.as_ptr() as usize, token)).collect();
    let replaced = |start: usize, end: usize, with: &str| format!("{}{}{}", &text[..start], with, &text[end..]);
    for (offset, token) in &tokens {
        if let Some((start, end)) = uri_password_range(token) {
            let password = &token[start..end];
            if password != "••••" && !password.starts_with('$') && !password.starts_with('<') {
                return Some(replaced(offset + start, offset + end, &crate::secrets::mask("secret", password)));
            }
        }
    }
    let value = find_secret_value(text)?;
    let core_of = |token: &str| token.trim_matches(|c: char| !c.is_alphanumeric() && !PASSWORD_SYMBOLS.contains(&c)).to_string();
    let (offset, token) = tokens
        .iter()
        .find(|(_, token)| core_of(token) == value)
        .or_else(|| tokens.iter().find(|(_, token)| token.contains(value.as_str())))?;
    let at = offset + token.find(value.as_str())?;
    // What an earlier mask left of the value it covered (`…ab12]\d`): the
    // rest goes, the mask keeps its closing bracket.
    let inside_mask = crate::secrets::last_mask_open(&text[..*offset]).is_some_and(|open| !text[open..*offset].contains(']'));
    if let Some(close) = value.find(']').filter(|_| inside_mask) {
        return Some(replaced(at + close + 1, at + value.len(), ""));
    }
    Some(replaced(at, at + value.len(), &crate::secrets::mask("secret", &value)))
}

/// Searchable label with secret-looking tokens masked.
pub(crate) fn masked_label(content: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut mask_next = 0usize;
    for token in content.split_whitespace() {
        let lower = token.to_lowercase();
        let keyword = SECRET_KEYWORDS
            .iter()
            .any(|k| lower.trim_end_matches([':', '=']).ends_with(k));
        // A value may end like a keyword (`sk_live_secret`): only the bare word stops the mask.
        let bare_keyword = SECRET_KEYWORDS.contains(&lower.trim_matches(|c: char| !c.is_alphanumeric()));
        if mask_next > 0 && !bare_keyword {
            if matches!(lower.as_str(), ":" | "=" | "/" | "-" | "→" | "is" | "est" | "was" | "vaut") {
                out.push(token.to_string());
                continue;
            }
            out.push("••••".to_string());
            mask_next -= 1;
            continue;
        }
        if let Some(masked) = mask_uri_password(token) {
            out.push(masked);
            mask_next = 0;
            continue;
        }
        if looks_secret(token) {
            out.push("••••".to_string());
            continue;
        }
        // "password: xyz", "mdp=xyz", "token xyz"
        if keyword {
            if let Some(pos) = token.find([':', '=']) {
                let (head, tail) = token.split_at(pos + 1);
                if tail.trim().is_empty() {
                    out.push(head.to_string());
                    mask_next = 1;
                } else {
                    out.push(format!("{}••••", head));
                }
            } else {
                out.push(token.to_string());
                mask_next = 1;
            }
            continue;
        }
        out.push(token.to_string());
    }
    let mut label = out.join(" ");
    if let Some(value) = find_secret_value(content) {
        label = label.replace(&value, "••••");
    }
    let label: String = label.chars().take(220).collect();
    format!("{}{}", SEAL_PREFIX, label)
}

/// True when the vault was turned off on purpose (`MEMORYPILOT_VAULT=off`):
/// credentials are then stored as given, which is the user's explicit choice.
fn vault_disabled() -> bool {
    std::env::var("MEMORYPILOT_VAULT").map(|v| v == "off").unwrap_or(false)
}

/// The credential as it must reach the database: masked label in `content`,
/// ciphertext in `metadata.enc`. Sealing happens before the row is written,
/// so the secret never lands in the table, the FTS index or the WAL.
/// `None` when nothing has to change (not a credential, already sealed, or
/// vault turned off on purpose). Fails closed when the key is unavailable.
pub(crate) fn seal_for_write(memory: &Memory, new_row: bool) -> Result<Option<Memory>, String> {
    if memory.kind != "credential" || vault_disabled() || already_sealed(&memory.content, memory.metadata.as_ref(), new_row) {
        return Ok(None);
    }
    // A new text that starts with the lock is a secret still in clear.
    let plain = memory.content.trim_start_matches(SEAL_PREFIX);
    let Some(enc) = encrypt(plain) else {
        return Err("Credential not stored: the vault key is unavailable (Keychain refused or key file unreadable). Set MEMORYPILOT_VAULT=off to store credentials in clear on purpose.".into());
    };
    if decrypt(&enc).as_deref() != Some(plain) {
        return Err("Credential not stored: the ciphertext could not be read back".into());
    }
    let mut meta = memory.metadata.clone().unwrap_or_else(|| serde_json::json!({}));
    if !meta.is_object() {
        meta = serde_json::json!({ "previous_metadata": meta });
    }
    meta["enc"] = serde_json::Value::String(enc);
    meta["sealed"] = serde_json::Value::Bool(true);
    let mut sealed = memory.clone();
    sealed.content = masked_label(plain);
    sealed.metadata = Some(meta);
    Ok(Some(sealed))
}

impl Database {
    /// Reads the vault key on a background thread when the database holds
    /// credentials, so a Keychain prompt shows at startup without blocking
    /// requests. Without credentials the Keychain is never read.
    pub fn warm_vault_key(&self) {
        let has_credentials = self
            .conn
            .query_row("SELECT EXISTS(SELECT 1 FROM memories WHERE kind = 'credential')", [], |r| r.get::<_, bool>(0))
            .unwrap_or(false);
        if has_credentials {
            std::thread::spawn(|| {
                let _ = key();
            });
        }
    }

    /// Encrypt every credential still stored in clear. Idempotent. Waits
    /// for the vault key: for a request that just stored a credential.
    pub fn seal_credentials(&self) -> Result<usize, String> {
        self.seal_in_clear(true)
    }

    /// Same, but only once the key is loaded: startup and background passes
    /// never wait on a Keychain prompt. What is left is sealed by the next
    /// pass after `warm_vault_key` has loaded the key.
    pub fn seal_pending_credentials(&self) -> Result<usize, String> {
        self.seal_in_clear(false)
    }

    fn seal_in_clear(&self, wait_for_key: bool) -> Result<usize, String> {
        // id, content, metadata, project, created_at
        type ClearRow = (String, String, Option<String>, Option<String>, String);
        let rows: Vec<ClearRow> = {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT id, content, metadata, project, created_at FROM memories
                     WHERE kind = 'credential' AND substr(content, 1, 1) != ?1",
                )
                .map_err(|e| format!("seal prepare: {}", e))?;
            let prefix: String = SEAL_PREFIX.chars().take(1).collect();
            let rows = stmt
                .query_map(params![prefix], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })
                .map_err(|e| format!("seal query: {}", e))?;
            rows.flatten().collect()
        };
        // Nothing in clear: the Keychain is not read, so no access prompt.
        if rows.is_empty() {
            return Ok(0);
        }
        if !wait_for_key && KEY.get().is_none() {
            return Ok(0);
        }
        if key().is_none() {
            eprintln!("[MemoryPilot] Vault: no encryption key available, credentials left as is.");
            return Ok(0);
        }
        let mut sealed = 0usize;
        for (id, content, metadata, project, created_at) in rows {
            if content.starts_with(SEAL_PREFIX) {
                continue;
            }
            let Some(enc) = encrypt(&content) else { continue };
            // Never write a ciphertext we cannot read back.
            if decrypt(&enc).as_deref() != Some(content.as_str()) {
                continue;
            }
            let mut meta: serde_json::Value = metadata
                .as_deref()
                .and_then(|m| serde_json::from_str(m).ok())
                .unwrap_or_else(|| serde_json::json!({}));
            if !meta.is_object() {
                meta = serde_json::json!({ "previous_metadata": meta });
            }
            meta["enc"] = serde_json::Value::String(enc);
            meta["sealed"] = serde_json::Value::Bool(true);
            let label = masked_label(&content);
            let meta_json = serde_json::to_string(&meta).unwrap_or_default();
            self.conn
                .execute(
                    "UPDATE memories SET content=?1, metadata=?2, embedding=NULL, content_hash=?3 WHERE id=?4",
                    params![label, meta_json, super::content_hash(&label), id],
                )
                .map_err(|e| format!("seal update: {}", e))?;
            if let Ok(rowid) = self.conn.query_row::<i64, _, _>(
                "SELECT rowid FROM memories WHERE id=?1",
                params![id],
                |r| r.get(0),
            ) {
                let tags: String = self
                    .conn
                    .query_row("SELECT tags FROM memories WHERE id=?1", params![id], |r| r.get(0))
                    .unwrap_or_else(|_| "[]".into());
                let _ = self
                    .conn
                    .execute("DELETE FROM memories_fts WHERE rowid=?1", params![rowid]);
                let _ = self.conn.execute(
                    "INSERT INTO memories_fts (rowid,content,tags,kind,project) VALUES (?1,?2,?3,'credential',?4)",
                    params![rowid, Self::fts_index_content(&label), tags, project.clone().unwrap_or_default()],
                );
            }
            queue_embedding_job(
                &id,
                &label,
                &Self::embedding_input("credential", project.as_deref(), &created_at, &label),
            );
            sealed += 1;
        }
        if sealed > 0 {
            // The clear text was in WAL frames: copy them back and truncate the WAL.
            let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
        Ok(sealed)
    }

    /// Repairs credentials sealed by older versions: re-masks labels that kept a
    /// password in clear, and gives back their real kind to memories that hold no
    /// secret value (they were hidden from safe recall). Dry run unless `apply`.
    pub fn repair_credentials(&self, apply: bool) -> Result<CredentialRepair, String> {
        if key().is_none() {
            return Err("no encryption key available: nothing can be checked".into());
        }
        let ids: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id FROM memories WHERE kind = 'credential' ORDER BY created_at")
                .map_err(|e| format!("repair prepare: {}", e))?;
            let rows = stmt.query_map([], |r| r.get(0)).map_err(|e| format!("repair query: {}", e))?;
            rows.flatten().collect()
        };
        let mut report = CredentialRepair::default();
        for id in ids {
            let Some(memory) = self.get_memory(&id)? else { continue };
            let Ok(Some(clear)) = self.credential_clear_text(&id) else {
                report.undecryptable += 1;
                continue;
            };
            if !contains_secret_value(&clear) {
                let kind = crate::gc::auto_classify(&clear).1;
                report.reclassified.push((id.clone(), kind.to_string(), masked_label(&clear)));
                if apply {
                    self.update_memory_full(&id, &crate::db::MemoryEdit { content: Some(&clear), kind: Some(kind), ..Default::default() })?;
                }
                continue;
            }
            let stored: String = self
                .conn
                .query_row("SELECT content FROM memories WHERE id=?1", params![id], |r| r.get(0))
                .map_err(|e| format!("repair read: {}", e))?;
            let label = masked_label(&clear);
            if stored != label {
                report.relabelled += 1;
                if apply {
                    self.replace_sealed_label(&id, &label, memory.project.as_deref(), &memory.created_at)?;
                }
            }
            if apply {
                // Entities used to be extracted from the clear text: rebuild them from the label.
                let mut labelled = memory.clone();
                labelled.content = label;
                if let Err(error) = super::knowledge::rebuild_memory_links(self, &labelled) {
                    eprintln!("[MemoryPilot] Links of credential {} not rebuilt: {}", id, error);
                }
            }
        }
        if apply && (report.relabelled > 0 || !report.reclassified.is_empty()) {
            // Old labels may survive in free pages of the file.
            self.conn.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);").map_err(|e| format!("vacuum: {}", e))?;
        }
        Ok(report)
    }

    /// One-shot, keyless repair of what older versions left in clear: sealed
    /// labels that kept the password of a connection URI, entities extracted
    /// from a credential's clear text, and notes holding such a URI (turned
    /// into credentials, sealed by the next pass once the key is loaded).
    /// Guarded by `credential_mask_version` in `config`.
    pub(super) fn migrate_credential_masking(&self) -> Result<usize, String> {
        const VERSION: &str = "1";
        let current: String = self
            .conn
            .query_row("SELECT value FROM config WHERE key='credential_mask_version'", [], |r| r.get(0))
            .unwrap_or_default();
        if current == VERSION {
            return Ok(0);
        }
        let rows: Vec<(String, String, String)> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id, kind, content FROM memories WHERE kind = 'credential' OR content LIKE '%://%@%'")
                .map_err(|e| format!("mask migration prepare: {}", e))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(|e| format!("mask migration query: {}", e))?;
            rows.flatten().collect()
        };
        let mut changed = 0usize;
        for (id, kind, content) in rows {
            let Some(memory) = self.get_memory(&id)? else { continue };
            if kind != "credential" {
                // A note holding a connection URI with its password.
                if !content.split_whitespace().any(|t| uri_password_range(t).is_some()) {
                    continue;
                }
                self.conn
                    .execute("UPDATE memories SET kind='credential' WHERE id=?1", params![id])
                    .map_err(|e| format!("mask migration reclassify: {}", e))?;
                changed += 1;
            } else if content.starts_with(SEAL_PREFIX) {
                let label = masked_label(content.trim_start_matches(SEAL_PREFIX));
                if label != content {
                    self.replace_sealed_label(&id, &label, memory.project.as_deref(), &memory.created_at)?;
                    changed += 1;
                }
            }
            // Entities from the masked label only.
            let mut labelled = memory.clone();
            labelled.kind = "credential".into();
            labelled.content = masked_label(content.trim_start_matches(SEAL_PREFIX));
            if let Err(error) = super::knowledge::rebuild_memory_links(self, &labelled) {
                eprintln!("[MemoryPilot] Links of credential {} not rebuilt: {}", id, error);
            }
        }
        if changed > 0 {
            let _ = self.seal_pending_credentials();
            // Old labels survive in free pages and WAL frames otherwise.
            self.conn
                .execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")
                .map_err(|e| format!("mask migration vacuum: {}", e))?;
        }
        self.conn
            .execute(
                "INSERT OR REPLACE INTO config (key, value) VALUES ('credential_mask_version', ?1)",
                params![VERSION],
            )
            .map_err(|e| format!("mask migration version: {}", e))?;
        Ok(changed)
    }

    fn replace_sealed_label(&self, id: &str, label: &str, project: Option<&str>, created_at: &str) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE memories SET content=?1, embedding=NULL, content_hash=?2 WHERE id=?3",
                params![label, super::content_hash(label), id],
            )
            .map_err(|e| format!("relabel update: {}", e))?;
        let (rowid, tags): (i64, String) = self
            .conn
            .query_row("SELECT rowid, tags FROM memories WHERE id=?1", params![id], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| format!("relabel read: {}", e))?;
        self.conn
            .execute("DELETE FROM memories_fts WHERE rowid=?1", params![rowid])
            .map_err(|e| format!("relabel fts delete: {}", e))?;
        self.conn
            .execute(
                "INSERT INTO memories_fts (rowid,content,tags,kind,project) VALUES (?1,?2,?3,'credential',?4)",
                params![rowid, Database::fts_index_content(label), tags, project.unwrap_or_default()],
            )
            .map_err(|e| format!("relabel fts insert: {}", e))?;
        queue_embedding_job(id, label, &Database::embedding_input("credential", project, created_at, label));
        Ok(())
    }
}

/// Puts back a vault key read on stdin (base64), after checking it opens
/// every sealed credential. Returns (opened, sealed).
#[cfg(target_os = "macos")]
pub(crate) fn restore_key(encoded: &str, db_path: &std::path::Path) -> Result<(usize, usize), String> {
    let key = decode_key(encoded).ok_or("not a base64 32-byte key")?;
    let conn = rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("open {}: {}", db_path.display(), e))?;
    let mut stmt = conn
        .prepare("SELECT metadata FROM memories WHERE kind = 'credential' AND metadata LIKE '%\"enc\"%'")
        .map_err(|e| e.to_string())?;
    let encs: Vec<String> = stmt
        .query_map([], |r| r.get::<_, Option<String>>(0))
        .map_err(|e| e.to_string())?
        .flatten()
        .flatten()
        .filter_map(|m| serde_json::from_str::<serde_json::Value>(&m).ok())
        .filter_map(|m| m.get("enc").and_then(|v| v.as_str()).map(String::from))
        .collect();
    let opened = encs.iter().filter(|enc| decrypt_with(&key, enc).is_some()).count();
    if encs.is_empty() || opened != encs.len() {
        return Err(format!("this key opens {} of {} sealed credentials: Keychain left untouched", opened, encs.len()));
    }
    security_framework::passwords::set_generic_password(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT, B64.encode(key).as_bytes())
        .map_err(|e| format!("Keychain write failed ({})", e.code()))?;
    let check = security_framework::passwords::get_generic_password(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT)
        .map_err(|e| format!("Keychain read-back failed ({})", e.code()))?;
    if decode_key(&String::from_utf8_lossy(&check)) != Some(key) {
        return Err("Keychain read-back differs".into());
    }
    Ok((opened, encs.len()))
}

/// A recovered text belongs to a sealed row when it gives back the stored
/// label: exactly, or with every visible word of an older label in order.
/// A label cut at 220 characters may end with a truncated word.
fn label_matches(stored: &str, clear: &str) -> bool {
    if masked_label(clear) == stored {
        return true;
    }
    let body = stored.trim_start_matches(SEAL_PREFIX);
    let truncated = body.chars().count() >= 220;
    let mut words = clear.split_whitespace();
    let visible: Vec<&str> = body.split_whitespace().filter(|word| !word.contains('•')).collect();
    let last = visible.len().saturating_sub(1);
    !visible.is_empty()
        && visible.iter().enumerate().all(|(index, word)| {
            words.any(|w| w == *word || (truncated && index == last && w.starts_with(word)))
        })
}

#[derive(Debug, Default)]
pub struct Reseal {
    pub resealed: usize,
    /// Ids whose recovered text does not give back the stored label.
    pub mismatched: Vec<String>,
    /// Sealed credentials absent from the recovered set.
    pub missing: Vec<String>,
    /// Recovered ids that are not credentials of this database.
    pub unknown: Vec<String>,
}

impl Database {
    /// Re-encrypts with the current key the credentials recovered in clear
    /// (id → text) after a key loss. Labels are kept; only `metadata.enc`
    /// changes, and nothing is written unless every text matches its label.
    /// Dry run unless `apply`.
    pub fn reseal_recovered(
        &self,
        recovered: &std::collections::HashMap<String, String>,
        apply: bool,
    ) -> Result<Reseal, String> {
        let rows: Vec<(String, String, Option<String>)> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id, content, metadata FROM memories WHERE kind = 'credential'")
                .map_err(|e| format!("reseal prepare: {}", e))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(|e| format!("reseal query: {}", e))?;
            rows.flatten().collect()
        };
        let mut report = Reseal::default();
        let mut updates: Vec<(String, String)> = Vec::new();
        for (id, stored, metadata) in &rows {
            let Some(clear) = recovered.get(id) else {
                report.missing.push(id.clone());
                continue;
            };
            if !label_matches(stored, clear) {
                report.mismatched.push(id.clone());
                continue;
            }
            if !apply {
                report.resealed += 1;
                continue;
            }
            let enc = encrypt(clear).ok_or("no encryption key available")?;
            if decrypt(&enc).as_deref() != Some(clear.as_str()) {
                return Err(format!("{}: ciphertext does not read back", id));
            }
            let mut meta: serde_json::Value = metadata
                .as_deref()
                .and_then(|m| serde_json::from_str(m).ok())
                .unwrap_or_else(|| serde_json::json!({}));
            if !meta.is_object() {
                meta = serde_json::json!({ "previous_metadata": meta });
            }
            meta["enc"] = serde_json::Value::String(enc);
            meta["sealed"] = serde_json::Value::Bool(true);
            updates.push((id.clone(), serde_json::to_string(&meta).map_err(|e| e.to_string())?));
        }
        report.unknown = recovered
            .keys()
            .filter(|id| !rows.iter().any(|(row_id, _, _)| row_id == *id))
            .cloned()
            .collect();
        if !apply {
            return Ok(report);
        }
        if !report.mismatched.is_empty() || !report.unknown.is_empty() {
            return Err(format!(
                "{} text(s) do not match their label and {} id(s) are unknown: nothing written",
                report.mismatched.len(),
                report.unknown.len()
            ));
        }
        let tx = self.conn.unchecked_transaction().map_err(|e| format!("reseal begin: {}", e))?;
        for (id, meta_json) in &updates {
            tx.execute("UPDATE memories SET metadata=?1 WHERE id=?2", params![meta_json, id])
                .map_err(|e| format!("reseal update: {}", e))?;
        }
        tx.commit().map_err(|e| format!("reseal commit: {}", e))?;
        report.resealed = updates.len();
        Ok(report)
    }
}

#[derive(Debug, Default)]
pub struct OnePasswordSync {
    /// "present", "created" or "to_create".
    pub key: &'static str,
    pub already: usize,
    /// (id, op:// reference) of credentials whose value was already in 1Password.
    pub linked: Vec<(String, String)>,
    /// (id, masked label) of credentials copied into a new 1Password item.
    pub created: Vec<(String, String)>,
    pub failed: Vec<(String, String)>,
}

impl Database {
    /// Points every credential to 1Password: an item about the same account
    /// (title or URL host in the text) already holding its value is linked,
    /// otherwise a new item (tag memorypilot-import) is created. The
    /// vault key is backed up first. Nothing is deleted; dry run unless `apply`.
    pub fn sync_to_onepassword(&self, apply: bool) -> Result<OnePasswordSync, String> {
        use crate::onepassword as op;
        let key = key().ok_or("no encryption key available: credentials cannot be read")?;
        let vault = op::vault()?;
        let items = op::vault_items(&vault)?;
        let mut report = OnePasswordSync {
            key: if op::find_title(&items, op::KEY_ITEM_TITLE).is_some() { "present" } else { "to_create" },
            ..Default::default()
        };
        if apply && report.key == "to_create" {
            let template = serde_json::json!({
                "title": op::KEY_ITEM_TITLE,
                "category": "PASSWORD",
                "tags": ["memorypilot"],
                "fields": [
                    { "id": "password", "type": "CONCEALED", "purpose": "PASSWORD", "label": "password", "value": B64.encode(key) },
                    { "id": "notesPlain", "type": "STRING", "purpose": "NOTES", "label": "notesPlain",
                      "value": format!("XChaCha20-Poly1305 key (base64) of the MemoryPilot credentials. On a new Mac, put it back in the Keychain: service {}, account {}.", KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT) }
                ]
            });
            op::create_item(&vault, &template)?;
            report.key = "created";
        }
        let ids: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id FROM memories WHERE kind = 'credential' ORDER BY created_at")
                .map_err(|e| format!("sync prepare: {}", e))?;
            let rows = stmt.query_map([], |r| r.get(0)).map_err(|e| format!("sync query: {}", e))?;
            rows.flatten().collect()
        };
        for id in ids {
            let Some(memory) = self.get_memory(&id)? else { continue };
            let location = memory.metadata.as_ref().and_then(|m| m.get("location")).and_then(|v| v.as_str());
            if location.is_some_and(|l| l.starts_with("op://")) {
                report.already += 1;
                continue;
            }
            let clear = match self.credential_clear_text(&id) {
                Ok(Some(clear)) => clear,
                Ok(None) => continue,
                Err(error) => {
                    report.failed.push((id, error));
                    continue;
                }
            };
            let secret = find_secret_value(&clear);
            let label = memory.content.trim_start_matches(SEAL_PREFIX).to_string();
            let known = secret.as_deref().and_then(|value| op::find_value(&vault, &items, value, &clear));
            let reference = match known {
                Some(reference) => {
                    report.linked.push((id.clone(), reference.clone()));
                    reference
                }
                None => {
                    report.created.push((id.clone(), label.clone()));
                    if !apply {
                        continue;
                    }
                    let title = format!(
                        "{} · {}",
                        memory.project.as_deref().unwrap_or("global"),
                        label.chars().take(70).collect::<String>()
                    );
                    let (template, field) = op::item_template(&title, memory.project.as_deref(), &clear, secret.as_deref());
                    match op::create_item(&vault, &template) {
                        Ok(item_id) => op::reference(&vault, &item_id, field),
                        Err(error) => {
                            report.created.pop();
                            report.failed.push((id, error));
                            continue;
                        }
                    }
                }
            };
            if apply {
                let mut metadata = memory.metadata.clone().unwrap_or_else(|| serde_json::json!({}));
                if let Some(object) = metadata.as_object_mut() {
                    object.insert("location".into(), serde_json::json!(reference));
                }
                self.update_memory_full(&id, &crate::db::MemoryEdit { metadata: Some(&metadata), ..Default::default() })?;
            }
        }
        Ok(report)
    }
}

#[derive(Debug, Default)]
pub struct CredentialRepair {
    /// (id, new kind, masked label) of memories that held no secret value.
    pub reclassified: Vec<(String, String, String)>,
    pub relabelled: usize,
    pub undecryptable: usize,
}

/// Seal the credentials of a standalone SQLite file (an old backup)
/// without migrating its schema, then VACUUM so no clear page remains.
pub(crate) fn seal_file(path: &std::path::Path) -> Result<usize, String> {
    if key().is_none() {
        return Err("no encryption key available".into());
    }
    let conn = rusqlite::Connection::open(path).map_err(|e| format!("open {}: {}", path.display(), e))?;
    let columns: Vec<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(memories)").map_err(|e| e.to_string())?;
        let cols = stmt.query_map([], |r| r.get::<_, String>(1)).map_err(|e| e.to_string())?;
        cols.flatten().collect()
    };
    if !columns.iter().any(|c| c == "content") {
        return Err("not a MemoryPilot database".into());
    }
    let has = |name: &str| columns.iter().any(|c| c == name);
    let has_fts: bool = conn
        .query_row("SELECT count(*) FROM sqlite_master WHERE name='memories_fts'", [], |r| r.get::<_, i64>(0))
        .map(|n| n > 0)
        .unwrap_or(false);
    // rowid, content, metadata, tags, project
    type CredentialRow = (i64, String, Option<String>, String, Option<String>);
    let rows: Vec<CredentialRow> = {
        let mut stmt = conn
            .prepare("SELECT rowid, content, metadata, tags, project FROM memories WHERE kind = 'credential'")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .map_err(|e| e.to_string())?;
        rows.flatten().collect()
    };
    let mut sealed = 0usize;
    for (rowid, content, metadata, tags, project) in rows {
        if content.starts_with(SEAL_PREFIX) {
            continue;
        }
        let Some(enc) = encrypt(&content) else { continue };
        if decrypt(&enc).as_deref() != Some(content.as_str()) {
            continue;
        }
        let mut meta: serde_json::Value = metadata
            .as_deref()
            .and_then(|m| serde_json::from_str(m).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        if !meta.is_object() {
            meta = serde_json::json!({ "previous_metadata": meta });
        }
        meta["enc"] = serde_json::Value::String(enc);
        meta["sealed"] = serde_json::Value::Bool(true);
        let label = masked_label(&content);
        let meta_json = serde_json::to_string(&meta).unwrap_or_default();
        conn.execute(
            "UPDATE memories SET content=?1, metadata=?2 WHERE rowid=?3",
            params![label, meta_json, rowid],
        )
        .map_err(|e| format!("seal update: {}", e))?;
        if has("embedding") {
            let _ = conn.execute("UPDATE memories SET embedding=NULL WHERE rowid=?1", params![rowid]);
        }
        if has("content_hash") {
            let _ = conn.execute(
                "UPDATE memories SET content_hash=?1 WHERE rowid=?2",
                params![super::content_hash(&label), rowid],
            );
        }
        if has_fts {
            let _ = conn.execute("DELETE FROM memories_fts WHERE rowid=?1", params![rowid]);
            let _ = conn.execute(
                "INSERT INTO memories_fts (rowid,content,tags,kind,project) VALUES (?1,?2,?3,'credential',?4)",
                params![rowid, Database::fts_index_content(&label), tags, project.unwrap_or_default()],
            );
        }
        sealed += 1;
    }
    conn.execute_batch("VACUUM;").map_err(|e| format!("vacuum: {}", e))?;
    Ok(sealed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processes_starting_together_end_up_with_one_vault_key() {
        let dir = std::env::temp_dir().join(format!("memory-pilot-vault-key-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("test folder");
        let path = dir.join("credentials.key");
        let start = std::sync::Arc::new(std::sync::Barrier::new(16));
        let racers: Vec<_> = (0..16)
            .map(|_| {
                let (path, start) = (path.clone(), start.clone());
                std::thread::spawn(move || {
                    start.wait();
                    load_or_create_key_file(&path)
                })
            })
            .collect();
        let keys: Vec<[u8; 32]> = racers.into_iter().map(|racer| racer.join().expect("thread").expect("a key")).collect();
        assert!(keys.iter().all(|key| key == &keys[0]), "every caller got the same key");
        assert_eq!(decode_key(&std::fs::read_to_string(&path).expect("key file")), Some(keys[0]), "the one on disk");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).expect("metadata").permissions().mode() & 0o777, 0o600);
        }
        let left: Vec<String> = std::fs::read_dir(&dir).expect("folder").flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(left, vec!["credentials.key".to_string()], "no draft left behind");

        // An unreadable key file is never replaced: its key may have sealed data.
        std::fs::write(&path, "not a key").expect("write");
        assert_eq!(load_or_create_key_file(&path), None);
        assert_eq!(std::fs::read_to_string(&path).expect("key file"), "not a key");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dialog_is_english_unless_the_locale_is_translated() {
        assert_eq!(dialog_texts("fr_FR.UTF-8").reveal, "Révéler");
        assert_eq!(dialog_texts("fr-CA").deny, "Refuser");
        for locale in ["en_US.UTF-8", "de_DE", "ja_JP", "", "C"] {
            assert_eq!(dialog_texts(locale).reveal, "Reveal", "{locale}");
        }
    }

    /// Regression: the test suite appended 560 lines to the user's real
    /// reveal-audit.log, because the audit ignored which database was open.
    #[test]
    fn audit_of_another_database_stays_next_to_it() {
        let dir = std::env::temp_dir().join(format!("mp-audit-dir-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let db_path = dir.join("memory.db");
        std::fs::write(&db_path, b"").expect("db file");

        assert_eq!(audit_dir(db_path.to_str()), Some(dir.clone()));
        assert_eq!(audit_dir(None), None, "an in-memory database has no audit trail");
        assert_eq!(audit_dir(Some("")), None);

        let own = crate::layout::path(crate::layout::Area::Data, "memory.db").expect("layout");
        assert_eq!(audit_dir(own.to_str()), crate::layout::dir(crate::layout::Area::Logs));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn credential(content: &str, metadata: Option<serde_json::Value>) -> Memory {
        Memory {
            id: "c1".into(),
            content: content.into(),
            kind: "credential".into(),
            project: Some("demo".into()),
            tags: Vec::new(),
            source: "test".into(),
            importance: 5,
            expires_at: None,
            created_at: "2026-10-22T10:00:00+00:00".into(),
            updated_at: "2026-10-22T10:00:00+00:00".into(),
            metadata,
            last_accessed_at: None,
            access_count: 0,
        }
    }

    #[test]
    fn serialized_credentials_are_masked_with_a_pointer() {
        // Unsealed (no key) and sealed credentials alike.
        let clear = serde_json::to_value(credential("Admin demo : password: Hx9!kLm2pQ op://Soflution/demo", None)).unwrap();
        assert!(!clear.to_string().contains("Hx9!kLm2pQ"));
        assert_eq!(clear["secret"]["where"], "op://Soflution/demo");
        assert_eq!(clear["secret"]["reveal"]["action"], "reveal_secret");

        let sealed = serde_json::to_value(credential(
            &masked_label("Admin demo : password: Hx9!kLm2pQ"),
            Some(serde_json::json!({ "enc": encrypt("Admin demo : password: Hx9!kLm2pQ").unwrap(), "sealed": true, "location": "1Password, Demo" })),
        ))
        .unwrap();
        assert!(sealed["metadata"].get("enc").is_none(), "the ciphertext stays inside");
        assert_eq!(sealed["metadata"]["sealed"], true);
        assert_eq!(sealed["secret"]["where"], "1Password, Demo");

        let mut fact = credential("Planify uses SvelteKit", None);
        fact.kind = "fact".into();
        assert!(serde_json::to_value(fact).unwrap().get("secret").is_none());
    }

    #[test]
    fn reads_return_the_label_and_unseal_needs_the_ciphertext() {
        let plain = "password: Hx9!kLm2pQ";
        let label = masked_label(plain);
        let metadata = serde_json::json!({ "enc": encrypt(plain).unwrap() });
        assert_eq!(read_content("credential", label.clone(), Some(&metadata)), label);
        assert!(!read_content("credential", plain.into(), None).contains("Hx9!kLm2pQ"));
        assert_eq!(read_content("fact", plain.into(), None), plain);
        assert_eq!(unseal(&label, Some(&metadata)).as_deref(), Some(plain));
    }

    #[test]
    fn recovered_text_must_give_back_its_label() {
        let clear = "Admin demo : login admin@demo.fr password: Hx9!kLm2pQ";
        assert!(label_matches(&masked_label(clear), clear));
        assert!(label_matches("🔒 Admin demo : login •••• password: ••••", clear), "older label");
        assert!(!label_matches(&masked_label(clear), "Admin autre : password: Hx9!kLm2pQ"));
        assert!(!label_matches("🔒 •••• ••••", clear), "a label without visible words proves nothing");

        let long = format!("{}VILLART", "mot ".repeat(54));
        let cut = format!("{}{}VILLAR", SEAL_PREFIX, "mot ".repeat(54));
        assert!(label_matches(&cut, &long), "word cut by the 220-character cap");
        assert!(!label_matches("🔒 Admin demo : login VILLAR", "Admin demo : login VILLART"), "short label: no prefix match");
    }

    #[test]
    fn a_lock_typed_on_an_update_does_not_skip_the_seal() {
        let dir = std::env::temp_dir().join(format!("mp-lock-update-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Database::open_at(&dir.join("memory.db")).unwrap();
        let scope = super::super::MemoryScope::default();
        let raw = |db: &Database, id: &str| -> String {
            db.conn.query_row("SELECT content || COALESCE(metadata, '') FROM memories WHERE id = ?1", params![id], |r| r.get(0)).unwrap()
        };
        let enc_of = |db: &Database, id: &str| -> String {
            let meta: String = db.conn.query_row("SELECT metadata FROM memories WHERE id=?1", params![id], |r| r.get(0)).unwrap();
            serde_json::from_str::<serde_json::Value>(&meta).unwrap()["enc"].as_str().unwrap().to_string()
        };

        // A note turned into a credential with a 🔒 text: the value is sealed, not kept in clear.
        let (note, _) = db
            .add_memory(&crate::db::NewMemory { content: "Compte Stripe de démo", kind: "note", project: Some("demo"), tags: &[], source: "test", importance: 3, expires_at: None, metadata: None, scope: &scope })
            .unwrap();
        let typed = "🔒 Stripe demo password: Zq7!vR2mKx9pL4";
        db.update_memory_full(&note.id, &crate::db::MemoryEdit { content: Some(typed), kind: Some("credential"), ..Default::default() }).unwrap().expect("updated");
        assert!(!raw(&db, &note.id).contains("Zq7!vR2mKx9pL4"), "{}", raw(&db, &note.id));
        assert_eq!(decrypt(&enc_of(&db, &note.id)).as_deref(), Some("Stripe demo password: Zq7!vR2mKx9pL4"));

        // A new password typed after the lock on a sealed credential replaces the old one.
        let rotated = "🔒 Stripe demo password: Nw4#tY8sLp2qV6";
        db.update_memory_full(&note.id, &crate::db::MemoryEdit { content: Some(rotated), ..Default::default() }).unwrap().expect("updated");
        assert!(!raw(&db, &note.id).contains("Nw4#tY8sLp2qV6"));
        assert_eq!(decrypt(&enc_of(&db, &note.id)).as_deref(), Some("Stripe demo password: Nw4#tY8sLp2qV6"));

        // A label edit keeps the ciphertext; a label mixing the mask and a value is refused.
        let before = enc_of(&db, &note.id);
        db.update_memory_full(&note.id, &crate::db::MemoryEdit { content: Some("🔒 Stripe prod password: ••••"), ..Default::default() }).unwrap().expect("updated");
        assert_eq!(enc_of(&db, &note.id), before);
        let mixed = db.update_memory_full(&note.id, &crate::db::MemoryEdit { content: Some("🔒 Stripe prod password: •••• token: Kd8$wQ3zXr5nB1"), ..Default::default() });
        assert!(mixed.is_err());
        assert!(!raw(&db, &note.id).contains("Kd8$wQ3zXr5nB1"));
        assert_eq!(enc_of(&db, &note.id), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_caller_cannot_point_a_credential_at_another_1password_item() {
        let dir = std::env::temp_dir().join(format!("mp-op-location-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Database::open_at(&dir.join("memory.db")).unwrap();
        let metadata = serde_json::json!({ "location": "op://Private/abc/password" });
        let (memory, _) = db
            .add_memory(&crate::db::NewMemory { content: "Admin demo : password: Hx9!kLm2pQ", kind: "credential", project: Some("demo"), tags: &[], source: "test", importance: 5, expires_at: None, metadata: Some(&metadata), scope: &super::super::MemoryScope::default() })
            .unwrap();
        assert!(memory.metadata.as_ref().and_then(|m| m.get("location")).is_none(), "{:?}", memory.metadata);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reseal_recovered_rewrites_only_matching_ciphertexts() {
        let dir = std::env::temp_dir().join(format!("mp-reseal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Database::open_at(&dir.join("memory.db")).unwrap();
        let clear = "Admin demo : password: Hx9!kLm2pQ";
        let (memory, _) = db
            .add_memory(&crate::db::NewMemory { content: clear, kind: "credential", project: Some("demo"), tags: &[], source: "test", importance: 5, expires_at: None, metadata: None, scope: &super::super::MemoryScope::default() })
            .unwrap();
        let id = memory.id;
        let enc_of = |db: &Database| -> String {
            let meta: String = db
                .conn
                .query_row("SELECT metadata FROM memories WHERE id=?1", params![id], |r| r.get(0))
                .unwrap();
            serde_json::from_str::<serde_json::Value>(&meta).unwrap()["enc"].as_str().unwrap().to_string()
        };
        let before = enc_of(&db);

        let wrong = std::collections::HashMap::from([(id.clone(), "Admin autre : password: x".to_string())]);
        assert!(db.reseal_recovered(&wrong, true).is_err());
        assert_eq!(enc_of(&db), before, "a mismatch writes nothing");

        let right = std::collections::HashMap::from([(id.clone(), clear.to_string())]);
        let dry = db.reseal_recovered(&right, false).unwrap();
        assert_eq!((dry.resealed, dry.mismatched.len(), dry.missing.len()), (1, 0, 0));
        assert_eq!(enc_of(&db), before, "dry run");

        assert_eq!(db.reseal_recovered(&right, true).unwrap().resealed, 1);
        let after = enc_of(&db);
        assert_ne!(after, before);
        assert_eq!(decrypt(&after).as_deref(), Some(clear));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_credentials_are_sealed_once_the_key_is_loaded() {
        use super::super::MemoryStore;
        let dir = std::env::temp_dir().join(format!("mp-pending-seal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Database::open_at(&dir.join("memory.db")).unwrap();
        // New writes are sealed before they reach the table: a credential in
        // clear is a row left by an older version or written with the vault off.
        db.insert_memory(&credential("Admin demo : password: Hx9!kLm2pQ", None), "hash").unwrap();
        assert!(key().is_some());
        // MEMORYPILOT_VAULT=off (how the test suite runs on a developer Mac)
        // stores the credential as given; otherwise it is sealed on insert.
        let left_in_clear = usize::from(vault_disabled());
        assert_eq!(db.seal_pending_credentials().unwrap(), left_in_clear, "sealed on insert unless the vault is off");
        db.conn
            .execute("UPDATE memories SET content='Admin demo : password: Hx9!kLm2pQ', metadata=NULL WHERE id='c1'", [])
            .unwrap();
        assert_eq!(db.seal_pending_credentials().unwrap(), 1);
        assert_eq!(db.seal_pending_credentials().unwrap(), 0, "idempotent");
        let stored = db.stored_content("c1").unwrap();
        assert!(stored.starts_with(SEAL_PREFIX) && !stored.contains("Hx9!kLm2pQ"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn encrypt_decrypt_roundtrip() {
        let sealed = encrypt("password: Hx9!kLm2pQ").unwrap();
        assert_eq!(decrypt(&sealed).as_deref(), Some("password: Hx9!kLm2pQ"));
    }

    #[test]
    fn masks_secrets_keeps_labels_and_emails() {
        let label = masked_label(
            "Login admin La Villart: email contact@soflution.com / password: Hx9!kLm2pQ token sk-abc123def456ghi789",
        );
        assert!(label.starts_with(SEAL_PREFIX));
        assert!(label.contains("contact@soflution.com"));
        assert!(label.contains("Login admin La Villart"));
        assert!(!label.contains("Hx9!kLm2pQ"));
        assert!(!label.contains("sk-abc123def456ghi789"));
    }

    // Real leaks found on 2026-10-21 (values replaced): short passwords after
    // "pass", after "email /", or containing '@' survived the mask in clear.
    #[test]
    fn masks_short_passwords_with_symbols() {
        for content in [
            "Compte comptable de TEST : email test@example.fr / pass 12345678aA@! auth ok",
            "Compte admin : contact@example.com / 0987654321aA@! user_id 42",
            "Compte gratuit Agency : agency@example.com / X7q!mR2z-Kpa9. workspace Motion",
        ] {
            let label = masked_label(content);
            for secret in ["12345678aA@!", "0987654321aA@!", "X7q!mR2z-Kpa9"] {
                assert!(!label.contains(secret), "{} leaked in {}", secret, label);
            }
            assert!(label.contains("@example."), "emails stay searchable: {}", label);
        }
    }

    #[test]
    fn secret_value_detection_ignores_mere_mentions() {
        for prose in [
            "Secrets : jamais dans git, valeur de référence dans 1Password via op-sof (coffre Soflution).",
            "Clé Anthropic : op://Team/abcdefghijklmnopqrstuvwxyz/credential",
            "Le catalogue d'outils pèse ~90k tokens par tour, coût 0,05 $ par run.",
            "Mot de passe oublié : flux de réinitialisation par e-mail.",
            "Le mot de passe actuel est exigé avant de reprendre une place.",
            "Secrets Cloudflare posés sur le projet docix (RESEND_API_KEY, POWENS_DOMAIN).",
            "Mews démo: login antoine@example.fr. MDP stocké 1Password.",
            "Team ID = ABCDE12345, Bundle ID = com.example.prive, commit 6052ff30",
            "Docix MCP déployé (commit b9c6836), projet Supabase lpspvwjybttpueaydwmp.",
            // Technical notes the detector used to seal (2026-10-23).
            "Modèle multilingual-e5-small via fastembed, cible x86_64-unknown-linux-musl ou wasm32-unknown-unknown.",
            "Rerank avec jina-reranker-v2 après BM25+vector, cartes avec hover:-translate-y-1.",
            "Cookie SameSite=Lax, header stale-while-revalidate=60, FCM pour iOS+Android.",
            "FAISS pour C++/Python, charger via load() plutôt que onMount/$effect.",
            "D1 uuid bd40952d-15fc-434c-89af-f274846c5d25, migration 20260930120000_admin_guard.sql.",
            "Appel avec max_tokens=4096, clé lue par op-sof.",
        ] {
            assert!(!contains_secret_value(prose), "false positive: {}", prose);
        }
    }

    // Notes the detector sealed on write (2026-10-25): prices, public ids named
    // by their label, metrics, code, package versions, file and topic names.
    #[test]
    fn secret_value_detection_ignores_ids_prices_and_code() {
        let hex = "9f8e7d6c5b4a39281706f5e4d3c2b1a0";
        let notes = [
            "[Soflution_Pricing] Starter: 19€/mois".to_string(),
            "Forfait Pro: 19,99€/mois, GPU €120/month, max £500/mois, Browserbase ~$20/mois".to_string(),
            format!("Cloudflare account ID: {hex}"),
            format!("Account ID CF: {hex} (zone sociomator.com (zoneId {hex}), KV FLIGHTS_KV id {hex})"),
            format!("Twilio Account SID: AC{hex}"),
            "PV (Doc ID 1AbCdEfGhIjKlMnOpQrStUvWxYz0123456789) parent folder 1ZyXwVuTsRqPoNmLkJiHgFeDcBa98".to_string(),
            "Stripe acct_1AbCdEfGhIjKlMnO, product prod_AbCdEfGhIjKl12, tarif price_1AbCdEfGhIjKlMnOpQ".to_string(),
            format!("Vercel projectId=prj_AbCdEfGhIjKlMnOpQrSt12, CLOUDFLARE_ACCOUNT_ID={hex}"),
            "Resend domaine roompilot.io (id=0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d) VERIFIED".to_string(),
            "LongMemEval R@5=97.4%, FR R@5=62.4%->68.8%, latence ~50-60ms".to_string(),
            "Deps: mcp-remote@0.15.1, @modelcontextprotocol/sdk@1.20.0, npx wrangler@4, actions/checkout@v4".to_string(),
            "[OnlystParrains_Ui_Oct2026] Écran parrains : fetch membres actifs".to_string(),
            "Helper buildStripeCheckoutUrl2024, modèle Qwen3Attention".to_string(),
            "Ghostscript low=max(0.08, targetQuality*0.15)".to_string(),
            "APNs AuthKey_AB12CD34EF.p8 posé en secret Cloudflare".to_string(),
            "RoomPilot déployé via cf-orchestrator project key=roompilot".to_string(),
            "et le ViewModel passe targetQuality au service".to_string(),
            "L'ancienne STRIPE_API_KEY sk_live, format des clés Google « AIza »".to_string(),
            "Estimation (ex 80%=12MB), étapes A1→A2→A3, lien header-anchor?param=1".to_string(),
            "Stripe lookup_key=sociomator_pro, Défaut=0, Sauvegardes *.bak-20261025-client".to_string(),
            format!("Profil Adobe CoatedFOGRA39.icc, webcredentials applinks:{}.com.soflution.app", "AB12CD345E"),
            format!("Bindings: AUTH_KV (id {hex}), WAF (ruleset {hex})"),
            format!("Instance ideekdo-site (compte Cloudflare de la cliente {hex}, sert ideekdo.com)"),
            "Coords : email [402,519] · mot de passe 402,519 · bouton [402,600]".to_string(),
            "Header x-apikey='env:cegid_loop' ou x-apikey='key:cegid_loop' lu au runtime".to_string(),
            "deepmerge (GHSA-gcqx-w48m-w2h4, low) et @hono/node-server (GHSA-rmxm-3fg6-px4f) corrigés".to_string(),
        ];
        for note in &notes {
            assert!(!contains_secret_value(note), "false positive: {}", note);
        }
    }

    #[test]
    fn secret_words_win_over_identifier_words() {
        let hex = "9f8e7d6c5b4a39281706f5e4d3c2b1a0";
        let stripe = format!("Stripe account {}_live_{}", "sk", "AbCdEf0123456789GhIjKl");
        for secret in [
            format!("Cloudflare account token: {hex}"),
            format!("Supabase id 11112222-3333-4444-8555-666677778888, token {hex}"),
            "workspace aaaabbbb-cccc-4ddd-8eee-ffff00001111 pwd Ab12Cd34!x".to_string(),
            stripe,
            format!("POWENS_CLIENT_ID=37447765. POWENS_CLIENT_{}=AbCdEf123456GhIjKl789", "SECRET"),
            "Secret posé : CF_API_KEY=\"AbCdEf123456GhIjKl789\"".to_string(),
            "Compte admin@example.com / Lavillart2026!".to_string(),
            "Cloudflare account: admin@example.com Hx9!kLm2pQ Pages project: alto".to_string(),
        ] {
            assert!(contains_secret_value(&secret), "missed: {}", secret);
            let value = find_secret_value(&secret).expect("value");
            assert!(!masked_label(&secret).contains(&value), "{} shown in the label of {}", value, secret);
        }
    }

    #[test]
    fn secret_value_detection_finds_real_values() {
        // Built at run time: a literal would trip secret scanners on the repository.
        let supabase = format!("Supabase access token: sbp_{}01234567", "0123456789abcdef".repeat(2));
        let gitlab = format!("GitLab {}-ab12cd34ef56gh78ij90", "glpat");
        let license = format!("plan=ultra, license_{}=1f2e3d4c-5b6a-4978-8695-a4b3c2d1e0f9", "key");
        for secret in [
            "password: villacalvi",
            "mot de passe : Calvi2026",
            "Compte démo : demo@example.com / pass 12345678aA@!",
            "Resend key re_AbCdEf123456GhIjKl789",
            "GitHub token ghp_abcdefghijklmnopqrstuvwxyz0123",
            "MDP = soleil-corse",
            "Accès staging Zq8!vT3#pLm2",
            "Code Kx7+mP2q",
            "Jeton tok_51HxYzAbCdEfGh12345678",
            "Clé QWERTYZXCV7ASDFGHJKL",
            "env token=4f9c2a8e1b7d6c5f3a2e",
            "API_KEY=sk-abc123def456ghi789",
            "Le token du compte Cloudflare de la cliente 4f9c2a8e1b7d6c5f3a2e9d8c7b6a5f4e",
            supabase.as_str(),
            gitlab.as_str(),
            license.as_str(),
        ] {
            assert!(contains_secret_value(secret), "missed: {}", secret);
            let value = find_secret_value(secret).expect("value");
            assert!(!masked_label(secret).contains(&value), "{} shown in the label of {}", value, secret);
        }
    }

    #[test]
    fn names_of_files_versions_and_code_are_not_secret_values() {
        for content in [
            "Essai : fichier IdeeKdo_Selection_Cultura_V22.xlsx",
            "Le tableau Suivi_Commandes_Librairie_V7.xlsx remplace Suivi_Commandes_Librairie_V6.xlsx",
            "Export du jour : rapport-ventes-novembre-v4.16.csv et Bilan_Annuel_2026_v3.docx",
            "Maquette Accueil_Boutique_Mobile_V12.png, logo MonApp_Icone_Finale_v2.svg",
            "Le script import_catalogue_fournisseur_v7.py lit Catalogue_Fournisseur_V7.json",
            "Présentation Lancement_Produit_Automne_V3.pptx envoyée, notes dans Compte_Rendu_Reunion_V2.md",
            "Version du flux : Flux_Catalogue_Partenaire_V22 remplace Flux_Catalogue_Partenaire_V21",
            "Architecture : la clé API du partenaire est lue côté serveur, jamais exposée au navigateur",
            "La variable d'environnement AWIN_FLUX_CULTURA donne l'adresse du flux, AWIN_FLUX_CULTURA_V2 la suivante",
            "Routes d'administration : /api/admin/recharger et /api/admin/vider-le-cache, protégées par session",
            "Couleurs de la marque : #612A9E pour le fond, #F4EFFA pour les cartes, #1B1B1F pour le texte",
        ] {
            assert_eq!(find_secret_value(content), None, "{}", content);
            assert_eq!(without_secret_values(content).as_deref(), Some(content), "stored as given: {}", content);
        }
    }

    #[test]
    fn real_values_stay_detected_even_when_they_look_like_file_names() {
        // Assembled here: a key written whole in a source file is refused by the host's push protection.
        let stripe = format!("sk_{}_{}", "live", "51Hq8dKa9ZxYw3Vu7TsRq2PoNm");
        let supabase = format!("sbp_{}", "4f9a1c7e2b8d6035a1c7e2b8d60354f9a1c7e2b8");
        let gitlab = format!("{}-{}", "glpat", "x7Kp2Lm9Qw4Rt6Yz8Bn3");
        for content in [
            format!("Stripe : {stripe}"),
            format!("Jeton Supabase {supabase}"),
            format!("GitLab : {gitlab}"),
            "Clé du service : aB3xK9mQ2pL7vN4wR8tYc5".to_string(),
            "Compte test : demo@example.com / password: Hx9!kLm2pQ".to_string(),
            "Base : postgres://admin:Tr0ub4dor-Zebra-91@db.example.com:5432/app".to_string(),
            // Saved under a file name: the name is the key.
            "Fichier a8Kf3xQ9mZ2pL7vN4wR8tYc5.json à ne pas commiter".to_string(),
            format!("Sauvegarde {stripe}.txt sur le bureau"),
            format!("Export {supabase}.csv"),
            // An extension does not excuse a name that reads as a value.
            "Notes dans Hx9!kLm2pQ.c et Zq8xW3kLp9RtYv2m.ini".to_string(),
            "Archive Tr0ub4dor-Zebra-91!.bak à supprimer".to_string(),
            // Announced as a password, words and a version are one.
            "Compte de recette, mdp : Bonjour_Paris_V7".to_string(),
            // Next to a versioned file name, the key is still found.
            "Le fichier Suivi_Commandes_V7.xlsx utilise la clé aB3xK9mQ2pL7vN4wR8tYc5".to_string(),
        ] {
            assert!(contains_secret_value(&content), "missed: {}", content);
        }
    }

    #[test]
    fn a_note_keeps_its_text_with_only_the_secret_value_masked() {
        let note = "Suivi_Commandes_V7.xlsx : connexion avec la clé aB3xK9mQ2pL7vN4wR8tYc5 puis export chaque lundi";
        let stored = without_secret_values(note).expect("maskable").into_owned();
        assert!(!stored.contains("aB3xK9mQ2pL7vN4wR8tYc5"), "{}", stored);
        assert!(stored.contains("[secret masked: "), "{}", stored);
        assert!(stored.starts_with("Suivi_Commandes_V7.xlsx : connexion avec la clé"), "{}", stored);
        assert!(stored.ends_with("puis export chaque lundi"), "{}", stored);
        assert!(!contains_secret_value(&stored), "the mask is not read as a value: {}", stored);
        // Several values, seen by either detector, are all masked.
        let stripe = format!("sk_{}_{}", "live", "51Hq8dKa9ZxYw3Vu7TsRq2PoNm");
        let several = format!("Admin : password: Hx9!kLm2pQ ; base postgres://admin:Tr0ub4dor-Zebra-91@db.example.com/app ; Stripe {stripe}");
        let several = several.as_str();
        let stored = without_secret_values(several).expect("maskable").into_owned();
        for value in ["Hx9!kLm2pQ", "Tr0ub4dor-Zebra-91", stripe.as_str()] {
            assert!(!stored.contains(value), "{} left in {}", value, stored);
        }
        assert!(stored.contains("db.example.com/app"), "what is not secret stays: {}", stored);
        assert!(!contains_secret_value(&stored) && matches!(crate::secrets::redact(&stored), std::borrow::Cow::Borrowed(_)), "{}", stored);
        // Storing the masked text again changes nothing.
        assert_eq!(without_secret_values(&stored).as_deref(), Some(stored.as_str()));
        // A one-letter password is masked where it stands, not in every word that has the letter.
        let short = "Cache de recette : redis://:x@cache.example.com:6379 et rien d'autre avec x dans le texte";
        let stored = without_secret_values(short).expect("maskable").into_owned();
        assert!(stored.contains("@cache.example.com:6379 et rien d'autre avec x dans le texte"), "{}", stored);
        assert!(!stored.contains("redis://:x@"), "{}", stored);
        // A value full of symbols leaves one well-formed mask and nothing of itself.
        let symbols = "Compte : pwd: P@ss.w0rd*+?[x]\\d ok";
        let stored = without_secret_values(symbols).expect("maskable").into_owned();
        assert!(!stored.contains("w0rd") && stored.ends_with(" ok"), "{}", stored);
        assert_eq!(stored.matches("[secret masked: ").count(), stored.matches(']').count(), "every mask is closed: {}", stored);
        assert!(!contains_secret_value(&stored), "{}", stored);
    }

    #[test]
    fn a_secret_never_turns_a_note_into_a_credential() {
        let dir = std::env::temp_dir().join(format!("mp-note-secret-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Database::open_at(&dir.join("memory.db")).unwrap();
        let scope = super::super::MemoryScope::default();
        let add = |content: &str, kind: &str| db.add_memory(&crate::db::NewMemory { content, kind, project: Some("demo"), tags: &[], source: "test", importance: 3, expires_at: None, metadata: None, scope: &scope }).unwrap().0;

        // The file name that started it: a note, as written.
        let file = add("Essai : fichier IdeeKdo_Selection_Cultura_V22.xlsx", "note");
        assert_eq!(file.kind, "note");
        assert_eq!(file.content, "Essai : fichier IdeeKdo_Selection_Cultura_V22.xlsx");
        assert!(file.metadata.as_ref().is_none_or(|m| m.get("sealed").is_none()));

        // A real value in a decision: the decision stays one, the value is gone.
        let decision = add("Décision : le flux partenaire passe par la clé aB3xK9mQ2pL7vN4wR8tYc5, renouvelée chaque trimestre", "decision");
        assert_eq!(decision.kind, "decision");
        assert!(!decision.content.contains("aB3xK9mQ2pL7vN4wR8tYc5"));
        assert!(decision.content.contains("[secret masked: ") && decision.content.contains("renouvelée chaque trimestre"));
        assert!(decision.metadata.as_ref().is_none_or(|m| m.get("enc").is_none()), "the value is kept nowhere");
        let raw: String = db.conn.query_row("SELECT content || COALESCE(metadata, '') FROM memories WHERE id = ?1", params![decision.id], |r| r.get(0)).unwrap();
        assert!(!raw.contains("aB3xK9mQ2pL7vN4wR8tYc5"), "not in the row either");

        // Both are found by a search and listed among the memories of their kind.
        let found = db.search("flux partenaire renouvelée chaque trimestre", 5, Some("demo"), None, None, None).unwrap();
        assert!(found.iter().any(|result| result.memory.id == decision.id), "the decision is searchable");
        let found = db.search("IdeeKdo Selection Cultura", 5, Some("demo"), None, None, None).unwrap();
        assert!(found.iter().any(|result| result.memory.id == file.id), "the note is searchable");

        // Updating a note with a value masks it and keeps the kind.
        let updated = db
            .update_memory_full(&file.id, &crate::db::MemoryEdit { content: Some("Essai : fichier IdeeKdo_Selection_Cultura_V22.xlsx, mot de passe : Hx9!kLm2pQ"), ..Default::default() })
            .unwrap()
            .expect("updated");
        assert_eq!(updated.kind, "note");
        assert!(!updated.content.contains("Hx9!kLm2pQ") && updated.content.contains("IdeeKdo_Selection_Cultura_V22.xlsx"), "{}", updated.content);

        // An older note stored with a value in clear: touching only its tags masks it,
        // and its hash follows (the embedding is computed again from the masked text).
        db.conn
            .execute(
                "UPDATE memories SET content = ?2, content_hash = ?3 WHERE id = ?1",
                params![decision.id, "Ancienne note : clé aB3xK9mQ2pL7vN4wR8tYc5 du flux", super::super::content_hash("Ancienne note : clé aB3xK9mQ2pL7vN4wR8tYc5 du flux")],
            )
            .unwrap();
        let retagged = db.update_memory_full(&decision.id, &crate::db::MemoryEdit { tags: Some(&["flux".to_string()]), ..Default::default() }).unwrap().expect("updated");
        assert!(!retagged.content.contains("aB3xK9mQ2pL7vN4wR8tYc5") && retagged.kind == "decision", "{}", retagged.content);
        let hash: String = db.conn.query_row("SELECT content_hash FROM memories WHERE id = ?1", params![decision.id], |r| r.get(0)).unwrap();
        assert_eq!(hash, super::super::content_hash(&retagged.content), "the hash is the one of the masked text");

        // An import does not bring a value in either.
        db.import_batch(&[("Importé : jeton aB3xK9mQ2pL7vN4wR8tYc5 du partenaire".to_string(), "note".to_string(), Some("demo".to_string()), Vec::new(), "import".to_string())])
            .unwrap();
        let leaked: i64 = db.conn.query_row("SELECT COUNT(*) FROM memories WHERE content LIKE '%aB3xK9mQ2pL7vN4wR8tYc5%'", [], |r| r.get(0)).unwrap();
        assert_eq!(leaked, 0, "no row holds the value");
        let imported: (String, String) = db.conn.query_row("SELECT kind, content FROM memories WHERE source = 'import'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(imported.0, "note");
        assert!(imported.1.starts_with("Importé : jeton [secret masked: "), "{}", imported.1);

        // Sent as a credential, a memory still goes to the vault.
        let credential = add("Admin demo : password: Hx9!kLm2pQ", "credential");
        assert_eq!(credential.kind, "credential");
        assert!(credential.content.starts_with(SEAL_PREFIX) && !credential.content.contains("Hx9!kLm2pQ"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
