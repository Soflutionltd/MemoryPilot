//! Isolated retrieval experiment. No MemoryPilot, SQLite, ONNX or network dependency.
mod encoder;
#[path = "../fixture.rs"]
mod fixture;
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
        .filter(|s| s.chars().count() > 1)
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
    let mut native = BufWriter::new(File::create_new(dir.join("native.bin"))?);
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
                native.write_all(&encode(text))?;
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
    let mut best = Vec::with_capacity(128);
    let mut floor = f32::NEG_INFINITY;
    let qscale = scale(query);
    for (index, vector) in vectors.as_chunks::<SIZE>().0.iter().enumerate() {
        let dot: i32 = vector[4..]
            .iter()
            .zip(&query[4..])
            .map(|(&left, &right)| left as i8 as i32 * right as i8 as i32)
            .sum();
        let similarity = dot as f32 * scale(vector) * qscale;
        if similarity <= floor {
            continue;
        }
        best.push((similarity, index as u64 + 1));
        if best.len() == 128 {
            best.select_nth_unstable_by(63, order);
            best.truncate(64);
            floor = best[63].0;
        }
    }
    best.sort_unstable_by(order);
    best.truncate(64);
    best
}
fn order(left: &(f32, u64), right: &(f32, u64)) -> std::cmp::Ordering {
    right.0.total_cmp(&left.0).then(left.1.cmp(&right.1))
}

fn month(tokens: &[String]) -> Option<i32> {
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
    let before = query
        .iter()
        .any(|token| matches!(token.as_str(), "before" | "avant"));
    if !before
        && !query
            .iter()
            .any(|token| matches!(token.as_str(), "since" | "depuis" | "after" | "après"))
    {
        return 1.0;
    }
    match month(body) {
        None => 0.7,
        Some(date) if (date < cutoff) == before => 1.5,
        _ => 0.1,
    }
}

struct Engine {
    reader: tantivy::IndexReader,
    parser: QueryParser,
    db: Database,
    vectors: Vec<u8>,
}
impl Engine {
    fn open(dir: &Path, mode: &str, count: usize) -> Result<Self> {
        if fs::read_to_string(dir.join("ready"))? != count.to_string() {
            return Err("uncommitted fixture".into());
        }
        let index = Index::open_in_dir(dir)?;
        let reader = index.reader()?;
        let parser = QueryParser::for_index(&index, vec![index.schema().get_field("body")?]);
        let db = Database::open(dir.join("texts.redb"))?;
        let vectors = fs::read(dir.join(format!("{mode}.bin")))?;
        if vectors.len() != count * SIZE || reader.searcher().num_docs() != count as u64 {
            return Err("index mismatch".into());
        }
        Ok(Self {
            reader,
            parser,
            db,
            vectors,
        })
    }
    fn search(&self, query: &str, vector: &[u8]) -> Result<(Vec<u64>, bool)> {
        let tokens = terms(query);
        if tokens.is_empty() {
            return Ok((Vec::new(), true));
        }
        let searcher = self.reader.searcher();
        let input = self.parser.parse_query(&tokens.join(" "))?;
        let lexical = searcher.search(&input, &TopDocs::with_limit(64).order_by_score())?;
        let mut fusion = BTreeMap::<u64, f32>::new();
        for (rank, (_, address)) in lexical.iter().enumerate() {
            let col = searcher
                .segment_reader(address.segment_ord)
                .fast_fields()
                .u64("key")?;
            let id = col.first(address.doc_id).ok_or("missing id")?;
            fusion.insert(id, 1.0 / (60 + rank) as f32);
        }
        let dense = neighbors(&self.vectors, vector);
        for (rank, (_, id)) in dense.iter().enumerate() {
            *fusion.entry(*id).or_default() += 1.0 / (60 + rank) as f32;
        }
        let read = self.db.begin_read()?;
        let docs = read.open_table(TEXTS)?;
        let unique: HashSet<_> = tokens
            .iter()
            .filter(|term| term.chars().count() >= 3)
            .collect();
        let normalized = query.to_lowercase();
        let mut ranked = Vec::new();
        for (id, score) in fusion {
            let row = docs.get(id)?.ok_or("missing document")?;
            let body = row.value();
            let words = terms(body);
            let coverage = unique.iter().filter(|word| words.contains(word)).count() as f32
                / unique.len().max(1) as f32;
            let literal = body.to_lowercase().contains(&normalized);
            let priority = score * (1.0 + coverage) * period(&tokens, &words)
                + if literal { 1.0 } else { 0.0 };
            ranked.push((priority, id, coverage, literal));
        }
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        let abstain = ranked.first().is_none_or(|lead| !lead.3 && lead.2 < 0.25);
        Ok((
            ranked.into_iter().take(5).map(|row| row.1).collect(),
            abstain,
        ))
    }
}
fn run() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mode = args
        .next()
        .ok_or("expected fixture, teacher, build, native, trained or shared")?;
    let count = args.next().ok_or("missing corpus size")?.parse::<usize>()?;
    if !matches!(count, 100000 | 1000000) {
        return Err("unsupported corpus size".into());
    }
    if matches!(mode.as_str(), "fixture" | "teacher") {
        return fixture::generate(count, mode == "teacher");
    }
    let path = format!("lab-{count}");
    let dir = Path::new(&path);
    if mode == "build" {
        return build(dir, count);
    }
    if !matches!(mode.as_str(), "native" | "trained" | "shared") {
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
    let engine = Engine::open(dir, if model.is_some() { "shared" } else { &mode }, count)?;
    println!(
        "{}",
        json!({"fit_ms":fit_ms,"startup_ms":start.elapsed().as_secs_f64()*1000.})
    );
    for pass in 0..2 {
        for (index, query) in queries.iter().enumerate() {
            let start = Instant::now();
            let vector = match &encoded {
                Some(bytes) => bytes[index * SIZE..(index + 1) * SIZE].try_into()?,
                None => model
                    .as_ref()
                    .map_or_else(|| encode(query), |encoder| encoder.encode(query)),
            };
            let (top, abstain) = engine.search(query, &vector)?;
            println!(
                "{}",
                json!({"pass":pass,"index":index,"ms":start.elapsed().as_secs_f64()*1000.,"top":top,"abstain":abstain})
            );
        }
    }
    Ok(())
}
fn main() -> Result<()> {
    run()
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
