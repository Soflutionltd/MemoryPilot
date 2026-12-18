//! Small, inspectable bilingual concept vocabulary for the retrieval experiment.
use super::month;
use std::collections::{BTreeSet, HashMap};
use std::sync::LazyLock;

static GROUPS: LazyLock<HashMap<&str, &str>> = LazyLock::new(|| {
    let mut groups = HashMap::new();
    for row in include_str!("concepts.txt").lines() {
        let mut words = row.split_whitespace();
        if let Some(key) = words.next() {
            for word in std::iter::once(key).chain(words) {
                assert!(
                    groups.insert(word, key).is_none(),
                    "duplicate concept {word}"
                );
            }
        }
    }
    groups
});

fn concepts(words: &[String]) -> BTreeSet<&str> {
    let breakfast = words
        .windows(2)
        .any(|pair| pair[0] == "petit" && pair[1] == "déjeuner");
    words
        .iter()
        .enumerate()
        .filter_map(|(index, word)| {
            if word == "petit" {
                return None;
            }
            if breakfast && word == "déjeuner" && index > 0 && words[index - 1] == "petit" {
                return Some("breakfast");
            }
            let key = GROUPS.get(word.as_str()).copied().unwrap_or(word);
            (key.len() > 2 && key != "skip" && !key.bytes().all(|b| b.is_ascii_digit()))
                .then_some(key)
        })
        .collect()
}

pub struct Evidence<'a> {
    keys: BTreeSet<&'a str>,
    date: Option<i32>,
    count: bool,
    asks_time: bool,
    asks_identifier: bool,
    required: Vec<&'a str>,
}

impl<'a> Evidence<'a> {
    pub fn new(tokens: &'a [String]) -> Self {
        let keys = concepts(tokens);
        let required = keys
            .iter()
            .copied()
            .filter(|key| {
                matches!(
                    *key,
                    "price"
                        | "city"
                        | "name"
                        | "maker"
                        | "address"
                        | "duration"
                        | "weight"
                        | "phone_number"
                        | "distance"
                        | "salary"
                )
            })
            .collect();
        Self {
            asks_time: (tokens.iter().enumerate().any(|(i, w)| {
                matches!(w.as_str(), "heure" | "heures" | "horaires")
                    || w == "horaire"
                        && (i == 0 || !matches!(tokens[i - 1].as_str(), "fuseau" | "repère"))
            }) || tokens
                .windows(2)
                .any(|p| matches!(p[0].as_str(), "what" | "which") && p[1] == "time"))
                && !tokens.windows(3).take(2).any(|p| {
                    matches!(p[0].as_str(), "which" | "what" | "quel" | "quelle")
                        && (p[1..] == ["time", "zone"]
                            || p[1..] == ["fuseau", "horaire"]
                            || p[1..] == ["repère", "horaire"])
                }),
            asks_identifier: keys.contains("exact")
                && keys
                    .iter()
                    .any(|key| matches!(*key, "code" | "identifier" | "number" | "reference")),
            keys,
            date: month(tokens),
            count: tokens
                .iter()
                .any(|token| matches!(token.as_str(), "many" | "combien")),
            required,
        }
    }

