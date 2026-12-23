//! Isolated retrieval experiment. The dense encoder comes from the host; nothing
//! else depends on MemoryPilot, SQLite, ONNX Runtime or the network.
mod live;
#[cfg(feature = "native-store")]
pub mod native;
pub use live::{EvidenceHit, RankedEvidence, SearchIndex, VerifiedEngine};
mod answer;
mod attributes;
mod calendar;
mod contrast;
mod cross;
mod diversity;
mod encoder;
mod entities;
mod evidence;
#[path = "../fixture.rs"]
mod fixture;
mod neural;
pub use neural::{local as local_encoder, Encoder};
mod pair;
mod proof;
mod reader;
mod refusal;
pub use refusal::Refusal;
mod relations;
mod semantic;
mod sparse;
mod timeline;
use redb::{Database, ReadableDatabase, TableDefinition};
use serde_json::json;
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{BufReader, BufWriter, Read, Write},
    path::Path,
    time::Instant,
};
use tantivy::{
    collector::TopDocs,
    doc,
    query::QueryParser,
    schema::{Schema, FAST, TEXT},
    Index,
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const TEXTS: TableDefinition<u64, &str> = TableDefinition::new("documents");
const DIM: usize = 768;
const SIZE: usize = DIM + 4;

fn terms(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| s.chars().count() > 1 || s.as_bytes().first().is_some_and(u8::is_ascii_digit))
        .map(str::to_lowercase)
        .collect()
}

// Signed feature hashing, including character trigrams for morphological overlap.
// No fitted vocabulary, external weights, query labels or model downloads.
fn encode(text: &str) -> [u8; SIZE] {
    let mut features = [0i32; DIM];
    let mut add = |bytes: &[u8], weight: i32| {
        let hash = bytes.iter().fold(0xcbf29ce484222325u64, |acc, &byte| {
            (acc ^ byte as u64).wrapping_mul(1099511628211)
        });
        features[hash as usize % DIM] += if hash >> 63 == 0 { weight } else { -weight };
    };
    for token in terms(text) {
        add(token.as_bytes(), 4);
        for triple in token.as_bytes().windows(3) {
            add(triple, 1);
        }
    }
    let mut blob = [0u8; SIZE];
    let mut norm = 0.0f32;
    for (out, value) in blob[4..].iter_mut().zip(features) {
        let v = value.clamp(-127, 127);
        norm += (v * v) as f32;
        *out = v as i8 as u8;
    }
    blob[..4].copy_from_slice(&norm.max(1.0).sqrt().recip().to_le_bytes());
    blob
}
fn scale(blob: &[u8]) -> f32 {
    f32::from_le_bytes(blob[..4].try_into().expect("fixed vector header"))
}

fn build(dir: &Path, count: usize) -> Result<()> {
    fs::create_dir(dir)?;
    let mut source = BufReader::new(File::open("head.bin")?.chain(File::open("synthetic.bin")?));
    let mut native = BufWriter::new(File::create_new(dir.join("native.sparse"))?);
    let mut shared = BufWriter::new(File::create_new(dir.join("shared.bin"))?);
    let mut schema = Schema::builder();
    let body = schema.add_text_field("body", TEXT);
    let key = schema.add_u64_field("key", FAST);
    let index = Index::create_in_dir(dir, schema.build())?;
    let mut writer = index.writer_with_num_threads(1, 64_000_000)?;
    let db = Database::create(dir.join("texts.redb"))?;
    let mut current = 1u64;
    while current <= count as u64 {
        let tx = db.begin_write()?;
        {
            let mut docs = tx.open_table(TEXTS)?;
            let end = (current + 20000).min(count as u64 + 1);
            while current < end {
                let mut length = [0u8; 4];
                source.read_exact(&mut length)?;
                let len = u32::from_le_bytes(length) as usize;
                if !(1..=65536).contains(&len) {
                    return Err("invalid document length".into());
                }
                let mut bytes = vec![0; len];
                source.read_exact(&mut bytes)?;
                let text = std::str::from_utf8(&bytes)?;
                let mut vector = [0u8; SIZE];
                source.read_exact(&mut vector)?;
                if !scale(&vector).is_finite() {
                    return Err("non-finite embedding".into());
                }
                docs.insert(current, text)?;
                writer.add_document(doc!(body=>text,key=>current))?;
                sparse::write(&mut native, &encode(text))?;
                shared.write_all(&vector)?;
                current += 1;
            }
        }
        tx.commit()?;
    }
    native.flush()?;
    shared.flush()?;
    writer.commit()?;
    writer.wait_merging_threads()?;
    fs::write(dir.join("ready"), count.to_string())?;
    Ok(())
}

