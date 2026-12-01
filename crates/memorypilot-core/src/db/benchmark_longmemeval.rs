use super::{compact_cuts, compact_limit, cut_text, CompactOptions, SearchConfidence, SearchResult};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{NaiveDateTime, TimeZone, Utc};
use rusqlite::{params, Connection};
use serde_json::json;

use super::{content_hash, Database};

/// Options for [`Database::benchmark_longmemeval`].
#[derive(Debug, Clone, Default)]
pub struct LongMemEvalOptions {
    /// Evaluate at most this many answerable questions.
    pub limit: Option<usize>,
    /// Run the extractive reader on the top-5 passages and score the
    /// answer string against the gold answer.
    pub reader: bool,
    /// End-to-end QA: an LLM answers from the retrieved turns and an LLM
    /// judge grades the answer, with the official LongMemEval prompts.
    pub end_to_end: Option<EndToEndOptions>,
    /// Context sizes (in retrieved turns) at which to report whether every
    /// gold session of a question is present. Costs one more search per
    /// question and no LLM call: it tells whether a wrong answer could have
    /// been right with a larger context, or had everything it needed.
    pub coverage_depths: Vec<usize>,
    /// Keep one question out of this many within each question type (and
    /// among the abstention questions): a sample spread like the full set.
    pub every: Option<usize>,
    /// The searches that feed a context (coverage and end-to-end) rescore
    /// the first 64 candidates, as `search_memory` does with `compact`.
    pub wide_rerank: bool,
    /// Calibration of the compact depth: every "how many" question, a total
    /// or an order gets twice `limit` (50 becomes 100) instead of the
    /// engine's two fifths more for a total or an order alone.
    pub compact_counts: bool,
}

/// Turns a compact context gets for `question`: the engine's depth, or the
/// calibration one with `compact_counts`.
fn compact_depth(question: &str, limit: usize, counts: bool) -> usize {
    let lower = question.to_lowercase();
    if counts && (super::search::asks_for_whole_set(question) || lower.contains("how many") || lower.contains("combien")) {
        (limit * 2).min(super::search::MAX_SEARCH_LIMIT)
    } else {
        compact_limit(question, limit)
    }
}

/// Settings of the end-to-end evaluation (see [`crate::llm`]).
#[derive(Clone)]
pub struct EndToEndOptions {
    /// OpenAI-compatible base URL, e.g. `https://api.openai.com/v1`.
    pub base_url: String,
    pub api_key: Option<String>,
    pub answer_model: String,
    pub judge_model: String,
    /// Official "Answer step by step" variant of the generation prompt.
    pub chain_of_thought: bool,
    /// Step-by-step prompt with reading instructions of our own (not the
    /// official wording): how to count, date and reconcile the excerpts.
    pub reading_guide: bool,
    /// Cap of the answer, in tokens. `None`: 500, or 800 step by step.
    pub answer_max_tokens: Option<u32>,
    /// Retrieved turns given to the reader (10 by default, never fewer).
    pub context_turns: usize,
    /// Turns of the same session added before and after each retrieved
    /// turn. Above zero the history is laid out one block per session.
    pub neighbor_turns: usize,
    /// Shortens the assistant turns ranked below the first few.
    pub assistant_trim: Option<AssistantTrim>,
}

/// How much of the assistant turns the reader is given. They are most of
/// the retrieved text and seldom hold the answer below the first ranks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AssistantTrim {
    /// Assistant turns ranked within the first `full_top` stay whole.
    pub full_top: usize,
    /// Characters kept of the others; zero leaves them out.
    pub chars: usize,
}

impl std::fmt::Debug for EndToEndOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EndToEndOptions")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("answer_model", &self.answer_model)
            .field("judge_model", &self.judge_model)
            .field("chain_of_thought", &self.chain_of_thought)
            .finish()
    }
}

/// The judge model of the official LongMemEval evaluation.
pub const OFFICIAL_JUDGE_MODEL: &str = "gpt-4o-2024-08-06";

/// One question graded by the LLM judge.
struct EndToEndOutcome {
    question_type: String,
    abstention: bool,
    correct: bool,
}

/// Running totals of the end-to-end evaluation.
#[derive(Default)]
struct EndToEndTotals {
    outcomes: Vec<EndToEndOutcome>,
    answer_prompt_tokens: u64,
    answer_completion_tokens: u64,
    judge_prompt_tokens: u64,
    judge_completion_tokens: u64,
    llm_ms: f64,
    /// Answers cut by `max_tokens` (finish_reason `length`).
    answers_truncated: usize,
    /// Verdicts cut at the official 10 tokens, then asked again.
    verdicts_retried: usize,
    /// False when the endpoint rejects `temperature` (Anthropic).
    temperature_sent: bool,
    hypotheses: Vec<serde_json::Value>,
    failures: Vec<serde_json::Value>,
}

/// Per-question outcome, accumulated into the report.
struct Outcome {
    question_type: String,
    in_top5: bool,
    /// Every gold session is in the top-5 (same as `in_top5` with one gold).
    all_in_top5: bool,
    in_top10: bool,
    best_rank: Option<usize>,
    /// Multi-session only: gold sessions present in the top-10 / total.
    coverage: Option<(usize, usize)>,
    top_cosine: f32,
    abstained: bool,
    qa: Option<QaScore>,
}

#[derive(Debug, Clone, Copy, Default)]
struct QaScore {
    exact: bool,
    f1: f64,
    contains: bool,
    answered: bool,
}

/// Per depth: the questions whose every gold session is among the turns
/// retrieved, over all questions and over those with several gold sessions.
fn context_coverage_report(depths: &[usize], rows: &[serde_json::Value]) -> serde_json::Value {
    if depths.is_empty() {
        return serde_json::Value::Null;
    }
    let complete = |row: &serde_json::Value, depth: usize| -> bool {
        row["gold_sessions_found_at"][depth.to_string()].as_u64() == row["gold_sessions"].as_u64()
    };
    let several: Vec<&serde_json::Value> = rows.iter().filter(|row| row["gold_sessions"].as_u64().unwrap_or(0) > 1).collect();
    let mut by_depth = serde_json::Map::new();
    for depth in depths {
        by_depth.insert(
            depth.to_string(),
            json!({
                "every_gold_session_present": format!("{}/{}", rows.iter().filter(|row| complete(row, *depth)).count(), rows.len()),
                "among_questions_with_several_gold_sessions": format!("{}/{}", several.iter().filter(|row| complete(row, *depth)).count(), several.len()),
            }),
        );
    }
    json!({ "depths_in_turns": depths, "by_depth": by_depth, "questions": rows })
}

