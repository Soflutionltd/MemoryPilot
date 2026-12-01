# Benchmarks: what exists in this repository

## Local engine (SQLite)

- French: `scripts/bench-gate.sh` (recall@10, MRR).
- LongMemEval-S: `MemoryPilot --benchmark-longmemeval [PATH] [--limit N]` (`benchmark_longmemeval.rs`). It measures retrieval (R@5, R@10, NDCG, MRR) and, with the local extractive reader, an answer score.
- The raw results of the end-to-end question answering runs quoted in the README are in `benchmarks/results/`; the README says which model answered and which model judged.
- LoCoMo: no runner in this repository.

## Server (Postgres)

`scripts/bench-server.sh` (after `scripts/test-postgres.sh`):

- isolation: another tenant never sees the memories;
- expiry: an expired memory never comes back in a search;
- latency: 20 searches, under 250 ms on average, without the embedder.

The integration tests (`tests/postgres.rs`, `tests/api.rs`) cover the isolation between tenants and end users (API keys and OAuth tokens), and replay the French benchmark on Postgres.
