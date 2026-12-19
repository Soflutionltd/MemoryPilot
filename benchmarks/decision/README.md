# Decision sets

Synthetic stories that measure whether the engine answers, refuses or gets it
wrong, and why. No real memory, client or person appears in them.

| Set | Stories | Questions | Where | Use |
|---|---|---|---|---|
| `dev` | 30 | 180 | `dev.json` | Read failures, tune |
| `validation` | 30 | 180 | `validation.json` | Compare two versions, totals only |
| `secret` | 40 | 240 | outside the repository | Once per candidate release, totals only |

Half of the stories are French, half English. Every story has four notes, one
of them a near miss, and six questions: a paraphrase, bare keywords, a date, an
identifier, and two questions without an answer (one close to the story, one
far from it). Each set was written by a different author who saw neither the
engine nor the other sets, on different themes.

## Rules

1. Sets are split by story and by wording, never by question.
   `scripts/check_decision_sets.py` refuses shared names, shared texts and
   shared question shapes.
2. A question of `validation` or `secret` never explains a code change. The
   benchmark prints their totals only.
3. A question that moves into development leaves its set for good, and the set
   gets a new version.
4. The word rules of the Rust lab are frozen
   (`experiments/rust-recall/frozen-rules.txt`).
5. Target: less than 5 points of accuracy between `dev` and `secret`. With 30
   to 40 stories the intervals are wider than that: a smaller gap is
   compatible with the target, it does not prove it.

The secret set is kept private by its location and file mode, not by
cryptography. An agent that runs under the same account can open it. Its
SHA-256 below shows that it did not change, not that nobody read it.

    secret-v1.json  a7a8a88497724fddc08f3af38b468e9f1e55e2c71b51ae49275fe99c0943c137

## Run

    MemoryPilot --benchmark-decision benchmarks/decision/dev.json
    MemoryPilot --benchmark-decision benchmarks/decision/dev.json --verified

The first line runs the installed engine, the second the Rust evidence engine.
Both work on a temporary copy of the synthetic notes and never open a personal
database. Missing models are downloaded on the first run, as for any search. Only right answers and
right refusals count in `accuracy`. `refusal_reasons` crosses what the ranking
had found with the rule that refused. The 95 % interval resamples whole
stories.

## Reference, 2026-12-19

Installed engine, rerank time budget off so that the load of the machine
changes no decision. "Before" is 56b8e71, "after" consults the cross-encoder
before it abstains on a weak cosine.

| Set | Accuracy before | after | Right answers before | after | Wrong refusals before | after | Unjustified before | after |
|---|---|---|---|---|---|---|---|---|
| dev | 65.0 | 68.3 | 88 / 120 | 95 | 15 | 8 | 31 / 60 | 32 |
| validation | 64.4 | 70.6 | 87 / 120 | 100 | 22 | 8 | 31 / 60 | 33 |
| secret | 59.6 | 67.1 | 106 / 160 | 126 | 36 | 13 | 43 / 80 | 45 |

The secret set ran twice on the corrected engine, before and after a review that
changed the code. Both runs gave the same totals.

The cross-encoder now reads 124 searches out of 180 on `dev` instead of 109.
The weak point left is `absent_near`: the engine answers almost every question
that is close to a story but has no answer in it. No threshold of the
cross-encoder separates them (raising it from -2 to 0 on `dev` removes three
unjustified answers and one right one).