impl Database {
    pub fn benchmark_longmemeval(
        dataset_path: &str,
        options: LongMemEvalOptions,
    ) -> Result<serde_json::Value, String> {
        eprintln!("[LongMemEval] Loading dataset: {}", dataset_path);
        let raw = std::fs::read_to_string(dataset_path)
            .map_err(|e| format!("Cannot read dataset: {}", e))?;

        let entries: Vec<serde_json::Value> =
            serde_json::from_str(&raw).map_err(|e| format!("Invalid JSON: {}", e))?;

        let total = entries.len();
        eprintln!("[LongMemEval] {} questions loaded", total);

        // Built before the slow embedding phase so a bad URL fails at once.
        let chat = options
            .end_to_end
            .as_ref()
            .map(|e2e| crate::llm::ChatClient::new(&e2e.base_url, e2e.api_key.clone()))
            .transpose()?;
        let mut e2e_totals = EndToEndTotals {
            temperature_sent: chat.as_ref().is_some_and(|client| client.sends_temperature()),
            ..EndToEndTotals::default()
        };

        let is_abstention = |entry: &serde_json::Value| {
            entry
                .get("question_id")
                .and_then(|v| v.as_str())
                .map(|qid| qid.ends_with("_abs"))
                .unwrap_or(false)
        };
        let answerable: Vec<&serde_json::Value> =
            entries.iter().filter(|e| !is_abstention(e)).collect();
        let abstention: Vec<&serde_json::Value> =
            entries.iter().filter(|e| is_abstention(e)).collect();

        let eval_count = options
            .limit
            .map(|lim| lim.min(answerable.len()))
            .unwrap_or(answerable.len());
        // Abstention questions are evaluated in proportion to the limit
        // so a quick `--limit 100` still exercises the verdict.
        let abs_count = match options.limit {
            Some(lim) if lim < answerable.len() => {
                ((lim as f64 / answerable.len() as f64) * abstention.len() as f64).ceil() as usize
            }
            _ => abstention.len(),
        }
        .min(abstention.len());
        eprintln!(
            "[LongMemEval] Evaluating {} answerable + {} abstention questions",
            eval_count, abs_count
        );

        let mut selected: Vec<(&serde_json::Value, bool)> = answerable
            .iter()
            .take(eval_count)
            .map(|e| (*e, false))
            .chain(abstention.iter().take(abs_count).map(|e| (*e, true)))
            .collect();
        if let Some(step) = options.every.filter(|step| *step > 1) {
            let mut seen: HashMap<String, usize> = HashMap::new();
            selected.retain(|(entry, is_abs)| {
                let kind = entry.get("question_type").and_then(|v| v.as_str()).unwrap_or("");
                let rank = seen.entry(format!("{}#{}", kind, is_abs)).or_default();
                *rank += 1;
                (*rank - 1).is_multiple_of(step)
            });
            eprintln!("[LongMemEval] Sample: 1 question in {} per type, {} questions kept", step, selected.len());
        }

        eprintln!("[LongMemEval] Phase 1: Pre-computing turn embeddings (global cache)...");
        let mut embedding_cache: HashMap<String, Vec<f32>> = HashMap::new();
        let mut unique_turns: Vec<(String, String)> = Vec::new();
        let mut seen_turns: HashSet<String> = HashSet::new();

        for (entry, _) in &selected {
            for turn in haystack_turns(entry) {
                if seen_turns.insert(turn.key.clone()) {
                    unique_turns.push((turn.key, turn.text));
                }
            }
        }

        let cache_conn = Self::open_lme_embedding_cache(dataset_path).ok();
        if let Some(conn) = cache_conn.as_ref() {
            for (key, text) in &unique_turns {
                let cache_key = format!("{}:{}", key, content_hash(text));
                let cached_blob = conn
                    .query_row(
                        "SELECT embedding FROM embeddings WHERE key = ?1",
                        params![cache_key],
                        |row| row.get::<_, Vec<u8>>(0),
                    )
                    .or_else(|_| {
                        conn.query_row(
                            "SELECT embedding FROM embeddings WHERE key = ?1",
                            params![key],
                            |row| row.get::<_, Vec<u8>>(0),
                        )
                    });
                if let Ok(blob) = cached_blob {
                    let vec = crate::embedding::blob_to_vec(&blob);
                    // Defence in depth: skip cached vectors whose dim
                    // doesn't match the active model. The cache key
                    // already includes the dim, but this guard means
                    // a half-migrated cache file never poisons a run.
                    if vec.len() == crate::embedding::vector_dim() {
                        embedding_cache.insert(key.clone(), vec);
                    }
                }
            }
        }

        let turns_to_embed: Vec<(String, String)> = unique_turns
            .into_iter()
            .filter(|(key, _)| !embedding_cache.contains_key(key))
            .collect();

        eprintln!(
            "[LongMemEval] {} unique turns ({} cached, {} to embed)",
            embedding_cache.len() + turns_to_embed.len(),
            embedding_cache.len(),
            turns_to_embed.len()
        );
        let batch_size = 256;
        for chunk_start in (0..turns_to_embed.len()).step_by(batch_size) {
            let chunk_end = (chunk_start + batch_size).min(turns_to_embed.len());
            let chunk_texts: Vec<&str> = turns_to_embed[chunk_start..chunk_end]
                .iter()
                .map(|(_, t)| t.as_str())
                .collect();
            let chunk_embeddings = crate::embedding::embed_batch(&chunk_texts)?;
            for (ci, emb) in chunk_embeddings.into_iter().enumerate() {
                let key = &turns_to_embed[chunk_start + ci].0;
                if let Some(conn) = cache_conn.as_ref() {
                    let text = &turns_to_embed[chunk_start + ci].1;
                    let cache_key = format!("{}:{}", key, content_hash(text));
                    let blob = crate::embedding::vec_to_blob(&emb);
                    let _ = conn.execute(
                        "INSERT OR REPLACE INTO embeddings (key, embedding) VALUES (?1, ?2)",
                        params![cache_key, blob],
                    );
                }
                embedding_cache.insert(key.clone(), emb);
            }
            if (chunk_start / batch_size) % 10 == 0 {
                eprintln!(
                    "[LongMemEval] Embedded {}/{} turns...",
                    chunk_end,
                    turns_to_embed.len()
                );
            }
        }
        eprintln!(
            "[LongMemEval] Phase 1 complete: {} embeddings cached ✓",
            embedding_cache.len()
        );

        if options.reader {
            eprintln!("[LongMemEval] Warming up the extractive reader...");
            crate::reader::warmup()?;
        }
        let supersede_pass = !matches!(
            std::env::var("MEMORYPILOT_LME_SUPERSEDE").as_deref(),
            Ok("0") | Ok("false") | Ok("off")
        );

        let mut outcomes: Vec<Outcome> = Vec::new();
        let mut abstention_outcomes: Vec<(f32, bool, Option<bool>)> = Vec::new();
        // Raw confidence signals per question, for offline calibration.
        let mut confidence_samples: Vec<serde_json::Value> = Vec::new();
        let mut total_search_ms = 0.0f64;
        let mut total_reader_ms = 0.0f64;
        let mut misses: Vec<serde_json::Value> = Vec::new();
        let mut coverage_rows: Vec<serde_json::Value> = Vec::new();
        let mut qa_failures: Vec<serde_json::Value> = Vec::new();

        for (qi, (entry, is_abs)) in selected.iter().enumerate() {
            let question = entry.get("question").and_then(|v| v.as_str()).unwrap_or("");
            let question_type = entry
                .get("question_type")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let gold_answer = entry
                .get("answer")
                .map(|v| match v {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_default();
            let answer_session_ids: Vec<String> = entry
                .get("answer_session_ids")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            if question.is_empty() {
                eprintln!("[LongMemEval] Skipping question {} (missing fields)", qi);
                continue;
            }
            let question_date = entry.get("question_date").and_then(|v| v.as_str());
            let question_now = question_date
                .and_then(parse_lme_date)
                .map(|naive| Utc.from_utc_datetime(&naive))
                .unwrap_or_else(Utc::now);

            let tmp_path = std::env::temp_dir().join(format!("memorypilot_lme_{}.db", qi));
            let mut db = match Self::open_lme_memory_db(qi) {
                Ok(db) => db,
                Err(memory_error) => {
                    let _ = std::fs::remove_file(&tmp_path);
                    let _ = std::fs::remove_file(tmp_path.with_extension("db-wal"));
                    let _ = std::fs::remove_file(tmp_path.with_extension("db-shm"));
                    match Self::open_lme_db(&tmp_path) {
                        Ok(d) => d,
                        Err(e) => {
                            eprintln!(
                                "[LongMemEval] Q{}: DB open failed: {}; memory fallback failed: {}",
                                qi, e, memory_error
                            );
                            continue;
                        }
                    }
                }
            };

            let haystack = haystack_turns(entry);
            let mut turn_count = 0usize;
            {
                let tx = match db.conn.transaction() {
                    Ok(tx) => tx,
                    Err(e) => {
                        eprintln!("[LongMemEval] Q{}: transaction failed: {}", qi, e);
                        continue;
                    }
                };

                for turn in &haystack {
                    let emb = match embedding_cache.get(&turn.key) {
                        Some(e) => e,
                        None => continue,
                    };
                    let blob = crate::embedding::vec_to_blob(emb);
                    let hash = content_hash(&turn.text);
                    // The row is dated at the session, not at benchmark
                    // time: that is what the temporal window and the
                    // recency prior key on, exactly as in production.
                    let created_at = turn
                        .session_day
                        .map(|naive| Utc.from_utc_datetime(&naive).to_rfc3339())
                        .unwrap_or_else(|| question_now.to_rfc3339());
                    let _ = tx.execute(
                        "INSERT INTO memories (id, content, kind, project, tags, source, importance, embedding, content_hash, created_at, updated_at)
                         VALUES (?1, ?2, 'session', NULL, ?6, 'longmemeval', 3, ?3, ?4, ?5, ?5)",
                        // The role tag is what a compact context keys on. It stays out
                        // of the full-text row below, so the ranking does not see it.
                        params![turn.key, turn.text, blob, hash, created_at, turn.tags_json()],
                    );
                    let _ = tx.execute(
                        "INSERT INTO memories_fts (rowid, content, tags, kind, project) VALUES ((SELECT rowid FROM memories WHERE id=?1), ?2, '[]', 'session', '')",
                        params![turn.key, turn.text],
                    );
                    let own_day = turn.session_day.map(|naive| naive.date());
                    for date in crate::temporal::extract_dates(&turn.text, own_day) {
                        let _ = tx.execute(
                            "INSERT INTO memory_entities (memory_id, entity_kind, entity_value) VALUES (?1, 'date', ?2)",
                            params![turn.key, date.format("%Y-%m-%d").to_string()],
                        );
                    }
                    turn_count += 1;
                }

                if let Err(e) = tx.commit() {
                    eprintln!("[LongMemEval] Q{}: commit failed: {}", qi, e);
                    continue;
                }
            }
            if supersede_pass {
                let _ = db.link_superseded_memories(None);
            }

            if qi % 50 == 0 {
                eprintln!(
                    "[LongMemEval] Q{}/{} ({}{}): {} turns indexed",
                    qi + 1,
                    selected.len(),
                    question_type,
                    if *is_abs { ", abstention" } else { "" },
                    turn_count
                );
            }

            let start = std::time::Instant::now();
            let (results, confidence) =
                match db.search_at(question_now, question, 10, None, None, None, None) {
                    Ok(r) => r,
                    Err(e) => {
                        eprintln!("[LongMemEval] Q{}: search failed: {}", qi, e);
                        let _ = std::fs::remove_file(&tmp_path);
                        continue;
                    }
                };
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            total_search_ms += elapsed_ms;
            confidence_samples.push(json!({
                "abs": *is_abs,
                "type": question_type,
                "cosine": (confidence.top_cosine as f64 * 10000.0).round() / 10000.0,
                "peak": (confidence.peak as f64 * 10000.0).round() / 10000.0,
                "cross": confidence.cross_score.map(|c| (c as f64 * 1000.0).round() / 1000.0),
                "margin": (confidence.margin * 10000.0).round() / 10000.0,
                "abstain": confidence.abstain,
            }));

            let reader_verdict = if options.reader {
                let passages: Vec<&str> = results
                    .iter()
                    .take(5)
                    .map(|r| r.memory.content.as_str())
                    .collect();
                let reader_start = std::time::Instant::now();
                let verdict = crate::reader::answer(question, &passages)
                    .map_err(|e| eprintln!("[LongMemEval] Q{}: reader failed: {}", qi, e))
                    .ok()
                    .flatten();
                total_reader_ms += reader_start.elapsed().as_secs_f64() * 1000.0;
                Some(verdict)
            } else {
                None
            };

            if let (Some(chat), Some(e2e)) = (chat.as_ref(), options.end_to_end.as_ref()) {
                let by_key: HashMap<&str, &HaystackTurn> =
                    haystack.iter().map(|turn| (turn.key.as_str(), turn)).collect();
                // A separate search for a larger context: the first ten, and
                // the retrieval metrics computed on them, stay what they are.
                let deeper = if e2e.context_turns > 10 {
                    // A compact context gets the engine's own depth for this question.
                    let turns = if options.wide_rerank { compact_depth(question, e2e.context_turns, options.compact_counts) } else { e2e.context_turns };
                    match Self::lme_context_search(&db, options.wide_rerank, question_now, question, turns) {
                        Ok((deeper, _)) => Some(deeper),
                        Err(error) => {
                            cleanup_lme_db(&tmp_path);
                            return Err(format!("context search failed on question {}: {}", qi + 1, error));
                        }
                    }
                } else {
                    None
                };
                let found: Vec<&SearchResult> = deeper
                    .as_ref()
                    .unwrap_or(&results)
                    .iter()
                    .filter(|result| by_key.contains_key(result.memory.id.as_str()))
                    .collect();
                let mut retrieved: Vec<&HaystackTurn> =
                    found.iter().filter_map(|result| by_key.get(result.memory.id.as_str()).copied()).collect();
                if e2e.neighbor_turns > 0 {
                    retrieved = with_neighbors(&retrieved, &by_key, e2e.neighbor_turns);
                }
                // The engine's own rule says which results a compact context
                // shortens; the turn is then cut on its text without the date prefix.
                let trimmed: Option<Vec<HaystackTurn>> = e2e.assistant_trim.map(|trim| {
                    let ranked: Vec<SearchResult> = found.iter().map(|result| (*result).clone()).collect();
                    let cuts = compact_cuts(&ranked, CompactOptions { full_top: trim.full_top, chars: trim.chars }.for_query(question));
                    trim_assistant_turns(&retrieved, &cuts, trim.chars)
                });
                if let Some(trimmed) = trimmed.as_ref() {
                    retrieved = trimmed.iter().collect();
                }
                if retrieved.is_empty() {
                    cleanup_lme_db(&tmp_path);
                    return Err(format!("no turn left for the reader on question {}: every retrieved turn was left out", qi + 1));
                }
                let question_id = entry.get("question_id").and_then(|v| v.as_str()).unwrap_or("");
                let item = EndToEndQuestion {
                    question_type,
                    question,
                    question_date: question_date.unwrap_or(""),
                    gold_answer: &gold_answer,
                    abstention: *is_abs,
                };
                let graded = Self::lme_end_to_end(chat, e2e, &retrieved, &item);
                let (hypothesis, correct, usage) = match graded {
                    Ok(graded) => graded,
                    Err(error) => {
                        cleanup_lme_db(&tmp_path);
                        return Err(format!("end-to-end evaluation failed on question {} ({}): {}", qi + 1, question_id, error));
                    }
                };
                e2e_totals.answer_prompt_tokens += usage.answer_prompt_tokens;
                e2e_totals.answer_completion_tokens += usage.answer_completion_tokens;
                e2e_totals.judge_prompt_tokens += usage.judge_prompt_tokens;
                e2e_totals.judge_completion_tokens += usage.judge_completion_tokens;
                e2e_totals.llm_ms += usage.elapsed_ms;
                e2e_totals.answers_truncated += usize::from(usage.answer_truncated);
                e2e_totals.verdicts_retried += usize::from(usage.verdict_retried);
                if !correct && e2e_totals.failures.len() < 60 {
                    e2e_totals.failures.push(json!({
                        "question_id": question_id,
                        "question_type": question_type,
                        "abstention": *is_abs,
                        "question": question,
                        "gold": gold_answer,
                        "hypothesis": hypothesis,
                    }));
                }
                e2e_totals.hypotheses.push(json!({
                    "question_id": question_id,
                    "hypothesis": hypothesis,
                    "autoeval_label": correct,
                }));
                e2e_totals.outcomes.push(EndToEndOutcome {
                    question_type: question_type.to_string(),
                    abstention: *is_abs,
                    correct,
                });
                let graded_count = e2e_totals.outcomes.len();
                if graded_count.is_multiple_of(10) {
                    let right = e2e_totals.outcomes.iter().filter(|o| o.correct).count();
                    eprintln!(
                        "[LongMemEval] end-to-end {}/{}: accuracy {:.1}%",
                        graded_count,
                        selected.len(),
                        right as f64 / graded_count as f64 * 100.0
                    );
                }
            }

            if *is_abs {
                let reader_abstained = reader_verdict.as_ref().map(|verdict| verdict.is_none());
                abstention_outcomes.push((confidence.top_cosine, confidence.abstain, reader_abstained));
                cleanup_lme_db(&tmp_path);
                continue;
            }

            let result_ids: Vec<&str> = results.iter().map(|r| r.memory.id.as_str()).collect();
            if let Some(deepest) = options.coverage_depths.iter().copied().max() {
                // A separate search: a larger limit may reorder the first ten.
                // A compact search reaches deeper for a total or an order:
                // the rows keep every returned turn, priced at that depth.
                let deepest = if options.wide_rerank { compact_depth(question, deepest, options.compact_counts) } else { deepest };
                match Self::lme_context_search(&db, options.wide_rerank, question_now, question, deepest) {
                    Ok((deep, _)) => {
                        let ids: Vec<&str> = deep.iter().map(|r| r.memory.id.as_str()).collect();
                        let mut covered = serde_json::Map::new();
                        for depth in &options.coverage_depths {
                            let found = answer_session_ids
                                .iter()
                                .filter(|gold| ids.iter().take(*depth).any(|id| id.starts_with(gold.as_str())))
                                .count();
                            covered.insert(depth.to_string(), json!(found));
                        }
                        // Finding a session is not finding the turn that holds
                        // the answer: counted apart, on the turns the dataset marks.
                        let evidence: Vec<&str> = haystack.iter().filter(|turn| turn.evidence).map(|turn| turn.key.as_str()).collect();
                        let mut evidence_found = serde_json::Map::new();
                        for depth in &options.coverage_depths {
                            let found = evidence.iter().filter(|key| ids.iter().take(*depth).any(|id| id == *key)).count();
                            evidence_found.insert(depth.to_string(), json!(found));
                        }
                        // What widening the first ten turns would bring in.
                        let first_ten: Vec<(&str, usize)> = ids.iter().take(10).filter_map(|id| turn_position(id)).collect();
                        let within = |key: &&str, span: Option<usize>| -> bool {
                            let Some((session, index)) = turn_position(key) else { return false };
                            first_ten.iter().any(|(hit_session, hit_index)| {
                                *hit_session == session && span.is_none_or(|span| hit_index.abs_diff(index) <= span)
                            })
                        };
                        // Every returned turn in rank order, and every marked
                        // turn with its rank: enough to price a smaller or a
                        // trimmed context without another search.
                        let turn_of: HashMap<&str, &HaystackTurn> = haystack.iter().map(|turn| (turn.key.as_str(), turn)).collect();
                        let returned: Vec<serde_json::Value> = ids
                            .iter()
                            .filter_map(|id| turn_of.get(id))
                            .map(|turn| json!({ "key": turn.key, "role": turn.role, "chars": turn.content.chars().count(), "evidence": turn.evidence }))
                            .collect();
                        let marked: Vec<serde_json::Value> = haystack
                            .iter()
                            .filter(|turn| turn.evidence)
                            .map(|turn| json!({
                                "key": turn.key,
                                "role": turn.role,
                                "chars": turn.content.chars().count(),
                                "rank": ids.iter().position(|id| *id == turn.key).map(|position| position + 1),
                            }))
                            .collect();
                        coverage_rows.push(json!({
                            "returned": returned,
                            "marked": marked,
                            "question_id": entry.get("question_id").and_then(|v| v.as_str()).unwrap_or(""),
                            "question_type": question_type,
                            // Assistant turns a compact context keeps whole for this question.
                            "assistant_full_top": CompactOptions::default().for_query(question).full_top,
                            // How many turns a compact context of 10 would get for it (10: no extension).
                            "compact_depth_of_10": if options.wide_rerank { compact_depth(question, 10, options.compact_counts) } else { 10 },
                            "gold_sessions": answer_session_ids.len(),
                            "turns_returned": ids.len(),
                            "gold_sessions_found_at": covered,
                            "evidence_turns": evidence.len(),
                            "evidence_turns_found_at": evidence_found,
                            "evidence_turns_in_top10_with_neighbors": {
                                "1": evidence.iter().filter(|key| within(key, Some(1))).count(),
                                "2": evidence.iter().filter(|key| within(key, Some(2))).count(),
                                "whole_session": evidence.iter().filter(|key| within(key, None)).count(),
                            },
                        }));
                    }
                    Err(e) => eprintln!("[LongMemEval] Q{}: coverage search failed: {}", qi, e),
                }
            }
            let matches_gold =
                |id: &&str| -> bool { answer_session_ids.iter().any(|gold| id.starts_with(gold)) };

            let in_top5 = result_ids.iter().take(5).any(matches_gold);
            let all_in_top5 = in_top5
                && answer_session_ids
                    .iter()
                    .all(|gold| result_ids.iter().take(5).any(|id| id.starts_with(gold.as_str())));
            let in_top10 = result_ids.iter().take(10).any(matches_gold);
            let best_rank = result_ids.iter().take(10).position(matches_gold);
            let coverage = if answer_session_ids.len() > 1 {
                let covered = answer_session_ids
                    .iter()
                    .filter(|gold| result_ids.iter().take(10).any(|id| id.starts_with(gold.as_str())))
                    .count();
                Some((covered, answer_session_ids.len()))
            } else {
                None
            };

            if !in_top5 {
                misses.push(json!({
                    "index": qi + 1,
                    "question_type": question_type,
                    "question": question,
                    "answer_session_ids": answer_session_ids,
                    "top10_ids": result_ids.iter().take(10).copied().collect::<Vec<_>>(),
                    "top5_hit": in_top5,
                    "top10_hit": in_top10,
                    "top_results": results.iter().take(5).map(|result| json!({
                        "id": result.memory.id,
                        "score": result.score,
                        "preview": result.memory.content.chars().take(220).collect::<String>(),
                    })).collect::<Vec<_>>(),
                }));
            }

            let qa = reader_verdict.map(|verdict| {
                let score = match verdict.as_ref() {
                    Some(found) => score_answer(&found.text, &gold_answer),
                    None => QaScore::default(),
                };
                if !score.contains && qa_failures.len() < 60 {
                    qa_failures.push(json!({
                        "index": qi + 1,
                        "question_type": question_type,
                        "question": question,
                        "gold": gold_answer,
                        "predicted": verdict.as_ref().map(|found| found.text.clone()),
                        "reader_score": verdict.as_ref().map(|found| (found.score * 100.0).round() / 100.0),
                        "gold_in_top5": in_top5,
                    }));
                }
                score
            });

            outcomes.push(Outcome {
                question_type: question_type.to_string(),
                in_top5,
                all_in_top5,
                in_top10,
                best_rank,
                coverage,
                top_cosine: confidence.top_cosine,
                abstained: confidence.abstain,
                qa,
            });

            let done = outcomes.len();
            if done.is_multiple_of(10) || done == eval_count {
                let hits5 = outcomes.iter().filter(|o| o.in_top5).count();
                let hits10 = outcomes.iter().filter(|o| o.in_top10).count();
                eprintln!(
                    "[LongMemEval] {}/{} — R@5: {:.1}% R@10: {:.1}% ({} turns indexed)",
                    done,
                    eval_count,
                    hits5 as f64 / done as f64 * 100.0,
                    hits10 as f64 / done as f64 * 100.0,
                    turn_count
                );
            }

            cleanup_lme_db(&tmp_path);
        }

        let actual_count = outcomes.len().max(1) as f64;
        let pct = |value: f64| (value * 1000.0).round() / 10.0;
        let hits_r1 = outcomes.iter().filter(|o| o.best_rank == Some(0)).count();
        let hits_r5 = outcomes.iter().filter(|o| o.in_top5).count();
        let hits_all_r5 = outcomes.iter().filter(|o| o.all_in_top5).count();
        let hits_r10 = outcomes.iter().filter(|o| o.in_top10).count();
        let ndcg_sum: f64 = outcomes
            .iter()
            .map(|o| o.best_rank.map(|pos| 1.0 / (pos as f64 + 2.0).log2()).unwrap_or(0.0))
            .sum();
        let mrr_sum: f64 = outcomes
            .iter()
            .map(|o| o.best_rank.map(|pos| 1.0 / (pos as f64 + 1.0)).unwrap_or(0.0))
            .sum();
        let searched = (outcomes.len() + abstention_outcomes.len()).max(1) as f64;
        let avg_ms = (total_search_ms / searched * 100.0).round() / 100.0;

        let coverage_values: Vec<f64> = outcomes
            .iter()
            .filter_map(|o| o.coverage.map(|(covered, total)| covered as f64 / total as f64))
            .collect();
        let coverage_all = outcomes
            .iter()
            .filter(|o| matches!(o.coverage, Some((covered, total)) if covered == total))
            .count();

        let mut by_category = serde_json::Map::new();
        let mut categories: Vec<&str> = outcomes.iter().map(|o| o.question_type.as_str()).collect();
        categories.sort();
        categories.dedup();
        for category in categories {
            let items: Vec<&Outcome> = outcomes
                .iter()
                .filter(|o| o.question_type == category)
                .collect();
            let c = items.len() as f64;
            let mut entry = json!({
                "count": items.len(),
                "recall_at_5": format!("{:.1}%", items.iter().filter(|o| o.in_top5).count() as f64 / c * 100.0),
                "recall_at_10": format!("{:.1}%", items.iter().filter(|o| o.in_top10).count() as f64 / c * 100.0),
                "ndcg_at_10": format!("{:.1}%", items.iter().map(|o| o.best_rank.map(|pos| 1.0 / (pos as f64 + 2.0).log2()).unwrap_or(0.0)).sum::<f64>() / c * 100.0),
                "mrr": format!("{:.1}%", items.iter().map(|o| o.best_rank.map(|pos| 1.0 / (pos as f64 + 1.0)).unwrap_or(0.0)).sum::<f64>() / c * 100.0),
            });
            let category_coverage: Vec<f64> = items
                .iter()
                .filter_map(|o| o.coverage.map(|(covered, total)| covered as f64 / total as f64))
                .collect();
            if !category_coverage.is_empty() {
                entry["gold_coverage_at_10"] = json!(format!(
                    "{:.1}%",
                    category_coverage.iter().sum::<f64>() / category_coverage.len() as f64 * 100.0
                ));
            }
            if options.reader {
                let scored: Vec<QaScore> = items.iter().filter_map(|o| o.qa).collect();
                if !scored.is_empty() {
                    entry["qa"] = qa_summary(&scored);
                }
            }
            by_category.insert(category.to_string(), entry);
        }

        // Abstention: the verdict should fire on `_abs` questions and stay
        // quiet on answerable ones. Cosine percentiles of both groups are
        // reported so the threshold can be re-calibrated from the data.
        let abs_total = abstention_outcomes.len();
        let abs_correct = abstention_outcomes.iter().filter(|(_, abstained, _)| *abstained).count();
        let false_abstain = outcomes.iter().filter(|o| o.abstained).count();
        let mut abs_cosines: Vec<f32> = abstention_outcomes.iter().map(|(c, _, _)| *c).collect();
        let mut ans_cosines: Vec<f32> = outcomes.iter().map(|o| o.top_cosine).collect();
        abs_cosines.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        ans_cosines.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let sweep: Vec<serde_json::Value> = [0.30, 0.35, 0.40, 0.42, 0.45, 0.50, 0.55]
            .iter()
            .map(|threshold| {
                let caught = abs_cosines.iter().filter(|c| **c < *threshold).count();
                let lost = ans_cosines.iter().filter(|c| **c < *threshold).count();
                json!({
                    "cosine_below": threshold,
                    "abstention_caught": format!("{}/{}", caught, abs_total),
                    "answerable_lost": format!("{}/{}", lost, outcomes.len()),
                })
            })
            .collect();
        let abstention_report = json!({
            "questions": abs_total,
            "threshold_cosine": super::SearchConfidence::abstain_cosine(),
            "abstained_correctly": abs_correct,
            "abstention_accuracy": if abs_total > 0 { format!("{:.1}%", abs_correct as f64 / abs_total as f64 * 100.0) } else { "n/a".into() },
            "false_abstention_on_answerable": format!("{}/{} ({:.1}%)", false_abstain, outcomes.len(), false_abstain as f64 / actual_count * 100.0),
            "reader_abstained_on_abstention": abstention_outcomes.iter().filter(|(_, _, reader)| *reader == Some(true)).count(),
            "top_cosine_percentiles": {
                "abstention": percentiles(&abs_cosines),
                "answerable": percentiles(&ans_cosines),
            },
            "threshold_sweep": sweep,
            "samples": confidence_samples,
        });

        let mut report = json!({
            "benchmark": "LongMemEval-S (ICLR 2025)",
            "dataset": dataset_path,
            "questions_total": total,
            "questions_evaluated": outcomes.len(),
            "questions_abstention_evaluated": abs_total,
            "granularity": "turn",
            "embedding_model": crate::embedding::model_label(),
            "search_engine": if options.wide_rerank { "BM25 + cosine RRF (k=40) → cross-encoder over 64, kept in its order; temporal window; supersede links" } else { "BM25 + cosine RRF (k=40) → cross-encoder → MMR → session fusion; temporal window; supersede links" },
            "context_rerank_width": if options.wide_rerank { json!(crate::reranking::WIDE_RERANK_WIDTH) } else { json!("default") },
            "supersede_pass": supersede_pass,
            "mmr_lambda": crate::diversity::lambda(),
            "metrics": {
                "recall_at_1": format!("{}%", pct(hits_r1 as f64 / actual_count)),
                "recall_at_5": format!("{}%", pct(hits_r5 as f64 / actual_count)),
                "recall_all_at_5": format!("{}%", pct(hits_all_r5 as f64 / actual_count)),
                "recall_at_10": format!("{}%", pct(hits_r10 as f64 / actual_count)),
                "ndcg_at_10": format!("{}%", pct(ndcg_sum / actual_count)),
                "mrr": format!("{}%", pct(mrr_sum / actual_count)),
                "multi_session_gold_coverage_at_10": if coverage_values.is_empty() { "n/a".to_string() } else {
                    format!("{}%", pct(coverage_values.iter().sum::<f64>() / coverage_values.len() as f64))
                },
                "multi_session_all_gold_at_10": if coverage_values.is_empty() { "n/a".to_string() } else {
                    format!("{}/{} ({}%)", coverage_all, coverage_values.len(), pct(coverage_all as f64 / coverage_values.len() as f64))
                },
                "avg_search_latency_ms": avg_ms,
            },
            "abstention": abstention_report,
            "context_coverage": context_coverage_report(&options.coverage_depths, &coverage_rows),
            "misses": misses,
            "gold_ranks": outcomes.iter().map(|o| o.best_rank).collect::<Vec<_>>(),
            "by_category": by_category,
        });

        if options.reader {
            let scored: Vec<QaScore> = outcomes.iter().filter_map(|o| o.qa).collect();
            let mut qa = qa_summary(&scored);
            qa["reader_model"] = json!(crate::reader::READER_REPO);
            qa["judge"] = json!("SQuAD-style normalised exact-match / token-F1 / containment against the gold answer — not the official GPT-4o judge");
            qa["avg_reader_latency_ms"] = json!((total_reader_ms / searched * 100.0).round() / 100.0);
            qa["failures_sample"] = json!(qa_failures);
            report["qa"] = qa;
        }

        if let Some(e2e) = options.end_to_end.as_ref() {
            report["end_to_end"] = end_to_end_report(e2e, &e2e_totals, selected.len(), options.wide_rerank, options.compact_counts);
        }

        Ok(report)
    }

    /// Answers `question` from the retrieved turns, then has the judge
    /// grade the answer. Returns the hypothesis, the verdict and the usage.
    fn lme_end_to_end(
        chat: &crate::llm::ChatClient,
        e2e: &EndToEndOptions,
        retrieved: &[&HaystackTurn],
        item: &EndToEndQuestion<'_>,
    ) -> Result<(String, bool, EndToEndUsage), String> {
        // Resolved first: an unknown question type costs no answer tokens.
        let judge_template = e2e_judge_template(item.question_type, item.abstention)?;
        let start = std::time::Instant::now();
        let history = if e2e.neighbor_turns > 0 { e2e_history_by_session(retrieved) } else { e2e_history(retrieved) };
        let answer_prompt = e2e_answer_prompt(&history, item.question_date, item.question, e2e);
        let max_tokens = e2e_answer_max_tokens(e2e);
        let answer = chat.complete(&e2e.answer_model, &answer_prompt, max_tokens)?;
        let judge_prompt = fill_template(judge_template, &[item.question, item.gold_answer, &answer.text]);
        let verdict = judge_verdict(chat, &e2e.judge_model, &judge_prompt)?;
        let usage = EndToEndUsage {
            answer_prompt_tokens: answer.prompt_tokens,
            answer_completion_tokens: answer.completion_tokens,
            judge_prompt_tokens: verdict.prompt_tokens,
            judge_completion_tokens: verdict.completion_tokens,
            elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
            answer_truncated: answer.truncated,
            verdict_retried: verdict.retried,
        };
        Ok((answer.text, verdict.yes, usage))
    }

    /// Has `e2e.judge_model` grade again the answers saved in the results
    /// file of an earlier `--e2e` run: no search and no reader call, only
    /// one verdict per saved answer. Reports the new accuracy and every
    /// question the two judges disagree on.
    pub fn rejudge_longmemeval(
        dataset_path: &str,
        results_path: &str,
        e2e: &EndToEndOptions,
    ) -> Result<serde_json::Value, String> {
        let read = |path: &str| -> Result<serde_json::Value, String> {
            let raw = std::fs::read_to_string(path).map_err(|error| format!("Cannot read {}: {}", path, error))?;
            serde_json::from_str(&raw).map_err(|error| format!("Invalid JSON in {}: {}", path, error))
        };
        let dataset = read(dataset_path)?;
        let entries = dataset.as_array().ok_or_else(|| format!("{} is not a list of questions", dataset_path))?;
        let results = read(results_path)?;
        let source = results
            .get("end_to_end")
            .filter(|value| value.is_object())
            .ok_or_else(|| format!("{} holds no end_to_end section: it is not the output of an --e2e run", results_path))?;
        let items = rejudge_items(entries, source)?;
        // Every prompt is built before the first call: a question type
        // without a judge prompt costs no token.
        let prompts = items
            .iter()
            .map(|item| {
                let template = e2e_judge_template(&item.question_type, item.abstention)
                    .map_err(|error| format!("question {}: {}", item.question_id, error))?;
                Ok(fill_template(template, &[&item.question, &item.gold_answer, &item.hypothesis]))
            })
            .collect::<Result<Vec<String>, String>>()?;
        let chat = crate::llm::ChatClient::new(&e2e.base_url, e2e.api_key.clone())?;
        eprintln!("[LongMemEval] Grading {} saved answers again with {}", items.len(), e2e.judge_model);
        let mut verdicts = Vec::with_capacity(items.len());
        for (index, (item, prompt)) in items.iter().zip(&prompts).enumerate() {
            let verdict = judge_verdict(&chat, &e2e.judge_model, prompt)
                .map_err(|error| format!("judge failed on answer {} ({}): {}", index + 1, item.question_id, error))?;
            verdicts.push(verdict);
            if (index + 1).is_multiple_of(25) {
                let right = verdicts.iter().filter(|verdict| verdict.yes).count();
                eprintln!("[LongMemEval] judged {}/{}: accuracy {:.1}%", index + 1, items.len(), right as f64 / (index + 1) as f64 * 100.0);
            }
        }
        Ok(rejudge_report(e2e, results_path, source, &items, &verdicts, chat.sends_temperature()))
    }

    /// The search that feeds a context: wide rerank when asked, as
    /// `search_memory` does with `compact`.
    fn lme_context_search(
        db: &Database,
        wide_rerank: bool,
        now: chrono::DateTime<Utc>,
        question: &str,
        limit: usize,
    ) -> Result<(Vec<SearchResult>, SearchConfidence), String> {
        if wide_rerank {
            db.search_wide_at(now, question, limit, None, None, None, None)
        } else {
            db.search_at(now, question, limit, None, None, None, None)
        }
    }

    fn lme_temporal_prefix(session_date: Option<&str>, question_date: Option<&str>) -> String {
        let session_date = match session_date {
            Some(value) if !value.trim().is_empty() => value.trim(),
            _ => return String::new(),
        };
        let mut parts = vec![format!("date: {}", session_date)];

        if let Some(day_start) = session_date.find('(') {
            if let Some(day_end) = session_date[day_start + 1..].find(')') {
                let weekday = &session_date[day_start + 1..day_start + 1 + day_end];
                if !weekday.is_empty() {
                    parts.push(format!("weekday: {}", weekday));
                }
            }
        }

        if let (Some(session_dt), Some(question_dt)) =
            (parse_lme_date(session_date), question_date.and_then(parse_lme_date))
        {
            let days_ago = (question_dt.date() - session_dt.date()).num_days();
            if days_ago >= 0 {
                parts.push(format!("{} days ago", days_ago));
                let weeks = ((days_ago as f64) / 7.0).round() as i64;
                if weeks >= 1 {
                    parts.push(format!("{} weeks ago", weeks));
                    if weeks == 1 {
                        parts.push("last week".to_string());
                    }
                }
                let months = ((days_ago as f64) / 30.0).round() as i64;
                if months >= 1 {
                    parts.push(format!("{} months ago", months));
                }
                if (1..=7).contains(&days_ago) {
                    if let Some(day_start) = session_date.find('(') {
                        if let Some(day_end) = session_date[day_start + 1..].find(')') {
                            let weekday = &session_date[day_start + 1..day_start + 1 + day_end];
                            parts.push(format!("last {}", weekday));
                        }
                    }
                }
            }
        }

        format!("[{}] ", parts.join("; "))
    }

    fn open_lme_db(path: &Path) -> Result<Self, String> {
        let conn = Connection::open(path).map_err(|e| format!("SQLite open: {}", e))?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA cache_size = -4000;
            PRAGMA foreign_keys = ON;
        ",
        )
        .map_err(|e| format!("Pragma: {}", e))?;

        let mut read_pool = Vec::with_capacity(1);
        let rc = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| format!("Read pool: {}", e))?;
        let _ = rc.execute_batch("PRAGMA cache_size = -2000;");
        read_pool.push(Mutex::new(rc));

        let db = Self {
            conn,
            read_pool,
            ann: None,
            ann_warm_complete: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        db.init_schema()?;
        db.apply_migrations()?;
        Ok(db)
    }

    fn open_lme_memory_db(index: usize) -> Result<Self, String> {
        let uri = format!("file:memorypilot_lme_{}?mode=memory&cache=shared", index);
        let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
            | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
            | rusqlite::OpenFlags::SQLITE_OPEN_URI
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&uri, flags)
            .map_err(|e| format!("SQLite memory open: {}", e))?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = MEMORY;
            PRAGMA synchronous = OFF;
            PRAGMA cache_size = -4000;
            PRAGMA foreign_keys = ON;
        ",
        )
        .map_err(|e| format!("Memory pragma: {}", e))?;

