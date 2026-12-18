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
    use std::io::{BufReader, Read, Seek};
    let mut vectors = fs::File::open("vectors")?;
    assert_eq!(vectors.metadata()?.len(), 772_000_000);
    assert_eq!(source.lines().count(), 1_000_000);
    let mut packed = vec![[0u8; 772]; 1_000_000];
    vectors.read_exact(packed.as_flattened_mut())?;
    let index = engine.index_owned_quantized(&source, packed)?;
    drop(source);
    vectors.rewind()?;
    let mut reader = BufReader::with_capacity(1024 * 1024, vectors);
    let mut row = [0; 772];
    for id in 0..1_000_000 {
        reader.read_exact(&mut row)?;
        if index.quantized_row(id) != Some(row.as_slice()) {
            return Err("Native row mismatch".into());
        }
    }
    drop(reader);
    let mut spans = Vec::with_capacity(2000);
    run(start, questions, |question| {
        let reply = engine.search_index(&index, question)?;
        spans.push(
            reply
                .passage
                .as_ref()
                .map(|hit| (hit.index + 1, hit.start, hit.end)),
        );
        Ok((
            reply.positions.into_iter().map(|pos| pos + 1).collect(),
            reply.passage.is_none(),
        ))
    })?;
    let output = fs::File::create_new("spans.json")?;
    serde_json::to_writer(output, &spans)?;
    Ok(())
}
