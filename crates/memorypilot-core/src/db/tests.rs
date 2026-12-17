use super::{Database, MemoryScope, RecallMode};
use rusqlite::params;
use std::path::PathBuf;
use uuid::Uuid;

/// A database in a folder of its own: the store writes files next to it
/// (ANN index, query cache, reveal log) that were left in the temp folder.
fn temp_db_path(test_name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("memory-pilot-{test_name}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("test folder");
    dir.join(format!("memory-pilot-{test_name}.db"))
}

/// Removes the test's folder, every file the store wrote included.
fn cleanup_db_files(path: &std::path::Path) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Regression: auto-compaction used to hold `LAST_COMPACT` across
/// `run_gc` / `compact_to_capsules`, whose merged rows go through
/// `add_memory` → `maybe_auto_compact` → the same `Mutex`. With a
/// corpus over `AUTO_COMPACT_THRESHOLD` the server froze on its first
/// write. The test drives exactly that path and fails if the write
/// does not come back within a generous bound.
#[test]
fn auto_compaction_reenters_add_memory_without_deadlock() {
    let path = temp_db_path("compaction-reentrancy");
    {
        let db = Database::open_at(&path).expect("db");
        let stale = (chrono::Utc::now() - chrono::Duration::days(40)).to_rfc3339();
        for index in 0..crate::gc::AUTO_COMPACT_THRESHOLD {
            let content = format!("Old low-value note number {index} about the ingestion worker.");
            db.conn
                .execute(
                    "INSERT INTO memories (id,content,kind,project,tags,source,importance,expires_at,metadata,embedding,content_hash,created_at,updated_at,access_count)
                     VALUES (?1,?2,'note','memorypilot','[]','test',1,NULL,NULL,NULL,?3,?4,?4,0)",
                    params![Uuid::new_v4().to_string(), &content, super::content_hash(&content), &stale],
                )
                .expect("seed memory");
        }
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            super::compaction::arm_compaction_for_tests();
            let outcome = db.add_memory(&crate::db::NewMemory { content: "Fresh decision that trips auto-compaction.", kind: "decision", project: Some("memorypilot"), tags: &[], source: "test", importance: 4, expires_at: None, metadata: None, scope: &MemoryScope::default() });
            // Both GC merges (`gc_compressor`) and capsule compaction
            // (`auto_capsule`) write their rows through `add_memory`.
            let reentrant_writes: i64 = db
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM memories WHERE source IN ('auto_capsule', 'gc_compressor')",
                    [],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            let _ = done_tx.send((outcome.map(|_| ()), reentrant_writes));
        });

        let (outcome, reentrant_writes) = done_rx
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("add_memory deadlocked inside auto-compaction");
        outcome.expect("add_memory");
        assert!(
            reentrant_writes > 0,
            "compaction path was not exercised: no GC merge or capsule written"
        );
    }
    cleanup_db_files(&path);
}

