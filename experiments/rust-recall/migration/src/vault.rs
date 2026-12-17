//! An owner-only launcher holds the key and authenticates the application.
//! Never obtain identity, grants or vault handles from MCP request metadata.
use super::*;
#[cfg(feature = "verified-search")]
mod activity;
#[cfg(feature = "verified-search")]
mod benchmark;
#[cfg(feature = "verified-search")]
mod context;
#[cfg(feature = "verified-search")]
pub mod controls;
mod conversations;
mod projects;
mod records;
#[cfg(feature = "verified-search")]
mod repository;
mod rollup;
#[cfg(feature = "verified-search")]
mod v1;
#[cfg(feature = "verified-search")]
mod working;
use records::Details;
fn now() -> String {
    chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now()).to_rfc3339()
}

mod graph;
#[cfg(feature = "verified-search")]
mod maintenance;
#[cfg(feature = "verified-search")]
pub mod mcp;
mod notes;
#[cfg(feature = "verified-search")]
mod skills;
#[cfg(feature = "verified-search")]
pub mod transcript;
pub use conversations::Page;
#[cfg(all(target_os = "macos", feature = "verified-search"))]
pub mod personal;
mod recovery;
use redb::ReadableTable;
use std::collections::{BTreeMap, BTreeSet};
const LOG: TableDefinition<u64, &[u8]> = TableDefinition::new("mp-vault-v1");
const HEAD: u64 = u64::MAX;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    Global,
    Project(String),
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    pub id: String,
    pub scope: Scope,
    pub kind: String,
    pub content: String,
    pub revision: u64,
    pub archived: bool,
    pub status: Option<String>,
    pub superseded: bool,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum AccessMode {
    Inherit,
    Full,
    Custom,
    Blocked,
    CustomFull,
}

