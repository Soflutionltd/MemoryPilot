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
        if !has_time_anchor(query, passage) {
            return Ok(None);
        }
        Ok(Some(EvidenceHit {
            index,
            start: support.start,
            end: support.end,
        }))
    }
}

// An incident description alone is not evidence of when it occurred.
// This conservative gate only affects the additional live citation.
fn has_time_anchor(query: &str, passage: &str) -> bool {
    let question = terms(query);
    if !matches!(question.first().map(String::as_str), Some("when" | "quand"))
        && !question.starts_with(&terms("quel jour"))
        && !question.starts_with(&terms("what day"))
    {
        return true;
    }
    let words = terms(passage);
    let anchor="today tomorrow yesterday hier aujourd demain midi minuit noon midnight morning evening matin soir lundi mardi mercredi jeudi vendredi samedi dimanche monday tuesday wednesday thursday friday saturday sunday before after avant après dès until during pendant lorsque whenever";
    words.iter().any(|word| {
        MONTHS.iter().any(|(en, fr)| word == en || word == fr)
            || anchor.split_whitespace().any(|w| w == word)
            || matches!(word.parse::<u16>(), Ok(1000..=9999))
            || word
                .split_once('h')
                .is_some_and(|(hour, minute)| valid_clock(hour, minute))
    }) || passage
        .split(|c: char| !c.is_ascii_digit() && c != ':' && c != '/')
        .any(|piece| {
            piece
                .split_once(':')
                .is_some_and(|(hour, minute)| valid_clock(hour, minute))
                || piece.split_once('/').is_some_and(|(day, month)| {
                    matches!(day.parse::<u8>(), Ok(1..=31))
                        && matches!(month.parse::<u8>(), Ok(1..=12))
                })
        })
}

fn valid_clock(hour: &str, minute: &str) -> bool {
    matches!(hour.parse::<u8>(), Ok(0..=23))
        && (minute.is_empty() || (minute.len() == 2 && matches!(minute.parse::<u8>(), Ok(0..=59))))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn time_questions_need_a_temporal_reference() {
        assert!(!has_time_anchor(
            "Quand le vélo sera-t-il réparé ?",
            "Depuis la chute, le vélo reste à l’atelier."
        ));
        assert!(!has_time_anchor(
            "Quand le vélo sera-t-il réparé ?",
            "Le vélo est à l’atelier."
        ));
        assert!(!has_time_anchor("When will the gate open?", "Use gate 12."));
        assert!(has_time_anchor(
            "Quand ouvre la mairie ?",
            "Le lundi à 8h30."
        ));
        assert!(has_time_anchor(
            "When does the workshop open?",
            "It opens at 10:15."
        ));
        assert!(has_time_anchor("When is the break?", "After the vote."));
        assert!(has_time_anchor("Where is the bike?", "In the workshop."));
    }
}
