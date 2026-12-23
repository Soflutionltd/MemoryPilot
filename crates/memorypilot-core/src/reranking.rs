use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::OnceLock;

use crate::db::SearchResult;

pub fn rerank_local(query: &str, results: &mut [SearchResult]) {
    if results.len() <= 1 {
        return;
    }

    let query_lower = query.to_ascii_lowercase();
    let query_tokens = significant_tokens(&query_lower);
    let query_entities = entity_values(query, None);
    let intent = LocalIntent::from_query(&query_lower);

    for result in results.iter_mut() {
        let content_lower = result.memory.content.to_ascii_lowercase();
        let mut factor: f64 = 1.0;

        if !query_tokens.is_empty() {
            let token_hits = query_tokens
                .iter()
                .filter(|token| content_lower.contains(token.as_str()))
                .count();
            let coverage = token_hits as f64 / query_tokens.len() as f64;
            if coverage >= 0.5 {
                factor *= 1.0 + (coverage * 0.10);
            }
        }

        if query_lower.len() >= 12 && content_lower.contains(&query_lower) {
            factor *= 1.12;
        }

        if !query_entities.is_empty() {
            let content_entities =
                entity_values(&result.memory.content, result.memory.project.as_deref());
            let overlap = query_entities.intersection(&content_entities).count();
            if overlap > 0 {
                factor *= 1.0 + (overlap as f64 * 0.05).min(0.15);
            }
        }

        if intent.preference && preference_signal(&result.memory.kind, &content_lower) {
            factor *= 1.08;
        }
        if intent.temporal && temporal_signal(&result.memory.id, &content_lower) {
            factor *= 1.06;
        }
        if intent.user_turn && content_lower.trim_start().starts_with("user:") {
            factor *= 1.07;
        }
        if intent.assistant_turn && content_lower.trim_start().starts_with("assistant:") {
            factor *= 1.07;
        }
        if intent.update && update_signal(&content_lower) {
            factor *= 1.07;
        }
        result.score = (result.score * factor.min(1.35) * 10000.0).round() / 10000.0;
    }

    results.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| left.memory.id.cmp(&right.memory.id))
    });

    for index in 1..results.len() {
        let previous = results[index - 1].score;
        if results[index].score > previous {
            results[index].score = (previous * 0.999 * 10000.0).round() / 10000.0;
        }
    }
}

/// What became of the cross-encoder lane in one search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RerankState {
    Ran,
    /// Too few candidates to order.
    TooFew,
    /// Off by setting, or by the caller ([`without_cross_rerank`]).
    Disabled,
    /// The query reads as plain English, which the fusion ranks well.
    EasyQuery,
    /// The fused scores already separate the top hit.
    ClearTop,
    /// The budget ran out before every candidate was read.
    OutOfTime,
    Unavailable,
}

/// The cross-encoder lane: its state, and the raw logit of each candidate
/// it read, by memory id. A verdict uses the logit of its own hit.
pub struct CrossRerank {
    pub state: RerankState,
    pub logits: std::collections::HashMap<String, f32>,
}

impl CrossRerank {
    fn not_run(state: RerankState) -> Self {
        Self { state, logits: std::collections::HashMap::new() }
    }
}

/// Why this search goes without the cross-encoder, if it does. `doubtful`
/// tells whether the search is about to abstain on the cosine of its top
/// hit. Order and speed no longer matter then: a hit that wins by its words
/// widens the score gap and has a weak cosine, so the shortcuts would skip
/// the only judge able to confirm it.
fn skip_state(query: &str, results: &[SearchResult], doubtful: impl FnOnce() -> bool) -> Option<RerankState> {
    if results.is_empty() {
        return Some(RerankState::TooFew);
    }
    if is_cross_encoder_off() {
        return Some(RerankState::Disabled);
    }
    let shortcut = if results.len() == 1 {
        RerankState::TooFew
    } else if !should_run_cross_encoder(query) {
        RerankState::EasyQuery
    } else if !is_force_enabled() && is_confident_top(results) {
        RerankState::ClearTop
    } else {
        return None;
    };
    (!doubtful()).then_some(shortcut)
}

/// Reorders the top of `results` by the cross-encoder, unless a shortcut
/// of [`skip_state`] applies.
pub fn rerank_cross_encoder_if_enabled(
    query: &str,
    results: &mut Vec<SearchResult>,
    doubtful: impl FnOnce() -> bool,
) -> CrossRerank {

    // Confidence gate: when the primary lane already separates the top
    // hit from the rest by a wide score margin, the cross-encoder
    // rarely changes the order — and paying ~150-200 ms per query for
    // a no-op decision is the wrong trade. The gate measures the
    // relative gap between the top-1 and the top-3 score; if the top
    // is confidently ahead, we skip rerank. Tuning: a gap >= 25% of
    // the top-1 score has been observed to leave R@5 unchanged on
    // memorypilot-fr and LongMemEval while halving the average rerank
    // workload on the easy English tail. Lower thresholds were tried
    // in v4.3 (0.12, 0.18) but cost R@5 on FR without producing a
    // real latency win, so 0.25 was retained.
    //
    // The gate is intentionally OFF when the user forces rerank with
    // MEMORYPILOT_CROSS_RERANK=1: in that mode they explicitly want
    // every query reranked (typically for ranking ablations).
    if let Some(state) = skip_state(query, results, doubtful) {
        return CrossRerank::not_run(state);
    }

    let top_k = rerank_width(
        std::env::var("MEMORYPILOT_CROSS_RERANK_TOP_K").ok().as_deref(),
        WIDE_SCOPE.with(|c| c.get()),
    )
    .min(results.len());

    let documents = results
        .iter()
        .take(top_k)
        .map(|result| truncate_document(&result.memory.content))
        .collect::<Vec<_>>();

    // The budget counts from here: waiting for a model another search holds
    // is time the caller waits too.
    let deadline = rerank_budget(
        std::env::var("MEMORYPILOT_RERANK_BUDGET_MS").ok().as_deref(),
        BUDGET_SCOPE.with(|c| c.get()),
    )
    .map(|budget| std::time::Instant::now() + budget);
    let reranked = {
        // Acquire one model from the rerank pool. The pool serializes
        // access only at the level of an individual model — multiple
        // workers can rerank in parallel as long as the pool has free
        // models. Without it, every concurrent search funneled through
        // a single Mutex<TextRerank> and the throughput collapsed
        // (-18% qps when forcing rerank on every query in the
        // concurrency bench).
        match acquire_pooled_reranker() {
            Some(mut handle) => handle
                .with_model(|model| model.scores_within(query, &documents, deadline))
                .flatten(),
            None => None,
        }
    };

    // Out of time, the model returns the scores of the candidates it got
    // to: the window shrinks to them, the rest keeps its order after them.
    let Some(scores) = reranked.filter(|scores| scores.iter().all(|&(index, _)| index < top_k)) else {
        let late = deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline);
        return CrossRerank::not_run(if late { RerankState::OutOfTime } else { RerankState::Unavailable });
    };
    if scores.is_empty() {
        return CrossRerank::not_run(RerankState::OutOfTime);
    }
    let state = if scores.len() < top_k { RerankState::OutOfTime } else { RerankState::Ran };
    let mut window: Vec<SearchResult> = Vec::with_capacity(scores.len());
    let mut unscored: Vec<SearchResult> = Vec::new();
    for (index, result) in results.drain(..top_k).enumerate() {
        if scores.iter().any(|&(scored, _)| scored == index) {
            window.push(result);
        } else {
            unscored.push(result);
        }
    }
    unscored.append(results);
    *results = window;
    results.append(&mut unscored);
    let top_k = scores.len();
    let verdict = CrossRerank {
        state,
        logits: results.iter().zip(&scores).map(|(result, &(_, score))| (result.memory.id.clone(), score)).collect(),
    };
    if top_k == 1 {
        // Nothing to compare it with: it keeps its score.
        return verdict;
    }
    let reranked: Vec<CrossScore> = scores
        .into_iter()
        .enumerate()
        .map(|(index, (_, score))| CrossScore { index, score })
        .collect();

    let min_cross = reranked
        .iter()
        .map(|result| result.score)
        .fold(f32::INFINITY, f32::min);
    let max_cross = reranked
        .iter()
        .map(|result| result.score)
        .fold(f32::NEG_INFINITY, f32::max);
    let cross_span = (max_cross - min_cross).max(0.0001);

    let original_scores = results
        .iter()
        .take(top_k)
        .map(|result| result.score)
        .collect::<Vec<_>>();
    let min_original = original_scores
        .iter()
        .copied()
        .fold(f64::INFINITY, f64::min);
    let max_original = original_scores
        .iter()
        .copied()
        .fold(f64::NEG_INFINITY, f64::max);
    let original_span = (max_original - min_original).max(0.0001);

    let cross_weight = cross_weight_from(
        std::env::var("MEMORYPILOT_CROSS_RERANK_WEIGHT").ok().as_deref(),
    );
    let original_weight = 1.0 - cross_weight;

    let mut fused = results.drain(..top_k).collect::<Vec<_>>();
    for cross in reranked {
        if let Some(result) = fused.get_mut(cross.index) {
            let original_norm = (result.score - min_original) / original_span;
            let cross_norm = (cross.score - min_cross) as f64 / cross_span as f64;
            let fused_score = (original_norm * original_weight) + (cross_norm * cross_weight);
            result.score = (fused_score * 10000.0).round() / 10000.0;
        }
    }

    fused.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| left.memory.id.cmp(&right.memory.id))
    });
    fused.append(results);
    *results = fused;
    verdict
}

