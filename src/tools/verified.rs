//! Additional evidence only. The caller has already enforced all search filters.
use crate::db::{Database, RecallStore, SearchResult};
use memorypilot_core::{embedding, pool::IdlePool};
use rust_recall_lab::VerifiedEngine;
use serde_json::{json, Value};
use std::sync::{Once, OnceLock};

/// The encoder the searches already hold in memory, lent to the engine.
struct SearchEncoder;
impl rust_recall_lab::Encoder for SearchEncoder {
    fn query(&self, text: &str) -> Result<Vec<f32>, String> {
        embedding::embed_query(text)
    }
    fn document(&self, text: &str) -> Result<Vec<f32>, String> {
        embedding::embed_text(text)
    }
}

fn load() -> Result<VerifiedEngine, String> {
    let cache = embedding::fastembed_cache_dir();
    VerifiedEngine::open(
        Box::new(SearchEncoder),
        &cache.join("memorypilot-mirror/model-horizon-small-v1/tokenizer.json"),
        &cache.join("memorypilot-external/model-horizon-small-v1/model_quantized.onnx_data"),
    ).map_err(|error|format!("Verified local models unavailable: {error}"))
}

fn pool() -> &'static IdlePool<Option<VerifiedEngine>> {
    static POOL: OnceLock<IdlePool<Option<VerifiedEngine>>> = OnceLock::new();
    static START: Once = Once::new();
    let pool = POOL.get_or_init(|| IdlePool::new("rust-verified", 1, || None));
    START.call_once(|| pool.spawn_evictor());
    pool
}

fn eligible(results: &[SearchResult]) -> Vec<&SearchResult> {
    results
        .iter()
        .filter(|hit| {
            let memory = &hit.memory;
            memory.kind != "credential"
                && !crate::db::is_unverified(memory)
                && !memory.content.trim().is_empty()
                && memory.content.len() <= 65536
        })
        .take(10)
        .collect()
}

pub(super) fn check(db: &Database, query: &str, results: &[SearchResult]) -> Result<Value, String> {
    let selected = eligible(results);
    if selected.is_empty() {
        return Ok(json!({"status":"abstain","checked":0,"reason":"not_found"}));
    }
    let ids: Vec<_> = selected.iter().map(|hit| &hit.memory.id).collect();
    let vectors = if db.get_config("embedding_model").as_deref() == Some(embedding::model_label()) {
        db.memory_vectors(&ids)
    } else {
        Default::default()
    };
    let candidates: Vec<_> = selected
        .iter()
        .map(|hit| {
            (
                hit.memory.content.as_str(),
                vectors.get(&hit.memory.id).map(Vec::as_slice),
            )
        })
        .collect();
    let mut slot = pool().acquire();
    let engine = match slot.get() {
        Some(engine) => engine,
        empty => empty.insert(load()?),
    };
    let checked = candidates.len();
    let verdict = engine
        .verify_explained(query, &candidates)
        .map_err(|err| err.to_string())?;
    let Some(hit) = verdict.passage else {
        return Ok(json!({"status":"abstain","checked":checked,
            "reason":verdict.refusal.map(rust_recall_lab::Refusal::as_str)}));
    };
    let memory = &selected[hit.index].memory;
    Ok(
        json!({"status":"evidence","checked":checked,"memory_id":memory.id,
        "start_byte":hit.start,"end_byte":hit.end,"passage":&memory.content[hit.start..hit.end]}),
    )
}

/// The decision benchmark on the Rust evidence engine, over every note.
pub fn decisions(set: &crate::db::DecisionSet) -> Result<Value, String> {
    let engine = load()?;
    let notes: Vec<_> = set.notes().collect();
    let index = engine
        .index_quantized(notes.iter().map(|note| (note.text.as_str(), None)))
        .map_err(|error| error.to_string())?;
    crate::db::score_decisions(set, |query| {
        let found = engine.search_index(&index, query).map_err(|error| error.to_string())?;
        Ok(crate::db::Decision {
            ranked: found.positions.iter().map(|&position| notes[position].id.clone()).collect(),
            abstain: found.passage.is_none(),
            reason: found.refusal.map(|reason| reason.as_str().to_string()),
            signals: json!({ "rejected": found.rejected }),
        })
    })
}
