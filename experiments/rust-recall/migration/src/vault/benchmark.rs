//! Measure generated probes against the requesting application's view only.
use super::*;
use rust_recall_lab::VerifiedEngine;
use serde_json::{json, Value};
use std::time::Instant;

fn entities(m: &Memory) -> BTreeSet<(String, String)> {
    let project = match &m.scope {
        Scope::Project(name) => Some(name.as_str()),
        Scope::Global => None,
    };
    crate::corpus::extract_entities(&m.content, project)
        .into_iter()
        .map(|e| (e.kind.to_owned(), e.value))
        .collect()
}
fn coherence(rows: &[&Memory]) -> f64 {
    let groups = rows.iter().take(5).map(|m| entities(m)).collect::<Vec<_>>();
    let mut pairs = 0;
    let mut linked = 0;
    for (i, group) in groups.iter().enumerate() {
        for other in &groups[..i] {
            pairs += 1;
            linked += usize::from(!group.is_disjoint(other));
        }
    }
    if pairs == 0 {
        1.0
    } else {
        linked as f64 / pairs as f64
    }
}
impl Session<'_> {
    pub(super) fn benchmark(
        &mut self,
        model: Option<&VerifiedEngine>,
        search: bool,
        args: &Value,
    ) -> Result<Value> {
        let limit = args["scenario_limit"]
            .as_u64()
            .unwrap_or(if search { 20 } else { 12 }) as usize;
        let mut cache = search::SearchCache::default();
        let candidates = self
            .list(false)
            .filter(|m| m.reliable() && m.kind != "transcript" && !restricted(&m.kind, &m.content))
            .filter_map(|m| {
                let query = m
                    .content
                    .split_whitespace()
                    .filter(|w| w.len() > 2 && w.len() < 80)
                    .take(6)
                    .collect::<Vec<_>>()
                    .join(" ");
                (!query.is_empty()).then(|| (m.id.clone(), m.scope.clone(), query))
            })
            .collect::<Vec<_>>();
        let count = candidates.len().min(limit);
        if count == 0 {
            return Err("No eligible benchmark targets".into());
        }
        let mut timings = Vec::new();
        let mut scenarios = Vec::new();
        let (mut first, mut five, mut ten, mut ndcg, mut coherence_sum) = (0, 0, 0, 0.0, 0.0);
        for i in 0..count {
            let (id, scope, query) = &candidates[i * candidates.len() / count];
            if self.get(id).is_none() {
                return Err("Benchmark target expired".into());
            }
            let start = Instant::now();
            let response = if search {
                self.search(
                    &mut cache,
                    model.ok_or("Local models unavailable")?,
                    query,
                    None,
                    None,
                    10,
                )?
            } else {
                self.context(
                    "recall",
                    &json!({"hints":query,"explain":true}),
                    Some(scope.clone()),
                )?
            };
            let ms = start.elapsed().as_secs_f64() * 1000.0;
            timings.push(ms);
            let mut rows = Vec::new();
            for row in response[if search { "results" } else { "memories" }]
                .as_array()
                .ok_or("Missing benchmark results")?
            {
                let m = self
                    .get(row["id"].as_str().ok_or("Missing ID")?)
                    .ok_or("Inaccessible benchmark result")?;
                if !m.reliable()
                    || restricted(&m.kind, &m.content)
                    || (!search && m.scope != Scope::Global && &m.scope != scope)
                {
                    return Err("Unsafe benchmark result".into());
                }
                rows.push(m);
            }
            let rank = rows.iter().position(|m| m.id == *id).map(|p| p + 1);
            first += usize::from(rank == Some(1));
            five += usize::from(rank.is_some_and(|p| p <= 5));
            if let Some(position) = rank.filter(|p| *p <= 10) {
                ten += 1;
                ndcg += 1.0 / ((position + 1) as f64).log2();
            }
            coherence_sum += coherence(&rows);
            scenarios.push(json!({"rank":rank,"elapsed_ms":ms,"top1_hit":rank==Some(1),"top5_hit":rank.is_some_and(|p|p<=5)}));
        }
        timings.sort_by(f64::total_cmp);
        let pct = |n: f64| 100.0 * n / count as f64;
        Ok(
            json!({"status":"ok","scenario_count":count,"scenario_source_counts":{"generated":count},"memory_count":candidates.len(),
            "top1_hit_rate":pct(first as f64),"top5_hit_rate":pct(five as f64),
            "metrics":{"R@5":format!("{:.2}%",pct(five as f64)),"R@10":format!("{:.2}%",pct(ten as f64)),
            "NDCG@10":format!("{:.2}%",pct(ndcg)),"cluster_coherence":format!("{:.2}%",pct(coherence_sum)),
            "avg_search_ms":format!("{:.2}ms",timings.iter().sum::<f64>()/count as f64),
            "p50_ms":timings[(count-1)/2],"p95_ms":timings[(count*95).div_ceil(100)-1]},"scenarios":scenarios}),
        )
    }
}
