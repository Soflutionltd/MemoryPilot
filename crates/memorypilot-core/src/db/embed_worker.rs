use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

use super::content_hash;
use crate::ann::AnnIndex;

const EMBED_CACHE_SIZE: usize = 256;
const DISK_CACHE_SOFT_CAP: usize = 8_192;

struct EmbedJob {
    id: String,
    /// Raw memory text — hashed into `content_hash` for dedup.
    content: String,
    /// What the encoder actually sees: the raw text, or for context-poor
    /// kinds the same text under a `[project; date]` header (see
    /// `Database::embedding_input`).
    embed_text: String,
}

static EMBED_QUEUE: OnceLock<Mutex<Vec<EmbedJob>>> = OnceLock::new();
static EMBED_DB_PATH: OnceLock<PathBuf> = OnceLock::new();
static EMBED_WORKER_STARTED: OnceLock<()> = OnceLock::new();
// The worker must not keep a closed database's snapshot alive on reopen.
static EMBED_ANN_INDEX: OnceLock<RwLock<Option<Weak<AnnIndex>>>> = OnceLock::new();

struct EmbedCache {
    entries: Vec<(String, Vec<f32>)>,
}

static EMBED_CACHE: OnceLock<Mutex<EmbedCache>> = OnceLock::new();

/// Async access-count queue.
///
/// Hot-path searches push memory ids here instead of issuing an
/// `UPDATE memories SET access_count = ...` directly. Flushing is
/// done in batch by the embed worker thread, which removes WAL writer
/// contention from the search path. Precision trade-off: many accesses
/// to the same id within the flush window count as a single increment.
static ACCESS_QUEUE: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
const ACCESS_FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

fn access_queue() -> &'static Mutex<Vec<String>> {
    ACCESS_QUEUE.get_or_init(|| Mutex::new(Vec::new()))
}

pub(super) fn queue_access_update(memory_id: String) {
    if let Ok(mut q) = access_queue().lock() {
        q.push(memory_id);
    }
}

fn last_access_flush() -> &'static Mutex<std::time::Instant> {
    static LAST: OnceLock<Mutex<std::time::Instant>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(std::time::Instant::now() - ACCESS_FLUSH_INTERVAL))
}

fn flush_access_queue(conn: &Connection) {
    let due = {
        let mut last = match last_access_flush().lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if last.elapsed() < ACCESS_FLUSH_INTERVAL {
            return;
        }
        *last = std::time::Instant::now();
        true
    };
    if !due {
        return;
    }

    let drained: Vec<String> = match access_queue().lock() {
        Ok(mut q) => q.drain(..).collect(),
        Err(_) => return,
    };
    if drained.is_empty() {
        return;
    }

    // Deduplicate while preserving uniqueness; we trade a small amount of
    // counter precision for one round-trip instead of N.
    let mut unique: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(drained.len());
    unique.extend(drained);
    let ids: Vec<String> = unique.into_iter().collect();
    if ids.is_empty() {
        return;
    }

    let placeholders: Vec<String> = (1..=ids.len()).map(|i| format!("?{}", i + 1)).collect();
    let sql = format!(
        "UPDATE memories \
         SET access_count = access_count + 1, last_accessed_at = ?1 \
         WHERE id IN ({})",
        placeholders.join(", ")
    );
    let now = chrono::Utc::now().to_rfc3339();
    let mut params_vec: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::with_capacity(ids.len() + 1);
    params_vec.push(Box::new(now));
    for id in &ids {
        params_vec.push(Box::new(id.clone()));
    }
    let refs: Vec<&dyn rusqlite::types::ToSql> = params_vec.iter().map(|b| &**b).collect();
    let _ = conn.execute(&sql, refs.as_slice());
}

pub(super) fn set_embed_db_path(path: &Path) {
    let _ = EMBED_DB_PATH.set(path.to_path_buf());
}

pub(super) fn embed_db_path() -> Option<&'static Path> {
    EMBED_DB_PATH.get().map(|path| path.as_path())
}

