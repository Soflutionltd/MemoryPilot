# Matched retrieval benchmark

Compare the SQLite core's unfiltered `search_at` and the experimental `VerifiedEngine::search_index`. These are retrieval entry points. Neither run includes an MCP transport, voice generation or a live user vault. The Rust example is built from the standalone lab crate and has no SQLite dependency.

## Reproduction on macOS

Use the repository's pinned dependencies, existing local model assets and the same optimization profile in both workspaces. Build `duel_sql` as a root example and `duel_native` and `duel_score` as examples in experiments/rust-recall. Build them with `--features local-encoder`. Set RECALL_RANK_WEIGHTS and RECALL_RANK_TOKENIZER to the verified local assets. The SQLite core also requires its model cache. Use an empty, private temporary directory with the prefix /private/tmp/mp-duel. and run all three executables there. MEMORYPILOT_HOME must point to a fresh home subdirectory in that directory.

1. Run `duel_sql freeze`. Record the SHA-256 digests of questions.json, gold.json and seeds.json before running either search. No query or label is passed to the document encoder.
2. Run `duel_sql corpus`. Record the digests of texts and vectors. The generator rejects duplicate texts and duplicate quantized directions. The 1,000 target documents and 1,000 same-entity distractors are encoded individually. The remaining 998,000 records combine three of 136 fragments with normalized 3:2:1 vector weights. This is a scale test with repeated vocabulary. It does not represent a million independently encoded conversations.
3. Run `duel_sql populate`. This creates an isolated database, writes the shared vectors and the stemmed FTS projection, then compares every stored ID, document and vector against the input.
4. Run `duel_native` with stdout redirected to rust.jsonl. It builds an in-memory index and checks every quantized row. Run `duel_sql prepare` to persist the approximate index. Recheck the input digests. Run `duel_sql search` with stdout redirected to sql.jsonl. Measure each process separately with macOS time -l. Avoid concurrent measurements. Each process reads the same ordered questions twice. Neither search process reads the answer key. Startup includes different work for resident and persistent indexes. Compare first-pass and repeated-query times separately. Do not equate process startup with an empty OS page cache.
5. Run `duel_score` to validate and score the two logs. Do not tune on this set and reuse it as unseen.

## Scoring

The 1,000 distinct questions are variations on 40 bilingual template rows. Each row generates 20 answerable and five unsupported questions. Each language contributes 400 answerable and 100 unsupported questions. A nonzero label identifies one expected document. Zero requires abstention. Precision counts correct non-abstained first results divided by all non-abstained results. Recall divides the same numerator by 800. Raw top-one and top-five matches ignore abstention. A correct document does not establish that the generated answer or cited span is correct. The second pass is for repeatability and latency, not another 1,000 independent examples.
