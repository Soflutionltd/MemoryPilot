//! Fixed CPU architecture for deepset/minilm-uncased-squad2.
//! Uses only verified, local weights. No model code or graph execution.
use crate::{neural::verified, Result};
use ndarray::{s, Array2, ArrayView2};
use std::collections::HashMap;
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

const WIDTH: usize = 384;
const HEAD: usize = 32;
type Matrix = Array2<f32>;
pub struct Reader {
    vocab: HashMap<String, usize>,
    tensors: HashMap<String, Vec<f32>>,
}
struct Piece {
    id: usize,
    start: usize,
    end: usize,
}
#[derive(serde::Serialize, Debug)]
pub struct Answer {
    pub start: usize,
    pub end: usize,
    pub margin: f32,
}

fn pieces(vocab: &HashMap<String, usize>, text: &str) -> Vec<Piece> {
    let mut result = Vec::new();
    let mut word = Vec::new();
    let flush = |word: &mut Vec<(char, usize, usize)>, out: &mut Vec<Piece>| {
        if word.is_empty() {
            return;
        }
        let checkpoint = out.len();
        let mut i = 0;
        while i < word.len() {
            let found = (i + 1..=word.len().min(100)).rev().find_map(|end| {
                let mut key = if i == 0 {
                    String::new()
                } else {
                    String::from("##")
                };
                key.extend(word[i..end].iter().map(|v| v.0));
                vocab.get(&key).map(|id| (*id, end))
            });
            let Some((id, end)) = found else {
                out.truncate(checkpoint);
                out.push(Piece {
                    id: 100,
                    start: word[0].1,
                    end: word[word.len() - 1].2,
                });
                break;
            };
            out.push(Piece {
                id,
                start: word[i].1,
                end: word[end - 1].2,
            });
            i = end;
        }
        word.clear();
    };
    for (offset, c) in text.char_indices() {
        if c.is_whitespace() {
            flush(&mut word, &mut result);
            continue;
        }
        if c.is_control() {
            continue;
        }
        let punct =
            c.is_ascii_punctuation() || matches!(c, '’' | '«' | '»' | '“' | '”' | '–' | '—' | '…');
        if punct {
            flush(&mut word, &mut result);
        }
        for letter in c.to_lowercase().nfd().filter(|ch| !is_combining_mark(*ch)) {
            word.push((letter, offset, offset + c.len_utf8()));
        }
        if punct {
            flush(&mut word, &mut result);
        }
    }
    flush(&mut word, &mut result);
    result
}

fn attention(q: &Matrix, k: &Matrix, v: &Matrix) -> Matrix {
    let mut out = Matrix::zeros(q.dim());
    for first in (0..WIDTH).step_by(HEAD) {
        let section = s![.., first..first + HEAD];
        let mut scores = q.slice(section).dot(&k.slice(section).t());
        for mut row in scores.rows_mut() {
            let max = row.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            row.mapv_inplace(|x| ((x - max) / (HEAD as f32).sqrt()).exp());
            let total = row.sum();
            row /= total;
        }
        out.slice_mut(section)
            .assign(&scores.dot(&v.slice(section)));
    }
    out
}

fn decode(logits: &Matrix, context: &[Piece], offset: usize) -> Result<Option<Answer>> {
    if logits.iter().any(|v| !v.is_finite()) {
        return Err("non-finite QA output".into());
    }
    let null = logits[[0, 0]] + logits[[0, 1]];
    let mut best = None;
    let mut margin = f32::NEG_INFINITY;
    for (i, start) in context.iter().enumerate() {
        for (j, end) in context.iter().enumerate().skip(i).take(30) {
            let score = logits[[offset + i, 0]] + logits[[offset + j, 1]] - null;
            if score > margin {
                margin = score;
                best = Some(Answer {
                    start: start.start,
                    end: end.end,
                    margin,
                });
            }
        }
    }
    Ok(best)
}