pub(super) fn set_embed_ann_index(ann: Option<Arc<AnnIndex>>) {
    let slot = EMBED_ANN_INDEX.get_or_init(|| RwLock::new(None));
    if let Ok(mut guard) = slot.write() {
        *guard = ann.as_ref().map(Arc::downgrade);
    }
}

fn embed_ann_index() -> Option<Arc<AnnIndex>> {
    EMBED_ANN_INDEX
        .get()
        .and_then(|slot| slot.read().ok().and_then(|guard| guard.as_ref()?.upgrade()))
}

pub(super) fn queue_embedding_job(id: &str, content: &str, embed_text: &str) {
    if let Ok(mut queue) = embed_queue().lock() {
        queue.push(EmbedJob {
            id: id.to_string(),
            content: content.to_string(),
            embed_text: embed_text.to_string(),
        });
    }
    ensure_embed_worker();
}

static STARTUP_BACKFILL_QUEUED: OnceLock<()> = OnceLock::new();

/// Queue the whole corpus for background embedding after a model swap,
/// once per process. `open_at` runs several times per process (main
/// handle, watcher, HTTP workers) and each would otherwise re-queue the
/// same still-NULL rows while the worker is busy on the first copy.
pub(super) fn queue_startup_backfill(jobs: Vec<(String, String, String)>) -> bool {
    let mut queued = false;
    STARTUP_BACKFILL_QUEUED.get_or_init(|| {
        queue_embedding_jobs(jobs);
        queued = true;
    });
    queued
}

/// Queue many memories for background embedding in one lock acquisition.
/// Each job is `(id, content, embed_text)`.
fn queue_embedding_jobs(jobs: Vec<(String, String, String)>) {
    if jobs.is_empty() {
        return;
    }
    if let Ok(mut queue) = embed_queue().lock() {
        queue.extend(jobs.into_iter().map(|(id, content, embed_text)| EmbedJob {
            id,
            content,
            embed_text,
        }));
    }
    ensure_embed_worker();
}

/// The vector of a query, from the cache when it was asked before. `Err`
/// when the embedding model is unavailable: the search goes on by words.
pub(super) fn cached_embed_text(text: &str) -> Result<Vec<f32>, String> {
    if let Ok(cache) = embed_cache().lock() {
        if let Some(embedding) = cache.get(text) {
            return Ok(embedding.clone());
        }
    }

    if let Some(embedding) = read_disk_query_cache(text) {
        if let Ok(mut cache) = embed_cache().lock() {
            cache.insert(text.to_string(), embedding.clone());
        }
        return Ok(embedding);
    }

    let embedding = crate::embedding::embed_query(text)?;
    if let Ok(mut cache) = embed_cache().lock() {
        cache.insert(text.to_string(), embedding.clone());
    }
    write_disk_query_cache(text, &embedding);
    Ok(embedding)
}

/// Disk cache key. Salted with the active model label: a cached query
/// vector from another encoder has the wrong geometry (and possibly the
/// same length), so it must never be served after a model swap.
fn query_cache_key(text: &str) -> String {
    content_hash(&format!("{}\u{0}{}", crate::embedding::model_label(), text))
}

fn query_cache_path() -> Option<PathBuf> {
    let db_path = EMBED_DB_PATH.get()?;
    let mut path = db_path.clone();
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| format!("{}.query_cache.sqlite", name))
        .unwrap_or_else(|| "memorypilot.query_cache.sqlite".to_string());
    path.set_file_name(file_name);
    Some(path)
}

fn open_query_cache() -> Option<Connection> {
    let path = query_cache_path()?;
    let conn = Connection::open(&path).ok()?;
    let _ = conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         CREATE TABLE IF NOT EXISTS query_cache (
             text_hash TEXT PRIMARY KEY,
             embedding BLOB NOT NULL,
             last_used INTEGER NOT NULL
         );",
    );
    Some(conn)
}