        let mut read_pool = Vec::with_capacity(1);
        let rc = Connection::open_with_flags(&uri, flags)
            .map_err(|e| format!("Memory read pool: {}", e))?;
        let _ = rc.execute_batch("PRAGMA cache_size = -2000;");
        read_pool.push(Mutex::new(rc));

        let db = Self {
            conn,
            read_pool,
            ann: None,
            ann_warm_complete: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        db.init_schema()?;
        db.apply_migrations()?;
        Ok(db)
    }

    fn open_lme_embedding_cache(dataset_path: &str) -> Result<Connection, String> {
        let metadata =
            std::fs::metadata(dataset_path).map_err(|e| format!("Cache metadata: {}", e))?;
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        // Include the active embedding dim in the cache key so a model
        // swap (e.g. small → large) automatically picks up a fresh
        // cache file. Without this guard the bench loads 384-dim blobs
        // produced by a previous run and feeds them to a 1024-dim
        // query — every cosine similarity collapses to 0 and recall
        // drops to single-digits. Cheap to do, catches the foot-gun.
        let model_dim = crate::embedding::vector_dim();
        let cache_key = content_hash(&format!(
            "{}:{}:{}:dim{}",
            dataset_path,
            metadata.len(),
            modified,
            model_dim
        ));
        let cache_dir = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("target")
            .join("longmemeval-cache");
        std::fs::create_dir_all(&cache_dir).map_err(|e| format!("Cache dir: {}", e))?;
        let cache_path = cache_dir.join(format!("embeddings_{}.sqlite", cache_key));
        let conn = Connection::open(cache_path).map_err(|e| format!("Cache open: {}", e))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS embeddings (
                 key TEXT PRIMARY KEY,
                 embedding BLOB NOT NULL
             );",
        )
        .map_err(|e| format!("Cache schema: {}", e))?;
        Ok(conn)
    }
}