impl Reader {
    pub fn local() -> Result<Self> {
        let dir = std::path::PathBuf::from(std::env::var("RECALL_QA_DIR")?);
        let vocab = verified(
            &dir.join("vocab.txt"),
            231508,
            "07eced375cec144d27c900241f3e339478dec958f92fddbc551f295c992038a3",
        )?;
        let vocab = std::str::from_utf8(&vocab)?
            .lines()
            .enumerate()
            .map(|(i, w)| (w.to_owned(), i))
            .collect();
        let raw = verified(
            &dir.join("model.safetensors"),
            133466376,
            "240478c7251d5e55be35feb47177054b960259b9328af662ea3cee87ce9755a6",
        )?;
        let base = 8 + u64::from_le_bytes(raw[..8].try_into()?) as usize;
        let header: HashMap<String, serde_json::Value> = serde_json::from_slice(&raw[8..base])?;
        let mut tensors = HashMap::new();
        for (name, meta) in header {
            if name == "__metadata__" {
                continue;
            }
            if meta["dtype"] != "F32" {
                return Err("unexpected QA tensor type".into());
            }
            let [from, to]: [usize; 2] = serde_json::from_value(meta["data_offsets"].clone())?;
            let values = raw[base + from..base + to]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|v| f32::from_le_bytes(*v))
                .collect();
            tensors.insert(name, values);
        }
        Ok(Self { vocab, tensors })
    }
    fn dense(&self, input: &Matrix, name: &str) -> Matrix {
        let bias = &self.tensors[&format!("{name}.bias")];
        let weights = ArrayView2::from_shape(
            (bias.len(), input.ncols()),
            &self.tensors[&format!("{name}.weight")],
        )
        .expect("pinned linear layer");
        let mut out = input.dot(&weights.t());
        out += &ndarray::ArrayView1::from(bias);
        out
    }
    fn norm(&self, state: &mut Matrix, name: &str) {
        let bias = &self.tensors[&format!("{name}.bias")];
        let scale = &self.tensors[&format!("{name}.weight")];
        for mut row in state.rows_mut() {
            let mean = row.sum() / WIDTH as f32;
            let var = row.iter().map(|x| (x - mean).powi(2)).sum::<f32>() / WIDTH as f32;
            let inv = (var + 1e-12).sqrt().recip();
            for (i, x) in row.iter_mut().enumerate() {
                *x = (*x - mean) * inv * scale[i] + bias[i];
            }
        }
    }
    pub fn read(&self, question: &str, body: &str) -> Result<Option<Answer>> {
        let q = pieces(&self.vocab, question);
        let context = pieces(&self.vocab, body);
        if q.is_empty() || context.is_empty() {
            return Ok(None);
        }
        let start = q.len() + 2;
        if start + context.len() + 1 > 512 {
            return Err("QA input exceeds 512 tokens".into());
        }
        let ids = std::iter::once(101)
            .chain(q.iter().map(|v| v.id))
            .chain([102])
            .chain(context.iter().map(|v| v.id))
            .chain([102]);
        let mut state = Matrix::zeros((start + context.len() + 1, WIDTH));
        let word = &self.tensors["bert.embeddings.word_embeddings.weight"];
        let pos = &self.tensors["bert.embeddings.position_embeddings.weight"];
        let segment = &self.tensors["bert.embeddings.token_type_embeddings.weight"];
        for (i, id) in ids.enumerate() {
            for j in 0..WIDTH {
                state[[i, j]] = word[id * WIDTH + j]
                    + pos[i * WIDTH + j]
                    + segment[usize::from(i >= start) * WIDTH + j];
            }
        }
        self.norm(&mut state, "bert.embeddings.LayerNorm");
        for i in 0..12 {
            let layer = format!("bert.encoder.layer.{i}");
            let project =
                |name: &str| self.dense(&state, &format!("{layer}.attention.self.{name}"));
            let heads = attention(&project("query"), &project("key"), &project("value"));
            state += &self.dense(&heads, &format!("{layer}.attention.output.dense"));
            self.norm(&mut state, &format!("{layer}.attention.output.LayerNorm"));
            let mut hidden = self.dense(&state, &format!("{layer}.intermediate.dense"));
            hidden
                .mapv_inplace(|x| 0.5 * x * (1. + libm::erff(x * std::f32::consts::FRAC_1_SQRT_2)));
            state += &self.dense(&hidden, &format!("{layer}.output.dense"));
            self.norm(&mut state, &format!("{layer}.output.LayerNorm"));
        }
        decode(&self.dense(&state, "qa_outputs"), &context, start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wordpiece_offsets_are_original_bytes() {
        let vocab = HashMap::from([("cafe".into(), 10), ("##s".into(), 11), ("!".into(), 12)]);
        let text = "  Cafés! arbre";
        let result = pieces(&vocab, text);
        assert_eq!(
            result.iter().map(|p| p.id).collect::<Vec<_>>(),
            [10, 11, 12, 100]
        );
        assert_eq!(&text[result[0].start..result[1].end], "Cafés");
        assert_eq!(&text[result[3].start..result[3].end], "arbre");
    }
    #[test]
    fn null_competes_only_with_ordered_context_spans() {
        let mut logits = ndarray::arr2(&[[3., 3.], [99., 99.], [0., 4.], [5., 0.], [99., 99.]]);
        let tokens = pieces(&HashMap::new(), "one two");
        let span = decode(&logits, &tokens, 2).unwrap().unwrap();
        assert_eq!((span.start, span.end, span.margin), (4, 7, -1.));
        logits[[2, 1]] = f32::NAN;
        assert!(decode(&logits, &tokens, 2).is_err());
    }
}
