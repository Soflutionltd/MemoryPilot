//! Contrastive inference over a retrieved passage, using the existing
//! cross-encoder. Relevance logits are not entailment probabilities.
use crate::{cross::Cross, terms, Result};
use std::collections::BTreeSet;

#[derive(Debug, serde::Serialize)]
pub struct Check {
    full: f32,
    without_names: Option<f32>,
    overlap_only: Option<f32>,
    without_focus: Option<f32>,
}

impl Check {
    // Conservative veto. A low score on a translated or paraphrased
    // question alone is insufficient to reject its supporting passage.
    pub fn accepts(&self) -> bool {
        if self.full >= 3.0 || !self.without_names.is_some_and(|s| s < 0.) {
            return true;
        }
        !(self.full < 0.
            || self.overlap_only.is_some_and(|s| s >= 0.)
            || self.without_focus.is_some_and(|s| s > self.full + 1.))
    }
}

fn without_focus(query: &str) -> Option<String> {
    let words: Vec<_> = query.split_whitespace().collect();
    let boundary = words
        .iter()
        .take(6)
        .rposition(|w| {
            matches!(
                w.to_lowercase().as_str(),
                "which"
                    | "quel"
                    | "quelle"
                    | "what"
                    | "de"
                    | "of"
                    | "was"
                    | "est"
                    | "le"
                    | "la"
                    | "the"
                    | "did"
                    | "does"
                    | "is"
                    | "a"
            )
        })
        .map_or(2, |i| i + 2);
    let tail = words.get(boundary..)?;
    (tail.len() >= 2).then(|| tail.join(" "))
}

struct Controls {
    query: String,
    passage: String,
    overlap: String,
}
fn controls(query: &str, passage: &str) -> Controls {
    let names: BTreeSet<_> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .skip(1)
        .filter(|w| w.starts_with(char::is_uppercase))
        .map(str::to_lowercase)
        .collect();
    let q = terms(query);
    let body = terms(passage);
    let residual = |words: &[String]| {
        words
            .iter()
            .filter(|w| !names.contains(*w))
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" ")
    };
    let overlap = body
        .iter()
        .filter(|w| q.contains(w))
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    Controls {
        query: residual(&q),
        passage: residual(&body),
        overlap,
    }
}

pub fn check(model: &Cross, query: &str, passage: &str, cached: Option<f32>) -> Result<Check> {
    let full = match cached {
        Some(v) => v,
        None => model.score(query, passage)?,
    };
    let mut scores = Check {
        full,
        without_names: None,
        overlap_only: None,
        without_focus: None,
    };
    if full >= 3. {
        return Ok(scores);
    }
    let probes = controls(query, passage);
    if probes.query.is_empty() || probes.passage.is_empty() {
        return Ok(scores);
    }
    let residual = model.score(&probes.query, &probes.passage)?;
    scores.without_names = Some(residual);
    if residual >= 0. || full < 0. {
        return Ok(scores);
    }
    if !probes.overlap.is_empty() {
        scores.overlap_only = Some(model.score(query, &probes.overlap)?);
    }
    if scores.accepts() {
        if let Some(tail) = without_focus(query) {
            scores.without_focus = Some(model.score(&tail, passage)?);
        }
    }
    Ok(scores)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn removes_the_shared_name_from_both_sides() {
        let probes = controls(
            "Quel colis Maïa attend-elle ?",
            "Maïa attend un colis bleu.",
        );
        assert_eq!(probes.query, "quel colis attend elle");
        assert_eq!(probes.passage, "attend un colis bleu");
        assert_eq!(probes.overlap, "maïa attend colis");
        assert_eq!(
            without_focus("Quel colis Maïa attend-elle ?").as_deref(),
            Some("Maïa attend-elle ?")
        );
        assert!(without_focus("Qui ?").is_none());
    }
    #[test]
    fn weak_evidence_needs_corroboration_before_refusal() {
        let mut scores = Check {
            full: 1.,
            without_names: Some(-1.),
            overlap_only: Some(-1.),
            without_focus: None,
        };
        assert!(scores.accepts());
        scores.without_focus = Some(2.1);
        assert!(!scores.accepts());
        scores.without_focus = None;
        scores.overlap_only = Some(0.);
        assert!(!scores.accepts());
        scores.without_names = Some(0.5);
        assert!(scores.accepts());
        scores.full = -1.;
        scores.without_names = Some(-2.);
        assert!(!scores.accepts());
        scores.full = 3.;
        assert!(scores.accepts());
    }
}
