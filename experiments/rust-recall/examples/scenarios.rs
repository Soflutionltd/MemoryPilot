//! Deterministic bilingual benchmark. Background vectors approximate the topic mix.
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufWriter, Write},
};
fn main() -> std::io::Result<()> {
    let themes = include_str!("../fixtures/themes.txt");
    let mut notes = include_str!("../fixtures/anchors.txt").to_owned() + themes;
    let mode = std::env::args().nth(1);
    let suites = &[
        ("unseen", include_str!("../fixtures/unseen.json")),
        ("revisions", include_str!("../fixtures/revisions.json")),
        ("challenge", include_str!("../fixtures/challenge.json")),
        ("prepare", include_str!("../fixtures/questions.json")),
        ("transfer", include_str!("../fixtures/transfer.json")),
        ("holdout", include_str!("../fixtures/holdout.json")),
        ("sealed", include_str!("../fixtures/sealed.json")),
        ("independent", include_str!("../fixtures/independent.json")),
    ];
    let mut tasks = Vec::new();
    if matches!(
        mode.as_deref(),
        Some("fresh" | "fresh-distinct" | "followup" | "reserved" | "known")
    ) {
        let pairs: Vec<(String, String, String, String)> =
            serde_json::from_str(include_str!("../fixtures/fresh.json"))?;
        let mut id = notes.lines().count() as u64;
        let followup: Vec<(String, Option<String>)> =
            serde_json::from_str(if mode.as_deref() == Some("reserved") {
                include_str!("../fixtures/reserved.json")
            } else {
                include_str!("../fixtures/followup.json")
            })?;
        if pairs.len() != followup.len() {
            return Err(std::io::Error::other("inconsistent question counts"));
        }
        for ((text, positive, negative, _), (question, excerpt)) in pairs.into_iter().zip(followup)
        {
            if !notes.ends_with('\n') {
                notes.push('\n');
            }
            notes.push_str(&text);
            id += 1;
            if mode.as_deref() == Some("fresh") {
                tasks.extend([(positive, id), (negative, 0)]);
            } else if matches!(mode.as_deref(), Some("followup" | "reserved")) {
                tasks.push((question, if excerpt.is_some() { id } else { 0 }));
            }
        }
    }
    for &(key, cases) in suites {
        if mode.as_deref() == Some(key)
            || matches!(mode.as_deref(), Some("all" | "known"))
            || (mode.as_deref() == Some("suite")
                && !matches!(key, "holdout" | "sealed" | "independent"))
            || (mode.as_deref() == Some("combined") && key != "independent")
        {
            tasks.extend(serde_json::from_str::<Vec<(String, u64)>>(cases)?);
        }
    }
    if mode.as_deref() == Some("known") {
        let pairs: Vec<(String, String, String, String)> =
            serde_json::from_str(include_str!("../fixtures/fresh.json"))?;
        let base = notes.lines().count() - pairs.len();
        for (index, (_, yes, no, _)) in pairs.into_iter().enumerate() {
            tasks.extend([(yes, (base + index + 1) as u64), (no, 0)]);
        }
        for suite in [
            include_str!("../fixtures/followup.json"),
            include_str!("../fixtures/reserved.json"),
        ] {
            let rows: Vec<(String, Option<String>)> = serde_json::from_str(suite)?;
            for (index, (query, answer)) in rows.into_iter().enumerate() {
                tasks.push((
                    query,
                    if answer.is_some() {
                        (base + index + 1) as u64
                    } else {
                        0
                    },
                ));
            }
        }
    }
    if matches!(
        mode.as_deref(),
        Some(
            "relations"
                | "relations-distinct"
                | "relations-blind"
                | "relations-extra"
                | "reader"
                | "reader-distinct"
                | "contrast"
                | "contrast-distinct"
        )
    ) {
        let pairs: Vec<(String, String, String, String)> = serde_json::from_str(
            if matches!(mode.as_deref(), Some("reader" | "reader-distinct")) {
                include_str!("../fixtures/reader.json")
            } else if matches!(mode.as_deref(), Some("contrast" | "contrast-distinct")) {
                include_str!("../fixtures/contrast.json")
            } else {
                include_str!("../fixtures/relations.json")
            },
        )?;
        let base = notes.lines().count();
        for (index, (text, positive, negative, _)) in pairs.into_iter().enumerate() {
            if !notes.ends_with('\n') {
                notes.push('\n');
            }
            notes.push_str(&text);
            if matches!(mode.as_deref(), Some("relations" | "contrast" | "reader")) {
                tasks.extend([(positive, (base + index + 1) as u64), (negative, 0)]);
            }
        }
    }
    if matches!(mode.as_deref(), Some("relations-blind" | "relations-extra")) {
        let rows: Vec<(String, Option<String>)> =
            serde_json::from_str(if mode.as_deref() == Some("relations-extra") {
                include_str!("../fixtures/relations-extra.json")
            } else {
                include_str!("../fixtures/relations-blind.json")
            })?;
        let base = notes.lines().count() - rows.len();
        for (index, (query, answer)) in rows.into_iter().enumerate() {
            tasks.push((
                query,
                if answer.is_some() {
                    (base + index + 1) as u64
                } else {
                    0
                },
            ));
        }
    }
    if !tasks.is_empty() {
        let (queries, labels): (Vec<_>, Vec<_>) = tasks.into_iter().unzip();
        fs::File::create_new("notes")?.write_all(notes.as_bytes())?;
        fs::File::create_new("workload1000000.json")?.write_all(&serde_json::to_vec(&queries)?)?;
        fs::File::create_new("expected1000000.json")?.write_all(&serde_json::to_vec(&labels)?)?;
        return Ok(());
    }
    let field = |list: &str| list.split('|').map(str::to_owned).collect::<Vec<_>>();
    let names=field("Aliénor|Dorian|Camille|Marion|Dana|Tom|Kenji|Sofia|Harper|Dominique|Mila|Yara|Mathis|Toni|Charlie|Emma|Alba|Inès|Paulo|Romy|Gwen|Victor|Lou|Jo|Raoul|Arno|Nat|Olive|Riley|Alexis|Pascal|Kim");
    let fr=field("À revoir avec|Dossier de|Note dictée par|Relance de|Confirmation attendue de|Compte rendu de|Message reçu de|Changement annoncé par|Retour de|Suggestion de|Dernier échange avec|Question de|À transmettre à|Vu ce matin avec|Point urgent de|Rappel pour");
    let en=field("Check with|Case owner|Voice memo from|Follow up with|Waiting on|Minutes by|Incoming from|Update from|Feedback from|Suggested by|Last exchange with|Question from|Forward to|Discussed with|Urgent note from|Reminder for");
    let end_fr=field("À confirmer avant vendredi.|Je ne suis pas disponible demain.|On en reparlera après la pause.|Conserver une copie papier.|Le brouillon précédent reste en attente.|Prévenir l’équipe avant de modifier quoi que ce soit.|Ne pas oublier le justificatif.|C’est réglé, j’ai reçu un accusé de réception.|On a changé d’avis pendant la réunion.|Il faut encore vérifier le coût.|Possible doublon avec les notes du mois dernier.|Laisser en suspens jusque-là.");
    let end_en=field("Confirm by Friday.|I am not available tomorrow.|Discuss after the break.|Keep a hard copy.|The earlier draft is still pending.|Notify everyone before making changes.|Remember to get proof.|Resolved, I received a confirmation.|We changed our minds during the meeting.|Still waiting for the total cost.|May duplicate last month’s notes.|Leave on hold for now.");

    let mut fields = names.clone();
    for group in [&fr, &en, &end_fr, &end_en] {
        fields.extend_from_slice(group);
    }
    for year in 2019..=2026 {
        for month in 1..=12 {
            for day in 1..=28 {
                fields.push(format!("{year}-{month:02}-{day:02}"));
            }
        }
    }
    const CHUNK: usize = 512;
    if mode.as_deref() == Some("parts") {
        for (i, chunk) in fields.chunks(CHUNK).enumerate() {
            let dir = format!("part-{i}");
            fs::create_dir(&dir)?;
            fs::File::create_new(format!("{dir}/notes"))?.write_all(chunk.join("\n").as_bytes())?;
        }
        return Ok(());
    }
    let distinct = matches!(
        mode.as_deref(),
        Some(
            "distinct"
                | "fresh-distinct"
                | "relations-distinct"
                | "contrast-distinct"
                | "reader-distinct"
        )
    );
    if !distinct && mode.as_deref() != Some("generate") {
        return Err(std::io::Error::other(
            "expected prepare, challenge, revisions, unseen, transfer, suite, holdout, sealed, combined, independent, all, fresh, followup, reserved, fresh-distinct, known, relations, relations-distinct, relations-blind, relations-extra, contrast, contrast-distinct, reader, reader-distinct, parts, distinct or generate",
        ));
    }
    let themes: Vec<_> = themes.lines().collect();
    let vectors = fs::read("vectors")?;
    if vectors.len() != notes.lines().count() * 772 || fs::read_to_string("notes")? != notes {
        return Err(std::io::Error::other("wrong synthetic notes or vectors"));
    }
    let mut pool = std::collections::HashMap::new();
    if distinct {
        for (i, chunk) in fields.chunks(CHUNK).enumerate() {
            if fs::read_to_string(format!("part-{i}/notes"))? != chunk.join("\n") {
                return Err(std::io::Error::other("segment order mismatch"));
            }
            let packed = fs::read(format!("part-{i}/vectors"))?;
            if packed.len() != chunk.len() * 772 {
                return Err(std::io::Error::other("missing segment vectors"));
            }
            for (name, bytes) in chunk.iter().zip(packed.as_chunks::<772>().0) {
                pool.insert(name.as_str(), decode(bytes)?);
            }
        }
        for (text, bytes) in notes.lines().zip(vectors.as_chunks::<772>().0) {
            pool.insert(text, decode(bytes)?);
        }
    }
    let mut unique = std::collections::HashSet::new();
    let mut head = BufWriter::new(fs::File::create_new("head.bin")?);
    for (s, v) in notes.lines().zip(vectors.as_chunks::<772>().0) {
        head.write_all(&(s.len() as u32).to_le_bytes())?;
        head.write_all(s.as_bytes())?;
        if distinct {
            register(&mut unique, v)?;
        }
        head.write_all(v)?;
    }
    let mut output = BufWriter::new(fs::File::create_new("synthetic.bin")?);
    let mut state = 4158379u64;
    let mut pick = |max: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state as usize % max
    };
    let mut seen = std::collections::HashSet::new();
    for _ in notes.lines().count()..1000000 {
        let (s, a, b, weight, packed) = loop {
            let a = pick(80);
            let english = a >= 40;
            let b = (a / 40) * 40 + (a % 40 + 1 + pick(39)) % 40;
            let who = &names[pick(names.len())];
            let label = &(if english { &en } else { &fr })[pick(16)];
            let end = &(if english { &end_en } else { &end_fr })[pick(12)];
            let date = format!("{}-{:02}-{:02}", 2019 + pick(8), pick(12) + 1, pick(28) + 1);
            let (x, y) = (themes[a], themes[b]);
            let shape = pick(6);
            let (s, w) = match shape {
                0 => (format!("{date} • {label} {who} : {x} {end}"), 1.0),
                1 => (format!("{who} ({date})\n{x}\n{y}"), 0.55),
                2 => (format!("{x} [{date}, {who}]"), 1.0),
                3 => (format!("{label} {who} — {x} {end}\n{y}"), 0.62),
                4 => (format!("{date}\n{label} {who}\n- {x}\n- {y}\n{end}"), 0.6),
                _ => (format!("{x} {end} ({who}, {date})"), 1.0),
            };
            let hash = s.bytes().fold(0xcbf29ce484222325u64, |h, c| {
                (h ^ c as u64).wrapping_mul(1099511628211)
            });
            if seen.insert(hash) {
                let packed = if distinct {
                    // Weight the primary and secondary clauses by their narrative
                    // role. Only add the fields actually present in this sentence.
                    let mut chunks = vec![(x, w), (who.as_str(), 0.22)];
                    if w < 1. {
                        chunks.push((y, 1. - w));
                    }
                    if shape != 3 {
                        chunks.push((date.as_str(), 0.24));
                    }
                    if matches!(shape, 0 | 3 | 4) {
                        chunks.push((label.as_str(), 0.15));
                    }
                    if !matches!(shape, 1 | 2) {
                        chunks.push((end.as_str(), 0.20));
                    }
                    Some(compose(&pool, &chunks)?)
                } else {
                    None
                };
                break (s, a, b, w, packed);
            }
        };
        output.write_all(&(s.len() as u32).to_le_bytes())?;
        output.write_all(s.as_bytes())?;
        let v = |id: usize| &vectors[(56 + id) * 772..(57 + id) * 772];
        if let Some(bytes) = packed {
            register(&mut unique, &bytes)?;
            output.write_all(&bytes)?;
        } else if weight == 1.0 {
            output.write_all(v(a))?;
        } else {
            let scale = |v: &[u8]| f32::from_le_bytes(v[..4].try_into().unwrap());
            let (left, right) = (v(a), v(b));
            let (wa, wb) = (weight * scale(left), (1. - weight) * scale(right));
            let mut values = [0f32; 768];
            let mut norm = 0f32;
            let mut max = 0f32;
            for (i, val) in values.iter_mut().enumerate() {
                *val = left[i + 4] as i8 as f32 * wa + right[i + 4] as i8 as f32 * wb;
                norm += *val * *val;
                max = max.max(val.abs());
            }
            let unit = max / 127.;
            output.write_all(&(unit / norm.sqrt()).to_le_bytes())?;
            output.write_all(&values.map(|f| (f / unit).round() as i8 as u8))?;
        }
    }
    if distinct && unique.len() != 1_000_000 {
        return Err(std::io::Error::other("wrong vector count"));
    }
    output.flush()
}

