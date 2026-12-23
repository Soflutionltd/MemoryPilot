//! Hybrid search: BM25 + vectors, RRF fusion, cross-encoder rerank.

use super::*;

const ANN_SOURCE: &str = "vector_ann";

impl Database {
    pub fn search(
        &self,
        query: &str,
        limit: usize,
        project: Option<&str>,
        kind: Option<&str>,
        tags: Option<&[String]>,
        watcher_keywords: Option<&[String]>,
    ) -> Result<Vec<SearchResult>, String> {
        self.search_at(Utc::now(), query, limit, project, kind, tags, watcher_keywords)
            .map(|(results, _)| results)
    }

    /// [`Self::search`] plus the confidence verdict, evaluated as if the
    /// current instant were `now` — temporal phrases in the query
    /// ("last week") and the recency prior are resolved against it. The
    /// benchmarks pass the question's own date; callers otherwise use
    /// `Utc::now()`.
    #[allow(clippy::too_many_arguments)]
    pub fn search_at(
        &self,
        now: chrono::DateTime<Utc>,
        query: &str,
        limit: usize,
        project: Option<&str>,
        kind: Option<&str>,
        tags: Option<&[String]>,
        watcher_keywords: Option<&[String]>,
    ) -> Result<(Vec<SearchResult>, SearchConfidence), String> {
        hybrid_search(self, now, query, limit, project, kind, tags, watcher_keywords)
    }
}

/// Tag of a memory that holds what the assistant said in a conversation.
pub const ROLE_ASSISTANT_TAG: &str = "role:assistant";

/// Appended to a text that was cut short.
pub const CUT_MARK: &str = " [...]";

/// How a compact search shortens its results. What the assistant said is
/// most of the retrieved text and seldom holds the answer below the first
/// ranks: on LongMemEval-S, 70 turns cut this way answered 103 of 106
/// sampled questions with 8 440 prompt tokens each, against 100 of 106 and
/// 15 650 tokens for 50 turns in full (Claude Opus 5.5, gpt-4o judge).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompactOptions {
    /// Assistant memories ranked within the first `full_top` stay whole.
    pub full_top: usize,
    /// Characters kept of the others; zero leaves them out.
    pub chars: usize,
}

impl Default for CompactOptions {
    fn default() -> Self {
        Self { full_top: 3, chars: 150 }
    }
}

/// Ranks within which assistant memories stay whole when the query asks
/// what the assistant said. On LongMemEval-S (first 50 turns, wide rerank)
/// such a reply ranked 4 to 10 for 5 of the 14 questions left incomplete.
const ASSISTANT_QUERY_FULL_TOP: usize = 10;

/// Phrases of a query about what the assistant said, in English and French,
/// lowercased with a straight apostrophe.
const ASSISTANT_QUERY_MARKERS: &[&str] = &[
    "you said", "you told", "you suggested", "you recommended", "you mentioned",
    "you gave", "you provided", "you listed", "you shared", "you explained",
    "you described", "you wrote", "you came up", "you helped", "you offered",
    "you proposed", "you made", "did you", "your suggestion", "your recommendation",
    "your answer", "your response", "your advice", "your list", "remind me what",
    "remind me of", "remind me which", "remind me the", "we discussed", "we talked",
    "we chatted", "we spoke", "our conversation", "our chat", "our discussion",
    "our previous", "previous conversation", "last conversation", "earlier conversation",
    "previous chat", "last chat", "earlier chat",
    "tu m'as", "m'as-tu", "m'avez-vous", "tu as dit", "tu as mentionné", "tu as suggéré", "tu as conseillé",
    "tu as recommandé", "tu as proposé", "tu as donné", "tu as écrit", "tu as expliqué",
    "vous m'avez", "vous avez dit", "vous avez mentionné", "vous avez suggéré",
    "vous avez conseillé", "vous avez recommandé", "vous avez proposé", "ta réponse",
    "ta suggestion", "ta recommandation", "ton conseil", "tes conseils", "votre réponse",
    "votre suggestion", "votre recommandation", "vos conseils", "rappelle-moi ce que",
    "rappelez-moi ce que", "notre conversation", "notre discussion", "notre échange",
    "on a parlé", "on a discuté", "nous avons parlé", "nous avons discuté",
    "conversation précédente", "dernière conversation",
];

/// Whether `query` asks what the assistant said ("what did you suggest",
/// "rappelle-moi ce que tu m'as conseillé").
pub fn asks_about_assistant(query: &str) -> bool {
    let lower = query.to_lowercase().replace(['\u{2019}', '\u{02BC}'], "'");
    ASSISTANT_QUERY_MARKERS.iter().any(|marker| contains_phrase(&lower, marker))
}

/// Whether `phrase` occurs in `text` as whole words: "did you" is in "what
/// did you say" but not in "did your team ship".
fn contains_phrase(text: &str, phrase: &str) -> bool {
    let is_word = |c: char| c.is_alphanumeric();
    text.match_indices(phrase).any(|(start, _)| {
        let before = text[..start].chars().next_back();
        let after = text[start + phrase.len()..].chars().next();
        !before.is_some_and(is_word) && !after.is_some_and(is_word)
    })
}

/// Phrases of a query that needs every occurrence of something, a total or
/// an order, in English and French, lowercased with a straight apostrophe.
const WHOLE_SET_QUERY_MARKERS: &[&str] = &[
    "total", "order of", "earliest", "en tout", "dans quel ordre", "ordre chronologique",
    "du plus ancien", "le plus ancien", "la plus ancienne",
];

/// Whether `query` asks for a total or an order ("how much in total", "the
/// order of the trips, from earliest to latest", "dans quel ordre").
pub fn asks_for_whole_set(query: &str) -> bool {
    let lower = query.to_lowercase().replace(['\u{2019}', '\u{02BC}'], "'");
    WHOLE_SET_QUERY_MARKERS.iter().any(|marker| contains_phrase(&lower, marker))
}

/// Results a compact search returns for `query` when asked for `limit`: two
/// fifths more (50 becomes 70) for a total or an order, whose evidence is
/// spread over many turns. On LongMemEval-S that lifts 2 of 470 questions
/// to complete for 3% more tokens on average (41 questions extended);
/// extending every "how many" question too would cost 15% for 2 more.
pub fn compact_limit(query: &str, limit: usize) -> usize {
    if asks_for_whole_set(query) {
        (limit * 7).div_ceil(5).min(MAX_SEARCH_LIMIT)
    } else {
        limit
    }
}

impl CompactOptions {
    /// These options for `query`: when it asks what the assistant said, the
    /// reply that holds the answer is kept whole down to the tenth rank.
    pub fn for_query(self, query: &str) -> Self {
        if asks_about_assistant(query) {
            Self { full_top: self.full_top.max(ASSISTANT_QUERY_FULL_TOP), ..self }
        } else {
            self
        }
    }
}

/// For each result, in rank order, whether a compact context shortens it:
/// an assistant memory ranked after the first `full_top` and longer than
/// `chars` characters.
pub fn compact_cuts(results: &[SearchResult], options: CompactOptions) -> Vec<bool> {
    results
        .iter()
        .enumerate()
        .map(|(rank, result)| {
            rank >= options.full_top
                && result.memory.tags.iter().any(|tag| tag == ROLE_ASSISTANT_TAG)
                && result.memory.content.trim().chars().count() > options.chars
        })
        .collect()
}

