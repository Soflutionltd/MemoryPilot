//! Authenticated, typed, SQLite-independent transfer store. A launcher owns
//! the key. It is never stored alongside the archive.
use chacha20poly1305::{
    aead::{Aead, OsRng, Payload},
    AeadCore, KeyInit, XChaCha20Poly1305, XNonce,
};
use redb::ReadableDatabase;
use redb::{Database, ReadableTableMetadata, TableDefinition};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use zeroize::Zeroizing;
mod lookup;
pub mod vault;
pub use lookup::Lookup;
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const BLOCKS: TableDefinition<u64, &[u8]> = TableDefinition::new("memorypilot-transfer-v1");

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub enum Cell {
    Null,
    Int(i64),
    RealBits(u64),
    Text(Vec<u8>),
    Blob(Vec<u8>),
}
pub type Row = Vec<Cell>;
#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub struct Relation {
    pub name: String,
    pub fields: Vec<String>,
    pub first: u64,
    pub chunks: u64,
    pub rows: u64,
    pub digest: [u8; 32],
}
pub struct Transfer {
    db: std::sync::Arc<Database>,
    key: XChaCha20Poly1305,
}
fn aad(id: u64) -> [u8; 16] {
    let mut tag = *b"MPXFER01________";
    tag[8..].copy_from_slice(&id.to_le_bytes());
    tag
}
impl Transfer {
    pub fn from_file(file: File, key: &[u8; 32]) -> Result<Self> {
        let db = Database::builder()
            .set_cache_size(8 * 1024 * 1024)
            .create_file(file)?;
        Ok(Self {
            db: std::sync::Arc::new(db),
            key: XChaCha20Poly1305::new(key.into()),
        })
    }
    fn put<T: Serialize + ?Sized>(&self, id: u64, value: &T) -> Result<()> {
        let payload = self.encrypt(&aad(id), value)?;
        let tx = self.db.begin_write()?;
        if tx
            .open_table(BLOCKS)?
            .insert(id, payload.as_slice())?
            .is_some()
        {
            return Err("Duplicate block".into());
        }
        tx.commit()?;
        Ok(())
    }
    fn encrypt<T: Serialize + ?Sized>(&self, context: &[u8], value: &T) -> Result<Vec<u8>> {
        let raw = Zeroizing::new(bincode::serialize(value)?);
        let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
        let sealed = self
            .key
            .encrypt(
                &nonce,
                Payload {
                    msg: &raw,
                    aad: context,
                },
            )
            .map_err(|_| "Encryption failed")?;
        Ok([nonce.as_slice(), sealed.as_slice()].concat())
    }
    fn read<T: serde::de::DeserializeOwned>(&self, id: u64) -> Result<T> {
        let tx = self.db.begin_read()?;
        let table = tx.open_table(BLOCKS)?;
        let value = table.get(id)?.ok_or("Missing block")?;
        self.decrypt(&aad(id), value.value())
    }
    fn decrypt<T: serde::de::DeserializeOwned>(&self, context: &[u8], bytes: &[u8]) -> Result<T> {
        if bytes.len() < 40 {
            return Err("Truncated block".into());
        }
        let raw = Zeroizing::new(
            self.key
                .decrypt(
                    XNonce::from_slice(&bytes[..24]),
                    Payload {
                        msg: &bytes[24..],
                        aad: context,
                    },
                )
                .map_err(|_| "Invalid authentication tag")?,
        );
        Ok(bincode::deserialize(&raw)?)
    }
    pub fn append(
        &self,
        first: u64,
        name: String,
        fields: Vec<String>,
        rows: impl Iterator<Item = Result<Row>>,
    ) -> Result<Relation> {
        if first == 0 || fields.is_empty() {
            return Err("Invalid relation".into());
        }
        let mut batch = Vec::new();
        let mut digest = Sha256::new();
        let (mut size, mut count, mut chunks) = (0, 0, 0);
        for row in rows {
            let row = row?;
            if row.len() != fields.len() {
                return Err("Column count mismatch".into());
            }
            let raw = Zeroizing::new(bincode::serialize(&row)?);
            digest.update(raw.as_slice());
            count += 1;
            size += raw.len();
            batch.push(row);
            if size >= 1024 * 1024 || batch.len() == 4096 {
                self.put(first + chunks, &batch)?;
                chunks += 1;
                size = 0;
                batch.clear();
            }
        }
        if !batch.is_empty() {
            self.put(first + chunks, &batch)?;
            chunks += 1;
        }
        Ok(Relation {
            name,
            fields,
            first,
            chunks,
            rows: count,
            digest: digest.finalize().into(),
        })
    }
    pub fn seal(&self, relations: &[Relation]) -> Result<()> {
        self.put(0, relations)
    }
    pub fn manifest(&self) -> Result<Vec<Relation>> {
        let entries: Vec<Relation> = self.read(0)?;
        let mut first = 1;
        let mut names = std::collections::BTreeSet::new();
        for entry in &entries {
            if !names.insert(&entry.name) || entry.first != first {
                return Err("Ambiguous directory".into());
            }
            first = first
                .checked_add(entry.chunks)
                .ok_or("Directory overflow")?;
        }
        if self.db.begin_read()?.open_table(BLOCKS)?.len()? != first {
            return Err("Invalid block count".into());
        }
        Ok(entries)
    }
    pub fn visit(&self, relation: &Relation, mut f: impl FnMut(&Row) -> Result<()>) -> Result<()> {
        self.visit_at(relation, |_, _, row| f(row))
    }
    fn visit_at(
        &self,
        relation: &Relation,
        mut f: impl FnMut(u64, usize, &Row) -> Result<()>,
    ) -> Result<()> {
        let mut digest = Sha256::new();
        let mut rows = 0;
        use rayon::prelude::*;
        // Authenticate in bounded waves. Digest order and callbacks remain serial.
        const WAVE: usize = 6;
        for start in (0..relation.chunks).step_by(WAVE) {
            let end = start.saturating_add(WAVE as u64).min(relation.chunks);
            let read_block = |offset: u64| {
                self.read::<Vec<Row>>(relation.first + offset)
                    .map_err(|error| error.to_string())
            };
            let batches = if end - start == 1 {
                vec![read_block(start)]
            } else {
                (0..(end - start) as usize)
                    .into_par_iter()
                    .map(|index| read_block(start + index as u64))
                    .collect()
            };
            for (offset, batch) in (start..end).zip(batches) {
                for (slot, row) in batch?.into_iter().enumerate() {
                    if row.len() != relation.fields.len() {
                        return Err("Malformed row".into());
                    }
                    let raw = Zeroizing::new(bincode::serialize(&row)?);
                    digest.update(raw.as_slice());
                    rows += 1;
                    f(relation.first + offset, slot, &row)?;
                }
            }
        }
        if rows != relation.rows || digest.finalize().as_slice() != relation.digest {
            return Err("Row verification failed".into());
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parallel_visits_preserve_block_order_and_reject_digest_mismatches() -> Result<()> {
        let path = std::env::temp_dir().join(format!("mp-wave-test-{}", std::process::id()));
        let file = File::create_new(&path)?;
        std::fs::remove_file(path)?;
        let store = Transfer::from_file(file, &[7; 32])?;
        let mut relation = store.append(
            1,
            "events".into(),
            vec!["seq".into()],
            (0..30000).map(|id| Ok(vec![Cell::Int(id)])),
        )?;
        assert!(relation.chunks > 6);
        let mut next = 0;
        store.visit(&relation, |row| {
            assert!(row[0] == Cell::Int(next));
            next += 1;
            Ok(())
        })?;
        assert_eq!(next, 30000);
        relation.digest[0] ^= 1;
        assert!(store.visit(&relation, |_| Ok(())).is_err());
        Ok(())
    }
    #[test]
    fn typed_roundtrip_rejects_wrong_keys_and_rewrites() {
        let path = std::env::temp_dir().join(format!("mp-transfer-{}", std::process::id()));
        let file = File::create_new(&path).unwrap();
        let read = || {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap()
        };
        drop(file);
        let store = Transfer::from_file(read(), &[2; 32]).unwrap();
        let row = || {
            vec![
                Cell::Null,
                Cell::Int(-1),
                Cell::RealBits((-0.0f64).to_bits()),
                Cell::Text("é".as_bytes().to_vec()),
                Cell::Blob(vec![0, 255]),
            ]
        };
        let entry = store
            .append(
                1,
                "sample".into(),
                (0..5).map(|i| i.to_string()).collect(),
                std::iter::once(Ok(row())),
            )
            .unwrap();
        store.seal(&[entry]).unwrap();
        assert!(store.seal(&[]).is_err());
        drop(store);
        assert!(Transfer::from_file(read(), &[3; 32])
            .unwrap()
            .manifest()
            .is_err());
        let store = Transfer::from_file(read(), &[2; 32]).unwrap();
        store
            .visit(&store.manifest().unwrap()[0], |decoded| {
                assert!(*decoded == row());
                Ok(())
            })
            .unwrap();
        let lookup = store.lookup("sample", "3").unwrap();
        assert_eq!(
            lookup
                .visit_key("é".as_bytes(), |r| {
                    assert!(*r == row());
                    Ok(())
                })
                .unwrap(),
            1
        );
        assert_eq!(lookup.visit_key(b"missing", |_| panic!()).unwrap(), 0);
        assert!(store.lookup("sample", "0").is_err());
        assert!(store.lookup("sample", "unknown").is_err());
        drop(lookup);
        drop(store);
        std::fs::remove_file(path).unwrap();
    }
}

pub mod secrets {
    include!("../../../../crates/memorypilot-core/src/secrets/filter.rs");
}

pub mod corpus {
    include!("../../../../crates/memorypilot-core/src/corpus.rs");
}

#[cfg(feature = "verified-search")]
#[path = "../../../../crates/memorypilot-core/src/conversations/text.rs"]
pub mod speech;
#[cfg(feature = "verified-search")]
#[path = "../../../../crates/memorypilot-core/src/stemming.rs"]
pub mod stemming;

#[cfg(feature = "verified-search")]
#[path = "../../../../crates/memorypilot-core/src/facts.rs"]
pub mod facts;
#[cfg(feature = "verified-search")]
#[path = "../../../../crates/memorypilot-core/src/verify.rs"]
pub mod verify;

#[cfg(feature = "verified-search")]
pub use corpus as graph;
#[cfg(feature = "verified-search")]
#[path = "../../../../crates/memorypilot-core/src/chunker.rs"]
pub mod chunker;

#[cfg(feature = "verified-search")]
pub mod embedding {
    include!("../../../../crates/memorypilot-core/src/dot.rs");
}

#[cfg(feature = "verified-search")]
#[path = "../../../../crates/memorypilot-core/src/gc.rs"]
pub mod gc;
#[cfg(feature = "verified-search")]
#[path = "../../../../crates/memorypilot-core/src/text.rs"]
pub mod text;
