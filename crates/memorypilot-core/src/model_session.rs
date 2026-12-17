//! Shared startup for the local encoder and cross-encoder.
use ort::session::{builder::GraphOptimizationLevel, Session};
use std::path::Path;

/// Parse the vocabulary while ONNX maps the weights. Join on both success
/// and failure so model repair never races a reader of the same files.
pub(crate) fn load<T: Send>(
    graph: &Path,
    threads: usize,
    tokenizer: impl Fn() -> Result<T, String> + Sync,
) -> Result<(Session, T), String> {
    std::thread::scope(|scope| {
        let reader = std::thread::Builder::new()
            .name("model-vocabulary".into())
            .spawn_scoped(scope, &tokenizer);
        let session = open_session(graph, threads);
        let vocabulary = match reader {
            Ok(worker) => worker.join().map_err(|_| "tokenizer loader panicked".to_string())?,
            Err(_) => tokenizer(),
        };
        Ok((session?, vocabulary?))
    })
}

fn open_session(graph: &Path, threads: usize) -> Result<Session, String> {
    Session::builder()
        .map_err(|error| format!("ort builder: {error}"))?
        .with_optimization_level(GraphOptimizationLevel::Level3)
        .map_err(|error| format!("ort optimization level: {error}"))?
        .with_intra_threads(threads)
        .map_err(|error| format!("ort intra threads: {error}"))?
        // Bound busy waiting on variable-length requests.
        .with_config_entry("session.intra_op.spin_duration_us", "1000")
        .map_err(|error| format!("ort spin duration: {error}"))?
        .with_config_entry("session.intra_op.spin_backoff_max", "8")
        .map_err(|error| format!("ort spin backoff: {error}"))?
        // Avoid a permanent buffer per input shape and a second copy of weights.
        .with_memory_pattern(false)
        .map_err(|error| format!("ort memory pattern: {error}"))?
        .with_config_entry("session.use_device_allocator_for_initializers", "1")
        .map_err(|error| format!("ort config entry: {error}"))?
        .commit_from_file(graph)
        .map_err(|error| format!("ort session load {}: {error}", graph.display()))
}
