//! Single-sequence forward pass for the pinned 8-bit EuroBERT retrieval export.
//! No ONNX interpreter. File offsets are valid only for the verified revision.
use super::{bpe::ByteLevelBpe, Result, DIM};
use ndarray::{s, Array2};
use sha2::{Digest, Sha256};
use std::path::Path;
const LAYERS: usize = 12;
const WIDTH: usize = 64;
const BLOCK: usize = 32;
const EMBEDDING: usize = 2_173_952;
const PROJECTIONS: usize = 116_065_280;
const LAYER_SIZE: usize = 10_911_744;
const NORM: usize = 2_100_224;
const WEIGHT_HASH: &str = "ee7870eb143a7353be08b33f79992a51de3e32b41f684ccd82953a710c2f2f9c";
const TOKEN_HASH: &str = "98d4a1d32152d6cedf85b5e88f3b205106dca1fe72aaab34e0ac13c238421069";

pub(crate) fn verified(path: &Path, len: usize, hash: &str) -> Result<Vec<u8>> {
    if path.metadata()?.len() != len as u64 {
        return Err("Unexpected model file length".into());
    }
    let bytes = std::fs::read(path)?;
    use std::fmt::Write;
    let mut actual = String::new();
    for byte in Sha256::digest(&bytes) {
        write!(&mut actual, "{byte:02x}")?;
    }
    if bytes.len() != len || actual != hash {
        return Err("Model checksum mismatch".into());
    }
    Ok(bytes)
}
fn float(bytes: &[u8], start: usize) -> f32 {
    f32::from_le_bytes(
        bytes[start..start + 4]
            .try_into()
            .expect("verified fixed layout"),
    )
}
fn decode(bytes: &[u8], size: usize, first: usize, out: &mut [f32]) {
    let blocks = size / BLOCK;
    for (i, dst) in out.as_chunks_mut::<BLOCK>().0.iter_mut().enumerate() {
        let index = i + first / BLOCK;
        let scale = float(bytes, size + 4 * index);
        let zero = bytes[size + 4 * blocks + index] as f32;
        for (x, &q) in dst.iter_mut().zip(&bytes[index * BLOCK..][..BLOCK]) {
            *x = (q as f32 - zero) * scale;
        }
    }
}
fn project(weights: &mut &[u8], input: &Array2<f32>, rows: usize) -> Array2<f32> {
    let size = input.ncols() * rows;
    use rayon::prelude::*;
    let (packed, tail) = weights.split_at(size + 5 * (size / BLOCK));
    *weights = tail;
    // Partition output channels only. Every dot product keeps its original
    // reduction order and the packed scales stay relative to the whole layer.
    let mut output = Array2::zeros((rows, input.nrows()));
    let stripe = 192;
    output
        .as_slice_mut()
        .expect("contiguous output")
        .par_chunks_mut(stripe * input.nrows())
        .enumerate()
        .for_each(|(i, chunk)| {
            let width = chunk.len() / input.nrows();
            let mut mat = Array2::zeros((width, input.ncols()));
            decode(
                packed,
                size,
                i * stripe * input.ncols(),
                mat.as_slice_mut().expect("contiguous weights"),
            );
            let mut target = ndarray::ArrayViewMut2::from_shape((width, input.nrows()), chunk)
                .expect("projection stripe");
            ndarray::linalg::general_mat_mul(
                1.,
                input,
                &mat.t(),
                0.,
                &mut target.view_mut().reversed_axes(),
            );
        });
    output.reversed_axes().as_standard_layout().into_owned()
}
fn norm(input: &Array2<f32>, bytes: &[u8]) -> Array2<f32> {
    let mut result = input.clone();
    for mut row in result.rows_mut() {
        let scale = (row.dot(&row) / DIM as f32 + 1e-5).sqrt().recip();
        for (i, x) in row.iter_mut().enumerate() {
            *x *= float(bytes, i * 4) * scale;
        }
    }
    result
}
fn rotary(hidden: &mut Array2<f32>, bytes: &[u8]) {
    for (pos, mut row) in hidden.rows_mut().into_iter().enumerate() {
        for head in row
            .as_slice_mut()
            .expect("contiguous row")
            .as_chunks_mut::<WIDTH>()
            .0
        {
            for i in 0..WIDTH / 2 {
                let offset = (pos * WIDTH / 2 + i) * 4;
                let c = float(bytes, 3072 + offset);
                let s = float(bytes, 1051648 + offset);
                let (a, b) = (head[i], head[i + WIDTH / 2]);
                head[i] = a * c - b * s;
                head[i + WIDTH / 2] = a * s + b * c;
            }
        }
    }
}
fn attention(q: Array2<f32>, k: Array2<f32>, v: Array2<f32>) -> Array2<f32> {
    let mut output = Array2::zeros(q.raw_dim());
    for start in (0..DIM).step_by(WIDTH) {
        let range = s![.., start..start + WIDTH];
        let mut logits = q.slice(range).dot(&k.slice(range).t());
        for mut row in logits.rows_mut() {
            let max = row.fold(f32::NEG_INFINITY, |a, &b| a.max(b));
            row.mapv_inplace(|x| ((x - max) * 0.125).exp());
            row /= row.sum();
        }
        output.slice_mut(range).assign(&logits.dot(&v.slice(range)));
    }
    output
}

