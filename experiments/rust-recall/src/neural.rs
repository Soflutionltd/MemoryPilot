//! Dense vectors: the encoder is given by the host, their storage is here.
use super::{Result, DIM};
use sha2::{Digest, Sha256};
use std::path::Path;

/// The embedding model of the host. It knows its own input format: a query
/// and a stored document are not encoded alike.
pub trait Encoder: Send + Sync {
    fn query(&self, text: &str) -> std::result::Result<Vec<f32>, String>;
    fn document(&self, text: &str) -> std::result::Result<Vec<f32>, String>;
}

/// The embedding model MemoryPilot ships, for the standalone tools.
#[cfg(feature = "local-encoder")]
struct Shipped;
#[cfg(feature = "local-encoder")]
impl Encoder for Shipped {
    fn query(&self, text: &str) -> std::result::Result<Vec<f32>, String> {
        memorypilot_core::embedding::embed_query(text)
    }
    fn document(&self, text: &str) -> std::result::Result<Vec<f32>, String> {
        memorypilot_core::embedding::embed_text(text)
    }
}

#[cfg(feature = "local-encoder")]
pub fn local() -> Result<Box<dyn Encoder>> {
    memorypilot_core::embedding::prefetch()?;
    Ok(Box::new(Shipped))
}

#[cfg(not(feature = "local-encoder"))]
pub fn local() -> Result<Box<dyn Encoder>> {
    Err("Built without the local-encoder feature".into())
}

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

pub fn documents() -> Result<()> {
    use std::io::{BufRead, BufReader, Write};
    let model = local()?;
    let mut vectors = Vec::new();
    for line in BufReader::new(std::fs::File::open("notes")?).lines() {
        let text = line?;
        if text.trim().is_empty() {
            return Err("Empty fixture document".into());
        }
        vectors.extend_from_slice(&quantize(&model.document(&text)?)?);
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
    fn quantization_rejects_bad_vectors() {
        assert!(quantize(&[f32::NAN; DIM]).is_err());
        assert!(quantize(&[0.; DIM]).is_err());
        let mut v = [1.; DIM];
        v[0] = -1.;
        let packed = quantize(&v).unwrap();
        assert_eq!(packed[4] as i8, -127);
        assert_eq!(packed[5], 127);
    }
}