fn neighbors(vectors: &[u8], query: &[u8]) -> Vec<(f32, u64)> {
    parallel(vectors.len() / SIZE, |start, end| {
        scan(&vectors[start * SIZE..end * SIZE], query)
    })
}
fn parallel(
    count: usize,
    scan_part: impl Fn(usize, usize) -> Vec<(f32, u64)> + Sync,
) -> Vec<(f32, u64)> {
    if count < 100_000 {
        return scan_part(0, count);
    }
    let stride = count.div_ceil(4);
    let scan_part = &scan_part;
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..count)
            .step_by(stride)
            .map(|start| {
                scope.spawn(move || {
                    let mut local = scan_part(start, (start + stride).min(count));
                    for (_, id) in &mut local {
                        *id += start as u64;
                    }
                    local
                })
            })
            .collect();
        let mut merged: Vec<_> = workers
            .into_iter()
            .flat_map(|task| task.join().expect("scoped vector scan failed"))
            .collect();
        merged.sort_unstable_by(order);
        merged.truncate(64);
        merged
    })
}
fn scan(vectors: &[u8], query: &[u8]) -> Vec<(f32, u64)> {
    let qscale = scale(query);
    best_scores(vectors.as_chunks::<SIZE>().0.iter().map(|vector| {
        let dot: i32 = vector[4..]
            .iter()
            .zip(&query[4..])
            .map(|(&left, &right)| left as i8 as i32 * right as i8 as i32)
            .sum();
        dot as f32 * scale(vector) * qscale
    }))
}
fn best_scores(scores: impl Iterator<Item = f32>) -> Vec<(f32, u64)> {
    best_window(scores, 64)
}
fn best_window(scores: impl Iterator<Item = f32>, limit: usize) -> Vec<(f32, u64)> {
    let mut best = Vec::with_capacity(2 * limit);
    let mut floor = f32::NEG_INFINITY;
    for (index, similarity) in scores.enumerate() {
        if similarity <= floor {
            continue;
        }
        best.push((similarity, index as u64 + 1));
        if best.len() == 2 * limit {
            best.select_nth_unstable_by(limit - 1, order);
            best.truncate(limit);
            floor = best[limit - 1].0;
        }
    }
    best.sort_unstable_by(order);
    best.truncate(limit);
    best
}
fn order(left: &(f32, u64), right: &(f32, u64)) -> std::cmp::Ordering {
    right.0.total_cmp(&left.0).then(left.1.cmp(&right.1))
}

const MONTHS: [(&str, &str); 12] = [
    ("january", "janvier"),
    ("february", "février"),
    ("march", "mars"),
    ("april", "avril"),
    ("may", "mai"),
    ("june", "juin"),
    ("july", "juillet"),
    ("august", "août"),
    ("september", "septembre"),
    ("october", "octobre"),
    ("november", "novembre"),
    ("december", "décembre"),
];
fn month(tokens: &[String]) -> Option<i32> {
    tokens.windows(2).find_map(|pair| {
        let year = pair[1]
            .parse::<i32>()
            .ok()
            .filter(|year| (1000..=9999).contains(year))?;
        let index = MONTHS
            .iter()
            .position(|&(a, b)| a == pair[0] || b == pair[0])?;
        Some(year * 12 + index as i32)
    })
}
fn period(query: &[String], body: &[String]) -> f32 {
    let Some(cutoff) = month(query) else {
        return 1.0;
    };
    let Some(date) = month(body) else {
        return 0.0;
    };
    let has = |choices: &[&str]| query.iter().any(|token| choices.contains(&token.as_str()));
    let valid = if has(&["before", "avant"]) {
        date < cutoff
    } else if has(&["since", "depuis"]) {
        date >= cutoff
    } else if has(&["after", "après"]) {
        // A named transition can occur within the boundary month.
        date > cutoff
            || (date == cutoff
                && has(&["move", "déménagement"])
                && body
                    .iter()
                    .any(|w| matches!(w.as_str(), "moved" | "move" | "déménagement")))
    } else {
        return if date == cutoff { 1.0 } else { 0.0 };
    };
    if valid {
        1.5
    } else {
        0.0
    }
}

