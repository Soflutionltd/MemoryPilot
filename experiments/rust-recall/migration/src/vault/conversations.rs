//! Cached positions only. Message bodies stay in authenticated blocks.
use super::*;
use chrono::DateTime;
use serde_json::{json, Value};

enum Role {
    User,
    Assistant,
}
mod secrets {
    pub fn redact(text: &str) -> String {
        super::clean(text)
    }
}
include!("../../../../../src/briefing_thread.rs");

#[derive(Serialize, Deserialize)]
pub(super) struct Delta {
    id: String,
    scope: Scope,
    title: String,
    tool: String,
    author: String,
    entries: Vec<(u64, i64, String, String, String)>,
}
struct Message {
    inline: Option<Box<str>>,
    block: u64,
    slot: usize,
    id: i64,
    at: String,
    role: String,
}
struct Conversation {
    scope: Scope,
    title: String,
    tool: String,
    messages: Vec<Message>,
}
#[derive(Default)]
pub(super) struct Archive {
    threads: BTreeMap<String, Conversation>,
    seen: BTreeMap<String, BTreeSet<u64>>,
    highest: i64,
    embedding: Option<usize>,
    body: usize,
}
#[derive(Serialize)]
pub struct Page {
    pub messages: Vec<Value>,
    pub next_offset: Option<usize>,
}

