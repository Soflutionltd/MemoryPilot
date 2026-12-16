use super::{BackfillJob, Database};
use crate::db::RecallStore;
use crate::embedding::{vec_to_blob, vector_dim};
use rusqlite::params;
use std::path::PathBuf;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("ann-recovery-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir.join("memory.db"))
    }

    fn open(&self) -> Database {
        let db = Database::open_at(&self.0).unwrap();
        assert!(db.wait_for_ann_warm(std::time::Duration::from_secs(10)));
        db
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(self.0.parent().unwrap()).unwrap();
    }
}

fn vector(axis: usize) -> Vec<f32> {
    let mut embedding = vec![0.0; vector_dim()];
    embedding[axis] = 1.0;
    embedding
}

fn insert(db: &Database, id: &str, axis: Option<usize>) -> BackfillJob {
    let previous = axis.map(|axis| vec_to_blob(&vector(axis)));
    let created_at = "2025-01-01T00:00:00Z";
    db.conn
        .execute(
            "INSERT INTO memories (id,content,kind,embedding,created_at,updated_at)
         VALUES (?1,?1,'fact',?2,?3,?3)",
            params![id, previous, created_at],
        )
        .unwrap();
    BackfillJob {
        id: id.into(),
        content: id.into(),
        kind: "fact".into(),
        project: None,
        created_at: created_at.into(),
        embed_text: id.into(),
        previous,
    }
}

#[test]
fn restart_repairs_an_unflushed_second_batch_and_an_equal_size_replacement() {
    let fixture = Fixture::new();
    {
        let db = fixture.open();
        let index = db.ann_index().unwrap();
        insert(&db, "first", Some(0));
        index.add("first", &vector(0)).unwrap();
        index.persist().unwrap();
        insert(&db, "second", Some(1));
        index.add("second", &vector(1)).unwrap();
        // Exit inside the debounce window: only the first batch is on disk.
        assert!(index.is_dirty());
    }
    {
        let db = fixture.open();
        assert_eq!(db.approximate_index_len(), 2);
        assert_eq!(db.approximate_neighbours(&vector(1), 1)[0].0, "second");
        assert!(!db.ann_index().unwrap().is_dirty());
        // Crash after SQL commit, before any in-memory or disk update.
        db.conn
            .execute("DELETE FROM memories WHERE id='first'", [])
            .unwrap();
        insert(&db, "third", Some(2));
        db.conn
            .execute(
                "UPDATE memories SET embedding=?1 WHERE id='second'",
                params![vec_to_blob(&vector(3))],
            )
            .unwrap();
    }
    {
        let db = fixture.open();
        let hits = db.approximate_neighbours(&vector(3), 10);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].0, "second");
        assert!(hits[0].1 > 0.99, "same id still points to the old vector");
        assert_eq!(hits[1].0, "third");
        assert!(db.delete_memory("second").unwrap());
        assert_eq!(db.approximate_index_len(), 1);
    }
    let db = fixture.open();
    assert_eq!(db.approximate_index_len(), 1);
    assert_eq!(db.approximate_neighbours(&vector(2), 1)[0].0, "third");
}

#[test]
fn incomplete_or_failed_warmup_never_exposes_a_partial_candidate_set() {
    let fixture = Fixture::new();
    let db = fixture.open();
    let index = db.ann_index().unwrap();
    index.add("stale", &vector(0)).unwrap();
    index.invalidate();
    assert_eq!(db.approximate_index_len(), 0);
    assert!(db.approximate_neighbours(&vector(0), 1).is_empty());
    let rows = [
        Ok(("new".to_string(), vec_to_blob(&vector(1)))),
        Err(rusqlite::Error::InvalidQuery),
    ];
    assert!(index.reconcile(rows.into_iter()).is_err());
    assert_eq!(db.approximate_index_len(), 0);
    assert!(db.approximate_neighbours(&vector(1), 1).is_empty());
    index
        .reconcile(std::iter::once(Ok(("new".into(), vec_to_blob(&vector(1))))))
        .unwrap();
    assert_eq!(db.approximate_index_len(), 1);
    assert_eq!(db.approximate_neighbours(&vector(1), 1)[0].0, "new");
}