/// Fusion ratio between the original RRF score and the cross encoder's
/// relevance signal, both min-max normalised over the reranked window.
/// At 1.0 the window is ordered by the cross-encoder alone. Measured with
/// multilingual-reranker-small: `--benchmark-fr` R@1 98.2% at 1.0 and
/// 96.3% at 0.6; LongMemEval-S coverage with the first 50 turns, rerank
/// over 64, 97.0% of the questions complete at 1.0.
const DEFAULT_CROSS_WEIGHT: f64 = 1.0;

/// `MEMORYPILOT_CROSS_RERANK_WEIGHT`, bounded to [0, 1]. A value that does
/// not parse, or is not finite, falls back to the default: a NaN weight
/// would make every fused score NaN.
fn cross_weight_from(raw: Option<&str>) -> f64 {
    raw.and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
        .unwrap_or(DEFAULT_CROSS_WEIGHT)
        .clamp(0.0, 1.0)
}

struct CrossScore {
    index: usize,
    score: f32,
}

enum CrossRerankerState {
    Ready(Reranker),
    /// The model could not be loaded, and when that was tried.
    Unavailable(String, std::time::Instant),
}

/// A failed load (no network at the first search) is tried again after
/// this long, instead of leaving the search without rerank until the
/// session is evicted.
const UNAVAILABLE_RETRY: std::time::Duration = std::time::Duration::from_secs(60);

fn report_failed_run(error: String) {
    eprintln!("[reranker] cross-encoder run failed: {}", error);
}

/// A loaded cross-encoder, driven through `ort` directly.
enum Reranker {
    Ort(Box<OrtReranker>),
}

impl Reranker {
    /// One relevance score per document, in input order.
    fn scores(&mut self, query: &str, documents: &[String]) -> Option<Vec<f32>> {
        let Reranker::Ort(model) = self;
        model.scores(query, documents).map_err(report_failed_run).ok()
    }

    /// `(input index, score)` for every document or, once `deadline` has
    /// passed, for the ones scored by then (see [`OrtReranker::scores_within`]).
    fn scores_within(
        &mut self,
        query: &str,
        documents: &[String],
        deadline: Option<std::time::Instant>,
    ) -> Option<Vec<(usize, f32)>> {
        let Reranker::Ort(model) = self;
        model.scores_within(query, documents, deadline).map_err(report_failed_run).ok()
    }
}

/// Padded tokens per ONNX run for the cross-encoder (batch × longest
/// pair). 12 memory snippets of ~100 tokens fit in one run; 512-token
/// pairs go two at a time. Small on purpose — see the embedder.
const RERANK_TOKEN_BUDGET: usize = 1024;
const RERANK_MAX_TOKENS: usize = 512;

// The complete ordered window is part of the key: ONNX quantization
// can depend on the batch. Never reuse partial, failed or stale scores.
type CachedWindow = ([u8; 32], Vec<(usize, f32)>);
#[derive(Default)]
struct ScoreCache(std::collections::VecDeque<CachedWindow>);

impl ScoreCache {
    fn key(query: &str, documents: &[String]) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        for text in std::iter::once(query).chain(documents.iter().map(String::as_str)) {
            digest.update(text.len().to_le_bytes());
            digest.update(text.as_bytes());
        }
        digest.finalize().into()
    }
    fn put(&mut self, key: [u8; 32], scores: &[(usize, f32)], count: usize) {
        if scores.len() == count && scores.iter().all(|(_, value)| value.is_finite()) {
            self.0.push_front((key, scores.to_vec()));
            self.0.truncate(64);
        }
    }
}

struct OrtReranker {
    cache: ScoreCache,
    session: ort::session::Session,
    tokenizer: crate::tokenizer::SentencePieceBpe,
    run_options: ort::session::RunOptions,
    needs_token_type_ids: bool,
}

/// A cross-encoder served through `ort`: its int8 graph and its
/// `tokenizer.json`, both pinned files of a release of this repository.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct OrtRerankerSpec {
    pub label: &'static str,
    /// Release of the MemoryPilot repository that carries the files.
    pub mirror_tag: &'static str,
    pub graph: crate::model_mirror::MirroredFile,
    pub tokenizer: crate::model_mirror::MirroredFile,
}

impl OrtReranker {
    fn load(spec: OrtRerankerSpec) -> Result<Self, String> {
        // The repositories embed the weights in the protobuf; ONNX Runtime
        // 1.28 loads that layout with ~3 copies resident. Convert once to
        // external data so the weights are memory-mapped instead.
        let source = crate::model_mirror::mirrored_file(spec.mirror_tag, &spec.graph)?;
        let tokenizer_path = crate::model_mirror::mirrored_file(spec.mirror_tag, &spec.tokenizer)?;
        Self::from_files(spec, &source, &tokenizer_path)
    }