#[test]
fn episodic_rollup_search_and_drilldown() {
    let path = temp_db_path("episodic-rollup");
    {
        let db = Database::open_at(&path).expect("db");
        let empty_tags: Vec<String> = Vec::new();
        let contents = [
            "Decided to use Tokio for the async runtime in the ingestion worker.",
            "Switched the embedding model to BGE-M3 for better multilingual recall.",
            "Fixed a deadlock between two tokio mutexes in the rollup path.",
            "Benchmarked French retrieval: R@5 improved after the model swap.",
        ];
        for content in contents {
            db.add_memory(&crate::db::NewMemory { content, kind: "decision", project: Some("MemoryPilot"), tags: &empty_tags, source: "test", importance: 4, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("add memory");
        }

        let report = db.roll_up_episodes().expect("rollup");
        assert!(
            report.interval_created >= 1,
            "expected at least one interval episode, got {:?}",
            report
        );
        assert!(db.episode_count() >= 1, "episodes table should be populated");

        let hits = db
            .search_episodes("tokio async runtime deadlock", 5, Some("MemoryPilot"))
            .expect("search episodes");
        assert!(!hits.is_empty(), "episodic search should return a hit");

        let top = &hits[0].episode;
        let memories = db.episode_memories(&top.id).expect("drill down");
        assert!(
            !memories.is_empty(),
            "drill-down should resolve raw memories"
        );

        // Idempotent: a second rollup creates nothing new.
        let second = db.roll_up_episodes().expect("rollup again");
        assert_eq!(
            second.interval_created, 0,
            "rollup must be idempotent on unchanged data"
        );
    }
    cleanup_db_files(&path);
}

#[test]
fn episode_floor_drops_off_topic_queries_and_keeps_relevant_ones() {
    let path = temp_db_path("episode-floor");
    {
        let db = Database::open_at(&path).expect("db");
        let empty_tags: Vec<String> = Vec::new();
        for content in [
            "Decided to use Tokio for the async runtime in the ingestion worker.",
            "Fixed a deadlock between two tokio mutexes in the rollup path.",
            "Switched the embedding model to BGE-M3 for better multilingual recall.",
        ] {
            db.add_memory(&crate::db::NewMemory { content, kind: "decision", project: Some("MemoryPilot"), tags: &empty_tags, source: "test", importance: 4, expires_at: None, metadata: None, scope: &MemoryScope::default() })
                .expect("add memory");
        }
        db.roll_up_episodes().expect("rollup");
        assert_eq!(db.episode_absolute_floor(), super::DEFAULT_EPISODE_ABSOLUTE_FLOOR);

        let relevant = db
            .resonant_episode_hits("tokio async runtime deadlock", 3, Some("MemoryPilot"))
            .expect("relevant query");
        assert!(!relevant.is_empty(), "a relevant query keeps its episodes");

        let off_topic = db
            .resonant_episode_hits("recette de tarte aux pommes", 3, Some("MemoryPilot"))
            .expect("off-topic query");
        assert!(
            off_topic.is_empty(),
            "an off-topic query returns no episode, got scores {:?}",
            off_topic.iter().map(|hit| hit.score).collect::<Vec<_>>()
        );

        // The floor comes from the config; an invalid value falls back.
        db.set_config(super::EPISODE_ABSOLUTE_FLOOR_KEY, "0").expect("set floor");
        assert!(!db
            .resonant_episode_hits("recette de tarte aux pommes", 3, Some("MemoryPilot"))
            .expect("floor 0")
            .is_empty());
        db.set_config(super::EPISODE_ABSOLUTE_FLOOR_KEY, "beaucoup").expect("set floor");
        assert_eq!(db.episode_absolute_floor(), super::DEFAULT_EPISODE_ABSOLUTE_FLOOR);
    }
    cleanup_db_files(&path);
}

#[test]
fn normalize_project_identity_merges_case_variants() {
    let path = temp_db_path("normalize-project-identity");
    {
        let db = Database::open_at(&path).expect("db");
        let now = chrono::Utc::now().to_rfc3339();

        db.conn
            .execute(
                "INSERT INTO projects (name, path, created_at) VALUES (?1, '', ?2)",
                params!["Planify", &now],
            )
            .expect("insert project");
        db.conn
            .execute(
                "INSERT INTO memories (id, content, kind, project, tags, source, importance, created_at, updated_at, access_count)
                 VALUES (?1, ?2, 'fact', 'Planify', '[]', 'test', 3, ?3, ?3, 0)",
                params![Uuid::new_v4().to_string(), "Uppercase project", &now],
            )
            .expect("insert memory");
        db.conn
            .execute(
                "INSERT INTO memories_fts (rowid, content, tags, kind, project)
                 SELECT rowid, content, tags, kind, project FROM memories WHERE project = 'Planify'",
                [],
            )
            .expect("insert fts");

        db.normalize_project_identities().expect("normalize");

        let projects = db.list_projects().expect("list projects");
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].name, "planify");

        let count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM memories WHERE project = 'planify'",
                [],
                |row| row.get(0),
            )
            .expect("count memories");
        assert_eq!(count, 1);
    }
    cleanup_db_files(&path);
}

#[test]
fn a_project_registered_on_the_home_folder_does_not_swallow_the_others() {
    let path = temp_db_path("home-project");
    {
        let db = Database::open_at(&path).expect("db");
        let home = dirs::home_dir().expect("home").to_string_lossy().to_string();
        db.conn
            .execute(
                "INSERT INTO projects (name, path, created_at) VALUES ('antoinepinelli', ?1, '2026-01-01T00:00:00Z')",
                params![home],
            )
            .expect("home project");
        let crate_dir = env!("CARGO_MANIFEST_DIR");
        assert_eq!(db.detect_project(crate_dir).expect("detect").as_deref(), Some("memorypilot-core"));
        assert_eq!(db.detect_project(&home).expect("detect home"), None);
    }
    cleanup_db_files(&path);
}

