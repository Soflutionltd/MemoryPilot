//! Name the rule behind every refusal. Reporting only: no decision reads it.
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Refusal {
    EmptyQuery,
    NotFound,
    /// Wrong day, month or period.
    Date,
    /// The text states another relation than the one asked about.
    Relation,
    /// A name of the question is missing.
    Name,
    Topic,
    Attribute,
    MissingEvidence,
    Answer,
    /// Neither the pair score nor the prior is strong enough.
    LowScore,
    /// Outside the pairs the cross-encoder reads.
    NotScored,
    /// Two candidates are too close to choose.
    Tie,
    NoPassage,
    Contradiction,
    NoTimeAnchor,
}

impl Refusal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EmptyQuery => "empty_query",
            Self::NotFound => "not_found",
            Self::Date => "date",
            Self::Relation => "relation",
            Self::Name => "name",
            Self::Topic => "topic",
            Self::Attribute => "attribute",
            Self::MissingEvidence => "missing_evidence",
            Self::Answer => "answer",
            Self::LowScore => "low_score",
            Self::NotScored => "not_scored",
            Self::Tie => "tie",
            Self::NoPassage => "no_passage",
            Self::Contradiction => "contradiction",
            Self::NoTimeAnchor => "no_time_anchor",
        }
    }
}

/// Candidates each rule turned down during one search.
#[derive(Default)]
pub(crate) struct Ledger {
    blocked: BTreeMap<u64, Refusal>,
    best_dropped: Option<(f32, Refusal)>,
    dropped: BTreeMap<&'static str, usize>,
}

impl Ledger {
    /// A candidate removed before ranking, with its fused score.
    pub fn drop(&mut self, score: f32, rule: Refusal) {
        *self.dropped.entry(rule.as_str()).or_default() += 1;
        if self.best_dropped.is_none_or(|(best, _)| score > best) {
            self.best_dropped = Some((score, rule));
        }
    }
    /// A ranked candidate that may not be served.
    pub fn block(&mut self, id: u64, rule: Option<Refusal>) {
        match rule {
            Some(rule) => self.blocked.insert(id, rule),
            None => self.blocked.remove(&id),
        };
    }
    /// Why the leader is refused, or why there is none.
    pub fn leader(&self, id: Option<u64>) -> Refusal {
        match id {
            Some(id) => self.blocked.get(&id).copied().unwrap_or(Refusal::Tie),
            None => self.best_dropped.map_or(Refusal::NotFound, |(_, rule)| rule),
        }
    }
    pub fn counts(self) -> BTreeMap<&'static str, usize> {
        let mut counts = self.dropped;
        for rule in self.blocked.into_values() {
            *counts.entry(rule.as_str()).or_default() += 1;
        }
        counts
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_best_dropped_candidate_explains_an_empty_ranking() {
        let mut ledger = Ledger::default();
        assert_eq!(ledger.leader(None), Refusal::NotFound);
        ledger.drop(0.1, Refusal::Relation);
        ledger.drop(0.4, Refusal::Date);
        ledger.drop(0.2, Refusal::Relation);
        assert_eq!(ledger.leader(None), Refusal::Date);
        ledger.block(7, Some(Refusal::LowScore));
        assert_eq!(ledger.leader(Some(7)), Refusal::LowScore);
        ledger.block(7, None);
        assert_eq!(ledger.leader(Some(7)), Refusal::Tie);
        assert_eq!(ledger.counts(), BTreeMap::from([("date", 1), ("relation", 2)]));
    }
}