fn optional(cell: &Cell) -> Result<&str> {
    if *cell == Cell::Null {
        Ok("")
    } else {
        text(cell)
    }
}
impl Archive {
    pub(super) fn add(&mut self, delta: &Delta) {
        let thread = self
            .threads
            .entry(delta.id.clone())
            .or_insert_with(|| Conversation {
                scope: delta.scope.clone(),
                title: delta.title.clone(),
                tool: delta.tool.clone(),
                messages: Vec::new(),
            });
        let seen = self.seen.entry(delta.id.clone()).or_default();
        for (hash, id, role, at, body) in &delta.entries {
            seen.insert(*hash);
            self.highest = self.highest.max(*id);
            thread.messages.push(Message {
                inline: Some(body.as_str().into()),
                block: 0,
                slot: 0,
                id: *id,
                role: role.clone(),
                at: at.clone(),
            });
        }
        thread
            .messages
            .sort_by(|a, b| a.at.cmp(&b.at).then(a.id.cmp(&b.id)));
    }
    fn load(base: &Transfer) -> Result<Self> {
        let mut archive = Self::default();
        let manifest = base.manifest()?;
        let get = |name: &str| manifest.iter().find(|r| r.name == name);
        let (conversations, segments) = match (get("1.conversations"), get("1.segments")) {
            (Some(c), Some(s)) => (c, s),
            (None, None) => return Ok(archive),
            _ => return Err("Incomplete conversation snapshot".into()),
        };
        let id = column(conversations, "id")?;
        let project = column(conversations, "project")?;
        let title = column(conversations, "title")?;
        let tool = column(conversations, "tool")?;
        base.visit(conversations, |row| {
            let key = text(&row[id])?;
            let record = Conversation {
                scope: scope(&row[project])?,
                title: clean(optional(&row[title])?),
                tool: text(&row[tool])?.into(),
                messages: Vec::new(),
            };
            if archive.threads.insert(key.into(), record).is_some() {
                return Err("Duplicate conversation".into());
            }
            Ok(())
        })?;
        if let Some(origins) = get("1.origins") {
            let origin = column(origins, "id")?;
            let seen = column(origins, "seen")?;
            base.visit(origins, |row| {
                let key = text(&row[origin])?;
                if key.starts_with("gemini:") || key.starts_with("claude-ai:") {
                    if let Cell::Blob(bytes) = &row[seen] {
                        let (chunks, tail) = bytes.as_chunks::<8>();
                        if !tail.is_empty() {
                            return Err("Malformed origin".into());
                        }
                        archive.seen.insert(
                            key.into(),
                            chunks.iter().map(|b| u64::from_le_bytes(*b)).collect(),
                        );
                    }
                }
                Ok(())
            })?;
        }
        archive.embedding = segments.fields.iter().position(|k| k == "embedding");
        archive.body = column(segments, "text")?;
        let thread = column(segments, "conversation_id")?;
        let id = column(segments, "id")?;
        let role = column(segments, "role")?;
        let at = column(segments, "at")?;
        base.visit_at(segments, |block, slot, row| {
            let record = archive
                .threads
                .get_mut(text(&row[thread])?)
                .ok_or("Unknown conversation")?;
            let Cell::Int(id) = row[id] else {
                return Err("Invalid message ID".into());
            };
            archive.highest = archive.highest.max(id);
            let role = text(&row[role])?;
            if role != "title" {
                record.messages.push(Message {
                    inline: None,
                    block,
                    slot,
                    id,
                    role: role.into(),
                    at: optional(&row[at])?.into(),
                });
            }
            Ok(())
        })?;
        for record in archive.threads.values_mut() {
            record
                .messages
                .sort_unstable_by(|a, b| a.at.cmp(&b.at).then(a.id.cmp(&b.id)));
        }
        Ok(archive)
    }
}
struct Block<'a> {
    base: &'a Transfer,
    body: usize,
    number: Option<u64>,
    rows: Vec<Row>,
}
impl<'a> Block<'a> {
    fn open(base: &'a Transfer, archive: &Archive) -> Self {
        Self {
            base,
            body: archive.body,
            number: None,
            rows: Vec::new(),
        }
    }
    fn content<'b>(&'b mut self, m: &'b Message) -> Result<&'b str> {
        if let Some(content) = m.inline.as_deref() {
            return Ok(content);
        }
        if self.number != Some(m.block) {
            self.rows = self.base.read(m.block)?;
            self.number = Some(m.block);
        }
        text(
            self.rows
                .get(m.slot)
                .and_then(|row| row.get(self.body))
                .ok_or("Missing message")?,
        )
    }
}
impl Vault {
    pub(super) fn conversations(&self) -> Result<&Archive> {
        let cache = &self.state.conversations;
        if let Some(index) = cache.get() {
            return Ok(index);
        }
        let mut index = Archive::load(&self.base)?;
        for delta in &self.state.imports {
            index.add(delta);
        }
        for (old, new) in &self.state.moves {
            index.relocate(old, new);
        }
        Ok(cache.get_or_init(|| index))
    }
    /// Owner-only API. Not registered as an agent tool.
    pub fn daily_briefing(&self, hours: u32) -> Result<Value> {
        if !(1..=168).contains(&hours) {
            return Err("Invalid time window".into());
        }
        let until = DateTime::<chrono::Utc>::from(std::time::SystemTime::now()).timestamp_millis();
        let since = until - i64::from(hours) * 3600000;
        let archive = self.conversations()?;
        let mut reader = Block::open(&self.base, archive);
        let mut projects = BTreeMap::<String, Vec<Value>>::new();
        let mut invalid_dates = 0;
        for (id, record) in &archive.threads {
            let mut thread = Thread::default();
            for m in &record.messages {
                let role = match m.role.as_str() {
                    "user" => Role::User,
                    "assistant" => Role::Assistant,
                    _ => continue,
                };
                let Ok(stamp) = DateTime::parse_from_rfc3339(&m.at) else {
                    invalid_dates += 1;
                    continue;
                };
                if (since..=until).contains(&stamp.timestamp_millis()) {
                    thread.push(role, reader.content(m)?, &m.at, since, until);
                }
            }
            if thread.updated == 0 {
                continue;
            }
            let name = match &record.scope {
                Scope::Project(name) => name.as_str(),
                Scope::Global => "unassigned",
            };
            projects.entry(clean(name)).or_default().push(json!({
                "thread":id,"source":record.tool,"updated_ms":thread.updated,"pending":thread.pending,
                "question":thread.question,"answer":excerpt(&thread.answer,500),"answered_ms":thread.answered,
                "previous_answers":thread.prior,"follow_up_evidence":next_steps(&thread.answer)
            }));
        }
        for group in projects.values_mut() {
            group.sort_by_key(|item| std::cmp::Reverse(item["updated_ms"].as_i64()));
        }
        Ok(
            json!({"projects":projects,"invalid_dates":invalid_dates,"source":"indexed conversations","hours":hours}),
        )
    }
}

