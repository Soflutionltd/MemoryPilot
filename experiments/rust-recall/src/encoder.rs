//! Local static encoder learned from unlabeled document vectors, never query
//! texts or relevance labels. A compact alternative to a transformer.
use super::{scale, terms, Result, DIM, SIZE};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufReader, Read};

#[derive(Default)]
pub(super) struct Encoder {
    sums: BTreeMap<String, (u32, Vec<f32>)>,
    documents: u32,
}

impl Encoder {
    pub(super) fn fit(count: usize) -> Result<Self> {
        let mut corpus =
            BufReader::new(File::open("head.bin")?.chain(File::open("synthetic.bin")?));
        let mut model = Self::default();
        for _ in 0..count {
            let mut size = [0; 4];
            corpus.read_exact(&mut size)?;
            let bytes = u32::from_le_bytes(size) as usize;
            if !(1..=65536).contains(&bytes) {
                return Err("invalid training record".into());
            }
            let mut text = vec![0; bytes];
            corpus.read_exact(&mut text)?;
            let mut vector = [0; SIZE];
            corpus.read_exact(&mut vector)?;
            model.observe(std::str::from_utf8(&text)?, &vector);
        }
        Ok(model)
    }

    fn observe(&mut self, text: &str, vector: &[u8; SIZE]) {
        self.documents += 1;
        let weight = scale(vector);
        for term in terms(text).into_iter().collect::<BTreeSet<_>>() {
            let (freq, sum) = self.sums.entry(term).or_insert_with(|| (0, vec![0.; DIM]));
            *freq += 1;
            // Keep exact document frequencies, but cap the work per feature.
            if *freq <= 256 {
                for (value, &component) in sum.iter_mut().zip(&vector[4..]) {
                    *value += weight * component as i8 as f32;
                }
            }
        }
    }

    pub(super) fn encode(&self, text: &str) -> [u8; SIZE] {
        let mut projection = [0.0f32; DIM];
        for token in terms(text) {
            if let Some((freq, sum)) = self.sums.get(&token) {
                let idf = ((1. + self.documents as f32) / (1. + *freq as f32)).ln();
                let factor = idf / (*freq).min(256) as f32;
                for (v, w) in projection.iter_mut().zip(sum) {
                    *v += w * factor;
                }
            }
        }
        let peak = projection
            .iter()
            .map(|value| value.abs())
            .fold(0.0f32, f32::max);
        let mut blob = [0; SIZE];
        if peak == 0. {
            return blob;
        }
        let norm = projection.iter().map(|v| v * v).sum::<f32>().sqrt();
        let factor = peak / 127.;
        blob[..4].copy_from_slice(&(factor / norm).to_le_bytes());
        for (byte, v) in blob[4..].iter_mut().zip(projection) {
            *byte = (v / factor).round() as i8 as u8;
        }
        blob
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn associates_distinct_terms_via_their_document() {
        let mut model = Encoder::default();
        model.observe("blue azul", &crate::encode("ocean"));
        model.observe("green verde", &crate::encode("forest"));
        assert_eq!(model.encode("azul"), model.encode("blue"));
        assert_ne!(model.encode("azul"), model.encode("green"));
        assert_eq!(model.encode("unknown"), [0; SIZE]);
    }
}