fn read_disk_query_cache(text: &str) -> Option<Vec<f32>> {
    let conn = open_query_cache()?;
    let key = query_cache_key(text);
    let blob: Vec<u8> = conn
        .query_row(
            "SELECT embedding FROM query_cache WHERE text_hash = ?1",
            params![&key],
            |row| row.get(0),
        )
        .ok()?;
    let now = chrono::Utc::now().timestamp();
    let _ = conn.execute(
        "UPDATE query_cache SET last_used = ?1 WHERE text_hash = ?2",
        params![now, &key],
    );
    let vector = crate::embedding::blob_to_vec(&blob);
    if vector.is_empty() {
        None
    } else {
        Some(vector)
    }
}

fn write_disk_query_cache(text: &str, embedding: &[f32]) {
    let Some(conn) = open_query_cache() else {
        return;
    };
    let key = query_cache_key(text);
    let blob = crate::embedding::vec_to_blob(embedding);
    let now = chrono::Utc::now().timestamp();
    let _ = conn.execute(
        "INSERT OR REPLACE INTO query_cache (text_hash, embedding, last_used) VALUES (?1, ?2, ?3)",
        params![&key, blob, now],
    );

    // Soft trim: when the cache grows past the cap, drop the LRU half in one shot.
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM query_cache", [], |row| row.get(0))
        .unwrap_or(0);
    if count as usize > DISK_CACHE_SOFT_CAP {
        let target = (DISK_CACHE_SOFT_CAP / 2) as i64;
        let _ = conn.execute(
            "DELETE FROM query_cache WHERE text_hash IN (
                 SELECT text_hash FROM query_cache ORDER BY last_used ASC LIMIT ?1
             )",
            params![target],
        );
    }
}

fn embed_queue() -> &'static Mutex<Vec<EmbedJob>> {
    EMBED_QUEUE.get_or_init(|| Mutex::new(Vec::new()))
}

fn ensure_embed_worker() {
    EMBED_WORKER_STARTED.get_or_init(|| {
        std::thread::Builder::new()
            .name("embed-worker".into())
            .spawn(embed_worker_loop)
            .ok();
    });
}

/// Jobs embedded per pool acquisition. A model-swap re-embed queues
/// thousands of memories; taking them in slices keeps the (single)
/// embedding session free every ~second so interactive `recall`
/// queries interleave instead of waiting behind the whole corpus.
const EMBED_SLICE: usize = 32;

/// Writes a computed vector only if the row still holds the text it was
/// computed from and has no vector yet. Returns the rows written (0 or 1).
fn try_store_embedding(conn: &Connection, id: &str, content: &str, blob: &[u8], hash: &str) -> Result<usize, String> {
    conn.execute(
        "UPDATE memories SET embedding = ?1, content_hash = ?2 WHERE id = ?3 AND embedding IS NULL AND content = ?4",
        params![blob, hash, id, content],
    )
    .map_err(|error| format!("Embedding write: {error}"))
}

#[cfg(test)]
pub(super) fn store_embedding(conn: &Connection, id: &str, content: &str, blob: &[u8], hash: &str) -> usize {
    try_store_embedding(conn, id, content, blob, hash).expect("embedding write")
}

fn persist_if_due(index: &AnnIndex, last: &mut std::time::Instant) {
    if index.is_ready() && index.is_dirty() && last.elapsed() >= std::time::Duration::from_secs(5) {
        *last = std::time::Instant::now();
        if let Err(error) = index.persist() {
            eprintln!("[MemoryPilot] ANN persistence: {error}");
        }
    }
}

/// Jobs taken for a batch that could not be embedded go back to the head of
/// the queue, in their order, ahead of what was queued meanwhile.
fn put_back_first(queue: &mut Vec<EmbedJob>, jobs: Vec<EmbedJob>) {
    queue.splice(0..0, jobs);
}

/// With the model unavailable, the queue is left alone for this long: its
/// memories keep their text and are embedded once the model is back.
const EMBED_RETRY: std::time::Duration = std::time::Duration::from_secs(60);