/// The first `chars` characters of `text` and the cut mark; `None` at
/// zero, where the text is left out altogether.
pub fn cut_text(text: &str, chars: usize) -> Option<String> {
    if chars == 0 {
        return None;
    }
    let kept: String = text.trim().chars().take(chars).collect();
    Some(format!("{}{}", kept.trim_end(), CUT_MARK))
}

impl Database {
    /// [`Self::search_at`] for a caller that builds a context out of many
    /// results: the cross-encoder rescores the first 64 candidates, so the
    /// order can be trusted further down the list.
    #[allow(clippy::too_many_arguments)]
    pub fn search_wide_at(
        &self,
        now: chrono::DateTime<Utc>,
        query: &str,
        limit: usize,
        project: Option<&str>,
        kind: Option<&str>,
        tags: Option<&[String]>,
        watcher_keywords: Option<&[String]>,
    ) -> Result<(Vec<SearchResult>, SearchConfidence), String> {
        crate::reranking::with_wide_rerank(|| self.search_at(now, query, limit, project, kind, tags, watcher_keywords))
    }
}

/// The ranked finalists cut back to `limit`. A wide list is read whole, in
/// the reranker's order: diversity and session fusion push the turn that
/// holds the answer, often the assistant reply right after the matching
/// question, below the ranks a compact context keeps whole, and gain
/// nothing at 40 or 50 results (LongMemEval-S, first 50 turns: every
/// evidence turn present and whole for 97.0% of the questions, 93.8% with
/// them). A default search still spreads its head over distinct sources.
fn final_order(
    query: &str,
    mut results: Vec<SearchResult>,
    vectors: &std::collections::HashMap<String, Vec<f32>>,
    limit: usize,
    wide: bool,
) -> Vec<SearchResult> {
    if wide {
        results.truncate(limit);
        return results;
    }
    crate::diversity::rerank_mmr(&mut results, vectors);
    // The MMR reserve must not leak into session fusion: fusion only
    // sees a pool wider than `limit` when the query asked for it.
    if !crate::session_fusion::should_expand_candidates(query) {
        results.truncate(limit);
    }
    crate::session_fusion::fuse_sessions(query, results, limit)
}

fn finalist(hit: &SearchResult, outcome: &'static str) -> crate::telemetry::Finalist {
    crate::telemetry::Finalist {
        id: hit.memory.id.clone(),
        sources: hit.sources.clone(),
        score: hit.score,
        outcome,
        ..Default::default()
    }
}

/// Finalists a wide rerank starts from. More than the cross-encoder
/// rescores ([`crate::reranking::WIDE_RERANK_WIDTH`]): the cluster pass and
/// the local rerank reorder the finalists before it, so a candidate fused
/// just past that width can still climb into it, but only if it was kept.
/// LongMemEval-S, first 50 turns of a compact search: every evidence turn
/// present for 461 of 470 questions, 459 with a pool of 64, none lost, same
/// latency.
const WIDE_CANDIDATE_POOL: usize = 100;
const _: () = assert!(WIDE_CANDIDATE_POOL <= MAX_SEARCH_LIMIT);

/// Finalists a search keeps before the cross-encoder: `limit`, or at least
/// [`WIDE_CANDIDATE_POOL`] when a caller asked for a wide rerank.
fn candidate_pool(limit: usize, wide: bool) -> usize {
    if wide {
        limit.clamp(WIDE_CANDIDATE_POOL, MAX_SEARCH_LIMIT)
    } else {
        limit
    }
}


fn ranking_margin(results: &[SearchResult], literal: bool) -> f64 {
    // A literal override is not a calibrated score win. In particular,
    // a one-item response cannot imply there was no competing candidate.
    if literal {
        return 0.0;
    }
    match (results.first(), results.get(1)) {
        (Some(first), Some(second)) if first.score > 0.0 => {
            ((first.score - second.score) / first.score).clamp(0.0, 1.0)
        }
        (Some(_), None) => 1.0,
        _ => 0.0,
    }
}

fn retain_passage(results: &mut Vec<SearchResult>, passage: SearchResult, limit: usize) {
    results.retain(|hit| hit.memory.id != passage.memory.id);
    results.insert(0, passage);
    results.truncate(limit);
}

fn full_passage(query: &str) -> Option<String> {
    let text = query.trim();
    if !(48..=1024).contains(&text.len()) || text.contains(['?', '\0'])
        || text.split_whitespace().filter(|word| word.chars().any(char::is_alphanumeric)).take(7).count() < 7
    {
        return None;
    }
    Some(format!("\"{}\"", text.replace('"', "\"\"")))
}

// Only the first 100 ranks enter fusion. Preserve scan order for ties
// and the original stable comparator for malformed legacy NaN scores.
fn best_vectors(scores: &mut Vec<(String, f32, usize)>) {
    if scores.iter().any(|entry| entry.1.is_nan()) {
        scores.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        scores.truncate(100);
        return;
    }
    let order = |a: &(String, f32, usize), b: &(String, f32, usize)| {
        b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then(a.2.cmp(&b.2))
    };
    if scores.len() > 100 {
        scores.select_nth_unstable_by(100, order);
        scores.truncate(100);
    }
    scores.sort_unstable_by(order);
}

// Maximum multipliers in score_candidate, rounded upwards with headroom.
// Triple expiry can only reduce the score. Unbounded watcher bonuses
// deliberately force exhaustive scoring.
fn unranked_ceiling(window: bool, tags: Option<&[String]>, watchers: Option<&[String]>) -> f64 {
    if watchers.is_some_and(|words| !words.is_empty()) {
        return f64::INFINITY;
    }
    let coverage_intent_activation = 1.10 * 1.35 * 1.12;
    let importance_recency = 1.06 * 1.05;
    let knowledge_links = 1.15 * 1.25;
    let period = if window { 1.25 } else { 1.0 };
    let tag = if tags.is_some() { 1.5 } else { 1.0 };
    crate::embedding::rrf_score(1000, 1000) * coverage_intent_activation
        * importance_recency * knowledge_links * period * tag * 1.01
}

/// Vectors in the approximate index from which a search scores only the
/// approximate neighbours and the keyword hits, instead of every memory.
pub const ANN_BYPASS_THRESHOLD: usize = 5_000;

/// Largest result count a search returns. Larger requests are capped here,
/// whatever the interface, so no caller can push the pool sizes out of range.
pub const MAX_SEARCH_LIMIT: usize = 100;

/// The search pipeline of [`Database::search_at`] on any store: the SQLite
/// database or the server mode's Postgres store.
#[allow(clippy::too_many_arguments)]
pub fn hybrid_search<S: MemoryStore + RecallStore + ?Sized>(
    store: &S,
    now: chrono::DateTime<Utc>,
    query: &str,
    limit: usize,
    project: Option<&str>,
    kind: Option<&str>,
    tags: Option<&[String]>,
    watcher_keywords: Option<&[String]>,
) -> Result<(Vec<SearchResult>, SearchConfidence), String> {
    let scope = SearchScope { project, kind, tags, watcher_keywords };
    search_scoped(store, now, query, limit, scope, true)
}

