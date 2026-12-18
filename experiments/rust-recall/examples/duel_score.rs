//! Evaluate externally. Never feed expected IDs or per-query scores to a search engine.
use serde::Deserialize;
use serde_json::{json, Value};
use std::fs;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
#[derive(Deserialize)]
struct Row {
    index: usize,
    pass: usize,
    rank: Vec<usize>,
    abstain: bool,
    us: u64,
    elapsed_us: u64,
}
fn metrics(samples: &[&Row], gold: &[usize]) -> Value {
    let mut time = vec![];
    let (mut expected, mut answered, mut correct, mut top, mut five, mut unfounded) =
        (0, 0, 0, 0, 0, 0);
    for row in samples {
        time.push(row.us);
        let id = gold[row.index];
        expected += usize::from(id != 0);
        let first = id != 0 && row.rank.first() == Some(&id);
        top += usize::from(first);
        five += usize::from(id != 0 && row.rank.contains(&id));
        if !row.abstain {
            answered += 1;
            correct += usize::from(first);
            unfounded += usize::from(id == 0);
        }
    }
    time.sort_unstable();
    let count = time.len();
    json!({"expected":expected,"answered":answered,"correct":correct,"wrong":answered-correct,"false_positive":unfounded,"top1":top,"top5":five,"n":count,
    "recall":correct as f64/expected as f64,"precision":(answered>0).then(||correct as f64/answered as f64),
    "median_us":(time[(count-1)/2]+time[count/2]) as f64/2.0,"p95_us":time[(count*95).div_ceil(100)-1],"max_us":time[count-1],"at_least_one_second":time.iter().filter(|v|**v>=1_000_000).count()})
}
fn score(log: &str, gold: &[usize]) -> Result<Value> {
    let mut lines = log.lines();
    let header: Value = serde_json::from_str(lines.next().ok_or("Missing header")?)?;
    let rows = lines
        .map(serde_json::from_str::<Row>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if rows.len() != 2 * gold.len()
        || gold.len() != 1000
        || gold.iter().filter(|id| **id == 0).count() != 200
    {
        return Err("Incomplete workload".into());
    }
    for (n, row) in rows.iter().enumerate() {
        if row.index != n % 1000
            || row.pass != n / 1000
            || row.rank.len() > 5
            || (!row.abstain && row.rank.is_empty())
            || row
                .rank
                .iter()
                .enumerate()
                .any(|(i, id)| !(1..=1_000_000).contains(id) || row.rank[..i].contains(id))
        {
            return Err("Invalid result order or ranking".into());
        }
    }
    let mut passes = vec![];
    for pass in rows.chunks(1000) {
        passes.push(json!({"all":metrics(&pass.iter().collect::<Vec<_>>(),gold),
        "fr":metrics(&pass.iter().step_by(2).collect::<Vec<_>>(),gold),
        "en":metrics(&pass.iter().skip(1).step_by(2).collect::<Vec<_>>(),gold)}));
    }
    Ok(
        json!({"ready_us":header["ready_us"].as_u64().ok_or("Invalid startup")?,"first_response_us":rows[0].elapsed_us,"passes":passes,
    "changed_decisions":rows[..1000].iter().zip(&rows[1000..]).filter(|(a,b)|a.abstain!=b.abstain || a.rank.first()!=b.rank.first()).count()}),
    )
}
fn main() -> Result<()> {
    let gold = serde_json::from_slice::<Vec<usize>>(&fs::read("gold.json")?)?;
    for engine in ["rust", "sql"] {
        println!(
            "{}",
            json!({"engine":engine,"metrics":score(&fs::read_to_string(format!("{engine}.jsonl"))?,&gold)?})
        );
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn separates_abstentions_wrong_answers_and_raw_rank() {
        let rows = [
            (vec![3], false),
            (vec![2, 4], true),
            (vec![5], false),
            (vec![6], true),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (rank, abstain))| Row {
            index,
            rank,
            abstain,
            pass: 0,
            us: index as u64,
            elapsed_us: 10,
        })
        .collect::<Vec<_>>();
        let counts = metrics(&rows.iter().collect::<Vec<_>>(), &[3, 4, 0, 0]);
        assert_eq!(counts["precision"], 0.5);
        assert_eq!(counts["recall"], 0.5);
        assert_eq!(counts["top5"], 2);
        assert_eq!(counts["false_positive"], 1);
        assert!(score("{\"ready_us\":1}", &[0; 1000]).is_err());
    }
}
