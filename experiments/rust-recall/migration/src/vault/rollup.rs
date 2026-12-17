use super::*;
#[derive(Serialize, Deserialize)]
pub(super) struct Summary {
    pub id: String,
    pub scope: Scope,
    pub level: String,
    pub title: String,
    pub summary: String,
    pub start: String,
    pub end: String,
    pub created: String,
    pub sources: Vec<(String, u64)>,
    pub children: Vec<String>,
    pub entities: BTreeSet<String>,
    pub salience: f64,
    pub count: usize,
    pub vector: Vec<u8>,
}
#[cfg(feature = "verified-search")]
mod build {
    use super::*;
    use rust_recall_lab::VerifiedEngine;
    use serde_json::{json, Value};
    fn identity(scope: &Scope, level: &str, keys: impl Serialize) -> Result<String> {
        Ok(format!(
            "ep-{}",
            Sha256::digest(bincode::serialize(&(scope, level, keys))?)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        ))
    }
    impl Session<'_> {
        pub(in crate::vault) fn rollup(
            &mut self,
            model: &VerifiedEngine,
            filter: Option<&Scope>,
        ) -> Result<Value> {
            let state = &self.vault.state;
            let mut groups = BTreeMap::<(Scope, String), Vec<(&Memory, &Details)>>::new();
            let mut scopes = BTreeSet::new();
            for m in state.records.values().filter_map(|v| v.last()) {
                if filter.is_some_and(|p| p != &m.scope) || !self.allowed(&m.scope, true) {
                    continue;
                }
                scopes.insert(m.scope.clone());
                if !m.reliable()
                    || !state.live(&m.id)
                    || matches!(
                        m.kind.as_str(),
                        "credential" | "secret" | "capsule" | "session_capsule"
                    )
                {
                    continue;
                }
                let d = state.details.get(&m.id).ok_or("Missing source metadata")?;
                if d.tags.contains("capsule") {
                    continue;
                }
                let at = chrono::DateTime::parse_from_rfc3339(&d.created)?
                    .to_utc()
                    .format("%Y-%m-%dT%H")
                    .to_string();
                groups
                    .entry((m.scope.clone(), at))
                    .or_default()
                    .push((m, d));
            }
            let mut summaries = Vec::new();
            let mut counts = [0usize; 3];
            let now = now();
            for ((scope, _), mut rows) in groups {
                if rows.len() < 2 {
                    continue;
                }
                rows.sort_by_key(|(_, d)| &d.created);
                let sources = rows
                    .iter()
                    .map(|(m, _)| (m.id.clone(), m.revision))
                    .collect::<Vec<_>>();
                let id = identity(&scope, "interval", &sources)?;
                let title = rows
                    .iter()
                    .max_by_key(|(_, d)| d.importance)
                    .ok_or("Empty interval")?
                    .0
                    .content
                    .chars()
                    .take(90)
                    .collect::<String>();
                let summary = rows
                    .iter()
                    .take(12)
                    .map(|(m, _)| {
                        format!("- [{}] {}", m.kind, crate::text::prefix(&m.content, 240))
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let vector = if let Some(v) = state.episodes.vector(&id) {
                    v
                } else {
                    counts[0] += 1;
                    model.document_vector(&format!("{title}\n{summary}"))?
                };
                let entities = rows
                    .iter()
                    .flat_map(|(m, _)| crate::corpus::extract_entities(&m.content, None))
                    .map(|e| e.value)
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .take(64)
                    .collect();
                let count = rows.len();
                let salience = rows.iter().map(|(_, d)| d.importance as f64).sum::<f64>()
                    / count as f64
                    + (count as f64).ln_1p();
                summaries.push(Summary {
                    id,
                    scope,
                    level: "interval".into(),
                    title,
                    summary,
                    start: rows[0].1.created.clone(),
                    end: rows[count - 1].1.created.clone(),
                    created: now.clone(),
                    sources,
                    children: vec![],
                    entities,
                    salience,
                    count,
                    vector,
                });
            }
            for (index, from, level, length) in
                [(1, "interval", "daily", 10), (2, "daily", "longterm", 7)]
            {
                let mut buckets = BTreeMap::<(Scope, String), Vec<&Summary>>::new();
                for child in summaries.iter().filter(|s| s.level == from) {
                    let day = chrono::DateTime::parse_from_rfc3339(&child.start)?
                        .to_utc()
                        .format("%Y-%m-%d")
                        .to_string();
                    buckets
                        .entry((child.scope.clone(), day[..length].into()))
                        .or_default()
                        .push(child);
                }
                let mut parents = Vec::new();
                for ((scope, date), group) in buckets {
                    if group.len() < 2 {
                        continue;
                    }
                    let children = group.iter().map(|c| c.id.clone()).collect::<Vec<_>>();
                    let id = identity(&scope, level, &children)?;
                    let title = format!("{date} · {} episodes", group.len());
                    let summary = group
                        .iter()
                        .take(12)
                        .map(|c| format!("- {} {}", c.start, c.title))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let vector = if let Some(v) = state.episodes.vector(&id) {
                        v
                    } else {
                        counts[index] += 1;
                        model.document_vector(&format!("{title}\n{summary}"))?
                    };
                    let entities = group
                        .iter()
                        .flat_map(|c| c.entities.iter().cloned())
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .take(64)
                        .collect();
                    let count = group.iter().map(|c| c.count).sum();
                    let salience =
                        group.iter().map(|c| c.salience).sum::<f64>() / group.len() as f64;
                    parents.push(Summary {
                        id,
                        scope,
                        level: level.into(),
                        title,
                        summary,
                        start: group[0].start.clone(),
                        end: group[group.len() - 1].end.clone(),
                        created: now.clone(),
                        sources: vec![],
                        children,
                        entities,
                        salience,
                        count,
                        vector,
                    });
                }
                summaries.extend(parents);
            }
            let total = summaries.len();
            if !state.episodes.same(&scopes, &summaries) {
                self.vault.append(Event::Rollup { scopes, summaries })?;
            }
            Ok(
                json!({"interval_created":counts[0],"daily_created":counts[1],"longterm_created":counts[2],"total":total}),
            )
        }
    }
}
