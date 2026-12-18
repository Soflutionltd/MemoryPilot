//! Same frozen documents, quantized vectors and question order as duel_sql.
use rust_recall_lab::VerifiedEngine;
use std::{fs, path::Path, time::Instant};
type Check = Result<(), Box<dyn std::error::Error>>;
include!("../duel/measure.rs");
fn main() -> Check {
    let start = Instant::now();
    let cwd = std::env::current_dir()?;
    if !cwd.starts_with("/private/tmp")
        || !cwd
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("mp-duel.")
    {
        return Err("Private trial only".into());
    }
    let questions = serde_json::from_slice(&fs::read("questions.json")?)?;
    let engine = VerifiedEngine::open(
        Path::new(&std::env::var("RECALL_JINA_DIR")?),
        Path::new(&std::env::var("RECALL_RANK_TOKENIZER")?),
        Path::new(&std::env::var("RECALL_RANK_WEIGHTS")?),
    )?;
    let source = fs::read_to_string("texts")?;
    let packed = fs::read("vectors")?;
    assert_eq!(source.lines().count(), 1_000_000);
    assert_eq!(packed.len(), 772_000_000);
    let index = engine.index_quantized(
        source
            .lines()
            .zip(
                packed
                    .as_chunks::<772>()
                    .0
                    .iter()
                    .map(|bytes| bytes.as_slice()),
            )
            .map(|(body, vector)| (body, Some(vector))),
    )?;
    for (id, row) in packed
        .as_chunks::<772>()
        .0
        .iter()
        .map(|bytes| bytes.as_slice())
        .enumerate()
    {
        if index.quantized_row(id) != Some(row) {
            return Err("Native row mismatch".into());
        }
    }
    drop(source);
    drop(packed);
    run(start, questions, |question| {
        let reply = engine.search_index(&index, question)?;
        Ok((
            reply.positions.into_iter().map(|pos| pos + 1).collect(),
            reply.passage.is_none(),
        ))
    })
}
