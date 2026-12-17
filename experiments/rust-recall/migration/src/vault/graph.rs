use super::*;
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{json, Value};

#[derive(Serialize, Deserialize, Clone)]
pub(super) struct Fact {
    pub(super) id: String,
    subject: String,
    predicate: String,
    object: String,
    valid_from: Option<String>,
    valid_to: Option<String>,
    confidence: f64,
    source_memory_id: Option<String>,
}
fn normalize(value: &str) -> String {
    value.to_lowercase().replace(' ', "_")
}
fn instant(value: &str, end: bool) -> Result<i64> {
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        return Ok(date
            .and_hms_opt(0, 0, 0)
            .ok_or("Date overflow")?
            .and_utc()
            .timestamp_millis()
            + if end { 86_399_999 } else { 0 });
    }
    Ok(DateTime::parse_from_rfc3339(value)?.timestamp_millis())
}
fn bounds(start: Option<&str>, end: Option<&str>) -> Result<(i64, i64)> {
    let first = start
        .map(|s| instant(s, false))
        .transpose()?
        .unwrap_or(i64::MIN);
    let last = end
        .map(|s| instant(s, true))
        .transpose()?
        .unwrap_or(i64::MAX);
    if last < first {
        return Err("Invalid time range".into());
    }
    Ok((first, last))
}
fn optional(cell: &Cell) -> Result<Option<&str>> {
    if *cell == Cell::Null {
        Ok(None)
    } else {
        Ok(Some(text(cell)?))
    }
}
fn now() -> i64 {
    DateTime::<Utc>::from(std::time::SystemTime::now()).timestamp_millis()
}
impl State {
    pub(super) fn facts(&mut self, base: &Transfer, relation: &Relation) -> Result<()> {
        base.visit(relation, |row| {
            let get = |key| -> Result<&Cell> { Ok(&row[column(relation, key)?]) };
            let confidence = match *get("confidence")? {
                Cell::RealBits(n) => f64::from_bits(n),
                Cell::Int(n) => n as f64,
                Cell::Null => 1.0,
                _ => return Err("Invalid confidence".into()),
            };
            let fact = Fact {
                id: text(get("id")?)?.into(),
                subject: clean(text(get("subject")?)?),
                predicate: clean(text(get("predicate")?)?),
                object: clean(text(get("object")?)?),
                valid_from: optional(get("valid_from")?)?.map(String::from),
                valid_to: optional(get("valid_to")?)?.map(String::from),
                confidence,
                source_memory_id: optional(get("source_memory_id")?)?.map(String::from),
            };
            fact.range()?;
            if self.facts.insert(fact.id.clone(), fact).is_some() {
                return Err("Duplicate fact".into());
            }
            Ok(())
        })
    }
    pub(super) fn edge(
        &mut self,
        source: &str,
        target: &str,
        start: &Cell,
        end: &Cell,
    ) -> Result<()> {
        let (first, last) = bounds(optional(start)?, optional(end)?)?;
        self.edges
            .entry(source.into())
            .or_default()
            .insert((target.into(), first, last));
        Ok(())
    }
}
impl Fact {
    fn range(&self) -> Result<(i64, i64)> {
        bounds(self.valid_from.as_deref(), self.valid_to.as_deref())
    }
    fn visible(&self, session: &Session<'_>, write: bool) -> bool {
        match self.source_memory_id.as_ref() {
            Some(id) => session
                .get(id)
                .is_some_and(|m| m.reliable() && session.allowed(&m.scope, write)),
            None => session.allowed(&Scope::Global, write),
        }
    }
}