fn register(seen: &mut std::collections::HashSet<[u8; 32]>, bytes: &[u8]) -> std::io::Result<()> {
    // Check direction bytes alone. A changed scale cannot hide a duplicate.
    if !seen.insert(Sha256::digest(&bytes[4..]).into()) {
        return Err(std::io::Error::other("duplicate quantized vector"));
    }
    Ok(())
}
fn decode(bytes: &[u8]) -> std::io::Result<[f32; 768]> {
    let unit = f32::from_le_bytes(bytes[..4].try_into().unwrap());
    if !unit.is_finite() || unit <= 0. {
        return Err(std::io::Error::other("invalid segment scale"));
    }
    Ok(std::array::from_fn(|i| bytes[i + 4] as i8 as f32 * unit))
}
fn compose(
    pool: &std::collections::HashMap<&str, [f32; 768]>,
    chunks: &[(&str, f32)],
) -> std::io::Result<[u8; 772]> {
    let mut values = [0f32; 768];
    for &(key, weight) in chunks {
        let vector = pool
            .get(key)
            .ok_or_else(|| std::io::Error::other("unknown segment"))?;
        for (out, &v) in values.iter_mut().zip(vector) {
            *out += weight * v;
        }
    }
    let norm = values.iter().map(|v| v * v).sum::<f32>().sqrt();
    if !norm.is_finite() || norm <= 0. {
        return Err(std::io::Error::other("invalid document vector"));
    }
    let unit = values.iter().map(|v| v.abs()).fold(0., f32::max) / 127.;
    let mut packed = [0u8; 772];
    packed[..4].copy_from_slice(&(unit / norm).to_le_bytes());
    for (out, value) in packed[4..].iter_mut().zip(values) {
        *out = (value / unit).round() as i8 as u8;
    }
    Ok(packed)
}