#[derive(Clone, Copy)]
struct SearchScope<'a> {
    project: Option<&'a str>,
    kind: Option<&'a str>,
    tags: Option<&'a [String]>,
    watcher_keywords: Option<&'a [String]>,
}

fn search_scoped<S: MemoryStore + RecallStore + ?Sized>(
    store: &S,
    now: chrono::DateTime<Utc>,
    query: &str,
    limit: usize,
    scope: SearchScope<'_>,
    first_pass: bool,
) -> Result<(Vec<SearchResult>, SearchConfidence), String> {
    let SearchScope { project, kind, tags, watcher_keywords } = scope;
    if limit == 0 {
        return Ok((Vec::new(), SearchConfidence::refused(Refusal::EmptyQuery)));
    }
    let limit = limit.min(MAX_SEARCH_LIMIT);
    let canonical_project = Database::canonical_project(project);

    let telemetry_enabled = crate::telemetry::is_enabled();
    let search_start = std::time::Instant::now();
    let mut trace = if telemetry_enabled {
        let mut t = crate::telemetry::RetrievalTrace::default();
        t.query_truncated = crate::telemetry::truncate_query(query);
        t.query_chars = query.chars().count();
        t.project = canonical_project.clone();
        t.kind = kind.map(|k| k.to_string());
        t.tags_count = tags.map(|t| t.len()).unwrap_or(0);
        t.limit = limit;
        Some(t)
    } else {
        None
    };

    use crate::temporal::boundary::{Boundary, Evidence};
    let boundary = crate::temporal::is_enabled().then(|| Boundary::parse(query)).flatten();
    let mut fts_variants = crate::fts::fts5_query_variants(query);
    if let Some(subject) = boundary.as_ref().and_then(Boundary::subject_fts) {
        fts_variants.push((subject, "fts_historical_subject"));
    }
    if fts_variants.is_empty() {
        if let Some(mut t) = trace.take() {
            t.abstain = true;
            t.refusal = Some(Refusal::EmptyQuery.as_str());
            t.timing_ms_total = search_start.elapsed().as_secs_f64() * 1000.0;
            crate::telemetry::emit(&t);
        }
        return Ok((Vec::new(), SearchConfidence::refused(Refusal::EmptyQuery)));
    }
    if let Some(t) = trace.as_mut() {
        t.fts_variants = fts_variants.len();
    }

    crate::stages::note("memory preparation", search_start.elapsed());

    if first_pass && limit > 1 {
        crate::reranking::prepare_local_reranker(query);
    }
    let embed_start = std::time::Instant::now();
    // Without the embedding model the search goes on by words: the vector
    // lanes are skipped and the confidence says so.
    let query_emb: Option<Vec<f32>> = cached_embed_text(query).ok();
    crate::stages::note("memory query vector", embed_start.elapsed());
    if let Some(t) = trace.as_mut() {
        t.timing_ms_embed_query = embed_start.elapsed().as_secs_f64() * 1000.0;
    }

    // Pre-compute KG expansion terms for post-retrieval scoring boost
    let kg_expansion = crate::stages::time("memory graph terms", || store.get_kg_expansion_terms(query));

    let mut bm25_results = std::collections::HashMap::new();
    let mut all_memories = std::collections::HashMap::new();
    let mut candidate_sources: std::collections::HashMap<
        String,
        std::collections::HashSet<String>,
    > = std::collections::HashMap::new();

    let bm25_start = std::time::Instant::now();
    // 1. FTS5 search. Run the normal prefix query plus exact phrase/proximity variants.
    let run_fts_variant =
        |fts_query: &str,
         source: &'static str,
         rank_offset: usize,
         limit_rows: usize,
         return_err_on_failure: bool,
         bm25_results: &mut std::collections::HashMap<String, usize>,
         all_memories: &mut std::collections::HashMap<String, Memory>,
         candidate_sources: &mut std::collections::HashMap<
            String,
            std::collections::HashSet<String>,
         >|
         -> Result<usize, String> {
            let rows = match store.full_text_candidates(fts_query, canonical_project.as_deref(), kind, limit_rows) {
                Ok(rows) => rows,
                Err(error) if return_err_on_failure => return Err(error),
                Err(_) => return Ok(0),
            };

            let mut produced = 0usize;
            for (rank_index, mem) in rows.into_iter().enumerate() {
                let rank = rank_index + 1 + rank_offset;
                let entry = bm25_results.entry(mem.id.clone()).or_insert(rank);
                *entry = (*entry).min(rank);
                candidate_sources
                    .entry(mem.id.clone())
                    .or_default()
                    .insert(source.to_string());
                all_memories.entry(mem.id.clone()).or_insert(mem);
                produced += 1;
            }
            Ok(produced)
        };

    for (variant_index, (fts_query, source)) in fts_variants.iter().enumerate() {
        let limit_rows = if variant_index == 0 { 150 } else { 75 };
        let return_err_on_failure = variant_index == 0 || *source == "fts_historical_subject";
        run_fts_variant(
            fts_query,
            source,
            0,
            limit_rows,
            return_err_on_failure,
            &mut bm25_results,
            &mut all_memories,
            &mut candidate_sources,
        )?;
    }

    // The short phrase lane only uses six terms. A pasted passage may
    // share that prefix with thousands of unrelated rows. Give a literal
    // match its own lexical rank, but keep normal fusion and confidence.
    let mut literal = None;
    if let Some(phrase) = full_passage(query).filter(|_| {
        boundary.is_none() && tags.is_none() && watcher_keywords.is_none()
    }) {
        match store.full_text_candidates(&phrase, canonical_project.as_deref(), kind, 2) {
            Ok(mut matches) if matches.len() == 1 => {
                let mem = matches.remove(0);
                if mem.content.contains(query.trim())
                    && mem.metadata.as_ref().and_then(|meta| meta.get("superseded_by")).is_none()
                    && mem.kind != "credential"
                    && !unverified::is_unverified(&mem)
                    && !supersede::is_superseded(&mem.tags)
                    && !memories::is_expired(&mem, now)
                {
                    literal = Some(mem.id.clone());
                    bm25_results.insert(mem.id.clone(), 1);
                    candidate_sources.entry(mem.id.clone()).or_default().insert("fts_passage".into());
                    all_memories.entry(mem.id.clone()).or_insert(mem);
                }
            }
            Ok(_) => {}
            Err(_) => eprintln!("[MemoryPilot] extra passage lookup unavailable"),
        }
    }

    // NOTE: lexical synonym expansion (`fts5_synonym_variants`) is
    // intentionally NOT invoked here. Three feeding strategies were
    // measured on memorypilot-fr-30:
    //
    //   - Eager OR into BM25 pool       : R@5 73.3% → 63.3% (-10)
    //   - Penalised rank, capped pool   : R@5 73.3% → 70.0% (-3)
    //   - Candidate-only (vector judge) : R@5 73.3% → 63.3% (-10)
    //
    // All three regress precision because the curated thesaurus is
    // too generic for a small corpus and pulls in long-tail noise.
    // The right fix for cross-lingual / synonym retrieval is the
    // dense cross-encoder reranker, not BM25 widening. The
    // dictionary remains in `query_expansion.rs` for callers that
    // want it (CLI tools, HTTP debugging) and may resurface later
    // for very large corpora where the long tail dilutes naturally.
    //
    // A fourth one, the query's words in the other language from
    // `lexicon` (30 rows, entering at rank 11), was measured on
    // memorypilot-fr-v2 in November 2026: R@1 98.2% → 87.2%, R@5 100% →
    // 95.4%. French technical memories are full of English words
    // (release, deploy, cache), so the translated words match at random.
    // The lexicon serves the conversation index only, where the lane has
    // its own weight; here the encoder and the reranker, both
    // multilingual, already bridge the two languages.

    // 2a. Optional ANN pre-filter. Marks candidates with `vector_ann` so the
    // explain output exposes which retrieval stage surfaced them. A warming
    // SQLite index returns no hits, so it cannot restrict the scan below.
    let ann_hits: Vec<(String, f32)> = query_emb
        .as_deref()
        .map(|query_emb| store.approximate_neighbours(query_emb, 200))
        .unwrap_or_default();
    for (id, _) in &ann_hits {
        candidate_sources
            .entry(id.clone())
            .or_default()
            .insert(ANN_SOURCE.to_string());
    }

    // 2b. Vector Search (read pool connection, scoped). When the ANN index is
    // populated past `ANN_BYPASS_THRESHOLD`, restrict the SQL scan to the union
    // of ANN top-K and BM25 hits — avoids loading every embedding blob just to
    // score it. Below the threshold the full scan is kept (provably no recall
    // regression).
    // Only for unfiltered searches: the ANN top-K is global, so a project,
    // kind or tag filter applied after it could drop the best matches of a
    // small project. A filtered search scans its own subset instead.
    let unfiltered = canonical_project.is_none() && kind.is_none() && tags.map(|t| t.is_empty()).unwrap_or(true);
    let ann_active_for_bypass =
        unfiltered && store.approximate_index_len() >= ANN_BYPASS_THRESHOLD && !ann_hits.is_empty();
    let restricted_ids: Option<Vec<String>> = if ann_active_for_bypass {
        let mut ids: std::collections::HashSet<String> = bm25_results.keys().cloned().collect();
        for (id, _) in &ann_hits {
            ids.insert(id.clone());
        }
        Some(ids.into_iter().collect())
    } else {
        None
    };

    crate::stages::note("memory words", bm25_start.elapsed());
    if let Some(t) = trace.as_mut() {
        t.timing_ms_bm25 = bm25_start.elapsed().as_secs_f64() * 1000.0;
        t.candidates_bm25 = bm25_results.len();
    }

    let vector_start = std::time::Instant::now();
    let mut pending_vectors = std::collections::HashSet::new();
    let mut shortlisted = false;
    let vector_results = {
        let shortlist = match (query_emb.as_deref(), canonical_project.as_deref()) {
            (Some(vector), Some(project)) if first_pass && kind.is_none() && tags.is_none()
                && watcher_keywords.is_none() && limit <= 20 && !crate::reranking::wide_scope() => {
                store.vector_shortlist(vector, project, &bm25_results, boundary.is_some())?
            }
            _ => None,
        };
        let rows = if let Some(rows) = shortlist {
            shortlisted = true;
            rows
        } else {
            match query_emb.as_deref() {
                Some(query_emb) => store.vector_candidates(query_emb, canonical_project.as_deref(), kind, restricted_ids.as_deref())?,
                None => Vec::new(),
            }
        };
        let mut vector_scores = Vec::with_capacity(rows.len());
        all_memories.reserve(rows.len());
        for (ordinal, (mem, similarity)) in rows.into_iter().enumerate() {
            let id = mem.id.clone();
            // An unannotated row can only come from the vector scan.
            // Allocate an explicit source set only for overlapping lanes.
            if let Some(sources) = candidate_sources.get_mut(&id) {
                sources.insert(if similarity.is_some() { "vector" } else { "vector_pending" }.into());
            } else if similarity.is_none() {
                pending_vectors.insert(id.clone());
            }
            all_memories.entry(id.clone()).or_insert(mem);
            vector_scores.push((id, similarity.unwrap_or(0.0), ordinal));
        }
        best_vectors(&mut vector_scores);
        let mut vr = std::collections::HashMap::new();
        for (i, (id, _, _)) in vector_scores.iter().take(100).enumerate() {
            vr.insert(id.clone(), i + 1);
        }
        vr
    };

    crate::stages::note("memory vectors", vector_start.elapsed());
    if let Some(t) = trace.as_mut() {
        t.timing_ms_vector = vector_start.elapsed().as_secs_f64() * 1000.0;
        t.candidates_vector = vector_results.len();
        t.candidates_total_unique = all_memories.len();
        t.candidates_ann = candidate_sources
            .values()
            .filter(|set| set.contains(ANN_SOURCE))
            .count();
        t.kg_expansion_terms = kg_expansion.len();
    }
    let fusion_start = std::time::Instant::now();

    // A search removes nothing: an expired memory waits for the next
    // cleanup (a write, the GC) and is only left out here.
    let found = all_memories.len();
    all_memories.retain(|_, memory| !memories::is_expired(memory, now));
    let expired = found - all_memories.len();

    // Resolve explicit boundaries before the small finalist pool is cut.
    // Unknown dates are context only, never proof of a historical answer.
    let mut dated = std::collections::HashSet::new();
    let (mut superseded, mut outside_dates) = (0usize, 0usize);
    if let Some(bound) = &boundary {
        all_memories.retain(|id, memory| {
            if supersede::is_superseded(&memory.tags) {
                superseded += 1;
                return false;
            }
            match bound.evidence(&memory.content) {
                Evidence::Supported => {
                    dated.insert(id.clone());
                    true
                }
                Evidence::Unknown => true,
                Evidence::Outside => {
                    outside_dates += 1;
                    false
                }
            }
        });
    }

    // 3. RRF Fusion
    let mut rrf_scores: Vec<(String, f64)> = Vec::new();

    // Fetch graph links for PageRank-like boost (scoped to candidates)
    let candidate_ids: Vec<&String> = all_memories.keys().collect();
    let link_boosts = store.build_link_boosts_for(&candidate_ids);

    // Batch-query knowledge triple counts (avoids N+1)
    let triple_counts = store.batch_triple_counts(&candidate_ids);

    // Temporal grounding: when the query names a period, load the
    // dates attached to the candidates once and let the window
    // factor re-weight them. `None` for non-temporal queries.
    let today = now.date_naive();
    let query_window = if boundary.is_none() && crate::temporal::is_enabled() {
        crate::temporal::parse_query_window(query, today)
    } else {
        None
    };
    let candidate_dates = if query_window.is_some() {
        store.batch_memory_dates(&candidate_ids)
    } else {
        std::collections::HashMap::new()
    };

    let now_ts = now.timestamp() as f64;

    let query_tokens: Vec<String> = query
        .split_whitespace()
        .map(|w| w.to_lowercase())
        .filter(|w| w.len() >= 3)
        .collect();
    let query_intent = Database::infer_query_intent(query);

    let wide = crate::reranking::wide_scope();
    let pool = candidate_pool(limit, wide);
    let session_candidate_limit = if crate::session_fusion::should_expand_candidates(query) {
        (pool * 3).min(30).max(pool)
    } else {
        pool
    };
    let mmr_reserve_limit = if !wide && crate::diversity::is_enabled() {
        (pool * crate::diversity::pool_multiplier()).min(24).max(pool)
    } else {
        0
    };

    let score_candidate = |id: &String, mem: &Memory| {
        let bm25_rank = bm25_results.get(id).copied().unwrap_or(1000);
        let vec_rank = vector_results.get(id).copied().unwrap_or(1000);
        let mut score = crate::embedding::rrf_score(bm25_rank, vec_rank);

        // Exact term coverage: boost if a high fraction of query terms appear in the memory content
        if !query_tokens.is_empty() {
            let content_lower = mem.content.to_lowercase();
            let match_frac = query_tokens
                .iter()
                .filter(|t| content_lower.contains(t.as_str()))
                .count() as f64
                / query_tokens.len() as f64;
            if match_frac >= 0.8 {
                score *= 1.0 + (match_frac - 0.8) * 0.5; // up to +10% for 100% match
            }
        }

        score *= Database::query_intent_factor(&query_intent, mem);
        score *= Database::cognitive_activation_factor(mem, now_ts);

        // Importance tiebreaker: subtle nudge, never overrides relevance
        // imp 5 → 1.06x, imp 4 → 1.03x, imp 3 → 1.0x, imp 2 → 0.98x, imp 1 → 0.96x
        let imp_factor = 1.0 + (mem.importance as f64 - 3.0) * 0.03;
        score *= imp_factor;

        // Temporal recency: gentle boost, decaying over 30 days
        if let Ok(updated) = chrono::DateTime::parse_from_rfc3339(&mem.updated_at) {
            let age_days = (now_ts - updated.timestamp() as f64) / 86400.0;
            let recency = if age_days <= 3.0 {
                1.05
            } else if age_days <= 30.0 {
                1.0 + 0.05 * ((30.0 - age_days) / 27.0)
            } else {
                1.0
            };
            score *= recency;
        }

        // Temporal window: the query asks about a period. Dates come
        // from the `date` entities extracted at write time plus the
        // memory's own day. Inside → ×1.25, clearly outside → ×0.85.
        if let Some(window) = query_window.as_ref() {
            let mut dates: Vec<chrono::NaiveDate> =
                candidate_dates.get(id.as_str()).cloned().unwrap_or_default();
            if let Some(own_day) = crate::temporal::day_of_timestamp(&mem.created_at) {
                if !dates.contains(&own_day) {
                    dates.push(own_day);
                }
            }
            score *= crate::temporal::window_factor(window, &dates);
        }

        // KG expansion: subtle relevance signal from entity co-occurrence
        if !kg_expansion.is_empty() {
            let content_lower = mem.content.to_lowercase();
            let kg_hits = kg_expansion
                .iter()
                .filter(|t| content_lower.contains(t.as_str()))
                .count();
            if kg_hits > 0 {
                score *= 1.0 + (kg_hits as f64 * 0.04).min(0.15);
            }
        }

        // PageRank-like link boost
        if let Some(lb) = link_boosts.get(id) {
            if *lb < 0.0 {
                score *= 1.0 + lb; // penalty (e.g. 1.0 - 0.9 = 0.1x score)
            } else {
                score *= 1.0 + lb; // boost
            }
        }

        // Watcher boost (dynamic context)
        if let Some(keywords) = watcher_keywords {
            let content_lower = mem.content.to_lowercase();
            let match_count = keywords
                .iter()
                .filter(|w| content_lower.contains(w.to_lowercase().as_str()))
                .count();
            if match_count > 0 {
                score *= 1.0 + (match_count as f64 * 0.2); // +20% per matching keyword
            }
        }

        // Also boost if tag match
        if let Some(filter_tags) = tags {
            let filter_set: std::collections::HashSet<String> =
                filter_tags.iter().map(|t| t.to_lowercase()).collect();
            if mem
                .tags
                .iter()
                .any(|t| filter_set.contains(&t.to_lowercase()))
            {
                score *= 1.5;
            } else {
                score *= 0.1; // penalize if tags are requested but don't match
            }
        }

        // Penalize memories linked to expired knowledge triples (batch-preloaded)
        if let Some(&(active, expired)) = triple_counts.get(id.as_str()) {
            if expired > 0 {
                if active == 0 {
                    score *= 0.3;
                } else {
                    let ratio = active as f64 / (active + expired) as f64;
                    score *= 0.5 + (ratio * 0.5);
                }
            }
        }

        score
    };

    // Score every ranked or historically supported row first. Other rows
    // have rank 1000 in both lanes. Skip them only if even their best
    // possible score would strictly lose to a full pool (including MMR).
    let needed = session_candidate_limit.max(mmr_reserve_limit);
    let ceiling = unranked_ceiling(query_window.is_some(), tags, watcher_keywords);
    let mut remaining = Vec::new();
    let mut clear_winners = 0;
    for (id, mem) in &all_memories {
        if bm25_results.contains_key(id) || vector_results.contains_key(id)
            || dated.contains(id) || mem.importance > 5
        {
            let score = score_candidate(id, mem);
            clear_winners += usize::from(score > ceiling);
            rrf_scores.push((id.clone(), score));
        } else {
            remaining.push((id, mem));
        }
    }
    if clear_winners < needed {
        // Full fallback before scoring the tail: no reranking, access
        // logging or result publication has occurred on the tentative pass.
        if shortlisted {
            return search_scoped(store, now, query, limit, scope, false);
        }
        rrf_scores.extend(remaining.into_iter().map(|(id, mem)| (id.clone(), score_candidate(id, mem))));
    }

    // Deterministic tie-break on the memory id. Without it, two
    // candidates that happen to score identically (a common case
    // when the cross-encoder normalises into a small dynamic
    // range) would be ordered by the unstable HashMap iteration
    // order, producing different top-K from one process to the
    // next on the same input. The id-based break costs nothing
    // and turns the bench output into a reproducible artefact.
    rrf_scores.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });

    // A long literal passage can lose to a common prefix plus a vector
    // match before the reranker sees it. Keep it in the pool unless its
    // graph evidence is stale or negative. Date boundaries take priority.
    let literal = literal.filter(|id| {
        link_boosts.get(id).is_none_or(|boost| *boost >= 0.0)
            && triple_counts.get(id).is_none_or(|(_, expired)| *expired == 0)
    });
    if let Some(anchor) = &literal {
        rrf_scores.sort_by_key(|(id, _)| id != anchor);
    }
    if !dated.is_empty() {
        rrf_scores.sort_by_key(|(id, _)| !dated.contains(id));
    }
    let mut results: Vec<SearchResult> = Vec::new();
    // Session fusion needs a wider pool so it has something to
    // promote. MMR does *not* widen this pool: the graph, cluster and
    // cross-encoder stages are calibrated on a `limit`-sized pool and
    // widening it here cost 4–6 points of R@1 on memorypilot-fr-v2.
    // Instead the RRF ranks just below the pool are kept aside and
    // appended right before MMR, below every genuine finalist, so a
    // distinct candidate can still displace a near-duplicate.
    // A wide rerank needs that many finalists to rescore, whatever the
    // limit: the list is cut back to `limit` once they are ordered.
    let mut mmr_reserve: Vec<SearchResult> = Vec::new();
    for (rank, (id, score)) in rrf_scores.into_iter().enumerate() {
        if rank >= session_candidate_limit.max(mmr_reserve_limit) {
            break;
        }
        if let Some(mem) = all_memories.remove(&id) {
            let mut sources = candidate_sources
                .remove(&id)
                .map(|items| items.into_iter().collect::<Vec<_>>())
                .unwrap_or_else(|| {
                    let source = if pending_vectors.contains(&id) { "vector_pending" } else { "vector" };
                    vec![source.to_string()]
                });
            sources.sort();
            let result = SearchResult {
                memory: mem,
                score: (score * 10000.0).round() / 10000.0,
                sources,
            };
            if rank < session_candidate_limit {
                results.push(result);
            } else {
                mmr_reserve.push(result);
            }
        }
    }

    // Release the scan before the graph and neural models need the memory.
    drop(all_memories);
    drop(pending_vectors);
    drop(candidate_sources);

    // 4. GraphRAG Traversal (Expand context based on top matches)
    let top_ids: Vec<String> = results
        .iter()
        .take(3)
        .map(|r| r.memory.id.clone())
        .collect();
    // Graph neighbours are context, not matches: they must rank below
    // every candidate the query itself retrieved. RRF scores live in
    // 0.002–0.049 (k = 40), so the former hard-coded 0.1 put every
    // neighbour *above* the genuine top-10, the combinatorial pass
    // then kept them there, and the cross-encoder's top-12 window
    // was spent on them while real hits fell past `limit` — R@10 on
    // memorypilot-fr-v2 was capped at ~70% by this alone. Neighbours
    // now enter at half the weakest genuine score, capped in number,
    // and only the cross-encoder can promote one.
    const GRAPH_EXPANSION_MAX: usize = 4;
    let graph_score = results
        .last()
        .map(|weakest| weakest.score * 0.5)
        .unwrap_or(0.0);
    if let Ok(related_ids) = store.graph_neighbours(&top_ids, 1) {
        // A set iterates in a different order every process: sorted, the
        // capped expansion picks the same neighbours on every run.
        let mut related_ids: Vec<String> = related_ids.into_iter().collect();
        related_ids.sort();
        let mut added = 0usize;
        for rel_id in related_ids {
            if added >= GRAPH_EXPANSION_MAX {
                break;
            }
            // If it's not already in results, fetch it and add it
            if !results.iter().any(|r| r.memory.id == rel_id) {
                if let Ok(Some(mem)) = store.fetch_memory(&rel_id) {
                    if boundary.as_ref().is_some_and(|bound| bound.evidence(&mem.content) != Evidence::Supported) {
                        continue;
                    }
                    // A neighbour is held to the filters of the search, as
                    // the lexical and vector lanes are: a link may cross
                    // projects and kinds, the answer to a filtered search may not.
                    let in_project = canonical_project.as_deref().is_none_or(|wanted| mem.project.as_deref() == Some(wanted));
                    let of_kind = kind.is_none_or(|wanted| mem.kind == wanted);
                    if !in_project || !of_kind {
                        continue;
                    }
                    results.push(SearchResult {
                        memory: mem,
                        score: graph_score,
                        sources: vec!["graph".to_string()],
                    });
                    added += 1;
                }
            }
        }
    }

    // 5. Combinatorial Reranker — boost connected clusters
    // Greedy subgraph selection: prefer memories that are connected to other selected memories
    if results.len() > 2 {
        let result_ids: Vec<String> = results.iter().map(|r| r.memory.id.clone()).collect();
        let adjacency = store.build_adjacency_set(&result_ids);

        let mut selected: Vec<usize> = Vec::with_capacity(results.len());
        let mut remaining: Vec<usize> = (0..results.len()).collect();

        // Seed: pick the highest-scoring result
        selected.push(remaining.remove(0));

        while !remaining.is_empty() && selected.len() < results.len() {
            let mut best_idx = 0;
            let mut best_combined = f64::NEG_INFINITY;

            for (ri, &cand) in remaining.iter().enumerate() {
                let base_score = results[cand].score;
                let cand_id = &results[cand].memory.id;

                let conn_count = selected
                    .iter()
                    .filter(|&&si| {
                        let sel_id = &results[si].memory.id;
                        adjacency.contains(&(cand_id.clone(), sel_id.clone()))
                            || adjacency.contains(&(sel_id.clone(), cand_id.clone()))
                    })
                    .count();

                // connectivity_bonus: tiebreaker only — 5% per connected memory, capped at 15%
                let connectivity_bonus = (conn_count as f64 * 0.05).min(0.15);
                let combined = base_score * (1.0 + connectivity_bonus);

                if combined > best_combined {
                    best_combined = combined;
                    best_idx = ri;
                }
            }

            selected.push(remaining.remove(best_idx));
        }

        let mut reranked: Vec<SearchResult> = selected
            .into_iter()
            .map(|i| {
                std::mem::replace(
                    &mut results[i],
                    SearchResult {
                        memory: Memory {
                            id: String::new(),
                            content: String::new(),
                            kind: String::new(),
                            project: None,
                            tags: vec![],
                            source: String::new(),
                            importance: 0,
                            expires_at: None,
                            metadata: None,
                            created_at: String::new(),
                            updated_at: String::new(),
                            last_accessed_at: None,
                            access_count: 0,
                        },
                        score: 0.0,
                        sources: Vec::new(),
                    },
                )
            })
            .collect();

        // Ensure monotonically decreasing scores
        for i in 1..reranked.len() {
            let prev = reranked[i - 1].score;
            if reranked[i].score > prev {
                reranked[i].score = prev * 0.99;
            }
        }

        results = reranked;
    }

    crate::reranking::rerank_local(query, &mut results);
    // Superseded memories (replaced by a newer one) stay readable by id
    // but never surface in search. An expired one may still come in through
    // the graph lane. Both leave before the cross-encoder: it must read, and
    // the doubt below must weigh, what can be served.
    let is_stale = |hit: &SearchResult| supersede::is_superseded(&hit.memory.tags) || memories::is_expired(&hit.memory, now);
    let stale: Vec<_> = results.iter().chain(&mmr_reserve).filter(|hit| trace.is_some() && is_stale(hit)).map(|hit| {
        finalist(hit, if supersede::is_superseded(&hit.memory.tags) { "superseded" } else { "expired" })
    }).collect();
    results.retain(|hit| !is_stale(hit));
    mmr_reserve.retain(|hit| !is_stale(hit));
    // A dated source is served first whatever its score: it is read too.
    if !dated.is_empty() {
        results.sort_by_key(|hit| !dated.contains(&hit.memory.id));
    }
    // About to abstain: the hit that leads without a rerank is too far from
    // the query for its cosine alone to vouch for it.
    let head = results.iter().find(|hit| !unverified::is_unverified(&hit.memory)).or(results.first())
        .map(|top| top.memory.id.clone());
    let doubtful = || match (query_emb.as_deref(), head.as_ref()) {
        (Some(query_emb), Some(head)) => {
            let cosine = store.batch_memory_vectors(&[head]).get(head)
                .map_or(0.0, |vector| crate::embedding::query_similarity(crate::embedding::cosine_similarity(query_emb, vector)));
            cosine < SearchConfidence::abstain_cosine()
        }
        _ => false,
    };
    let cross = crate::stages::time_within("memory reranker", || crate::reranking::rerank_cross_encoder_if_enabled(query, &mut results, doubtful));
    unverified::demote_unverified(&mut results);

    // Reserve candidates enter below the weakest finalist, in RRF
    // order; only MMR can lift one into the top-`limit`.
    if !mmr_reserve.is_empty() {
        let weakest = results.last().map(|r| r.score).unwrap_or(0.0);
        let mut reserve_score = weakest * 0.9;
        for mut reserve in mmr_reserve.drain(..) {
            if results.iter().any(|r| r.memory.id == reserve.memory.id) {
                continue;
            }
            reserve.score = (reserve_score * 10000.0).round() / 10000.0;
            reserve_score *= 0.98;
            results.push(reserve);
        }
    }

    // The reserve is held to the same rule, and shows in the trace.
    let mut finalists: Vec<crate::telemetry::Finalist> = Vec::new();
    if trace.is_some() {
        finalists.extend(results.iter().map(|hit| finalist(hit, "below_limit")));
        finalists.extend(stale);
        for entry in &mut finalists {
            entry.cross = cross.logits.get(&entry.id).copied();
        }
    }

    // Retain ambiguous passages as context. The verdict below reads the
    // logit of its own head, never the one of a displaced hit.
    let passage = literal.as_ref().and_then(|anchor| {
        results.iter().find(|hit| {
            &hit.memory.id == anchor && hit.memory.content.contains(query.trim())
                && !unverified::is_unverified(&hit.memory)
        }).cloned()
    });
    if !dated.is_empty() {
        results.sort_by_key(|hit| !dated.contains(&hit.memory.id));
    }

    // Finalist vectors: one small IN query (≤ ~34 ids). They feed the
    // MMR redundancy term and the confidence cosine.
    let finalist_ids: Vec<&String> = results.iter().map(|r| &r.memory.id).collect();
    let finalist_vectors = store.batch_memory_vectors(&finalist_ids);
    // Session fusion can discard a singleton. Restore the exact passage
    // before assessing the actual head, never using another hit's logit.
    let ordered = passage.is_some();
    if let Some(passage) = passage {
        results = final_order(query, results, &finalist_vectors, limit, wide);
        retain_passage(&mut results, passage, limit);
    }
    let cosine_to_query = |vector: &Vec<f32>| query_emb.as_deref().map(|query_emb| crate::embedding::query_similarity(crate::embedding::cosine_similarity(query_emb, vector)));
    let finalist_cosines: Vec<f32> = results
        .iter()
        .filter_map(|result| finalist_vectors.get(&result.memory.id))
        .filter_map(cosine_to_query)
        .collect();
    let head_signals = |results: &[SearchResult]| {
        let head = results.first().map(|top| &top.memory.id);
        let cosine = head.and_then(|id| finalist_vectors.get(id)).and_then(cosine_to_query).unwrap_or(0.0);
        (cosine, head.and_then(|id| cross.logits.get(id)).copied())
    };
    let (mut top_cosine, mut cross_score) = head_signals(&results);
    if ordered {
        // The cross-encoder reads the start of a note only: it may vouch for a
        // literal passage, it cannot deny one it did not reach.
        cross_score = cross_score.filter(|score| *score >= SearchConfidence::trusted_cross_score());
    }
    let mut peak = if finalist_cosines.len() >= 3 {
        let others: Vec<f32> = finalist_cosines.iter().skip(1).copied().collect();
        top_cosine - others.iter().sum::<f32>() / others.len() as f32
    } else {
        0.0
    };
    let mut margin = ranking_margin(&results, ordered);

    if !ordered {
        let assessed = results.first().map(|top| top.memory.id.clone());
        results = final_order(query, results, &finalist_vectors, limit, wide);
        // Session fusion can drop the hit just measured: judge what is left.
        // A hit it only moved down is still served, and still vouches.
        if assessed.is_some_and(|id| results.iter().all(|hit| hit.memory.id != id)) {
            (top_cosine, cross_score) = head_signals(&results);
            (peak, margin) = (0.0, 0.0);
        }
    }

    let mut confidence = if query_emb.is_none() {
        SearchConfidence::words_only(cross_score, margin)
    } else if results.is_empty() {
        SearchConfidence::refused(Refusal::NotFound)
    } else {
        SearchConfidence::assess(top_cosine, peak, cross_score, margin)
    };

    if confidence.reason == Some(Refusal::LowSimilarity) && cross.state == crate::reranking::RerankState::OutOfTime {
        confidence.reason = Some(Refusal::OutOfBudget);
    }

    let undated = boundary.as_ref().and_then(|_| match results.first() {
        Some(hit) if !dated.contains(&hit.memory.id) => Some(Refusal::DateMismatch),
        Some(hit) => unverified::is_unverified(&hit.memory).then_some(Refusal::Unverified),
        None if outside_dates > 0 => Some(Refusal::DateMismatch),
        None => Some(Refusal::NotFound),
    });
    if let Some(reason) = undated {
        confidence.abstain = true;
        confidence.level = "none";
        if confidence.degraded.is_none() {
            confidence.reason = Some(reason);
        }
    }

    crate::stages::note("memory ranking", fusion_start.elapsed());
    if let Some(mut t) = trace.take() {
        t.timing_ms_fusion = fusion_start.elapsed().as_secs_f64() * 1000.0;
        t.timing_ms_total = search_start.elapsed().as_secs_f64() * 1000.0;
        t.results_returned = results.len();
        if let Some(top) = results.first() {
            t.top_score = top.score;
            t.top_sources = top.sources.clone();
        }
        t.abstain = confidence.abstain;
        t.refusal = confidence.reason.map(Refusal::as_str);
        t.rerank = Some(cross.state);
        t.top_cosine = confidence.top_cosine;
        t.cross_score = confidence.cross_score;
        t.margin = confidence.margin;
        t.dropped = [("expired", expired), ("superseded", superseded), ("outside_dates", outside_dates)]
            .into_iter()
            .filter(|&(_, count)| count > 0)
            .collect();
        for entry in &mut finalists {
            entry.cosine = finalist_vectors.get(&entry.id).and_then(cosine_to_query);
            if results.iter().any(|hit| hit.memory.id == entry.id) {
                entry.outcome = "returned";
            }
        }
        t.finalists = finalists;
        crate::telemetry::emit(&t);
    }

    let returned: Vec<String> = results.iter().map(|res| res.memory.id.clone()).collect();
    crate::stages::time("memory access log", || store.record_access(&returned));

    Ok((results, confidence))
}