#[derive(Serialize, Deserialize)]
enum Event {
    Note(String),
    Register {
        app: String,
        digest: [u8; 32],
    },
    Owner(String),
    Access {
        app: String,
        scope: Scope,
        write: Option<bool>,
    },
    Change {
        app: String,
        record: Memory,
    },
    // Append variants only: bincode persists the discriminant.
    DefaultAccess(bool),
    ApplicationAccess {
        app: String,
        mode: AccessMode,
    },
    Limit {
        app: String,
        scope: Scope,
        read_only: Option<bool>,
    },
    Profile {
        app: String,
        full: bool,
        exceptions: BTreeMap<Scope, bool>,
    },
    Facts(Vec<graph::Fact>),
    Batch {
        app: String,
        items: Vec<(Memory, Details)>,
    },
    Project {
        name: String,
        path: String,
        description: String,
    },
    Alias {
        alias: String,
        name: String,
    },
    Cards(Vec<(String, String)>),
    Conversation(conversations::Delta),
    TimedBatch {
        app: String,
        items: Vec<(Memory, Details)>,
        deadlines: Vec<(String, std::time::SystemTime)>,
    },
    Expired {
        app: String,
        items: Vec<(Memory, Details)>,
    },
    Preference {
        app: String,
        key: String,
        value: String,
    },
    Move(projects::Move),
    Rollup {
        scopes: BTreeSet<Scope>,
        summaries: Vec<rollup::Summary>,
    },
    Embeddings(Vec<(String, u64, Vec<u8>)>),
}
#[derive(Serialize, Deserialize)]
struct Entry {
    previous: [u8; 32],
    event: Event,
}
#[derive(Default)]
struct State {
    #[cfg(feature = "verified-search")]
    controls: controls::Controls,
    moves: Vec<(Scope, Scope)>,
    preferences: BTreeMap<String, BTreeMap<String, String>>,
    #[cfg(feature = "verified-search")]
    legacy: v1::Import,
    #[cfg(feature = "verified-search")]
    resources: repository::Resources,
    cards: BTreeMap<String, String>,
    changes: Vec<serde_json::Value>,
    #[cfg(feature = "verified-search")]
    episodes: context::Episodes,
    details: BTreeMap<String, Details>,
    projects: BTreeMap<String, (String, String)>,
    aliases: BTreeMap<String, String>,
    #[cfg(feature = "verified-search")]
    working: working::Working,
    imports: Vec<conversations::Delta>,
    conversations: std::sync::OnceLock<conversations::Archive>,
    notes: Vec<String>,
    owner: String,
    credentials: BTreeMap<String, [u8; 32]>,
    limits: BTreeMap<String, BTreeMap<Scope, bool>>,
    full_default: bool,
    modes: BTreeMap<String, AccessMode>,
    access: BTreeMap<String, BTreeMap<Scope, bool>>,
    records: BTreeMap<String, Vec<Memory>>,
    reserved: BTreeSet<String>,
    expiry: BTreeMap<String, chrono::DateTime<chrono::Utc>>,
    #[cfg(feature = "verified-search")]
    vectors: BTreeMap<String, Vec<u8>>,
    facts: BTreeMap<String, graph::Fact>,
    edges: BTreeMap<String, BTreeSet<(String, i64, i64)>>,
}
type CheckpointWriter = Box<dyn FnMut([u8; 32]) -> Result<()> + Send>;
pub struct Vault {
    checkpoint_writer: Option<CheckpointWriter>,
    checkpoint_failed: bool,
    #[cfg(feature = "verified-search")]
    owner_panel: Option<panel::OwnerPanel>,
    #[cfg(feature = "verified-search")]
    instance: std::sync::Arc<()>,
    base: Transfer,
    binding: [u8; 32],
    head: (u64, [u8; 32]),
    state: State,
}
/// Opaque per-connection capability. Not serializable, never passed in tool arguments.
pub struct Application(Zeroizing<[u8; 32]>);
pub struct Session<'a> {
    vault: &'a mut Vault,
    app: String,
}
fn valid(s: &str) -> bool {
    !s.is_empty() && s.trim() == s && s.len() <= 1024 && !s.chars().any(char::is_control)
}
fn permitted(scope: &Scope) -> bool {
    match scope {
        Scope::Project(name) => valid(name),
        Scope::Global => true,
    }
}
fn clean(content: &str) -> String {
    secrets::redact_with(content, &secrets::KnownSecrets::default()).into_owned()
}
fn restricted(kind: &str, text: &str) -> bool {
    matches!(
        kind.trim().to_ascii_lowercase().as_str(),
        "credential" | "secret"
    ) || text.trim_start().starts_with("🔒")
}
fn column(relation: &Relation, name: &str) -> Result<usize> {
    relation
        .fields
        .iter()
        .position(|v| v == name)
        .ok_or("Missing field".into())
}
fn text(cell: &Cell) -> Result<&str> {
    match cell {
        Cell::Text(bytes) => Ok(std::str::from_utf8(bytes)?),
        _ => Err("Expected text".into()),
    }
}
fn scope(cell: &Cell) -> Result<Scope> {
    match cell {
        Cell::Null => Ok(Scope::Global),
        _ => Ok(Scope::Project(text(cell)?.into())),
    }
}
fn context(binding: &[u8; 32], seq: u64) -> Vec<u8> {
    [b"mp-journal-v1".as_slice(), binding, &seq.to_le_bytes()].concat()
}
impl State {
    fn apply(&mut self, event: Event) {
        match event {
            Event::Embeddings(rows) => {
                #[cfg(feature = "verified-search")]
                for (id, revision, vector) in rows {
                    if self
                        .records
                        .get(&id)
                        .and_then(|v| v.last())
                        .is_some_and(|m| m.revision == revision)
                    {
                        self.vectors.insert(id, vector);
                    }
                }
                #[cfg(not(feature = "verified-search"))]
                drop(rows);
            }
            Event::Rollup { scopes, summaries } => {
                #[cfg(feature = "verified-search")]
                self.episodes.replace(scopes, summaries);
                #[cfg(not(feature = "verified-search"))]
                drop((scopes, summaries));
            }
            Event::Move(change) => self.relocate(change),
            Event::Preference { app, key, value } => {
                self.preferences.entry(app).or_default().insert(key, value);
            }
            Event::TimedBatch {
                app,
                items,
                deadlines,
            } => {
                for (id, deadline) in deadlines {
                    self.expiry.insert(id, deadline.into());
                }
                self.apply(Event::Batch { app, items });
            }
            Event::Expired { app, items } => {
                for (m, _) in &items {
                    self.expiry.remove(&m.id);
                }
                self.apply(Event::Batch { app, items });
            }
            Event::Conversation(delta) => {
                if let Some(archive) = self.conversations.get_mut() {
                    archive.add(&delta);
                }
                self.imports.push(delta);
            }
            Event::Cards(cards) => self.cards.extend(cards),
            Event::Batch { app, items } => {
                for (record, details) in items {
                    let project = match &record.scope {
                        Scope::Global => None,
                        Scope::Project(s) => Some(s),
                    };
                    let action = if record.archived {
                        "archived"
                    } else if record.superseded {
                        "superseded"
                    } else if record.revision == 1 {
                        "added"
                    } else {
                        "updated"
                    };
                    self.changes.push(serde_json::json!({"at":details.updated,"project":project,"source":app,"memory_id":record.id,"kind":record.kind,"action":action}));
                    self.details.insert(record.id.clone(), details);
                    self.apply(Event::Change {
                        app: app.clone(),
                        record,
                    });
                }
            }
            Event::Project {
                name,
                path,
                description,
            } => {
                self.projects.insert(name, (path, description));
            }
            Event::Alias { alias, name } => {
                self.aliases.insert(alias, name);
            }
            Event::Facts(facts) => {
                for fact in facts {
                    self.facts.insert(fact.id.clone(), fact);
                }
            }
            Event::Note(note) => self.notes.push(note),
            Event::Register { app, digest } => {
                self.credentials.insert(app, digest);
            }
            Event::Owner(owner) => self.owner = owner,
            Event::DefaultAccess(full) => self.full_default = full,
            Event::ApplicationAccess { app, mode } => {
                self.modes.insert(app, mode);
            }
            Event::Profile {
                app,
                full,
                exceptions,
            } => {
                if full {
                    self.modes.insert(app.clone(), AccessMode::CustomFull);
                    self.limits.insert(app, exceptions);
                } else {
                    self.modes.insert(app.clone(), AccessMode::Custom);
                    self.access.insert(app, exceptions);
                }
            }
            Event::Limit {
                app,
                scope,
                read_only,
            } => {
                self.modes.insert(app.clone(), AccessMode::CustomFull);
                let limits = self.limits.entry(app).or_default();
                if let Some(read) = read_only {
                    limits.insert(scope, read);
                } else {
                    limits.remove(&scope);
                }
            }
            Event::Access { app, scope, write } => {
                // A scoped grant or revocation always leaves inherited full access.
                self.modes.insert(app.clone(), AccessMode::Custom);
                let grants = self.access.entry(app).or_default();
                if let Some(flag) = write {
                    grants.insert(scope, flag);
                } else {
                    grants.remove(&scope);
                }
            }
            Event::Change { record, .. } => {
                #[cfg(feature = "verified-search")]
                if self
                    .records
                    .get(&record.id)
                    .and_then(|v| v.last())
                    .is_none_or(|old| old.content != record.content)
                {
                    self.vectors.remove(&record.id);
                }
                self.reserved.insert(record.id.clone());
                self.records
                    .entry(record.id.clone())
                    .or_default()
                    .push(record);
            }
        }
    }
    fn live(&self, id: &str) -> bool {
        self.expiry.get(id).is_none_or(|t| {
            *t > chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now())
        })
    }
    fn links(&mut self, base: &Transfer, relation: &Relation) -> Result<()> {
        let from = column(relation, "source_id")?;
        let to = column(relation, "target_id")?;
        let start = column(relation, "valid_from")?;
        let end = column(relation, "valid_to")?;
        base.visit(relation, |row| {
            self.edge(text(&row[from])?, text(&row[to])?, &row[start], &row[end])
        })
    }
    fn history(&mut self, base: &Transfer, relation: &Relation) -> Result<()> {
        let id = column(relation, "memory_id")?;
        let seq = column(relation, "seq")?;
        let project = column(relation, "project")?;
        let kind = column(relation, "kind")?;
        let body = column(relation, "content")?;
        let status = column(relation, "status")?;
        let successor = column(relation, "successor")?;
        let mut old = BTreeMap::<String, Vec<Memory>>::new();
        base.visit(relation, |row| {
            let key = text(&row[id])?;
            if !self.records.contains_key(key) {
                return Ok(());
            };
            let kind = text(&row[kind])?;
            let content = text(&row[body])?;
            if restricted(kind, content) {
                return Ok(());
            }
            let Cell::Int(number) = row[seq] else {
                return Err("Invalid sequence".into());
            };
            old.entry(key.to_string()).or_default().push(Memory {
                id: key.into(),
                scope: scope(&row[project])?,
                revision: number.try_into()?,
                kind: kind.into(),
                content: clean(content),
                archived: false,
                status: if row[status] == Cell::Null {
                    None
                } else {
                    Some(text(&row[status])?.into())
                },
                superseded: row[successor] != Cell::Null,
            });
            Ok(())
        })?;
        for (id, mut versions) in old {
            versions.sort_by_key(|v| v.revision);
            let current = self.records.get_mut(&id).ok_or("Missing current memory")?;
            let last = versions.last().ok_or("Empty history")?;
            current[0].revision = last.revision;
            if last != &current[0] {
                current[0].revision = last.revision.checked_add(1).ok_or("Revision overflow")?;
                versions.append(current);
            }
            *current = versions;
        }
        Ok(())
    }
    fn load(&mut self, base: &Transfer, relation: &Relation) -> Result<()> {
        let metadata = column(relation, "metadata")?;
        let archived = relation.name == "0.memories_archive";
        let [id, project, kind, content, expires] =
            ["id", "project", "kind", "content", "expires_at"].map(|v| column(relation, v));
        let (id, project, kind, content, expires) = (id?, project?, kind?, content?, expires?);
        base.visit(relation, |row| {
            let id = text(&row[id])?.to_owned();
            if !self.reserved.insert(id.clone()) {
                return Err("Duplicate memory key".into());
            }
            let kind = text(&row[kind])?;
            let content = text(&row[content])?;

            if let Cell::Text(stamp) = &row[expires] {
                let date = chrono::DateTime::parse_from_rfc3339(std::str::from_utf8(stamp)?)?;
                self.expiry.insert(id.clone(), date.to_utc());
            } else if row[expires] != Cell::Null {
                return Err("Invalid expiration type".into());
            }
            if restricted(kind, content) {
                return Ok(());
            }
            let scope = scope(&row[project])?;
            if !permitted(&scope) || !valid(&id) {
                return Ok(());
            }
            let meta = if row[metadata] == Cell::Null {
                serde_json::Value::Null
            } else {
                serde_json::from_str(text(&row[metadata])?)?
            };
            #[cfg(feature = "verified-search")]
            if let Some(position) = relation.fields.iter().position(|v| v == "embedding") {
                if let Cell::Blob(bytes) = &row[position] {
                    self.vectors.insert(id.clone(), bytes.clone());
                }
            }
            self.details
                .insert(id.clone(), Details::from_row(relation, row, &meta)?);
            self.records.insert(
                id.clone(),
                vec![Memory {
                    id,
                    scope,
                    kind: kind.into(),
                    content: clean(content),
                    status: meta["status"].as_str().map(String::from),
                    superseded: !meta["superseded_by"].is_null(),
                    revision: 1,
                    archived,
                }],
            );
            Ok(())
        })
    }
}
impl Vault {
    fn prepare(base: Transfer) -> Result<Self> {
        let manifest = base.manifest()?;
        let binding = Sha256::digest(bincode::serialize(&manifest)?).into();
        let mut state = State::default();
        for relation in &manifest {
            state.load_project(&base, relation)?;
            #[cfg(feature = "verified-search")]
            state.activity(&base, relation)?;
            #[cfg(feature = "verified-search")]
            if relation.name == "0.episodes" {
                state.episodes.read(&base, relation)?;
            }
            if relation.name == "0.notebook_versions" {
                state.load_notes(&base, relation)?;
            }
            if matches!(relation.name.as_str(), "0.memories" | "0.memories_archive") {
                state.load(&base, relation)?;
            } else if relation.name == "0.knowledge_triples" {
                state.facts(&base, relation)?;
            } else if relation.name == "0.memory_links" {
                state.links(&base, relation)?;
            }
        }
        if let Some(history) = manifest.iter().find(|r| r.name == "0.memory_revisions") {
            state.history(&base, history)?
        }
        #[cfg(feature = "verified-search")]
        state.episodes.freeze(&state.records);
        Ok(Self {
            base,
            binding,
            #[cfg(feature = "verified-search")]
            instance: std::sync::Arc::new(()),
            #[cfg(feature = "verified-search")]
            owner_panel: None,
            checkpoint_writer: None,
            checkpoint_failed: false,
            head: (0, [0; 32]),
            state,
        })
    }
    /// Provision exactly once, by the trusted local owner.
    pub fn provision(base: Transfer, owner: &str) -> Result<Self> {
        if !valid(owner) {
            return Err("Invalid principal".into());
        }
        let mut vault = Self::prepare(base)?;
        vault.append(Event::Owner(owner.into()))?;
        Ok(vault)
    }
    fn append(&mut self, event: Event) -> Result<()> {
        self.append_many(vec![event])
    }
    // A logical change can span several encrypted rows. Publish one head
    // and only update the live view once the entire transaction commits.
    fn append_many(&mut self, events: Vec<Event>) -> Result<()> {
        if self.checkpoint_failed {
            return Err("Checkpoint unavailable".into());
        }
        if events.is_empty() {
            return Err("Empty transaction".into());
        }
        let seq = self.head.0;
        let mut next = self.head;
        let mut committed = Vec::with_capacity(events.len());
        let tx = self.base.db.begin_write()?;
        {
            let mut table = tx.open_table(LOG)?;
            if table.len()? != seq + u64::from(seq > 0) {
                return Err("Unexpected log length".into());
            }
            if seq > 0 {
                let stored = table.get(HEAD)?.ok_or("Missing journal head")?;
                let current: (u64, [u8; 32]) = self
                    .base
                    .decrypt(&context(&self.binding, HEAD), stored.value())?;
                if current != self.head {
                    return Err("Stale journal".into());
                }
            }
            for event in events {
                let entry = Entry {
                    previous: next.1,
                    event,
                };
                let raw = self.base.encrypt(&context(&self.binding, next.0), &entry)?;
                if table.insert(next.0, raw.as_slice())?.is_some() {
                    return Err("Duplicate event".into());
                }
                next = (
                    next.0.checked_add(1).ok_or("Full journal")?,
                    Sha256::digest(&raw).into(),
                );
                committed.push(entry.event);
            }
            let head = self.base.encrypt(&context(&self.binding, HEAD), &next)?;
            table.insert(HEAD, head.as_slice())?;
        }
        tx.commit()?;
        self.head = next;
        if let Some(persist) = self.checkpoint_writer.as_mut() {
            self.checkpoint_failed = true;
            persist(next.1)?;
            self.checkpoint_failed = false;
        }
        for event in committed {
            self.state.apply(event);
        }
        Ok(())
    }
    pub fn open(base: Transfer, owner: &str) -> Result<Self> {
        let mut vault = Self::prepare(base)?;
        {
            let tx = vault.base.db.begin_read()?;
            let table = tx.open_table(LOG)?;
            let raw = table.get(HEAD)?.ok_or("Missing journal head")?;
            let head: (u64, [u8; 32]) = vault
                .base
                .decrypt(&context(&vault.binding, HEAD), raw.value())?;
            if head.0 == 0 || head.0 != table.len()?.saturating_sub(1) {
                return Err("Incomplete journal".into());
            }
            for seq in 0..head.0 {
                let bytes = table.get(seq)?.ok_or("Missing event")?;
                let entry: Entry = vault
                    .base
                    .decrypt(&context(&vault.binding, seq), bytes.value())?;
                if entry.previous != vault.head.1
                    || (seq == 0) != matches!(entry.event, Event::Owner(_))
                {
                    return Err("Invalid event chain".into());
                }
                if let Event::Owner(name) = &entry.event {
                    if name != owner {
                        return Err("Access denied".into());
                    }
                }
                vault.head = (seq + 1, Sha256::digest(bytes.value()).into());
                vault.state.apply(entry.event);
            }
            if head != vault.head {
                return Err("Invalid journal head".into());
            }
        }
        Ok(vault)
    }
    /// The host must authenticate the peer before issuing a capability.
    /// Rotation invalidates the previous connection, including after a reopen.
    pub fn connect(&mut self, app: &str) -> Result<Application> {
        use chacha20poly1305::aead::rand_core::RngCore;
        if !valid(app) {
            return Err("Invalid principal".into());
        }
        let mut secret = Zeroizing::new([0; 32]);
        OsRng
            .try_fill_bytes(&mut *secret)
            .map_err(|_| "Entropy unavailable")?;
        self.append(Event::Register {
            app: app.into(),
            digest: Sha256::digest(secret.as_slice()).into(),
        })?;
        Ok(Application(secret))
    }
    /// Owner-side settings only. Existing per-application exceptions survive.
    pub fn set_full_default(&mut self, full: bool) -> Result<()> {
        if self.state.full_default == full {
            return Ok(());
        }
        self.append(Event::DefaultAccess(full))
    }
    pub fn full_default(&self) -> bool {
        self.state.full_default
    }
    pub fn mode(&self, app: &str) -> AccessMode {
        self.state
            .modes
            .get(app)
            .copied()
            .unwrap_or(AccessMode::Inherit)
    }
    pub fn set_mode(&mut self, app: &str, mode: AccessMode) -> Result<()> {
        if !valid(app) {
            return Err("Invalid principal".into());
        }
        if self.mode(app) == mode {
            return Ok(());
        }
        self.append(Event::ApplicationAccess {
            app: app.into(),
            mode,
        })
    }
    fn full(&self, app: &str) -> bool {
        match self.mode(app) {
            AccessMode::Inherit => self.state.full_default,
            AccessMode::Full | AccessMode::CustomFull => true,
            AccessMode::Custom | AccessMode::Blocked => false,
        }
    }
    /// Restrict one scope in an otherwise full-access profile, without
    /// accidentally elevating a blocked or allowlist-only application.
    pub fn limit(&mut self, app: &str, scope: Scope, read_only: Option<bool>) -> Result<()> {
        if !valid(app) || !permitted(&scope) || !self.full(app) {
            return Err("Expected full access".into());
        }
        self.append(Event::Limit {
            app: app.into(),
            scope,
            read_only,
        })
    }
    /// Owner view. None means denied, Some(false) read-only, Some(true) read/write.
    pub fn rights(&self, app: &str, scope: &Scope) -> Option<bool> {
        if self.state.moves.iter().any(|(old, _)| old == scope)
            || !permitted(scope)
            || !self.state.credentials.contains_key(app)
        {
            return None;
        }
        match self.mode(app) {
            AccessMode::CustomFull => match self.state.limits.get(app).and_then(|v| v.get(scope)) {
                Some(false) => None,
                Some(true) => Some(false),
                None => Some(true),
            },
            AccessMode::Custom => self.state.access.get(app)?.get(scope).copied(),
            _ => self.full(app).then_some(true),
        }
    }
    /// Only available to the host. None revokes, Some(false) grants read only.
    pub fn grant(&mut self, app: &str, scope: Scope, write: Option<bool>) -> Result<()> {
        if !valid(app) || !permitted(&scope) {
            return Err("Invalid grant".into());
        }
        if self.mode(app) == AccessMode::Blocked {
            return Err("Unblock the application before changing grants".into());
        }
        self.append(Event::Access {
            app: app.into(),
            scope,
            write,
        })
    }
    pub fn session(
        &mut self,
        owner: &str,
        app: &str,
        capability: &Application,
    ) -> Result<Session<'_>> {
        use subtle::ConstantTimeEq;
        let digest: [u8; 32] = Sha256::digest(capability.0.as_slice()).into();
        if !self
            .state
            .credentials
            .get(app)
            .is_some_and(|expected| bool::from(expected.ct_eq(&digest)))
        {
            return Err("Access denied".into());
        }

