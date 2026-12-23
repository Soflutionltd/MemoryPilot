//! Files of the embedding model, checked against their pinned size and
//! SHA-256 before they are loaded.
//!
//! A file damaged in the cache (a disk error) loads as it is: ONNX Runtime
//! reads external weights without checking them, and damaged weights give
//! vectors that mean nothing. A file is hashed when it is first seen in the
//! cache, and again whenever its size or modification time changed since; a
//! marker next to it holds those and spares the 300 MB read at every other
//! start. When the model fails to load, `repair` hashes again whatever the
//! marker says and removes what does not match, so that the next load
//! downloads it.

use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::model_mirror::{is_in_place, local_path, mirrored_file, MirroredFile};

/// Local path of `file` of the release `tag`, checked: downloaded on first
/// use, and once more when the copy in the cache does not match its pin.
pub(crate) fn checked_file(tag: &str, file: &MirroredFile) -> Result<PathBuf, String> {
    let path = mirrored_file(tag, file)?;
    if let Err(error) = verify(&path, file) {
        eprintln!("[MemoryPilot] {}", error);
        mirrored_file(tag, file)?;
        verify(&path, file)?;
    }
    Ok(path)
}

/// Whether `file` is in the cache, at its pinned size.
pub(crate) fn is_cached(tag: &str, file: &MirroredFile) -> bool {
    is_in_place(&local_path(tag, file), file)
}

/// Hashes `files` again, whatever their markers say, and removes those
/// that do not match. Returns how many were removed.
pub(crate) fn repair(tag: &str, files: &[MirroredFile]) -> usize {
    files.iter().filter(|file| repair_at(&local_path(tag, file), file)).count()
}

/// Whether the file at `path` did not match and is gone.
fn repair_at(path: &Path, file: &MirroredFile) -> bool {
    if !path.exists() {
        return false;
    }
    forget(path);
    // Only a file that is gone counts: an error reading it is not a removal.
    verify(path, file).is_err() && !path.exists()
}

fn has_size(path: &Path, bytes: u64) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.len() == bytes)
}

/// Written next to a file once its print was checked, holding that print.
fn marker(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".sha256-checked");
    PathBuf::from(name)
}

fn forget(path: &Path) {
    // Best effort: a marker that stays is checked against the size and
    // the pinned print before it is believed.
    let _ = std::fs::remove_file(marker(path));
}

/// What a marker holds: the print that was checked, and the size and
/// modification time the file had then. `None` when they cannot be read.
fn state_of(path: &Path, sha256: &str) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(format!("{} {} {}", sha256, metadata.len(), modified.as_nanos()))
}

/// Checks `path` against its pin. A file that does not match is removed
/// (with the cache blob it points to), so that the next call downloads it.
fn verify(path: &Path, file: &MirroredFile) -> Result<(), String> {
    let sized = has_size(path, file.bytes);
    let state = state_of(path, file.sha256);
    let checked = std::fs::read_to_string(marker(path)).ok();
    if sized && state.is_some() && checked == state {
        return Ok(());
    }
    let found = if sized { sha256_of(path)? } else { String::new() };
    if found == file.sha256 {
        // The file is sound whether or not the marker can be written (a
        // cache mounted read-only): it is then hashed again at the next load.
        let noted = state
            .ok_or_else(|| "size or modification time cannot be read".to_string())
            .and_then(|state| std::fs::write(marker(path), state).map_err(|error| error.to_string()));
        if let Err(error) = noted {
            eprintln!("[MemoryPilot] {} checked, but not noted as such ({}): it is hashed again at the next load", path.display(), error);
        }
        return Ok(());
    }
    let size = std::fs::metadata(path).map(|metadata| metadata.len()).unwrap_or(0);
    remove(path)?;
    Err(format!(
        "{} does not match its pinned print ({} bytes, {} expected{}): removed, it is downloaded again at the next load",
        path.display(),
        size,
        file.bytes,
        if found.is_empty() { String::new() } else { format!("; SHA-256 {}", found) }
    ))
}

/// Removes the file, the cache blob behind it when it is a link, and its marker.
fn remove(path: &Path) -> Result<(), String> {
    forget(path);
    let blob = std::fs::canonicalize(path).ok().filter(|target| target != path);
    std::fs::remove_file(path).map_err(|error| format!("remove {}: {}", path.display(), error))?;
    if let Some(blob) = blob {
        match std::fs::remove_file(&blob) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("remove {}: {}", blob.display(), error)),
        }
    }
    Ok(())
}