#[cfg(test)]
mod pool_tests {
    use super::{asks_about_assistant, asks_for_whole_set, candidate_pool, compact_limit, final_order, CompactOptions};
    use crate::db::{Memory, SearchResult};
    use std::collections::HashMap;

    #[test]
    fn partial_vector_selection_matches_stable_sort_at_tied_cutoff() {
        for size in [0, 1, 99, 100, 101, 100_000] {
            let mut rows: Vec<_> = (0..size)
                .map(|ordinal| (ordinal.to_string(), (ordinal % 13) as f32, ordinal))
                .collect();
            let mut expected = rows.clone();
            expected.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
            expected.truncate(100);
            super::best_vectors(&mut rows);
            assert_eq!(rows, expected);
        }
    }

    #[test]
    fn tail_bound_covers_all_bonuses_and_disables_skipping_for_watchers() {
        let boosted = crate::embedding::rrf_score(1000, 1000)
            * 1.10 * 1.35 * 1.12 * 1.06 * 1.05 * 1.25 * 1.15 * 1.25 * 1.5;
        let tags = vec!["tag".to_string()];
        assert!(super::unranked_ceiling(true, Some(&tags), None) > boosted);
        assert!(super::unranked_ceiling(false, None, Some(&tags)).is_infinite());
    }