pub struct Model {
    bytes: Vec<u8>,
    tokenizer: ByteLevelBpe,
}
impl Model {
    pub fn open(root: &Path) -> Result<Self> {
        std::thread::scope(|scope| {
            let tensors = std::thread::Builder::new()
                .name("recall-encoder-weights".into())
                .spawn_scoped(scope, || {
                    verified(
                        &root.join("onnx/model_quantized.onnx_data"),
                        247_006_208,
                        WEIGHT_HASH,
                    )
                    .map_err(|error| error.to_string())
                })?;
            let tokens = verified(&root.join("tokenizer.json"), 17_210_235, TOKEN_HASH)?;
            let tokenizer = ByteLevelBpe::from_bytes(&tokens)?;
            let bytes = tensors
                .join()
                .map_err(|_| "Encoder weights initialization panicked")??;
            Ok(Self { bytes, tokenizer })
        })
    }
    pub fn encode(&self, text: &str) -> Result<Vec<f32>> {
        let ids = self.tokenizer.encode(text, 512);
        let mut residual = Array2::zeros((ids.len(), DIM));
        for (id, mut row) in ids.into_iter().zip(residual.rows_mut()) {
            if id >= 128256 {
                return Err("Token outside embedding table".into());
            }
            decode(
                &self.bytes[EMBEDDING..],
                128256 * DIM,
                id as usize * DIM,
                row.as_slice_mut().expect("contiguous token"),
            );
        }
        let mut hidden = norm(&residual, &self.bytes);
        for layer in 0..LAYERS {
            let mut weights = &self.bytes[PROJECTIONS + layer * LAYER_SIZE..];
            let mut q = project(&mut weights, &hidden, DIM);
            let mut k = project(&mut weights, &hidden, DIM);
            let v = project(&mut weights, &hidden, DIM);
            rotary(&mut q, &self.bytes);
            rotary(&mut k, &self.bytes);
            residual += &project(&mut weights, &attention(q, k, v), DIM);
            let offset = NORM + layer * DIM * 8;
            hidden = norm(&residual, &self.bytes[offset..]);
            let mut gate = project(&mut weights, &hidden, DIM * 4);
            gate.mapv_inplace(|v| v / (1. + (-v).exp()));
            gate *= &project(&mut weights, &hidden, DIM * 4);
            residual += &project(&mut weights, &gate, DIM);
            hidden = norm(&residual, &self.bytes[offset + DIM * 4..]);
        }
        let last = hidden.row(hidden.nrows() - 1);
        let length = (last.dot(&last) + 1e-6).sqrt();
        if !length.is_finite() || length <= 0.001 {
            return Err("Invalid embedding".into());
        }
        Ok(last.iter().map(|x| x / length).collect())
    }
}

pub fn quantize(values: &[f32]) -> Result<[u8; super::SIZE]> {
    let peak = values.iter().map(|x| x.abs()).fold(0.0, f32::max);
    if values.len() != DIM || peak == 0. || !values.iter().all(|v| v.is_finite()) {
        return Err("Invalid neural vector".into());
    }
    let mut blob = [0u8; super::SIZE];
    let unit = peak / 127.;

    for (out, &v) in blob[4..].iter_mut().zip(values) {
        let q = (v / unit).round() as i8;

        *out = q as u8;
    }
    blob[..4].copy_from_slice(&unit.to_le_bytes());
    Ok(blob)
}