#[test]
fn metadata_changes_direction_and_duplicates_fail() {
    let mut pool = std::collections::HashMap::new();
    for (i, key) in ["topic", "today", "tomorrow"].iter().enumerate() {
        let mut v = [0.; 768];
        v[i] = 1.;
        pool.insert(*key, v);
    }
    let mut seen = std::collections::HashSet::new();
    let mix = |day| compose(&pool, &[("topic", 1.), (day, 0.24)]).unwrap();
    let mut first = mix("today");
    register(&mut seen, &first).unwrap();
    register(&mut seen, &mix("tomorrow")).unwrap();
    first[0] ^= 1;
    assert!(register(&mut seen, &first).is_err());
}

#[test]
fn evaluation_questions_are_disjoint_and_labels_are_in_range() {
    let mut seen = std::collections::BTreeSet::new();
    let mut groups = [(0, 0); 4];
    let limit = include_str!("../fixtures/anchors.txt").lines().count() as u64;
    for (group, text) in [
        (0, include_str!("../fixtures/questions.json")),
        (0, include_str!("../fixtures/challenge.json")),
        (0, include_str!("../fixtures/revisions.json")),
        (0, include_str!("../fixtures/unseen.json")),
        (0, include_str!("../fixtures/transfer.json")),
        (1, include_str!("../fixtures/holdout.json")),
        (2, include_str!("../fixtures/sealed.json")),
        (3, include_str!("../fixtures/independent.json")),
    ] {
        for (question, label) in serde_json::from_str::<Vec<(String, u64)>>(text).unwrap() {
            assert!(!question.trim().is_empty());
            assert!(seen.insert(question.trim().to_lowercase()));
            assert!(label <= limit);
            groups[group].0 += 1;
            groups[group].1 += usize::from(label == 0);
        }
    }
    assert_eq!(groups, [(168, 58), (40, 20), (24, 12), (30, 15)]);

    let fresh: Vec<(String, String, String, String)> =
        serde_json::from_str(include_str!("../fixtures/fresh.json")).unwrap();
    assert_eq!(fresh.len(), 24);
    let reserved: Vec<(String, Option<String>)> =
        serde_json::from_str(include_str!("../fixtures/reserved.json")).unwrap();
    assert_eq!(reserved.len(), 24);
    assert_eq!(reserved.iter().filter(|row| row.1.is_some()).count(), 12);
    for ((text, _, _, _), (question, key)) in fresh.iter().zip(reserved) {
        assert!(!question.trim().is_empty() && seen.insert(question.trim().to_lowercase()));
        if let Some(key) = key {
            assert!(!key.is_empty() && text.contains(&key));
        }
    }
    let mut notes = std::collections::BTreeSet::new();
    let followup: Vec<(String, Option<String>)> =
        serde_json::from_str(include_str!("../fixtures/followup.json")).unwrap();
    assert_eq!(followup.len(), 24);
    assert_eq!(followup.iter().filter(|row| row.1.is_some()).count(), 12);
    for ((text, positive, negative, expected), (question, key)) in fresh.into_iter().zip(followup) {
        assert!(seen.insert(question.trim().to_lowercase()));
        if let Some(key) = key {
            assert!(!key.is_empty() && text.contains(&key));
        }
        assert!(!expected.trim().is_empty() && text.contains(&expected));
        assert_eq!(text.lines().count(), 1);
        assert!(notes.insert(text));
        for query in [positive, negative] {
            assert!(!query.trim().is_empty() && seen.insert(query.trim().to_lowercase()));
        }
    }

    let cases: Vec<(String, String, String, String)> =
        serde_json::from_str(include_str!("../fixtures/relations.json")).unwrap();
    assert_eq!(cases.len(), 16);
    for suite in [
        include_str!("../fixtures/relations-blind.json"),
        include_str!("../fixtures/relations-extra.json"),
    ] {
        let more: Vec<(String, Option<String>)> = serde_json::from_str(suite).unwrap();
        assert_eq!(more.len(), cases.len());
        assert_eq!(more.iter().filter(|row| row.1.is_some()).count(), 8);
        for ((text, _, _, _), (other, key)) in cases.iter().zip(more) {
            assert!(!other.trim().is_empty() && seen.insert(other.trim().to_lowercase()));
            if let Some(key) = key {
                assert!(!key.trim().is_empty() && text.contains(&key));
            }
        }
    }
    let contrast: Vec<(String, String, String, String)> =
        serde_json::from_str(include_str!("../fixtures/contrast.json")).unwrap();
    assert_eq!(contrast.len(), 20);
    let reader: Vec<(String, String, String, String)> =
        serde_json::from_str(include_str!("../fixtures/reader.json")).unwrap();
    assert_eq!(reader.len(), 16);
    for (text, yes, no, excerpt) in cases.into_iter().chain(contrast).chain(reader) {
        assert!(!excerpt.trim().is_empty() && text.contains(&excerpt));
        assert_eq!(text.lines().count(), 1);
        assert!(notes.insert(text));
        for query in [yes, no] {
            assert!(!query.trim().is_empty() && seen.insert(query.trim().to_lowercase()));
        }
    }
}
