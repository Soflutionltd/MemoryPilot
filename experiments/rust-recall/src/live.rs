//! Run the verified e6c1eaa path over a single authorized snapshot.
//! Only the model weights survive a call. No on-disk index or global ID map.
use super::*;

pub struct VerifiedEngine {
    encoder: neural::Model,
    ranker: cross::Cross,
}

#[derive(Debug)]
pub struct EvidenceHit {
    pub index: usize,
    pub start: usize,
    pub end: usize,
}

impl VerifiedEngine {
    pub fn open(encoder: &Path, tokenizer: &Path, weights: &Path) -> Result<Self> {
        Ok(Self {
            encoder: neural::Model::open(encoder)?,
            ranker: cross::Cross::open(tokenizer, weights)?,
        })
    }

    pub fn verify(
        &self,
        query: &str,
        candidates: &[(&str, Option<&[f32]>)],
    ) -> Result<Option<EvidenceHit>> {
        if candidates.is_empty() {
            return Ok(None);
        }
        if candidates.len() > 10 || query.len() > 4096 || query.trim().is_empty() {
            return Err("Invalid verified search window".into());
        }
        let mut rows = Vec::with_capacity(candidates.len());
        let mut schema = Schema::builder();
        let body = schema.add_text_field("body", TEXT);
        let key = schema.add_u64_field("key", FAST);
        let index = Index::create_in_ram(schema.build());
        let mut writer = index.writer_with_num_threads(1, 16_000_000)?;
        let db = Database::builder()
            .set_cache_size(1024 * 1024)
            .create_with_backend(redb::backends::InMemoryBackend::new())?;
        let tx = db.begin_write()?;
        {
            let mut docs = tx.open_table(TEXTS)?;
            for (position, &(text, vector)) in candidates.iter().enumerate() {
                if text.trim().is_empty() || text.len() > 65536 {
                    return Err("Unsupported verified document length".into());
                }
                let id = position as u64 + 1;
                docs.insert(id, text)?;
                writer.add_document(doc!(body=>text,key=>id))?;
                rows.push(match vector {
                    Some(values) => neural::quantize(values)?,
                    None => neural::quantize(&self.encoder.encode(&format!("Document: {text}"))?)?,
                });
            }
        }
        tx.commit()?;
        writer.commit()?;
        writer.wait_merging_threads()?;
        let engine = Engine {
            reader: index.reader()?,
            parser: QueryParser::for_index(&index, vec![body]),
            db,
            vectors: Vectors::Neural(semantic::Matrix::resident(rows)),
        };
        let vector = neural::quantize(&self.encoder.encode(&format!("Query: {query}"))?)?;
        let outcome = engine.search(query, &vector, Some(&self.ranker), true)?;
        if outcome.abstain {
            return Ok(None);
        }
        let support = outcome.support.ok_or("Missing verified passage")?;
        let index = outcome
            .top
            .first()
            .and_then(|id| id.checked_sub(1))
            .ok_or("Missing verified document")? as usize;
        let passage = candidates
            .get(index)
            .and_then(|(text, _)| text.get(support.start..support.end))
            .ok_or("Invalid verified passage")?;
        if passage.trim().is_empty() {
            return Err("Empty verified passage".into());
        }
        Ok(Some(EvidenceHit {
            index,
            start: support.start,
            end: support.end,
        }))
    }
}
