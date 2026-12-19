//! Decision benchmark: does the engine answer, refuse, or get it wrong, and why.
//!
//! Runs a set of synthetic stories (see `benchmarks/decision/README.md`) on
//! a temporary database. Questions of one story share its notes and its
//! vocabulary, so they are not independent: intervals resample whole
//! stories. Only the development set may show its questions; validation and
//! secret sets answer with totals.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::{json, Value};

use super::{Database, MemoryScope, NewMemory};

#[derive(Deserialize)]
pub struct DecisionSet {
    pub set: String,
    pub stories: Vec<Story>,
}

#[derive(Deserialize)]
pub struct Story {
    pub id: String,
    pub lang: String,
    pub notes: Vec<Note>,
    pub questions: Vec<Question>,
}

#[derive(Deserialize)]
pub struct Note {
    pub id: String,
    pub text: String,
}

#[derive(Deserialize)]
pub struct Question {
    pub id: String,
    pub kind: String,
    pub query: String,
    /// Notes that answer the question alone; empty when none does.
    pub answers: Vec<String>,
}

impl DecisionSet {
    pub fn read(path: &str) -> Result<Self, String> {
        let raw = std::fs::read(path).map_err(|error| format!("{path}: {error}"))?;
        let set: Self = serde_json::from_slice(&raw).map_err(|error| format!("{path}: {error}"))?;
        set.check()?;
        Ok(set)
    }

    fn check(&self) -> Result<(), String> {
        let mut notes = BTreeSet::new();
        let mut questions = BTreeSet::new();
        for story in &self.stories {
            for note in &story.notes {
                if !notes.insert(&note.id) {
                    return Err(format!("note {} appears twice", note.id));
                }
            }
        }
        for question in self.stories.iter().flat_map(|story| &story.questions) {
            if !questions.insert(&question.id) {
                return Err(format!("question {} appears twice", question.id));
            }
            if question.answers.iter().any(|id| !notes.contains(id)) {
                return Err(format!("question {} expects an unknown note", question.id));
            }
        }
        if questions.is_empty() {
            return Err("the set holds no question".into());
        }
        Ok(())
    }

    pub fn notes(&self) -> impl Iterator<Item = &Note> {
        self.stories.iter().flat_map(|story| &story.notes)
    }
}

/// What an engine said of one question.
pub struct Decision {
    /// Note ids, best first.
    pub ranked: Vec<String>,
    pub abstain: bool,
    pub reason: Option<String>,
    /// Raw signals, shown for the development set only.
    pub signals: Value,
}

/// The decision against the expected notes. A refusal is split by what the
/// ranking had found, so a bad match, missing evidence and a wrong refusal
/// never share a count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Outcome {
    Correct,
    WrongNote,
    RefusedRightFirst,
    RefusedRankedLower,
    RefusedNotRetrieved,
    CorrectRefusal,
    UnjustifiedAnswer,
}

impl Outcome {
    fn of(expected: &[String], decision: &Decision) -> Self {
        let rank = decision.ranked.iter().position(|id| expected.contains(id));
        match (expected.is_empty(), decision.abstain, rank) {
            (true, true, _) => Self::CorrectRefusal,
            (true, false, _) => Self::UnjustifiedAnswer,
            (false, false, Some(0)) => Self::Correct,
            (false, false, _) => Self::WrongNote,
            (false, true, Some(0)) => Self::RefusedRightFirst,
            (false, true, Some(_)) => Self::RefusedRankedLower,
            (false, true, None) => Self::RefusedNotRetrieved,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Correct => "correct",
            Self::WrongNote => "wrong_note",
            Self::RefusedRightFirst => "refused_right_note_first",
            Self::RefusedRankedLower => "refused_right_note_lower",
            Self::RefusedNotRetrieved => "refused_not_retrieved",
            Self::CorrectRefusal => "correct_refusal",
            Self::UnjustifiedAnswer => "unjustified_answer",
        }
    }

    fn is_right(self) -> bool {
        matches!(self, Self::Correct | Self::CorrectRefusal)
    }

    fn is_answer(self) -> bool {
        matches!(self, Self::Correct | Self::WrongNote | Self::UnjustifiedAnswer)
    }
}

struct Scored<'a> {
    story: usize,
    kind: &'a str,
    lang: &'a str,
    outcome: Outcome,
    reason: Option<String>,
}

