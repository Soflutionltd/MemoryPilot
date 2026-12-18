//! Single-pair Rust implementation of the pinned Horizon mmBERT-small export.
//! Only the token table is quantized. No arbitrary model graph is evaluated.
use crate::{neural::verified, pair::SentencePieceBpe, Result};
use ndarray::{s, Array2, ArrayView2, Axis};
use std::path::Path;
const D: usize = 384;
const H: usize = 64;
const LAYERS: usize = 22;
const TABLE: usize = 169_351_680;
const FREQUENCY: [u32; 32] = [
    1065353216, 1060112954, 1056054303, 1051098369, 1046804782, 1042117749, 1037601972, 1033169251,
    1028443341, 1024251131, 1019326489, 1015361742, 1010249151, 1006366088, 1001209182, 997081655,
    992204554, 987845829, 983233351, 978655971, 974293759, 969509587, 965384062, 960404320,
    956502639, 951337936, 947383206, 942308328, 938113023, 933313500, 928890672, 924351565,
];
pub struct Cross {
    tokenizer: SentencePieceBpe,
    weights: Vec<f32>,
    table: Vec<u8>,
}
fn gelu(v: f32) -> f32 {
    v * 0.5 * (1. + libm::erff(v * std::f32::consts::FRAC_1_SQRT_2))
}
fn projection(input: &Array2<f32>, weights: &mut &[f32], width: usize) -> Array2<f32> {
    let (mat, tail) = weights.split_at(input.ncols() * width);
    *weights = tail;
    let weights =
        ArrayView2::from_shape((input.ncols(), width), mat).expect("fixed projection layout");
    if input.nrows() < 24 || width < 64 {
        return input.dot(&weights);
    }
    // Distribute independent token rows without changing reduction order.
    use rayon::prelude::*;
    let mut out = Array2::zeros((input.nrows(), width));
    let chunk = if input.nrows() < 96 { 16 } else { 64 };
    out.as_slice_mut()
        .expect("contiguous projection")
        .par_chunks_mut(chunk * width)
        .enumerate()
        .for_each(|(i, part)| {
            let first = i * chunk;
            let len = part.len() / width;
            let mut dst =
                ndarray::ArrayViewMut2::from_shape((len, width), part).expect("token rows");
            ndarray::linalg::general_mat_mul(
                1.,
                &input.slice(s![first..first + len, ..]),
                &weights,
                0.,
                &mut dst,
            );
        });
    out
}
fn normalize(input: &Array2<f32>, weight: &[f32]) -> Array2<f32> {
    let mut normalized = input.clone();
    for mut row in normalized.rows_mut() {
        let mean = row.sum() / D as f32;
        row -= mean;
        let inv = (row.dot(&row) / D as f32 + 1e-5).sqrt().recip();
        for (v, w) in row.iter_mut().zip(weight) {
            *v *= inv * w;
        }
    }
    normalized
}
fn heads(mut qkv: Array2<f32>, local: bool, angles: &[[(f32, f32); 32]]) -> Array2<f32> {
    for (mut row, rotation) in qkv.rows_mut().into_iter().zip(angles) {
        for head in row.as_slice_mut().expect("contiguous QKV")[..2 * D]
            .as_chunks_mut::<H>()
            .0
        {
            for (i, &(sine, cosine)) in rotation.iter().enumerate() {
                let (a, b) = (head[i], head[i + 32]);
                head[i] = a * cosine - b * sine;
                head[i + 32] = b * cosine + a * sine;
            }
        }
    }
    let mut joined = Array2::zeros((qkv.nrows(), D));
    for i in (0..D).step_by(H) {
        let q = qkv.slice(s![.., i..i + H]);
        let k = qkv.slice(s![.., D + i..D + i + H]);
        let v = qkv.slice(s![.., 2 * D + i..2 * D + i + H]);
        let mut scores = q.dot(&k.t());
        for (pos, mut row) in scores.rows_mut().into_iter().enumerate() {
            if local {
                for (j, s) in row.iter_mut().enumerate() {
                    if j.abs_diff(pos) > 64 {
                        *s = f32::NEG_INFINITY;
                    }
                }
            }
            let max = row.fold(f32::NEG_INFINITY, |a, &b| a.max(b));
            row.mapv_inplace(|v| ((v - max) * 0.125).exp());
            row /= row.sum();
        }
        joined.slice_mut(s![.., i..i + H]).assign(&scores.dot(&v));
    }
    joined
}
// Decode aligned blocks directly into their final allocation. Hash the bytes
// actually consumed so that no second full model image is needed.
fn load_weights(path: &Path) -> Result<(Vec<f32>, Vec<u8>)> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    const SIZE: usize = 267_655_680;
    let mut file = std::fs::File::open(path)?;
    if file.metadata()?.len() != SIZE as u64 {
        return Err("Unexpected reranker length".into());
    }
    let mut hash = Sha256::new();
    let mut weights = Vec::with_capacity(TABLE / 4);
    let mut scratch = vec![0; 65536];
    while weights.len() < TABLE / 4 {
        let n = (TABLE - weights.len() * 4).min(scratch.len());
        let chunk = &mut scratch[..n];
        file.read_exact(chunk)?;
        hash.update(&*chunk);
        weights.extend(
            chunk
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b)),
        );
    }
    let mut table = vec![0; SIZE - TABLE];
    file.read_exact(&mut table)?;
    hash.update(&table);
    use std::fmt::Write;
    let mut checksum = String::new();
    for byte in hash.finalize() {
        write!(&mut checksum, "{byte:02x}")?;
    }
    if file.read(&mut [0])? != 0
        || checksum != "85fdf5d27d1ef0cbb2e3766f1c63a809fa7915283238bc40f89dde9a86d6466e"
    {
        return Err("Reranker checksum mismatch".into());
    }
    Ok((weights, table))
}
impl Cross {
    pub fn local() -> Result<Self> {
        Self::open(
            Path::new(&std::env::var("RECALL_RANK_TOKENIZER")?),
            Path::new(&std::env::var("RECALL_RANK_WEIGHTS")?),
        )
    }
    pub fn open(tokenizer_path: &Path, weights_path: &Path) -> Result<Self> {
        std::thread::scope(|scope| {
            let tensors = std::thread::Builder::new()
                .name("recall-rank-weights".into())
                .spawn_scoped(scope, || {
                    load_weights(weights_path).map_err(|error| error.to_string())
                })?;
            let tokens = verified(
                tokenizer_path,
                34363439,
                "7925f638b5444897efe3b4608eed56c1652f0ed39c2662c8302de1bc264c6088",
            )?;
            let tokenizer = SentencePieceBpe::from_bytes(&tokens)?;
            drop(tokens);
            let (weights, table) = tensors
                .join()
                .map_err(|_| "Rank weights initialization panicked")??;
            Ok(Self {
                tokenizer,
                weights,
                table,
            })
        })
    }
    pub fn score(&self, query: &str, document: &str) -> Result<f32> {
        let ids = self.tokenizer.encode_pair(query, document, 512);
        let n = ids.len();
        let angles: Vec<_> = (0..n)
            .map(|pos| FREQUENCY.map(|bits| (pos as f32 * f32::from_bits(bits)).sin_cos()))
            .collect();
        let mut state = Array2::zeros((n, D));
        for (id, mut row) in ids.iter().zip(state.rows_mut()) {
            if *id >= 256000 {
                return Err("Invalid reranker token".into());
            }
            for (v, b) in row.iter_mut().zip(&self.table[*id as usize * D..]) {
                *v = (*b as f32 - 128.) * f32::from_bits(0x3b271bf2);
            }
        }
        let norm = |a: &Array2<f32>, i: usize| normalize(a, &self.weights[i * D..][..D]);
        let mut matrices = &self.weights[46 * D..];
        state = norm(&state, 0);
        for layer in 0..LAYERS {
            let qkv = if layer == 0 {
                projection(&state, &mut matrices, 3 * D)
            } else {
                projection(&norm(&state, 2 * layer), &mut matrices, 3 * D)
            };
            state += &projection(&heads(qkv, layer % 3 != 0, &angles), &mut matrices, D);
            let mut ff = projection(&norm(&state, 2 * layer + 1), &mut matrices, D * 6);
            let (mut gate, up) = ff.view_mut().split_at(Axis(1), D * 3);
            gate.zip_mut_with(&up, |a, b| *a = gelu(*a) * b);
            state += &projection(&gate.to_owned(), &mut matrices, D);
        }
        let pooled = norm(&state, 44)
            .mean_axis(Axis(0))
            .ok_or("Empty pair")?
            .insert_axis(Axis(0));
        let mut hidden = projection(&pooled, &mut matrices, D);
        hidden.mapv_inplace(gelu);
        let score =
            projection(&norm(&hidden, 45), &mut matrices, 1)[[0, 0]] + f32::from_bits(0xb949808e);
        if !score.is_finite() {
            return Err("Non-finite reranker logit".into());
        }
        Ok(score)
    }
}
impl Cross {
    pub fn batch(&self, query: &str, candidates: &[(f32, u64, bool, String)]) -> Result<Vec<f32>> {
        std::thread::scope(|scope| {
            let jobs: Vec<_> = candidates
                .iter()
                .map(|c| scope.spawn(move || self.score(query, &c.3).map_err(|e| e.to_string())))
                .collect();
            jobs.into_iter()
                .map(|job| Ok(job.join().map_err(|_| "Reranker worker failed")??))
                .collect()
        })
    }
}

