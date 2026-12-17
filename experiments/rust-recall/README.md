# Isolated retrieval lab

The standalone CLI remains independent of MemoryPilot, SQLite, ONNX Runtime and USearch. MemoryPilot also links the verified search implementation as a library for request-scoped evidence checks. The host supplies filtered documents and compatible vectors. The library uses an in-memory index and never opens the host database. The Rust executable uses redb for documents, Tantivy for BM25 and signed 8-bit vectors. It combines lexical and vector ranks, rescores token coverage, checks for literal passages and handles explicit French and English month boundaries. It does not implement a production vault, access control, graph, retention policies, background consolidation or the full production pipeline.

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

## Optional Rust neural lane

This experiment implements the single-sequence forward pass for Jina v5 nano retrieval (int8) directly in Rust, including byte BPE, 32-value quantization blocks, rotary attention, residual RMS normalization, gated feed-forward layers, EOS pooling and L2 normalization. It checks the SHA-256 digests of the tokenizer and external tensor file before interpreting fixed offsets. It does not interpret arbitrary ONNX graphs. No model is downloaded, bundled or enabled by default. The native lane still runs without weights. The operating system provides its standard system libraries.

The model is separately licensed. See the [model card](https://huggingface.co/jinaai/jina-embeddings-v5-text-nano-retrieval/tree/ac5d898c8d382b17167c33e5c8af644a3519b47d). The pinned weights carry a non-commercial restriction. A Rust implementation does not change it.

For a local test, use an empty disposable directory and optimized control executables from this workspace (including the scenarios example). Set RECALL_JINA_DIR to the local ac5d898c8d382b17167c33e5c8af644a3519b47d snapshot containing tokenizer.json and onnx/model_quantized.onnx_data. No personal database is needed.

1. Run `scenarios prepare` to write the 136 seed texts, 80 bilingual queries and expected IDs.
2. Run `rust-recall-lab documents` to encode the seed texts. Each document is prefixed with “Document: ” and each query with “Query: ”.
3. Run `scenarios generate` to expand the corpus deterministically. Only the seeds are encoded independently. Other entries reuse or combine topic vectors. Added names, dates and contextual details are present in text but absent from the topic vectors.
4. Run `rust-recall-lab neural-build 1000000` to build an isolated index. Use trusted synthetic inputs only. The header check detects mix-ups with other fixtures but cannot authenticate a user-supplied index.
5. Run `rust-recall-lab neural 1000000`. The timing includes neural encoding, four bounded streaming scans of disjoint ranges of the 772 MB matrix, lexical retrieval, ranking and abstention. Report startup separately. Each search reads the entire matrix, so results depend on the filesystem cache, disk and CPU. This is not a low-power design for continuous requests.

The first 60 questions are development cases. The final 20 were withheld for the initial evaluation and are now regression cases. A positive answer requires the expected ID in first position without abstention. Zero means the engine should abstain. Expected labels are never read by the search executable. This lab does not reproduce the production pipeline, graph, history, encryption or access controls. Never point it at a live store.

## Optional Rust pair scoring

Use the same isolated neural index and RECALL_JINA_DIR as above. Set
`RECALL_RANK_WEIGHTS` to the Horizon small v1 external `model_quantized.onnx_data`
file and `RECALL_RANK_TOKENIZER` to its `tokenizer.json`. Both files must match
the pinned lengths and SHA-256 digests in cross.rs. No download or inference
service is used. Weights are not distributed. Check the licenses of both
models separately before use.

Compare `rust-recall-lab ranked 1000000` with `rust-recall-lab neural 1000000`
in the same directory, sequentially. In fresh directories replace
`scenarios prepare` with `scenarios challenge` (24 development cases),
`scenarios revisions` (20 further development cases), or `scenarios unseen`
(20 initial blind evaluation cases, now regression examples).
Only the fixture generator reads the labels. Compare both passes separately
with the expected IDs and count abstentions as zero. Never serve a diagnostic
top ID when abstain is true.

The ranked mode expands the dense window to 512 candidates. It counts
shared four-word spans within the candidate pool and limits repetition in
the four pairs presented for scoring. Tied vector scores no longer imply
equivalent texts. Attribute checks are bilingual heuristics with limited
vocabularies. They cannot establish entailment or verify a generated answer.
Four pairs at most are evaluated in parallel by a fixed 22-layer encoder
with a 512-token pair limit. Long inputs may lose evidence. Logits are
not calibrated probabilities. The experiment also changes the candidate
pool, cache size, date checks and attribute checks, so differences cannot
be attributed to the cross-encoder alone.

Date checks cover a single explicit day or month with year in English,
French or ISO day form. Early and late mean days 1 to 10 and 21 to month
end respectively. Before and after exclude the boundary, since includes it.
This is event filtering, not reconstruction of a version history. Ambiguous
language, multiple events, missing attributes and paraphrases can still
cause false answers or abstentions. Repeated clauses in a synthetic benchmark can amplify the redundancy signal. Evaluate independently encoded
documents before drawing conclusions about real recall.

## Distinct-vector stress test

Use an empty local scratch directory and the two control executables described
above. Keep all generated inputs and indexes outside the checkout.

1. Run `scenarios suite` to prepare 168 regression cases, then
   `rust-recall-lab documents` to encode the 136 base documents.
2. Run `scenarios parts`. In each generated `part-*` directory run
   `rust-recall-lab documents` with the same absolute local model path.
   This encodes 2,776 fields including dates, speakers, labels and follow-ups.
3. Back in the scratch directory run `scenarios distinct` instead of
   `scenarios generate`. The two modes share the deterministic text generator.
   The distinct mode composes each document from the fields actually present
   in that text. It preserves the relative topic weights and adds the speaker
   (0.22), date (0.24), label (0.15) and follow-up (0.20) when present.
   Each sum is normalized and quantized to 768 signed bytes plus a scale.
   Generation fails on any repeated direction, checked with SHA-256 over
   the 768 bytes alone. No document IDs, random jitter or labels enter the
   vector. These are one million distinct vectors from reusable segments,
   not one million independent transformer passes over complete documents.
4. Run `rust-recall-lab neural-build 1000000` once. Run the neural and ranked
   lanes sequentially on that same index. For a direct comparison, use
   the ranked executable from commit 27944b9 on this index as well.
5. Run `scenarios combined` in a fresh scratch directory to combine the
   168 development cases with two subsequent evaluation rounds (40 cases
   from `holdout` and 24 from `sealed`). Use the same synthetic index.
   These questions were available before the final fixes. Treat this
   entire set as a regression suite.
6. Run `scenarios independent` in a fresh directory for the final 30
   questions, written separately and revealed after freezing retrieval.
   The topics and source passages are familiar. All cases are now public.
   Future blind evaluations must use new questions.

Compare abstention and the first returned ID separately. Report coverage,
correct refusals and false positives alongside precision. Report both passes,
startup and process peak resident memory. Never include these synthetic
measurements in production quality guarantees.

For the million-document workloads, build the separate `score` example.
In the workload directory, pipe the complete two-pass search log to its
standard input. It checks row order, completion and agreement between passes,
counts each question once for quality, and uses both passes for latency.
A run with no answers has undefined precision. Recheck one-based miss indices
against the workload. Keep answer keys out of the retrieval process.

## Passage evidence (experimental ranked lane)

Ranked retrieval now abstains when it cannot find support in the leading
document. Each accepted result carries a support kind and a half-open
UTF-8 byte range in that document. The top list is diagnostic even on
abstention. Never serve a refused candidate. This is a bilingual heuristic
filter, not a proof of entailment. Open questions can use two short
sentences for context. Incidental numbers, implicit roles, negations,
ambiguous names, relations and cross-language paraphrases remain difficult.

Use separate empty directories and the distinct-vector procedure above.

* Use `scenarios all` for the previous 262 questions with the original
  136 seeds. Use `scenarios distinct` as before.
* Use `scenarios fresh` to append 24 fictional documents and create
  48 paired questions. Encode all 160 notes with `documents`. Keep the
  same segment inputs and use `scenarios fresh-distinct` instead of
  `scenarios distinct`. The total stays at one million. Complete the
  neural build and run ranked searches as above.
* Run the separate `passages` example beside `score` on the same paired
  run log in the fresh directory. It checks both passes, the selected
  document and whether the returned byte range contains the reference
  excerpt. This stricter criterion can reject a valid paraphrase and
  does not measure generated answer quality.

These fixtures become regression cases once examined. Do not treat
repeat scores as independent evidence of generalization.

For the 24 additional questions, use `scenarios followup` in another empty
directory. Verify that its notes match the fresh workload, reuse that
synthetic index, then run the same ranked search, score and passages
checks. These questions reuse documents but ask about different facts.

Repeat that procedure with `scenarios reserved` for the final 24
questions, written after freezing the retrieval binary. Each set has
12 answerable questions and 12 missing facts. They test new questions
on known documents. Do not pool these results with the development set.

## Relations within a note

The ranked lane checks the direction of explicit actions, basic negation,
the requested value type, and co-occurrence of names and numbers within
coordinated clauses. Currency queries with a numeric constraint can exclude
a different transaction before reranking. For direct containment questions
the verifier follows explicit, unambiguous edges within the selected note,
keeping the supporting text. It rejects cycles and conflicting destinations.
This is a bounded bilingual heuristic. It does not join different users,
projects or documents, resolve arbitrary pronouns, or prove entailment.
Terms outside the supported grammar can still cause incorrect answers
and false refusals.

Reproduce each comparison in a separate empty directory with the local
models and segment inputs described above. Use the same index contents
for the baseline (5297d51) and the candidate. Keep reference answers out
of both retrieval processes.

* Run `scenarios known`, encode the 160 notes, then use
  `scenarios fresh-distinct` and the million-entry neural build for the
  358 previous questions in one workload. The earlier smaller indexes
  have a different background, so compare only paired runs.
* Run `scenarios relations`, encode the 152 notes, then use
  `scenarios relations-distinct` and the same neural build for 16 new
  documents and 32 paired questions. Pipe each ranked log into both
  `score` and `passages relations`. A document hit alone need not contain
  the required excerpt. These are regression fixtures after publication.
* The initial paired run exposed missing evidence across sentences.
  After changing the verifier, use a separate `scenarios relations-blind`
  directory with the identical relations index for 16 more independent
  questions on those same notes. Use `score` and `passages relations-blind`.
  Distinguish eight answerable cases from eight unsupported requests.
  This small check cannot certify general accuracy.
* Recheck citation scope after temporal and conditional changes using
  `scenarios relations-extra` and `passages relations-extra`. These 16
  additional questions use the same notes. Count a citation as a failure
  if its excerpt omits the condition or relationship needed to answer,
  even when the automatic substring check passes.

## Local neural evidence check

The experimental `verified` lane runs the same ranked search and then
checks supported attribute and location answers with the existing local
cross-encoder. It can only veto an accepted answer. It never promotes a
runner-up, changes the ranked list, or overrides a previous abstention.
Use the same explicit model paths as for `ranked`. No new weights, network
access or persisted model state are required.

The verifier scores the actual cited span, reusing the ranking logit only
for identical text. A strong match exits early. For weaker matches it
removes potential names and normalizes both texts, then tests a passage
containing only shared words and a query without its introductory focus.
Each extra pass runs only if needed. The numerical diagnostics under
`contrast` contain no text. Null fields mean the probe was unnecessary or
unavailable. The thresholds are exploratory, chosen using earlier cases.
These are relevance logits, not calibrated truth probabilities. Uppercase
detection can miss names, and a valid paraphrase can lose supporting cues.

For a new paired workload run `scenarios contrast` in an empty directory.
Encode the 156 notes with `documents`, reuse the distinct segment inputs,
then run `scenarios contrast-distinct` and `neural-build 1000000`. Run
`ranked 1000000` and `verified 1000000` separately. Feed each output to
`score` and `passages contrast`. Report precision, coverage and refusals
together. These fixtures become regression cases once examined.

### Optional extractive reader experiment

The lab-only `qa` mode uses the same candidate list as `verified`. It
replaces the final decision with span selection over the first three
documents. Each original rank in `qa_candidates` is zero-based, before
promotion. The contrast diagnostics refer to the prior ranking. The
reader compares start/end logits against the CLS null score, accepts a
positive margin with a lead above 0.5 over any runner-up, and promotes
the winning document. These fixed cutoffs are experimental. A winning
span can be factually wrong even in the right document.

The Rust CPU implementation uses unmodified weights and vocabulary by
[deepset, MiniLM uncased SQuAD2](https://huggingface.co/deepset/minilm-uncased-squad2/tree/934656cdda79824eabf503ed56e15c01ddbdbe3f)
under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/).
No model files are included or fetched. Point `RECALL_QA_DIR` at the
directory containing that revision's model.safetensors and vocab.txt.
Both files must match the pinned digests. The reader targets English.
French is exploratory. The basic WordPiece implementation handles the
fixture vocabulary and preserves UTF-8 byte offsets. It has no general
tokenizer parity guarantee. Inputs over 512 tokens fail explicitly.
Answers are limited to 30 tokens. This license only covers the reader.
The [Jina retrieval model](https://huggingface.co/jinaai/jina-embeddings-v5-text-nano-retrieval)
retains its separate noncommercial terms.

In a clean directory, use `scenarios reader`, the six segment inputs
described above, `documents`, `scenarios reader-distinct` and
`neural-build 1000000`. Run `verified 1000000` and `qa 1000000`
separately on that index with the same encoder and reranker. For each
JSONL log run both `score` (correct document) and `passages reader`
(literal reference included in the returned evidence). Each language
has eight positive and eight unanswerable questions. Repeated passes
measure timing and stability only. Treat this set as regression data
after the first evaluation.

## Parallel native MCP

The opt-in `native-store` feature builds a separate `memorypilot-native`
stdio binary. It does not read the installed MemoryPilot directory or use
SQLite. Do not register it as a production replacement. Use only synthetic
records. It has no production migration, project ACLs, vault, notes UI,
encrypted backups, graph, briefing or consolidation workers. Numeric IDs
are local to one directory. The store contains plaintext. Do not point
the launcher at private material.

Build from this workspace with `cargo build --locked --features native-store
--bin memorypilot-native`. Use the same three pinned model environment
variables as the verified trial. The native process expects an explicit
directory under a trusted, private parent. Run `init <new-directory>` once
and `serve <directory>` on every start. Never share a directory between
users or projects. The launcher owns the scope. It cannot be selected by
a tool call. All commands fail on an incomplete store. The process opens
one store exclusively and rejects conflicting revision numbers.

Each transaction records text, vectors, previous versions and archive
state in redb. The in-memory Tantivy index and a temporary, unlinked
vector file are derived on startup. Reserve 772 bytes of temporary disk
per record. Reopen after any uncertain write, then check the recorded
revision before retrying. No purge tool exists. Archive and restore
both create new revisions.

To reproduce the million-record comparison, prepare the contrast-distinct
fixture as above. Run the following in the fixture directory using a new
store path outside the installed application.

1. `memorypilot-native import-fixture ../synthetic-store`
2. `memorypilot-native audit-fixture ../synthetic-store` compares the
   persisted records and signed vector bytes with the input stream and
   checks unique SHA-256 values for text and vector directions.
3. `memorypilot-native benchmark ../synthetic-store` reopens the store,
   runs two passes through the e6c1eaa verified path and emits JSONL.
4. Evaluate the log with both `score` and `passages contrast`. Compare
   IDs, decisions, offsets and peak resident memory against the original
   `rust-recall-lab verified 1000000` run on the identical fixture.
   This measures retrieval on known examples, not application parity.