    fn from_files(
        spec: OrtRerankerSpec,
        source: &std::path::Path,
        tokenizer_path: &std::path::Path,
    ) -> Result<Self, String> {
        let graph_path = crate::onnx_external::externalized_source(source, spec.mirror_tag)?;
        let (session, tokenizer) = crate::model_session::load(&graph_path, rerank_intra_threads(), || {
            crate::tokenizer::SentencePieceBpe::from_file(tokenizer_path)
                .map_err(|error| format!("reranker tokenizer load: {}", error))
        })?;
        let needs_token_type_ids = session
            .inputs()
            .iter()
            .any(|input| input.name() == "token_type_ids");

        let mut run_options = ort::session::RunOptions::new()
            .map_err(|error| format!("ort run options: {}", error))?;
        run_options
            .set("memory.enable_memory_arena_shrinkage", "cpu:0")
            .map_err(|error| format!("ort arena shrinkage: {}", error))?;

        Ok(Self {
            cache: ScoreCache::default(),
            session,
            tokenizer,
            run_options,
            needs_token_type_ids,
        })
    }

    fn scores(&mut self, query: &str, documents: &[String]) -> Result<Vec<f32>, String> {
        let encodings = self.tokenizer.encode_pairs(query, documents, RERANK_MAX_TOKENS);

        let mut scores = vec![0.0f32; documents.len()];
        self.score_range(&encodings, 0..encodings.len(), &mut scores, &mut Vec::new(), &mut || false)?;
        Ok(scores)
    }

    /// Like [`Self::scores`], within a time budget, as `(input index,
    /// score)` pairs in input order. The first [`DEFAULT_RERANK_WIDTH`]
    /// documents are scored first, then the rest. When `deadline` passes,
    /// the scores obtained by then are returned; none yet is an error.
    /// A machine under heavy load then answers with a narrower rerank, or
    /// none, instead of holding a search for tens of seconds.
    fn scores_within(
        &mut self,
        query: &str,
        documents: &[String],
        deadline: Option<std::time::Instant>,
    ) -> Result<Vec<(usize, f32)>, String> {
        let key = ScoreCache::key(query, documents);
        if deadline.is_none_or(|end| std::time::Instant::now() < end) {
            if let Some((_, scores)) = self.cache.0.iter().find(|(hash, _)| hash == &key) {
                return Ok(scores.clone());
            }
        }
        let scores = self.scores_until(query, documents, &mut || {
            deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline)
        })?;
        self.cache.put(key, &scores, documents.len());
        Ok(scores)
    }

    /// [`Self::scores_within`] with the clock given: `out_of_time` is asked
    /// before each pack.
    fn scores_until(
        &mut self,
        query: &str,
        documents: &[String],
        out_of_time: &mut dyn FnMut() -> bool,
    ) -> Result<Vec<(usize, f32)>, String> {
        let encodings = self.tokenizer.encode_pairs(query, documents, RERANK_MAX_TOKENS);
        let head = DEFAULT_RERANK_WIDTH.min(encodings.len());
        let mut scores = vec![0.0f32; documents.len()];
        let mut scored: Vec<usize> = Vec::with_capacity(documents.len());
        let on_time = self.score_range(&encodings, 0..head, &mut scores, &mut scored, out_of_time)?
            && self.score_range(&encodings, head..encodings.len(), &mut scores, &mut scored, out_of_time)?;
        if scored.is_empty() {
            return Err("time budget spent before any candidate was scored".to_string());
        }
        if !on_time {
            eprintln!(
                "[MemoryPilot] reranker out of time: {} of {} candidates rescored (MEMORYPILOT_RERANK_BUDGET_MS)",
                scored.len(),
                documents.len()
            );
        }
        scored.sort_unstable();
        Ok(scored.into_iter().map(|index| (index, scores[index])).collect())
    }

    /// Scores the documents of `range` into `scores`, packed longest first
    /// so each pack pads little, and names them in `scored`. The pack that
    /// holds the best ranked document runs first. Returns false when
    /// `out_of_time` said so before the last pack started: the range is
    /// then only partly scored.
    fn score_range(
        &mut self,
        encodings: &[Vec<u32>],
        range: std::ops::Range<usize>,
        scores: &mut [f32],
        scored: &mut Vec<usize>,
        out_of_time: &mut dyn FnMut() -> bool,
    ) -> Result<bool, String> {
        let mut order: Vec<usize> = range.collect();
        order.sort_by_key(|&index| std::cmp::Reverse(encodings[index].len()));

        let mut packs: Vec<(usize, &[usize])> = Vec::new();
        let mut start = 0;
        while start < order.len() {
            let width = encodings[order[start]].len().max(1);
            let rows = (RERANK_TOKEN_BUDGET / width).max(1);
            let end = (start + rows).min(order.len());
            packs.push((width, &order[start..end]));
            start = end;
        }
        packs.sort_by_key(|(_, pack)| pack.iter().copied().min());

        for (width, pack) in packs {
            if out_of_time() {
                return Ok(false);
            }
            let logits = self.run_pack(encodings, pack, width)?;
            for (&index, logit) in pack.iter().zip(logits) {
                scores[index] = logit;
                scored.push(index);
            }
        }
        Ok(true)
    }

    fn run_pack(
        &mut self,
        encodings: &[Vec<u32>],
        pack: &[usize],
        width: usize,
    ) -> Result<Vec<f32>, String> {
        let batch = pack.len();
        let pad_id = self.tokenizer.pad_id() as i64;
        let mut ids = Vec::with_capacity(batch * width);
        let mut mask = Vec::with_capacity(batch * width);
        for &index in pack {
            let encoding = &encodings[index];
            let len = encoding.len().min(width);
            ids.extend(encoding[..len].iter().map(|&id| id as i64));
            ids.extend(std::iter::repeat_n(pad_id, width - len));
            mask.extend(std::iter::repeat_n(1i64, len));
            mask.extend(std::iter::repeat_n(0i64, width - len));
        }
        let shape = [batch, width];
        let mut inputs = ort::inputs![
            "input_ids" => ort::value::Tensor::from_array((shape, ids))
                .map_err(|error| format!("input_ids tensor: {}", error))?,
            "attention_mask" => ort::value::Tensor::from_array((shape, mask))
                .map_err(|error| format!("attention_mask tensor: {}", error))?,
        ];
        if self.needs_token_type_ids {
            let zeros = vec![0i64; batch * width];
            inputs.push((
                "token_type_ids".into(),
                ort::value::Tensor::from_array((shape, zeros))
                    .map_err(|error| format!("token_type_ids tensor: {}", error))?
                    .into(),
            ));
        }
        let outputs = self
            .session
            .run_with_options(inputs, &self.run_options)
            .map_err(|error| format!("ort run: {}", error))?;
        let logits = outputs.get("logits").ok_or("the graph has no logits output")?;
        let (out_shape, data) = logits
            .try_extract_tensor::<f32>()
            .map_err(|error| format!("logits extract: {}", error))?;
        let dims: Vec<i64> = out_shape.iter().copied().collect();
        // [batch, 1] for the single-label regression head.
        if dims.first().copied() != Some(batch as i64) || data.len() != batch {
            return Err(format!("logits shape {:?}, expected [{}, 1]", dims, batch));
        }
        Ok(data.to_vec())
    }
}

