//! Conservative month boundaries for historical questions. A record's
//! ingestion time is never evidence that an event happened in that month.
use super::{month_number, parse_year, tokens};
use chrono::{Datelike, NaiveDate};

#[derive(Debug, PartialEq)]
enum Relation {
    Before,
    Since,
    After,
    Transition,
}

#[derive(Debug)]
pub(crate) struct Boundary {
    month: (i32, u32),
    relation: Relation,
    subject: Vec<String>,
}

impl Boundary {
    pub(crate) fn parse(query: &str) -> Option<Self> {
        let words = tokens(query);
        let mut matches = words.iter().enumerate().filter_map(|(index, word)| {
            let relation = match word.as_str() {
                "avant" | "before" => Relation::Before,
                "depuis" | "since" => Relation::Since,
                "après" | "apres" | "after" => Relation::After,
                _ => return None,
            };
            let mut cursor = index + 1;
            if matches!(words.get(cursor)?.as_str(), "the" | "le") {
                cursor += 1;
            }
            let month = month_number(words.get(cursor)?)?;
            let year = parse_year(words.get(cursor + 1)?)?;
            let relation = if relation == Relation::After
                && words
                    .get(cursor + 2)
                    .is_some_and(|s| matches!(s.as_str(), "move" | "change" | "switch"))
            {
                Relation::Transition
            } else {
                relation
            };
            Some(((year, month), relation, index, cursor + 2))
        });
        let (month, relation, start, end) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        let subject = words[..start]
            .iter()
            .chain(&words[end..])
            .filter(|s| {
                s.chars().count() >= 4
                    && !matches!(
                        s.as_str(),
                        "where"
                            | "what"
                            | "when"
                            | "which"
                            | "were"
                            | "that"
                            | "this"
                            | "have"
                            | "does"
                            | "quel"
                            | "quelle"
                            | "était"
                            | "jour"
                            | "dans"
                            | "pour"
                            | "avec"
                            | "move"
                    )
            })
            .cloned()
            .collect();
        Some(Self {
            month,
            relation,
            subject,
        })
    }

    // The question's boundary often occurs only in the newer version.
    // The strict lexical lane would never find the preceding fact offline.
    pub(crate) fn subject_fts(&self) -> Option<String> {
        let terms: Vec<_> = self
            .subject
            .iter()
            .take(8)
            .filter(|term| term.chars().all(char::is_alphanumeric))
            .map(|term| format!(r#""{term}""#))
            .collect();
        (!terms.is_empty()).then(|| terms.join(" OR "))
    }

    pub(crate) fn evidence(&self, content: &str) -> Evidence {
        // With no reference day both parsers require an explicit four-digit year.
        if !may_have_year(content) {
            return Evidence::Unknown;
        }
        let words = tokens(content);
        let mut dates = words
            .windows(2)
            .filter_map(|pair| Some((parse_year(&pair[1])?, month_number(&pair[0])?)))
            .chain(
                super::extract_dates(content, None)
                    .into_iter()
                    .map(month_key),
            );
        let Some(first) = dates.next() else {
            return Evidence::Unknown;
        };
        if dates.any(|other| other != first)
            || Self::parse(content).is_some_and(|b| b.relation != Relation::Since)
        {
            return Evidence::Unknown;
        }
        let eligible = match self.relation {
            Relation::Before => first < self.month,
            Relation::Since => first >= self.month,
            Relation::After => first > self.month,
            Relation::Transition => {
                first > self.month
                    || (first == self.month
                        && words
                            .iter()
                            .any(|w| matches!(w.as_str(), "moved" | "changed" | "switched")))
            }
        };
        if !eligible {
            return Evidence::Outside;
        }
        if self.subject.iter().any(|word| words.contains(word)) {
            Evidence::Supported
        } else {
            Evidence::Unknown
        }
    }
}

pub(crate) fn may_have_year(content: &str) -> bool {
    let mut digits = 0;
    content.bytes().any(|byte| {
        digits = if byte.is_ascii_digit() { digits + 1 } else { 0 };
        digits == 4
    })
}

fn month_key(day: NaiveDate) -> (i32, u32) {
    (day.year(), day.month())
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Evidence {
    Supported,
    Unknown,
    Outside,
}

#[cfg(test)]
mod tests {
    use super::*;
    use Evidence::*;

    #[test]
    fn old_events_are_not_replaced_by_the_latest_fact() {
        for (question, old, new) in [
            (
                "Quel jour le club de lecture se réunissait-il avant avril 2025 ?",
                "En février 2025 le rendez-vous du club de lecture était le mercredi.",
                "Depuis avril 2025, le club de lecture se retrouve le vendredi.",
            ),
            (
                "Where did planning meetings take place before August 2024?",
                "In March 2024 the team met in the east atrium for planning.",
                "In August 2024 the team moved planning meetings to the west terrace.",
            ),
        ] {
            let bound = Boundary::parse(question).unwrap();
            assert_eq!(bound.evidence(old), Supported);
            assert_eq!(bound.evidence(new), Outside);
            assert_eq!(bound.evidence("No date was given"), Unknown);
            assert_eq!(bound.evidence("In March 2020 a train arrived"), Unknown);
            assert_eq!(bound.evidence(&format!("{old} {new}")), Unknown);
        }
    }

    #[test]
    fn calendar_edges_and_move_are_distinct() {
        let event = "In August 2024 the team moved planning meetings to the west terrace.";
        for (phrase, expected) in [
            ("after August 2024", Outside),
            ("after the August 2024 move", Supported),
            ("since August 2024", Supported),
            ("before September 2024", Supported),
        ] {
            assert_eq!(
                Boundary::parse(&format!("planning meetings {phrase}"))
                    .unwrap()
                    .evidence(event),
                expected
            );
        }
        assert!(Boundary::parse("before August 2024 after March 2023").is_none());
        assert!(Boundary::parse("planning in August 2024").is_none());
        let since = Boundary::parse("club depuis avril 2025").unwrap();
        assert_eq!(since.evidence("club 2025-03-31"), Outside);
        assert_eq!(since.evidence("club 2025-04-01"), Supported);
    }
}