/// One haystack turn ready for indexing.
#[derive(Clone)]
struct HaystackTurn {
    key: String,
    text: String,
    session_day: Option<NaiveDateTime>,
    /// Raw `haystack_dates` value, as the official generation prompt shows it.
    session_date: String,
    role: String,
    content: String,
    /// The dataset marks the turns that hold the answer (`has_answer`).
    evidence: bool,
}

impl HaystackTurn {
    /// The `tags` column of the turn's memory: the assistant's turns carry
    /// the tag a compact context keys on.
    fn tags_json(&self) -> &'static str {
        if self.role == "assistant" {
            concat!("[\"", "role:assistant", "\"]")
        } else {
            "[]"
        }
    }
}

/// Every non-empty turn of a question's haystack, with the same
/// `[date …] role: content` text the embedding cache is keyed on.
fn haystack_turns(entry: &serde_json::Value) -> Vec<HaystackTurn> {
    let question_date = entry.get("question_date").and_then(|v| v.as_str());
    let Some(sessions) = entry.get("haystack_sessions").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let Some(session_ids) = entry.get("haystack_session_ids").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let session_dates = entry.get("haystack_dates").and_then(|v| v.as_array());
    let mut turns = Vec::new();
    for (si, (session, sid_val)) in sessions.iter().zip(session_ids.iter()).enumerate() {
        let fallback_sid = format!("session_{}", si);
        let sid = sid_val.as_str().unwrap_or(&fallback_sid);
        let session_date = session_dates
            .and_then(|dates| dates.get(si))
            .and_then(|value| value.as_str());
        let temporal_prefix = Database::lme_temporal_prefix(session_date, question_date);
        let session_day = session_date.and_then(parse_lme_date);
        let Some(session_turns) = session.as_array() else {
            continue;
        };
        for (ti, turn) in session_turns.iter().enumerate() {
            let content = turn.get("content").and_then(|v| v.as_str()).unwrap_or("");
            if content.is_empty() {
                continue;
            }
            let role = turn.get("role").and_then(|v| v.as_str()).unwrap_or("user");
            turns.push(HaystackTurn {
                key: format!("{}__t{}", sid, ti),
                text: format!("{}{}: {}", temporal_prefix, role, content),
                session_day,
                session_date: session_date.unwrap_or("").to_string(),
                role: role.to_string(),
                content: content.to_string(),
                evidence: turn.get("has_answer").and_then(|v| v.as_bool()).unwrap_or(false),
            });
        }
    }
    turns
}