impl Session<'_> {
    pub fn traverse(&self, id: &str, depth: usize, as_of: Option<&str>) -> Result<Vec<&Memory>> {
        if !(1..=5).contains(&depth) {
            return Err("Invalid traversal depth".into());
        }
        let at = as_of
            .map(|s| instant(s, false))
            .transpose()?
            .unwrap_or_else(now);
        let mut found = Vec::new();
        let mut seen = BTreeSet::from([id.to_owned()]);
        let mut frontier = vec![id.to_owned()];
        for _ in 0..depth {
            let mut next = Vec::new();
            for key in frontier {
                for m in self.related_at(&key, at) {
                    if seen.insert(m.id.clone()) {
                        next.push(m.id.clone());
                        found.push(m);
                    }
                }
            }
            frontier = next;
        }
        Ok(found)
    }
    pub fn knowledge(&mut self, action: &str, args: &Value) -> Result<Value> {
        let value = |k: &str| args[k].as_str().ok_or("Missing field");
        let facts = &self.vault.state.facts;
        if matches!(action, "kg_add" | "kg_invalidate") {
            let fields = [value("subject")?, value("predicate")?, value("object")?];
            if fields.iter().any(|s| !valid(s) || clean(s) != *s) {
                return Err("Invalid fact".into());
            }
            let [subject, predicate, object] = fields.map(normalize);
            let source = args["source_memory_id"].as_str().map(String::from);
            let matches = |fact: &&Fact| {
                fact.subject == subject
                    && fact.predicate == predicate
                    && fact.object == object
                    && fact.valid_to.is_none()
                    && fact.visible(self, true)
            };
            if action == "kg_invalidate" {
                let end = args["ended"].as_str().map(String::from).unwrap_or_else(|| {
                    DateTime::<Utc>::from(std::time::SystemTime::now()).to_rfc3339()
                });
                instant(&end, true)?;
                let mut updates = Vec::new();
                for item in facts
                    .values()
                    .filter(matches)
                    .filter(|item| source.is_none() || item.source_memory_id == source)
                {
                    if !updates.is_empty() {
                        return Err("Ambiguous fact, specify a single source".into());
                    }
                    let mut fact = item.clone();
                    fact.valid_to = Some(end.clone());
                    fact.range()?;
                    updates.push(fact);
                }
                let count = updates.len();
                if count > 0 {
                    self.vault.append(Event::Facts(updates))?;
                }
                return Ok(json!({"invalidated":count}));
            }
            if let Some(item) = facts
                .values()
                .filter(matches)
                .find(|f| f.source_memory_id == source)
            {
                return Ok(json!({"triple_id":item.id,"already_exists":true}));
            }
            let fact = Fact {
                id: new_id()?,
                subject,
                predicate,
                object,
                valid_from: args["valid_from"].as_str().map(String::from),
                valid_to: args["valid_to"].as_str().map(String::from),
                confidence: args["confidence"].as_f64().unwrap_or(1.),
                source_memory_id: source,
            };
            fact.range()?;
            if !fact.visible(self, true) || !(0.0..=1.0).contains(&fact.confidence) {
                return Err("Invalid or unauthorized fact".into());
            }
            let id = fact.id.clone();
            self.vault.append(Event::Facts(vec![fact]))?;
            return Ok(json!({"triple_id":id,"already_exists":false}));
        }
        let entity = args["entity"].as_str().map(normalize);
        let direction = args["direction"].as_str().unwrap_or("both");
        if !matches!(action, "kg_query" | "kg_timeline" | "kg_stats")
            || !matches!(direction, "both" | "outgoing" | "incoming")
        {
            return Err("Unsupported graph query".into());
        }
        let instant_query = args["as_of"]
            .as_str()
            .map(|s| instant(s, false))
            .transpose()?;
        let current = now();
        let mut records = Vec::new();
        let mut entities = BTreeSet::new();
        let mut active = 0;
        for fact in facts.values().filter(|f| f.visible(self, false)) {
            let (start, end) = fact.range()?;
            if instant_query.is_some_and(|at| at < start || at > end) {
                continue;
            }
            let out = direction != "incoming" && entity.as_ref().is_none_or(|e| *e == fact.subject);
            let incoming =
                direction != "outgoing" && entity.as_ref().is_none_or(|e| *e == fact.object);
            if !out && !incoming {
                continue;
            }
            let present = (start..=end).contains(&current);
            active += usize::from(present);
            entities.extend([&fact.subject, &fact.object]);
            let mut entry = serde_json::to_value(fact)?;
            entry["current"] = json!(present);
            entry["direction"] = json!(if out { "outgoing" } else { "incoming" });
            records.push((start, entry));
        }
        if action == "kg_stats" {
            return Ok(json!({"total":records.len(),"active":active,"entities":entities.len()}));
        }
        records.sort_by_key(|r| r.0);
        let items = records
            .into_iter()
            .map(|(_, entry)| entry)
            .collect::<Vec<_>>();
        Ok(json!({"entity":entity,"count":items.len(),"facts":items}))
    }
}