/// True when the top-1 score sits far enough above the top-3 score
/// that a rerank is unlikely to change the ordering. Returns `false`
/// for very short result lists where the gap is meaningless. The
/// gate ratio is tunable via `MEMORYPILOT_GATE_RATIO` (default 0.25
/// — empirically the best operating point on the FR bench, lower
/// ratios cost R@5 without meaningfully improving latency because
/// most non-English queries have naturally low gap/top ratios and
/// fail the gate either way).
fn is_confident_top(results: &[SearchResult]) -> bool {
    if results.len() < 3 {
        return false;
    }
    let top = results[0].score;
    let third = results[2].score;
    if top <= 0.0 {
        return false;
    }
    let ratio = std::env::var("MEMORYPILOT_GATE_RATIO")
        .ok()
        .and_then(|raw| raw.parse::<f64>().ok())
        .unwrap_or(0.25)
        .clamp(0.0, 1.0);
    let gap = top - third;
    gap / top >= ratio
}

thread_local! {
    static FORCE_SCOPE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static WIDE_SCOPE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SKIP_SCOPE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static BUDGET_SCOPE: std::cell::Cell<Option<std::time::Duration>> = const { std::cell::Cell::new(None) };
}

/// Run `f` with the cross-encoder given at most `budget` per search it
/// makes (less when `MEMORYPILOT_RERANK_BUDGET_MS` is shorter). Used where
/// someone waits for the answer before anything else can start: the hook
/// that runs on every prompt.
pub fn with_rerank_budget<T>(budget: std::time::Duration, f: impl FnOnce() -> T) -> T {
    let previous = BUDGET_SCOPE.with(|c| c.replace(Some(budget)));
    let out = f();
    BUDGET_SCOPE.with(|c| c.set(previous));
    out
}

/// Run `f` with the cross-encoder left out of every search it makes,
/// whatever the query and the setting. Used where the memories are a
/// side note to another answer (the ones `find_conversation` attaches):
/// their order is not worth the 0.7 to 1.1 s the model takes on a
/// query it finds hard.
pub fn without_cross_rerank<T>(f: impl FnOnce() -> T) -> T {
    let previous = SKIP_SCOPE.with(|c| c.replace(true));
    let out = f();
    SKIP_SCOPE.with(|c| c.set(previous));
    out
}

/// Candidates the cross-encoder rescores by default, and in a wide rerank.
const DEFAULT_RERANK_WIDTH: usize = 12;
pub const WIDE_RERANK_WIDTH: usize = 64;

/// Run `f` with the cross-encoder forced on and rescoring the first
/// [`WIDE_RERANK_WIDTH`] candidates of every search it makes. Used by the
/// compact search: the turns that hold the answer then sit high enough for
/// a short context to keep them (LongMemEval-S, first 50 turns: every
/// evidence turn present for 97.0% of the questions, 95.7% without).
pub fn with_wide_rerank<T>(f: impl FnOnce() -> T) -> T {
    let previous = WIDE_SCOPE.with(|c| c.replace(true));
    let out = with_forced_rerank(f);
    WIDE_SCOPE.with(|c| c.set(previous));
    out
}

/// True inside [`with_wide_rerank`].
pub(crate) fn wide_scope() -> bool {
    WIDE_SCOPE.with(|c| c.get())
}

/// Time the cross-encoder may take per search before it narrows its window.
const DEFAULT_RERANK_BUDGET_MS: u64 = 4000;

/// `MEMORYPILOT_RERANK_BUDGET_MS`: the time budget of one rerank, `0` for
/// none. A value that does not parse keeps the default. Inside
/// [`with_rerank_budget`], the shorter of the two.
fn rerank_budget(raw: Option<&str>, scoped: Option<std::time::Duration>) -> Option<std::time::Duration> {
    let millis = raw.and_then(|value| value.trim().parse::<u64>().ok()).unwrap_or(DEFAULT_RERANK_BUDGET_MS);
    let configured = (millis > 0).then(|| std::time::Duration::from_millis(millis));
    match (configured, scoped) {
        (Some(configured), Some(scoped)) => Some(configured.min(scoped)),
        (configured, scoped) => configured.or(scoped),
    }
}

/// How many candidates the cross-encoder rescores: the wide width inside
/// [`with_wide_rerank`], else `MEMORYPILOT_CROSS_RERANK_TOP_K` (2 to 64).
fn rerank_width(raw: Option<&str>, wide: bool) -> usize {
    if wide {
        return WIDE_RERANK_WIDTH;
    }
    raw.and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_RERANK_WIDTH)
        .clamp(2, WIDE_RERANK_WIDTH)
}

/// Run `f` with the cross-encoder forced on for every search it makes
/// (unless MEMORYPILOT_CROSS_RERANK=off). Used by `recall`, which runs
/// once per conversation: precision of the first result matters more
/// there than the ~0.2 s the rerank costs.
pub fn with_forced_rerank<T>(f: impl FnOnce() -> T) -> T {
    let previous = FORCE_SCOPE.with(|c| c.replace(true));
    let out = f();
    FORCE_SCOPE.with(|c| c.set(previous));
    out
}

fn forced_scope() -> bool {
    FORCE_SCOPE.with(|c| c.get())
}

fn is_force_enabled() -> bool {
    forced_scope() || matches!(
        std::env::var("MEMORYPILOT_CROSS_RERANK").as_deref(),
        Ok("1") | Ok("true") | Ok("TRUE") | Ok("always") | Ok("fastembed") | Ok("onnx")
    )
}

fn is_cross_encoder_off() -> bool {
    SKIP_SCOPE.with(|c| c.get()) || matches!(
        std::env::var("MEMORYPILOT_CROSS_RERANK").as_deref(),
        Ok("0") | Ok("false") | Ok("FALSE") | Ok("off")
    )
}

fn should_run_cross_encoder(query: &str) -> bool {
    if SKIP_SCOPE.with(|c| c.get()) {
        return false;
    }
    // Default: `adaptive`. Empirically the right operating point —
    // `1`/`true` blanket-on inflates p50 latency from ~50ms to ~2s on
    // LongMemEval (43x) for a +0.5pp R@5 gain, while `adaptive` keeps
    // latency near baseline on the easy English long tail and still
    // captures the high-value gains on hard queries (preference,
    // temporal, "did I mention", multilingual). On the FR bench the
    // adaptive lane catches every French query (R@5 +6.6pp, R@10
    // +6.6pp, MRR +5.9pp at ~480ms/query).
    //
    // Tested in v4.3: dropping the heuristic entirely and relying
    // only on the score-based confidence gate cost -2.8 pp R@5 on
    // memorypilot-fr-v2 because the gate signal alone misclassifies
    // a long tail of ambiguous French queries with naturally wide
    // gaps. The surface heuristic + gate combo is strictly better.
    match std::env::var("MEMORYPILOT_CROSS_RERANK") {
        Ok(value)
            if matches!(
                value.as_str(),
                "1" | "true" | "TRUE" | "always" | "fastembed" | "onnx"
            ) =>
        {
            true
        }
        Ok(value) if matches!(value.as_str(), "0" | "false" | "FALSE" | "off") => false,
        _ if forced_scope() => true,
        // Default + explicit "adaptive": run only when the query
        // looks hard or non-English (where the multilingual cross
        // encoder shines).
        _ => is_hard_query(query),
    }
}

fn is_hard_query(query: &str) -> bool {
    let query_lower = query.to_ascii_lowercase();
    let intent = LocalIntent::from_query(&query_lower);
    if intent.temporal || intent.preference || intent.update {
        return true;
    }
    if contains_any(
        &query_lower,
        &[
            "what did i",
            "who did i",
            "where did i",
            "how long",
            "do you think",
            "should i",
            "did i mention",
            "i mentioned",
            "what was the",
            "who was",
        ],
    ) {
        return true;
    }
    looks_non_english(query)
}