fn parse_lme_date(value: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(value.trim(), "%Y/%m/%d (%a) %H:%M").ok()
}

fn cleanup_lme_db(tmp_path: &Path) {
    let _ = std::fs::remove_file(tmp_path);
    let _ = std::fs::remove_file(tmp_path.with_extension("db-wal"));
    let _ = std::fs::remove_file(tmp_path.with_extension("db-shm"));
}

fn percentiles(sorted: &[f32]) -> serde_json::Value {
    if sorted.is_empty() {
        return json!(null);
    }
    let at = |fraction: f64| {
        let index = ((sorted.len() - 1) as f64 * fraction).round() as usize;
        (sorted[index] as f64 * 1000.0).round() / 1000.0
    };
    json!({ "p10": at(0.10), "p25": at(0.25), "p50": at(0.50), "p75": at(0.75), "p90": at(0.90) })
}

// ─── End-to-end QA with an LLM judge ────────────────────────────────
//
// Prompts copied verbatim from the official LongMemEval repository
// (github.com/xiaowu0162/LongMemEval, MIT licence):
// src/generation/run_generation.py (history-chats variant) and
// src/evaluation/evaluate_qa.py (get_anscheck_prompt).

const E2E_ANSWER_PROMPT: &str = "I will give you several history chats between you and a user. Please answer the question based on the relevant chat history.\n\n\nHistory Chats:\n\n{}\n\nCurrent Date: {}\nQuestion: {}\nAnswer:";
const E2E_ANSWER_PROMPT_COT: &str = "I will give you several history chats between you and a user. Please answer the question based on the relevant chat history. Answer the question step by step: first extract all the relevant information, and then reason over the information to get the answer.\n\n\nHistory Chats:\n\n{}\n\nCurrent Date: {}\nQuestion: {}\nAnswer (step by step):";

/// Not part of the official benchmark: the step-by-step prompt with the
/// mistakes a reader makes on excerpts spelled out. The judge is unchanged.
const E2E_ANSWER_PROMPT_GUIDE: &str = "I will give you several history chats between you and a user. Please answer the question based on the relevant chat history. Answer the question step by step: first extract all the relevant information, and then reason over the information to get the answer.\n\nHow to read the chats:\n- They are excerpts of past sessions. Each session starts with its date, and a message ending with [...] was shortened.\n- First quote every passage that bears on the question, each with its session date. Read every session: the answer is often spread over several of them.\n- If the question asks how many, how much in total, or for a list: write out each distinct item with its session date, merge the mentions of one same event or object, then count or add.\n- If a fact changes from one session to another, the most recent session is the current one.\n- For a question about time (how long ago, how many days between, which came first): write the dates involved and compute from them and from the Current Date. An expression such as \"last week\" or \"yesterday\" inside a message is relative to the date of its session.\n- For advice or a suggestion, use what the chats say about the user's tastes, habits and situation.\n- If the chats do not hold what the question needs, say that the information was not mentioned instead of guessing.\nFinish with one sentence that states the final answer.\n\n\nHistory Chats:\n\n{}\n\nCurrent Date: {}\nQuestion: {}\nAnswer (step by step):";

const JUDGE_DEFAULT: &str = "I will give you a question, a correct answer, and a response from a model. Please answer yes if the response contains the correct answer. Otherwise, answer no. If the response is equivalent to the correct answer or contains all the intermediate steps to get the correct answer, you should also answer yes. If the response only contains a subset of the information required by the answer, answer no. \n\nQuestion: {}\n\nCorrect Answer: {}\n\nModel Response: {}\n\nIs the model response correct? Answer yes or no only.";
const JUDGE_TEMPORAL: &str = "I will give you a question, a correct answer, and a response from a model. Please answer yes if the response contains the correct answer. Otherwise, answer no. If the response is equivalent to the correct answer or contains all the intermediate steps to get the correct answer, you should also answer yes. If the response only contains a subset of the information required by the answer, answer no. In addition, do not penalize off-by-one errors for the number of days. If the question asks for the number of days/weeks/months, etc., and the model makes off-by-one errors (e.g., predicting 19 days when the answer is 18), the model's response is still correct. \n\nQuestion: {}\n\nCorrect Answer: {}\n\nModel Response: {}\n\nIs the model response correct? Answer yes or no only.";
const JUDGE_KNOWLEDGE_UPDATE: &str = "I will give you a question, a correct answer, and a response from a model. Please answer yes if the response contains the correct answer. Otherwise, answer no. If the response contains some previous information along with an updated answer, the response should be considered as correct as long as the updated answer is the required answer.\n\nQuestion: {}\n\nCorrect Answer: {}\n\nModel Response: {}\n\nIs the model response correct? Answer yes or no only.";
const JUDGE_PREFERENCE: &str = "I will give you a question, a rubric for desired personalized response, and a response from a model. Please answer yes if the response satisfies the desired response. Otherwise, answer no. The model does not need to reflect all the points in the rubric. The response is correct as long as it recalls and utilizes the user's personal information correctly.\n\nQuestion: {}\n\nRubric: {}\n\nModel Response: {}\n\nIs the model response correct? Answer yes or no only.";
const JUDGE_ABSTENTION: &str = "I will give you an unanswerable question, an explanation, and a response from a model. Please answer yes if the model correctly identifies the question as unanswerable. The model could say that the information is incomplete, or some other information is given but the asked information is not.\n\nQuestion: {}\n\nExplanation: {}\n\nModel Response: {}\n\nDoes the model correctly identify the question as unanswerable? Answer yes or no only.";

/// The official judge budget (evaluate_qa.py), then the retry budget for a
/// verdict a thinking model cut short.
const JUDGE_MAX_TOKENS: u32 = 10;
const JUDGE_RETRY_MAX_TOKENS: u32 = 2048;

/// The fields of one question the end-to-end step needs.
struct EndToEndQuestion<'a> {
    question_type: &'a str,
    question: &'a str,
    question_date: &'a str,
    gold_answer: &'a str,
    abstention: bool,
}

/// Token counts and wall time of one answered and judged question.
struct EndToEndUsage {
    answer_prompt_tokens: u64,
    answer_completion_tokens: u64,
    judge_prompt_tokens: u64,
    judge_completion_tokens: u64,
    elapsed_ms: f64,
    answer_truncated: bool,
    /// The verdict was cut at the official 10 tokens and asked again.
    verdict_retried: bool,
}

/// Fills each `{}` of `template` with the next value, in one pass, so a
/// value that itself contains `{}` is never substituted again.
fn fill_template(template: &str, values: &[&str]) -> String {
    let mut parts = template.split("{}");
    let mut filled = parts.next().unwrap_or("").to_string();
    for (index, part) in parts.enumerate() {
        filled.push_str(values.get(index).copied().unwrap_or(""));
        filled.push_str(part);
    }
    filled
}

/// `(session id, turn index)` of a haystack key (`<session>__t<index>`).
fn turn_position(key: &str) -> Option<(&str, usize)> {
    let (session, index) = key.rsplit_once("__t")?;
    Some((session, index.parse().ok()?))
}