#[test]
fn interrupted_pair_publication_is_repaired_before_use() {
    let fixture = Fixture::new();
    let keys = fixture.0.with_extension("db.ann.usearch.keys.json");
    {
        let db = fixture.open();
        let index = db.ann_index().unwrap();
        insert(&db, "stored", Some(1));
        index.add("stored", &vector(0)).unwrap();
        index.persist().unwrap();
        let old_keys = std::fs::read(&keys).unwrap();
        index.add("stored", &vector(1)).unwrap();
        index.persist().unwrap();
        std::fs::write(&keys, old_keys).unwrap();
    }
    let db = fixture.open();
    let hits = db.approximate_neighbours(&vector(1), 1);
    assert_eq!(hits[0].0, "stored");
    assert!(hits[0].1 > 0.99);
}

#[test]
fn manual_backfill_skips_edited_deleted_and_already_replaced_vectors() {
    let fixture = Fixture::new();
    let db = fixture.open();
    let edited = insert(&db, "edited", None);
    let moved = insert(&db, "moved", None);
    let deleted = insert(&db, "deleted", None);
    let replaced = insert(&db, "replaced", Some(0));
    let unchanged = insert(&db, "unchanged", Some(0));
    db.conn
        .execute_batch(
            "UPDATE memories SET content='changed' WHERE id='edited';
         UPDATE memories SET project='different' WHERE id='moved';
         DELETE FROM memories WHERE id='deleted';",
        )
        .unwrap();
    db.conn
        .execute(
            "UPDATE memories SET embedding=?1 WHERE id='replaced'",
            params![vec_to_blob(&vector(1))],
        )
        .unwrap();
    let skipped = db
        .store_backfill(
            &[edited, moved, deleted],
            &[vector(2), vector(2), vector(2)],
            false,
        )
        .unwrap();
    assert_eq!(skipped, 0);
    assert_eq!(db.approximate_index_len(), 0);
    let written = db
        .store_backfill(&[replaced, unchanged], &[vector(2), vector(2)], true)
        .unwrap();
    assert_eq!(written, 1);
    assert_eq!(db.approximate_index_len(), 1);
    assert_eq!(db.approximate_neighbours(&vector(2), 1)[0].0, "unchanged");
    let blob: Vec<u8> = db
        .conn
        .query_row(
            "SELECT embedding FROM memories WHERE id='replaced'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(blob, vec_to_blob(&vector(1)));
}

#[test]
fn failed_writes_and_counts_are_not_reported_as_success() {
    let fixture = Fixture::new();
    let db = fixture.open();
    let job = insert(&db, "pending", None);
    db.conn
        .execute_batch(
            "CREATE TEMP TRIGGER deny_embedding BEFORE UPDATE OF embedding ON memories
         BEGIN SELECT RAISE(ABORT,'write refused'); END;",
        )
        .unwrap();
    assert!(db
        .store_backfill(&[job], &[vector(0)], false)
        .unwrap_err()
        .contains("write refused"));
    assert_eq!(db.approximate_index_len(), 0);
    db.conn.execute_batch("DROP TABLE memory_entities").unwrap();
    assert!(db.stats().is_err());
    assert!(db.memory_health_report().is_err());
    assert!(db.run_gc(&crate::gc::GcConfig::default(), false).is_err());
}

#[test]
fn capsule_and_gc_surface_archive_failures() {
    let fixture = Fixture::new();
    let db = fixture.open();
    for number in 0..6 {
        insert(&db, &format!("Old queue migration note {number}"), None);
    }
    db.conn
        .execute_batch(
            "UPDATE memories SET kind='todo', importance=1, updated_at='2020-01-01T00:00:00Z';
         CREATE TEMP TRIGGER deny_archive BEFORE INSERT ON memories_archive
         BEGIN SELECT RAISE(ABORT,'archive refused'); END;",
        )
        .unwrap();
    assert!(db
        .compact_to_capsules(14, 3)
        .unwrap_err()
        .contains("archive refused"));
    assert!(db
        .run_gc(&crate::gc::GcConfig::default(), false)
        .unwrap_err()
        .contains("archive refused"));
}
