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

struct Message {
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
            let role = text(&row[role])?;
            if role != "title" {
                record.messages.push(Message {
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
    fn content(&mut self, m: &Message) -> Result<&str> {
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
    fn conversations(&self) -> Result<&Archive> {
        let cache = &self.state.conversations;
        if let Some(index) = cache.get() {
            return Ok(index);
        }
        let index = Archive::load(&self.base)?;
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
