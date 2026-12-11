//! Local Approximate Nearest Neighbor index over `usearch` HNSW.
//!
//! Goal: keep cosine search latency near-constant as the memory base grows
//! past a few thousand entries. The persistent SQLite scan is preserved as
//! a deterministic fallback whenever the index is empty or out of sync.
//!
//! Design constraints:
//! - 100% local. No external service, no network call.
//! - Incremental: add/remove on every memory mutation.
//! - Persisted to disk next to the SQLite file.
//! - Keys identify an id and its exact SQLite blob, so even a same-id
//!   replacement after the last snapshot can be repaired incrementally.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use sha2::{Digest, Sha256};
use usearch::{Index, IndexOptions, MetricKind, ScalarKind};

const DEFAULT_CAPACITY: usize = 4_096;
const DEFAULT_RESERVE_THREADS: usize = 1;

pub struct AnnIndex {
    inner: Mutex<Snapshot>,
    ready: AtomicBool,
    dirty: AtomicBool,
    storage_path: Option<PathBuf>,
    dim: usize,
}

struct Snapshot {
    index: Index,
    ids: HashMap<u64, String>,
    keys: HashMap<String, u64>,
}

impl AnnIndex {
    pub fn open(storage_path: Option<PathBuf>) -> Result<Self, String> {
        Self::open_with_dim(storage_path, crate::embedding::vector_dim())
    }

    pub fn open_with_dim(storage_path: Option<PathBuf>, dim: usize) -> Result<Self, String> {
        let mut snapshot = Snapshot::new(dim)?;
        if let Some(path) = storage_path.as_deref().filter(|path| path.exists()) {
            if let Err(error) = snapshot.load(path, dim) {
                eprintln!("[MemoryPilot] ANN index reset: {error}");
                snapshot = Snapshot::new(dim)?;
            }
        }
        Ok(Self {
            inner: Mutex::new(snapshot),
            ready: AtomicBool::new(true),
            dirty: AtomicBool::new(false),
            storage_path,
            dim,
        })
    }

