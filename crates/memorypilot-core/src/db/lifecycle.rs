//! Opening the database: connections, startup embedding sync and backfill, ANN warm-up.

use super::*;

impl Database {
    pub fn open() -> Result<Self, String> {
        let path = crate::layout::memory_db().ok_or("Cannot find home directory")?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("Cannot create dir: {}", e))?;
        }
        Self::open_at(&path)
    }

    pub fn open_at(path: &Path) -> Result<Self, String> {
        let conn = Connection::open(path).map_err(|e| format!("SQLite open: {}", e))?;
        migrations::refuse_newer_schema(&conn)?;
        schema::configure_connection(&conn)?;
        set_embed_db_path(path);

        let read_pool = schema::open_read_pool(path, READ_POOL_SIZE)?;

        let ann = Self::open_ann_index(path);
        if embed_db_path() == Some(path) {
            set_embed_ann_index(ann.clone());
        }

        let ann_warm_complete = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let db = Self {
            conn,
            read_pool,
            ann: ann.clone(),
            ann_warm_complete: ann_warm_complete.clone(),
        };
        db.init_schema()?;
        db.upgrade_schema()?;
        db.apply_migrations()?;
        db.normalize_project_identities()?;
        // If the user just swapped the embedding model (or upgraded
        // from an older default), the stored vectors no longer share
        // the active model's geometry. Wipe them so the backfill pass
        // below re-embeds everything with the new model. Cheap one-shot
        // SQL — no scan happens once everything is up to date.
        db.sync_embedding_model()?;
        db.backfill_missing_at_startup()?;
        let _ = db.migrate_fts_to_stemmed();
        if let Err(error) = db.migrate_credential_masking() {
            eprintln!("[MemoryPilot] Credential masking migration: {}", error);
        }
        if let Some(index) = ann.filter(|index| !index.is_ready()) {
            let empty: bool = db.conn.query_row("SELECT NOT EXISTS(SELECT 1 FROM memories)", [], |row| row.get(0))
                .map_err(|error| format!("ANN startup probe: {error}"))?;
            if empty {
                let _guard = WarmupGuard { flag: ann_warm_complete };
                if let Err(error) = Self::warm_ann_index(&db.conn, &index) {
                    eprintln!("[MemoryPilot] ANN warm-up: {error}");
                }
            } else {
                Self::spawn_ann_warmup(index, path.to_path_buf(), ann_warm_complete);
            }
        } else {
            ann_warm_complete.store(true, std::sync::atomic::Ordering::Release);
        }
        Ok(db)
    }

    /// Opens the database at `path`, applies this version's schema
    /// upgrades and counts the memories, without loading a model or the
    /// ANN index. The updater runs it with the new binary on a copy of the
    /// user's database before switching binaries (`--self-test`).
    pub fn check_schema_at(path: &Path) -> Result<usize, String> {
        let db = Self::open_maintenance(path)?;
        db.init_schema()?;
        db.upgrade_schema()?;
        db.apply_migrations()?;
        db.normalize_project_identities()?;
        db.migrate_fts_to_stemmed()?;
        let count: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))
            .map_err(|error| format!("count memories: {}", error))?;
        usize::try_from(count).map_err(|_| format!("invalid memory count {}", count))
    }

    /// A second handle on the same database for background maintenance
    /// (episodic rollup). One writer connection, one reader, no ANN
    /// index, none of the startup work `open_at` does — cheap enough to
    /// open per job on a thread and drop when the job is done.
    pub(crate) fn open_maintenance(path: &Path) -> Result<Self, String> {
        let conn = Connection::open(path).map_err(|e| format!("SQLite open: {}", e))?;
        migrations::refuse_newer_schema(&conn)?;
        schema::configure_connection(&conn)?;
        let read_pool = schema::open_read_pool(path, 1)?;
        Ok(Self {
            conn,
            read_pool,
            ann: None,
            ann_warm_complete: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        })
    }

    /// Reconcile the stored embedding fingerprint with the active model.
    ///
    /// The database remembers which encoder produced its vectors
    /// (`config.embedding_model`). When the active model differs — or
    /// the fingerprint is missing on a database that already holds
    /// vectors, i.e. an upgrade from a pre-fingerprint release — every
    /// embedding is set to NULL and the ANN index is emptied, then the
    /// fingerprint is rewritten. Blob length alone cannot do this job:
    /// multilingual-e5-base and jina-nano are both 768-dim.
    pub(super) fn sync_embedding_model(&self) -> Result<usize, String> {
        let active = crate::embedding::model_label();
        use rusqlite::OptionalExtension;
        let stored: Option<String> = self.conn.query_row(
            "SELECT value FROM config WHERE key=?1", params![EMBEDDING_MODEL_KEY], |row| row.get(0),
        ).optional().map_err(|error| format!("Embedding model read: {error}"))?;
        let mut invalidated = self.invalidate_stale_embeddings()?;
        if stored.as_deref() == Some(active) {
            return Ok(invalidated);
        }
        let with_vectors = self
            .conn
            .execute(
                "UPDATE memories SET embedding = NULL WHERE embedding IS NOT NULL",
                [],
            )
            .map_err(|error| format!("Embedding model swap invalidate: {}", error))?;
        // Episode vectors come from the same encoder: rebuild them with the new one.
        self.conn.execute("DELETE FROM episodes", [])
            .map_err(|error| format!("Embedding model episodes: {error}"))?;
        if with_vectors > 0 {
            invalidated += with_vectors;
            if let Some(ann) = self.ann.as_ref() {
                ann.clear()?;
            }
            eprintln!(
                "[MemoryPilot] Embedding model changed ({} → {}): {} vectors dropped and queued for re-embedding.",
                stored.as_deref().unwrap_or("unknown"),
                active,
                with_vectors
            );
        }
        self.set_config(EMBEDDING_MODEL_KEY, active)?;
        Ok(invalidated)
    }

    /// Embed every memory that lacks a vector. A handful is done inline
    /// so a fresh install returns fully searchable; a whole corpus (model
    /// swap, upgrade) goes to the background embed worker so `open_at`
    /// — and therefore the MCP handshake — returns at once. BM25 keeps
    /// answering while vectors stream back in.
    pub(super) fn backfill_missing_at_startup(&self) -> Result<(), String> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, content, kind, project, created_at FROM memories WHERE embedding IS NULL")
            .map_err(|error| format!("Startup backfill prepare: {error}"))?;
        let missing = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let content: String = row.get(1)?;
            let kind: String = row.get(2)?;
            let project: Option<String> = row.get(3)?;
            let created_at: String = row.get(4)?;
            let embed_text =
                Self::embedding_input(&kind, project.as_deref(), &created_at, &content);
            Ok((id, content, embed_text))
        }).map_err(|error| format!("Startup backfill query: {error}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("Startup backfill row: {error}"))?;
        drop(stmt);
        if missing.is_empty() {
            return Ok(());
        }
        if missing.len() <= SYNC_BACKFILL_MAX {
            // Opening a database never waits for a download: a model that
            // is not on disk, or that fails, leaves these memories to the
            // background worker, which tries again.
            if !crate::embedding::is_cached() {
                queue_startup_backfill(missing);
            } else if let Err(error) = self.backfill_embeddings() {
                eprintln!("[MemoryPilot] Startup backfill: {error}");
                queue_startup_backfill(missing);
            }
            return Ok(());
        }
        let count = missing.len();
        if queue_startup_backfill(missing) {
            eprintln!(
                "[MemoryPilot] Re-embedding {} memories in the background with {} — vector recall ramps up over the next minutes, BM25 serves meanwhile.",
                count,
                crate::embedding::model_label()
            );
        }
        Ok(())
    }

    /// Set `embedding = NULL` on every row whose blob length doesn't
    /// match the active model's expected length. Keeps the row, just
    /// queues a re-embed.
    pub(super) fn invalidate_stale_embeddings(&self) -> Result<usize, String> {
        let expected = crate::embedding::quantized_blob_len() as i64;
        let invalidated = self
            .conn
            .execute(
                "UPDATE memories
                    SET embedding = NULL
                  WHERE embedding IS NOT NULL
                    AND length(embedding) <> ?1",
                params![expected],
            )
            .map_err(|error| format!("Stale embedding invalidate: {}", error))?;
        if invalidated > 0 {
            if let Some(index) = self.ann.as_ref() {
                index.invalidate();
            }
            eprintln!(
                "[MemoryPilot] Invalidated {} embeddings produced by a different model — they will be re-embedded with the active model.",
                invalidated
            );
        }
        Ok(invalidated)
    }

    /// Open the database **and block until the ANN index is fully
    /// hydrated in RAM**. The non-warm `open_at` returns immediately
    /// and lets the SQL fallback serve the first few searches while
    /// the ANN thread catches up — fine for an interactive process,
    /// but disastrous for two specific scenarios:
    ///
    /// - benchmarks, where intermittent ANN hydration causes scoring
    ///   to flicker between the ANN-pruned path and the full SQL scan
    ///   (the source of the ±10pp variance on `--benchmark-fr`),
    /// - cold-start sensitive workloads where the first 5 queries
    ///   per process were paying the warm-up tail (p99 ~6 s in the
    ///   concurrency bench).
    ///
    /// `open_at_warm` pays the warm-up upfront. Returns the same
    /// `Database` handle as `open_at` once the index is ready.
    pub fn open_at_warm(path: &Path) -> Result<Self, String> {
        let db = Self::open_at(path)?;
        if !db.wait_for_ann_warm(std::time::Duration::from_secs(120)) {
            return Err("ANN warm-up failed or timed out".to_string());
        }
        Ok(db)
    }

    /// Block until the detached ANN warm-up thread reports completion
    /// (or `timeout` elapses). Cheap polling — we only spin every 25 ms
    /// because the warm-up pass is bottlenecked on SQLite I/O, not on
    /// the polling loop. Returns `true` if the warm-up finished within
    /// the budget, `false` on timeout or incomplete reconciliation.
    pub fn wait_for_ann_warm(&self, timeout: std::time::Duration) -> bool {
        let started = std::time::Instant::now();
        while !self.ann_warm_complete.load(std::sync::atomic::Ordering::Acquire) {
            if started.elapsed() >= timeout {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        self.ann.as_ref().is_none_or(|index| index.is_ready())
    }

    /// One-shot migration that rewrites every memory's FTS5 entry to
    /// include the Snowball-stemmed projection of its content. Idempotent:
    /// guarded by a `fts_stem_version=1` row in the `config` table.
    pub(super) fn migrate_fts_to_stemmed(&self) -> Result<(), String> {
        let current: String = self
            .conn
            .query_row(
                "SELECT value FROM config WHERE key='fts_stem_version'",
                [],
                |row| row.get(0),
            )
            .unwrap_or_default();
        if current == "1" {
            return Ok(());
        }

        let mut stmt = self
            .conn
            .prepare("SELECT m.rowid, m.content, m.tags, m.kind, COALESCE(m.project, '') FROM memories m")
            .map_err(|error| format!("FTS stem migration prepare: {}", error))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .map_err(|error| format!("FTS stem migration query: {}", error))?;

        let entries: Vec<(i64, String, String, String, String)> = rows
            .filter_map(|row| row.ok())
            .collect();
        drop(stmt);

        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|error| format!("FTS stem migration tx: {}", error))?;
        for (rowid, content, tags_json, kind, project) in entries {
            let fts_content = Self::fts_index_content(&content);
            tx.execute("DELETE FROM memories_fts WHERE rowid=?1", params![rowid])
                .ok();
            tx.execute(
                "INSERT INTO memories_fts (rowid,content,tags,kind,project) VALUES (?1,?2,?3,?4,?5)",
                params![rowid, fts_content, tags_json, kind, project],
            )
            .ok();
        }
        tx.execute(
            "INSERT OR REPLACE INTO config (key,value) VALUES ('fts_stem_version','1')",
            [],
        )
        .map_err(|error| format!("FTS stem migration version: {}", error))?;
        tx.commit()
            .map_err(|error| format!("FTS stem migration commit: {}", error))?;
        Ok(())
    }

    /// Hydrate the ANN index in a detached worker so `open_at` does not pay the
    /// upfront I/O cost. Until warm-up finishes, searches transparently fall
    /// back to the deterministic SQL scan path. The `complete` flag is set
    /// once the worker exits so [`Database::wait_for_ann_warm`] can block on
    /// it for benchmarks and cold-start-sensitive workloads.
    pub(super) fn spawn_ann_warmup(
        index: Arc<crate::ann::AnnIndex>,
        db_path: PathBuf,
        complete: Arc<std::sync::atomic::AtomicBool>,
    ) {
        let guard = WarmupGuard { flag: complete };
        if let Err(error) = std::thread::Builder::new()
            .name("memorypilot-ann-warmup".into())
            .spawn(move || {
                let _guard = guard;
                let warm = Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .map_err(|error| format!("ANN open: {error}"))
                    .and_then(|conn| Self::warm_ann_index(&conn, &index));
                if let Err(error) = warm {
                    eprintln!("[MemoryPilot] ANN warm-up: {error}");
                }
            })
        {
            eprintln!("[MemoryPilot] ANN worker: {error}");
        }
    }

    pub(super) fn open_ann_index(path: &Path) -> Option<Arc<crate::ann::AnnIndex>> {
        let mut ann_path = path.to_path_buf();
        let file_name = ann_path
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| format!("{}.ann.usearch", name))
            .unwrap_or_else(|| "memorypilot.ann.usearch".to_string());
        ann_path.set_file_name(file_name);
        // One index per database file in this process: the HTTP workers each
        // open the database, and all of them must see the vectors the
        // embedding worker adds and the ones a delete removes.
        static OPEN_INDEXES: OnceLock<Mutex<std::collections::HashMap<PathBuf, std::sync::Weak<crate::ann::AnnIndex>>>> = OnceLock::new();
        let mut open_indexes = OPEN_INDEXES.get_or_init(Default::default).lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(shared) = open_indexes.get(&ann_path).and_then(std::sync::Weak::upgrade) {
            return Some(shared);
        }
        match crate::ann::AnnIndex::open(Some(ann_path.clone())) {
            Ok(index) => {
                // A snapshot can lag behind SQLite even when it is non-empty
                // and its number of keys is exactly right.
                index.invalidate();
                let index = Arc::new(index);
                open_indexes.retain(|_, known| known.strong_count() > 0);
                open_indexes.insert(ann_path, Arc::downgrade(&index));
                Some(index)
            }
            Err(error) => {
                eprintln!("[MemoryPilot] ANN index disabled: {}", error);
                None
            }
        }
    }

    fn warm_ann_index(conn: &Connection, ann: &crate::ann::AnnIndex) -> Result<(), String> {
        let mut stmt = conn
            .prepare("SELECT id, embedding FROM memories WHERE embedding IS NOT NULL")
            .map_err(|error| format!("ANN warm prepare: {}", error))?;
        let rows = stmt
            .query_map([], |row| {
                let id: String = row.get(0)?;
                let blob: Vec<u8> = row.get(1)?;
                Ok((id, blob))
            })
            .map_err(|error| format!("ANN warm query: {}", error))?;
        ann.reconcile(rows)?;
        if ann.is_dirty() {
            ann.persist()?;
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub fn ann_index(&self) -> Option<Arc<crate::ann::AnnIndex>> {
        self.ann.clone()
    }

    /// Build the text we feed into the FTS5 `content` column.
    ///
    /// We append a Snowball-stemmed projection of the raw content so that
    /// inflected matches survive BM25 (e.g. French "messages" vs query
    /// "message", or English "running" vs query "run"). The raw content
    /// is preserved verbatim, so exact-phrase, NEAR, and BM25 statistics
    /// on the original text continue to work unchanged. The stemmed
    /// fragment is delimited by an ASCII NUL so it is unlikely to be
    /// matched by any user query phrase.
    pub(super) fn fts_index_content(content: &str) -> String {
        let stem = crate::stemming::stem_text(content);
        if stem.is_empty() {
            content.to_string()
        } else {
            format!("{} {}", content, stem)
        }
    }

    pub(super) fn read_conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        for pooled in &self.read_pool {
            if let Ok(guard) = pooled.try_lock() {
                return guard;
            }
        }
        // All busy — wait on first available, handling poison
        for pooled in &self.read_pool {
            if let Ok(guard) = pooled.lock() {
                return guard;
            }
        }
        // Last resort: clear poison on pool[0]
        self.read_pool[0].clear_poison();
        self.read_pool[0].lock().expect("read pool irrecoverable")
    }
}