/// Cheap heuristic to detect non-English queries. Triggers on French
/// accented characters, common French/Spanish/German function words,
/// and CJK ranges. Designed to be conservative: false positives just
/// add latency, but missing a non-English query loses the +6pp R@5
/// the cross encoder buys us on the FR bench.
fn looks_non_english(query: &str) -> bool {
    if query
        .chars()
        .any(|c| matches!(c, 'é' | 'è' | 'ê' | 'à' | 'â' | 'ç' | 'ô' | 'û' | 'ù' | 'î' | 'ï' | 'ü' | 'ö' | 'ä' | 'ñ' | 'É' | 'È' | 'Ê' | 'À'))
    {
        return true;
    }
    if query.chars().any(|c| {
        let cp = c as u32;
        // CJK Unified Ideographs, Hiragana, Katakana, Hangul.
        (0x3040..=0x30FF).contains(&cp)
            || (0x4E00..=0x9FFF).contains(&cp)
            || (0xAC00..=0xD7AF).contains(&cp)
    }) {
        return true;
    }
    let lower = query.to_ascii_lowercase();
    let padded = format!(" {} ", lower);
    // Strong French markers: articles, prepositions, common verbs and
    // question words that essentially never appear in English. The
    // false-positive cost is just extra latency on a misclassified
    // query; the false-negative cost is a -6pp R@5 hit on the FR
    // bench, so we err on the side of recall.
    let french_markers: &[&str] = &[
        " un ", " une ", " des ", " les ", " du ", " au ", " aux ", " et ", " ou ",
        " avec ", " sans ", " pour ", " dans ", " entre ", " chez ", " sur ", " sous ",
        " vers ", " contre ", " selon ", " parmi ", " depuis ", " pendant ", " malgré ",
        " comment ", " pourquoi ", " quand ", " quel ", " quelle ", " quels ", " quelles ",
        " que ", " qui ", " quoi ", " où ", " ce ", " cette ", " ces ", " cet ",
        " mais ", " donc ", " car ", " parce ", " ainsi ",
        " est ", " sont ", " être ", " avoir ", " faire ", " aller ",
        " je ", " tu ", " nous ", " vous ", " ils ", " elles ", " on ",
        " mon ", " ton ", " son ", " ma ", " ta ", " sa ", " mes ", " tes ", " ses ",
        " notre ", " votre ", " leur ", " leurs ",
        " plus ", " moins ", " très ", " bien ", " trop ", " aussi ",
        "qu'", "n'", "d'", "l'", "j'", "s'", "c'", "m'", "t'",
    ];
    if french_markers.iter().any(|m| padded.contains(m)) {
        return true;
    }
    let other_romance_markers: &[&str] = &[
        " hola ", " gracias ", " porque ", " usted ", " también ", " pero ", " muy ",
        " danke ", " bitte ", " nicht ", " sehr ", " auch ", " ist ", " mit ", " der ",
        " die ", " das ", " und ", " oder ", " aber ",
    ];
    other_romance_markers.iter().any(|m| padded.contains(m))
}

/// Pool of cross-encoder model instances. Each instance owns its own
/// ONNX session (the int8 graph is memory-mapped, 268 MB on disk),
/// so the default pool size is intentionally small (1). Throughput-bound
/// workloads can opt in to 2 via `MEMORYPILOT_RERANK_POOL_SIZE=2`.
/// Sessions are built on first use and released after
/// `MEMORYPILOT_MODEL_IDLE_SECS` idle (see `crate::pool`).
static RERANK_POOL: OnceLock<crate::pool::IdlePool<CrossRerankerState>> = OnceLock::new();

fn rerank_pool() -> &'static crate::pool::IdlePool<CrossRerankerState> {
    let pool = RERANK_POOL.get_or_init(|| {
        let pool_size = std::env::var("MEMORYPILOT_RERANK_POOL_SIZE")
            .ok()
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(1)
            .clamp(1, 4);
        crate::pool::IdlePool::new("reranker", pool_size, init_cross_reranker)
    });
    static EVICTOR: OnceLock<()> = OnceLock::new();
    EVICTOR.get_or_init(|| pool.spawn_evictor());
    pool
}

struct PooledReranker {
    inner: crate::pool::PoolGuard<CrossRerankerState>,
}

impl PooledReranker {
    fn with_model<R>(&mut self, f: impl FnOnce(&mut Reranker) -> R) -> Option<R> {
        let state = self.inner.get();
        if matches!(state, CrossRerankerState::Unavailable(_, tried) if tried.elapsed() >= UNAVAILABLE_RETRY) {
            *state = init_cross_reranker();
        }
        match state {
            CrossRerankerState::Ready(model) => Some(f(model)),
            CrossRerankerState::Unavailable(error, _) => {
                eprintln!("[reranker] cross-encoder unavailable: {}", error);
                None
            }
        }
    }
}

fn acquire_pooled_reranker() -> Option<PooledReranker> {
    Some(PooledReranker {
        inner: rerank_pool().acquire(),
    })
}

/// Pre-load every cross-encoder model in the pool and run a single
/// throwaway query against a tiny document so the first real call
/// from a benchmark or HTTP handler does not pay the ONNX hydration
/// cost. Safe to call multiple times.
pub fn warmup_cross_reranker() {
    let pool = rerank_pool();
    let mut warmed: Vec<PooledReranker> = Vec::with_capacity(pool.capacity());
    for _ in 0..pool.capacity() {
        let Some(mut handle) = acquire_pooled_reranker() else {
            break;
        };
        let _ = handle.with_model(|model| model.scores("warmup", &["warmup".to_string()]));
        warmed.push(handle);
    }
    drop(warmed);
}

/// The cross-encoder: Horizon Labs' `multilingual-reranker-small` (141M
/// params, 47 languages, Apache-2.0, fine-tuned from mmBERT-small) as the
/// int8 export of its repository at revision `23139fec`: 268 MB on disk,
/// memory-mapped. The files are mirrored unmodified, with their licence
/// and notice, in the `model-horizon-small-v1` release of this repository.
pub(crate) const HORIZON_SMALL_INT8: OrtRerankerSpec = OrtRerankerSpec {
    label: "multilingual-reranker-small int8",
    mirror_tag: "model-horizon-small-v1",
    graph: crate::model_mirror::MirroredFile {
        name: "model_quantized.onnx",
        bytes: 268_407_694,
        sha256: "f913154682468bfe92d6a7e02ed4e994e548c112fddc74452b573b17c949046e",
        upstream: Some("https://huggingface.co/Horizon-Labs/multilingual-reranker-small/resolve/23139fec6f1f448cdf89a5ac2d2c6bf5e8c7b398/onnx/model_quantized.onnx"),
    },
    tokenizer: crate::model_mirror::MirroredFile {
        name: "tokenizer.json",
        bytes: 34_363_439,
        sha256: "7925f638b5444897efe3b4608eed56c1652f0ed39c2662c8302de1bc264c6088",
        upstream: Some("https://huggingface.co/Horizon-Labs/multilingual-reranker-small/resolve/23139fec6f1f448cdf89a5ac2d2c6bf5e8c7b398/tokenizer.json"),
    },
};

enum RerankerChoice {
    Ort(OrtRerankerSpec),
}