/// The retrieved turns plus up to `span` turns before and after each one in
/// its session, without repeats, in retrieval order of first appearance.
fn with_neighbors<'a>(
    retrieved: &[&'a HaystackTurn],
    by_key: &HashMap<&str, &'a HaystackTurn>,
    span: usize,
) -> Vec<&'a HaystackTurn> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for turn in retrieved {
        let Some((session, index)) = turn_position(&turn.key) else {
            if seen.insert(turn.key.clone()) {
                out.push(*turn);
            }
            continue;
        };
        for neighbor in index.saturating_sub(span)..=index + span {
            let key = format!("{}__t{}", session, neighbor);
            if let Some(found) = by_key.get(key.as_str()) {
                if seen.insert(key) {
                    out.push(*found);
                }
            }
        }
    }
    out
}

/// The turns in the same rank order; the ones `cuts` marks are cut to
/// `chars` characters, or left out at zero. A marked turn whose own text
/// (without the date prefix) already fits stays whole.
fn trim_assistant_turns(retrieved: &[&HaystackTurn], cuts: &[bool], chars: usize) -> Vec<HaystackTurn> {
    retrieved
        .iter()
        .zip(cuts)
        .filter_map(|(turn, cut)| {
            if !*cut {
                return Some((*turn).clone());
            }
            if chars > 0 && turn.content.trim().chars().count() <= chars {
                return Some((*turn).clone());
            }
            cut_text(&turn.content, chars).map(|content| HaystackTurn { content, ..(*turn).clone() })
        })
        .collect()
}

/// One block per session, oldest first, its turns in the order they were
/// said: the official `flat-session` layout, limited to the turns given.
fn e2e_history_by_session(turns: &[&HaystackTurn]) -> String {
    let mut ordered: Vec<(&str, usize, &HaystackTurn)> = turns
        .iter()
        .map(|turn| {
            let (session, index) = turn_position(&turn.key).unwrap_or((turn.key.as_str(), 0));
            (session, index, *turn)
        })
        .collect();
    ordered.sort_by(|a, b| (a.2.session_day, a.0, a.1).cmp(&(b.2.session_day, b.0, b.1)));
    let mut history = String::new();
    let mut current: Option<&str> = None;
    let mut number = 0;
    for (session, _, turn) in ordered {
        if current != Some(session) {
            number += 1;
            history.push_str(&format!("\n### Session {}:\nSession Date: {}\nSession Content:\n", number, turn.session_date));
            current = Some(session);
        }
        history.push_str(&format!("{}: {}\n", turn.role, turn.content.trim()));
    }
    history
}

/// Retrieved turns in the official `flat-turn` / `nl` layout, oldest first.
fn e2e_history(retrieved: &[&HaystackTurn]) -> String {
    let mut ordered: Vec<&HaystackTurn> = retrieved.to_vec();
    ordered.sort_by_key(|turn| turn.session_day);
    ordered
        .iter()
        .enumerate()
        .map(|(index, turn)| {
            format!(
                "\n### Session {}:\nSession Date: {}\nSession Content:\n{}: {}\n",
                index + 1,
                turn.session_date,
                turn.role,
                turn.content.trim()
            )
        })
        .collect()
}

fn e2e_answer_prompt(history: &str, question_date: &str, question: &str, e2e: &EndToEndOptions) -> String {
    let template = if e2e.reading_guide {
        E2E_ANSWER_PROMPT_GUIDE
    } else if e2e.chain_of_thought {
        E2E_ANSWER_PROMPT_COT
    } else {
        E2E_ANSWER_PROMPT
    };
    fill_template(template, &[history, question_date, question])
}

/// Cap of the answer: the given one, else 500 tokens, or 800 for the
/// step-by-step prompts.
fn e2e_answer_max_tokens(e2e: &EndToEndOptions) -> u32 {
    let step_by_step = e2e.chain_of_thought || e2e.reading_guide;
    e2e.answer_max_tokens.unwrap_or(if step_by_step { 800 } else { 500 })
}

/// The judge's answer to one prompt, with the tokens of both attempts.
struct JudgeVerdict {
    yes: bool,
    /// The verdict was cut at the official 10 tokens and asked again.
    retried: bool,
    prompt_tokens: u64,
    completion_tokens: u64,
}

/// Asks the judge within the official 10 tokens. A thinking model can spend
/// them before writing yes/no: a cut verdict is asked again with room to
/// spare, never scored as "no".
fn judge_verdict(chat: &crate::llm::ChatClient, model: &str, prompt: &str) -> Result<JudgeVerdict, String> {
    let first = chat.complete(model, prompt, JUDGE_MAX_TOKENS)?;
    if !first.truncated {
        return Ok(JudgeVerdict {
            yes: judge_says_yes(&first.text),
            retried: false,
            prompt_tokens: first.prompt_tokens,
            completion_tokens: first.completion_tokens,
        });
    }
    let retried = chat.complete(model, prompt, JUDGE_RETRY_MAX_TOKENS)?;
    if retried.truncated {
        return Err(format!("judge verdict still cut at {} tokens: {:?}", JUDGE_RETRY_MAX_TOKENS, retried.text));
    }
    Ok(JudgeVerdict {
        yes: judge_says_yes(&retried.text),
        retried: true,
        prompt_tokens: first.prompt_tokens + retried.prompt_tokens,
        completion_tokens: first.completion_tokens + retried.completion_tokens,
    })
}

/// One saved answer to grade again, joined with its question.
#[derive(Debug)]
struct RejudgeItem {
    question_id: String,
    question_type: String,
    question: String,
    gold_answer: String,
    abstention: bool,
    hypothesis: String,
    /// What the judge of the saved run decided.
    previous_label: bool,
}

/// Joins the answers saved under `end_to_end.hypotheses` with the dataset,
/// in the saved order. An answer whose question is not in the dataset, or
/// an entry without its text or label, is an error: nothing is skipped.
fn rejudge_items(entries: &[serde_json::Value], source: &serde_json::Value) -> Result<Vec<RejudgeItem>, String> {
    let by_id: HashMap<&str, &serde_json::Value> = entries
        .iter()
        .filter_map(|entry| Some((entry.get("question_id")?.as_str()?, entry)))
        .collect();
    let saved = source
        .get("hypotheses")
        .and_then(|value| value.as_array())
        .filter(|saved| !saved.is_empty())
        .ok_or("the results file holds no saved answer (end_to_end.hypotheses)")?;
    saved
        .iter()
        .enumerate()
        .map(|(index, answer)| {
            let question_id = answer
                .get("question_id")
                .and_then(|value| value.as_str())
                .ok_or_else(|| format!("saved answer {} has no question_id", index + 1))?;
            let hypothesis = answer
                .get("hypothesis")
                .and_then(|value| value.as_str())
                .ok_or_else(|| format!("saved answer {} has no hypothesis", question_id))?;
            let previous_label = answer
                .get("autoeval_label")
                .and_then(|value| value.as_bool())
                .ok_or_else(|| format!("saved answer {} has no autoeval_label", question_id))?;
            let entry = by_id
                .get(question_id)
                .ok_or_else(|| format!("question {} of the results file is not in the dataset", question_id))?;
            let text = |field: &str| entry.get(field).and_then(|value| value.as_str()).unwrap_or("").to_string();
            let gold_answer = match entry.get("answer") {
                Some(serde_json::Value::String(answer)) => answer.clone(),
                Some(other) => other.to_string(),
                None => return Err(format!("question {} has no answer in the dataset", question_id)),
            };
            Ok(RejudgeItem {
                question_id: question_id.to_string(),
                question_type: text("question_type"),
                question: text("question"),
                gold_answer,
                abstention: question_id.ends_with("_abs"),
                hypothesis: hypothesis.to_string(),
                previous_label,
            })
        })
        .collect()
}

fn rejudge_report(
    e2e: &EndToEndOptions,
    results_path: &str,
    source: &serde_json::Value,
    items: &[RejudgeItem],
    verdicts: &[JudgeVerdict],
    temperature_sent: bool,
) -> serde_json::Value {
    let outcome = |item: &RejudgeItem, correct: bool| EndToEndOutcome {
        question_type: item.question_type.clone(),
        abstention: item.abstention,
        correct,
    };
    let graded: Vec<EndToEndOutcome> = items.iter().zip(verdicts).map(|(item, verdict)| outcome(item, verdict.yes)).collect();
    let previous: Vec<EndToEndOutcome> = items.iter().map(|item| outcome(item, item.previous_label)).collect();
    let accuracy = |outcomes: &[EndToEndOutcome], keep: &dyn Fn(&EndToEndOutcome) -> bool| {
        e2e_accuracy(&outcomes.iter().filter(|outcome| keep(outcome)).collect::<Vec<_>>())
    };
    let mut types: Vec<&str> = items.iter().map(|item| item.question_type.as_str()).collect();
    types.sort();
    types.dedup();
    let by_type: serde_json::Map<String, serde_json::Value> = types
        .into_iter()
        .map(|question_type| {
            let of_type = |outcome: &EndToEndOutcome| outcome.question_type == question_type;
            (question_type.to_string(), json!({ "accuracy": accuracy(&graded, &of_type), "previous_judge": accuracy(&previous, &of_type) }))
        })
        .collect();
    let disagreements: Vec<serde_json::Value> = items
        .iter()
        .zip(verdicts)
        .filter(|(item, verdict)| item.previous_label != verdict.yes)
        .map(|(item, verdict)| {
            json!({
                "question_id": item.question_id,
                "question_type": item.question_type,
                "abstention": item.abstention,
                "question": item.question,
                "gold": item.gold_answer,
                "hypothesis": item.hypothesis,
                "previous_judge": item.previous_label,
                "this_judge": verdict.yes,
            })
        })
        .collect();
    json!({
        "benchmark": "LongMemEval-S (ICLR 2025), saved answers graded again",
        "protocol": "official LongMemEval judge prompts (evaluate_qa.py) on the answers of an earlier run; no search and no reader call",
        "source": {
            "results_file": results_path,
            "answer_model": source.get("answer_model"),
            "judge_model": source.get("judge_model"),
            "context": source.get("context"),
            "chain_of_thought": source.get("chain_of_thought"),
            "reading_guide": source.get("reading_guide"),
            "answer_max_tokens": source.get("answer_max_tokens"),
            "accuracy": source.get("accuracy"),
        },
        "base_url": e2e.base_url,
        "judge_model": e2e.judge_model,
        "official_judge": e2e.judge_model == OFFICIAL_JUDGE_MODEL,
        "temperature": if temperature_sent { json!(0) } else { json!("server default (endpoint rejects temperature)") },
        "questions_graded": graded.len(),
        "accuracy": accuracy(&graded, &|_| true),
        "accuracy_answerable": accuracy(&graded, &|outcome| !outcome.abstention),
        "accuracy_abstention": accuracy(&graded, &|outcome| outcome.abstention),
        "accuracy_previous_judge": accuracy(&previous, &|_| true),
        "by_type": by_type,
        "judges_agree": format!("{}/{}", items.len() - disagreements.len(), items.len()),
        "verdicts_retried_with_larger_budget": verdicts.iter().filter(|verdict| verdict.retried).count(),
        "tokens": {
            "judge_prompt": verdicts.iter().map(|verdict| verdict.prompt_tokens).sum::<u64>(),
            "judge_completion": verdicts.iter().map(|verdict| verdict.completion_tokens).sum::<u64>(),
        },
        "disagreements": disagreements,
        "hypotheses": items.iter().zip(verdicts).map(|(item, verdict)| json!({
            "question_id": item.question_id,
            "hypothesis": item.hypothesis,
            "autoeval_label": verdict.yes,
        })).collect::<Vec<_>>(),
    })
}

