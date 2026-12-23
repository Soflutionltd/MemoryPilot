const SKIP_KINDS: &[&str] = &["transcript", "credential", "skill", "snippet", "todo", "external_request"];
const STATUS_KINDS: &[&str] = &["milestone", "fact"];
const DURABLE_KINDS: &[&str] = &[
    "decision",
    "preference",
    "fact",
    "architecture",
    "pattern",
    "note",
    "technical",
];

/// Markers naming WHAT was replaced ("X au lieu de Y"): the old memory
/// must contain Y for the rule to fire.
const OBJECT_MARKERS: &[&str] = &[
    "au lieu de ",
    "au lieu du ",
    "au lieu des ",
    "au lieu d'",
    "instead of ",
];

/// Bare "this changed" markers: only trusted on near-identical pairs.
const CHANGE_MARKERS: &[&str] = &[
    "désormais",
    "dorénavant",
    "n'est plus",
    " ne plus ",
    "no longer",
    "remplacé par",
    "replaced by",
    "deprecated",
    "obsolète",
    "obsolete",
    "abandonné",
    "switched to",
    "migré vers",
    "migrated to",
    "previously",
    "auparavant",
    "remis comme avant",
    "reverted",
    "changed to",
    "passé à",
    "passe à",
];
const BARE_MARKER_MIN_COSINE: f32 = 0.97;
/// Measured on short pairs with values: a restated status starts at 0.975,
/// two items one word apart (two servers, two builds) reach 0.94.
const STATUS_MIN_COSINE: f32 = 0.96;

/// The thing the newer memory says was replaced, e.g. "*0.60" in
/// "low=0.30 au lieu de *0.60".
fn replaced_objects(lower: &str) -> Vec<String> {
    let mut out = Vec::new();
    for marker in OBJECT_MARKERS {
        let mut rest = lower;
        while let Some(pos) = rest.find(marker) {
            let after = &rest[pos + marker.len()..];
            let token: String = after
                .split_whitespace()
                .map(|w| {
                    w.trim_matches(|c: char| {
                        matches!(c, ',' | '.' | ';' | ':' | ')' | '(' | '"' | '\'' | '`')
                    })
                })
                .filter(|w| {
                    !matches!(
                        *w,
                        "la" | "le"
                            | "les"
                            | "l"
                            | "un"
                            | "une"
                            | "the"
                            | "a"
                            | "an"
                            | "ce"
                            | "cet"
                            | "cette"
                    )
                })
                .find(|w| w.chars().count() >= 3)
                .unwrap_or_default()
                .to_string();
            // Only distinctive objects ("*0.60", "garde-fou", "iscalculatingsize"):
            // a plain word like "rester" or "qualité" matches too much.
            let distinctive =
                token.chars().any(|c| !c.is_alphabetic()) || token.chars().count() >= 8;
            if !token.is_empty() && distinctive {
                out.push(token);
            }
            rest = after;
        }
    }
    out
}

fn subject_words(lower: &str) -> HashSet<String> {
    lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 4 && !w.chars().any(|c| c.is_ascii_digit()))
        .take(24)
        .map(String::from)
        .collect()
}

fn jaccard(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    let union = a.union(b).count();
    if union == 0 {
        return 0.0;
    }
    a.intersection(b).count() as f64 / union as f64
}

fn compatible_kinds(old: &str, new: &str) -> bool {
    old == new || (DURABLE_KINDS.contains(&old) && DURABLE_KINDS.contains(&new))
}