#[test]
fn detect_project_prefers_the_name_its_memories_already_use() {
    let path = temp_db_path("known-name");
    let project_root = std::env::temp_dir().join(Uuid::new_v4().to_string()).join("MemoryPilot");
    std::fs::create_dir_all(&project_root).expect("mkdir");
    std::fs::write(project_root.join("Cargo.toml"), "[package]\nname = \"memory-pilot\"\n").expect("write cargo");
    let root = project_root.to_string_lossy().to_string();
    {
        let db = Database::open_at(&path).expect("db");
        assert_eq!(db.detect_project(&root).expect("detect").as_deref(), Some("memory-pilot"));
        let tags: Vec<String> = Vec::new();
        db.add_memory(&crate::db::NewMemory { content: "Vault design note", kind: "fact", project: Some("MemoryPilot"), tags: &tags, source: "test", importance: 3, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("add");
        assert_eq!(db.detect_project(&root).expect("detect").as_deref(), Some("memorypilot"));
    }
    cleanup_db_files(&path);
    let _ = std::fs::remove_dir_all(project_root.parent().expect("parent"));
}

#[test]
fn detect_project_backfills_missing_path_from_root() {
    let path = temp_db_path("detect-project-root");
    let project_root = std::env::temp_dir().join(format!("planify-root-{}", Uuid::new_v4()));
    let nested_dir = project_root.join("apps").join("web");

    std::fs::create_dir_all(&nested_dir).expect("mkdir");
    std::fs::write(
        project_root.join("Cargo.toml"),
        "[package]\nname = \"planify\"\nversion = \"0.1.0\"\n",
    )
    .expect("write cargo");

    {
        let db = Database::open_at(&path).expect("db");
        let empty_tags: Vec<String> = Vec::new();
        let _ = db
            .add_memory(&crate::db::NewMemory { content: "Planify architecture note", kind: "fact", project: Some("Planify"), tags: &empty_tags, source: "test", importance: 3, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("add memory");

        let detected = db
            .detect_project(&nested_dir.to_string_lossy())
            .expect("detect");
        assert_eq!(detected.as_deref(), Some("planify"));

        let stored_path: String = db
            .conn
            .query_row(
                "SELECT path FROM projects WHERE name = 'planify'",
                [],
                |row| row.get(0),
            )
            .expect("stored path");
        assert_eq!(
            stored_path,
            Database::normalize_path(&project_root.to_string_lossy())
        );
    }
    let _ = std::fs::remove_dir_all(&project_root);
    cleanup_db_files(&path);
}

#[test]
fn secret_values_are_sealed_at_once_and_stay_sealed_after_update() {
    let path = temp_db_path("seal-on-write");
    {
        let db = Database::open_at(&path).expect("db");
        let tags: Vec<String> = Vec::new();
        let secret = "Hx9!kLm2pQ";
        let (mem, _) = db
            .add_memory(&crate::db::NewMemory { content: &format!("Compte démo : demo@example.com / password: {}", secret), kind: "credential", project: Some("demo"), tags: &tags, source: "test", importance: 3, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("add");
        assert_eq!(mem.kind, "credential");
        let sealed_flag = |memory: &super::Memory| memory.metadata.as_ref().and_then(|m| m.get("sealed")).and_then(|v| v.as_bool());
        assert_eq!(sealed_flag(&mem), Some(true), "add answers with the row as sealed");
        let stored = |db: &Database| -> String {
            db.conn
                .query_row("SELECT content FROM memories WHERE id=?1", params![mem.id], |r| r.get(0))
                .expect("row")
        };
        assert!(stored(&db).starts_with(super::vault::SEAL_PREFIX));
        assert!(!stored(&db).contains(secret));

        db.update_memory_full(&mem.id, &crate::db::MemoryEdit { tags: Some(&["compte".to_string()]), importance: Some(4), ..Default::default() })
            .expect("update");
        assert!(!stored(&db).contains(secret), "an update must not write the secret back in clear");
        assert!(!db.get_memory(&mem.id).expect("get").expect("mem").content.contains(secret), "reads stay masked");
        let reveal = |db: &Database| db.reveal_secret(&mem.id, "test", super::RevealConfirm::None).expect("reveal").1;
        assert!(reveal(&db).contains(secret));

        // Replacing the metadata keeps the ciphertext.
        db.update_memory_full(&mem.id, &crate::db::MemoryEdit { metadata: Some(&serde_json::json!({ "location": "1Password, Démo" })), ..Default::default() })
            .expect("metadata update");
        assert!(reveal(&db).contains(secret), "a metadata update must not lose the secret");
        // Editing the label (🔒 kept) keeps the secret.
        let label = format!("{}Compte démo, rotation prévue : demo@example.com / password: ••••", super::vault::SEAL_PREFIX);
        db.update_memory_full(&mem.id, &crate::db::MemoryEdit { content: Some(&label), ..Default::default() }).expect("label edit");
        assert!(reveal(&db).contains(secret));
        // Writing the masked text back without the 🔒 would replace the secret by the mask.
        let masked_back = "Compte démo : demo@example.com / password: ••••";
        assert!(db.update_memory_full(&mem.id, &crate::db::MemoryEdit { content: Some(masked_back), ..Default::default() }).is_err());
        assert!(reveal(&db).contains(secret));
        // Changing the kind alone would let reads return the value.
        assert!(db.update_memory_full(&mem.id, &crate::db::MemoryEdit { kind: Some("fact"), ..Default::default() }).is_err());
        assert!(!db.get_memory(&mem.id).expect("get").expect("mem").content.contains(secret));
    }
    cleanup_db_files(&path);
}

#[test]
fn a_sealed_label_from_an_older_mask_is_masked_again_on_read() {
    let path = temp_db_path("stale-label");
    {
        let db = Database::open_at(&path).expect("db");
        let tags: Vec<String> = Vec::new();
        let secret = "Hx9!kLm2pQ";
        let (mem, _) = db
            .add_memory(&crate::db::NewMemory { content: "Compte démo LinkedIn de test", kind: "fact", project: Some("demo"), tags: &tags, source: "test", importance: 3, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("add");
        let stale = format!("{}Compte démo LinkedIn de test : demo@example.com / {}", super::vault::SEAL_PREFIX, secret);
        db.conn
            .execute(
                "UPDATE memories SET kind='credential', content=?1, metadata='{\"sealed\":true}' WHERE id=?2",
                params![stale, mem.id],
            )
            .expect("stale label");

        let read = db.get_memory(&mem.id).expect("get").expect("mem");
        assert!(!read.content.contains(secret), "get must mask a stale sealed label");
        assert!(read.content.contains("demo@example.com"), "the rest of the label stays searchable");
        assert!(!serde_json::to_string(&read).expect("json").contains(secret));
        let found = db.search("Compte démo LinkedIn", 10, None, None, None, None).expect("search");
        assert!(found.iter().any(|hit| hit.memory.id == mem.id));
        assert!(found.iter().all(|hit| !hit.memory.content.contains(secret)), "search must mask it too");
    }
    cleanup_db_files(&path);
}

#[test]
fn recall_safe_excludes_credentials_but_full_keeps_them() {
    let path = temp_db_path("recall-safe");
    {
        let db = Database::open_at(&path).expect("db");
        let empty_tags: Vec<String> = Vec::new();

        let _ = db
            .add_memory(&crate::db::NewMemory { content: "API token is sk_live_secret", kind: "credential", project: Some("Planify"), tags: &empty_tags, source: "test", importance: 5, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("add credential");
        let _ = db
            .add_memory(&crate::db::NewMemory { content: "Planify uses SvelteKit", kind: "decision", project: Some("planify"), tags: &empty_tags, source: "test", importance: 4, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("add decision");

        let safe = db
            .recall(&crate::db::RecallRequest { project: Some("Planify"), working_dir: None, hints: Some("token"), mode: RecallMode::Safe, explain: false, compact: false, scope: &MemoryScope::default() })
            .expect("safe recall");
        let full = db
            .recall(&crate::db::RecallRequest { project: Some("Planify"), working_dir: None, hints: Some("token"), mode: RecallMode::Full, explain: false, compact: false, scope: &MemoryScope::default() })
            .expect("full recall");

        let safe_text = serde_json::to_string(&safe).expect("safe json");
        let full_text = serde_json::to_string(&full).expect("full json");
        assert!(!safe_text.contains("sk_live_secret"));
        assert!(!full_text.contains("sk_live_secret"), "full mode shows the credential, never its value");
        assert!(full_text.contains("reveal_secret"), "full mode points to the value");
    }
    cleanup_db_files(&path);
}

#[test]
fn recall_explain_includes_selection_reasons() {
    let path = temp_db_path("recall-explain");
    {
        let db = Database::open_at(&path).expect("db");
        let empty_tags: Vec<String> = Vec::new();

        let _ = db
            .add_memory(&crate::db::NewMemory { content: "Planify uses SvelteKit and Rust", kind: "decision", project: Some("Planify"), tags: &empty_tags, source: "test", importance: 5, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("add decision");

        let explained = db
            .recall(&crate::db::RecallRequest { project: Some("Planify"), working_dir: None, hints: Some("SvelteKit"), mode: RecallMode::Safe, explain: true, compact: false, scope: &MemoryScope::default() })
            .expect("explained recall");

        let explain = explained.get("explain").expect("explain block");
        assert!(explain
            .get("selected_memories")
            .and_then(|value| value.as_array())
            .map(|items| !items.is_empty())
            .unwrap_or(false));
        let rendered = serde_json::to_string(explain).expect("render explain");
        assert!(rendered.contains("selection_source"));
        assert!(rendered.contains("graph_boost"));
        assert!(rendered.contains("importance_weight"));
    }
    cleanup_db_files(&path);
}

#[test]
fn gc_preview_returns_candidates_and_hygiene() {
    let path = temp_db_path("gc-preview");
    {
        let db = Database::open_at(&path).expect("db");
        let now = (chrono::Utc::now() - chrono::Duration::days(90)).to_rfc3339();

        for idx in 0..2 {
            let id = Uuid::new_v4().to_string();
            db.conn
                .execute(
                    "INSERT INTO memories (id, content, kind, project, tags, source, importance, created_at, updated_at, access_count)
                     VALUES (?1, ?2, 'note', 'planify', '[]', 'test', 1, ?3, ?3, 0)",
                    params![id, format!("Old note {}", idx), &now],
                )
                .expect("insert gc memory");
            db.conn
                .execute(
                    "INSERT INTO memories_fts (rowid, content, tags, kind, project)
                     SELECT rowid, content, tags, kind, project FROM memories WHERE id = ?1",
                    params![id],
                )
                .expect("insert gc fts");
        }

        let report = db
            .run_gc(&crate::gc::GcConfig::default(), true)
            .expect("gc preview");
        assert!(report.preview_mode);
        assert!(!report.preview_candidates.is_empty());
        assert!(report.hygiene.never_accessed_memories >= 2);
    }
    cleanup_db_files(&path);
}

#[test]
fn graph_links_stay_within_project_scope() {
    let path = temp_db_path("graph-scope");
    {
        let db = Database::open_at(&path).expect("db");
        let empty_tags: Vec<String> = Vec::new();

        let (planify_a, _) = db
            .add_memory(&crate::db::NewMemory { content: "Planify bug in src/routes/settings.ts for SettingsPanel component", kind: "bug", project: Some("Planify"), tags: &empty_tags, source: "test", importance: 4, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("add planify a");
        let (onlyst, _) = db
            .add_memory(&crate::db::NewMemory { content: "Onlyst bug in src/routes/settings.ts for SettingsPanel component", kind: "bug", project: Some("Onlyst"), tags: &empty_tags, source: "test", importance: 4, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("add onlyst");
        let (planify_b, _) = db
            .add_memory(&crate::db::NewMemory { content: "Planify fix touches src/routes/settings.ts and SettingsPanel rendering", kind: "decision", project: Some("planify"), tags: &empty_tags, source: "test", importance: 4, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("add planify b");

        let same_project_links: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM memory_links WHERE source_id = ?1 AND target_id = ?2",
                params![&planify_a.id, &planify_b.id],
                |row| row.get(0),
            )
            .expect("same project links");
        let cross_project_links: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM memory_links WHERE source_id = ?1 AND target_id = ?2",
                params![&planify_a.id, &onlyst.id],
                |row| row.get(0),
            )
            .expect("cross project links");

        assert!(same_project_links > 0);
        assert_eq!(cross_project_links, 0);
    }
    cleanup_db_files(&path);
}

#[test]
fn recall_scope_prioritizes_same_thread_memories() {
    let path = temp_db_path("scope-recall");
    {
        let db = Database::open_at(&path).expect("db");
        let empty_tags: Vec<String> = Vec::new();
        let scope = MemoryScope {
            session_id: Some("session-a".into()),
            thread_id: Some("thread-a".into()),
            window_id: Some("window-a".into()),
        };

        let _ = db
            .add_memory(&crate::db::NewMemory { content: "Planify thread-specific architecture note", kind: "decision", project: Some("planify"), tags: &empty_tags, source: "test", importance: 3, expires_at: None, metadata: None, scope: &scope })
            .expect("add scoped memory");
        let _ = db
            .add_memory(&crate::db::NewMemory { content: "Planify generic architecture note", kind: "decision", project: Some("planify"), tags: &empty_tags, source: "test", importance: 5, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("add generic memory");

        let recall = db
            .recall(&crate::db::RecallRequest { project: Some("planify"), working_dir: None, hints: None, mode: RecallMode::Safe, explain: true, compact: false, scope: &scope })
            .expect("scoped recall");

        let scope_context = recall
            .get("scope_context")
            .and_then(|value| value.as_array())
            .expect("scope context");
        assert!(!scope_context.is_empty());

        let explain_text = serde_json::to_string(recall.get("explain").expect("explain"))
            .expect("render explain");
        assert!(explain_text.contains("\"selection_source\":\"scope\""));
    }
    cleanup_db_files(&path);
}

#[test]
fn benchmark_recall_reports_core_metrics() {
    let path = temp_db_path("benchmark-recall");
    {
        let db = Database::open_at(&path).expect("db");
        let empty_tags: Vec<String> = Vec::new();

        let _ = db
            .add_memory(&crate::db::NewMemory { content: "Planify uses SvelteKit and Rust for the settings dashboard", kind: "decision", project: Some("planify"), tags: &empty_tags, source: "test", importance: 5, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("add planify");
        let _ = db
            .add_memory(&crate::db::NewMemory { content: "Onlyst uses Swift and Supabase for member onboarding", kind: "decision", project: Some("onlyst"), tags: &empty_tags, source: "test", importance: 5, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("add onlyst");
        let _ = db
            .add_memory(&crate::db::NewMemory { content: "MemoryPilot keeps safe mode by default and hides credentials unless full mode is explicitly requested.", kind: "decision", project: Some("memorypilot"), tags: &empty_tags, source: "test", importance: 5, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("add memorypilot preference");
        let _ = db
            .add_memory(&crate::db::NewMemory { content: "MemoryPilot adds a benchmark_recall CLI command to measure top1 and top5 hit rate on recall quality.", kind: "decision", project: Some("memorypilot"), tags: &empty_tags, source: "test", importance: 5, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("add memorypilot benchmark decision");

        let report = db.benchmark_recall(10).expect("benchmark");
        assert!(
            report
                .get("scenario_count")
                .and_then(|value| value.as_u64())
                .unwrap_or(0)
                >= 2
        );
        assert!(
            report
                .get("golden_defined_count")
                .and_then(|value| value.as_u64())
                .unwrap_or(0)
                >= 10
        );
        assert!(report
            .get("top5_hit_rate")
            .and_then(|value| value.as_f64())
            .is_some());
        assert!(report
            .get("cross_project_leak_rate")
            .and_then(|value| value.as_f64())
            .is_some());
        assert!(report
            .get("credential_leak_rate_safe")
            .and_then(|value| value.as_f64())
            .is_some());
        assert!(
            report
                .get("scenario_source_counts")
                .and_then(|value| value.get("golden"))
                .and_then(|value| value.as_u64())
                .unwrap_or(0)
                >= 1
        );
    }
    cleanup_db_files(&path);
}

#[test]
fn benchmark_recall_uses_golden_scenarios_when_available() {
    let path = temp_db_path("benchmark-golden");
    {
        let db = Database::open_at(&path).expect("db");
        let empty_tags: Vec<String> = Vec::new();

        let _ = db
            .add_memory(&crate::db::NewMemory { content: "MemoryPilot keeps safe mode by default and hides credentials unless full mode is explicitly requested.", kind: "decision", project: Some("memorypilot"), tags: &empty_tags, source: "test", importance: 5, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("add safe mode preference");
        let _ = db
            .add_memory(&crate::db::NewMemory { content: "MemoryPilot adds a benchmark_recall CLI command to measure top1 and top5 hit rate on recall quality.", kind: "decision", project: Some("memorypilot"), tags: &empty_tags, source: "test", importance: 5, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("add benchmark decision");

        let report = db.benchmark_recall(12).expect("benchmark");
        let golden_count = report
            .get("scenario_source_counts")
            .and_then(|value| value.get("golden"))
            .and_then(|value| value.as_u64())
            .unwrap_or(0);
        assert!(golden_count >= 2);
        assert!(
            report
                .get("golden_executed_count")
                .and_then(|value| value.as_u64())
                .unwrap_or(0)
                >= 2
        );
        assert!(report
            .get("scenarios")
            .and_then(|value| value.as_array())
            .map(|items| items.iter().any(|item| item
                .get("scenario_source")
                .and_then(|value| value.as_str())
                == Some("golden")))
            .unwrap_or(false));
    }
    cleanup_db_files(&path);
}

#[test]
fn add_transcript_distills_structured_memories() {
    let path = temp_db_path("transcript-distill");
    {
        let db = Database::open_at(&path).expect("db");
        let scope = MemoryScope {
            session_id: Some("session-1".into()),
            thread_id: Some("thread-1".into()),
            window_id: Some("window-1".into()),
        };
        let tags = vec!["chat".to_string()];
        let transcript = "\
USER: We should always keep safe mode by default and never expose credentials in recall.\n\
ASSISTANT: MemoryPilot will keep safe mode by default and only expose credentials in full mode.\n\
USER: Add a benchmark_recall command to measure top1 and top5 hit rate.\n\
ASSISTANT: We'll add a benchmark_recall tool and a --benchmark-recall CLI command.\n\
USER: There is a bug in src/db.rs where cross-project leakage pollutes recall results.\n";

        let report = db
            .add_transcript(transcript, Some("MemoryPilot"), &tags, "test", &scope, true)
            .expect("ingest transcript");

        assert!(report.chunks_total >= 1);
        assert!(report.distilled_candidates >= 2);
        assert!(report.distilled_added >= 2);

        let (memories, _) = db
            .list_memories(Some("memorypilot"), None, Some("transcript"), 20, 0)
            .expect("list memories");

        assert!(memories
            .iter()
            .any(|memory| memory.kind == "preference" && memory.content.contains("safe mode")));
        assert!(memories
            .iter()
            .any(|memory| memory.kind == "decision"
                && memory.content.contains("benchmark_recall")));
        assert!(memories
            .iter()
            .any(|memory| memory.kind == "bug"
                && memory.content.contains("cross-project leakage")));
        assert!(memories.iter().all(|memory| memory.kind != "transcript"));
    }
    cleanup_db_files(&path);
}

#[test]
fn distilled_transcript_memories_improve_recall_without_loading_chunks() {
    let path = temp_db_path("transcript-recall");
    {
        let db = Database::open_at(&path).expect("db");
        let scope = MemoryScope {
            session_id: Some("session-2".into()),
            thread_id: Some("thread-2".into()),
            window_id: Some("window-2".into()),
        };
        let transcript = "\
USER: We should always keep safe mode by default and never expose credentials in recall.\n\
ASSISTANT: MemoryPilot will keep safe mode by default and only expose credentials in full mode.\n\
USER: Add a benchmark_recall command to measure top1 and top5 hit rate.\n\
ASSISTANT: We'll add a benchmark_recall tool and a --benchmark-recall CLI command.\n";

        let report = db
            .add_transcript(transcript, Some("MemoryPilot"), &[], "test", &scope, true)
            .expect("ingest transcript");
        assert!(report.distilled_added >= 1);

        let recall = db
            .recall(&crate::db::RecallRequest { project: Some("memorypilot"), working_dir: None, hints: Some("benchmark_recall safe mode credentials"), mode: RecallMode::Safe, explain: true, compact: false, scope: &scope })
            .expect("recall");

        let rendered = serde_json::to_string(&recall).expect("render recall");
        assert!(rendered.contains("benchmark_recall") || rendered.contains("safe mode"));
        assert!(!rendered.contains("\"kind\":\"transcript\""));
    }
    cleanup_db_files(&path);
}

#[test]
fn ingest_session_distills_without_raw_chunks_by_default() {
    let path = temp_db_path("session-ingest");
    {
        let db = Database::open_at(&path).expect("db");
        let scope = MemoryScope {
            session_id: Some("session-ingest-1".into()),
            thread_id: Some("thread-ingest-1".into()),
            window_id: None,
        };
        let transcript = "\
USER: We should always keep MemoryPilot as the only MCP server through MCP Hub.\n\
ASSISTANT: MemoryPilot will stay the single MCP server and expose new capabilities as tools.\n\
USER: There is a bug in src/tools.rs where duplicate MCP servers would confuse setup.\n";

        let report = db
            .ingest_session_transcript(
                transcript,
                Some("MemoryPilot"),
                &["session-ingest".to_string()],
                "test-session",
                &scope,
                false,
            )
            .expect("ingest session");

        assert_eq!(report.chunks_total, 0);
        assert_eq!(report.chunk_added, 0);
        assert!(report.distilled_added >= 1);

        let (memories, _) = db
            .list_memories(Some("memorypilot"), None, None, 20, 0)
            .expect("list memories");
        assert!(memories.iter().all(|memory| memory.kind != "transcript"));
        assert!(memories.iter().any(|memory| {
            memory.content.contains("only MCP server")
                || memory.content.contains("duplicate MCP servers")
        }));
    }
    cleanup_db_files(&path);
}

#[test]
fn search_reports_lexical_candidate_sources() {
    let path = temp_db_path("search-sources");
    {
        let db = Database::open_at(&path).expect("db");
        let tags = vec!["SettingsPanel".to_string(), "render".to_string()];
        let _ = db
            .add_memory(&crate::db::NewMemory { content: "SettingsPanel render bug happens in src/routes/settings.ts when the modal opens.", kind: "bug", project: Some("MemoryPilot"), tags: &tags, source: "test", importance: 4, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("add memory");

        let results = db
            .search(
                "SettingsPanel render bug",
                5,
                Some("memorypilot"),
                Some("bug"),
                None,
                None,
            )
            .expect("search");

        assert!(!results.is_empty());
        assert!(results[0]
            .sources
            .iter()
            .any(|source| source.starts_with("fts_")));
    }
    cleanup_db_files(&path);
}

#[test]
fn sqlite_store_meets_the_graph_store_contract() {
    let path = temp_db_path("graph-contract");
    {
        let db = Database::open_at(&path).expect("db");
        super::store_contract::assert_graph_store_contract(&db);
    }
    cleanup_db_files(&path);
}

#[test]
fn sqlite_store_meets_the_recall_store_contract() {
    let path = temp_db_path("recall-contract");
    {
        let db = Database::open_at(&path).expect("db");
        super::store_contract::assert_recall_store_contract(&db);
    }
    cleanup_db_files(&path);
}

#[test]
fn sqlite_store_meets_the_memory_store_contract() {
    let path = temp_db_path("store-contract");
    {
        let db = Database::open_at(&path).expect("db");
        super::store_contract::assert_memory_store_contract(&db);
        let fts_rows = |term: &str| -> i64 {
            db.conn
                .query_row("SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH ?1", [term], |r| r.get(0))
                .expect("fts")
        };
        assert_eq!(fts_rows("invoices"), 1, "a stored memory has its full-text entry");
        assert_eq!(fts_rows("orchestrator"), 0, "a removed memory leaves no full-text entry");
    }
    cleanup_db_files(&path);
}

/// The archive refuses to write when a stored credential cannot be read:
/// its value would not be masked.
#[test]
fn stored_credentials_are_counted_with_those_that_can_be_read() {
    let path = temp_db_path("credentials-readable");
    {
        let db = Database::open_at(&path).expect("db");
        assert_eq!(super::credentials_readable(&path).expect("count"), (0, 0));
        db.add_memory(&crate::db::NewMemory { content: "Mot de passe du tableau de bord : Tr0ub4dor&3xemple", kind: "credential", project: None, tags: &[], source: "test", importance: 3, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("credential");
        db.add_memory(&crate::db::NewMemory { content: "Le tableau de bord tourne sur le port 8443.", kind: "fact", project: None, tags: &[], source: "test", importance: 3, expires_at: None, metadata: None, scope: &MemoryScope::default() })
            .expect("fact");
        assert_eq!(super::credentials_readable(&path).expect("count"), (1, 1));
        // A sealed credential whose ciphertext is gone can no longer be read.
        db.conn
            .execute("UPDATE memories SET content = ?1, metadata = '{}' WHERE kind = 'credential'", params![format!("{} libellé", super::SEAL_PREFIX)])
            .expect("break");
        assert_eq!(super::credentials_readable(&path).expect("count"), (1, 0));
    }
    cleanup_db_files(&path);
}

/// The terms a word of the query brings in are read through an index, on a
/// store opened by an earlier version too, and are the first by value.
#[test]
fn related_terms_are_read_through_an_index_and_come_first_by_value() {
    use super::store::RecallStore;
    let path = temp_db_path("related-terms");
    {
        // A store as an earlier version left it: without the indexes.
        let db = Database::open_at(&path).expect("db");
        db.conn
            .execute_batch("DROP INDEX idx_entities_value_lower; DROP INDEX idx_triples_subject_lower; DROP INDEX idx_triples_object_lower;")
            .expect("earlier schema");
    }
    let db = Database::open_at(&path).expect("db");
    let now = chrono::Utc::now().to_rfc3339();
    db.conn
        .execute(
            "INSERT INTO memories (id,content,kind,project,tags,source,importance,expires_at,metadata,embedding,content_hash,created_at,updated_at,access_count)
             VALUES ('m1','Stack du projet','fact',NULL,'[]','test',3,NULL,NULL,NULL,'h',?1,?1,0)",
            params![&now],
        )
        .expect("memory");
    for value in ["Svelte", "zod", "Tailwind", "better-auth", "Cloudflare", "resend"] {
        db.conn
            .execute("INSERT INTO memory_entities (memory_id, entity_kind, entity_value) VALUES ('m1', 'tech', ?1)", params![value])
            .expect("entity");
    }
    assert_eq!(db.related_terms("svelte"), ["Cloudflare", "Tailwind", "better-auth", "resend"], "four at most, first by value");
    // SQLite lowers ASCII letters only: a name with an accented capital is
    // found by the word as it is typed, in lowercase.
    for value in ["Éclair", "ÉCOLE", "Zèbre"] {
        db.conn
            .execute("INSERT INTO memory_entities (memory_id, entity_kind, entity_value) VALUES ('m1', 'component', ?1)", params![value])
            .expect("entity");
    }
    assert_eq!(db.related_terms("éclair").first().map(String::as_str), Some("Cloudflare"), "« Éclair » is the entity « éclair » names");
    assert!(!db.related_terms("école").is_empty(), "all capitals too");
    assert!(!db.related_terms("zèbre").is_empty(), "an accent inside the word changes nothing");
    assert!(db.related_terms("absent").is_empty());
    let plan: Vec<String> = db
        .conn
        .prepare("EXPLAIN QUERY PLAN SELECT b.entity_value FROM memory_entities a JOIN memory_entities b ON a.memory_id = b.memory_id WHERE lower(a.entity_value) = 'svelte'")
        .expect("plan")
        .query_map([], |row| row.get(3))
        .expect("plan")
        .map(Result::unwrap)
        .collect();
    assert!(plan.iter().any(|step| step.contains("idx_entities_value_lower")), "{plan:?}");
    drop(db);
    cleanup_db_files(&path);
}

#[test]
fn large_scopes_keep_expired_triples_and_exclude_other_sources() {
    use super::store::RecallStore;
    let path = temp_db_path("large-triple-scope");
    {
        let db = Database::open_at(&path).unwrap();
        for id in ["first", "last", "unrelated"] {
            db.conn.execute("INSERT INTO memories(id,content,kind,tags,source,importance,created_at,updated_at)
                VALUES(?1,?1,'fact','[]','test',3,'2025-01-01','2025-01-01')", [id]).unwrap();
            db.conn.execute("INSERT INTO knowledge_triples(id,subject,predicate,object,valid_to,source_memory_id,created_at)
                VALUES(?1,?1,'was','obsolete','2025-01-02',?1,'2025-01-01')", [id]).unwrap();
        }
        let mut ids: Vec<_> = (0..100_000).map(|i| i.to_string()).collect();
        ids[0] = "first".into();
        ids[99_999] = "last".into();
        let scoped = db.triple_counts(&ids.iter().collect::<Vec<_>>());
        assert_eq!(scoped, db.triple_counts(&[&ids[0], &ids[99_999]]));
        assert_eq!(scoped.len(), 2);
        assert_eq!(scoped["last"], (0, 1));
    }
    cleanup_db_files(&path);
}

#[test]
fn legacy_nonbinary_embeddings_do_not_block_other_candidates() {
    use super::RecallStore;
    let path = temp_db_path("vector-storage-classes");
    {
        let db = Database::open_at(&path).unwrap();
        db.conn.execute_batch(
            "INSERT INTO memories(id,content,kind,tags,source,importance,created_at,updated_at,embedding)
             VALUES ('wrong','old','fact','[]','test',3,'2025-01-01','2025-01-01','invalid'),
                    ('pending','new','fact','[]','test',3,'2025-01-01','2025-01-01',NULL),
                    ('valid','known','fact','[]','test',3,'2025-01-01','2025-01-01',zeroblob(772));"
        ).unwrap();
        let query = vec![0.0; crate::embedding::vector_dim()];
        let candidates = db.vector_candidates(&query, None, None, None).unwrap();
        assert_eq!(candidates.len(), 2);
        assert!(candidates.iter().any(|(mem, score)| mem.id == "pending" && score.is_none()));
        assert!(candidates.iter().any(|(mem, score)| mem.id == "valid" && score.is_some()));
        assert_eq!(db.get_memory_by_id_or_prefix("wrong").unwrap().unwrap().content, "old");
    }
    cleanup_db_files(&path);
}

#[test]
fn exact_shortlist_keeps_ties_exceptions_and_live_project_scope() {
    use super::RecallStore;
    let path = temp_db_path("exact-shortlist");
    {
        let db = Database::open_at(&path).unwrap();
        db.conn.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<600)
             INSERT INTO memories(id,content,project,importance,created_at,updated_at)
             SELECT printf('row%04d',i),CASE WHEN i=502 THEN 'May 2024' ELSE 'note' END,
             CASE WHEN i=504 THEN 'outside' ELSE 'garden' END,
             CASE WHEN i=503 THEN 7 ELSE 3 END,'2025-01-01','2025-01-01' FROM n;"
        ).unwrap();
        let lexical = [("row0501".to_string(), 1), ("row0504".to_string(), 2)].into();
        let scan = |historical| db.vector_shortlist(&[1.0], "garden", &lexical, historical).unwrap();
        let full = db.vector_candidates(&[1.0], Some("garden"), None, None).unwrap();
        let kept = scan(true).unwrap();
        assert_eq!(kept.len(), 103);
        for (expected, actual) in full.iter().take(100).zip(&kept) {
            assert_eq!(expected.0.id, actual.0.id);
            assert_eq!(expected.1, actual.1);
        }
        assert_eq!(kept[100].0.id, "row0501");
        assert_eq!(kept[101].0.id, "row0502");
        assert_eq!(kept[102].0.id, "row0503");
        assert_eq!(scan(false).unwrap().len(), 102);
        assert!(db.vector_shortlist(&[1.0], "outside", &lexical, true).unwrap().is_none());
        db.conn.execute("UPDATE memories SET content='changed' WHERE id='row0502'", []).unwrap();
        assert_eq!(scan(true).unwrap().len(), 102);
        db.conn.execute("UPDATE memories SET id=NULL WHERE id='row0599'", []).unwrap();
        assert!(scan(false).is_none());
        db.conn.execute("UPDATE memories SET id='row0599' WHERE id IS NULL", []).unwrap();
        db.conn.execute("UPDATE memories SET embedding='invalid' WHERE id='row0600'", []).unwrap();
        assert!(scan(false).is_none());
    }
    cleanup_db_files(&path);
}