fn embed_worker_loop() {
    let mut backlog = false;
    let mut last_persist = std::time::Instant::now() - std::time::Duration::from_secs(5);
    let mut model_down_since: Option<std::time::Instant> = None;
    loop {
        // With a backlog, pause just long enough for a waiting `recall`
        // to grab the embedding session between two slices — the
        // Condvar hand-off is not fair, and re-acquiring immediately
        // would starve interactive queries for the whole backfill.
        std::thread::sleep(std::time::Duration::from_millis(if backlog { 25 } else { 100 }));

        if model_down_since.is_some_and(|since| since.elapsed() >= EMBED_RETRY) {
            model_down_since = None;
        }
        let jobs: Vec<EmbedJob> = {
            let mut queue = match embed_queue().lock() {
                Ok(queue) => queue,
                Err(_) => continue,
            };
            // While the model is down the jobs wait where they are.
            let take = if model_down_since.is_some() { 0 } else { queue.len().min(EMBED_SLICE) };
            let mut slice: Vec<EmbedJob> = queue.drain(..take).collect();
            backlog = !queue.is_empty();
            // Same memory queued twice (double open, rapid edits): keep
            // the most recent content only.
            let mut seen = std::collections::HashSet::with_capacity(slice.len());
            slice.reverse();
            slice.retain(|job| seen.insert(job.id.clone()));
            slice.reverse();
            slice
        };

        // Even with no embed jobs we still want to drain the access
        // queue periodically so search counters do not grow stale.
        let db_path = match EMBED_DB_PATH.get() {
            Some(path) => path.clone(),
            None => {
                std::thread::sleep(std::time::Duration::from_millis(500));
                continue;
            }
        };

        let conn = match Connection::open(&db_path) {
            Ok(conn) => conn,
            Err(_) => {
                std::thread::sleep(std::time::Duration::from_millis(500));
                continue;
            }
        };
        let _ = conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;");

        flush_access_queue(&conn);

        if jobs.is_empty() {
            // Flush the last batch even if no more jobs arrive. A process
            // that exits sooner is covered by reconciliation on next open.
            if let Some(index) = embed_ann_index() {
                persist_if_due(&index, &mut last_persist);
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
            continue;
        }

        let texts: Vec<&str> = jobs.iter().map(|job| job.embed_text.as_str()).collect();
        let embeddings = match crate::embedding::embed_batch(&texts) {
            Ok(embeddings) => embeddings,
            Err(_) => {
                if let Ok(mut queue) = embed_queue().lock() {
                    put_back_first(&mut queue, jobs);
                }
                model_down_since = Some(std::time::Instant::now());
                backlog = false;
                continue;
            }
        };

        let ann = embed_ann_index();
        for (job, embedding) in jobs.iter().zip(embeddings.iter()) {
            let blob = crate::embedding::vec_to_blob(embedding);
            let hash = content_hash(&job.content);
            // Only for the text this vector was computed from: a memory
            // edited while its batch was embedding keeps NULL until the job
            // queued by that edit writes the right vector.
            let write = || try_store_embedding(&conn, &job.id, &job.content, &blob, &hash);
            let stored = match ann.as_ref() {
                Some(index) => index.add_if_written(&job.id, embedding, &blob, write),
                None => write(),
            };
            if let Err(error) = stored {
                eprintln!("[MemoryPilot] Embedding worker: {error}");
            }
        }
        if let Some(index) = ann.as_ref() {
            persist_if_due(index, &mut last_persist);
        }
    }
}

impl EmbedCache {
    fn new() -> Self {
        Self {
            entries: Vec::with_capacity(EMBED_CACHE_SIZE),
        }
    }

    fn get(&self, text: &str) -> Option<&Vec<f32>> {
        self.entries
            .iter()
            .find(|(key, _)| key == text)
            .map(|(_, value)| value)
    }

    fn insert(&mut self, text: String, embedding: Vec<f32>) {
        if let Some(position) = self.entries.iter().position(|(key, _)| key == &text) {
            self.entries.remove(position);
        }
        if self.entries.len() >= EMBED_CACHE_SIZE {
            self.entries.remove(0);
        }
        self.entries.push((text, embedding));
    }
}

fn embed_cache() -> &'static Mutex<EmbedCache> {
    EMBED_CACHE.get_or_init(|| Mutex::new(EmbedCache::new()))
}