/// Replays every question through `search` and scores the decisions.
pub fn score_decisions(
    set: &DecisionSet,
    mut search: impl FnMut(&str) -> Result<Decision, String>,
) -> Result<Value, String> {
    if set.set != "dev" && crate::telemetry::is_enabled() {
        return Err("MEMORYPILOT_TELEMETRY writes the questions down: turn it off for this set".into());
    }
    let mut scored = Vec::new();
    let mut latencies = Vec::new();
    let mut details = Vec::new();
    for (index, story) in set.stories.iter().enumerate() {
        for question in &story.questions {
            let started = std::time::Instant::now();
            let decision = search(&question.query)?;
            let elapsed = started.elapsed().as_secs_f64() * 1000.0;
            if decision.abstain != decision.reason.is_some() {
                return Err("a refusal must carry a reason, and an answer none".into());
            }
            let outcome = Outcome::of(&question.answers, &decision);
            latencies.push(elapsed);
            if set.set == "dev" {
                details.push(json!({
                    "id": question.id, "kind": question.kind, "query": question.query,
                    "outcome": outcome.as_str(), "reason": decision.reason,
                    "first": decision.ranked.first(), "signals": decision.signals,
                    "ms": (elapsed * 10.0).round() / 10.0,
                }));
            }
            scored.push(Scored {
                story: index,
                kind: &question.kind,
                lang: &story.lang,
                outcome,
                reason: decision.reason,
            });
        }
    }
    let all: Vec<&Scored> = scored.iter().collect();
    let group = |key: fn(&Scored) -> String| {
        let mut groups: BTreeMap<String, Vec<&Scored>> = BTreeMap::new();
        for row in &scored {
            groups.entry(key(row)).or_default().push(row);
        }
        groups.into_iter().map(|(name, rows)| (name, totals(&rows))).collect::<BTreeMap<_, _>>()
    };
    let mut reasons: BTreeMap<&str, BTreeMap<&str, usize>> = BTreeMap::new();
    for row in &scored {
        if let Some(reason) = &row.reason {
            *reasons.entry(row.outcome.as_str()).or_default().entry(reason).or_default() += 1;
        }
    }
    latencies.sort_by(f64::total_cmp);
    let at = |share: f64| (latencies[((latencies.len() - 1) as f64 * share).round() as usize] * 10.0).round() / 10.0;
    let mut report = json!({
        "set": set.set,
        "stories": set.stories.len(),
        "all": totals(&all),
        "accuracy_95": interval(&scored, set.stories.len()),
        "by_kind": group(|row| row.kind.to_string()),
        "by_language": group(|row| row.lang.to_string()),
        "refusal_reasons": reasons,
        "latency_ms": { "median": at(0.5), "p95": at(0.95), "max": at(1.0) },
    });
    if !details.is_empty() {
        report["questions"] = json!(details);
    }
    Ok(report)
}

fn share(part: usize, whole: usize) -> Value {
    if whole == 0 {
        return Value::Null;
    }
    json!((part as f64 / whole as f64 * 1000.0).round() / 10.0)
}

fn totals(rows: &[&Scored]) -> Value {
    let count = |keep: fn(Outcome) -> bool| rows.iter().filter(|row| keep(row.outcome)).count();
    let mut outcomes: BTreeMap<&str, usize> = BTreeMap::new();
    for row in rows {
        *outcomes.entry(row.outcome.as_str()).or_default() += 1;
    }
    let correct = count(|outcome| outcome == Outcome::Correct);
    let answerable = count(|outcome| !matches!(outcome, Outcome::CorrectRefusal | Outcome::UnjustifiedAnswer));
    json!({
        "questions": rows.len(),
        "accuracy": share(count(Outcome::is_right), rows.len()),
        "precision": share(correct, count(Outcome::is_answer)),
        "recall": share(correct, answerable),
        "outcomes": outcomes,
    })
}

/// 95 % interval of the accuracy, by resampling stories with replacement.
/// The generator is seeded: the same decisions give the same interval.
fn interval(scored: &[Scored], stories: usize) -> Value {
    let mut tally = vec![(0usize, 0usize); stories];
    for row in scored {
        tally[row.story].0 += usize::from(row.outcome.is_right());
        tally[row.story].1 += 1;
    }
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut draws: Vec<f64> = (0..2000)
        .map(|_| {
            let (mut right, mut total) = (0, 0);
            for _ in 0..stories {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let pick = tally[((state >> 32) as usize) % stories];
                right += pick.0;
                total += pick.1;
            }
            right as f64 / total.max(1) as f64 * 100.0
        })
        .collect();
    draws.sort_by(f64::total_cmp);
    let round = |value: f64| (value * 10.0).round() / 10.0;
    json!([round(draws[50]), round(draws[1949])])
}

