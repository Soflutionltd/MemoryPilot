//! Run the verified e6c1eaa path over a single authorized snapshot.
//! Indexes belong to an authorized session, never to a global ID map.
use super::*;

pub struct SearchIndex {
    engine: Engine,
    model: std::sync::Arc<()>,
}
impl SearchIndex {
    pub fn built_by(&self, engine: &VerifiedEngine) -> bool {
        std::sync::Arc::ptr_eq(&self.model, &engine.identity)
    }
    pub fn quantized_row(&self, index: usize) -> Option<&[u8]> {
        match &self.engine.vectors {
            Vectors::Neural(matrix) => matrix.resident_row(index),
            _ => None,
        }
    }
}
#[derive(Clone)]
pub struct RankedEvidence {
    pub positions: Vec<usize>,
    pub passage: Option<EvidenceHit>,
    /// Set exactly when `passage` is missing.
    pub refusal: Option<Refusal>,
    /// Candidates turned down, by rule.
    pub rejected: BTreeMap<&'static str, usize>,
}
pub struct VerifiedEngine {
    identity: std::sync::Arc<()>,
    encoder: neural::Model,
    ranker: cross::Cross,
}

#[derive(Debug, Clone)]
pub struct EvidenceHit {
    pub index: usize,
    pub start: usize,
    pub end: usize,
}

impl VerifiedEngine {
    pub fn open(encoder: &Path, tokenizer: &Path, weights: &Path) -> Result<Self> {
        std::thread::scope(|scope| {
            let model = std::thread::Builder::new()
                .name("recall-encoder".into())
                .spawn_scoped(scope, || {
                    neural::Model::open(encoder).map_err(|error| error.to_string())
                })?;
            let ranker = cross::Cross::open(tokenizer, weights);
            let encoder = model
                .join()
                .map_err(|_| "Encoder initialization panicked")??;
            Ok(Self {
                identity: std::sync::Arc::new(()),
                encoder,
                ranker: ranker?,
            })
        })
    }

