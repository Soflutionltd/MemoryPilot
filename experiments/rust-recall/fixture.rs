//! Synthetic corpus with no dependence on local session data.
use crate::{encode, Result, SIZE};
use std::{
    fs,
    io::{BufWriter, Write},
};
const ACTIONS: [&str; 15] = [
    "verified",
    "repaired",
    "documented",
    "tested",
    "isolated",
    "measured",
    "traced",
    "reviewed",
    "reproduced",
    "simulated",
    "restored",
    "configured",
    "replayed",
    "monitored",
    "profiled",
];

fn save(path: &str, bytes: &[u8]) -> Result<()> {
    fs::File::create_new(path)?.write_all(bytes)?;
    Ok(())
}

pub(super) fn generate(count: usize, teacher: bool) -> Result<()> {
    let source: serde_json::Value = serde_json::from_str(include_str!("synthetic.json"))?;
    let topics: Vec<String> = serde_json::from_value(source["topics"].clone())?;
    let notes: Vec<String> = serde_json::from_value(source["notes"].clone())?;
    let mut tasks: Vec<(String, usize)> = serde_json::from_value(source["tasks"].clone())?;
    let negatives = tasks.split_off(12);
    let supplied = if teacher {
        Some(fs::read("teacher.bin")?)
    } else {
        None
    };
    if supplied
        .as_ref()
        .is_some_and(|weights| weights.len() != notes.len() * SIZE)
    {
        return Err("wrong teacher vector count".into());
    }
    let mut head = BufWriter::new(fs::File::create_new("head.bin")?);
    let mut anchors = Vec::new();
    for (i, note) in notes.iter().enumerate() {
        let row = if let Some(weights) = &supplied {
            weights[i * SIZE..(i + 1) * SIZE].try_into()?
        } else {
            encode(note)
        };
        let scale = crate::scale(&row);
        if !scale.is_finite() || scale <= 0.0 {
            return Err("invalid scale".into());
        }
        head.write_all(&(note.len() as u32).to_le_bytes())?;
        head.write_all(note.as_bytes())?;
        head.write_all(&row)?;
        anchors.push(
            row[4..]
                .iter()
                .map(|&v| v as i8 as f32 * scale)
                .collect::<Vec<_>>(),
        );
    }
    head.flush()?;
    let targets = [
        234, 12345, 22222, 33000, 45678, 57555, 67890, 75321, 89001, 99991, 134510, 302101, 475001,
        591807, 680453, 749012, 817202, 903759, 943214, 999999,
    ];
    let mut output = BufWriter::new(fs::File::create_new("synthetic.bin")?);
    for ordinal in 0..(count - notes.len()) {
        let mut code = ((ordinal as u64 * 1_048_583) % 225u64.pow(3)) as usize;
        // Anchor rows cycle through the same 15 topics as topics.txt.
        // Vary representatives within each topic.
        let anchor = |part: usize| part % 15 + 15 * ((part / 15) % 6);
        let [first, second, third] = [code % 225, code / 225 % 225, code / 50625].map(anchor);
        let mut phrase = || {
            let part = code % 225;
            code /= 225;
            format!("{} {}", ACTIONS[part / 15], topics[part % 15])
        };
        let text = format!(
            "Engineering: {} after we {}. Follow-up: {}.",
            phrase(),
            phrase(),
            phrase()
        );

        let row_id = ordinal + notes.len() + 1;
        if targets.contains(&row_id) {
            tasks.push((text.trim_start_matches("Engineering: ").to_owned(), row_id));
        }
        let mut values = [0.0_f32; 768];
        let mut peak = 0.0_f32;
        let mut norm = 0.0_f32;
        for (i, value) in values.iter_mut().enumerate() {
            *value = anchors[first][i] * 3.0 + anchors[second][i] * 2.0 + anchors[third][i];
            peak = peak.max(value.abs());
            norm += *value * *value;
        }
        let scale = peak / 127.0;
        let mut vector = [0u8; 768];
        for (target, value) in vector.iter_mut().zip(values) {
            *target = (value / scale).round() as i8 as u8;
        }

        output.write_all(&(text.len() as u32).to_le_bytes())?;
        output.write_all(text.as_bytes())?;
        output.write_all(&(scale / norm.sqrt()).to_le_bytes())?;
        output.write_all(&vector)?;
    }
    output.flush()?;
    tasks.extend(negatives);
    let order = [0, 4, 8, 1, 5, 9, 2, 6, 10, 3, 7, 11]
        .into_iter()
        .chain(12..tasks.len());
    let (questions, expected): (Vec<_>, Vec<_>) = order.map(|index| tasks[index].clone()).unzip();
    save(
        &format!("workload{count}.json"),
        &serde_json::to_vec(&questions)?,
    )?;
    save(
        &format!("expected{count}.json"),
        &serde_json::to_vec(&expected)?,
    )?;
    Ok(())
}
