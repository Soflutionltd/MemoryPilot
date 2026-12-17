//! Date evidence for a single explicitly dated event. Missing precision never
//! implies the first day of a month. Only unambiguous date forms are used.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Day(u16, u8, u8);
#[derive(Clone, Copy)]
struct Span(Day, Day);
fn span(year: u16, month: u8, day: Option<u8>) -> Option<Span> {
    let end = match month {
        2 if year.is_multiple_of(400) || (year.is_multiple_of(4) && !year.is_multiple_of(100)) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return None,
    };
    if let Some(d) = day {
        if d == 0 || d > end {
            return None;
        }
        let exact = Day(year, month, d);
        return Some(Span(exact, exact));
    }
    Some(Span(Day(year, month, 1), Day(year, month, end)))
}
fn parse(words: &[String]) -> Option<Span> {
    parse_checked(words).ok().flatten()
}
fn parse_checked(words: &[String]) -> Result<Option<Span>, ()> {
    let mut found = None;
    let mut record = |value: Option<Span>| {
        if found.is_some() || value.is_none() {
            return Err(());
        }
        found = value;
        Ok(())
    };
    for (i, w) in words.iter().enumerate() {
        let Ok(year @ 1000..=9999) = w.parse::<u16>() else {
            continue;
        };
        if let (Some(m), Some(d)) = (words.get(i + 1), words.get(i + 2)) {
            if m.len() == 2 && d.len() == 2 {
                if let (Ok(m), Ok(d)) = (m.parse(), d.parse()) {
                    record(span(year, m, Some(d)))?;
                    continue;
                }
            }
        }
        let month = |j: usize| {
            crate::MONTHS
                .iter()
                .position(|&(a, b)| words[j] == a || words[j] == b)
                .map(|v| v as u8 + 1)
        };
        if i >= 1 {
            if let Some(m) = month(i - 1) {
                let d = i
                    .checked_sub(2)
                    .and_then(|j| words[j].trim_end_matches("er").parse().ok());
                record(span(year, m, d))?;
                continue;
            }
        }
        if i >= 2 {
            if let (Some(m), Ok(d)) = (month(i - 2), words[i - 1].parse()) {
                record(span(year, m, Some(d)))?;
                continue;
            }
        }
    }
    Ok(found)
}
pub fn exact(words: &[String]) -> bool {
    parse(words).is_some_and(|span| span.0 == span.1)
}
pub fn dated(query: &[String]) -> bool {
    parse(query).is_some()
}
pub fn compatible(query: &[String], body: &[String]) -> bool {
    let mut target = match parse_checked(query) {
        Ok(Some(interval)) => interval,
        Ok(None) => return true,
        Err(()) => return false,
    };
    let Some(event) = parse(body) else {
        return false;
    };
    let has = |choices: &[&str]| query.iter().any(|w| choices.contains(&w.as_str()));
    if has(&["before", "avant"]) {
        return event.1 < target.0;
    }
    if has(&["since", "depuis"]) {
        return event.0 >= target.0;
    }
    if has(&["after", "après"]) {
        return event.0 > target.1;
    }
    if target.0 != target.1 {
        if has(&["début", "early"]) {
            target.1 .2 = 10;
        }
        if has(&["fin", "late"]) {
            target.0 .2 = 21;
        }
    }
    event.0 >= target.0 && event.1 <= target.1
}
// An explicit request for a prior proposal reverses the usual preference
// for confirmed updates. Mere mention of an old value is not a draft.
pub fn revision_adjustment(query: &[String], words: &[String]) -> f32 {
    let historical = query.iter().any(|w| {
        matches!(
            w.as_str(),
            "initially"
                | "originally"
                | "initial"
                | "initiale"
                | "initialement"
                | "origine"
                | "originale"
                | "original"
        )
    });
    // A decision about a past proposal is a later event, not the proposal itself.
    if historical
        && query.iter().any(|w| {
            matches!(
                w.as_str(),
                "decision" | "décision" | "outcome" | "verdict" | "sort"
            )
        })
    {
        let decided = words.iter().any(|w| {
            matches!(
                w.as_str(),
                "approved"
                    | "rejected"
                    | "accepted"
                    | "declined"
                    | "refused"
                    | "validé"
                    | "refusé"
                    | "rejeté"
                    | "accepté"
                    | "retenu"
            )
        });
        return if decided {
            0.15
        } else {
            -crate::evidence::tentative_penalty(query, words)
        };
    }
    let prior_to_change = query
        .iter()
        .position(|w| matches!(w.as_str(), "before" | "avant"))
        .is_some_and(|start| {
            query[start + 1..].iter().take(4).any(|w| {
                matches!(
                    w.as_str(),
                    "change"
                        | "changed"
                        | "switched"
                        | "switch"
                        | "transition"
                        | "replaced"
                        | "replacement"
                        | "correction"
                        | "passage"
                        | "remplacer"
                        | "remplacement"
                        | "changement"
                )
            })
        });
    if prior_to_change {
        if words.iter().any(|w| {
            matches!(
                w.as_str(),
                "originally"
                    | "initially"
                    | "initialement"
                    | "autrefois"
                    | "previously"
                    | "auparavant"
            )
        }) {
            return 0.18;
        }
        if words.iter().any(|w| {
            matches!(
                w.as_str(),
                "now" | "replacing" | "replaced" | "désormais" | "dorénavant"
            )
        }) {
            return -0.18;
        }
    }
    let tentative = crate::evidence::tentative_penalty(query, words);
    if historical {
        2. * tentative
    } else {
        -tentative
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn revision_direction() {
        let proposal = crate::terms("Draft proposal");
        let verdict = crate::terms("Outcome of the original request");
        assert!(
            super::revision_adjustment(&verdict, &crate::terms("Request rejected"))
                > super::revision_adjustment(&verdict, &proposal)
        );
        let question = crate::terms("Which room before the change?");
        assert!(
            super::revision_adjustment(&question, &crate::terms("Originally in room two"))
                > super::revision_adjustment(&question, &crate::terms("Now in room three"))
        );
        assert!(super::revision_adjustment(&crate::terms("initial offer"), &proposal) > 0.);
        assert!(super::revision_adjustment(&crate::terms("current offer"), &proposal) < 0.);
    }
    #[test]
    fn dates_and_boundaries() {
        let ok = |q: &str, d: &str| super::compatible(&crate::terms(q), &crate::terms(d));
        assert!(ok("début février 2024", "February 9, 2024"));
        assert!(!ok("early February 2024", "February 2024"));
        assert!(!ok("le 3 mars 2024", "2024-03-23"));
        assert!(ok("before 2024-03-09", "7 mars 2024"));
        assert!(!ok("after February 2024", "29 février 2024"));
        assert!(ok("depuis le 9 mai 2025", "May 9 2025"));
        assert!(!ok("en mars 2023", "no date"));
        assert!(!ok("2023-02-29", "2023-02-28"));
        assert!(!ok("2024-02-29 or 2024-03-01", "2024-02-29"));
        assert!(ok("after 2024-12-31", "1er janvier 2025"));
        assert!(!ok("before April 2025", "April 2025"));
        assert!(!ok("late May 2025", "May 19 2025"));
    }
}