#[cfg(test)]
mod requeue_tests {
    use super::{put_back_first, EmbedJob};

    #[test]
    fn ann_idle_flush_persists_the_tail_and_deletions() {
        use std::time::{Duration, Instant};

        let folder = std::env::temp_dir().join(format!("ann-idle-{}", uuid::Uuid::new_v4()));
        let path = folder.join("test.usearch");
        let open = || super::AnnIndex::open_with_dim(Some(path.clone()), 4).unwrap();
        let index = open();
        let mut last = Instant::now() - Duration::from_secs(5);
        index.add("first", &[1.0, 0.0, 0.0, 0.0]).unwrap();
        super::persist_if_due(&index, &mut last);
        index.add("second", &[0.0, 1.0, 0.0, 0.0]).unwrap();
        super::persist_if_due(&index, &mut last);
        assert_eq!(open().len(), 1);
        last -= Duration::from_secs(5);
        super::persist_if_due(&index, &mut last);
        assert_eq!(open().len(), 2);
        index.remove("first").unwrap();
        last -= Duration::from_secs(5);
        super::persist_if_due(&index, &mut last);
        assert_eq!(open().len(), 1);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn ann_telemetry_counts_the_vector_ann_source() {
        // The telemetry sink is process-global. Use a fresh test process
        // with a private log and a synthetic query, without loading a model.
        const CHILD: &str = "MEMORYPILOT_TEST_ANN_TELEMETRY_DIR";
        if let Some(dir) = std::env::var_os(CHILD) {
            let db = crate::db::Database::open_at(&std::path::PathBuf::from(dir).join("test.db")).unwrap();
            let query = "synthetic vector candidate";
            let mut vector = vec![0.0; crate::embedding::vector_dim()];
            vector[0] = 1.0;
            super::embed_cache().lock().unwrap().insert(query.into(), vector.clone());
            db.conn.execute(
                "INSERT INTO memories (id,content,embedding,created_at,updated_at)
                 VALUES ('candidate',?1,?2,'2025-01-01','2025-01-01')",
                rusqlite::params![query, crate::embedding::vec_to_blob(&vector)],
            ).unwrap();
            db.ann_index().unwrap().add("candidate", &vector).unwrap();
            let hits = db.search(query, 1, None, None, None, None).unwrap();
            assert!(hits[0].sources.iter().any(|source| source == "vector_ann"));
            return;
        }
        let dir = std::env::temp_dir().join(format!("ann-trace-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let log = dir.join("trace.jsonl");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(std::thread::current().name().unwrap())
            .env(CHILD, &dir)
            .env("MEMORYPILOT_TELEMETRY", &log)
            .status().unwrap();
        assert!(status.success());
        let trace: serde_json::Value = serde_json::from_slice(&std::fs::read(&log).unwrap()).unwrap();
        assert_eq!(trace["trace"]["candidates_ann"], 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn job(id: &str) -> EmbedJob {
        EmbedJob { id: id.to_string(), content: id.to_string(), embed_text: id.to_string() }
    }

    #[test]
    fn a_batch_that_could_not_be_embedded_keeps_its_place_and_order() {
        let mut queue = vec![job("later-1"), job("later-2")];
        put_back_first(&mut queue, vec![job("first"), job("second"), job("third")]);
        let order: Vec<&str> = queue.iter().map(|job| job.id.as_str()).collect();
        assert_eq!(order, ["first", "second", "third", "later-1", "later-2"]);
    }
}
