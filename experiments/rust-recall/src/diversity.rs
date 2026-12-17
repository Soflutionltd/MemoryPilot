//! Group overlapping passages by shared four-word spans, never by tied scores.
use rustc_hash::{FxHashMap, FxHashSet};
use std::hash::{Hash, Hasher};

#[derive(Default)]
pub struct Overlap {
    counts: FxHashMap<u64, usize>,
    spans: FxHashMap<u64, Vec<u64>>,
}
impl Overlap {
    pub fn add(&mut self, id: u64, words: &[String]) {
        let mut spans = Vec::new();
        for window in words.windows(4) {
            let mut fingerprint = rustc_hash::FxHasher::default();
            window.hash(&mut fingerprint);
            spans.push(fingerprint.finish());
        }
        spans.sort_unstable();
        spans.dedup();
        for key in &spans {
            *self.counts.entry(*key).or_default() += 1;
        }
        self.spans.insert(id, spans);
    }
    pub fn crowd(&self, id: u64) -> usize {
        self.spans[&id]
            .iter()
            .map(|key| self.counts[key])
            .max()
            .unwrap_or(1)
    }
    pub fn penalty(&self, id: u64) -> f32 {
        // Mild downweighting only for large families of near-duplicates.
        let n = self.crowd(id);
        (0.045 * (n as f32 / 4.).ln()).clamp(0., 0.18)
    }
    pub fn shortlist(&self, ranked: &[(f32, u64, bool)]) -> Vec<(f32, u64, bool)> {
        let mut seen = FxHashSet::default();
        let mut chosen = Vec::with_capacity(4);
        let mut reserve = Vec::with_capacity(4);
        for &row in ranked {
            let spans = &self.spans[&row.1];
            if spans
                .iter()
                .any(|key| self.counts[key] > 4 && seen.contains(key))
            {
                if reserve.len() < 4 {
                    reserve.push(row);
                }
                continue;
            }
            seen.extend(spans.iter().copied());
            chosen.push(row);
            if chosen.len() == 4 {
                break;
            }
        }
        chosen.extend(reserve.into_iter().take(4 - chosen.len()));
        chosen
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn text_repetitions_do_not_hide_distinct_evidence() {
        let mut overlap = super::Overlap::default();
        let mut rows = Vec::new();
        for id in 1..=8 {
            overlap.add(
                id,
                &crate::terms(&format!("Meeting starts at noon in room {id}")),
            );
            rows.push((0.7, id, true));
        }
        overlap.add(9, &crate::terms("The new time is earlier"));
        rows.push((0.7, 9, true));
        assert!(overlap.penalty(1) > 0.);
        assert_eq!(overlap.penalty(9), 0.);
        let picks = overlap.shortlist(&rows);
        assert_eq!(picks.len(), 4);
        assert_eq!(picks[0].1, 1);
        assert_eq!(picks[1].1, 9);
    }
}
