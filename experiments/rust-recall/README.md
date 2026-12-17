# Isolated retrieval lab

This independent Cargo workspace does not link to MemoryPilot, SQLite, ONNX Runtime or USearch. The Rust executable uses redb for documents, Tantivy for BM25 and signed 8-bit vectors. It combines lexical and vector ranks, rescores token coverage, checks for literal passages and handles explicit French and English month boundaries. It does not implement a production vault, access control, graph, retention policies, background consolidation or the production cross-encoder.

## Reproduce a local trial

Use an empty scratch directory per corpus. The control executable takes a mode and either 100000 or 1000000. Run the following modes in order in the same directory.

1. `fixture 100000` generates synthetic texts, query input and a separate expected-ID file using only Rust. There are 118 starting records and a deterministic combination of 15 actions and 15 topics in three positions. One-based document IDs match the input order. The larger workload adds ten literal passages from the tail. Two unanswerable questions have expected ID zero.
2. `build 100000` creates a new index. An existing directory is never overwritten. A readiness marker is written only after the index commit.
3. `native 100000` embeds both queries and documents with signed word and byte-trigram hashing. No model files are needed.
4. `trained 100000` learns a static query encoder from document vectors before reading any queries. Each term uses up to 256 training examples and full document frequency. Fitting is reported separately and is repeated on each invocation.

For an external vector control, use `teacher` instead of `fixture` in a fresh directory. Supply `teacher.bin` with 118 vectors for the seed texts in order. The 100 engineering anchors cycle through the 15 topics in the same order as the generator. Each synthetic record combines three corresponding anchor vectors with weights 3, 2 and 1 and normalizes the result. These are proxies, not individual neural evaluations. The native lane always encodes text itself. The trained lane uses the supplied document space. The optional `shared` lane additionally requires `query100000.bin` or `query1000000.bin`, one externally encoded vector per workload query in order. It excludes query encoding time, so report it separately. Vector format is one little-endian f32 scale followed by 768 signed bytes. No weights or user data are distributed.

## Measurement

Each process emits JSON lines with startup and training times followed by two ordered passes. Compare the first ID and the top five with the expected IDs outside the engine. A top-ranked match marked as abstained is not an answered question. Count abstentions on negative questions separately. Measure peak resident memory for a fresh search process outside index construction. Record the machine load and sample sizes. This small, exact-passage-heavy dataset is for scale and regression testing, not evidence of general semantic parity.

## Evidence and parallel scan

Native vectors store the scale and only nonzero (dimension, value) entries without rounding. Dense controls retain the original layout. On less sparse corpora, the sparse representation may be larger. The native search scans four disjoint vector ranges for large indexes and merges their local top 64 with deterministic ID tie-breaking. The original BM25 query remains separate from a lower-weight bilingual expansion. A small manually curated concept lexicon combines inflections and related terms. Ranking counts distinct concepts and checks explicit month boundaries. Literal matches still have to pass the confidence checks. Heuristics for missing quantities, times and identifiers are conservative, not proof that the returned text entails the answer. Numeric tokens are retained, so regenerate old lab fixtures and indexes in a fresh directory.

Run `cargo test --locked` in this workspace for a 100,000-document integration run or set `RECALL_MILLION=1` for one million. Use an optimized test profile as configured here. The test creates a fresh temporary corpus, appends the 40 cases in regression.json to the original workload and checks both passes. Only the test harness reads the expected answers. Those cases informed vocabulary and threshold development and are regression tests, not an independent estimate of generalization. No change to production retrieval is implied.