    pub fn document_vector(&self, document: &str) -> Result<Vec<u8>> {
        if document.trim().is_empty() || document.len() > 65536 {
            return Err("Invalid document".into());
        }
        Ok(neural::quantize(&self.encoder.encode(&format!("Document: {document}"))?)?.to_vec())
    }
    pub fn query_vector(&self, query: &str) -> Result<Vec<u8>> {
        if query.trim().is_empty() || query.len() > 4096 {
            return Err("Invalid search text".into());
        }
        Ok(neural::quantize(&self.encoder.encode(&format!("Query: {query}"))?)?.to_vec())
    }
    pub fn verify(
        &self,
        query: &str,
        candidates: &[(&str, Option<&[f32]>)],
    ) -> Result<Option<EvidenceHit>> {
        Ok(self.verify_explained(query, candidates)?.passage)
    }
    /// [`Self::verify`], with the rule behind a refusal.
    pub fn verify_explained(
        &self,
        query: &str,
        candidates: &[(&str, Option<&[f32]>)],
    ) -> Result<RankedEvidence> {
        if candidates.is_empty() {
            return Ok(RankedEvidence {
                positions: Vec::new(),
                passage: None,
                refusal: Some(Refusal::NotFound),
                rejected: BTreeMap::new(),
            });
        }
        if candidates.len() > 10 || query.len() > 4096 || query.trim().is_empty() {
            return Err("Invalid verified search window".into());
        }
        let index = self.build_index(
            candidates
                .iter()
                .map(|&(body, embedding)| (body, embedding.map(neural::quantize))),
        )?;
        self.search_index(&index, query)
    }
    /// Input must already be filtered to one authorized snapshot.
    pub fn index_quantized<'a>(
        &self,
        documents: impl IntoIterator<Item = (&'a str, Option<&'a [u8]>)>,
    ) -> Result<SearchIndex> {
        self.build_index(documents.into_iter().map(|(body, vector)| {
            (
                body,
                vector.map(|bytes| {
                    Self::validate_embedding(bytes)?;
                    Ok(bytes.try_into()?)
                }),
            )
        }))
    }
    fn build_index<'a>(
        &self,
        candidates: impl IntoIterator<Item = (&'a str, Option<Result<[u8; SIZE]>>)>,
    ) -> Result<SearchIndex> {
        let mut rows = Vec::new();
        let mut bodies = Vec::new();
        let mut missing = Vec::new();
        for (text, vector) in candidates {
            if text.trim().is_empty() || text.len() > 65536 {
                return Err("Unsupported verified document length".into());
            }
            bodies.push(text);
            if let Some(vector) = vector {
                rows.push(vector?);
            } else {
                missing.push((rows.len(), text));
                rows.push([0; SIZE]);
            }
        }
        Self::assemble(self, bodies, rows, missing)
    }
    fn validate_embedding(bytes: &[u8]) -> Result<()> {
        if bytes.len() != SIZE
            || !scale(bytes).is_finite()
            || scale(bytes) <= 0.
            || !bytes[4..].iter().any(|b| *b != 0)
        {
            return Err("Invalid stored embedding".into());
        }
        Ok(())
    }
    /// Take ownership of a single authorized snapshot without duplicating its vectors.
    pub fn index_owned_quantized(
        &self,
        documents: &str,
        rows: Vec<[u8; SIZE]>,
    ) -> Result<SearchIndex> {
        let bodies: Vec<_> = documents.lines().collect();
        if bodies.len() != rows.len() {
            return Err("Document count mismatch".into());
        }
        for (text, row) in bodies.iter().zip(&rows) {
            if text.trim().is_empty() || text.len() > 65536 {
                return Err("Unsupported verified document length".into());
            }
            Self::validate_embedding(row)?;
        }
        self.assemble(bodies, rows, Vec::new())
    }
    fn assemble(
        &self,
        bodies: Vec<&str>,
        mut rows: Vec<[u8; SIZE]>,
        missing: Vec<(usize, &str)>,
    ) -> Result<SearchIndex> {
        let workers = std::thread::available_parallelism()?.get().min(3);
        std::thread::scope(|scope| -> Result<SearchIndex> {
            let jobs = missing
                .chunks(missing.len().div_ceil(workers).max(1))
                .map(|chunk| {
                    scope.spawn(move || {
                        chunk
                            .iter()
                            .map(|&(i, text)| {
                                self.encoder
                                    .encode(&format!("Document: {text}"))
                                    .and_then(|v| neural::quantize(&v))
                                    .map(|v| (i, v))
                                    .map_err(|e| e.to_string())
                            })
                            .collect::<std::result::Result<Vec<_>, String>>()
                    })
                })
                .collect::<Vec<_>>();
            let mut schema = Schema::builder();
            let body = schema.add_text_field("body", TEXT);
            let key = schema.add_u64_field("key", FAST);
            let index = Index::create_in_ram(schema.build());
            let threads = if bodies.len() >= 4096 { workers } else { 1 };
            let mut writer = index.writer_with_num_threads(threads, threads * 16_000_000)?;
            let build_db = || -> Result<Database> {
                let db = Database::builder()
                    .set_cache_size(1024 * 1024)
                    .create_with_backend(redb::backends::InMemoryBackend::new())?;
                let tx = db.begin_write()?;
                {
                    let mut docs = tx.open_table(TEXTS)?;
                    for (position, &text) in bodies.iter().enumerate() {
                        let id = position as u64 + 1;
                        docs.insert(id, text)?;
                    }
                }
                tx.commit()?;
                Ok(db)
            };
            let database = (threads > 1)
                .then(|| scope.spawn(move || build_db().map_err(|error| error.to_string())));
            for (position, &text) in bodies.iter().enumerate() {
                writer.add_document(doc!(body=>text,key=>position as u64+1))?;
            }
            writer.commit()?;
            let db = match database {
                Some(job) => job.join().map_err(|_| "Document storage stopped")??,
                None => build_db()?,
            };
            writer.wait_merging_threads()?;
            for job in jobs {
                for (i, v) in job.join().map_err(|_| "Document encoder stopped")?? {
                    rows[i] = v;
                }
            }
            let engine = Engine {
                reader: index.reader()?,
                parser: QueryParser::for_index(&index, vec![body]),
                db,
                vectors: Vectors::Neural(semantic::Matrix::resident(rows)),
            };
            Ok(SearchIndex {
                engine,
                model: self.identity.clone(),
            })
        })
    }
    pub fn search_index(&self, index: &SearchIndex, query: &str) -> Result<RankedEvidence> {
        if query.trim().is_empty() || query.len() > 4096 {
            return Err("Invalid search text".into());
        }
        if !index.built_by(self) {
            return Err("Index belongs to another model instance".into());
        }
        let engine = &index.engine;
        let encode = || neural::quantize(&self.encoder.encode(&format!("Query: {query}"))?);
        // Only overlap independent inference on an immutable authorized snapshot.
        let mut candidates = Vec::new();
        if matches!(&engine.vectors,Vectors::Neural(matrix) if matrix.can_focus()) {
            let searcher = engine.reader.searcher();
            let keys = engine.verified_anchors(query, &searcher)?;
            let ids = entities::focused_ids(&keys, &searcher)?;
            if !ids.is_empty() && ids.len() <= 4 {
                let tx = engine.db.begin_read()?;
                let table = tx.open_table(TEXTS)?;
                for id in ids {
                    let text = table
                        .get(id)?
                        .ok_or("Missing candidate")?
                        .value()
                        .to_owned();
                    candidates.push((0., id, false, text));
                }
            }
        }
        let mut scores = BTreeMap::new();
        let vector = if candidates.is_empty() {
            encode()?
        } else {
            std::thread::scope(|scope| -> Result<_> {
                let embedding = scope.spawn(|| encode().map_err(|error| error.to_string()));
                let mut keys: Vec<_> = candidates
                    .iter()
                    .map(|row| (row.1, 0, row.3.len()))
                    .collect();
                // Reuse a passage score only for the exact byte range later selected.
                if candidates.len() <= 2 {
                    let tokens = terms(query);
                    for i in 0..candidates.len() {
                        let (_, id, _, text) = &candidates[i];
                        if let Some(span) = proof::locate_query(query, &tokens, text)
                            .filter(|s| s.needs_contrast() && (s.start != 0 || s.end != text.len()))
                        {
                            let part = text
                                .get(span.start..span.end)
                                .ok_or("Invalid partial evidence")?;
                            keys.push((*id, span.start, span.end));
                            candidates.push((0., *id, false, part.to_owned()));
                        }
                    }
                }
                let logits = self.ranker.batch(query, &candidates)?;
                scores.extend(keys.into_iter().zip(logits));
                Ok(embedding.join().map_err(|_| "Query encoder stopped")??)
            })?
        };
        let outcome = engine.search_prepared(query, &vector, Some(&self.ranker), true, &scores)?;
        let positions = outcome
            .top
            .iter()
            .map(|id| id.checked_sub(1).map(|p| p as usize).ok_or("Invalid rank"))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut ranked = RankedEvidence {
            positions,
            passage: None,
            refusal: outcome.refusal,
            rejected: outcome.rejected,
        };
        if outcome.abstain {
            return Ok(ranked);
        }
        let support = outcome.support.ok_or("Missing verified passage")?;
        let index = *ranked
            .positions
            .first()
            .ok_or("Missing verified document")?;
        let tx = engine.db.begin_read()?;
        let table = tx.open_table(TEXTS)?;
        let value = table.get(index as u64 + 1)?.ok_or("Invalid selection")?;
        let passage = value
            .value()
            .get(support.start..support.end)
            .ok_or("Invalid verified passage")?;
        if passage.trim().is_empty() {
            return Err("Empty verified passage".into());
        }
        if has_time_anchor(query, passage) {
            ranked.passage = Some(EvidenceHit {
                index,
                start: support.start,
                end: support.end,
            });
        } else {
            ranked.refusal = Some(Refusal::NoTimeAnchor);
        }
        Ok(ranked)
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
    let anchor="today tomorrow yesterday hier aujourd demain midi minuit noon midnight morning evening matin soir lundi mardi mercredi jeudi vendredi samedi dimanche monday tuesday wednesday thursday friday saturday sunday dès until during pendant lorsque whenever";
    words.windows(2).any(|pair| {
        matches!(pair[0].as_str(), "before" | "after" | "avant" | "après")
            && !matches!(
                pair[1].as_str(),
                "il" | "elle" | "it" | "he" | "she" | "they" | "nous" | "on"
            )
    }) || words.iter().enumerate().any(|(i, word)| {
        MONTHS.iter().any(|(en, fr)| word == en || word == fr)
            || anchor.split_whitespace().any(|w| w == word)
            || matches!(word.parse::<u16>(), Ok(1000..=2999))
                && (i == 0
                    || !matches!(
                        words[i - 1].as_str(),
                        "port" | "code" | "pin" | "id" | "numéro" | "number"
                    ))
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
    fn identifiers_do_not_date_an_event() {
        assert!(!has_time_anchor(
            "Quand a eu lieu le transfert ?",
            "Avant, il utilisait le port 2024."
        ));
        assert!(has_time_anchor(
            "Quand a eu lieu le transfert ?",
            "En 2024 sur le port 8080."
        ));
    }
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