/// The official judge prompt for a question type; unknown types are an
/// error, as in the reference implementation.
fn e2e_judge_template(question_type: &str, abstention: bool) -> Result<&'static str, String> {
    if abstention {
        return Ok(JUDGE_ABSTENTION);
    }
    match question_type {
        "single-session-user" | "single-session-assistant" | "multi-session" => Ok(JUDGE_DEFAULT),
        "temporal-reasoning" => Ok(JUDGE_TEMPORAL),
        "knowledge-update" => Ok(JUDGE_KNOWLEDGE_UPDATE),
        "single-session-preference" => Ok(JUDGE_PREFERENCE),
        other => Err(format!("no official judge prompt for question type '{}'", other)),
    }
}

/// The reference implementation's rule: `'yes' in response.lower()`.
fn judge_says_yes(verdict: &str) -> bool {
    verdict.to_lowercase().contains("yes")
}

fn e2e_accuracy(outcomes: &[&EndToEndOutcome]) -> serde_json::Value {
    if outcomes.is_empty() {
        return json!("n/a");
    }
    let correct = outcomes.iter().filter(|o| o.correct).count();
    json!(format!(
        "{}/{} ({:.1}%)",
        correct,
        outcomes.len(),
        correct as f64 / outcomes.len() as f64 * 100.0
    ))
}

fn end_to_end_report(e2e: &EndToEndOptions, totals: &EndToEndTotals, selected: usize, wide: bool, counts: bool) -> serde_json::Value {
    let all: Vec<&EndToEndOutcome> = totals.outcomes.iter().collect();
    let answerable: Vec<&EndToEndOutcome> = all.iter().copied().filter(|o| !o.abstention).collect();
    let abstention: Vec<&EndToEndOutcome> = all.iter().copied().filter(|o| o.abstention).collect();
    // Grouped by question_type with abstention questions included, as the
    // official evaluate_qa.py does.
    let mut types: Vec<&str> = all.iter().map(|o| o.question_type.as_str()).collect();
    types.sort();
    types.dedup();
    let by_type: serde_json::Map<String, serde_json::Value> = types
        .into_iter()
        .map(|question_type| {
            let items: Vec<&EndToEndOutcome> =
                all.iter().copied().filter(|o| o.question_type == question_type).collect();
            (question_type.to_string(), e2e_accuracy(&items))
        })
        .collect();
    let graded = all.len().max(1) as f64;
    json!({
        "protocol": "official LongMemEval prompts (run_generation.py history-chats, evaluate_qa.py judge); retrieved turns in flat-turn layout",
        "context": format!(
            "top-{} turns returned by MemoryPilot search{}{}{}, oldest session first",
            e2e.context_turns.max(10),
            match (wide, counts) {
                (false, _) => String::new(),
                (true, false) => ", compact: rerank over 64 kept in its order, two fifths more turns for a total or an order".to_string(),
                (true, true) => ", compact: rerank over 64 kept in its order, twice the turns for a \"how many\", total or order question".to_string(),
            },
            if e2e.neighbor_turns > 0 { format!(", each with up to {} turn(s) before and after it in its session, one block per session", e2e.neighbor_turns) } else { String::new() },
            match e2e.assistant_trim {
                Some(AssistantTrim { full_top, chars: 0 }) => format!(", assistant turns ranked after the first {} (10 when the question asks what the assistant said) left out", full_top),
                Some(AssistantTrim { full_top, chars }) => format!(", assistant turns ranked after the first {} (10 when the question asks what the assistant said) cut to {} characters", full_top, chars),
                None => String::new(),
            }
        ),
        // A compact context keeps the reranker's order: no diversity pass.
        "diversity_filter": !wide && crate::diversity::is_enabled(),
        "answer_max_tokens": e2e_answer_max_tokens(e2e),
        "base_url": e2e.base_url,
        "answer_model": e2e.answer_model,
        "judge_model": e2e.judge_model,
        "official_judge": e2e.judge_model == OFFICIAL_JUDGE_MODEL,
        "chain_of_thought": e2e.chain_of_thought,
        "reading_guide": e2e.reading_guide,
        "temperature": if totals.temperature_sent { json!(0) } else { json!("server default (endpoint rejects temperature)") },
        "answers_truncated_by_max_tokens": totals.answers_truncated,
        "verdicts_retried_with_larger_budget": totals.verdicts_retried,
        "questions_selected": selected,
        "questions_graded": all.len(),
        "accuracy": e2e_accuracy(&all),
        "accuracy_answerable": e2e_accuracy(&answerable),
        "accuracy_abstention": e2e_accuracy(&abstention),
        "by_type": by_type,
        "tokens": {
            "answer_prompt": totals.answer_prompt_tokens,
            "answer_completion": totals.answer_completion_tokens,
            "judge_prompt": totals.judge_prompt_tokens,
            "judge_completion": totals.judge_completion_tokens,
        },
        "avg_llm_latency_ms": (totals.llm_ms / graded * 100.0).round() / 100.0,
        "failures_sample": totals.failures,
        "hypotheses": totals.hypotheses,
    })
}

// ─── SQuAD-style answer scoring ─────────────────────────────────────

const ARTICLES: &[&str] = &["a", "an", "the"];

