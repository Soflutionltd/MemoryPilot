//! A repeatable synthetic retrieval gate. Never opens a user's memory.
use memorypilot_core::{
    db::{self, Database, MemoryScope, NewMemory},
    embedding,
};
use serde_json::json;
use std::time::{Duration, Instant};

const NOTES: [&str; 18] = ["Je préfère le thé au jasmin sans sucre après le déjeuner.",
"The code for the blue bicycle is recorded in the orange notebook.",
"Le numéro du quai de départ pour Bellecombe est le sept.",
"The preferred invoice format is a PDF with the purchase order on page one.",
"Pour les clients hors ligne, les conflits de calendrier sont résolus par comparaison des versions et validation manuelle.",
"The render queue avoids duplicate jobs after disconnection by storing an idempotency key before retrying.",
"Le mode silencieux des trains de nuit exclut les alertes sonores mais garde les vibrations pour les correspondances.",
"The museum switched to paper tickets because phones often run out of battery at the entrance.",
"En février 2025 le rendez-vous du club de lecture était le mercredi.",
"Depuis avril 2025, le club de lecture se retrouve le vendredi.",
"In March 2024 the team met in the east atrium for planning.",
"In August 2024 the team moved planning meetings to the west terrace.",
"Le thé vert à la menthe est offert lors du petit déjeuner.",
"The red bicycle is kept beside the yellow locker.",
"La synchronisation des calendriers en ligne accepte la version du serveur.",
"The render queue uses a separate GPU worker for preview thumbnails.",
"Les billets du train de nuit sont accessibles sur téléphone.",
"The museum library opens late on Wednesday."];
const QUESTIONS: [(&str, &str, &str, usize); 12] = [
    ("simple", "fr", "thé au jasmin", 0),
    ("simple", "en", "blue bicycle notebook", 1),
    ("simple", "fr", "quai Bellecombe", 2),
    ("simple", "en", "preferred invoice format", 3),
    (
        "complexe",
        "fr",
        "Comment gérer deux agendas modifiés sans connexion quand leurs versions divergent ?",
        4,
    ),
    (
        "complexe",
        "en",
        "How can we prevent a repeated render when a failed network call is retried?",
        5,
    ),
    (
        "complexe",
        "fr",
        "Comment être prévenu d’un changement de train sans réveiller les autres voyageurs ?",
        6,
    ),
    (
        "complexe",
        "en",
        "Why did visitors stop needing a charged device to get into the museum?",
        7,
    ),
    (
        "temporel",
        "fr",
        "Quel jour le club de lecture se réunissait-il avant avril 2025 ?",
        8,
    ),
    (
        "temporel",
        "fr",
        "Quel jour le club de lecture se réunit-il depuis avril 2025 ?",
        9,
    ),
    (
        "temporel",
        "en",
        "Where did planning meetings take place before August 2024?",
        10,
    ),
    (
        "temporel",
        "en",
        "Where did planning meetings take place after the August 2024 move?",
        11,
    ),
];

fn main() -> Result<(), String> {
    let count = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "18".into())
        .parse::<usize>()
        .map_err(|e| e.to_string())?;
    if !(18..=100_000).contains(&count) {
        return Err("Expected 18 to 100000 synthetic records".into());
    }
    let root = std::env::temp_dir().join(format!(
        "mp-gate-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_micros()
    ));
    std::fs::create_dir(&root).map_err(|e| e.to_string())?;
    std::env::set_var("MEMORYPILOT_HOME", &root);
    if !embedding::is_cached() {
        return Err("Pre-existing embedding weights required".into());
    }
    db::require_explicit_maintenance();
    let path = root.join("memory.db");
    let store = Database::open_at(&path)?;
    // Keep cold model startup separate from the first retrieval pass.
    let load_start = Instant::now();
    embedding::embed_query("initialization")?;
    println!(
        "{}",
        json!({"model_load_us":load_start.elapsed().as_micros()})
    );
    let mut ids = Vec::new();
    for index in 0..count {
        let content = NOTES.get(index).map(|s| s.to_string()).unwrap_or_else(|| {
            format!(
                "Synthetic component {index:08} uses a queue with a numbered worker {}",
                index.wrapping_mul(7919)
            )
        });
        let record = NewMemory {
            content: &content,
            kind: "fact",
            project: Some("bench"),
            tags: &[],
            source: "fixture",
            importance: 3,
            expires_at: None,
            metadata: None,
            scope: &MemoryScope::default(),
        };
        let (memory, merged) = store.add_explicit_memory(&record)?;
        if merged {
            return Err(format!("Fixture merged at {index}"));
        }
        ids.push(memory.id);
    }
    let reader =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| e.to_string())?;
    let started = Instant::now();
    loop {
        let ready = reader
            .query_row("SELECT count(embedding) FROM memories", [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(|e| e.to_string())?;
        if ready == count as i64 {
            break;
        }
        if started.elapsed() > Duration::from_secs(120 + count as u64) {
            return Err(format!("Incomplete vectors {ready}/{count}"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !store.wait_for_ann_warm(Duration::from_secs(120)) {
        return Err("ANN not ready".into());
    }
    let mut violations = Vec::new();
    for pass in 0..2 {
        let mut timings = Vec::new();
        let mut first = 0;
        let mut recalled = 0;
        for (family, language, query, expected) in QUESTIONS {
            let start = Instant::now();
            let (hits, confidence) = store.search_at(
                chrono::Utc::now(),
                query,
                5,
                Some("bench"),
                None,
                None,
                None,
            )?;
            let micros = start.elapsed().as_micros();
            timings.push(micros);
            if confidence.degraded.is_some() {
                return Err("Incomplete search, results not comparable".into());
            }
            let rank = hits
                .iter()
                .position(|hit| hit.memory.id == ids[expected])
                .map(|position| position + 1);
            first += usize::from(rank == Some(1));
            recalled += usize::from(rank.is_some());
            if family == "temporel" && (rank != Some(1) || confidence.abstain) {
                violations.push(expected);
            }
            println!(
                "{}",
                json!({"pass":pass,"family":family,"language":language,"index":expected,"rank":rank,"abstain":confidence.abstain,"us":micros})
            );
        }
        timings.sort_unstable();
        println!(
            "{}",
            json!({"n":count,"pass":pass,"p50_us":(timings[5]+timings[6])/2,"p95_us":timings[11],"first":first,"found":recalled})
        );
    }
    drop(reader);
    drop(store);
    let reopened = Database::open_at(&path)?;
    for (id, text) in ids.iter().zip(NOTES) {
        let memory = reopened
            .get_memory_by_id_or_prefix(id)?
            .ok_or("Missing source on reopen")?;
        if memory.content != text {
            return Err("Content changed on reopen".into());
        }
    }
    if !violations.is_empty() {
        return Err(format!("Historical retrieval failed for {violations:?}"));
    }
    Ok(())
}