        let scoped = self.mode(app) == AccessMode::Custom
            && self.state.access.get(app).is_some_and(|s| !s.is_empty());
        if self.checkpoint_failed || owner != self.state.owner || !(self.full(app) || scoped) {
            return Err("Access denied".into());
        }
        Ok(Session {
            vault: self,
            app: app.into(),
        })
    }
}
impl Session<'_> {
    fn allowed(&self, scope: &Scope, write: bool) -> bool {
        self.vault
            .rights(&self.app, scope)
            .is_some_and(|can_write| !write || can_write)
    }
    pub fn list(&self, archived: bool) -> impl Iterator<Item = &Memory> {
        self.vault
            .state
            .records
            .values()
            .filter_map(|v| v.last())
            .filter(move |m| {
                m.archived == archived
                    && self.vault.state.live(&m.id)
                    && self.allowed(&m.scope, false)
            })
    }
    pub fn get(&self, id: &str) -> Option<&Memory> {
        self.vault
            .state
            .records
            .get(id)?
            .last()
            .filter(|m| self.vault.state.live(id) && self.allowed(&m.scope, false))
    }
    /// Return only edges with two visible active endpoints, never raw IDs.
    pub fn related(&self, id: &str) -> Vec<&Memory> {
        self.related_at(
            id,
            chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now()).timestamp_millis(),
        )
    }
    fn related_at(&self, id: &str, at: i64) -> Vec<&Memory> {
        if self.get(id).is_none_or(|m| !m.reliable()) {
            return Vec::new();
        }
        self.vault
            .state
            .edges
            .get(id)
            .into_iter()
            .flatten()
            .filter(|(_, start, end)| *start <= at && at <= *end)
            .filter_map(|(other, _, _)| self.get(other))
            .filter(|m| m.reliable())
            .collect()
    }
    pub fn revisions(&self, id: &str) -> Option<Vec<&Memory>> {
        self.get(id)?;
        Some(
            self.vault
                .state
                .records
                .get(id)?
                .iter()
                .filter(|version| self.allowed(&version.scope, false))
                .collect(),
        )
    }
    fn save(&mut self, record: Memory) -> Result<()> {
        if !self.allowed(&record.scope, true)
            || record.content.trim().is_empty()
            || record.content.len() > 65536
            || restricted(&record.kind, &record.content)
            || clean(&record.content) != record.content
        {
            return Err("Invalid or unauthorized change".into());
        }
        let mut details = self
            .vault
            .state
            .details
            .get(&record.id)
            .cloned()
            .unwrap_or_else(|| Details {
                source: self.app.clone(),
                ..Details::default()
            });
        details.updated = now();
        self.vault.append(Event::Batch {
            app: self.app.clone(),
            items: vec![(record, details)],
        })
    }
    pub fn add(&mut self, scope: Scope, kind: &str, content: &str) -> Result<String> {
        let id = new_id()?;
        if !valid(kind) || self.vault.state.reserved.contains(&id) {
            return Err("Invalid new memory".into());
        }
        self.save(Memory {
            id: id.clone(),
            scope,
            kind: kind.into(),
            content: content.into(),
            revision: 1,
            archived: false,
            status: None,
            superseded: false,
        })?;
        Ok(id)
    }
    pub fn change(&mut self, id: &str, revision: u64, action: Change<'_>) -> Result<()> {
        let mut m = self.get(id).ok_or("Unavailable")?.clone();
        if m.revision != revision {
            return Err("Stale revision".into());
        }
        match action {
            Change::Replace(value) if !m.archived => m.content = value.into(),
            Change::Archive if !m.archived => m.archived = true,
            Change::Restore if m.archived => m.archived = false,
            _ => return Err("Invalid transition".into()),
        }
        m.revision = m.revision.checked_add(1).ok_or("Revision overflow")?;
        self.save(m)
    }
}
impl Memory {
    pub fn reliable(&self) -> bool {
        !self.archived && !self.superseded && self.status.as_deref().is_none_or(|s| s == "verified")
    }
}
pub enum Change<'a> {
    Replace(&'a str),
    Archive,
    Restore,
}