impl Database {
    /// The decision benchmark on this engine, in a temporary database.
    pub fn benchmark_decision(set: &DecisionSet) -> Result<Value, String> {
        let dir = std::env::temp_dir().join(format!("memorypilot-decision-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
        let report = run(&dir.join("bench.db"), set);
        let removed = std::fs::remove_dir_all(&dir);
        let report = report?;
        removed.map_err(|error| format!("{}: {error}", dir.display()))?;
        Ok(report)
    }
}

fn run(path: &std::path::Path, set: &DecisionSet) -> Result<Value, String> {
    let db = Database::open_at(path)?;
    let scope = MemoryScope::default();
    for note in set.notes() {
        db.add_memory_with_id(Some(&note.id), &NewMemory {
            content: &note.text, kind: "fact", project: None, tags: &[], source: "bench-decision",
            importance: 3, expires_at: None, metadata: None, scope: &scope,
        })?;
    }
    // A search raises the rank of what it returned, some seconds later. Each
    // question must meet the same store, whatever was asked before it.
    db.conn
        .execute_batch("CREATE TRIGGER bench_no_access BEFORE UPDATE OF access_count ON memories BEGIN SELECT RAISE(IGNORE); END;")
        .map_err(|error| format!("decision benchmark: {error}"))?;
    super::benchmark_fr::wait_for_embeddings(path)?;
    db.wait_for_ann_warm(std::time::Duration::from_secs(60));
    crate::reranking::warmup_cross_reranker();
    score_decisions(set, |query| {
        let (results, confidence) = db.search_at(chrono::Utc::now(), query, 10, None, None, None, None)?;
        Ok(Decision {
            ranked: results.into_iter().map(|hit| hit.memory.id).collect(),
            abstain: confidence.abstain,
            reason: confidence.reason.map(|reason| reason.as_str().to_string()),
            signals: json!({ "cosine": confidence.top_cosine, "cross": confidence.cross_score, "margin": confidence.margin }),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decision(ranked: &[&str], abstain: bool) -> Decision {
        Decision {
            ranked: ranked.iter().map(|id| id.to_string()).collect(),
            abstain,
            reason: abstain.then(|| "low_similarity".to_string()),
            signals: Value::Null,
        }
    }

    #[test]
    fn a_wrong_refusal_is_told_apart_from_a_bad_match_and_a_miss() {
        let right = ["a".to_string()];
        for (expected, given, outcome) in [
            (&right[..], decision(&["a", "b"], false), Outcome::Correct),
            (&right[..], decision(&["b", "a"], false), Outcome::WrongNote),
            (&right[..], decision(&["a"], true), Outcome::RefusedRightFirst),
            (&right[..], decision(&["b", "a"], true), Outcome::RefusedRankedLower),
            (&right[..], decision(&["b"], true), Outcome::RefusedNotRetrieved),
            (&[], decision(&["b"], true), Outcome::CorrectRefusal),
            (&[], decision(&["b"], false), Outcome::UnjustifiedAnswer),
        ] {
            assert_eq!(Outcome::of(expected, &given), outcome);
        }
    }

    fn set(name: &str) -> DecisionSet {
        serde_json::from_value(json!({"set": name, "stories": [{"id": "s", "lang": "en",
            "notes": [{"id": "a", "text": "The spare key is under the blue pot."}],
            "questions": [
                {"id": "q1", "kind": "paraphrase", "query": "where is the key", "answers": ["a"]},
                {"id": "q2", "kind": "absent_far", "query": "boiler model", "answers": []}
            ]}]})).unwrap()
    }

    #[test]
    fn only_the_development_set_shows_its_questions() {
        for (name, shown) in [("dev", true), ("validation", false), ("secret", false)] {
            let report = score_decisions(&set(name), |_| Ok(decision(&["a"], true))).unwrap();
            assert_eq!(report.get("questions").is_some(), shown, "{name}");
            assert_eq!(report.to_string().contains("boiler"), shown, "{name}");
            assert_eq!(report["all"]["accuracy"], 50.0);
            assert_eq!(report["refusal_reasons"]["refused_right_note_first"]["low_similarity"], 1);
        }
    }

    #[test]
    fn a_refusal_without_a_reason_stops_the_run() {
        let silent = |_: &str| Ok(Decision { reason: None, ..decision(&["a"], true) });
        assert!(score_decisions(&set("dev"), silent).is_err());
        let mut broken = set("dev");
        broken.stories[0].questions[0].answers = vec!["missing".into()];
        assert!(broken.check().is_err());
    }
}