fn sha256_of(path: &Path) -> Result<String, String> {
    let mut input = std::fs::File::open(path).map_err(|error| format!("open {}: {}", path.display(), error))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let read = input.read(&mut buffer).map_err(|error| format!("read {}: {}", path.display(), error))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().iter().map(|byte| format!("{:02x}", byte)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SHA-256 of the five bytes `hello`.
    const HELLO: MirroredFile = MirroredFile {
        name: "hello.bin",
        bytes: 5,
        sha256: concat!("2cf24dba5fb0a30e26e83b2ac5b9e29e", "1b161e5c1fa7425e73043362938b9824"),
        upstream: None,
    };

    /// A cache whose file is a link to a blob, as a shared cache may hold.
    fn cache_with(name: &str, content: &[u8]) -> (PathBuf, PathBuf, PathBuf) {
        let cache = std::env::temp_dir().join(format!("memorypilot-pin-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&cache);
        let path = cache.join("model").join(HELLO.name);
        std::fs::create_dir_all(path.parent().expect("model folder")).expect("model folder");
        let blobs = cache.join("blobs");
        std::fs::create_dir_all(&blobs).expect("blobs");
        let blob = blobs.join("blob");
        std::fs::write(&blob, content).expect("blob");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&blob, &path).expect("link");
        #[cfg(not(unix))]
        std::fs::copy(&blob, &path).expect("copy");
        (cache, path, blob)
    }

    #[test]
    fn a_cached_file_is_hashed_once_then_trusted_by_its_marker() {
        let (cache, path, blob) = cache_with("once", b"hello");
        assert!(is_in_place(&path, &HELLO));
        assert_eq!(verify(&path, &HELLO), Ok(()));
        let noted = std::fs::read_to_string(marker(&path)).expect("marker");
        assert!(noted.starts_with(HELLO.sha256), "{}", noted);
        // Untouched: believed on its marker (no 300 MB read at every start).
        assert_eq!(verify(&path, &HELLO), Ok(()));
        assert_eq!(std::fs::read_to_string(marker(&path)).expect("marker"), noted);

        // Damaged without a trace (same size, same time, as a disk error
        // would): the marker is believed, a repair is not fooled.
        let written = std::fs::metadata(&blob).expect("blob").modified().expect("time");
        std::fs::write(&blob, b"jello").expect("damage");
        std::fs::File::options().write(true).open(&blob).expect("blob").set_modified(written).expect("time back");
        assert_eq!(verify(&path, &HELLO), Ok(()));
        assert!(repair_at(&path, &HELLO));
        assert!(!path.exists() && !blob.exists() && !marker(&path).exists());
        assert!(!is_in_place(&path, &HELLO));
        assert!(!repair_at(&path, &HELLO), "nothing left to repair");
        let _ = std::fs::remove_dir_all(cache);
    }

    #[test]
    fn a_file_that_does_not_match_is_removed_with_its_blob() {
        let (cache, path, blob) = cache_with("wrong", b"jello");
        let error = verify(&path, &HELLO).expect_err("wrong print");
        assert!(error.contains("does not match its pinned print"), "{}", error);
        assert!(!path.exists() && !blob.exists());

        // A download cut short: the size alone tells, nothing is hashed.
        let (cache_short, path, blob) = cache_with("short", b"hell");
        assert!(!is_in_place(&path, &HELLO));
        let error = verify(&path, &HELLO).expect_err("short file");
        assert!(error.contains("4 bytes, 5 expected"), "{}", error);
        assert!(!path.exists() && !blob.exists());

        // A marker left by an earlier file does not vouch for another size.
        let (cache_marked, path, _) = cache_with("marked", b"hell");
        std::fs::write(marker(&path), HELLO.sha256).expect("marker");
        assert!(verify(&path, &HELLO).is_err());
        assert!(!marker(&path).exists());
        for cache in [cache, cache_short, cache_marked] {
            let _ = std::fs::remove_dir_all(cache);
        }
    }

    /// Weights rewritten at the same size load without an error in ONNX
    /// Runtime: the change of modification time is what gives them away.
    #[test]
    fn a_file_rewritten_after_its_check_is_hashed_again() {
        let (cache, path, blob) = cache_with("rewritten", b"hello");
        assert_eq!(verify(&path, &HELLO), Ok(()));
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::write(&blob, b"jello").expect("damage");
        std::fs::File::options().write(true).open(&blob).expect("blob").set_modified(later).expect("time");
        let error = verify(&path, &HELLO).expect_err("rewritten");
        assert!(error.contains("does not match its pinned print"), "{}", error);
        assert!(!path.exists() && !blob.exists() && !marker(&path).exists());
        let _ = std::fs::remove_dir_all(cache);
    }

    #[cfg(unix)]
    #[test]
    fn a_sound_file_in_a_read_only_cache_is_accepted() {
        use std::os::unix::fs::PermissionsExt;
        let (cache, path, blob) = cache_with("read-only", b"hello");
        let folder = path.parent().expect("model folder").to_path_buf();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).expect("read-only");
        let checked = verify(&path, &HELLO);
        let repaired = repair_at(&path, &HELLO);
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).expect("writable again");
        assert_eq!(checked, Ok(()));
        assert!(!repaired, "nothing was removed");
        assert!(path.exists() && blob.exists() && !marker(&path).exists());
        let _ = std::fs::remove_dir_all(cache);
    }

    #[test]
    fn a_good_file_survives_a_repair() {
        let (cache, path, blob) = cache_with("good", b"hello");
        assert!(!repair_at(&path, &HELLO));
        assert!(path.exists() && blob.exists());
        assert!(std::fs::read_to_string(marker(&path)).expect("marker").starts_with(HELLO.sha256));
        let _ = std::fs::remove_dir_all(cache);
    }
}
