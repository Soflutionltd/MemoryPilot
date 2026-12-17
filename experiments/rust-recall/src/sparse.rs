//! Lossless sparse storage for signed hash features. Neural control vectors stay dense.
use super::{scale, Result, DIM, SIZE};
use std::io::Write;

pub fn write(out: &mut impl Write, vector: &[u8; SIZE]) -> Result<()> {
    out.write_all(&vector[..4])?;
    let count = vector[4..].iter().filter(|v| **v != 0).count();
    out.write_all(&(count as u16).to_le_bytes())?;
    for (index, &value) in vector[4..].iter().enumerate() {
        if value != 0 {
            let [lo, hi] = (index as u16).to_le_bytes();
            out.write_all(&[lo, hi, value])?;
        }
    }
    Ok(())
}

pub struct Sparse {
    bytes: Vec<u8>,
    offsets: Vec<usize>,
}

impl Sparse {
    pub fn parse(bytes: Vec<u8>, count: usize) -> Result<Self> {
        let mut offsets = Vec::with_capacity(count + 1);
        let mut start = 0;
        for _ in 0..count {
            let header = bytes.get(start..start + 6).ok_or("short sparse header")?;
            let len = u16::from_le_bytes([header[4], header[5]]) as usize;
            if len > DIM || !scale(header).is_finite() || scale(header) <= 0. {
                return Err("invalid sparse header".into());
            }
            let end = start + 6 + len * 3;
            let block = bytes.get(start + 6..end).ok_or("short sparse record")?;
            let mut next = 0;
            for &[lo, hi, value] in block.as_chunks::<3>().0 {
                let key = u16::from_le_bytes([lo, hi]) as usize;
                if key < next || key >= DIM || value == 0 {
                    return Err("invalid sparse entry".into());
                }
                next = key + 1;
            }
            offsets.push(start);
            start = end;
        }
        if start != bytes.len() {
            return Err("trailing sparse bytes".into());
        }
        offsets.push(start);
        Ok(Self { bytes, offsets })
    }
    pub fn similarity(&self, index: usize, query: &[u8]) -> f32 {
        let row = &self.bytes[self.offsets[index]..self.offsets[index + 1]];
        let dot: i32 = row[6..]
            .as_chunks::<3>()
            .0
            .iter()
            .map(|&[lo, hi, value]| {
                let key = u16::from_le_bytes([lo, hi]) as usize;
                value as i8 as i32 * query[4 + key] as i8 as i32
            })
            .sum();
        dot as f32 * scale(row) * scale(query)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_scores_and_invalid_offsets() {
        let query = crate::encode("bilingual lecture");
        let mut bytes = Vec::new();
        let rows = [
            crate::encode(""),
            crate::encode("lecture"),
            crate::encode("a different concept"),
        ];
        for row in &rows {
            write(&mut bytes, row).unwrap();
        }
        let index = Sparse::parse(bytes.clone(), rows.len()).unwrap();
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(index.similarity(i, &query), crate::scan(row, &query)[0].0);
        }
        assert!(Sparse::parse(bytes.clone(), 2).is_err());
        bytes[13] = 255;
        assert!(Sparse::parse(bytes, 3).is_err());
    }
}
