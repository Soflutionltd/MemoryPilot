//! Offline recovery bundles. No MCP operation accepts key material or a file path.
#[cfg(target_os = "macos")]
pub mod daily;
use chacha20poly1305::{
    aead::{AeadCore, AeadInPlace, OsRng},
    KeyInit, XChaCha20Poly1305, XNonce,
};
use memorypilot_core::layout;
use rusqlite::{
    backup::{Backup, StepResult},
    Connection, OpenFlags,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{IsTerminal, Read, Write},
    path::Path,
};
use zeroize::Zeroizing;

type Fallible<T> = Result<T, Box<dyn std::error::Error>>;
const NAMES: [&str; 2] = ["memory.db", "conversations.db"];
const CHUNK: usize = 1024 * 1024;
const MANIFEST: &str = "manifest.mp1";

#[derive(Serialize, Deserialize, Debug, PartialEq)]
struct Image {
    bytes: usize,
    sha256: String,
    rows: i64,
    schema: i64,
}
#[derive(Serialize, Deserialize)]
struct Manifest {
    version: u32,
    created: String,
    images: [Image; 2],
}

fn new_dir(dir: &Path) -> Fallible<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    Ok(())
}
fn create(path: &Path) -> Fallible<File> {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.create_new(true).write(true).open(path)?)
}
fn sync_dir(dir: &Path) -> Fallible<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    fs::metadata(dir)?;
    Ok(())
}
fn inspect(db: &Connection, index: usize) -> Fallible<(i64, i64)> {
    let integrity: String = db.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if integrity != "ok" || db.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err("Snapshot failed SQLite checks".into());
    }
    let count = db.query_row(
        [
            "SELECT count(*) FROM memories",
            "SELECT count(*) FROM conversations",
        ][index],
        [],
        |row| row.get(0),
    )?;
    let version = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    Ok((count, version))
}
fn seal(file: &mut File, key: &XChaCha20Poly1305, label: &str, bytes: &[u8]) -> Fallible<()> {
    let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
    let mut block = Zeroizing::new(bytes.to_vec());
    let tag = key
        .encrypt_in_place_detached(&nonce, label.as_bytes(), &mut block)
        .map_err(|_| "Encryption failed")?;
    file.write_all(&nonce)?;
    file.write_all(&block)?;
    file.write_all(&tag)?;
    Ok(())
}
fn unseal(file: &mut File, key: &XChaCha20Poly1305, label: &str, bytes: &mut [u8]) -> Fallible<()> {
    let mut nonce = XNonce::default();
    let mut tag = chacha20poly1305::Tag::default();
    file.read_exact(&mut nonce)?;
    file.read_exact(bytes)?;
    file.read_exact(&mut tag)?;
    key.decrypt_in_place_detached(&nonce, label.as_bytes(), bytes, &tag)
        .map_err(|_| "Wrong key or damaged recovery bundle")?;
    Ok(())
}
fn snapshot(db: &Connection, index: usize, dir: &Path, key: &XChaCha20Poly1305) -> Fallible<Image> {
    let mut copy = Connection::open_in_memory()?;
    if !matches!(Backup::new(db, &mut copy)?.step(-1)?, StepResult::Done) {
        return Err("SQLite snapshot unavailable. Retry when idle.".into());
    }
    let (rows, schema) = inspect(&copy, index)?;
    let bytes = copy.serialize("main")?;
    let sha256 = digest_hex(&bytes);
    let name = NAMES[index];
    let mut file = create(&dir.join(format!("{name}.mp1")))?;
    for (number, part) in bytes.chunks(CHUNK).enumerate() {
        seal(
            &mut file,
            key,
            &format!("mp1/{name}/{sha256}/{number}"),
            part,
        )?;
    }
    file.sync_all()?;
    Ok(Image {
        bytes: bytes.len(),
        sha256,
        rows,
        schema,
    })
}
fn read_source(path: &Path) -> Fallible<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.execute_batch("PRAGMA query_only=ON; BEGIN; SELECT count(*) FROM sqlite_schema;")?;
    Ok(db)
}
fn save(paths: [&Path; 2], dir: &Path, key: &XChaCha20Poly1305) -> Fallible<Manifest> {
    // Pin both WAL readers before copying either. Each is a consistent snapshot.
    let first = read_source(paths[0])?;
    let second = read_source(paths[1])?;
    new_dir(dir)?;
    let manifest = Manifest {
        version: 1,
        created: chrono::Utc::now().to_rfc3339(),
        images: [
            snapshot(&first, 0, dir, key)?,
            snapshot(&second, 1, dir, key)?,
        ],
    };
    drop((first, second));
    for (index, image) in manifest.images.iter().enumerate() {
        read_image(dir, index, key, image, None)?;
    }
    let mut file = create(&dir.join(MANIFEST))?;
    seal(&mut file, key, MANIFEST, &serde_json::to_vec(&manifest)?)?;
    file.sync_all()?;
    sync_dir(dir)?;
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        sync_dir(parent)?;
    }
    Ok(manifest)
}
fn read_image(
    dir: &Path,
    index: usize,
    key: &XChaCha20Poly1305,
    image: &Image,
    target: Option<&Path>,
) -> Fallible<()> {
    let name = NAMES[index];
    let mut file = File::open(dir.join(format!("{name}.mp1")))?;
    let expected = image
        .bytes
        .checked_add(image.bytes.div_ceil(CHUNK) * 40)
        .ok_or("Invalid image length")?;
    if file.metadata()?.len() != expected as u64 || image.bytes < 100 {
        return Err("Invalid encrypted image size".into());
    }
    let mut bytes = Zeroizing::new(Vec::new());
    bytes.try_reserve_exact(image.bytes)?;
    bytes.resize(image.bytes, 0);
    for (number, part) in bytes.chunks_mut(CHUNK).enumerate() {
        unseal(
            &mut file,
            key,
            &format!("mp1/{name}/{}/{number}", image.sha256),
            part,
        )?;
    }
    if digest_hex(&bytes) != image.sha256 {
        return Err("Image digest mismatch".into());
    }
    if target.is_none() {
        // A serialized snapshot already includes all committed WAL pages.
        // SQLite's in-memory VFS cannot open a WAL, so only adjust the
        // ephemeral view, after authentication. Restore writes exact bytes.
        if bytes[18..20] == [2, 2] {
            bytes[18..20].copy_from_slice(&[1, 1]);
        }
        let mut probe = Connection::open_in_memory()?;
        probe.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA trusted_schema=OFF;")?;
        probe.deserialize_read_exact("main", bytes.as_slice(), bytes.len(), true)?;
        drop(bytes);
        if inspect(&probe, index)? != (image.rows, image.schema) {
            return Err("In-memory recovery mismatch".into());
        }
        return Ok(());
    }
    if let Some(output) = target {
        let path = output.join(name);
        let mut dest = create(&path)?;
        dest.write_all(&bytes)?;
        dest.sync_all()?;
        drop(dest);
        let restored = read_source(&path)?;
        if inspect(&restored, index)? != (image.rows, image.schema) {
            return Err("Restored database mismatch".into());
        }
    }
    Ok(())
}
fn recover(dir: &Path, target: Option<&Path>, key: &XChaCha20Poly1305) -> Fallible<Manifest> {
    let mut file = File::open(dir.join(MANIFEST))?;
    let size = file.metadata()?.len();
    if !(41..=8192).contains(&size) {
        return Err("Invalid manifest size".into());
    }
    let mut buffer = vec![0; size as usize - 40];
    unseal(&mut file, key, MANIFEST, &mut buffer)?;
    let manifest: Manifest = serde_json::from_slice(&buffer)?;
    if manifest.version != 1 {
        return Err("Unsupported recovery version".into());
    }
    for (index, image) in manifest.images.iter().enumerate() {
        read_image(dir, index, key, image, None)?;
    }
    if let Some(output) = target {
        new_dir(output)?;
        for (index, image) in manifest.images.iter().enumerate() {
            read_image(dir, index, key, image, Some(output))?;
        }
        sync_dir(output)?;
        create(&output.join("VERIFIED"))?.sync_all()?;
        sync_dir(output)?;
    }
    Ok(manifest)
}
fn execute(args: &[String]) -> Fallible<()> {
    if std::io::stdin().is_terminal() {
        return Err("A vault pipe is required. Never type a recovery key.".into());
    }
    let mut raw = Zeroizing::new([0u8; 32]);
    std::io::stdin().read_exact(raw.as_mut())?;
    if std::io::stdin().read(&mut [0u8; 1])? != 0 {
        return Err("Expected exactly 32 bytes from the vault".into());
    }
    let cipher = XChaCha20Poly1305::new_from_slice(&*raw).map_err(|_| "Invalid key")?;
    let manifest = match args {
        [op, path] if op == "save" => save(
            [
                &layout::memory_db().ok_or("Missing memory location")?,
                &layout::conversations_db().ok_or("Missing index location")?,
            ],
            Path::new(path),
            &cipher,
        )?,
        [op, path] if op == "verify" => recover(Path::new(path), None, &cipher)?,
        [op, path, target] if op == "restore" => {
            recover(Path::new(path), Some(Path::new(target)), &cipher)?
        }
        _ => return Err("Expected save DIR, verify DIR or restore DIR NEW_DIRECTORY".into()),
    };
    println!(
        "{}",
        serde_json::json!({"snapshot":manifest.created,"memories":manifest.images[0].rows,"conversations":manifest.images[1].rows,"credential_key":"separate"})
    );
    Ok(())
}
pub fn run(args: &[String]) -> i32 {
    match execute(args) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("Recovery: {error}");
            1
        }
    }
}