    #[test]
    fn long_passages_preserve_the_tail_and_escape_query_syntax() {
        let passage = "A sufficiently long exact passage with the final \"detail\"";
        assert_eq!(super::full_passage(passage).unwrap(), format!("\"{}\"", passage.replace('"', "\"\"")));
        assert!(super::full_passage("ordinary short lookup").is_none());
        assert!(super::full_passage(&format!("{passage}?")).is_none());
    }

    #[test]
    fn exact_passage_survives_session_fusion_without_duplicate_or_score_transfer() {
        let mut results = vec![turn("session__t5", 0.9), turn("session__t4", 0.8)];
        for _ in 0..2 {
            super::retain_passage(&mut results, turn("literal", 0.3), 2);
            assert_eq!(results.len(), 2);
            assert_eq!(results[0].memory.id, "literal");
            assert_eq!(results[0].score, 0.3);
            assert_eq!(results[1].memory.id, "session__t5");
        }
        super::retain_passage(&mut results, turn("literal", 0.3), 1);
        assert_eq!(results.len(), 1);
        assert_eq!(super::ranking_margin(&results, true), 0.0);
        assert_eq!(super::ranking_margin(&results, false), 1.0);
    }

    fn turn(id: &str, score: f64) -> SearchResult {
        SearchResult {
            memory: Memory {
                id: id.to_string(),
                content: String::new(),
                kind: "fact".to_string(),
                project: None,
                tags: Vec::new(),
                source: "test".to_string(),
                importance: 3,
                expires_at: None,
                created_at: String::new(),
                updated_at: String::new(),
                metadata: None,
                last_accessed_at: None,
                access_count: 0,
            },
            score,
            sources: Vec::new(),
        }
    }