pub fn local() -> Result<Model> {
    Model::open(Path::new(&std::env::var("RECALL_JINA_DIR")?))
}

pub fn documents() -> Result<()> {
    use std::io::{BufRead, BufReader, Write};
    let model = local()?;
    let mut vectors = Vec::new();
    for line in BufReader::new(std::fs::File::open("notes")?).lines() {
        let text = line?;
        if text.trim().is_empty() {
            return Err("Empty fixture document".into());
        }
        vectors.extend_from_slice(&quantize(&model.encode(&format!("Document: {text}"))?)?);
    }
    if vectors.is_empty() {
        return Err("Empty input".into());
    }
    std::fs::File::create_new("vectors")?.write_all(&vectors)?;
    Ok(())
}

/// Refuse the default hash fixture in the neural lane.
pub fn check_header() -> Result<()> {
    use std::io::{BufReader, Read};
    let mut head = BufReader::new(std::fs::File::open("head.bin")?);
    let mut vectors = BufReader::new(std::fs::File::open("vectors")?);
    let mut count = 0;
    while !std::io::BufRead::fill_buf(&mut head)?.is_empty() {
        let mut size = [0; 4];
        head.read_exact(&mut size)?;
        let len = u32::from_le_bytes(size);
        if !(1..=65536).contains(&len) {
            return Err("Invalid neural header".into());
        }
        let mut text = vec![0; len as usize];
        head.read_exact(&mut text)?;
        let mut packed = [0; super::SIZE];
        let mut expected = [0; super::SIZE];
        head.read_exact(&mut packed)?;
        vectors.read_exact(&mut expected)?;
        if packed != expected {
            return Err("Neural document vectors do not match".into());
        }
        count += 1;
    }
    if count == 0 || !std::io::BufRead::fill_buf(&mut vectors)?.is_empty() {
        return Err("Wrong neural header count".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn striped_projection_matches_full_decode() {
        for (columns, rows) in [(DIM, DIM), (4 * DIM, DIM), (DIM, DIM * 4)] {
            let size = rows * columns;
            let mut packed = (0..size + 5 * size / BLOCK)
                .map(|i| (i % 251) as u8)
                .collect::<Vec<_>>();
            for chunk in packed[size..size + size / BLOCK * 4].chunks_mut(4) {
                chunk.copy_from_slice(&0.01_f32.to_le_bytes());
            }
            let input = Array2::from_shape_fn((11, columns), |(i, j)| ((i + j) % 19) as f32 / 19.);
            let mut mat = Array2::zeros((rows, columns));
            decode(&packed, size, 0, mat.as_slice_mut().unwrap());
            let mut bytes = packed.as_slice();
            assert_eq!(project(&mut bytes, &input, rows), input.dot(&mat.t()));
            assert!(bytes.is_empty());
        }
    }
    #[test]
    fn signed_blocks_and_offsets() {
        let mut bytes = vec![5; 64];
        bytes.extend(0.5f32.to_le_bytes());
        bytes.extend(2f32.to_le_bytes());
        bytes.extend([7, 3]);
        let mut row = [0.; 32];
        decode(&bytes, 64, 0, &mut row);
        assert_eq!(row, [-1.; 32]);
        decode(&bytes, 64, 32, &mut row);
        assert_eq!(row, [4.; 32]);
    }
    #[test]
    fn quantization_rejects_bad_vectors() {
        assert!(quantize(&[f32::NAN; DIM]).is_err());
        assert!(quantize(&[0.; DIM]).is_err());
        let mut v = [1.; DIM];
        v[0] = -1.;
        let packed = quantize(&v).unwrap();
        assert_eq!(packed[4] as i8, -127);
        assert_eq!(packed[5], 127);
    }
    #[test]
    fn uniform_attention_averages_values() {
        let q = Array2::zeros((2, DIM));
        let mut v = q.clone();
        v.row_mut(1).fill(4.);
        assert_eq!(attention(q.clone(), q, v), Array2::from_elem((2, DIM), 2.));
    }
}
