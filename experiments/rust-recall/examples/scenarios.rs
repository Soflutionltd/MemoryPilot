//! Deterministic bilingual benchmark. Background vectors approximate the topic mix.
use std::{
    fs,
    io::{BufWriter, Write},
};
fn main() -> std::io::Result<()> {
    let themes = include_str!("../fixtures/themes.txt");
    let notes = include_str!("../fixtures/anchors.txt").to_owned() + themes;
    let mode = std::env::args().nth(1);
    if let Some(choice @ ("prepare" | "challenge" | "revisions" | "unseen")) = mode.as_deref() {
        let tasks: Vec<(String, u64)> = serde_json::from_str(if choice == "revisions" {
            include_str!("../fixtures/revisions.json")
        } else if choice == "unseen" {
            include_str!("../fixtures/unseen.json")
        } else if choice == "challenge" {
            include_str!("../fixtures/challenge.json")
        } else {
            include_str!("../fixtures/questions.json")
        })?;
        let (queries, labels): (Vec<_>, Vec<_>) = tasks.into_iter().unzip();
        fs::File::create_new("notes")?.write_all(notes.as_bytes())?;
        fs::File::create_new("workload1000000.json")?.write_all(&serde_json::to_vec(&queries)?)?;
        fs::File::create_new("expected1000000.json")?.write_all(&serde_json::to_vec(&labels)?)?;
        return Ok(());
    }
    if mode.as_deref() != Some("generate") {
        return Err(std::io::Error::other(
            "expected prepare, challenge, revisions, unseen or generate",
        ));
    }

    let themes: Vec<_> = themes.lines().collect();
    let vectors = fs::read("vectors")?;
    if vectors.len() != 136 * 772 || fs::read_to_string("notes")? != notes {
        return Err(std::io::Error::other("wrong synthetic notes or vectors"));
    }
    let mut head = BufWriter::new(fs::File::create_new("head.bin")?);
    for (s, v) in notes.lines().zip(vectors.as_chunks::<772>().0) {
        head.write_all(&(s.len() as u32).to_le_bytes())?;
        head.write_all(s.as_bytes())?;
        head.write_all(v)?;
    }
    let field = |list: &str| list.split('|').map(str::to_owned).collect::<Vec<_>>();
    let names=field("Aliénor|Dorian|Camille|Marion|Dana|Tom|Kenji|Sofia|Harper|Dominique|Mila|Yara|Mathis|Toni|Charlie|Emma|Alba|Inès|Paulo|Romy|Gwen|Victor|Lou|Jo|Raoul|Arno|Nat|Olive|Riley|Alexis|Pascal|Kim");
    let fr=field("À revoir avec|Dossier de|Note dictée par|Relance de|Confirmation attendue de|Compte rendu de|Message reçu de|Changement annoncé par|Retour de|Suggestion de|Dernier échange avec|Question de|À transmettre à|Vu ce matin avec|Point urgent de|Rappel pour");
    let en=field("Check with|Case owner|Voice memo from|Follow up with|Waiting on|Minutes by|Incoming from|Update from|Feedback from|Suggested by|Last exchange with|Question from|Forward to|Discussed with|Urgent note from|Reminder for");
    let end_fr=field("À confirmer avant vendredi.|Je ne suis pas disponible demain.|On en reparlera après la pause.|Conserver une copie papier.|Le brouillon précédent reste en attente.|Prévenir l’équipe avant de modifier quoi que ce soit.|Ne pas oublier le justificatif.|C’est réglé, j’ai reçu un accusé de réception.|On a changé d’avis pendant la réunion.|Il faut encore vérifier le coût.|Possible doublon avec les notes du mois dernier.|Laisser en suspens jusque-là.");
    let end_en=field("Confirm by Friday.|I am not available tomorrow.|Discuss after the break.|Keep a hard copy.|The earlier draft is still pending.|Notify everyone before making changes.|Remember to get proof.|Resolved, I received a confirmation.|We changed our minds during the meeting.|Still waiting for the total cost.|May duplicate last month’s notes.|Leave on hold for now.");
    let mut output = BufWriter::new(fs::File::create_new("synthetic.bin")?);
    let mut state = 4158379u64;
    let mut pick = |max: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state as usize % max
    };
    let mut seen = std::collections::HashSet::new();
    for _ in 136..1000000 {
        let (s, a, b, weight) = loop {
            let a = pick(80);
            let english = a >= 40;
            let b = (a / 40) * 40 + (a % 40 + 1 + pick(39)) % 40;
            let who = &names[pick(names.len())];
            let label = &(if english { &en } else { &fr })[pick(16)];
            let end = &(if english { &end_en } else { &end_fr })[pick(12)];
            let date = format!("{}-{:02}-{:02}", 2019 + pick(8), pick(12) + 1, pick(28) + 1);
            let (x, y) = (themes[a], themes[b]);
            let (s, w) = match pick(6) {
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
                break (s, a, b, w);
            }
        };
        output.write_all(&(s.len() as u32).to_le_bytes())?;
        output.write_all(s.as_bytes())?;
        let v = |id: usize| &vectors[(56 + id) * 772..(57 + id) * 772];
        if weight == 1.0 {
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
    output.flush()
}