enum Vectors {
    Dense(Vec<u8>),
    Neural(semantic::Matrix),
    Sparse(sparse::Sparse, usize),
}
struct Engine {
    reader: tantivy::IndexReader,
    parser: QueryParser,
    db: Database,
    vectors: Vectors,
}
struct SearchOutcome {
    top: Vec<u64>,
    abstain: bool,
    support: Option<proof::Support>,
    contrast: Option<contrast::Check>,
    /// Set exactly when `abstain` is.
    refusal: Option<Refusal>,
    rejected: BTreeMap<&'static str, usize>,
}
impl Engine {
    fn open(dir: &Path, mode: &str, count: usize) -> Result<Self> {
        if fs::read_to_string(dir.join("ready"))? != count.to_string() {
            return Err("uncommitted fixture".into());
        }
        let index = Index::open_in_dir(dir)?;
        let reader = index.reader()?;
        let parser = QueryParser::for_index(&index, vec![index.schema().get_field("body")?]);
        let db = if mode == "ranked" {
            Database::builder()
                .set_cache_size(32 * 1024 * 1024)
                .open(dir.join("texts.redb"))?
        } else {
            Database::open(dir.join("texts.redb"))?
        };
        let vectors = if matches!(mode, "ranked" | "neural") {
            if fs::read_to_string(dir.join("neural"))? != "memorypilot-embed-1-int8" {
                return Err("Wrong embedding space".into());
            }
            Vectors::Neural(semantic::Matrix::open(&dir.join("shared.bin"), count)?)
        } else if mode == "native" {
            Vectors::Sparse(
                sparse::Sparse::parse(fs::read(dir.join("native.sparse"))?, count)?,
                count,
            )
        } else {
            let bytes = fs::read(dir.join(format!("{mode}.bin")))?;
            if bytes.len() != count * SIZE {
                return Err("index mismatch".into());
            }
            Vectors::Dense(bytes)
        };
        if reader.searcher().num_docs() != count as u64 {
            return Err("index mismatch".into());
        }
        Ok(Self {
            reader,
            parser,
            db,
            vectors,
        })
    }
    fn search(
        &self,
        query: &str,
        vector: &[u8],
        reranker: Option<&cross::Cross>,
        verify: bool,
    ) -> Result<SearchOutcome> {
        self.search_prepared(query, vector, reranker, verify, &BTreeMap::new())
    }
    // Dictation may omit capitalization. Infer a name only from consistent
    // mid-sentence capitalization in multiple documents of this snapshot.
    fn verified_anchors(&self, query: &str, searcher: &tantivy::Searcher) -> Result<Vec<String>> {
        let explicit = entities::anchors(query, searcher)?;
        if !explicit.is_empty()
            || !matches!(&self.vectors,Vectors::Neural(matrix) if matrix.can_focus())
        {
            return Ok(explicit);
        }
        let field = searcher.schema().get_field("body")?;
        let tx = self.db.begin_read()?;
        let docs = tx.open_table(TEXTS)?;
        let mut keys = Vec::new();
        for word in terms(query).into_iter().skip(1).take(48) {
            if word.chars().count() < 4
                || !word.chars().all(char::is_alphabetic)
                || keys.contains(&word)
            {
                continue;
            }
            let count = searcher.doc_freq(&tantivy::Term::from_field_text(field, &word))?;
            if !(2..=64).contains(&count) {
                continue;
            }
            let ids = entities::focused_ids(std::slice::from_ref(&word), searcher)?;
            let mut consistent = ids.len() as u64 == count;
            for id in ids {
                let row = docs.get(id)?.ok_or("Missing document")?;
                if !entities::names(row.value()).any(|name| name == word) {
                    consistent = false;
                    break;
                }
            }
            if consistent {
                keys.push(word);
            }
        }
        Ok(keys)
    }
    fn search_prepared(
        &self,
        query: &str,
        vector: &[u8],
        reranker: Option<&cross::Cross>,
        verify: bool,
        precomputed: &BTreeMap<(u64, usize, usize), f32>,
    ) -> Result<SearchOutcome> {
        let tokens = terms(query);
        if tokens.is_empty() {
            return Ok(SearchOutcome {
                top: Vec::new(),
                abstain: true,
                support: None,
                contrast: None,
                refusal: Some(Refusal::EmptyQuery),
                rejected: BTreeMap::new(),
            });
        }
        let searcher = self.reader.searcher();
        let anchors = if reranker.is_some() && verify {
            self.verified_anchors(query, &searcher)?
        } else if reranker.is_some() && timeline::dated(&tokens) {
            entities::anchors(query, &searcher)?
        } else {
            Vec::new()
        };
        let day = if matches!(self.vectors, Vectors::Neural(_)) {
            calendar::exact_day(query, &tokens)
        } else {
            None
        };
        let evidence = evidence::Evidence::new(&tokens);
        let constraints = if reranker.is_some() {
            answer::constraints(&tokens)
        } else {
            tokens.clone()
        };
        let required = evidence::Evidence::new(&constraints);
        let mut fusion = BTreeMap::<u64, f32>::new();
        let mut neural_scores = None;
        let mut focused_scores = BTreeMap::new();
        if let Vectors::Neural(matrix) = &self.vectors {
            if verify && !anchors.is_empty() && matrix.can_focus() {
                for id in entities::focused_ids(&anchors, &searcher)? {
                    focused_scores.insert(id, matrix.focused(id, vector)?);
                    fusion.insert(id, 1. / 60.);
                }
            }
        }
        if focused_scores.is_empty() {
            let input = self.parser.parse_query(&tokens.join(" "))?;
            let lexical = searcher.search(&input, &TopDocs::with_limit(64).order_by_score())?;
            for (rank, (_, address)) in lexical.iter().enumerate() {
                let col = searcher
                    .segment_reader(address.segment_ord)
                    .fast_fields()
                    .u64("key")?;
                let id = col.first(address.doc_id).ok_or("missing id")?;
                fusion.insert(id, 1.0 / (60 + rank) as f32);
            }
            if let Some(date) = day {
                let constrained = self
                    .parser
                    .parse_query(&format!(r#"+"{date}" ({})"#, tokens.join(" ")))?;
                for (rank, (_, address)) in searcher
                    .search(&constrained, &TopDocs::with_limit(64).order_by_score())?
                    .iter()
                    .enumerate()
                {
                    let id = searcher
                        .segment_reader(address.segment_ord)
                        .fast_fields()
                        .u64("key")?
                        .first(address.doc_id)
                        .ok_or("missing id")?;
                    *fusion.entry(id).or_default() += 1. / (60 + rank) as f32;
                }
            }
            let expanded = evidence.expansion();
            if !expanded.is_empty() {
                let synonyms = self.parser.parse_query(&expanded)?;
                for (rank, (_, address)) in searcher
                    .search(&synonyms, &TopDocs::with_limit(64).order_by_score())?
                    .iter()
                    .enumerate()
                {
                    let id = searcher
                        .segment_reader(address.segment_ord)
                        .fast_fields()
                        .u64("key")?
                        .first(address.doc_id)
                        .ok_or("missing id")?;
                    *fusion.entry(id).or_default() += 0.5 / (60 + rank) as f32;
                }
            }
            let dense = match &self.vectors {
                Vectors::Dense(bytes) => neighbors(bytes, vector),
                Vectors::Neural(matrix) => {
                    let scores = matrix.scores(vector)?;
                    let mut best = best_window(
                        scores.iter().copied(),
                        if reranker.is_some() { 512 } else { 64 },
                    );
                    if reranker.is_some() {
                        // A repeated vector can otherwise occupy the entire shortlist.
                        let mut bins = vec![None; 20001];
                        for (i, &sim) in scores.iter().enumerate() {
                            if sim == f32::NEG_INFINITY {
                                continue;
                            }
                            let slot =
                                &mut bins[((sim.clamp(-1., 1.) + 1.) * 10000.).round() as usize];
                            if slot.is_none_or(|(prev, _)| sim > prev) {
                                *slot = Some((sim, i as u64 + 1));
                            }
                        }
                        let mut seen: HashSet<_> = best.iter().map(|&(_, id)| id).collect();
                        best.extend(
                            bins.into_iter()
                                .rev()
                                .flatten()
                                .filter(|(_, id)| seen.insert(*id))
                                .take(64),
                        );
                    }
                    neural_scores = Some(scores);
                    best
                }
                Vectors::Sparse(index, count) => parallel(*count, |start, end| {
                    best_scores((start..end).map(|i| index.similarity(i, vector)))
                }),
            };
            for (rank, (_, id)) in dense.iter().enumerate() {
                *fusion.entry(*id).or_default() += 1.0 / (60 + rank) as f32;
            }
        }
        let read = self.db.begin_read()?;
        let docs = read.open_table(TEXTS)?;
        let unique: HashSet<_> = tokens
            .iter()
            .filter(|term| term.chars().count() >= 3)
            .collect();
        let normalized = query.to_lowercase();

        let mut ledger = refusal::Ledger::default();
        let mut overlap = diversity::Overlap::default();
        let mut ranked = Vec::new();
        for (id, score) in fusion {
            let row = docs.get(id)?.ok_or("missing document")?;
            let body = row.value();
            if reranker.is_none() && day.is_some_and(|date| !body.contains(date)) {
                ledger.drop(score, Refusal::Date);
                continue;
            }
            let words = terms(body);
            let coverage = unique.iter().filter(|word| words.contains(word)).count() as f32
                / unique.len().max(1) as f32;
            let literal = body.to_lowercase().contains(&normalized);
            let temporal = if reranker.is_some() {
                if !(timeline::compatible(&tokens, &words)
                    || (verify
                        && (timeline::transition(&tokens, &words)
                            || timeline::historical(&tokens, body).is_some())))
                {
                    ledger.drop(score, Refusal::Date);
                    continue;
                }
                if !relations::compatible(&tokens, body) {
                    ledger.drop(score, Refusal::Relation);
                    continue;
                }
                overlap.add(id, &words);
                1.0
            } else {
                period(&tokens, &words)
            };
            if temporal < 1.0 {
                ledger.drop(score, Refusal::Date);
                continue;
            }
            let (support, confident) = evidence.score(&words, temporal);
            let priority =
                support + score * (1.0 + coverage) * temporal + if literal { 1000.0 } else { 0.0 };
            let (priority, confident) = if let Some(similarity) = focused_scores
                .get(&id)
                .copied()
                .or_else(|| neural_scores.as_ref().map(|scores| scores[id as usize - 1]))
            {
                let score = similarity
                    + if day.is_some() {
                        0.15 * support
                    } else {
                        0.035 * support.min(6.)
                    }
                    + score
                    - evidence::tentative_penalty(&tokens, &words)
                    + if literal { 1. } else { 0. };
                (
                    score,
                    evidence::semantic_guard(&tokens, &words)
                        && (confident || (similarity >= 0.38 && evidence.permits(&words))),
                )
            } else {
                (priority, confident)
            };
            ledger.block(id, (!confident).then_some(Refusal::LowScore));
            ranked.push((priority, id, confident));
        }
        if reranker.is_some() {
            for row in &mut ranked {
                // Specific literal and date evidence takes precedence.
                if day.is_none() && row.0 < 1.0 {
                    row.0 -= overlap.penalty(row.1);
                }
            }
        }
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        let mut pair_scores = Vec::new();
        if let Some(model) = reranker {
            let mut candidates = Vec::new();
            let mut unnamed = HashSet::new();
            for (prior, id, trusted) in overlap.shortlist(&ranked) {
                let document = docs.get(id)?.ok_or("missing document")?.value().to_owned();
                if verify && !anchors.is_empty() && !entities::matches(&anchors, &terms(&document))
                {
                    ledger.block(id, Some(Refusal::Name));
                    unnamed.insert(id);
                    continue;
                }
                candidates.push((prior, id, trusted, document));
            }
            let logits = if precomputed.is_empty() {
                model.batch(query, &candidates)?
            } else {
                candidates
                    .iter()
                    .map(|row| {
                        precomputed
                            .get(&(row.1, 0, row.3.len()))
                            .copied()
                            .ok_or("Missing pair score")
                    })
                    .collect::<std::result::Result<Vec<_>, _>>()?
            };
            let reliable_prior = |id: u64, trusted: bool, logit: f32| {
                let repeated = overlap.crowd(id) > 4;
                trusted && (!repeated || day.is_some()) && logit >= -6.
            };
            let strong_lead = candidates
                .first()
                .zip(logits.first())
                .is_some_and(|(row, score)| reliable_prior(row.1, row.2, *score));
            let leader = ranked.first().map(|r| r.0);
            let scored: HashSet<_> = candidates.iter().map(|r| r.1).collect();
            for ((prior, id, trusted, document), logit) in candidates.into_iter().zip(logits) {
                let words = terms(&document);
                if verify {
                    pair_scores.push((id, logit));
                }
                let linked = verify && logit >= 2. && proof::linked(&tokens, &document).is_some();
                let failed = if !entities::matches(&anchors, &words) {
                    Some(Refusal::Name)
                } else if !evidence::semantic_guard(&constraints, &words) {
                    Some(Refusal::Topic)
                } else if !attributes::supported(&tokens, &document, &words) {
                    Some(Refusal::Attribute)
                } else if !required.permits(&words) {
                    Some(Refusal::MissingEvidence)
                } else if !(timeline::compatible(&tokens, &words) || linked) {
                    Some(Refusal::Date)
                } else if !(linked || answer::supported(query, &tokens, &document, &words)) {
                    Some(Refusal::Answer)
                } else if !(logit >= 1.0 || reliable_prior(id, trusted, logit)) {
                    Some(Refusal::LowScore)
                } else {
                    None
                };
                let confidence = failed.is_none();
                ledger.block(id, failed);
                // Only promote a supported alternative over a close leader when
                // the pair model also provides strong independent evidence.
                let supported_bonus = if confidence
                    && logit >= 3.0
                    && leader.is_some_and(|best| best - prior <= 0.05)
                {
                    0.055
                } else {
                    0.
                };
                let value = prior
                    + supported_bonus
                    + cross::adjustment(logit, strong_lead)
                    + timeline::revision_adjustment(&tokens, &words);
                if let Some(row) = ranked.iter_mut().find(|r| r.1 == id) {
                    *row = (value, id, confidence);
                }
            }
            // Only a scored candidate may be served. Retain the rest for diagnostics.
            for row in &mut ranked {
                if !scored.contains(&row.1) {
                    if !unnamed.contains(&row.1) {
                        ledger.block(row.1, Some(Refusal::NotScored));
                    }
                    row.2 = false;
                    row.0 -= 10.;
                }
            }
            ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        }
        let mut abstain = ranked.first().is_none_or(|lead| {
            !lead.2 || ranked.get(1).is_some_and(|next| lead.0 - next.0 < 0.001)
        });
        let mut refusal = abstain.then(|| ledger.leader(ranked.first().map(|lead| lead.1)));
        let top: Vec<_> = ranked.into_iter().take(5).map(|row| row.1).collect();
        let mut contrast = None;
        let support = if let Some(model) = reranker.filter(|_| !abstain) {
            let document = docs.get(top[0])?.ok_or("missing selected document")?;
            let body = document.value();
            let mut support = if verify
                && pair_scores
                    .iter()
                    .any(|(id, score)| *id == top[0] && *score >= 2.)
            {
                proof::linked(&tokens, body)
            } else {
                None
            }
            .or_else(|| proof::locate_query(query, &tokens, body));
            if let Some(span) = support.filter(|s| verify && s.needs_contrast()) {
                let passage = body
                    .get(span.start..span.end)
                    .ok_or("invalid evidence offsets")?;
                let cached = pair_scores
                    .iter()
                    .find(|row| row.0 == top[0] && passage == body)
                    .map(|row| row.1)
                    .or_else(|| precomputed.get(&(top[0], span.start, span.end)).copied());
                let check = contrast::check(model, query, passage, cached)?;
                if !check.accepts() {
                    support = None;
                    refusal = Some(Refusal::Contradiction);
                }
                contrast = Some(check);
            }
            abstain = support.is_none();
            if abstain {
                refusal = refusal.or(Some(Refusal::NoPassage));
            }
            support
        } else {
            None
        };
        Ok(SearchOutcome {
            top,
            abstain,
            support,
            contrast,
            refusal,
            rejected: ledger.counts(),
        })
    }
}
pub fn run() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mode = args
        .next()
        .ok_or("expected documents, fixture, teacher, build, neural-build, native, trained, shared, neural, ranked or verified")?;
    if mode == "documents" {
        return neural::documents();
    }
    let count = args.next().ok_or("missing corpus size")?.parse::<usize>()?;
    if !matches!(count, 100000 | 1000000) {
        return Err("unsupported corpus size".into());
    }
    if matches!(mode.as_str(), "fixture" | "teacher") {
        return fixture::generate(count, mode == "teacher");
    }
    let path = format!("lab-{count}");
    let dir = Path::new(&path);
    if mode == "neural-build" {
        neural::check_header()?;
        build(dir, count)?;
        fs::write(dir.join("neural"), "memorypilot-embed-1-int8")?;
        return Ok(());
    }
    if mode == "build" {
        return build(dir, count);
    }
    let qa = mode == "qa";
    let verify = mode == "verified" || qa;
    let mode = if verify { String::from("ranked") } else { mode };
    if !matches!(
        mode.as_str(),
        "native" | "trained" | "shared" | "neural" | "ranked"
    ) {
        return Err("unknown mode".into());
    }
    // Fit before reading even the first query. Account for fitting separately.
    let fit_start = Instant::now();
    let model = if mode == "trained" {
        Some(encoder::Encoder::fit(count)?)
    } else {
        None
    };
    let fit_ms = fit_start.elapsed().as_secs_f64() * 1000.0;
    let queries: Vec<String> = serde_json::from_slice(&fs::read(format!("workload{count}.json"))?)?;
    let encoded = if mode == "shared" {
        Some(fs::read(format!("query{count}.bin"))?)
    } else {
        None
    };
    if encoded
        .as_ref()
        .is_some_and(|bytes| bytes.len() != queries.len() * SIZE)
    {
        return Err("invalid query vectors".into());
    }
    let start = Instant::now();
    let reader = qa.then(reader::Reader::local).transpose()?;
    let reranker = if mode == "ranked" {
        Some(cross::Cross::local()?)
    } else {
        None
    };
    let neural = if matches!(mode.as_str(), "ranked" | "neural") {
        Some(neural::local()?)
    } else {
        None
    };
    let engine = Engine::open(dir, if model.is_some() { "shared" } else { &mode }, count)?;
    println!(
        "{}",
        json!({"fit_ms":fit_ms,"startup_ms":start.elapsed().as_secs_f64()*1000.})
    );
    for pass in 0..2 {
        for (index, query) in queries.iter().enumerate() {
            let start = Instant::now();
            let vector = match (&encoded, &neural) {
                (_, Some(network)) => {
                    neural::quantize(&network.query(query)?)?
                }
                (Some(bytes), None) => bytes[index * SIZE..(index + 1) * SIZE].try_into()?,
                (None, None) => model
                    .as_ref()
                    .map_or_else(|| encode(query), |encoder| encoder.encode(query)),
            };
            let SearchOutcome {
                top,
                abstain,
                support,
                contrast,
                refusal,
                rejected,
            } = engine.search(query, &vector, reranker.as_ref(), verify)?;
            let mut top = top;
            let mut abstain = abstain;
            let mut support = serde_json::to_value(support)?;
            let mut probes = Vec::new();
            if let Some(reader) = &reader {
                let read = engine.db.begin_read()?;
                let docs = read.open_table(TEXTS)?;
                for (rank, &id) in top.iter().take(3).enumerate() {
                    let doc = docs.get(id)?.ok_or("missing QA candidate")?;
                    if let Some(span) = reader.read(query, doc.value())? {
                        probes.push((rank, span));
                    }
                }
                probes.sort_by(|a, b| b.1.margin.total_cmp(&a.1.margin));
                abstain = true;
                support = serde_json::Value::Null;
                if let Some((rank, span)) = probes.first() {
                    if span.margin > 0.
                        && probes
                            .get(1)
                            .is_none_or(|next| span.margin - next.1.margin > 0.5)
                    {
                        top[..=*rank].rotate_right(1);
                        abstain = false;
                        support = serde_json::to_value(span)?;
                    }
                }
            }
            let mut record = json!({"pass":pass,"index":index,"ms":start.elapsed().as_secs_f64()*1000.,"top":top,"abstain":abstain,"support":support});
            if qa {
                record["qa_candidates"] = serde_json::to_value(probes)?;
            }
            if !qa {
                record["refusal"] = json!(refusal.map(Refusal::as_str));
                record["rejected"] = json!(rejected);
            }
            if verify {
                record["contrast"] = serde_json::to_value(contrast)?;
            }
            println!("{record}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_cutoff_and_negative_scores() {
        let sample = encode("renewable energy");
        let hits = neighbors(&sample.repeat(1000), &sample);
        assert_eq!(hits.len(), 64);
        assert_eq!(hits[63].1, 64);
        let mut inverse = sample;
        for value in &mut inverse[4..] {
            *value = (-(*value as i8)) as u8;
        }
        assert!(neighbors(&inverse, &sample)[0].0 < 0.0);
    }
    #[test]
    fn parallel_matches_serial_across_uneven_shards() {
        let query = encode("restoring network service");
        let mut vectors = encode("restoring").repeat(100003);
        for id in [0, 25001, 50002, 75003, 100002] {
            vectors[id * SIZE..(id + 1) * SIZE].copy_from_slice(&query);
        }
        assert_eq!(neighbors(&vectors, &query), scan(&vectors, &query));
    }
    #[test]
    fn month_boundaries_are_strict() {
        let body = terms("January 2021");
        assert_eq!(period(&terms("after January 2021"), &body), 0.);
        assert_eq!(period(&terms("in December 2021"), &body), 0.);
        assert_eq!(period(&terms("in January 2021"), &terms("unknown")), 0.);
        assert!(period(&terms("depuis janvier 2021"), &body) > 1.);
    }
    #[test]
    fn intervals_have_opposite_evidence() {
        let body = terms("January 2021");
        assert!(period(&terms("before March 2021"), &body) > 1.);
        assert!(period(&terms("depuis mars 2021"), &body) < 1.);
    }
    #[test]
    fn encoding_is_stable_and_missing_marker_fails_closed() {
        assert_eq!(encode("Énergie"), encode("énergie"));
        assert_ne!(encode("garden"), encode("mountain"));
        assert!(Engine::open(Path::new("nonexistent-lab"), "native", 100000).is_err());
    }
}
