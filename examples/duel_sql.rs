//! Synthetic, offline comparison. Run in a new private scratch directory.
use memorypilot_core::{
    db::{self, Database},
    embedding, stemming,
};
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{BufWriter, Write},
    path::Path,
    time::{Duration, Instant},
};
type Check = Result<(), Box<dyn std::error::Error>>;
const N: usize = 1_000_000;
fn generate() -> Check {
    let frames = include_str!("../experiments/rust-recall/fixtures/duel.txt")
        .lines()
        .collect::<Vec<_>>();
    assert_eq!(frames.len(), 40);
    let names = [
        "Emile", "Yvonne", "Marta", "Luis", "Kaya", "Mila", "Paul", "Ada", "Dario", "Rosa",
        "Marcel", "Emma", "Noah", "Elsa", "Sami", "Marie", "Eden", "Tara", "Lila", "Zoe", "Rami",
        "Rina", "Fabrice", "Owen", "Lise",
    ];
    let mut notes = Vec::new();
    let mut questions = Vec::new();
    let mut gold = Vec::new();
    let mut seen = HashSet::new();
    for i in 0..1000 {
        let code = i * 713 % 1000;
        let name = format!(
            "{}{}{}",
            ["Be", "Ca", "Du", "El", "Fi", "Ga", "Ho", "Im", "Ja", "Ky"][code / 100],
            ["lar", "mes", "nor", "par", "ru", "sil", "tal", "ver", "wes", "xo"][code / 10 % 10],
            ["ana", "brook", "ciel", "dale", "ène", "ford", "glen", "hill", "ine", "mont"]
                [code % 10]
        );
        let frame = i % 40;
        let repeat = i / 40;
        let who = if matches!(frame, 8 | 9) {
            format!("Port{}", names[repeat])
        } else {
            names[repeat].into()
        };
        let row = frames[frame]
            .replace('@', &name)
            .replace('%', &who)
            .replace('$', &(repeat + 3).to_string())
            .replace('#', &format!("{:02}", 8 + repeat % 12));
        let parts = row.split('|').collect::<Vec<_>>();
        let negative = (frame + repeat) % 5 == 0;
        let q = parts[if negative { 2 } else { 1 }].to_owned();
        assert!(seen.insert(q.clone()));
        questions.push(q);
        notes.push(parts[0].to_owned());
        gold.push(if negative {
            0
        } else {
            (i * 7919 + 373) % N + 1
        });
    }
    for i in 0..1000 {
        let key = notes[i].clone();
        let code = i * 713 % 1000;
        let prefix = ["Be", "Ca", "Du", "El", "Fi", "Ga", "Ho", "Im", "Ja", "Ky"][code / 100]
            .to_owned()
            + [
                "lar", "mes", "nor", "par", "ru", "sil", "tal", "ver", "wes", "xo",
            ][code / 10 % 10]
            + [
                "ana", "brook", "ciel", "dale", "ène", "ford", "glen", "hill", "ine", "mont",
            ][code % 10];
        assert!(key.contains(&prefix));
        notes.push(if i % 2 == 0 {
            format!(
                "À {prefix}, le dossier technique numéro {} est rangé au sous-sol depuis janvier.",
                i + 500
            )
        } else {
            format!(
                "The technical file for {prefix} was moved to shelf {} in January.",
                i + 500
            )
        });
    }
    for (file, rows) in [("questions.json", &questions), ("seeds.json", &notes)] {
        File::create_new(file)?.write_all(&serde_json::to_vec(rows)?)?;
    }
    File::create_new("gold.json")?.write_all(&serde_json::to_vec(&gold)?)?;
    Ok(())
}
fn corpus() -> Check {
    let mut seeds: Vec<String> = serde_json::from_slice(&fs::read("seeds.json")?)?;
    seeds.extend(
        include_str!("../experiments/rust-recall/fixtures/themes.txt")
            .lines()
            .chain(include_str!("../experiments/rust-recall/fixtures/anchors.txt").lines())
            .map(String::from),
    );
    let mut vectors = vec![];
    if !embedding::is_cached() {
        return Err("Require preinstalled model".into());
    }
    for chunk in seeds.chunks(16) {
        vectors.extend(embedding::embed_batch(
            &chunk.iter().map(String::as_str).collect::<Vec<_>>(),
        )?);
    }
    assert_eq!(vectors.len(), seeds.len());
    assert_eq!(vectors[0].len(), 768);
    let mut ids = vec![None; N];
    for i in 0..2000 {
        ids[(i * 7919 + 373) % N] = Some(i);
    }
    let mut texts = BufWriter::new(File::create_new("texts")?);
    let mut packed = BufWriter::new(File::create_new("vectors")?);
    let mut keys = HashSet::new();
    let mut directions = HashSet::new();
    let mut j = 0;
    let width = seeds.len() - 2000;
    assert!(width.pow(3) > N);
    for id in ids {
        let (note, vector) = if let Some(i) = id {
            (seeds[i].clone(), vectors[i].clone())
        } else {
            loop {
                let index = (j * 104729 + 57) % (width.pow(3));
                j += 1;
                let [a, b, c] = [
                    index % width + 2000,
                    index / width % width + 2000,
                    index / width / width + 2000,
                ];
                if a == b || b == c || a == c {
                    continue;
                }
                let mut v = (0..768)
                    .map(|k| 3. * vectors[a][k] + 2. * vectors[b][k] + vectors[c][k])
                    .collect::<Vec<f32>>();
                let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                for value in &mut v {
                    *value /= norm;
                }
                break (format!("{} {} {}", seeds[a], seeds[b], seeds[c]), v);
            }
        };
        let blob = embedding::quantize_to_blob(&vector);
        assert!(keys.insert(Sha256::digest(note.as_bytes())));
        assert!(directions.insert(Sha256::digest(&blob[4..])));
        writeln!(texts, "{note}")?;
        packed.write_all(&blob)?;
    }
    texts.flush()?;
    packed.flush()?;
    Ok(())
}
fn populate() -> Check {
    fs::create_dir("sqlite")?;
    let path = Path::new("sqlite/duel.db");
    drop(Database::open_at(path)?);
    let mut conn = Connection::open(path)?;
    let source = fs::read_to_string("texts")?;
    let vectors = fs::read("vectors")?;
    assert_eq!(source.lines().count(), N);
    assert_eq!(vectors.len(), N * 772);
    let tx = conn.transaction()?;
    {
        let mut insert=tx.prepare("INSERT INTO memories(id,content,embedding,created_at,updated_at,project) VALUES (?1,?2,?3,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z','bench')")?;
        let mut terms=tx.prepare("INSERT INTO memories_fts(rowid,content,tags,kind,project) VALUES (?1,?2,'[]','fact','bench')")?;
        for (index, (body, vector)) in source
            .lines()
            .zip(
                vectors
                    .as_chunks::<772>()
                    .0
                    .iter()
                    .map(|bytes| bytes.as_slice()),
            )
            .enumerate()
        {
            insert.execute(params![(index + 1).to_string(), body, vector])?;
            let stem = stemming::stem_text(body);
            terms.execute(params![
                index as i64 + 1,
                if stem.is_empty() {
                    body.to_owned()
                } else {
                    format!("{body} {stem}")
                }
            ])?;
        }
    }
    tx.commit()?;
    let mut select = conn.prepare("SELECT id,content,embedding FROM memories ORDER BY rowid")?;
    let mut rows = select.query([])?;
    for (index, (body, vector)) in source
        .lines()
        .zip(
            vectors
                .as_chunks::<772>()
                .0
                .iter()
                .map(|bytes| bytes.as_slice()),
        )
        .enumerate()
    {
        let row = rows.next()?.ok_or("short store")?;
        assert_eq!(row.get::<_, String>(0)?, (index + 1).to_string());
        assert_eq!(row.get::<_, String>(1)?, body);
        assert_eq!(row.get::<_, Vec<u8>>(2)?, vector);
    }
    assert!(rows.next()?.is_none());
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM memories_fts", [], |row| row
            .get::<_, i64>(0))?,
        N as i64
    );
    Ok(())
}
fn main() -> Check {
    let cwd = std::env::current_dir()?;
    if !cwd.starts_with("/private/tmp")
        || !cwd
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("mp-duel.")
    {
        return Err("Private trial only".into());
    }
    std::env::set_var("MEMORYPILOT_HOME", cwd.join("home"));
    db::require_explicit_maintenance();
    match std::env::args().nth(1).as_deref() {
        Some("freeze") => generate(),
        Some("corpus") => corpus(),
        Some("populate") => populate(),
        Some("search" | "prepare") => {
            let start = Instant::now();
            let questions: Vec<String> = serde_json::from_slice(&fs::read("questions.json")?)?;
            let path = Path::new("sqlite/duel.db");
            if !path.is_file() {
                return Err("Missing synthetic store".into());
            }
            let db = Database::open_at(path)?;
            if db.ann_index().is_none() || !db.wait_for_ann_warm(Duration::from_secs(3600)) {
                return Err("Index unavailable".into());
            }
            if db.ann_index().ok_or("Missing index")?.len() != N {
                return Err("Incomplete ANN".into());
            }
            if std::env::args().nth(1).as_deref() == Some("prepare") {
                return Ok(());
            }
            let now = chrono::DateTime::parse_from_rfc3339("2026-12-18T00:00:00Z")?.to_utc();
            run(start, questions, |q| {
                let (hits, confidence) = db.search_at(now, q, 5, None, None, None, None)?;
                if confidence.degraded.is_some() {
                    return Err("Degraded search".into());
                }
                Ok((
                    hits.iter()
                        .map(|h| h.memory.id.parse::<usize>())
                        .collect::<Result<Vec<_>, _>>()?,
                    confidence.abstain,
                ))
            })
        }
        _ => Err("Expected freeze, corpus, populate or search".into()),
    }
}
include!("../experiments/rust-recall/duel/measure.rs");