// Do not let an uncalibrated logit overrule an established match by
// itself. Allow larger corrections when retrieval is already uncertain.
pub fn adjustment(logit: f32, strong_lead: bool) -> f32 {
    if strong_lead {
        0.01 * (logit / 2.).tanh()
    } else {
        0.03 * logit.clamp(-8., 8.)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parallel_projection_preserves_every_row() {
        let input = Array2::from_shape_fn((157, D), |(i, j)| ((i * 3 + j) % 17) as f32 / 17.);
        let weights = Array2::from_shape_fn((D, 128), |(i, j)| ((i + j * 7) % 29) as f32 / 29.);
        let expected = input.dot(&weights);
        let mut packed = weights.as_slice().unwrap();
        assert_eq!(projection(&input, &mut packed, 128), expected);
        assert!(packed.is_empty());
        for len in [23, 24, 31, 32, 63, 95, 96] {
            let short = input.slice(s![..len, ..]).to_owned();
            let mut view = weights.as_slice().unwrap();
            assert_eq!(projection(&short, &mut view, 128), short.dot(&weights));
            assert!(view.is_empty());
        }
    }
    #[test]
    fn bounded_correction() {
        assert!(adjustment(8., true) - adjustment(-8., true) <= 0.02);
        assert!(adjustment(4., false) > adjustment(4., true));
        assert!(adjustment(-1., true) < adjustment(1., true));
    }
    #[test]
    fn activation_and_mask() {
        assert_eq!(gelu(0.), 0.);
        assert!((gelu(1.) - 0.8413447).abs() < 1e-6);
        let mut input = Array2::zeros((66, 3 * D));
        input[[65, 2 * D]] = 66.;
        let angles = vec![[(0., 1.); 32]; 66];
        let local = heads(input.clone(), true, &angles);
        assert_eq!(local[[0, 0]], 0.);
        assert!((local[[1, 0]] - 1.).abs() < 1e-5);
        assert!((local[[65, 0]] - 66. / 65.).abs() < 1e-5);
        assert!((heads(input, false, &angles)[[0, 0]] - 1.).abs() < 1e-5);
    }
}