impl Session<'_> {
    #[cfg(feature = "verified-search")]
    pub(super) fn ingest(&mut self, args: &Value, scope: Scope) -> Result<Value> {
        if !self.allowed(&scope, true) {
            return Err("Unauthorized import".into());
        }
        let input = |key: &str| {
            args[key]
                .as_str()
                .filter(|s| valid(s))
                .ok_or("Missing source")
        };
        let tool = input("tool")?;
        if !matches!(tool, "claude-ai" | "gemini") {
            return Err("Unrecognized source".into());
        }
        let id = format!("{}:{}", tool, input("conversation_id")?);
        let archive = self.vault.conversations()?;
        if archive
            .threads
            .get(&id)
            .is_some_and(|thread| thread.scope != scope || thread.tool != tool)
        {
            return Err("Conversation scope mismatch".into());
        }
        let raw = args["messages"].as_array().ok_or("Missing messages")?;
        let mut batch = Delta {
            id: id.clone(),
            scope,
            title: clean(args["title"].as_str().unwrap_or_default()),
            tool: tool.into(),
            author: self.app.clone(),
            entries: Vec::new(),
        };
        let mut seen = BTreeSet::new();
        let mut highest = archive.highest;
        let date = |v: &Value| -> Result<Option<String>> {
            if v.is_null() {
                return Ok(None);
            }
            Ok(Some(
                DateTime::parse_from_rfc3339(v.as_str().ok_or("Invalid timestamp")?)?
                    .to_utc()
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            ))
        };
        let default = date(&args["date"])?.unwrap_or_else(now);
        for row in raw {
            let key = row["id"]
                .as_str()
                .filter(|s| valid(s))
                .ok_or("Missing message id")?;
            let role = match row["role"].as_str() {
                Some("human" | "user") => "user",
                Some("model" | "assistant") => "assistant",
                _ => return Err("Invalid message role".into()),
            };
            let text = row["text"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or("Missing message body")?;
            let at = date(&row["date"])?.unwrap_or_else(|| default.clone());
            let hash = key.bytes().fold(0xcbf29ce484222325_u64, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
            });
            if archive.seen.get(&id).is_some_and(|v| v.contains(&hash)) || !seen.insert(hash) {
                continue;
            }
            highest = highest.checked_add(1).ok_or("Message id overflow")?;
            batch
                .entries
                .push((hash, highest, role.into(), at, clean(text)));
        }
        let count = batch.entries.len();
        if count > 0 {
            self.vault.append(Event::Conversation(batch))?;
        }
        Ok(
            json!({"conversation_id":id,"new_messages":count,"segments_written":count,"received":raw.len()}),
        )
    }

    #[cfg(feature = "verified-search")]
    pub(super) fn within(
        &self,
        id: &str,
        query: &str,
        limit: usize,
        model: Option<&rust_recall_lab::VerifiedEngine>,
    ) -> Result<Value> {
        use crate::{speech, stemming};
        if query.len() > 4096 || !(1..=50).contains(&limit) {
            return Err("Invalid search window".into());
        }
        let archive = self.vault.conversations()?;
        let thread = archive
            .threads
            .get(id)
            .filter(|r| self.allowed(&r.scope, false))
            .ok_or("Unavailable")?;
        let terms = speech::query_terms(query);
        let stems = speech::word_tokens(&stemming::stem_query(query));
        let glued = speech::glued_pairs(&terms);
        let mut block = Block::open(&self.vault.base, archive);
        let mut matches = Vec::new();
        let mut vector = None;
        for m in &thread.messages {
            let body = clean(block.content(m)?);
            let tokens = speech::word_tokens(&body);
            let mut score = 0.;
            for term in &terms {
                let edits = speech::allowed_edits(term);
                if tokens.contains(term) {
                    score += 1.;
                } else if edits > 0
                    && tokens
                        .iter()
                        .any(|t| speech::edit_distance_within(term, t, edits).is_some())
                {
                    score += 0.6;
                }
            }
            if glued.iter().any(|term| tokens.contains(term)) {
                score += 1.;
            }
            if stems
                .iter()
                .any(|s| s.len() >= 4 && tokens.iter().any(|t| t.starts_with(s)))
            {
                score += 0.35;
            }
            if body.to_lowercase().contains(&query.to_lowercase()) {
                score += 2.;
            }
            if let (Some(model), Some(pos), None) = (model, archive.embedding, &m.inline) {
                if let Some(Cell::Blob(bytes)) = block.rows.get(m.slot).and_then(|r| r.get(pos)) {
                    if vector.is_none() {
                        vector = Some(model.query_vector(query)?);
                    }
                    let sim = super::maintenance::cosine(
                        vector.as_deref().ok_or("Missing query vector")?,
                        bytes,
                    )?;
                    if sim >= 0.48 {
                        score += sim;
                    }
                }
            }
            if score > 0. {
                let snippet: String = body.chars().take(500).collect();
                matches.push((
                    score,
                    json!({"message_id":m.id,"role":m.role,"at":m.at,"snippet":snippet}),
                ));
            }
        }
        matches.sort_by(|a, b| b.0.total_cmp(&a.0));
        Ok(
            json!({"conversation_id":id,"matches":matches.into_iter().take(limit).map(|p|p.1).collect::<Vec<_>>()}),
        )
    }
    pub fn conversation_ids(&self) -> Result<Vec<&str>> {
        Ok(self
            .vault
            .conversations()?
            .threads
            .iter()
            .filter(|(_, r)| self.allowed(&r.scope, false))
            .map(|(id, _)| id.as_str())
            .collect())
    }
    pub fn read_conversation(
        &self,
        id: &str,
        around: Option<i64>,
        at: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Page> {
        if !(1..=100).contains(&limit) || around.is_some() && at.is_some() {
            return Err("Invalid window".into());
        }
        let archive = self.vault.conversations()?;
        let record = archive
            .threads
            .get(id)
            .filter(|r| self.allowed(&r.scope, false))
            .ok_or("Unavailable")?;
        let messages = &record.messages;
        let center = if let Some(id) = around {
            Some(
                messages
                    .iter()
                    .position(|m| m.id == id)
                    .ok_or("Unknown message")?,
            )
        } else if let Some(date) = at {
            let instant = DateTime::parse_from_rfc3339(date)?;
            Some(
                messages
                    .iter()
                    .rposition(|m| DateTime::parse_from_rfc3339(&m.at).is_ok_and(|t| t <= instant))
                    .unwrap_or(0),
            )
        } else {
            None
        };
        let start = if offset == 0 {
            center.unwrap_or(0).saturating_sub(limit / 2)
        } else {
            offset
        }
        .min(messages.len());
        let end = (start + limit).min(messages.len());
        let mut block = Block::open(&self.vault.base, archive);
        let mut page = Vec::new();
        for m in &messages[start..end] {
            let content = clean(block.content(m)?);
            page.push(json!({"message_id":m.id,"role":m.role,"at":m.at,"text":content}));
        }
        Ok(Page {
            messages: page,
            next_offset: (end < messages.len()).then_some(end),
        })
    }
    pub fn find_conversations(
        &self,
        query: &str,
        project: Option<&Scope>,
        limit: usize,
    ) -> Result<Vec<Value>> {
        if query.trim().is_empty() || query.len() > 4096 || !(1..=250).contains(&limit) {
            return Err("Invalid query".into());
        }
        let query = query.to_lowercase();
        let mut matches = Vec::new();
        for (id, r) in &self.vault.conversations()?.threads {
            if !self.allowed(&r.scope, false) || project.is_some_and(|p| p != &r.scope) {
                continue;
            }
            if id == &query || r.title.to_lowercase().contains(&query) {
                matches.push(json!({"conversation_id":id,"title":r.title,"tool":r.tool,"message_count":r.messages.len(),"updated_at":r.messages.last().map(|m|&m.at)}));
            }
        }
        matches.sort_by(|a, b| b["updated_at"].as_str().cmp(&a["updated_at"].as_str()));
        matches.truncate(limit);
        Ok(matches)
    }
}