/// Overlap a cold model load with retrieval for a likely cross-encoder query.
/// Never fetch weights, issue inference or consume a second slot speculatively.
pub(crate) fn prepare_local_reranker(query: &str) {
    #[cfg(test)]
    if crate::embedding::outage::is_on() {
        return;
    }
    if RERANK_POOL.get().is_some_and(|pool| pool.loaded() != 0)
        || BUDGET_SCOPE.with(|budget| budget.get().is_some())
        || !should_run_cross_encoder(query)
    {
        return;
    }
    let RerankerChoice::Ort(spec) = cross_reranker_model();
    let dir = crate::embedding::fastembed_cache_dir().join("memorypilot-mirror").join(spec.mirror_tag);
    let source = dir.join(spec.graph.name);
    let tokenizer = dir.join(spec.tokenizer.name);
    if !crate::model_mirror::is_in_place(&source, &spec.graph)
        || !crate::model_mirror::is_in_place(&tokenizer, &spec.tokenizer)
    {
        return;
    }
    rerank_pool().prepare_if_empty(move || {
        OrtReranker::from_files(spec, &source, &tokenizer)
            .map(|model| CrossRerankerState::Ready(Reranker::Ort(Box::new(model))))
    });
}

fn init_cross_reranker() -> CrossRerankerState {
    let result = match cross_reranker_model() {
        RerankerChoice::Ort(spec) => OrtReranker::load(spec)
            .map(|model| Reranker::Ort(Box::new(model)))
            .map_err(|error| format!("{} init: {}{}", spec.label, error, discard_corrupt_files(spec))),
    };
    match result {
        Ok(model) => CrossRerankerState::Ready(model),
        Err(error) => CrossRerankerState::Unavailable(error, std::time::Instant::now()),
    }
}

/// After a failed load: a cached file whose print no longer matches is
/// removed, with the copy converted from it, so that the next attempt
/// fetches it again. Returns what to add to the error message.
fn discard_corrupt_files(spec: OrtRerankerSpec) -> String {
    let mut notes = String::new();
    for file in [&spec.graph, &spec.tokenizer] {
        match crate::model_mirror::remove_if_corrupt(spec.mirror_tag, file) {
            Ok(true) => notes.push_str(&format!("; cached {} was corrupt and is removed, it will be fetched again", file.name)),
            Ok(false) => {}
            Err(error) => notes.push_str(&format!("; cached {} could not be checked: {}", file.name, error)),
        }
    }
    if !notes.is_empty() {
        if let Err(error) = crate::onnx_external::remove_externalized(spec.mirror_tag) {
            notes.push_str(&format!("; {}", error));
        }
    }
    notes
}

/// Threads of one rerank: half the cores, between 2 and 8. Memories are
/// often long (pairs of up to 512 tokens), and the rerank is most of a
/// memory search. Measured on an M2 Max (8 fast cores of 12) over a real
/// store, model loaded: 2.1 s with 2 threads, 1.3 to 1.8 s with 4, 1.0 s
/// with 6, 0.9 to 1.1 s with 8, same ranking and same memory with each.
/// A machine of 8 cores or fewer keeps what it had (2 to 4 threads). The
/// pool holds one model by default, so reranks queue instead of adding up;
/// `MEMORYPILOT_RERANK_POOL_SIZE` multiplies this figure.
/// `MEMORYPILOT_RERANK_THREADS` overrides.
fn rerank_intra_threads() -> usize {
    let available = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2);
    std::env::var("MEMORYPILOT_RERANK_THREADS")
        .ok()
        .and_then(|raw| raw.parse::<usize>().ok())
        .unwrap_or_else(|| default_rerank_threads(available))
        .clamp(1, available.max(1))
}

fn default_rerank_threads(available: usize) -> usize {
    (available / 2).clamp(2, 8)
}

fn cross_reranker_model() -> RerankerChoice {
    let requested = std::env::var("MEMORYPILOT_RERANKER_MODEL").unwrap_or_default();
    if !names_the_reranker(&requested) {
        eprintln!(
            "[MemoryPilot] MEMORYPILOT_RERANKER_MODEL={} is no longer supported: only multilingual-reranker-small is.",
            requested.trim()
        );
    }
    RerankerChoice::Ort(HORIZON_SMALL_INT8)
}

/// True for an empty `MEMORYPILOT_RERANKER_MODEL` or one that names the
/// only cross-encoder.
fn names_the_reranker(requested: &str) -> bool {
    matches!(
        requested.trim().to_ascii_lowercase().as_str(),
        "" | "horizon-small" | "multilingual-reranker-small" | "horizon-labs/multilingual-reranker-small"
    )
}

fn truncate_document(content: &str) -> String {
    const MAX_CHARS: usize = 1400;
    if content.len() <= MAX_CHARS {
        return content.to_string();
    }
    let boundary = content
        .char_indices()
        .take_while(|(index, _)| *index <= MAX_CHARS)
        .map(|(index, _)| index)
        .last()
        .unwrap_or(MAX_CHARS);
    content[..boundary].to_string()
}

#[derive(Debug, Default)]
struct LocalIntent {
    preference: bool,
    temporal: bool,
    user_turn: bool,
    assistant_turn: bool,
    update: bool,
}

impl LocalIntent {
    fn from_query(query_lower: &str) -> Self {
        Self {
            preference: contains_any(
                query_lower,
                &[
                    "prefer",
                    "preference",
                    "favorite",
                    "favourite",
                    "like",
                    "préf",
                    "aime",
                    "favori",
                ],
            ),
            temporal: contains_any(
                query_lower,
                &[
                    "when", "before", "after", "last", "recent", "ago", "week", "month", "avant",
                    "après", "dernier", "semaine", "mois",
                ],
            ),
            user_turn: contains_any(query_lower, &["i said", "i told", "user", "j'ai dit"]),
            assistant_turn: contains_any(
                query_lower,
                &[
                    "you said",
                    "assistant",
                    "claude",
                    "cursor",
                    "chatgpt",
                    "tu as dit",
                ],
            ),
            update: contains_any(
                query_lower,
                &[
                    "changed",
                    "updated",
                    "actually",
                    "instead",
                    "switch",
                    "correction",
                    "modifié",
                    "en fait",
                    "plutôt",
                ],
            ),
        }
    }
}

fn significant_tokens(text: &str) -> Vec<String> {
    text.split(|character: char| !character.is_alphanumeric())
        .filter(|token| token.len() >= 4)
        .filter(|token| !STOPWORDS.contains(token))
        .map(ToOwned::to_owned)
        .collect()
}

fn entity_values(text: &str, project: Option<&str>) -> HashSet<String> {
    crate::graph::extract_entities(text, project)
        .into_iter()
        .filter(crate::graph::is_reliable_link_entity)
        .map(|entity| entity.value.to_ascii_lowercase())
        .collect()
}

fn preference_signal(kind: &str, content_lower: &str) -> bool {
    kind == "preference"
        || contains_any(
            content_lower,
            &[
                "prefer",
                "favorite",
                "favourite",
                "like",
                "would rather",
                "i usually",
                "i often",
                "i enjoy",
                "i love",
                "i tend",
                "i think",
                "i recently",
                "i've been",
                "my ",
                "préf",
                "aime",
                "favori",
            ],
        )
}

fn temporal_signal(memory_id: &str, content_lower: &str) -> bool {
    memory_id.contains("__t")
        || contains_any(
            content_lower,
            &[
                "today",
                "yesterday",
                "last ",
                "ago",
                "week",
                "month",
                "maintenant",
                "hier",
                "semaine",
            ],
        )
}