    pub(crate) fn invalidate(&self) {
        self.ready.store(false, Ordering::Release);
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub(crate) fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Snapshot>, String> {
        self.inner
            .lock()
            .map_err(|_| "ANN lock poisoned".to_string())
    }

    pub fn len(&self) -> usize {
        if !self.is_ready() {
            return 0;
        }
        self.lock().map(|snapshot| snapshot.ids.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn add(&self, id: &str, vector: &[f32]) -> Result<(), String> {
        let blob = crate::embedding::vec_to_blob(vector);
        self.add_if_written(id, vector, &blob, || Ok(1)).map(|_| ())
    }

    // Serialize the conditional SQL write and its publication with other
    // writers and warm-up. A late worker cannot overwrite a newer vector.
    pub(crate) fn add_if_written(
        &self,
        id: &str,
        vector: &[f32],
        blob: &[u8],
        write: impl FnOnce() -> Result<usize, String>,
    ) -> Result<usize, String> {
        if vector.len() != self.dim {
            return Err(format!(
                "ANN add: vector dim {} != index dim {}",
                vector.len(),
                self.dim
            ));
        }
        let mut snapshot = self.lock()?;
        let written = write()?;
        if written != 0 {
            snapshot
                .add(id, vector_key(id, blob), vector)
                .inspect_err(|_| self.invalidate())?;
            self.dirty.store(true, Ordering::Release);
        }
        Ok(written)
    }

    // The iterator starts its SQLite read under the lock. Only changed
    // vectors need decoding and HNSW insertion. Any error keeps SQL in charge.
    pub(crate) fn reconcile(
        &self,
        rows: impl Iterator<Item = rusqlite::Result<(String, Vec<u8>)>>,
    ) -> Result<(), String> {
        let mut snapshot = self.lock()?;
        if self.is_ready() {
            return Ok(());
        }
        let mut obsolete: HashSet<u64> = snapshot.ids.keys().copied().collect();
        for row in rows {
            let (id, blob) = row.map_err(|error| format!("ANN warm row: {error}"))?;
            let key = vector_key(&id, &blob);
            if snapshot.keys.get(&id) == Some(&key) {
                obsolete.remove(&key);
                continue;
            }
            let vector = crate::embedding::blob_to_vec(&blob);
            if vector.len() != self.dim {
                return Err(format!(
                    "ANN warm: invalid vector dimension {}",
                    vector.len()
                ));
            }
            snapshot.add(&id, key, &vector)?;
            self.dirty.store(true, Ordering::Release);
        }
        for key in obsolete {
            if let Some(id) = snapshot.ids.get(&key).cloned() {
                snapshot.remove(&id)?;
                self.dirty.store(true, Ordering::Release);
            }
        }
        self.ready.store(true, Ordering::Release);
        Ok(())
    }

    pub fn clear(&self) -> Result<(), String> {
        let mut snapshot = self.lock()?;
        *snapshot = Snapshot::new(self.dim)?;
        self.dirty.store(true, Ordering::Release);
        if let Some(path) = self.storage_path.as_ref() {
            for file in [path.clone(), sidecar_path(path)] {
                if let Err(error) = std::fs::remove_file(file) {
                    if error.kind() != std::io::ErrorKind::NotFound {
                        return Err(format!("ANN clear: {error}"));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn remove(&self, id: &str) -> Result<(), String> {
        let mut snapshot = self.lock()?;
        if snapshot.remove(id).inspect_err(|_| self.invalidate())? {
            self.dirty.store(true, Ordering::Release);
        }
        Ok(())
    }

    /// Return up to `top_k` candidates ranked by cosine similarity.
    pub fn search(&self, query: &[f32], top_k: usize) -> Vec<(String, f32)> {
        if query.len() != self.dim || top_k == 0 || !self.is_ready() {
            return Vec::new();
        }
        let Ok(snapshot) = self.lock() else {
            return Vec::new();
        };
        if snapshot.ids.is_empty() || !self.is_ready() {
            return Vec::new();
        }
        let Ok(matches) = snapshot.index.search(query, top_k) else {
            return Vec::new();
        };
        matches
            .keys
            .iter()
            .zip(matches.distances.iter())
            .filter_map(|(key, distance)| {
                snapshot
                    .ids
                    .get(key)
                    .map(|id| (id.clone(), cosine_from_distance(*distance)))
            })
            .collect()
    }

    pub fn persist(&self) -> Result<(), String> {
        let Some(path) = self.storage_path.as_ref() else {
            return Ok(());
        };
        let snapshot = self.lock()?;
        if !self.is_ready() {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| format!("ANN directory: {error}"))?;
        }
        // Never expose a half-written native file. A crash between renames
        // leaves a mismatched pair, rejected by the key check on load.
        let staging = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let keys = sidecar_path(&staging);
        let save = || -> Result<(), String> {
            snapshot
                .index
                .save(&staging.to_string_lossy())
                .map_err(|error| format!("ANN save: {error}"))?;
            let entries: Vec<_> = snapshot.ids.iter().collect();
            let json = serde_json::to_vec(&entries)
                .map_err(|error| format!("ANN sidecar serialize: {error}"))?;
            std::fs::write(&keys, json).map_err(|error| format!("ANN sidecar write: {error}"))?;
            std::fs::rename(&staging, path).map_err(|error| format!("ANN publish: {error}"))?;
            std::fs::rename(&keys, sidecar_path(path))
                .map_err(|error| format!("ANN sidecar publish: {error}"))?;
            Ok(())
        };
        if let Err(error) = save() {
            let _ = std::fs::remove_file(staging);
            let _ = std::fs::remove_file(keys);
            return Err(error);
        }
        self.dirty.store(false, Ordering::Release);
        Ok(())
    }
}

impl Snapshot {
    fn new(dim: usize) -> Result<Self, String> {
        let options = IndexOptions {
            dimensions: dim,
            metric: MetricKind::Cos,
            quantization: ScalarKind::I8,
            ..Default::default()
        };
        let index = Index::new(&options).map_err(|error| format!("ANN init: {}", error))?;
        index
            .reserve_capacity_and_threads(DEFAULT_CAPACITY, DEFAULT_RESERVE_THREADS)
            .map_err(|error| format!("ANN reserve: {}", error))?;

        Ok(Self {
            index,
            ids: HashMap::new(),
            keys: HashMap::new(),
        })
    }

    fn add(&mut self, id: &str, key: u64, vector: &[f32]) -> Result<(), String> {
        if let Some(existing) = self.ids.get(&key) {
            return if existing == id {
                Ok(())
            } else {
                Err("ANN key collision".to_string())
            };
        }
        self.remove(id)?;
        let capacity = self.index.capacity();
        if self.index.size() >= capacity {
            self.index
                .reserve_capacity_and_threads(
                    capacity.max(DEFAULT_CAPACITY) * 2,
                    DEFAULT_RESERVE_THREADS,
                )
                .map_err(|error| format!("ANN grow: {error}"))?;
        }
        self.index
            .add(key, vector)
            .map_err(|error| format!("ANN add: {error}"))?;
        self.ids.insert(key, id.to_string());
        self.keys.insert(id.to_string(), key);
        Ok(())
    }

    fn remove(&mut self, id: &str) -> Result<bool, String> {
        let Some(&key) = self.keys.get(id) else {
            return Ok(false);
        };
        self.index
            .remove(key)
            .map_err(|error| format!("ANN remove: {error}"))?;
        self.ids.remove(&key);
        self.keys.remove(id);
        Ok(true)
    }

    fn load(&mut self, path: &Path, dim: usize) -> Result<(), String> {
        let raw = std::fs::read(sidecar_path(path))
            .map_err(|error| format!("ANN sidecar read: {error}"))?;
        let entries: Vec<(u64, String)> =
            serde_json::from_slice(&raw).map_err(|error| format!("ANN sidecar parse: {error}"))?;
        self.index
            .load(&path.to_string_lossy())
            .map_err(|error| format!("ANN load: {error}"))?;
        if self.index.dimensions() != dim || self.index.size() != entries.len() {
            return Err("incompatible ANN dimensions or key count".into());
        }
        for (key, id) in entries {
            if !self.index.contains(key)
                || self.ids.contains_key(&key)
                || self.keys.contains_key(&id)
            {
                return Err("inconsistent ANN keys".into());
            }
            self.ids.insert(key, id.clone());
            self.keys.insert(id, key);
        }
        Ok(())
    }
}

fn sidecar_path(path: &Path) -> PathBuf {
    let mut sidecar = path.to_path_buf();
    let new_name = match sidecar.file_name().and_then(|s| s.to_str()) {
        Some(name) => format!("{}.keys.json", name),
        None => "ann.keys.json".to_string(),
    };
    sidecar.set_file_name(new_name);
    sidecar
}

fn vector_key(id: &str, blob: &[u8]) -> u64 {
    let hash = Sha256::new()
        .chain_update(id.as_bytes())
        .chain_update(blob)
        .finalize();
    u64::from_le_bytes(hash[..8].try_into().expect("eight SHA-256 bytes"))
}

/// usearch returns cosine *distance* in [0, 2]; convert back to similarity in [-1, 1].
fn cosine_from_distance(distance: f32) -> f32 {
    (1.0 - distance).clamp(-1.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit_vec(seed: u64, dim: usize) -> Vec<f32> {
        let mut v = Vec::with_capacity(dim);
        for i in 0..dim {
            let raw = ((seed.wrapping_add(i as u64)) % 1000) as f32 / 1000.0 - 0.5;
            v.push(raw);
        }
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
        for x in &mut v {
            *x /= norm;
        }
        v
    }

    const TEST_DIM: usize = 384;

    #[test]
    fn ann_returns_self_as_top_match() {
        let ann = AnnIndex::open_with_dim(None, TEST_DIM).expect("open");
        let v = unit_vec(7, TEST_DIM);
        ann.add("memory-a", &v).expect("add");
        ann.add("memory-b", &unit_vec(42, TEST_DIM)).expect("add");
        let results = ann.search(&v, 2);
        assert!(!results.is_empty());
        assert_eq!(results[0].0, "memory-a");
    }

    #[test]
    fn ann_remove_drops_candidate() {
        let ann = AnnIndex::open_with_dim(None, TEST_DIM).expect("open");
        let v = unit_vec(7, TEST_DIM);
        ann.add("memory-a", &v).expect("add");
        ann.add("memory-b", &unit_vec(99, TEST_DIM)).expect("add");
        ann.remove("memory-a").expect("remove");
        let results = ann.search(&v, 2);
        assert!(!results.iter().any(|(id, _)| id == "memory-a"));
    }

    #[test]
    fn ann_persists_and_reloads() {
        let dir = std::env::temp_dir().join(format!("memorypilot-ann-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("test.usearch");
        {
            let ann = AnnIndex::open_with_dim(Some(path.clone()), TEST_DIM).expect("open");
            ann.add("memory-a", &unit_vec(7, TEST_DIM)).expect("add");
            ann.add("memory-b", &unit_vec(42, TEST_DIM)).expect("add");
            ann.persist().expect("persist");
        }
        let reopened = AnnIndex::open_with_dim(Some(path.clone()), TEST_DIM).expect("reopen");
        assert!(reopened.len() >= 2);
        let results = reopened.search(&unit_vec(7, TEST_DIM), 2);
        assert!(results.iter().any(|(id, _)| id == "memory-a"));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(sidecar_path(&path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ann_dim_mismatch_resets_index() {
        let dir = std::env::temp_dir().join(format!(
            "memorypilot-ann-mismatch-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("test.usearch");
        {
            let ann = AnnIndex::open_with_dim(Some(path.clone()), 384).expect("open");
            ann.add("a", &unit_vec(1, 384)).expect("add");
            ann.persist().expect("persist");
        }
        // Reopening with a different dim should drop the stale file
        // and yield a fresh, empty index — never panic.
        let reopened = AnnIndex::open_with_dim(Some(path.clone()), 1024).expect("reopen");
        assert_eq!(reopened.len(), 0, "stale 384-dim file must be discarded");
        // And we should be able to write under the new dim.
        reopened.add("b", &unit_vec(2, 1024)).expect("add");
        assert_eq!(reopened.len(), 1);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(sidecar_path(&path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ann_empty_index_returns_no_results() {
        let ann = AnnIndex::open_with_dim(None, TEST_DIM).expect("open");
        let v = unit_vec(7, TEST_DIM);
        assert!(ann.search(&v, 5).is_empty());
    }
}