fn new_id() -> Result<String> {
    use chacha20poly1305::aead::rand_core::RngCore;
    let mut bytes = [0u8; 16];
    OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| "Entropy unavailable")?;
    bytes[6] = (bytes[6] & 15) | 64;
    bytes[8] = (bytes[8] & 63) | 128;
    let hex = format!("{:032x}", u128::from_be_bytes(bytes));
    let id = format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    );
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn file(label: &str) -> Result<File> {
        let path = std::env::temp_dir().join(format!("mp-{label}-{}", std::process::id()));
        let f = File::create_new(&path)?;
        std::fs::remove_file(path)?;
        Ok(f)
    }
    fn base(f: &File) -> Result<Transfer> {
        Transfer::from_file(f.try_clone()?, &[4; 32])
    }
    #[test]
    fn history_requires_access_to_both_projects() -> Result<()> {
        let f = file("past-scope")?;
        let source = base(&f)?;
        source.seal(&[])?;
        let mut vault = Vault::provision(source, "owner")?;
        let key = vault.connect("reader")?;
        vault.set_full_default(true)?;
        let id = vault
            .session("owner", "reader", &key)?
            .add(Scope::Global, "fact", "new")?;
        let versions = vault.state.records.get_mut(&id).ok_or("Missing record")?;
        let mut original = versions[0].clone();
        original.scope = Scope::Project("old".into());
        original.content = "previous".into();
        versions[0].revision = 2;
        versions.insert(0, original);
        assert_eq!(
            vault
                .session("owner", "reader", &key)?
                .revisions(&id)
                .unwrap()
                .len(),
            2
        );
        vault.limit("reader", Scope::Project("old".into()), Some(false))?;
        let session = vault.session("owner", "reader", &key)?;
        let visible = session.revisions(&id).unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].content, "new");
        vault.limit("reader", Scope::Global, Some(false))?;
        assert!(vault
            .session("owner", "reader", &key)?
            .revisions(&id)
            .is_none());
        Ok(())
    }
    #[test]
    fn scoped_permissions_are_durable_and_cannot_be_forged() -> Result<()> {
        let f = file("permissions")?;
        let source = base(&f)?;
        source.seal(&[])?;
        let mut vault = Vault::provision(source, "owner")?;
        let a = Scope::Project("A".into());
        let b = Scope::Project("B".into());
        let writer = vault.connect("writer")?;
        let reader = vault.connect("reader")?;
        assert!(vault.session("owner", "writer", &writer).is_err());
        vault.grant("writer", a.clone(), Some(true))?;
        vault.grant("reader", b.clone(), Some(false))?;
        assert!(vault.session("owner", "writer", &reader).is_err());
        assert!(vault.session("other", "writer", &writer).is_err());
        let id = {
            let mut s = vault.session("owner", "writer", &writer)?;
            assert!(s.add(b, "fact", "wrong project").is_err());
            assert!(s.add(Scope::Global, "fact", "private").is_err());
            assert!(s.add(a.clone(), "CREDENTIAL", "blocked").is_err());
            let id = s.add(a.clone(), "fact", "original")?;
            s.change(&id, 1, Change::Replace("edited"))?;
            assert!(s.change(&id, 1, Change::Archive).is_err());
            s.change(&id, 2, Change::Archive)?;
            assert!(s.list(false).next().is_none());
            assert!(s.change(&id, 3, Change::Replace("hidden")).is_err());
            id
        };
        {
            let session = vault.session("owner", "reader", &reader)?;
            assert!(session.get(&id).is_none());
            assert!(session.revisions(&id).is_none());
            assert!(session.list(true).next().is_none());
        }
        vault.grant("reader", a.clone(), Some(false))?;
        assert!(vault
            .session("owner", "reader", &reader)?
            .change(&id, 3, Change::Restore)
            .is_err());
        drop(vault);
        assert!(Vault::open(base(&f)?, "other").is_err());
        assert!(Vault::provision(base(&f)?, "other").is_err());
        let mut vault = Vault::open(base(&f)?, "owner")?;
        vault
            .session("owner", "writer", &writer)?
            .change(&id, 3, Change::Restore)?;
        let history = vault.session("owner", "reader", &reader)?;
        assert_eq!(history.revisions(&id).unwrap()[0].content, "original");
        assert_eq!(history.get(&id).unwrap().revision, 4);
        vault.grant("reader", a, None)?;
        assert!(vault
            .session("owner", "reader", &reader)?
            .get(&id)
            .is_none());
        let _rotated = vault.connect("writer")?;
        assert!(vault.session("owner", "writer", &writer).is_err());
        Ok(())
    }
    #[test]
    fn full_default_includes_future_projects_but_never_overrides_exceptions() -> Result<()> {
        let f = file("defaults")?;
        let source = base(&f)?;
        source.seal(&[])?;
        let mut vault = Vault::provision(source, "owner")?;
        let first = vault.connect("first")?;
        let second = vault.connect("second")?;
        assert!(!vault.full_default());
        assert!(vault.session("owner", "first", &first).is_err());
        vault.grant("second", Scope::Global, Some(false))?;
        vault.set_full_default(true)?;
        assert!(vault.session("other", "first", &first).is_err());
        assert!(vault.session("owner", "first", &second).is_err());
        let mut session = vault.session("owner", "first", &first)?;
        let personal = session.add(Scope::Global, "fact", "personal")?;
        let project = Scope::Project("Future".into());
        let id = session.add(project.clone(), "fact", "project")?;
        let mut reader = vault.session("owner", "second", &second)?;
        assert!(reader.get(&personal).is_some() && reader.get(&id).is_none());
        assert!(reader.change(&personal, 1, Change::Archive).is_err());
        vault.set_mode("second", AccessMode::Blocked)?;
        assert!(vault.grant("second", Scope::Global, Some(true)).is_err());
        drop(vault);
        let mut vault = Vault::open(base(&f)?, "owner")?;
        assert!(vault.full_default());
        assert!(vault.session("owner", "second", &second).is_err());
        let later = vault.connect("later")?;
        assert_eq!(
            vault.session("owner", "later", &later)?.list(false).count(),
            2
        );
        vault.limit("first", project.clone(), Some(false))?;
        let restricted = vault.session("owner", "first", &first)?;
        assert!(restricted.get(&id).is_none());
        assert!(restricted.get(&personal).is_some());
        vault.limit("first", project.clone(), Some(true))?;
        let mut read = vault.session("owner", "first", &first)?;
        assert!(read.get(&id).is_some());
        assert!(read.change(&id, 1, Change::Archive).is_err());
        assert!(vault.limit("second", project.clone(), None).is_err());
        vault.grant("first", project, None)?;
        assert!(vault.session("owner", "first", &first).is_err());
        vault.set_mode("first", AccessMode::Inherit)?;
        assert!(vault.session("owner", "first", &first)?.get(&id).is_some());
        vault.set_full_default(false)?;
        assert!(vault.session("owner", "first", &first).is_err());
        vault.set_mode("first", AccessMode::Full)?;
        assert!(vault.session("owner", "first", &first)?.get(&id).is_some());
        vault.set_mode("second", AccessMode::Custom)?;
        assert_eq!(
            vault
                .session("owner", "second", &second)?
                .list(false)
                .count(),
            1
        );
        Ok(())
    }
    #[test]
    fn missing_or_corrupt_event_closes_vault() -> Result<()> {
        for corrupt in [false, true] {
            let f = file("journal")?;
            let source = base(&f)?;
            source.seal(&[])?;
            let mut vault = Vault::provision(source, "owner")?;
            vault.grant("app", Scope::Global, Some(true))?;
            let tx = vault.base.db.begin_write()?;
            if corrupt {
                tx.open_table(LOG)?.insert(1, &[0u8; 64][..])?;
            } else {
                tx.open_table(LOG)?.remove(1)?;
            }
            tx.commit()?;
            drop(vault);
            assert!(Vault::open(base(&f)?, "owner").is_err());
        }
        Ok(())
    }
}

#[cfg(feature = "verified-search")]
mod search;
#[cfg(feature = "verified-search")]
pub use search::{Passage, SearchCache};

pub mod panel;