    #[test]
    fn a_wide_list_keeps_the_reranker_order() {
        std::env::remove_var("MEMORYPILOT_MMR");
        // Three turns of one session first, then one turn of six others.
        let ids = ["a__t0", "a__t1", "a__t2", "b__t0", "c__t0", "d__t0", "e__t0", "f__t0", "g__t0"];
        let results: Vec<SearchResult> =
            ids.iter().enumerate().map(|(index, id)| turn(id, 1.0 - index as f64 * 0.01)).collect();
        // "what did" makes session fusion run on a default search.
        let query = "what did I do last week";
        let wide = final_order(query, results.clone(), &HashMap::new(), 5, true);
        let order: Vec<&str> = wide.iter().map(|r| r.memory.id.as_str()).collect();
        assert_eq!(order, ids[..5].to_vec(), "the session's turns stay where the reranker put them");
        let default = final_order(query, results, &HashMap::new(), 5, false);
        let order: Vec<&str> = default.iter().map(|r| r.memory.id.as_str()).collect();
        assert_eq!(order.len(), 5);
        assert_ne!(order, ids[..5].to_vec(), "a default search still spreads over sessions");
    }

    #[test]
    fn a_query_about_the_assistant_keeps_its_replies_whole_further_down() {
        assert!(asks_about_assistant("Can you remind me what you suggested for the trip?"));
        assert!(asks_about_assistant("Rappelle-moi ce que tu m\u{2019}as conseillé pour le voyage"));
        assert!(!asks_about_assistant("How many projects did I lead this year?"));
        assert!(!asks_about_assistant("Combien de projets ai-je menés cette année ?"));
        // Whole words only.
        assert!(asks_about_assistant("What did you say about the lease?"));
        assert!(!asks_about_assistant("When did your team ship the release?"));
        assert!(!asks_about_assistant("Did yourself or Sam book the hotel?"));
        assert!(!asks_about_assistant("Is the bayou saidto be flooded?"));
        // Other apostrophes and capitals.
        assert!(asks_about_assistant("Qu\u{02BC}est-ce que TU M\u{02BC}AS conseillé ?"));
        assert!(asks_about_assistant("RAPPELLE-MOI CE QUE tu as dit"));
        let defaults = CompactOptions::default();
        assert_eq!(defaults.for_query("What did you recommend for dinner?").full_top, 10);
        assert_eq!(defaults.for_query("Where did I park?"), defaults);
        let wider = CompactOptions { full_top: 20, chars: 150 };
        assert_eq!(wider.for_query("What did you recommend?").full_top, 20);
    }

