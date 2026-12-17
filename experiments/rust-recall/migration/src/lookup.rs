//! Private offline lookups. Keep offsets in RAM and open only matching blocks.
//! These are internal storage primitives, never an authorization boundary.
use super::*;
use std::collections::BTreeMap;

pub struct Lookup<'a> {
    store: &'a Transfer,
    column: usize,
    offsets: BTreeMap<Vec<u8>, Vec<(u64, usize)>>,
}

impl Transfer {
    pub fn lookup(&self, name: &str, field: &str) -> Result<Lookup<'_>> {
        let relation = self
            .manifest()?
            .into_iter()
            .find(|r| r.name == name)
            .ok_or("Unknown table")?;
        let column = relation
            .fields
            .iter()
            .position(|f| f == field)
            .ok_or("Unknown column")?;
        let mut offsets = BTreeMap::<Vec<u8>, Vec<(u64, usize)>>::new();
        self.visit_at(&relation, |block, slot, row| {
            let Cell::Text(key) = &row[column] else {
                return Err("Expected text identifier".into());
            };
            if key.is_empty() {
                return Err("Empty identifier".into());
            }
            offsets.entry(key.clone()).or_default().push((block, slot));
            Ok(())
        })?;
        Ok(Lookup {
            store: self,
            column,
            offsets,
        })
    }
}
impl Lookup<'_> {
    pub fn keys(&self) -> impl Iterator<Item = &[u8]> {
        self.offsets.keys().map(Vec::as_slice)
    }
    pub fn visit_key(
        &self,
        key: &[u8],
        mut visit: impl FnMut(&Row) -> Result<()>,
    ) -> Result<usize> {
        let Some(locations) = self.offsets.get(key) else {
            return Ok(0);
        };
        for group in locations.chunk_by(|a, b| a.0 == b.0) {
            let batch: Vec<Row> = self.store.read(group[0].0)?;
            for &(_, slot) in group {
                let row = batch.get(slot).ok_or("Invalid location")?;
                if !matches!(row.get(self.column),Some(Cell::Text(id)) if id == key) {
                    return Err("Identifier mismatch".into());
                }
                visit(row)?;
            }
        }
        Ok(locations.len())
    }
}