fn normalize_answer(text: &str) -> Vec<String> {
    text.to_lowercase()
        .chars()
        .map(|character| if character.is_alphanumeric() || character.is_whitespace() { character } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .filter(|token| !ARTICLES.contains(token))
        .map(String::from)
        .collect()
}

fn score_answer(predicted: &str, gold: &str) -> QaScore {
    let predicted_tokens = normalize_answer(predicted);
    let gold_tokens = normalize_answer(gold);
    if predicted_tokens.is_empty() || gold_tokens.is_empty() {
        return QaScore { answered: !predicted_tokens.is_empty(), ..QaScore::default() };
    }
    let exact = predicted_tokens == gold_tokens;
    let mut gold_counts: HashMap<&str, usize> = HashMap::new();
    for token in &gold_tokens {
        *gold_counts.entry(token.as_str()).or_default() += 1;
    }
    let mut common = 0usize;
    for token in &predicted_tokens {
        if let Some(count) = gold_counts.get_mut(token.as_str()) {
            if *count > 0 {
                *count -= 1;
                common += 1;
            }
        }
    }
    let f1 = if common == 0 {
        0.0
    } else {
        let precision = common as f64 / predicted_tokens.len() as f64;
        let recall = common as f64 / gold_tokens.len() as f64;
        2.0 * precision * recall / (precision + recall)
    };
    let predicted_joined = predicted_tokens.join(" ");
    let gold_joined = gold_tokens.join(" ");
    let contains = predicted_joined.contains(&gold_joined) || gold_joined.contains(&predicted_joined);
    QaScore { exact, f1, contains, answered: true }
}

fn qa_summary(scored: &[QaScore]) -> serde_json::Value {
    let count = scored.len().max(1) as f64;
    json!({
        "evaluated": scored.len(),
        "answered": scored.iter().filter(|s| s.answered).count(),
        "exact_match": format!("{:.1}%", scored.iter().filter(|s| s.exact).count() as f64 / count * 100.0),
        "token_f1": format!("{:.1}%", scored.iter().map(|s| s.f1).sum::<f64>() / count * 100.0),
        "contains": format!("{:.1}%", scored.iter().filter(|s| s.contains).count() as f64 / count * 100.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Memory, CUT_MARK};

    #[test]
    fn squad_scoring_normalises_articles_and_punctuation() {
        let exact = score_answer("the Business Administration.", "Business Administration");
        assert!(exact.exact && exact.contains && (exact.f1 - 1.0).abs() < 1e-9);
        let partial = score_answer("a degree in Business Administration", "Business Administration");
        assert!(!partial.exact && partial.contains && partial.f1 > 0.6);
        let wrong = score_answer("marathon", "Business Administration");
        assert!(!wrong.contains && wrong.f1 == 0.0);
        let empty = score_answer("", "42");
        assert!(!empty.answered);
    }

    #[test]
    fn lme_dates_parse() {
        let parsed = parse_lme_date("2023/05/30 (Tue) 23:40").unwrap();
        assert_eq!(parsed.date().to_string(), "2023-05-30");
    }

    fn turn(date: &str, role: &str, content: &str) -> HaystackTurn {
        HaystackTurn {
            key: format!("{}__t0", date),
            text: String::new(),
            session_day: parse_lme_date(date),
            session_date: date.to_string(),
            role: role.to_string(),
            content: content.to_string(),
            evidence: false,
        }
    }

    #[test]
    fn template_values_containing_braces_are_not_substituted_again() {
        let filled = fill_template("Q: {} A: {} R: {}", &["what is {}?", "x", "y"]);
        assert_eq!(filled, "Q: what is {}? A: x R: y");
    }

    #[test]
    fn history_is_sorted_oldest_first_in_the_official_layout() {
        let newer = turn("2023/05/30 (Tue) 23:40", "user", " I moved to Lyon. ");
        let older = turn("2023/01/02 (Mon) 10:00", "assistant", "Noted.");
        let history = e2e_history(&[&newer, &older]);
        assert_eq!(
            history,
            "\n### Session 1:\nSession Date: 2023/01/02 (Mon) 10:00\nSession Content:\nassistant: Noted.\n\
             \n### Session 2:\nSession Date: 2023/05/30 (Tue) 23:40\nSession Content:\nuser: I moved to Lyon.\n"
        );
    }

    #[test]
    fn neighbours_are_added_once_and_sessions_are_laid_out_in_order() {
        let turn = |key: &str, day: u32, role: &str, content: &str| HaystackTurn {
            key: key.to_string(),
            text: String::new(),
            session_day: chrono::NaiveDate::from_ymd_opt(2023, 5, day).and_then(|date| date.and_hms_opt(9, 0, 0)),
            session_date: format!("2023/05/{:02} (Mon) 09:00", day),
            role: role.to_string(),
            content: content.to_string(),
            evidence: false,
        };
        let turns = [
            turn("late__t0", 20, "user", "I moved to Lyon."),
            turn("late__t1", 20, "assistant", "Noted, Lyon."),
            turn("early__t0", 3, "user", "I live in Nice."),
            turn("early__t1", 3, "assistant", "Nice it is."),
            turn("early__t2", 3, "user", "And I work from home."),
        ];
        let by_key: HashMap<&str, &HaystackTurn> = turns.iter().map(|turn| (turn.key.as_str(), turn)).collect();
        // Two hits in the same session, one in another.
        let retrieved = vec![&turns[0], &turns[3], &turns[2]];

        let widened = with_neighbors(&retrieved, &by_key, 1);
        let keys: Vec<&str> = widened.iter().map(|turn| turn.key.as_str()).collect();
        assert_eq!(keys, vec!["late__t0", "late__t1", "early__t0", "early__t1", "early__t2"], "each turn once");

        let history = e2e_history_by_session(&widened);
        assert_eq!(
            history,
            "\n### Session 1:\nSession Date: 2023/05/03 (Mon) 09:00\nSession Content:\nuser: I live in Nice.\nassistant: Nice it is.\nuser: And I work from home.\n\n### Session 2:\nSession Date: 2023/05/20 (Mon) 09:00\nSession Content:\nuser: I moved to Lyon.\nassistant: Noted, Lyon.\n"
        );
        assert_eq!(with_neighbors(&retrieved, &by_key, 0).len(), 3);
    }

    #[test]
    fn assistant_turns_below_the_first_ranks_are_cut_or_left_out() {
        let long = "é".repeat(40);
        let turns = [
            turn("2023/05/01 (Mon) 09:00", "assistant", &long),
            turn("2023/05/02 (Tue) 09:00", "user", &long),
            turn("2023/05/03 (Wed) 09:00", "assistant", &long),
            turn("2023/05/04 (Thu) 09:00", "assistant", "Short."),
        ];
        let retrieved: Vec<&HaystackTurn> = turns.iter().collect();
        // What the engine returns for these turns: the memory carries the
        // dated text and the role tag.
        let results: Vec<SearchResult> = turns
            .iter()
            .map(|turn| SearchResult {
                memory: Memory {
                    id: turn.key.clone(),
                    content: format!("date: {} {}: {}", turn.session_date, turn.role, turn.content),
                    kind: "session".into(),
                    project: None,
                    tags: serde_json::from_str(turn.tags_json()).expect("tags"),
                    source: "longmemeval".into(),
                    importance: 3,
                    expires_at: None,
                    created_at: String::new(),
                    updated_at: String::new(),
                    metadata: None,
                    last_accessed_at: None,
                    access_count: 0,
                },
                score: 1.0,
                sources: Vec::new(),
            })
            .collect();

        let cuts = compact_cuts(&results, CompactOptions { full_top: 1, chars: 10 });
        assert_eq!(cuts, vec![false, false, true, true], "assistant memories after the first rank");
        let cut = trim_assistant_turns(&retrieved, &cuts, 10);
        let contents: Vec<&str> = cut.iter().map(|turn| turn.content.as_str()).collect();
        let shortened = format!("{}{}", "é".repeat(10), CUT_MARK);
        assert_eq!(
            contents,
            vec![long.as_str(), long.as_str(), shortened.as_str(), "Short."],
            "a turn whose own text fits stays whole, whatever its dated text weighs"
        );
        assert_eq!(cut[2].session_date, "2023/05/03 (Wed) 09:00", "only the content changes");

        let cuts = compact_cuts(&results, CompactOptions { full_top: 1, chars: 0 });
        let dropped = trim_assistant_turns(&retrieved, &cuts, 0);
        let roles: Vec<&str> = dropped.iter().map(|turn| turn.role.as_str()).collect();
        assert_eq!(roles, vec!["assistant", "user"], "every assistant turn after the first rank is left out");
        assert_eq!(turns[1].tags_json(), "[]");
    }

    #[test]
    fn answer_prompt_follows_the_official_template() {
        let options = |chain_of_thought: bool, reading_guide: bool| EndToEndOptions {
            base_url: "http://127.0.0.1:1/v1".into(),
            api_key: None,
            answer_model: "reader".into(),
            judge_model: "judge".into(),
            chain_of_thought,
            reading_guide,
            answer_max_tokens: None,
            context_turns: 10,
            neighbor_turns: 0,
            assistant_trim: None,
        };
        let prompt = e2e_answer_prompt("H", "2023/06/01 (Thu) 09:00", "Where do I live?", &options(false, false));
        assert!(prompt.starts_with("I will give you several history chats between you and a user."));
        assert!(prompt.ends_with("History Chats:\n\nH\n\nCurrent Date: 2023/06/01 (Thu) 09:00\nQuestion: Where do I live?\nAnswer:"));
        assert_eq!(e2e_answer_max_tokens(&options(false, false)), 500);
        let cot = e2e_answer_prompt("H", "d", "q", &options(true, false));
        assert!(cot.ends_with("Question: q\nAnswer (step by step):"));
        assert!(!cot.contains("How to read the chats"));
        assert_eq!(e2e_answer_max_tokens(&options(true, false)), 800);
    }

    #[test]
    fn reading_guide_prompt_keeps_the_official_frame_around_its_instructions() {
        let options = EndToEndOptions {
            base_url: "http://127.0.0.1:1/v1".into(),
            api_key: None,
            answer_model: "reader".into(),
            judge_model: "judge".into(),
            chain_of_thought: false,
            reading_guide: true,
            answer_max_tokens: None,
            context_turns: 10,
            neighbor_turns: 0,
            assistant_trim: None,
        };
        let prompt = e2e_answer_prompt("H", "2023/06/01 (Thu) 09:00", "How many trips?", &options);
        assert!(prompt.starts_with("I will give you several history chats between you and a user."));
        assert!(prompt.contains("How to read the chats:\n- They are excerpts"));
        assert!(prompt.ends_with(
            "History Chats:\n\nH\n\nCurrent Date: 2023/06/01 (Thu) 09:00\nQuestion: How many trips?\nAnswer (step by step):"
        ));
        assert_eq!(e2e_answer_max_tokens(&options), 800);
        assert_eq!(e2e_answer_max_tokens(&EndToEndOptions { answer_max_tokens: Some(1500), ..options }), 1500);
    }

    #[test]
    fn judge_prompt_matches_question_type() {
        assert_eq!(e2e_judge_template("multi-session", false), Ok(JUDGE_DEFAULT));
        assert_eq!(e2e_judge_template("single-session-user", false), Ok(JUDGE_DEFAULT));
        assert_eq!(e2e_judge_template("temporal-reasoning", false), Ok(JUDGE_TEMPORAL));
        assert_eq!(e2e_judge_template("knowledge-update", false), Ok(JUDGE_KNOWLEDGE_UPDATE));
        assert_eq!(e2e_judge_template("single-session-preference", false), Ok(JUDGE_PREFERENCE));
        assert_eq!(e2e_judge_template("temporal-reasoning", true), Ok(JUDGE_ABSTENTION));
        assert!(e2e_judge_template("unknown", false).is_err());
        for template in [JUDGE_DEFAULT, JUDGE_TEMPORAL, JUDGE_KNOWLEDGE_UPDATE, JUDGE_PREFERENCE, JUDGE_ABSTENTION] {
            assert_eq!(template.matches("{}").count(), 3);
        }
    }

    #[test]
    fn judge_verdict_uses_the_reference_rule() {
        assert!(judge_says_yes("Yes."));
        assert!(judge_says_yes("YES"));
        assert!(!judge_says_yes("No."));
        assert!(!judge_says_yes(""));
    }

    #[test]
    fn report_counts_abstention_inside_its_type() {
        let outcome = |question_type: &str, abstention: bool, correct: bool| EndToEndOutcome {
            question_type: question_type.to_string(),
            abstention,
            correct,
        };
        let totals = EndToEndTotals {
            outcomes: vec![
                outcome("multi-session", false, true),
                outcome("multi-session", true, false),
                outcome("temporal-reasoning", false, true),
                outcome("temporal-reasoning", false, false),
            ],
            ..EndToEndTotals::default()
        };
        let options = EndToEndOptions {
            base_url: "https://api.openai.com/v1".into(),
            api_key: Some("sk-test".into()),
            answer_model: OFFICIAL_JUDGE_MODEL.into(),
            judge_model: OFFICIAL_JUDGE_MODEL.into(),
            chain_of_thought: false,
            reading_guide: false,
            answer_max_tokens: None,
            context_turns: 10,
            neighbor_turns: 0,
            assistant_trim: None,
        };
        let report = end_to_end_report(&options, &totals, 5, false, false);
        assert_eq!(report["accuracy"], "2/4 (50.0%)");
        assert_eq!(report["accuracy_answerable"], "2/3 (66.7%)");
        assert_eq!(report["accuracy_abstention"], "0/1 (0.0%)");
        assert_eq!(report["by_type"]["multi-session"], "1/2 (50.0%)");
        assert_eq!(report["official_judge"], true);
        assert_eq!(report["questions_selected"], 5);
        assert_eq!(report["questions_graded"], 4);
        assert_eq!(report["answers_truncated_by_max_tokens"], 0);
        assert_eq!(report["verdicts_retried_with_larger_budget"], 0);
        assert!(!report.to_string().contains("sk-test"));
        assert!(!format!("{:?}", options).contains("sk-test"));
    }

    fn rejudge_fixture() -> (Vec<serde_json::Value>, serde_json::Value) {
        let entries = vec![
            json!({"question_id": "q1", "question_type": "multi-session", "question": "How many?", "answer": 3}),
            json!({"question_id": "q2_abs", "question_type": "temporal-reasoning", "question": "When?", "answer": "Not mentioned"}),
        ];
        let source = json!({
            "answer_model": "reader",
            "judge_model": "first-judge",
            "accuracy": "1/2 (50.0%)",
            "hypotheses": [
                {"question_id": "q2_abs", "hypothesis": "You never said.", "autoeval_label": true},
                {"question_id": "q1", "hypothesis": "Two.", "autoeval_label": false},
            ],
        });
        (entries, source)
    }

    #[test]
    fn saved_answers_are_joined_with_their_question_in_the_saved_order() {
        let (entries, source) = rejudge_fixture();
        let items = rejudge_items(&entries, &source).expect("items");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].question_id, "q2_abs");
        assert!(items[0].abstention && items[0].previous_label);
        assert_eq!(items[1].gold_answer, "3");
        assert_eq!(items[1].question_type, "multi-session");
        assert!(!items[1].abstention && !items[1].previous_label);
    }

    #[test]
    fn a_saved_answer_that_cannot_be_graded_is_an_error_not_a_skip() {
        let (entries, source) = rejudge_fixture();
        let error = rejudge_items(&entries[..1], &source).expect_err("unknown question");
        assert!(error.contains("q2_abs"), "{error}");
        let unlabelled = json!({"hypotheses": [{"question_id": "q1", "hypothesis": "Two."}]});
        assert!(rejudge_items(&entries, &unlabelled).expect_err("no label").contains("autoeval_label"));
        assert!(rejudge_items(&entries, &json!({"hypotheses": []})).is_err());
        assert!(rejudge_items(&entries, &json!({})).is_err());
    }

    #[test]
    fn rejudge_report_compares_the_two_judges() {
        let (entries, source) = rejudge_fixture();
        let items = rejudge_items(&entries, &source).expect("items");
        let verdict = |yes: bool, retried: bool| JudgeVerdict { yes, retried, prompt_tokens: 100, completion_tokens: 2 };
        let verdicts = vec![verdict(true, false), verdict(true, true)];
        let options = EndToEndOptions {
            base_url: "https://api.openai.com/v1".into(),
            api_key: Some("sk-test".into()),
            answer_model: OFFICIAL_JUDGE_MODEL.into(),
            judge_model: OFFICIAL_JUDGE_MODEL.into(),
            chain_of_thought: false,
            reading_guide: false,
            answer_max_tokens: None,
            context_turns: 10,
            neighbor_turns: 0,
            assistant_trim: None,
        };
        let report = rejudge_report(&options, "run.json", &source, &items, &verdicts, true);
        assert_eq!(report["accuracy"], "2/2 (100.0%)");
        assert_eq!(report["accuracy_previous_judge"], "1/2 (50.0%)");
        assert_eq!(report["accuracy_abstention"], "1/1 (100.0%)");
        assert_eq!(report["by_type"]["multi-session"]["accuracy"], "1/1 (100.0%)");
        assert_eq!(report["by_type"]["multi-session"]["previous_judge"], "0/1 (0.0%)");
        assert_eq!(report["judges_agree"], "1/2");
        assert_eq!(report["disagreements"].as_array().map(Vec::len), Some(1));
        assert_eq!(report["disagreements"][0]["question_id"], "q1");
        assert_eq!(report["official_judge"], true);
        assert_eq!(report["source"]["judge_model"], "first-judge");
        assert_eq!(report["verdicts_retried_with_larger_budget"], 1);
        assert_eq!(report["tokens"]["judge_prompt"], 200);
        assert_eq!(report["hypotheses"][1]["autoeval_label"], true);
        assert!(!report.to_string().contains("sk-test"));
    }
}