impl Archive {
    pub(super) fn relocate(&mut self, old: &Scope, new: &Scope) {
        for thread in self.threads.values_mut() {
            if &thread.scope == old {
                thread.scope.clone_from(new);
            }
        }
    }
    #[cfg(feature = "verified-search")]
    pub(super) fn scopes(&self) -> impl Iterator<Item = Scope> + '_ {
        self.threads.values().map(|t| t.scope.clone())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn word(s: &str) -> Cell {
        Cell::Text(s.as_bytes().to_vec())
    }
    #[test]
    fn pagination_scope_and_owner_briefing() -> Result<()> {
        let path = std::env::temp_dir().join(format!("mp-thread-{}", std::process::id()));
        let f = File::create_new(&path)?;
        std::fs::remove_file(path)?;
        let base = Transfer::from_file(f, &[7; 32])?;
        let fields = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        let first = base.append(
            1,
            "1.conversations".into(),
            fields("id title tool project"),
            [Ok(vec![word("a"), word("Topic"), word("demo"), word("A")])].into_iter(),
        )?;
        let stamp = DateTime::<chrono::Utc>::from(std::time::SystemTime::now()).to_rfc3339();
        let rows = [
            (4, "user", "continue"),
            (3, "action", "not a reply"),
            (1, "user", "hello"),
            (2, "assistant", "next step: review"),
        ]
        .into_iter()
        .map(|(id, role, body)| {
            Ok(vec![
                word("a"),
                Cell::Int(id),
                word(&stamp),
                word(role),
                word(body),
            ])
        });
        let second = base.append(
            2,
            "1.segments".into(),
            fields("conversation_id id at role text"),
            rows,
        )?;
        base.seal(&[first, second])?;
        let mut vault = Vault::provision(base, "owner")?;
        vault.set_full_default(true)?;
        let key = vault.connect("reader")?;
        let session = vault.session("owner", "reader", &key)?;
        let page = session.read_conversation("a", Some(2), None, 0, 2)?;
        assert_eq!(page.messages[0]["message_id"], 1);
        assert_eq!(page.next_offset, Some(2));
        let report = vault.daily_briefing(1)?;
        assert_eq!(report["projects"]["A"][0]["pending"], true);
        assert_eq!(report["projects"]["A"][0]["answer"], "next step: review");
        vault.limit("reader", Scope::Project("A".into()), Some(false))?;
        let session = vault.session("owner", "reader", &key)?;
        assert!(session.read_conversation("a", None, None, 0, 1).is_err());
        assert!(session.find_conversations("topic", None, 5)?.is_empty());
        Ok(())
    }
}
