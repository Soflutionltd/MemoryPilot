//! Exact scores for externally supplied, normalized neural vectors. Keep the
//! score array in memory but stream the matrix in bounded independent ranges.
use super::{scale, Result, SIZE};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
    sync::Mutex,
};
pub struct Matrix {
    parts: Mutex<Vec<File>>,
    resident: Option<Vec<[u8; SIZE]>>,
    count: usize,
    #[cfg(feature = "native-store")]
    pub(super) hidden: std::collections::BTreeSet<usize>,
}
impl Matrix {
    pub(super) fn focused(&self, id: u64, query: &[u8]) -> Result<f32> {
        let row = self.resident_row(id as usize - 1).ok_or("Missing vector")?;
        let score = similarity(row, query, scale(query));
        if !score.is_finite() {
            return Err("Invalid neural scores".into());
        }
        Ok(score)
    }
    pub(super) fn can_focus(&self) -> bool {
        #[cfg(feature = "native-store")]
        if !self.hidden.is_empty() {
            return false;
        }
        self.resident
            .as_ref()
            .is_some_and(|rows| rows.len() >= 4096)
    }
}
fn similarity(row: &[u8], query: &[u8], qscale: f32) -> f32 {
    let dot: i32 = row[4..]
        .iter()
        .zip(&query[4..])
        .map(|(&a, &b)| a as i8 as i32 * b as i8 as i32)
        .sum();
    dot as f32 * scale(row) * qscale
}
impl Matrix {
    pub fn open(path: &Path, count: usize) -> Result<Self> {
        let mut parts = Vec::new();
        for _ in 0..4 {
            let file = File::open(path)?;
            if file.metadata()?.len() != (count * SIZE) as u64 {
                return Err("Neural index size mismatch".into());
            }
            parts.push(file);
        }
        Ok(Self {
            #[cfg(feature = "native-store")]
            hidden: Default::default(),
            parts: Mutex::new(parts),
            resident: None,
            count,
        })
    }
    pub(super) fn resident_row(&self, index: usize) -> Option<&[u8]> {
        self.resident.as_ref()?.get(index).map(|row| row.as_slice())
    }
    pub fn resident(rows: Vec<[u8; SIZE]>) -> Self {
        Self {
            count: rows.len(),
            #[cfg(feature = "native-store")]
            hidden: Default::default(),
            parts: Mutex::new(Vec::new()),
            resident: Some(rows),
        }
    }
    #[cfg(feature = "native-store")]
    pub(super) fn scratch(
        parts: Vec<File>,
        count: usize,
        hidden: std::collections::BTreeSet<usize>,
    ) -> Self {
        Self {
            parts: Mutex::new(parts),
            count,
            hidden,
            resident: None,
        }
    }
    #[cfg(feature = "native-store")]
    pub(super) fn mark(&mut self, pos: usize, archived: bool) {
        self.count = self.count.max(pos + 1);
        if archived {
            self.hidden.insert(pos);
        } else {
            self.hidden.remove(&pos);
        }
    }
    pub fn scores(&self, query: &[u8]) -> Result<Vec<f32>> {
        if let Some(rows) = &self.resident {
            let qscale = scale(query);
            return rows
                .iter()
                .map(|row| {
                    let score = similarity(row, query, qscale);
                    if score.is_finite() {
                        Ok(score)
                    } else {
                        Err("Invalid neural scores".into())
                    }
                })
                .collect();
        }
        if self.count == 0 {
            return Ok(Vec::new());
        }
        let mut scores = vec![0.0; self.count];
        let files = self.parts.lock().map_err(|_| "Neural index unavailable")?;
        let stride = self.count.div_ceil(files.len());
        std::thread::scope(|scope| -> std::io::Result<()> {
            let jobs: Vec<_> = scores
                .chunks_mut(stride)
                .zip(files.iter())
                .enumerate()
                .map(|(i, (segment, mut file))| {
                    scope.spawn(move || -> std::io::Result<()> {
                        file.seek(SeekFrom::Start((i * stride * SIZE) as u64))?;
                        let mut buf = vec![0; SIZE * 2048];
                        let qscale = scale(query);
                        for block in segment.chunks_mut(2048) {
                            let input = &mut buf[..block.len() * SIZE];
                            file.read_exact(input)?;
                            for (out, row) in block.iter_mut().zip(input.as_chunks::<SIZE>().0) {
                                *out = similarity(row, query, qscale);
                            }
                        }
                        Ok(())
                    })
                })
                .collect();
            for job in jobs {
                job.join().expect("scoped neural scan failed")?;
            }
            Ok(())
        })?;
        if scores.iter().any(|v| !v.is_finite()) {
            return Err("Invalid neural scores".into());
        }
        #[cfg(feature = "native-store")]
        for &offset in &self.hidden {
            scores[offset] = f32::NEG_INFINITY;
        }
        Ok(scores)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_streaming_across_boundaries() {
        let path = std::env::temp_dir().join(format!("recall-matrix-{}", std::process::id()));
        let mut row = [0; SIZE];
        row[..4].copy_from_slice(&0.5f32.to_le_bytes());
        row[4] = 2;
        let mut bytes = row.repeat(8211);
        for id in [0, 2048, 4106, 8210] {
            bytes[id * SIZE + 4] = (-2i8) as u8;
        }
        use std::io::Write;
        File::create_new(&path).unwrap().write_all(&bytes).unwrap();
        assert!(Matrix::open(&path, 10).is_err());
        let index = Matrix::open(&path, 8211).unwrap();
        let scores = index.scores(&row).unwrap();
        assert_eq!(scores, index.scores(&row).unwrap());
        assert_eq!(
            scores,
            Matrix::resident(bytes.as_chunks::<SIZE>().0.to_vec())
                .scores(&row)
                .unwrap()
        );
        assert_eq!(scores.iter().filter(|v| **v == -1.).count(), 4);
        assert_eq!(scores[8210], -1.);
        assert_eq!(scores[4105], 1.);
        drop(index);
        std::fs::remove_file(path).unwrap();
    }
}