    #[test]
    fn a_total_or_an_order_gets_a_deeper_compact_list() {
        assert!(asks_for_whole_set("How much did I spend in total on the bike?"));
        assert!(asks_for_whole_set("What is the order of the three trips, from earliest to latest?"));
        assert!(asks_for_whole_set("Dans quel ordre ai-je visité ces musées ?"));
        assert!(!asks_for_whole_set("How many doctors did I visit?"));
        assert!(!asks_for_whole_set("What did I order for dinner?"));
        assert!(!asks_for_whole_set("Is the totality of the lease paid?"));
        assert_eq!(compact_limit("How much in total?", 50), 70);
        assert_eq!(compact_limit("How much in total?", 30), 42);
        assert_eq!(compact_limit("How much in total?", 90), 100);
        assert_eq!(compact_limit("Where did I park?", 50), 50);
    }

    #[test]
    fn a_wide_rerank_keeps_more_finalists_than_it_rescores_whatever_the_limit() {
        assert_eq!(candidate_pool(10, false), 10);
        assert_eq!(candidate_pool(50, false), 50);
        assert_eq!(candidate_pool(30, true), 100);
        assert_eq!(candidate_pool(50, true), 100);
        assert_eq!(candidate_pool(100, true), 100);
        assert!(candidate_pool(50, true) > crate::reranking::WIDE_RERANK_WIDTH);
    }
}
