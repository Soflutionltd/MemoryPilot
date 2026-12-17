//! Separate offline check for the paired workload. No references enter retrieval.
use serde::Deserialize;
use std::io::{self, BufRead};

#[derive(Deserialize, PartialEq, Debug)]
struct Span {
    start: usize,
    end: usize,
}
#[derive(Deserialize)]
struct Entry {
    pass: usize,
    index: usize,
    abstain: bool,
    top: Vec<u64>,
    support: Option<Span>,
}

fn passage<'a>(text: &'a str, span: &Span) -> Option<&'a str> {
    text.get(span.start..span.end)
        .filter(|s| !s.trim().is_empty())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mode = std::env::args().nth(1);
    let fixture = match mode.as_deref() {
        None => include_str!("../fixtures/fresh.json"),
        Some("reader") => include_str!("../fixtures/reader.json"),
        Some("contrast") => include_str!("../fixtures/contrast.json"),
        Some("relations" | "relations-blind" | "relations-extra") => {
            include_str!("../fixtures/relations.json")
        }
        _ => return Err("unknown passage workload".into()),
    };
    let pairs: Vec<(String, String, String, String)> = serde_json::from_str(fixture)?;
    let queries: Vec<String> = serde_json::from_slice(&std::fs::read("workload1000000.json")?)?;
    let notes = std::fs::read_to_string("notes")?;
    let notes: Vec<_> = notes.lines().collect();
    let base = notes
        .len()
        .checked_sub(pairs.len())
        .ok_or("missing notes")?;
    let followup: Vec<(String, Option<String>)> =
        serde_json::from_str(if mode.as_deref() == Some("relations-extra") {
            include_str!("../fixtures/relations-extra.json")
        } else if mode.as_deref() == Some("relations-blind") {
            include_str!("../fixtures/relations-blind.json")
        } else {
            include_str!("../fixtures/followup.json")
        })?;
    let reserved: Vec<(String, Option<String>)> =
        serde_json::from_str(include_str!("../fixtures/reserved.json"))?;
    let followup = if queries.iter().eq(reserved.iter().map(|row| &row.0)) {
        reserved
    } else {
        followup
    };
    let paired = queries.len() == 2 * pairs.len();
    if !paired && (queries.len() != pairs.len() || queries.len() != followup.len()) {
        return Err("unexpected workload length".into());
    }
    let mut lines = io::stdin().lock().lines();
    let startup: serde_json::Value = serde_json::from_str(&lines.next().ok_or("missing header")??)?;
    if !startup["startup_ms"].is_number() {
        return Err("invalid header".into());
    }
    let mut accepted = 0;
    let mut verified = 0;
    let mut wrong_span = Vec::new();
    let mut first = Vec::new();
    for pass in 0..2 {
        for (index, query) in queries.iter().enumerate() {
            let pair = if paired { index / 2 } else { index };
            let (text, positive, negative, key) = &pairs[pair];
            let (expected, key) = if paired {
                if index % 2 == 0 {
                    (positive, Some(key))
                } else {
                    (negative, None)
                }
            } else {
                (&followup[index].0, followup[index].1.as_ref())
            };
            if notes[base + pair] != text || query != expected {
                return Err("misaligned fixture".into());
            }
            let row: Entry = serde_json::from_str(&lines.next().ok_or("incomplete search log")??)?;
            if (row.pass, row.index) != (pass, index) || row.abstain != row.support.is_none() {
                return Err("invalid support record".into());
            }
            if pass == 1 {
                if first[index] != (row.top, row.support) {
                    return Err("passages differ between runs".into());
                }
                continue;
            }
            if let Some(span) = &row.support {
                accepted += 1;
                let id = *row.top.first().ok_or("missing candidate")?;
                if let Some(key) = key.filter(|_| id as usize == base + pair + 1) {
                    if passage(text, span)
                        .ok_or("invalid byte range")?
                        .contains(key)
                    {
                        verified += 1;
                    } else {
                        wrong_span.push(index + 1);
                    }
                }
            }
            first.push((row.top, row.support));
        }
    }
    if lines.next().is_some() {
        return Err("extra rows".into());
    }
    println!(
        "{}",
        serde_json::json!({"accepted":accepted,"verified":verified,"right_document_wrong_span":wrong_span})
    );
    Ok(())
}

#[test]
fn rejects_broken_utf8_and_empty_evidence() {
    let text = "été";
    assert!(passage(text, &Span { start: 1, end: 3 }).is_none());
    assert!(passage(text, &Span { start: 0, end: 0 }).is_none());
    assert_eq!(passage(text, &Span { start: 0, end: 5 }), Some(text));
}
