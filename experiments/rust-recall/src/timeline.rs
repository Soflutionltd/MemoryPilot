//! Date evidence for a single explicitly dated event. Missing precision never
//! implies the first day of a month. Only unambiguous date forms are used.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Day(u16, u8, u8);
#[derive(Clone, Copy, PartialEq, Eq)]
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
/// Resolve a strictly earlier location or an explicitly dated prior schedule.
/// Never treat a transition month as a precise effective date.
pub(super) fn historical(query: &[String], text: &str) -> Option<usize> {
    if text.len() > 640 || text.contains([';', '\n']) {
        return None;
    }
    let has = |words: &[String], choices: &str| {
        words
            .iter()
            .any(|w| choices.split_whitespace().any(|c| c == w))
    };
    let target = parse(query)?;
    if has(
        query,
        "before after since avant après depuis combien many hour heure time",
    ) {
        return None;
    }
    let location = has(query, "where où");
    let weekday = has(query, "day jour weekday");
    if !location && !weekday {
        return None;
    }
    let mut parts = text.split_terminator(['.', '!', '?']);
    let first = parts.next()?;
    let second = parts.next();
    if parts.next().is_some() {
        return None;
    }
    let head = crate::terms(first);
    let cutoff = parse(&head)?;
    if target.1>=cutoff.0 || has(&crate::terms(text),"not never jamais pas sans inconnu unknown proposed planned prévu envisagé might possibly"){return None;}
    let shared = head
        .iter()
        .filter(|w| {
            w.chars().count() > 3
                && w.chars().any(char::is_alphabetic)
                && !crate::MONTHS
                    .iter()
                    .any(|&(en, fr)| w.as_str() == en || w.as_str() == fr)
                && query.contains(w)
                && !has(
                    std::slice::from_ref(*w),
                    "where which what since depuis avant before dans pour when quel quelle",
                )
        })
        .collect::<std::collections::BTreeSet<_>>();
    if shared.len() < 2 || !crate::entities::names(first).any(|name| shared.contains(&name)) {
        return None;
    }
    if location {
        let named = |s: &str| s.trim().starts_with(char::is_uppercase) && !s.trim().is_empty();
        let prior = first
            .split_once(" à ")
            .is_some_and(|(_, place)| named(place))
            && has(&head, "avant jusqu")
            && has(&head, "lieu situé située tenaient trouvait");
        let moved = first
            .split_once(" moved from ")
            .and_then(|(_, s)| s.split_once(" to "))
            .is_some_and(|(from, to)| named(from) && named(to));
        if (prior || moved)
            && second
                .is_none_or(|s| has(&crate::terms(s), "depuis since") && !dated(&crate::terms(s)))
        {
            return Some(first.len());
        }
    }
    if weekday && has(&head, "depuis since") {
        let rest = second?.trim();
        let tail = crate::terms(rest);
        if parse(&tail)?!=target || !has(&tail,"elle il they it") || !has(&tail,"lieu held met took déroulait tenait") || rest.split_whitespace().skip(1).any(|s|s.starts_with(char::is_uppercase) && !has(&crate::terms(s),"monday tuesday wednesday thursday friday saturday sunday january february march april may june july august september october november december")){return None;}
        if tail.iter().filter(|w|has(std::slice::from_ref(*w),"lundi mardi mercredi jeudi vendredi samedi dimanche monday tuesday wednesday thursday friday saturday sunday")).count()==1{
            return Some(text.len());
        }
    }
    None
}
pub fn exact(words: &[String]) -> bool {
    parse(words).is_some_and(|span| span.0 == span.1)
}
pub fn dated(query: &[String]) -> bool {
    parse(query).is_some()
}
// Only apply a state transition when the entire query interval falls on one side.
pub fn transition(query: &[String], body: &[String]) -> bool {
    let Some(target) = parse(query) else {
        return false;
    };
    // A move followed by a dated reversal defines an open interval.
    let years: Vec<_> = body
        .iter()
        .enumerate()
        .filter(|(_, token)| matches!(token.parse::<u16>(), Ok(1000..=2999)))
        .map(|(i, _)| i)
        .collect();
    if let [first, _] = years.as_slice() {
        let (before, after) = body.split_at(first + 1);
        let has = |words: &[String], lex: &str| {
            words.iter().any(|w| lex.split_whitespace().any(|k| w == k))
        };
        if !has(before, "moved transferred déplacé transféré")
            || !has(after, "returned reverted restored revenus retourné rétabli")
            || has(body, "not never pas jamais")
            || has(query, "before after avant après since depuis")
        {
            return false;
        }
        if has(query, "why pourquoi") {
            return has(query, "back returned retour revenu")
                && has(after, "because puisque car")
                && parse(after).is_some_and(|right| right.0 >= target.0 && right.1 <= target.1)
                && matches!((parse(before),parse(after)),(Some(left),Some(right)) if left.1<right.0);
        }
        return matches!((parse(before),parse(after)),(Some(left),Some(right)) if left.0==left.1 && right.0==right.1 && left.1<target.0 && target.1<right.0);
    }
    let Some(event) = parse(body) else {
        return false;
    };
    let has =
        |words: &[String], lex: &str| words.iter().any(|w| lex.split_whitespace().any(|k| w == k));
    if has(query, "before avant")
        && target.0 == event.0
        && event.0 == event.1
        && has(body, "depuis since")
        && has(body, "quitté left formerly auparavant")
    {
        return true;
    }
    // An effective day without a repeated year inherits it only at an
    // unambiguous consecutive month boundary within the same year.
    if target.0 > event.1
        && target.0 .0 == event.1 .0
        && has(query, "new nouvelle nouveau nouveaux nouvelles")
        && has(body, "until jusqu")
        && event.0 == event.1
        && span(event.1 .0, event.1 .1, None).is_some_and(|s| s.1 == event.1)
    {
        let next = body.windows(4).any(|p| {
            p[..2] == ["compter", "du"]
                && matches!(p[2].as_str(), "1" | "1er")
                && crate::MONTHS
                    .get(event.1 .1 as usize)
                    .is_some_and(|(en, fr)| p[3] == *fr || p[3] == *en)
        });
        if next && has(body, "nouveaux nouvelles nouvelle nouveau new") {
            return true;
        }
    }
    if has(query, "before avant")
        && has(query, "change changement transition switch")
        && has(body, "switched changed remplacé passé")
        && has(body, "from de")
        && has(body, "to vers")
        && event.0 == event.1
        && target.0 <= event.0
        && event.1 <= target.1
    {
        return true;
    }
    if event.0 != event.1
        || query.iter().any(|w| {
            matches!(
                w.as_str(),
                "before" | "after" | "avant" | "après" | "since" | "depuis"
            )
        })
    {
        return false;
    }
    let phrase = |s: &str| {
        let key = crate::terms(s);
        body.windows(key.len()).any(|p| p == key)
    };
    if target.1 < event.0 {
        return phrase("jusqu au")
            || phrase("until")
            || phrase("auparavant")
            || phrase("previously")
            || phrase("formerly");
    }
    target.0 > event.1
        && (phrase("depuis cette date")
            || phrase("from then on")
            || phrase("the following day")
            || phrase("le lendemain")
            || phrase("désormais")
            || phrase("since then")
            || phrase("on that date")
            || phrase("cette date"))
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
    fn prior_location_and_schedule_need_unambiguous_dates() {
        let proof = |query: &str, note: &str| super::historical(&crate::terms(query), note);
        let move_note = "In May 2025 the Aurora office moved from Leeds to York.";
        assert!(proof("Where was the Aurora office in April 2025?", move_note).is_some());
        for q in [
            "Where was the Aurora office in May 2025?",
            "Where was the Aurora office in June 2025?",
            "How many desks did the Aurora office have in April 2025?",
            "Where was the Venus office in April 2025?",
        ] {
            assert!(proof(q, move_note).is_none());
        }
        let note="Depuis août 2024, la réunion de Neptune a lieu le lundi. Elle avait lieu le mardi en mars 2024.";
        assert!(proof(
            "Quel jour avait lieu la réunion de Neptune en mars 2024 ?",
            note
        )
        .is_some());
        assert!(proof(
            "Quel jour avait lieu la réunion de Neptune en avril 2024 ?",
            note
        )
        .is_none());
        assert!(proof(
            "À quelle heure avait lieu la réunion de Neptune en mars 2024 ?",
            note
        )
        .is_none());
    }
    #[test]
    fn bounded_state_requires_a_real_transition_and_strict_dates() {
        let note = crate::terms(
            "The meeting moved to Berlin on 8 April 2025. On 19 April 2025 it returned to Vienna.",
        );
        for (q, expected) in [
            ("Where on 12 April 2025?", true),
            ("Where on 8 April 2025?", false),
            ("Where on 19 April 2025?", false),
            ("Where in April 2025?", false),
            ("Where on 29 February 2025?", false),
        ] {
            assert_eq!(super::transition(&crate::terms(q), &note), expected);
        }
        assert!(!super::transition(
            &crate::terms("Where on 12 April 2025?"),
            &crate::terms("A conference on 8 April 2025. Another one on 19 April 2025.")
        ));
    }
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
