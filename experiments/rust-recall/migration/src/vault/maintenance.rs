use super::*;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::collections::HashSet;
mod conflict {
    use super::*;
    include!("../../../../../crates/memorypilot-core/src/db/conflicts_rules.rs");
    pub(super) fn allowed(kind: &str, all: bool) -> bool {
        !SKIP_KINDS.contains(&kind) && (all || DURABLE_KINDS.contains(&kind))
    }
    pub(super) fn signals(a: &str, b: &str) -> Vec<&'static str> {
        let mut flags = Vec::new();
        if (negation_count(a) == 0) != (negation_count(b) == 0) {
            flags.push("negation on one side");
        }
        let (old, new) = (values(a), values(b));
        if !old.is_empty() && !new.is_empty() && old.is_disjoint(&new) {
            flags.push("different values");
        }
        if has_change_marker(b) {
            flags.push("newer one says it changed");
        }
        flags
    }
}
include!("../../../../../crates/memorypilot-core/src/db/supersede_rules.rs");
fn replacement(old: &Memory, new: &Memory, cos: f32, a: &str, b: &str) -> Option<&'static str> {
    if SKIP_KINDS.contains(&old.kind.as_str())
        || SKIP_KINDS.contains(&new.kind.as_str())
        || !compatible_kinds(&old.kind, &new.kind)
        || !(0.86..=0.995).contains(&cos)
    {
        return None;
    }
    let objects = replaced_objects(b);
    if objects.iter().any(|o| a.contains(o)) && !objects.iter().any(|o| b.matches(o).count() > 1) {
        return Some("explicit replacement");
    }
    if cos >= BARE_MARKER_MIN_COSINE
        && CHANGE_MARKERS.iter().any(|m| b.contains(m))
        && !CHANGE_MARKERS.iter().any(|m| a.contains(m))
    {
        return Some("explicit change");
    }
    let left = conflict::values(a);
    let right = conflict::values(b);
    (cos >= 0.93
        && old.kind == new.kind
        && STATUS_KINDS.contains(&old.kind.as_str())
        && !left.is_empty()
        && !right.is_empty()
        && left.is_disjoint(&right)
        && jaccard(&subject_words(a), &subject_words(b)) >= 0.5)
        .then_some("status update")
}
pub(super) fn cosine(a: &[u8], b: &[u8]) -> Result<f32> {
    if a.len() != 772 || a.len() != b.len() {
        return Err("Invalid embedding size".into());
    }
    let (mut aa, mut bb, mut ab) = (0i32, 0i32, 0i32);
    for (&x, &y) in a[4..].iter().zip(&b[4..]) {
        let (x, y) = (x as i8 as i32, y as i8 as i32);
        aa += x * x;
        bb += y * y;
        ab += x * y;
    }
    if aa == 0 || bb == 0 {
        return Err("Invalid embedding".into());
    }
    Ok(ab as f32 / (aa as f32 * bb as f32).sqrt())
}
fn eligible(d: &Details) -> bool {
    d.importance < 4
        && !d.tags.contains("pinned")
        && !d.tags.contains("critical")
        && !d.tags.contains("unsuperseded")
}
fn bump(m: &Memory, d: &Details) -> Result<(Memory, Details)> {
    let mut m = m.clone();
    let mut d = d.clone();
    m.revision = m.revision.checked_add(1).ok_or("Revision overflow")?;
    d.updated = now();
    Ok((m, d))
}
impl Session<'_> {
    pub(super) fn compare(
        &mut self,
        action: &str,
        args: &Value,
        filter: Option<&Scope>,
    ) -> Result<Value> {
        let state = &self.vault.state;
        let limit = args["limit"].as_u64().unwrap_or(30) as usize;
        let threshold = args["threshold"].as_f64().unwrap_or(match action {
            "dedupe_report" => 0.7,
            "find_conflicts" => 0.82,
            _ => 0.95,
        });
        if action == "consolidate_memories" && !(0.8..=0.999).contains(&threshold) {
            return Err("Invalid consolidation threshold".into());
        }
        let mut groups = BTreeMap::new();
        let mut skipped = 0;
        for m in self
            .list(false)
            .filter(|m| m.reliable() && filter.is_none_or(|s| s == &m.scope))
        {
            if action == "find_conflicts" && !conflict::allowed(&m.kind, args["all_kinds"] == true)
            {
                continue;
            }
            let d = state.details.get(&m.id).ok_or("Missing provenance")?;
            if action == "consolidate_memories"
                && (!eligible(d)
                    || !matches!(
                        m.kind.as_str(),
                        "fact"
                            | "milestone"
                            | "note"
                            | "todo"
                            | "bug"
                            | "transcript"
                            | "problem"
                            | "snippet"
                    ))
            {
                continue;
            }
            let vector = state.vectors.get(&m.id);
            if vector.is_none() && action != "dedupe_report" {
                skipped += 1;
                continue;
            }
            let lower = conflict::lower_padded(&m.content);
            let words = lower
                .split_whitespace()
                .map(String::from)
                .collect::<HashSet<_>>();
            groups
                .entry(&m.scope)
                .or_insert_with(Vec::new)
                .push((m, d, vector, lower, words));
        }
        let mut suggestions = Vec::new();
        let mut writes = Vec::new();
        for items in groups.values_mut() {
            items.sort_by_key(|r| &r.1.created);
            let mut taken = BTreeSet::new();
            for (i, (old, prior, vector, a, words)) in items.iter().enumerate() {
                if taken.contains(&i) {
                    continue;
                }
                for (j, (new, current, other, b, tokens)) in
                    items.iter().enumerate().skip(i + 1).rev()
                {
                    if taken.contains(&j) {
                        continue;
                    }
                    let score = if action == "dedupe_report" {
                        jaccard(words, tokens) as f32
                    } else {
                        cosine(
                            vector.ok_or("Missing vector")?,
                            other.ok_or("Missing vector")?,
                        )?
                    };
                    if action != "supersede_outdated" && score < threshold as f32 {
                        continue;
                    }
                    let flags = match action {
                        "dedupe_report" => vec!["word overlap"],
                        "find_conflicts" if score <= 0.985 => conflict::signals(a, b),
                        "find_conflicts" => continue,
                        "supersede_outdated"
                            if eligible(prior) && current.created > prior.created =>
                        {
                            replacement(old, new, score, a, b).into_iter().collect()
                        }
                        "supersede_outdated" => continue,
                        "consolidate_memories"
                            if old.kind == new.kind
                                && jaccard(words, tokens) >= 0.6
                                && conflict::signals(a, b).is_empty()
                                && conflict::signals(b, a).is_empty() =>
                        {
                            vec!["restatement"]
                        }
                        _ => continue,
                    };
                    if flags.is_empty() {
                        continue;
                    }
                    if matches!(action, "consolidate_memories" | "supersede_outdated") {
                        let (mut record, mut details) = bump(old, prior)?;
                        let mut meta: Value = serde_json::from_str(&details.meta)?;
                        if !meta.is_object() {
                            return Err("Malformed metadata".into());
                        }
                        meta["superseded_by"] = json!(new.id);
                        meta["importance_before_supersede"] = json!(details.importance);
                        details.meta = meta.to_string();
                        if action == "consolidate_memories" {
                            record.archived = true;
                            let (winner, mut combined) = bump(new, current)?;
                            combined.tags.extend(prior.tags.iter().cloned());
                            combined.importance = combined.importance.max(prior.importance);
                            writes.push((winner, combined));
                        } else {
                            record.superseded = true;
                            details.tags.insert("superseded".into());
                            details.importance = 1;
                        }
                        writes.push((record, details));
                        taken.insert(i);
                        taken.insert(j);
                    }
                    suggestions.push((score,json!({"older":{"id":old.id,"content":conflict::clip(&old.content,300)},"newer":{"id":new.id,"content":conflict::clip(&new.content,300)},"similarity":score,"signals":flags})));
                    if taken.contains(&i) {
                        break;
                    }
                    if suggestions.len() > 10000 {
                        return Err("Too many pairs, narrow the project".into());
                    }
                }
            }
        }
        suggestions.sort_by(|a, b| b.0.total_cmp(&a.0));
        let count = suggestions.len();
        let applied = args["apply"] == true && !writes.is_empty();
        if applied {
            self.batch(writes)?;
        }
        Ok(
            json!({"count":count,"applied":applied,"missing_vectors":skipped,"pairs":suggestions.into_iter().take(limit).map(|p|p.1).collect::<Vec<_>>()}),
        )
    }
    pub(super) fn compact(&mut self, args: &Value, filter: Option<&Scope>) -> Result<Value> {
        let days = args["age_days"].as_i64().unwrap_or(14);
        let max = args["importance_max"].as_i64().unwrap_or(3);
        let today = DateTime::<Utc>::from(std::time::SystemTime::now());
        let mut groups = BTreeMap::<Scope, Vec<(&Memory, &Details)>>::new();
        let state = &self.vault.state;
        for m in self.list(false) {
            if !m.reliable()
                || !self.allowed(&m.scope, true)
                || filter.is_some_and(|p| p != &m.scope)
                || state.expiry.contains_key(&m.id)
                || restricted(&m.kind, &m.content)
                || !matches!(
                    m.kind.as_str(),
                    "fact" | "bug" | "snippet" | "note" | "event" | "context"
                )
            {
                continue;
            }
            let d = state.details.get(&m.id).ok_or("Missing details")?;
            if !eligible(d)
                || d.importance > max
                || d.tags.contains("capsule")
                || d.tags.contains("compressed")
            {
                continue;
            }
            if (today - DateTime::parse_from_rfc3339(&d.updated)?.to_utc()).num_days() >= days {
                groups.entry(m.scope.clone()).or_default().push((m, d));
            }
        }
        let mut batch = Vec::new();
        let mut capsules = 0;
        let mut compressed = 0;
        if groups.values().map(Vec::len).sum::<usize>() >= 3 {
            for (scope, group) in groups {
                let name = match &scope {
                    Scope::Global => None,
                    Scope::Project(p) => Some(p.as_str()),
                };
                for chunk in group.chunks(10).filter(|c| c.len() > 1) {
                    let texts = chunk
                        .iter()
                        .map(|(m, _)| m.content.clone())
                        .collect::<Vec<_>>();
                    let kinds = chunk
                        .iter()
                        .map(|(m, _)| m.kind.clone())
                        .collect::<Vec<_>>();
                    let summary = crate::gc::capsule_summary(&texts, &kinds, name);
                    let (capsule,mut details)=self.addition(&json!({"project":name,"kind":"note","content":summary,"tags":["capsule","compressed"]}))?;
                    if capsule.scope != scope {
                        return Err("Ambiguous capsule project".into());
                    }
                    details.meta =
                        json!({"sources":chunk.iter().map(|(m,_)|&m.id).collect::<Vec<_>>()})
                            .to_string();
                    for (m, d) in chunk {
                        let (mut original, details) = bump(m, d)?;
                        original.archived = true;
                        batch.push((original, details));
                        compressed += 1;
                    }
                    batch.push((capsule, details));
                    capsules += 1;
                }
            }
        }
        let preview = args["preview"] == true;
        if !batch.is_empty() && !preview {
            self.batch(batch)?;
        }
        Ok(json!({"preview":preview,"capsules":capsules,"compressed":compressed,"deleted":0}))
    }
    pub(super) fn maintenance(
        &mut self,
        name: &str,
        args: &Value,
        filter: Option<&Scope>,
    ) -> Result<Value> {
        if name == "cleanup_expired" {
            let state = &self.vault.state;
            let mut items = Vec::new();
            for id in state.expiry.keys().filter(|id| !state.live(id)) {
                let Some(record) = state.records.get(id).and_then(|v| v.last()) else {
                    continue;
                };
                if !self.allowed(&record.scope, true) || restricted(&record.kind, &record.content) {
                    continue;
                }
                let mut m = record.clone();
                m.archived = true;
                m.revision = m.revision.checked_add(1).ok_or("Revision overflow")?;
                let mut details = state.details.get(id).cloned().ok_or("Missing details")?;
                details.updated = now();
                items.push((m, details));
            }
            let count = items.len();
            if count != 0 {
                self.vault.append(Event::Expired {
                    app: self.app.clone(),
                    items,
                })?;
            }
            return Ok(json!({"archived":count,"deleted":0}));
        }
        if name == "run_gc" && args["preview"] != true && args["dry_run"] != true {
            return Err("Permanent deletion disabled".into());
        }
        let state = &self.vault.state;
        let mut by_kind = BTreeMap::<String, usize>::new();
        let mut by_project = BTreeMap::<String, usize>::new();
        let mut by_importance = BTreeMap::<i64, usize>::new();
        let (mut pinned, mut stale, mut total_days, mut missing) = (0, 0, 0, 0);
        let mut targets = Vec::new();
        let today = DateTime::<Utc>::from(std::time::SystemTime::now());
        let global = Scope::Global;
        let project = if args["project"] == "global" {
            Some(&global)
        } else {
            filter
        };
        if name == "bulk_delete"
            && ![
                "kind",
                "project",
                "tag",
                "older_than_days",
                "importance_max",
            ]
            .iter()
            .any(|k| !args[*k].is_null())
        {
            return Err("Explicit filter required".into());
        }
        for m in self
            .list(false)
            .filter(|m| project.is_none_or(|s| *s == m.scope))
        {
            let d = state.details.get(&m.id).ok_or("Missing provenance")?;
            let days = (today - DateTime::parse_from_rfc3339(&d.created)?.to_utc())
                .num_days()
                .max(0);
            *by_kind.entry(m.kind.clone()).or_default() += 1;
            *by_project
                .entry(match &m.scope {
                    Scope::Project(name) => name.clone(),
                    Scope::Global => "(global)".into(),
                })
                .or_default() += 1;
            *by_importance.entry(d.importance).or_default() += 1;
            total_days += days;
            if !state.vectors.contains_key(&m.id) {
                missing += 1;
            }
            if d.tags.contains("pinned") {
                pinned += 1;
            }
            if days > 90 && d.importance <= 2 {
                stale += 1;
            }
            if name == "bulk_delete"
                && args["kind"].as_str().is_none_or(|k| m.kind == k)
                && args["tag"].as_str().is_none_or(|t| d.tags.contains(t))
                && days >= args["older_than_days"].as_i64().unwrap_or(0)
                && d.importance <= args["importance_max"].as_i64().unwrap_or(5)
                || name == "run_gc"
                    && eligible(d)
                    && days >= args["age_days"].as_i64().unwrap_or(90)
                    && d.importance < args["importance_threshold"].as_i64().unwrap_or(3)
            {
                let (mut record, details) = bump(m, d)?;
                record.archived = true;
                targets.push((record, details));
            }
        }
        let count = targets.len();
        if name == "get_memory_health" {
            let total = by_kind.values().sum::<usize>();
            return Ok(
                json!({"total":total,"by_kind":by_kind,"by_project":by_project,"by_importance":by_importance,"pinned":pinned,"stale":stale,"missing_embeddings":missing,"average_age_days":total_days as f64/total.max(1) as f64,"archived":self.list(true).count()}),
            );
        }
        if let Some(expected) = args["confirm"].as_u64() {
            if expected != count as u64 {
                return Err("Preview count changed".into());
            }
            if count > 0 {
                self.batch(targets)?;
            }
            return Ok(json!({"archived":count,"deleted":0}));
        }
        Ok(json!({"preview":true,"count":count,"deleted":0}))
    }
}
