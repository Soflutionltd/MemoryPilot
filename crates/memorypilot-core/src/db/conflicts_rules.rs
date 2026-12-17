const SKIP_KINDS: &[&str] = &["transcript", "credential", "skill", "snippet", "external_request"];

/// Strong negations only: "ne ... aucune erreur" / "0 erreur" must not
/// count as disagreement.
const NEGATIONS: &[&str] = &[
    " pas ",
    " jamais ",
    " not ",
    " never ",
    "n't ",
    "faux",
    "wrong",
    "incorrect",
    "interdit",
    "forbidden",
    "à éviter",
    " avoid ",
    " ne plus ",
    " no longer ",
];

/// Durable statements. Milestones / bugs / todos are logs where a newer
/// entry naturally follows an older one; `all_kinds` includes them.
const DURABLE_KINDS: &[&str] = &[
    "decision",
    "preference",
    "fact",
    "architecture",
    "pattern",
    "note",
    "technical",
];

const CHANGE_MARKERS: &[&str] = &[
    "désormais",
    "dorénavant",
    "n'est plus",
    "ne plus",
    "plus jamais",
    "no longer",
    "instead",
    "au lieu",
    "remplac",
    "replaced",
    "deprecated",
    "obsolète",
    "obsolete",
    "abandonn",
    "switched to",
    "migré",
    "migrated",
    "previously",
    "auparavant",
    "avant c'était",
    "changed to",
    "passé à",
    "passe à",
    "now uses",
    "utilise maintenant",
];

pub(super) fn lower_padded(text: &str) -> String {
    format!(
        " {} ",
        text.to_lowercase()
            .replace(['\n', '\t', ',', '.', ';', ':', '(', ')'], " ")
    )
}

fn negation_count(lower: &str) -> usize {
    NEGATIONS.iter().filter(|m| lower.contains(*m)).count()
}

fn has_change_marker(lower: &str) -> bool {
    CHANGE_MARKERS.iter().any(|m| lower.contains(*m))
}

/// Value-like tokens: numbers (ports, versions, sizes, prices), ignoring
/// dates, years and single digits which differ for unrelated reasons.
pub(super) fn values(text: &str) -> HashSet<String> {
    text.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')' | '"' | '\'' | '`'))
        .map(|t| t.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|t| t.chars().any(|c| c.is_ascii_digit()))
        .filter(|t| {
            let digits: String = t.chars().filter(|c| c.is_ascii_digit()).collect();
            if digits.len() < 2 || t.len() > 16 {
                return false;
            }
            // dates / years / times
            if t.contains('-') && digits.len() >= 6 {
                return false;
            }
            if let Ok(n) = t.parse::<u32>() {
                if (2000..=2099).contains(&n) {
                    return false;
                }
            }
            !t.contains('h')
                || !t
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_digit())
                    .unwrap_or(false)
        })
        .map(|t| t.to_lowercase())
        .collect()
}

pub(super) fn clip(text: &str, max: usize) -> String {
    let t: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        format!("{}…", t)
    } else {
        t
    }
}