fn update_signal(content_lower: &str) -> bool {
    contains_any(
        content_lower,
        &[
            "changed",
            "updated",
            "actually",
            "instead",
            "switched",
            "correction",
            "modifié",
            "désormais",
            "en fait",
        ],
    )
}

fn contains_any(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| text.contains(needle))
}

const STOPWORDS: &[&str] = &[
    "what", "when", "where", "which", "with", "that", "this", "then", "than", "have", "about",
    "your", "pour", "dans", "avec", "quoi", "quel", "quelle", "est-ce",
];

#[cfg(test)]
mod tests {
    #[test]
    fn rerank_threads_follow_the_machine_between_two_and_eight() {
        // Up to 8 cores as before; a larger machine gives the rerank half of them.
        for (cores, threads) in [(1, 2), (2, 2), (4, 2), (6, 3), (8, 4), (10, 5), (12, 6), (16, 8), (32, 8)] {
            assert_eq!(super::default_rerank_threads(cores), threads, "{cores} cores");
        }
    }

    use super::*;
    use crate::db::Memory;

    fn rss_mb() -> f64 {
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &std::process::id().to_string()])
            .output()
            .expect("ps");
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<f64>()
            .unwrap_or(0.0)
            / 1024.0
    }

    /// Memory probe for the default cross-encoder: load + a realistic
    /// rerank of 12 snippets. Prints RSS deltas; asserts the model ranks
    /// the relevant snippet first. Run with `--nocapture` to read the
    /// numbers.
    #[test]
    fn reranker_scores_and_footprint() {
        let before = rss_mb();
        let mut model = OrtReranker::load(HORIZON_SMALL_INT8).expect("reranker load");
        let loaded = rss_mb();
        let query = "comment publier un post Instagram depuis Sociomator";
        let mut docs: Vec<String> = (0..11)
            .map(|i| format!("Mémoire {} : configuration WAL SQLite et pool de lecture pour la concurrence.", i))
            .collect();
        docs.push("Publier une publication Instagram depuis l'app Sociomator : onglet Planifier, bouton Publier.".to_string());
        let mut scores = Vec::new();
        for _ in 0..5 {
            scores = model.scores(query, &docs).expect("scores");
        }
        let after = rss_mb();
        // Worst case the search path produces: 12 snippets at the
        // 1400-char truncation limit (~400 tokens each).
        let long_docs: Vec<String> = (0..12)
            .map(|i| format!("Mémoire {} : ", i) + &"configuration WAL SQLite, pool de lecture, index ANN usearch et migration du modèle d'embedding. ".repeat(14))
            .collect();
        let started = std::time::Instant::now();
        for _ in 0..3 {
            model.scores(query, &long_docs).expect("long scores");
        }
        let long_ms = started.elapsed().as_millis() / 3;
        let after_long = rss_mb();
        eprintln!(
            "[reranker probe] load +{:.0} MB, after 5 short reranks +{:.0} MB, after 3 long reranks +{:.0} MB ({} ms each, total {:.0} MB)",
            loaded - before,
            after - before,
            after_long - before,
            long_ms,
            after_long
        );
        let best = scores
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap())
            .map(|(i, _)| i)
            .unwrap();
        assert_eq!(best, 11, "relevant snippet must rank first: {:?}", scores);
    }

    #[test]
    fn the_rerank_budget_reads_its_setting() {
        let millis = std::time::Duration::from_millis;
        assert_eq!(rerank_budget(None, None), Some(millis(DEFAULT_RERANK_BUDGET_MS)));
        assert_eq!(rerank_budget(Some(" 250 "), None), Some(millis(250)));
        assert_eq!(rerank_budget(Some("0"), None), None);
        assert_eq!(rerank_budget(Some("soon"), None), Some(millis(DEFAULT_RERANK_BUDGET_MS)));
        // A caller that cannot wait gives its own, and the shorter one holds.
        assert_eq!(rerank_budget(None, Some(millis(1500))), Some(millis(1500)));
        assert_eq!(rerank_budget(Some("250"), Some(millis(1500))), Some(millis(250)));
        assert_eq!(rerank_budget(Some("0"), Some(millis(1500))), Some(millis(1500)));
        assert_eq!(with_rerank_budget(millis(1500), || BUDGET_SCOPE.with(|c| c.get())), Some(millis(1500)));
        assert_eq!(BUDGET_SCOPE.with(|c| c.get()), None);
    }

    /// Needs the model files (network on first run).
    #[test]
    fn a_spent_budget_narrows_the_rerank_to_the_first_candidates() {
        let mut model = OrtReranker::load(HORIZON_SMALL_INT8).expect("reranker load");
        let query = "quelle base de données utilise le projet";
        let documents: Vec<String> = (0..DEFAULT_RERANK_WIDTH + 6)
            .map(|index| format!("Mémoire {} : le projet stocke ses données dans une base PostgreSQL.", index))
            .collect();
        let all = model.scores(query, &documents).expect("scores");

        let far = std::time::Instant::now() + std::time::Duration::from_secs(600);
        let within = model.scores_within(query, &documents, Some(far)).expect("within budget");
        assert_eq!(within.len(), documents.len());
        for &(index, score) in &within {
            assert!((all[index] - score).abs() < 0.05, "same scores whatever the packing: {} vs {}", all[index], score);
        }

        // The deadline is checked before each pack: one already passed stops
        // before any candidate is scored, which is an error.
        let passed = std::time::Instant::now();
        assert!(model.scores_within(query, &documents, Some(passed)).is_err());
    }

    /// A budget spent while the first candidates were being scored threw
    /// their scores away: the search waited for the budget and came back
    /// in its first order. Needs the model files (network on first run).
    #[test]
    fn a_budget_spent_midway_keeps_the_candidates_already_scored() {
        let mut model = OrtReranker::load(HORIZON_SMALL_INT8).expect("reranker load");
        let query = "quelle base de données utilise le projet";
        let filler = "Le service de facturation relit chaque ligne avant de l'écrire dans le journal comptable. ".repeat(12);
        let documents: Vec<String> = (0..DEFAULT_RERANK_WIDTH)
            .map(|index| format!("Mémoire {} : le projet stocke ses données dans une base PostgreSQL. {}", index, filler))
            .collect();
        let all = model.scores(query, &documents).expect("scores");

        let mut packs_started = 0;
        let mut after_two_packs = || {
            packs_started += 1;
            packs_started > 2
        };
        let kept = model.scores_until(query, &documents, &mut after_two_packs).expect("the scored candidates");
        assert!(!kept.is_empty() && kept.len() < documents.len(), "{} of {} scored", kept.len(), documents.len());
        assert_eq!(kept[0].0, 0, "the pack of the best ranked candidate runs first");
        for &(index, score) in &kept {
            assert!((all[index] - score).abs() < 0.05, "{} vs {}", all[index], score);
        }
    }

    #[test]
    fn only_the_shipped_reranker_is_a_known_name() {
        assert!(names_the_reranker(""));
        assert!(names_the_reranker(" Horizon-Small "));
        assert!(names_the_reranker("Horizon-Labs/multilingual-reranker-small"));
        assert!(!names_the_reranker("jina-v2"));
        assert!(!names_the_reranker("mmarco"));
    }

    /// A relevant document in another language than the query still comes
    /// first. Needs the model files (network on first run).
    #[test]
    fn reranker_ranks_the_relevant_document_first_across_languages() {
        let mut model = OrtReranker::load(HORIZON_SMALL_INT8).expect("reranker load");
        let documents = vec![
            "L'équipe est partie en randonnée en montagne le week-end dernier.".to_string(),
            "Le projet stocke ses données dans une base PostgreSQL.".to_string(),
            "Le déjeuner est servi à midi à la cafétéria.".to_string(),
        ];
        for query in ["which database does the project use", "quelle base de données utilise le projet"] {
            let scores = model.scores(query, &documents).expect("scores");
            assert!(scores[1] > scores[0] && scores[1] > scores[2], "{}: {:?}", query, scores);
        }
    }

    #[test]
    fn rerank_width_follows_the_setting_unless_wide() {
        assert_eq!(rerank_width(None, false), 12);
        assert_eq!(rerank_width(Some("24"), false), 24);
        assert_eq!(rerank_width(Some("500"), false), 64);
        assert_eq!(rerank_width(Some("0"), false), 2);
        assert_eq!(rerank_width(Some("abc"), false), 12);
        assert_eq!(rerank_width(Some("8"), true), 64);
        assert!(!WIDE_SCOPE.with(|c| c.get()));
        with_wide_rerank(|| {
            assert!(WIDE_SCOPE.with(|c| c.get()) && forced_scope());
        });
        assert!(!WIDE_SCOPE.with(|c| c.get()) && !forced_scope());
    }

    #[test]
    fn a_search_run_without_the_cross_encoder_skips_it_even_when_forced() {
        let hard = "où est rangée la clé de signature ?";
        assert!(should_run_cross_encoder(hard));
        without_cross_rerank(|| {
            assert!(!should_run_cross_encoder(hard));
            with_forced_rerank(|| assert!(!should_run_cross_encoder(hard)));
        });
        assert!(should_run_cross_encoder(hard));
    }

    #[test]
    fn confidence_gate_skips_when_top_is_clear() {
        let results = vec![
            result("1", "doc one", 1.00),
            result("2", "doc two", 0.85),
            result("3", "doc three", 0.60),
        ];
        // gap = 0.40, top = 1.0, ratio = 0.40 >= 0.25 → confident
        assert!(is_confident_top(&results));
    }

    #[test]
    fn a_doubtful_top_hit_is_read_whatever_the_shortcut() {
        let clear = vec![
            result("1", "doc one", 1.00),
            result("2", "doc two", 0.85),
            result("3", "doc three", 0.60),
        ];
        let hard = "où est rangée la clé de signature ?";
        let easy = "signing key location";
        assert_eq!(skip_state(hard, &clear, || false), Some(RerankState::ClearTop));
        assert_eq!(skip_state(easy, &clear, || false), Some(RerankState::EasyQuery));
        assert_eq!(skip_state(hard, &clear[..1], || false), Some(RerankState::TooFew));
        for (query, hits) in [(hard, &clear[..]), (easy, &clear[..]), (hard, &clear[..1])] {
            assert_eq!(skip_state(query, hits, || true), None);
        }
        assert_eq!(skip_state(hard, &[], || true), Some(RerankState::TooFew));
        without_cross_rerank(|| {
            assert_eq!(skip_state(hard, &clear, || true), Some(RerankState::Disabled));
        });
    }

    #[test]
    fn confidence_gate_runs_when_top_is_close() {
        let results = vec![
            result("1", "doc one", 1.00),
            result("2", "doc two", 0.96),
            result("3", "doc three", 0.92),
        ];
        // gap = 0.08, ratio = 0.08 < 0.25 → not confident
        assert!(!is_confident_top(&results));
    }

    #[test]
    fn confidence_gate_runs_on_short_list() {
        let results = vec![
            result("1", "doc one", 1.00),
            result("2", "doc two", 0.10),
        ];
        assert!(!is_confident_top(&results));
    }

    #[test]
    fn local_rerank_boosts_exact_relevance() {
        let mut results = vec![
            result("1", "user: unrelated cooking note", 1.0),
            result("2", "user: I prefer dark mode dashboards", 0.96),
        ];
        rerank_local("prefer dark mode", &mut results);
        assert_eq!(results[0].memory.id, "2");
    }

    #[test]
    fn french_query_marked_hard() {
        assert!(looks_non_english("comment pondérer les colonnes BM25"));
        assert!(looks_non_english("où trouver le fichier"));
        assert!(looks_non_english("démarrage non bloquant avec warm-up"));
        // No accents, but unmistakably French via articles/prepositions.
        assert!(looks_non_english(
            "ajouter un secret sur Cloudflare Pages en ligne de commande"
        ));
        assert!(looks_non_english(
            "convention de nommage des outils MCP"
        ));
        assert!(looks_non_english("strategie de fusion des doublons"));
    }

    #[test]
    fn english_query_not_marked_hard_by_language() {
        assert!(!looks_non_english("what is the configuration value"));
        assert!(!looks_non_english("how to configure BM25 weights"));
    }

    #[test]
    fn cjk_query_marked_hard() {
        assert!(looks_non_english("中文 query"));
        assert!(looks_non_english("こんにちは world"));
    }

    #[test]
    fn romance_marker_detection() {
        assert!(looks_non_english("hola que tal"));
        assert!(looks_non_english("danke schön"));
    }

    #[test]
    fn cross_weight_default_and_bounds() {
        assert_eq!(cross_weight_from(None), 1.0);
        assert_eq!(cross_weight_from(None), DEFAULT_CROSS_WEIGHT);
        assert_eq!(cross_weight_from(Some("")), DEFAULT_CROSS_WEIGHT);
        assert_eq!(cross_weight_from(Some("abc")), DEFAULT_CROSS_WEIGHT);
        assert_eq!(cross_weight_from(Some("NaN")), DEFAULT_CROSS_WEIGHT);
        assert_eq!(cross_weight_from(Some("inf")), DEFAULT_CROSS_WEIGHT);
        assert_eq!(cross_weight_from(Some(" 0.6 ")), 0.6);
        assert_eq!(cross_weight_from(Some("0")), 0.0);
        assert_eq!(cross_weight_from(Some("1")), 1.0);
        assert_eq!(cross_weight_from(Some("-0.3")), 0.0);
        assert_eq!(cross_weight_from(Some("1.7")), 1.0);
    }

    fn result(id: &str, content: &str, score: f64) -> SearchResult {
        SearchResult {
            memory: Memory {
                id: id.to_string(),
                content: content.to_string(),
                kind: "note".to_string(),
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
}

#[test]
fn score_cache_is_ordered_content_bound_complete_and_bounded() {
    let key = ScoreCache::key("a", &["bc".into(), "d".into()]);
    assert_ne!(key, ScoreCache::key("ab", &["c".into(), "d".into()]));
    assert_ne!(key, ScoreCache::key("a", &["d".into(), "bc".into()]));
    assert_ne!(key, ScoreCache::key("a", &["bc".into(), "e".into()]));
    let mut cache = ScoreCache::default();
    cache.put(key, &[(0, 0.5)], 2);
    cache.put(key, &[(0, f32::NAN)], 1);
    assert!(cache.0.is_empty());
    for index in 0..65 {
        cache.put([index; 32], &[(0, 0.5)], 1);
    }
    assert_eq!(cache.0.len(), 64);
    assert_eq!(cache.0.back().unwrap().0, [1; 32]);
}
