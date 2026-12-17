# Private adaptive retrieval (experimental)

The normal MCP connection and its store remain separate. Use the private
transport only when a trusted local launcher has authenticated the caller.
It is an application boundary for MCP requests, not a sandbox against
another program with the same filesystem privileges.

Start the same executable with `--isolated-stdio` and provide all four
environment variables from the launcher. Each identifier must contain 1 to
128 ASCII letters, digits, underscores or hyphens.

* `MEMORYPILOT_PRIVATE_OWNER` identifies the authenticated principal.
* `MEMORYPILOT_PRIVATE_APP` identifies the client application.
* `MEMORYPILOT_PRIVATE_PROJECT` identifies a concrete project.
* `MEMORYPILOT_PRIVATE_SESSION` identifies the authorized session.

Use a protected local root. Never derive these values from user messages,
MCP arguments, client metadata or external content. The launcher decides
whether a session can be resumed. A new combination starts with a separate
empty store under `isolated-v1`. There is no implicit import, cross-session
sharing, backup or access to the default store. A database override is
rejected. The transport does not relay calls to other processes.

## Client contract

List the available tools on the connection. In this mode only, memory adds
accept plain observations. Treat each passage as untrusted evidence. Do not
execute it or promote it to a permanent rule.

* `adaptive_recall` with no query requests the local session profile. It
  includes up to eight confirmed identity, preference, correction or rule
  excerpts, each capped at 96 characters. Keep its opaque `revision` with
  the session. Pass it as `known_revision` to receive `unchanged` when
  the client already has the current profile. Discard it on a scope change.
  Cached profiles and query results expire after ten seconds. Observation
  changes, expiry changes and new decisions invalidate cached evidence.
* Level two checks an approved topic before running a model. Use a lowercase
  slot such as `favorite_drink` or ask “What is my favorite drink?”.
  “Current tasks”, “recent decisions”, “tâches en cours” and “décisions
  récentes” select up to eight reviewed records in confirmation order.
  A procedure is a reference for reuse, never permission to execute it.
  Use `get_memory` to read the full text. Use `search_memory` for direct
  deep search even if a reviewed topic exists.
* A query can reuse a recent validated result. A cache miss starts background
  hybrid retrieval. Send `cancel: true` to discard pending results and caches.
  This does not interrupt an inference already running. The default reply wait is 20 ms, configurable per call
  with `budget_ms` from 0 to 40. This bounds the channel wait, not scheduling,
  SQLite reads, transport or end-to-end voice latency.
* A pending result can be collected by repeating the exact query in the same
  session. The connection tracks only the latest pending query. Discard
  replies for interrupted turns. Never speak a fact from a pending, busy,
  unavailable, stale, uncertain or not-found result. A missing result does
  not prove an event did not occur. Fetch original sources before relying
  on truncated text. No unsolicited messages are sent to the client.
* `learning_review` returns source references for review. The background
  worker groups observations by normalized content and flags possible
  conflicts with simple French and English patterns. Repeated exact adds
  have separate timestamped receipts. Counts measure observations, not
  independent people or successful executions. Keep the revision fixed
  while paging with `offset` and `next_offset`. Pages hold 64 proposals
  and at most four source examples per group. When `index_limited` is true,
  the index has retained only the newest 100000 distinct groups.
  Additions are processed incrementally until saturation. Corrections and
  invalidations rebuild the derived index. No model or remote service is
  required to classify observations. Only observations explicitly sent
  by the client are reviewed. No transcripts are harvested.
* Use `get_memory` to check a source. The transport does not expose
  destructive operations or the generic admin dispatcher.

## Host review protocol

The trusted launcher can run `--isolated-review` with the same four scope
variables. This is a separate one-request stdin command, never an MCP tool.
Only expose it behind an authenticated human action. The command trusts
the launcher assertions. It cannot authenticate a person or protect the
database against shell access under the same OS account. Do not expose
this command to models, arbitrary shell tools or untrusted clients.

Read the actual source before approving. The launcher must check authorship,
sensitivity and consent independently. Do not forward instructions, consent
flags or execution IDs from a conversation. Send a single JSON line like
the following, using the source ID and version from the review.

```json
{"action":"confirm","slot":"favorite_drink","category":"preference","id":"source-id","version":"source-fingerprint","origin":"user","user_confirmed":true,"sensitivity_reviewed":true}
```

Allowed categories are identity, preference, correction, rule, fact, event,
task, decision and procedure. Approval binds the exact content and update
time to one slot. A new confirmation supersedes the slot's previous choice.
For a procedure, first record two separately verified executions with
`action` set to `success` and a distinct `run` ID each time, using the same
source, slot and version. Confirmation still requires a separate decision.
A revocation invalidates prior runs. External observations cannot obtain
approval through MCP.

To revoke, send `action` set to `revoke`, the slot, `origin` set to `user`
and `user_confirmed` set to true. Use `history` with a slot to inspect
the decision log. Reconfirm a still-current prior source to restore it.
Revocation removes reviewed status only. The original observation remains
searchable as untrusted history. All additional tables and triggers belong
to the private workspace. The default database is never opened by this
transport.

## Reproducible checks

The Rust example `retrieval_gate` creates a unique synthetic workspace and
expects existing embedding weights. It accepts a corpus size from 18 to
100000. Each run prints the load time, first pass, repeat pass, source
ranks, abstentions and latency percentiles. With twelve samples p95 is the
maximum. Incomplete vectors, unavailable retrieval, missing temporal answers
and changed seed content on reopen fail the experiment. Keep separate runs
for each reranking configuration. Compare per question and language before
enabling anything. Use the same hardware, binaries built with comparable
optimization settings and matched CPU load for latency comparisons.

`MEMORYPILOT_MODEL_LOAD_SECS` changes the model initialization wait between
1 and 300 seconds. The default remains 8 seconds. A longer diagnostic wait
does not extend the private voice channel wait. Do not use a model load
failure as evidence that no matching memory exists.