    pub fn expansion(&self) -> String {
        let mut words: Vec<_> = GROUPS
            .iter()
            .filter_map(|(&term, key)| self.keys.contains(key).then_some(term))
            .collect();
        words.sort_unstable();
        words.join(" ")
    }
    pub fn score(&self, words: &[String], period: f32) -> (f32, bool) {
        let body = concepts(words);
        let common = self.keys.intersection(&body).count();
        let coverage = common as f32 / self.keys.len().max(1) as f32;
        let dated = self.date.is_some() && self.date == month(words);
        let weight = if dated && period == 1.0 { 1.6 } else { period };
        let supported = self.permits(words) && period >= 1.0 && common >= 2 && coverage >= 0.25;
        (weight * (common as f32 + coverage), supported)
    }
    pub fn permits(&self, words: &[String]) -> bool {
        let body = concepts(words);
        let quantity = !self.count
            || words.iter().any(|w| {
                matches!(
                    w.as_str(),
                    "overnight" | "night" | "nuit" | "hour" | "heure" | "day" | "jour"
                )
            }) && self.keys.contains("temps")
            || words.iter().any(|word| {
                crate::answer::quantity_word(word) && !matches!(word.as_str(), "un" | "une")
                    || word.parse::<u64>().is_ok()
                    || matches!(
                        word.as_str(),
                        "one"
                            | "two"
                            | "three"
                            | "four"
                            | "five"
                            | "six"
                            | "seven"
                            | "eight"
                            | "nine"
                            | "ten"
                            | "deux"
                            | "trois"
                            | "quatre"
                            | "cinq"
                            | "sept"
                            | "huit"
                            | "neuf"
                            | "dix"
                    )
            });
        // A related document may only say where a value was recorded.
        let has_identifier = !self.asks_identifier
            || words.iter().any(|word| {
                word.len() >= 3
                    && word.bytes().any(|b| b.is_ascii_digit())
                    && !matches!(word.parse::<u32>(), Ok(1900..=2100))
            });
        let has_time = !self.asks_time
            || words
                .iter()
                .any(|word| matches!(word.as_str(), "noon" | "midnight" | "minuit" | "midi"))
            || words.windows(2).any(|pair| {
                pair[0].parse::<u8>().is_ok_and(|hour| hour < 24)
                    && (matches!(pair[1].as_str(), "am" | "pm" | "heure" | "heures")
                        || pair[1].len() == 2
                            && pair[1].parse::<u8>().is_ok_and(|minute| minute < 60))
            })
            || words.iter().any(|word| {
                word.split_once('h').is_some_and(|(hour, minute)| {
                    hour.parse::<u8>().is_ok_and(|h| h < 24)
                        && (minute.is_empty() || minute.parse::<u8>().is_ok_and(|m| m < 60))
                })
            });
        has_time
            && has_identifier
            && quantity
            && self.required.iter().all(|key| {
                body.contains(key)
                    || *key == "price"
                        && words.windows(2).any(|pair| {
                            pair[0].parse::<u64>().is_ok()
                                && matches!(
                                    pair[1].as_str(),
                                    "euros" | "euro" | "eur" | "usd" | "dollars" | "pounds" | "gbp"
                                )
                        })
            })
    }
}

/// Extra safeguards for semantic matches, which can have no shared words.
pub fn semantic_guard(query: &[String], body: &[String]) -> bool {
    let has = |words: &[String], keys: &[&str]| words.iter().any(|w| keys.contains(&w.as_str()));
    if month(query).is_none()
        && query
            .iter()
            .any(|q| matches!(q.parse::<u16>(), Ok(1900..=2100)) && !body.contains(q))
    {
        return false;
    }
    if has(query, &["téléphone", "phone", "mobile"])
        && has(query, &["number", "numéro"])
        && !body
            .iter()
            .any(|w| w.bytes().filter(u8::is_ascii_digit).count() >= 2)
    {
        return false;
    }
    true
}

pub fn tentative_penalty(query: &[String], words: &[String]) -> f32 {
    let tentative = [
        "draft",
        "provisional",
        "tentative",
        "brouillon",
        "provisoire",
        "ébauche",
        "unconfirmed",
    ];
    let confirmed = [
        "approved",
        "confirmed",
        "replacing",
        "final",
        "validé",
        "validée",
        "confirmé",
        "confirmée",
        "retenu",
        "retenue",
    ];
    let has =
        |input: &[String], keys: &[&str]| input.iter().any(|word| keys.contains(&word.as_str()));
    if !has(query, &tentative) && has(words, &tentative) && !has(words, &confirmed) {
        0.12
    } else {
        0.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terms;
    #[test]
    fn requested_values_need_evidence() {
        let query = terms("What time does the pool open");
        let question = Evidence::new(&query);
        assert!(question.score(&terms("pool open at 9:30"), 1.).1);
        assert!(!question.score(&terms("pool open in April"), 1.).1);
        let id = terms("exact shipment reference");
        assert!(
            Evidence::new(&id)
                .score(&terms("shipment reference R53"), 1.)
                .1
        );
        assert!(
            !Evidence::new(&id)
                .score(&terms("shipment reference in receipt"), 1.)
                .1
        );
    }
    #[test]
    fn meal_phrases_and_counts() {
        let query = terms("breakfast menu");
        assert!(
            Evidence::new(&query)
                .score(&terms("menu du petit déjeuner"), 1.)
                .1
        );
        assert!(
            !Evidence::new(&query)
                .score(&terms("menu du déjeuner"), 1.)
                .1
        );
        let count = terms("how many rooms upstairs");
        assert!(!Evidence::new(&count).score(&terms("rooms upstairs"), 1.).1);
        assert!(
            Evidence::new(&count)
                .score(&terms("ten rooms upstairs"), 1.)
                .1
        );
    }
    #[test]
    fn lexical_variants_are_distinct_evidence() {
        let tokens = terms("Bike repair cost");
        let question = Evidence::new(&tokens);
        assert!(question.score(&terms("bicycle repair price"), 1.).1);
        assert!(!question.score(&terms("bicycle repair service"), 1.).1);
        assert!(!question.score(&terms("bike bicycle bikes"), 1.).1);
        assert!(!question.score(&terms("bicycle repair price"), 0.1).1);
    }
}
