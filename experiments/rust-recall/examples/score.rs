//! Offline evaluation only. Never link the answer key into the retrieval binary.
use serde::Deserialize;
use std::io::{self, BufRead};

#[derive(Deserialize)]
struct Entry {
    pass: usize,
    index: usize,
    top: Vec<u64>,
    abstain: bool,
    ms: f64,
}
#[derive(Deserialize)]
struct Start {
    startup_ms: f64,
}
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn evaluate(labels: &[u64], log: impl BufRead) -> Result<serde_json::Value> {
    if labels.is_empty() {
        return Err("empty reference set".into());
    }
    let mut lines = log.lines();
    let start: Start = serde_json::from_str(&lines.next().ok_or("missing startup record")??)?;
    let mut answers = 0;
    let mut hits = 0;
    let mut refused = 0;
    let mut top_five = 0;
    let mut first = Vec::new();
    let mut latencies = Vec::new();
    let mut misses = Vec::new();
    for pass in 0..2 {
        for (index, &label) in labels.iter().enumerate() {
            let row: Entry = serde_json::from_str(&lines.next().ok_or("incomplete search log")??)?;
            if (row.pass, row.index) != (pass, index)
                || row.ms < 0.
                || row.top.contains(&0)
                || row.top.len() > 5
            {
                return Err("invalid or misaligned search record".into());
            }
            latencies.push(row.ms);
            let chosen = if row.abstain {
                0
            } else {
                *row.top.first().ok_or("empty answer")?
            };
            if pass == 1 {
                if first[index] != (chosen, row.top) {
                    return Err("search passes disagree".into());
                }
                continue;
            }
            if chosen != label {
                misses.push(index + 1);
            }
            answers += usize::from(chosen != 0);
            hits += usize::from(chosen != 0 && chosen == label);
            refused += usize::from(chosen == 0 && label == 0);
            top_five += usize::from(row.top.contains(&label));
            first.push((chosen, row.top));
        }
    }
    if lines.next().is_some() {
        return Err("unexpected extra search record".into());
    }
    let n = labels.len();
    let missing = labels.iter().filter(|&&id| id == 0).count();
    latencies.sort_by(f64::total_cmp);
    Ok(serde_json::json!({
        "questions": n, "positive_cases": n-missing,"missing_cases":missing,
        "answers":answers,"correct_answers":hits,"correct_abstentions":refused,
        "correct_decisions":hits+refused,"top_five":top_five,
        "precision":(answers>0).then(||hits as f64/answers as f64),
        "recall":(n>missing).then(||hits as f64/(n-missing) as f64),
        "misses_one_based":misses,"startup_ms":start.startup_ms,
        "median_ms":(latencies[n-1]+latencies[n])/2.,
        "p95_ms":latencies[(latencies.len()*95).div_ceil(100)-1],
        "max_ms":latencies.last(),"over_or_equal_1s":latencies.iter().filter(|&&v|v>=1000.).count()
    }))
}
fn main() -> Result<()> {
    let labels: Vec<u64> = serde_json::from_slice(&std::fs::read("expected1000000.json")?)?;
    println!("{}", evaluate(&labels, io::stdin().lock())?);
    Ok(())
}

#[test]
fn abstention_is_not_precision_and_partial_logs_fail() {
    let start = "{\"startup_ms\":2}\n";
    let pass = |p| {
        format!("{{\"pass\":{p},\"index\":0,\"ms\":1,\"abstain\":true,\"top\":[12]}}\n{{\"pass\":{p},\"index\":1,\"ms\":2,\"abstain\":true,\"top\":[]}}\n")
    };
    let single = format!("{start}{}", pass(0));
    assert!(evaluate(&[12, 0], single.as_bytes()).is_err());
    let both = single + &pass(1);
    let summary = evaluate(&[12, 0], both.as_bytes()).unwrap();
    assert_eq!(summary["correct_decisions"], 1);
    assert_eq!(summary["top_five"], 1);
    assert!(summary["precision"].is_null());
    assert_eq!(summary["median_ms"], 1.5);
    assert!(evaluate(&[12, 0], both.replacen("[12]", "[10]", 1).as_bytes()).is_err());
}