fn digest_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn encrypted_pair_keeps_wal_rows_and_refuses_damage_or_overwrite() {
        let dir = std::env::temp_dir().join(format!("mp-recovery-{}", std::process::id()));
        new_dir(&dir).unwrap();
        let db_path = dir.join(NAMES[0]);
        let index_path = dir.join(NAMES[1]);
        let active = Connection::open(&db_path).unwrap();
        active.execute_batch("PRAGMA journal_mode=WAL;CREATE TABLE memories(id TEXT, content TEXT);INSERT INTO memories VALUES('a','sentinel test content'); CREATE TABLE padding(block BLOB);INSERT INTO padding VALUES(zeroblob(1200000));").unwrap();
        let index = Connection::open(&index_path).unwrap();
        index.execute_batch("PRAGMA journal_mode=WAL;CREATE TABLE conversations(id TEXT);INSERT INTO conversations VALUES('original');").unwrap();
        let key = XChaCha20Poly1305::new(&XChaCha20Poly1305::generate_key(&mut OsRng));
        let other = XChaCha20Poly1305::new(&XChaCha20Poly1305::generate_key(&mut OsRng));
        let bundle = dir.join("bundle");
        let target = dir.join("new");
        let manifest = save([&db_path, &index_path], &bundle, &key).unwrap();
        assert_eq!(manifest.images[0].rows, 1);
        assert!(save([&db_path, &index_path], &bundle, &key).is_err());
        assert!(recover(&bundle, Some(&target), &other).is_err());
        assert!(!target.exists());
        active
            .execute("INSERT INTO memories VALUES('b','later')", [])
            .unwrap();
        recover(&bundle, Some(&target), &key).unwrap();
        assert!(target.join("VERIFIED").is_file());
        assert!(recover(&bundle, Some(&target), &key).is_err());
        let restored = read_source(&target.join(NAMES[0])).unwrap();
        assert_eq!(
            restored
                .query_row("SELECT content FROM memories", [], |row| row
                    .get::<_, String>(0))
                .unwrap(),
            "sentinel test content"
        );
        assert_eq!(inspect(&restored, 0).unwrap().0, 1);
        let manifest_path = bundle.join(MANIFEST);
        let full_manifest = fs::read(&manifest_path).unwrap();
        fs::write(&manifest_path, &full_manifest[..full_manifest.len() / 2]).unwrap();
        assert!(recover(&bundle, Some(&dir.join("interrupted")), &key).is_err());
        assert!(!dir.join("interrupted").exists());
        fs::write(&manifest_path, full_manifest).unwrap();
        let path = bundle.join("memory.db.mp1");
        let mut bytes = fs::read(&path).unwrap();
        assert!(!bytes
            .windows(21)
            .any(|window| window == b"sentinel test content"));
        bytes[42] ^= 1;
        fs::write(&path, bytes).unwrap();
        assert!(recover(&bundle, Some(&dir.join("damaged")), &key).is_err());
        assert!(!dir.join("damaged").exists());
        drop((active, index, restored));
        fs::remove_dir_all(dir).unwrap();
    }
}
