//! Explicit feedback only. Search reads the evidence without refreshing it.

use std::collections::HashMap;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::Utc;
use rusqlite::{params, Connection, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::Database;

const HALF_LIFE_SECONDS: i64 = 30 * 86_400;

#[derive(Serialize, Deserialize)]
struct Evidence {
    revision: String,
    positive: f64,
    negative: f64,
    rated_at: i64,
}

impl Evidence {
    fn decay_to(&mut self, now: i64) {
        // Never amplify evidence or move its clock backwards after a clock correction.
        let elapsed = now.saturating_sub(self.rated_at).max(0);
        let weight = (-(elapsed as f64) / HALF_LIFE_SECONDS as f64).exp2();
        self.positive *= weight;
        self.negative *= weight;
        self.rated_at = self.rated_at.max(now);
    }

    fn score(&self) -> f64 {
        // Signed posterior mean with a symmetric Beta(2, 2) prior. A single
        // vote moves the score by 0.2; as evidence ages the prior wins again.
        (self.positive - self.negative) / (self.positive + self.negative + 4.0)
    }
}

struct Candidate {
    id: String,
    key: String,
    revision: String,
    stored: Option<String>,
}

impl Candidate {
    fn evidence(&self, now: i64) -> Result<Option<Evidence>, String> {
        let Some(raw) = &self.stored else {
            return Ok(None);
        };
        // Do not include arbitrary stored text in an error sent to the caller.
        let invalid = "Invalid utility evidence; reset the rating for this memory";
        let mut evidence: Evidence = serde_json::from_str(raw).map_err(|_| invalid)?;
        if evidence.positive < 0.0
            || evidence.negative < 0.0
            || !(evidence.positive + evidence.negative).is_finite()
            || evidence.rated_at < 0
        {
            return Err(invalid.into());
        }
        if evidence.revision != self.revision {
            return Ok(None);
        }
        evidence.decay_to(now);
        Ok(Some(evidence))
    }
}

fn fingerprint(left: &str, right: &str) -> String {
    let mut digest = Sha256::new();
    digest.update((left.len() as u64).to_be_bytes());
    digest.update(left);
    digest.update(right);
    URL_SAFE_NO_PAD.encode(digest.finalize())
}

fn sql_error(error: rusqlite::Error) -> String {
    format!("Memory utility: {error}")
}

/// One bound JSON object avoids both duplicate candidates and SQLite's
/// parameter limit. The same eligibility check applies to reads and writes.
fn candidates(
    conn: &Connection,
    project: &str,
    ids: &[&str],
    include_unrated: bool,
) -> Result<Vec<Candidate>, String> {
    let keys: HashMap<_, _> = ids
        .iter()
        .map(|id| (format!("utility:v1:{}", fingerprint(project, id)), *id))
        .collect();
    let requested = serde_json::to_string(&keys).map_err(|error| error.to_string())?;
    let mut statement = conn
        .prepare_cached(
            "SELECT m.id, requested.key, m.created_at, COALESCE(m.content_hash, m.updated_at), c.value
             FROM json_each(?1) AS requested
             CROSS JOIN memories AS m ON m.id = requested.value
             LEFT JOIN config AS c ON c.key = requested.key
             WHERE m.project = ?2 AND m.kind COLLATE NOCASE NOT IN ('credential', 'secret')
               AND (m.expires_at IS NULL OR julianday(m.expires_at) > julianday('now'))
               AND (?3 OR c.key IS NOT NULL)",
        )
        .map_err(sql_error)?;
    let rows = statement
        .query_map(params![requested, project, include_unrated], |row| {
            // A replacement under the same id must not inherit old votes.
            // Legacy rows without a content hash use the last edit timestamp.
            let created: String = row.get(2)?;
            let version: String = row.get(3)?;
            Ok(Candidate {
                id: row.get(0)?,
                key: row.get(1)?,
                revision: fingerprint(&created, &version),
                stored: row.get(4)?,
            })
        })
        .map_err(sql_error)?;
    rows.collect::<rusqlite::Result<_>>().map_err(sql_error)
}

impl Database {
    /// Record one explicit outcome, or clear the evidence for this memory.
    /// Never reads the content, changes importance, or records an impression.
    pub fn rate_memory(&self, args: &Value) -> Result<Value, String> {
        let args = args.as_object().ok_or("Expected a memory rating object")?;
        if args
            .keys()
            .any(|key| !matches!(key.as_str(), "project" | "id" | "useful" | "reset"))
        {
            return Err("Only project, id, useful and reset are accepted".into());
        }
        let project = args
            .get("project")
            .and_then(Value::as_str)
            .and_then(Self::canonical_project_name)
            .ok_or("A non-global project is required")?;
        let id = args
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty() && !id.chars().any(char::is_control))
            .ok_or("Memory id required")?;
        let vote = match (args.get("useful"), args.get("reset")) {
            (Some(Value::Bool(useful)), None) => Some(*useful),
            (None, Some(Value::Bool(true))) => None,
            _ => return Err("Provide either a boolean useful or reset=true".into()),
        };

        // Acquire the writer lock *before* checking ownership and reading the
        // previous counters. Concurrent clients cannot overwrite one another.
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .map_err(sql_error)?;
        let candidate = candidates(&tx, &project, &[id], true)?
            .pop()
            .ok_or("No eligible memory with this id in this project")?;
        let score = if let Some(useful) = vote {
            let now = Utc::now().timestamp();
            let mut evidence = candidate.evidence(now)?.unwrap_or(Evidence {
                revision: candidate.revision,
                positive: 0.0,
                negative: 0.0,
                rated_at: now,
            });
            if useful {
                evidence.positive += 1.0;
            } else {
                evidence.negative += 1.0;
            }
            let encoded = serde_json::to_string(&evidence).map_err(|error| error.to_string())?;
            tx.execute(
                "INSERT INTO config (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![candidate.key, encoded],
            )
            .map_err(sql_error)?;
            evidence.score()
        } else {
            tx.execute("DELETE FROM config WHERE key = ?1", [&candidate.key])
                .map_err(sql_error)?;
            0.0
        };
        tx.commit().map_err(sql_error)?;
        Ok(json!({"id": id, "project": project, "reset": vote.is_none(), "score": score}))
    }

    /// One stable, bounded pass. Ratings never rewrite relevance or allow
    /// a sequence of near ties to promote a distant result.
    pub fn favor_useful(
        &self,
        project: Option<&str>,
        hits: &mut [super::SearchResult],
    ) -> Result<HashMap<String, f64>, String> {
        let Some(scope) = project.and_then(Self::canonical_project_name) else {
            return Ok(HashMap::new());
        };
        let ids = hits
            .iter()
            .map(|hit| hit.memory.id.as_str())
            .collect::<Vec<_>>();
        let scores = self.utility_scores(&scope, &ids)?;
        if scores.is_empty() {
            return Ok(scores);
        }
        let eligible = |hit: &super::SearchResult| {
            let memory = &hit.memory;
            memory.project.as_deref() == Some(scope.as_str())
                && !memory
                    .tags
                    .iter()
                    .any(|tag| tag.eq_ignore_ascii_case("pinned"))
                && matches!(
                    memory.kind.as_str(),
                    "fact" | "note" | "pattern" | "preference"
                )
                && !super::is_unverified(memory)
                && memory
                    .metadata
                    .as_ref()
                    .is_none_or(|meta| meta["status"].is_null() && meta["superseded_by"].is_null())
                && hit.score.is_finite()
                && hit.score > 0.0
        };
        let mut index = 1;
        while index < hits.len() {
            let left = &hits[index - 1];
            let right = &hits[index];
            let advantage = scores.get(&right.memory.id).copied().unwrap_or_default()
                - scores.get(&left.memory.id).copied().unwrap_or_default();
            if eligible(left)
                && eligible(right)
                && left.memory.importance == right.memory.importance
                && advantage > 0.0
                && right.score <= left.score
                && left.score - right.score <= left.score * 0.05 * advantage.min(1.0)
            {
                hits.swap(index - 1, index);
                index += 1;
            }
            index += 1;
        }
        Ok(scores)
    }

    /// Sparse signed scores in [-1, 1]. A missing entry contributes zero.
    pub fn utility_scores(
        &self,
        project: &str,
        ids: &[&str],
    ) -> Result<HashMap<String, f64>, String> {
        let project =
            Self::canonical_project_name(project).ok_or("A non-global project is required")?;
        let mut scores = HashMap::new();
        if ids.is_empty() {
            return Ok(scores);
        }
        let rated = candidates(&self.read_conn(), &project, ids, false)?;
        let now = Utc::now().timestamp();
        for candidate in rated {
            if let Some(evidence) = candidate.evidence(now)? {
                scores.insert(candidate.id, evidence.score());
            }
        }
        Ok(scores)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::sync::Barrier;

    struct Fixture(PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).expect("remove test database");
        }
    }

    fn with_db(test: impl FnOnce(&Database, &Path)) {
        let dir = std::env::temp_dir().join(format!("utility-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let fixture = Fixture(dir);
        let path = fixture.0.join("test.sqlite");
        let db = Database::open_maintenance(&path).unwrap();
        db.init_schema().unwrap();
        db.conn
            .execute_batch(
                "INSERT INTO memories (id, project, kind, content, created_at, updated_at)
                 VALUES ('alpha-id', 'demo', 'note', 'private body', '2025-01-01', '2025-01-01'),
                        ('beta-id', 'demo', 'fact', 'another body', '2025-01-01', '2025-01-01'),
                        ('sealed', 'demo', 'credential', 'masked', '2025-01-01', '2025-01-01'),
                        ('global-id', NULL, 'note', 'global body', '2025-01-01', '2025-01-01');",
            )
            .unwrap();
        test(&db, &path);
    }

    fn vote(id: &str, useful: bool) -> Value {
        json!({"project": "Demo", "id": id, "useful": useful})
    }

    #[test]
    fn explicit_feedback_breaks_local_ties_without_rewriting_facts() {
        with_db(|db, _| {
            let hit = |id: &str, score: f64| crate::db::SearchResult {
                memory: db.get_memory(id).unwrap().unwrap(),
                score,
                sources: Vec::new(),
            };
            let original = vec![hit("alpha-id", 1.0), hit("beta-id", 0.995)];
            let first = |scope: &str, mut list: Vec<crate::db::SearchResult>| {
                db.favor_useful(Some(scope), &mut list).unwrap();
                list[0].memory.id.clone()
            };
            assert_eq!(first("demo", original.clone()), "alpha-id");
            db.rate_memory(&vote("beta-id", true)).unwrap();
            let writes = db.conn.total_changes();
            assert_eq!(first("Demo", original.clone()), "beta-id");
            assert_eq!(first("other", original.clone()), "alpha-id");
            for barrier in ["pinned", "decision", "gap", "scope", "importance"] {
                let mut hits = original.clone();
                match barrier {
                    "pinned" => hits[0].memory.tags.push("pinned".into()),
                    "decision" => hits[0].memory.kind = "decision".into(),
                    "gap" => hits[1].score = 0.85,
                    "scope" => hits[0].memory.project = None,
                    _ => hits[0].memory.importance = 5,
                }
                assert_eq!(first("demo", hits), "alpha-id");
            }
            assert_eq!(writes, db.conn.total_changes());
            db.rate_memory(&json!({"project":"demo","id":"beta-id","reset":true}))
                .unwrap();
            assert_eq!(first("demo", original), "alpha-id");
        });
    }

    #[test]
    fn requires_an_explicit_outcome_and_the_exact_eligible_memory() {
        with_db(|db, _| {
            let before = db.conn.total_changes();
            for args in [
                json!({"id":"alpha-id", "useful":true}),
                json!({"project":"demo", "useful":true}),
                json!({"project":"global", "id":"global-id", "useful":true}),
                json!({"project":"demo", "id":"alpha-id"}),
                json!({"project":"demo", "id":"alpha-id", "useful":"false"}),
                json!({"project":"demo", "id":"alpha-id", "useful":null}),
                json!({"project":"demo", "id":"alpha-id", "reset":false}),
                json!({"project":"demo", "id":"alpha-id", "reset":true, "useful":false}),
                json!({"project":"demo", "id":"alpha-id", "useful":true, "prompt":"private prompt"}),
                json!({"project":"elsewhere", "id":"alpha-id", "useful":true}),
                vote(" ", true),
                vote("alpha-", false),
                vote("global-id", true),
                vote("sealed", false),
                vote("' OR 1=1 --", true),
            ] {
                assert!(db.rate_memory(&args).is_err(), "{args}");
            }
            assert_eq!(db.conn.total_changes(), before);
        });
    }

    #[test]
    fn only_votes_learn_and_only_aggregates_are_stored() {
        with_db(|db, _| {
            let ids = ["alpha-id", "beta-id", "sealed", "alpha-id", "missing"];
            assert!(db.utility_scores("demo", &ids).unwrap().is_empty());
            assert!(db.utility_scores("demo", &[]).unwrap().is_empty());
            let response = db.rate_memory(&vote("alpha-id", true)).unwrap();
            assert_eq!(response["score"], 0.2);
            assert!(!response.to_string().contains("private"));
            db.rate_memory(&vote("beta-id", false)).unwrap();
            let changes = db.conn.total_changes();
            for _ in 0..3 {
                let scores = db.utility_scores("Demo", &ids).unwrap();
                assert_eq!(scores.len(), 2);
                assert!((scores["alpha-id"] - 0.2).abs() < 1e-5);
                assert!((scores["beta-id"] + 0.2).abs() < 1e-5);
            }
            assert_eq!(db.conn.total_changes(), changes);
            let stored: String = db
                .conn
                .query_row("SELECT group_concat(key || value) FROM config", [], |row| {
                    row.get(0)
                })
                .unwrap();
            for text in ["private", "prompt", "alpha-id", "beta-id"] {
                assert!(!stored.contains(text));
            }
            let balanced = db.rate_memory(&vote("alpha-id", false)).unwrap();
            assert!(balanced["score"].as_f64().unwrap().abs() < 1e-5);
            let mut reset = json!({"project":"other", "id":"alpha-id", "reset":true});
            assert!(db.rate_memory(&reset).is_err());
            reset["project"] = json!("demo");
            for _ in 0..2 {
                assert_eq!(db.rate_memory(&reset).unwrap()["score"], 0.0);
            }
            let scores = db.utility_scores("demo", &ids).unwrap();
            assert_eq!(scores.len(), 1);
            assert!(scores["beta-id"] < 0.0);
        });
    }

    #[test]
    fn old_votes_fade_on_reads_and_before_the_next_vote() {
        with_db(|db, _| {
            db.rate_memory(&vote("alpha-id", true)).unwrap();
            db.conn
                .execute(
                    "UPDATE config SET value = json_set(value, '$.rated_at', ?1)",
                    [Utc::now().timestamp() - HALF_LIFE_SECONDS],
                )
                .unwrap();
            let score = db.utility_scores("demo", &["alpha-id"]).unwrap()["alpha-id"];
            assert!((score - 0.5 / 4.5).abs() < 1e-5);
            let updated = db.rate_memory(&vote("alpha-id", false)).unwrap();
            assert!((updated["score"].as_f64().unwrap() + 0.5 / 5.5).abs() < 1e-5);
        });
    }

    #[test]
    fn votes_do_not_follow_a_move_replacement_or_conversion_to_a_secret() {
        with_db(|db, _| {
            let args = vote("alpha-id", true);
            db.rate_memory(&args).unwrap();
            let change = |set: &str| {
                db.conn
                    .execute(
                        &format!("UPDATE memories SET {set} WHERE id='alpha-id'"),
                        [],
                    )
                    .unwrap();
                for project in ["demo", "other"] {
                    assert!(db
                        .utility_scores(project, &["alpha-id"])
                        .unwrap()
                        .is_empty());
                }
            };
            change("project='other'");
            assert!(db.rate_memory(&args).is_err());
            change("project='demo', content='new body', content_hash='new-hash'");
            assert_eq!(db.rate_memory(&args).unwrap()["score"], 0.2);
            change("kind='credential'");
            assert!(db.rate_memory(&args).is_err());
            change("kind='note', expires_at='2000-01-01'");
            assert!(db.rate_memory(&args).is_err());
        });
    }

    #[test]
    fn corrupt_evidence_is_not_silently_overwritten_and_can_be_reset() {
        with_db(|db, _| {
            let args = vote("alpha-id", false);
            db.rate_memory(&args).unwrap();
            db.conn
                .execute("UPDATE config SET value='private'", [])
                .unwrap();
            assert!(!db.rate_memory(&args).unwrap_err().contains("private"));
            assert!(db.utility_scores("demo", &["alpha-id"]).is_err());
            db.rate_memory(&json!({"project":"demo", "id":"alpha-id", "reset":true}))
                .unwrap();
            assert_eq!(db.rate_memory(&args).unwrap()["score"], -0.2);
        });
    }

    #[test]
    fn concurrent_writers_keep_every_vote_and_scores_stay_bounded() {
        with_db(|db, path| {
            let writers = (0..4)
                .map(|_| Database::open_maintenance(path).unwrap())
                .collect::<Vec<_>>();
            let barrier = Barrier::new(writers.len());
            std::thread::scope(|scope| {
                for writer in writers {
                    let ready = &barrier;
                    scope.spawn(move || {
                        ready.wait();
                        for _ in 0..16 {
                            writer.rate_memory(&vote("alpha-id", true)).unwrap();
                        }
                    });
                }
            });
            let score = db.utility_scores("demo", &["alpha-id"]).unwrap()["alpha-id"];
            assert!((score - 64.0 / 68.0).abs() < 1e-5);
            assert!(score < 1.0);
        });
    }
}
