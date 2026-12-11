//! Keeps the conversation index current while a long-lived server runs.
//!
//! A search used to bring the index up to date itself before answering:
//! it waited 0.2 to 6 s for it, and the index was only as recent as the
//! last search or session end. A server that stays up looks at the
//! sources every few seconds instead, and reads the one that changed:
//! the search finds the index current and answers at once.
//!
//! Every server that stays up offers to do it (the `--http` one, and the
//! stdio one each agent session starts), and one does: the keeper holds a
//! lock beside the index for as long as it lives, and writes there what
//! it last saw, for the searches of the other processes. When it exits,
//! the next server to look takes over.

use super::{claude, cursor, cursor_host, ConversationStore, Memory, Sources, SyncOptions, SyncReport};
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How often the sources are looked at: what is said in a session can be
/// found from another one this long after, plus the time to read it.
pub const LOOK_EVERY: Duration = Duration::from_secs(3);
/// The look compares sizes and dates. What it cannot see change (a title
/// kept in another file, an archive) is read at this pace all the same.
const SYNC_AT_LEAST_EVERY: Duration = Duration::from_secs(600);
/// Cursor's first store is one file for every window, and weighs up to a
/// hundred gigabytes: listing what it holds takes a second.
const FIRST_CURSOR_STORE_EVERY: Duration = Duration::from_secs(10);
/// A source that took a second to read is left alone for this many: the
/// keeping of the index never takes more than a tenth of one core.
const REST: u32 = 10;
const LONGEST_REST: Duration = Duration::from_secs(60);
/// A search trusts the index while the last look is this recent. Past it
/// the keeper is taken for stopped and the search catches up by itself.
const TRUSTED_FOR: Duration = Duration::from_secs(120);
/// Left after a sync that failed before the next try.
const RETRY_AFTER: Duration = Duration::from_secs(60);

/// What a search can expect of the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// No keeper in this process, or it stopped looking: the search
    /// catches up by itself.
    Off,
    /// The keeper is reading the sources and has not been through them
    /// yet: the index is behind, and the search says so.
    CatchingUp,
    /// The index held everything the sources did at the last look.
    Current,
}

struct Upkeep {
    current_at: Mutex<Option<Instant>>,
    syncing: AtomicBool,
    trusted_for: Duration,
}

impl Upkeep {
    fn new() -> Self {
        Self { current_at: Mutex::new(None), syncing: AtomicBool::new(false), trusted_for: TRUSTED_FOR }
    }

    fn state(&self) -> State {
        let current = self.current_at.lock().is_ok_and(|at| at.is_some_and(|at| at.elapsed() < self.trusted_for));
        if current {
            State::Current
        } else if self.syncing.load(Ordering::Acquire) {
            State::CatchingUp
        } else {
            State::Off
        }
    }

    fn forget_current(&self) {
        if let Ok(mut at) = self.current_at.lock() {
            *at = None;
        }
    }

    fn mark_current(&self) {
        if let Ok(mut at) = self.current_at.lock() {
            *at = Some(Instant::now());
        }
    }
}

/// Clears the flag when the sync ends, however it ends.
struct Syncing<'a>(&'a AtomicBool);

impl Drop for Syncing<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn beside(index: &Path, suffix: &str) -> PathBuf {
    let mut name = index.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Held by the one process that keeps this index, until it exits.
fn lock_path(index: &Path) -> PathBuf {
    beside(index, ".keeper.lock")
}

/// What the keeper last said of the index, for the other processes.
fn beat_path(index: &Path) -> PathBuf {
    beside(index, ".keeper")
}

/// The lock on the keeping of `index`, or `None` while another process
/// holds it. The system frees it when its holder exits, however it exits.
fn hold(index: &Path) -> Result<Option<File>, String> {
    let path = lock_path(index);
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|error| format!("{}: {}", path.display(), error))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(format!("{}: {}", path.display(), error)),
    }
}

const SAID_CURRENT: &str = "current";
const SAID_CATCHING_UP: &str = "catching-up";
const SAID_OFF: &str = "off";

/// Whether a process holds the keeping of `index` right now. Asked of the
/// lock itself, not of a date: a keeper that was killed is known gone at
/// once, and one busy with a long sync is known alive.
fn kept(index: &Path) -> bool {
    let Ok(lock) = File::open(lock_path(index)) else { return false };
    // Granted only while no keeper holds the lock, and given back as
    // `lock` goes: a keeper asking at that instant asks again at its next look.
    matches!(lock.try_lock_shared(), Err(TryLockError::WouldBlock))
}

/// What the keeper of `index`, in whichever process it runs, says of it.
/// A keeper that said the index current longer than `trusted_for` ago is
/// still reading what changed since: the index is behind meanwhile.
fn said(index: &Path, trusted_for: Duration) -> State {
    if !kept(index) {
        return State::Off;
    }
    let beat = beat_path(index);
    match std::fs::read_to_string(&beat).as_deref().map(str::trim) {
        Ok(SAID_CURRENT) => {
            let recent = std::fs::metadata(&beat)
                .and_then(|meta| meta.modified())
                .is_ok_and(|at| at.elapsed().is_ok_and(|age| age < trusted_for));
            if recent {
                State::Current
            } else {
                State::CatchingUp
            }
        }
        Ok(SAID_CATCHING_UP) => State::CatchingUp,
        _ => State::Off,
    }
}

/// Replaces the file in one step: a reader never sees it half written.
fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    let draft = beside(path, ".new");
    std::fs::write(&draft, text)?;
    std::fs::rename(&draft, path)
}

/// One look after the other: remembers what the sources were at the last
/// sync that went through.
struct Looker {
    upkeep: Arc<Upkeep>,
    /// Where the state is written for the other processes.
    beat: Option<PathBuf>,
    beat_error: Option<String>,
    synced: Option<(Seen, Instant)>,
    /// Until when each source is left alone.
    resting: Resting,
    /// How many times what it took a source is left alone for (see `REST`).
    rest: u32,
    /// How long Cursor's first store is left alone at least.
    first_cursor_store_every: Duration,
    failed_at: Option<Instant>,
    last_error: Option<String>,
    sync_at_least_every: Duration,
    retry_after: Duration,
}

impl Looker {
    fn new(upkeep: Arc<Upkeep>) -> Self {
        Self { upkeep, beat: None, beat_error: None, synced: None, resting: Resting::default(), rest: 0, first_cursor_store_every: Duration::ZERO, failed_at: None, last_error: None, sync_at_least_every: SYNC_AT_LEAST_EVERY, retry_after: RETRY_AFTER }
    }

    /// Writes the state for the searches of the other processes. Written
    /// at every look: its date says the keeper is still looking.
    fn say(&mut self) {
        let Some(beat) = &self.beat else { return };
        let word = match self.upkeep.state() {
            State::Current => SAID_CURRENT,
            State::CatchingUp => SAID_CATCHING_UP,
            State::Off => SAID_OFF,
        };
        match write_whole(beat, word) {
            Ok(()) => self.beat_error = None,
            Err(error) => {
                let error = format!("{}: {}", beat.display(), error);
                // Once per error: the other processes then catch up by themselves.
                if self.beat_error.as_deref() != Some(error.as_str()) {
                    eprintln!("[MemoryPilot] state of the conversation index not written: {}", error);
                    self.beat_error = Some(error);
                }
            }
        }
    }

    /// `seen` is what the sources are now. Syncs the ones that differ
    /// from what was last read, or all of them when the last sync is old.
    fn look(&mut self, seen: Seen, sync: impl FnOnce(Sources) -> Result<SyncReport, String>) {
        self.read(seen, sync);
        self.say();
    }

    fn read(&mut self, seen: Seen, sync: impl FnOnce(Sources) -> Result<SyncReport, String>) {
        if self.failed_at.is_some_and(|at| at.elapsed() < self.retry_after) {
            return;
        }
        let changed = match self.synced {
            Some((before, at)) if at.elapsed() < self.sync_at_least_every => Sources {
                cursor: before.cursor != seen.cursor && !Resting::is(self.resting.cursor),
                cursor_host: before.cursor_host != seen.cursor_host && !Resting::is(self.resting.cursor_host),
                claude: before.claude != seen.claude && !Resting::is(self.resting.claude),
            },
            _ => Sources::ALL,
        };
        if changed == Sources::NONE {
            self.upkeep.mark_current();
            return;
        }
        self.upkeep.syncing.store(true, Ordering::Release);
        self.say();
        let upkeep = Arc::clone(&self.upkeep);
        let _syncing = Syncing(&upkeep.syncing);
        let started = Instant::now();
        let error = match sync(changed) {
            Ok(report) if report.errors.is_empty() => None,
            Ok(report) => Some(report.errors.join(" | ")),
            Err(error) => Some(error),
        };
        match error {
            None => {
                // What was seen before the sync: what was written
                // meanwhile differs from it and is read at the next look.
                // A sync of one source keeps the date of the last whole one.
                // A source at rest is still to be read: it stays as it was.
                self.synced = Some(match self.synced {
                    Some((before, at)) if changed != Sources::ALL => (before.with(seen, changed), at),
                    _ => (seen, Instant::now()),
                });
                let rest = (started.elapsed() * self.rest).min(LONGEST_REST);
                self.resting.after(changed, rest, self.first_cursor_store_every);
                self.failed_at = None;
                self.last_error = None;
                self.upkeep.mark_current();
            }
            Some(error) => {
                self.failed_at = Some(Instant::now());
                // What changed was not read: the index is no longer said
                // current, and the search catches up by itself meanwhile.
                self.upkeep.forget_current();
                // Once per error, not once a minute while it lasts.
                if self.last_error.as_deref() != Some(error.as_str()) {
                    eprintln!("[MemoryPilot] conversation index not kept up, next try in {} s: {}", self.retry_after.as_secs(), error);
                    self.last_error = Some(error);
                }
            }
        }
    }
}

fn stamp(path: &Path) -> String {
    match std::fs::metadata(path) {
        Ok(meta) => {
            let modified = meta.modified().ok().and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |at| at.as_millis());
            format!("{}:{}:{};", path.display(), meta.len(), modified)
        }
        Err(_) => format!("{}:-;", path.display()),
    }
}

/// Sizes and dates of what a sync reads, folded into one number per source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seen {
    cursor: u64,
    cursor_host: u64,
    claude: u64,
}

impl Seen {
    /// These, with the ones of `read` as they are in `now`.
    fn with(self, now: Seen, read: Sources) -> Seen {
        Seen {
            cursor: if read.cursor { now.cursor } else { self.cursor },
            cursor_host: if read.cursor_host { now.cursor_host } else { self.cursor_host },
            claude: if read.claude { now.claude } else { self.claude },
        }
    }
}

/// Until when each source is left alone, in proportion to what it took.
#[derive(Debug, Default)]
struct Resting {
    cursor: Option<Instant>,
    cursor_host: Option<Instant>,
    claude: Option<Instant>,
}

impl Resting {
    fn is(until: Option<Instant>) -> bool {
        until.is_some_and(|until| Instant::now() < until)
    }

    fn after(&mut self, read: Sources, rest: Duration, first_cursor_store_every: Duration) {
        let now = Instant::now();
        if read.cursor {
            self.cursor = Some(now + rest.max(first_cursor_store_every));
        }
        if read.cursor_host {
            self.cursor_host = Some(now + rest);
        }
        if read.claude {
            self.claude = Some(now + rest);
        }
    }
}

fn look_at_sources() -> Seen {
    let mut seen = String::new();
    match cursor::default_store_path() {
        Some(store) => {
            // Cursor writes to the journal first: the store itself may
            // not move for minutes.
            let mut journal = store.clone().into_os_string();
            journal.push("-wal");
            seen.push_str(&stamp(&store));
            seen.push_str(&stamp(Path::new(&journal)));
        }
        None => {
            if let Some(dir) = super::archive::default_dir() {
                seen.push_str(&stamp(&dir));
            }
        }
    }
    let cursor = super::hash_key(&seen);
    seen.clear();
    // Unreadable, it changes nothing here: the sync says why.
    for session in cursor_host::default_root().and_then(|root| cursor_host::list_sessions(&root).ok()).unwrap_or_default() {
        seen.push_str(&session.id);
        seen.push(':');
        seen.push_str(&session.version);
    }
    let cursor_host = super::hash_key(&seen);
    seen.clear();
    let (files, _) = claude::list_sessions(&claude::default_roots());
    for file in &files {
        seen.push_str(&file.path.to_string_lossy());
        seen.push(':');
        seen.push_str(&file.version);
        seen.push(';');
    }
    Seen { cursor, cursor_host, claude: super::hash_key(&seen) }
}

fn sync_index(path: &Path, sources: Sources, memory: &mut Memory) -> Result<SyncReport, String> {
    crate::secrets::ensure_known_secrets();
    let mut store = ConversationStore::open(path)?;
    let report = super::sync_with(&mut store, &SyncOptions { budget: None, sources }, memory);
    drop(store);
    // New messages are found by their words at once, by their meaning
    // once embedded. `None` when a catch-up is already running.
    drop(super::embed_pending_in_background(path.to_path_buf()));
    Ok(report)
}

/// The keeping of the index, as this process sees it.
struct Keeping {
    index: PathBuf,
    upkeep: Arc<Upkeep>,
    /// Whether this process is the one that keeps the index.
    holding: AtomicBool,
}

static KEEPING: OnceLock<Arc<Keeping>> = OnceLock::new();

/// `MEMORYPILOT_CONVERSATIONS_WATCH=off` leaves the index to the searches
/// and the session hooks, as before.
pub fn disabled() -> bool {
    std::env::var("MEMORYPILOT_CONVERSATIONS_WATCH")
        .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false"))
        .unwrap_or(false)
}

/// What a search of this process can expect of the index: what this
/// process knows when it keeps the index, what the keeper wrote otherwise.
pub fn state() -> State {
    match KEEPING.get() {
        Some(keeping) if keeping.holding.load(Ordering::Acquire) => keeping.upkeep.state(),
        Some(keeping) => said(&keeping.index, TRUSTED_FOR),
        None => super::store::default_path().map_or(State::Off, |index| said(&index, TRUSTED_FOR)),
    }
}

/// Offers to keep the index at `path` current, on a thread of its own and
/// for as long as the process lives: it does so when no other process
/// does, and takes over when that one exits. Once per process. An index
/// that does not exist yet is left to the first search or to
/// `--index-conversations`: a server does not start reading every
/// conversation unasked.
pub fn start(path: PathBuf) -> Result<(), String> {
    let keeping = Arc::new(Keeping { index: path, upkeep: Arc::new(Upkeep::new()), holding: AtomicBool::new(false) });
    if KEEPING.set(Arc::clone(&keeping)).is_err() {
        return Err("The conversation index is already kept up in this process".to_string());
    }
    std::thread::Builder::new()
        .name("mp-conversation-keeper".to_string())
        .spawn(move || {
            let index = keeping.index.as_path();
            let mut looker = Looker::new(Arc::clone(&keeping.upkeep));
            looker.beat = Some(beat_path(index));
            looker.rest = REST;
            let mut memory = Memory::default();
            let mut held = None;
            let mut lock_error: Option<String> = None;
            loop {
                if held.is_none() {
                    match hold(index) {
                        Ok(Some(lock)) => {
                            held = Some(lock);
                            keeping.holding.store(true, Ordering::Release);
                        }
                        Ok(None) => {}
                        Err(error) => {
                            if lock_error.as_deref() != Some(error.as_str()) {
                                eprintln!("[MemoryPilot] conversation index not kept up by this process: {}", error);
                                lock_error = Some(error);
                            }
                        }
                    }
                }
                if held.is_some() && index.exists() {
                    // Once Cursor keeps its conversations in its agent
                    // host, its first store holds nothing new.
                    looker.first_cursor_store_every = match cursor_host::default_root() {
                        Some(_) => SYNC_AT_LEAST_EVERY,
                        None => FIRST_CURSOR_STORE_EVERY,
                    };
                    looker.look(look_at_sources(), |sources| sync_index(index, sources, &mut memory));
                }
                std::thread::sleep(LOOK_EVERY);
            }
        })
        .map(drop)
        .map_err(|error| format!("Conversation index not kept up, no thread: {}", error))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLAUDE_ONLY: Sources = Sources { cursor: false, cursor_host: false, claude: true };

    fn failed(error: &str) -> SyncReport {
        SyncReport { errors: vec![error.to_string()], ..SyncReport::default() }
    }

    fn seen(cursor: u64, claude: u64) -> Seen {
        Seen { cursor, cursor_host: 0, claude }
    }

    #[test]
    fn only_the_source_that_changed_is_read() {
        let upkeep = Arc::new(Upkeep::new());
        let mut looker = Looker::new(Arc::clone(&upkeep));
        assert_eq!(upkeep.state(), State::Off, "nothing looked yet");
        let mut read = Vec::new();
        for now in [seen(1, 1), seen(1, 1), seen(1, 2), seen(1, 2), seen(2, 3)] {
            looker.look(now, |sources| {
                read.push(sources);
                assert_eq!(upkeep.state(), State::CatchingUp, "a first sync in progress is said");
                Ok(SyncReport::default())
            });
            assert_eq!(upkeep.state(), State::Current);
            // Forgotten, so that the next sync is seen as a first one.
            *upkeep.current_at.lock().unwrap() = None;
        }
        let both = Sources { cursor: true, cursor_host: false, claude: true };
        assert_eq!(read, [Sources::ALL, CLAUDE_ONLY, both], "everything at first, then what moved");
    }

    #[test]
    fn a_sync_in_progress_does_not_hide_a_recent_look() {
        let upkeep = Arc::new(Upkeep::new());
        let mut looker = Looker::new(Arc::clone(&upkeep));
        looker.look(seen(1, 1), |_| Ok(SyncReport::default()));
        looker.look(seen(1, 2), |_| {
            assert_eq!(upkeep.state(), State::Current, "ten seconds behind is still current");
            Ok(SyncReport::default())
        });
    }

    #[test]
    fn a_failed_sync_leaves_the_search_to_catch_up_and_waits_before_the_next_try() {
        let upkeep = Arc::new(Upkeep::new());
        let mut looker = Looker::new(Arc::clone(&upkeep));
        let mut read = Vec::new();
        looker.look(seen(1, 1), |sources| {
            read.push(sources);
            Ok(failed("3 stored credential(s) cannot be read"))
        });
        assert_eq!(upkeep.state(), State::Off, "an index that was not read is not said current");
        looker.look(seen(1, 1), |sources| {
            read.push(sources);
            Err("Index open: locked".to_string())
        });
        assert_eq!(read.len(), 1, "no second try within the minute");
        // The wait is over: the same sources are read again, nothing was kept of the failure.
        looker.retry_after = Duration::ZERO;
        looker.look(seen(1, 1), |sources| {
            read.push(sources);
            Ok(SyncReport::default())
        });
        assert_eq!(read, [Sources::ALL, Sources::ALL]);
        assert_eq!(upkeep.state(), State::Current);
        // An index that was current stops being so when what changed cannot be read.
        looker.look(seen(1, 2), |_| Err("Cursor store open: locked".to_string()));
        assert_eq!(upkeep.state(), State::Off);
    }

    #[test]
    fn unchanged_sources_are_all_read_again_once_the_last_whole_sync_is_old() {
        let upkeep = Arc::new(Upkeep::new());
        let mut looker = Looker::new(upkeep);
        let mut read = Vec::new();
        looker.look(seen(1, 1), |sources| {
            read.push(sources);
            Ok(SyncReport::default())
        });
        let whole_at = looker.synced.map(|(_, at)| at);
        looker.look(seen(1, 2), |sources| {
            read.push(sources);
            Ok(SyncReport::default())
        });
        assert_eq!(looker.synced.map(|(_, at)| at), whole_at, "reading one source does not put off the next whole sync");
        looker.sync_at_least_every = Duration::ZERO;
        looker.look(seen(1, 2), |sources| {
            read.push(sources);
            Ok(SyncReport::default())
        });
        assert_eq!(read, [Sources::ALL, CLAUDE_ONLY, Sources::ALL]);
    }

    fn fresh_index(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mp-keeper-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("conversations.db")
    }

    #[test]
    fn one_keeper_at_a_time_and_the_next_takes_over_when_it_goes() {
        let index = fresh_index("lock");
        let first = hold(&index).unwrap().expect("nobody keeps this index yet");
        assert!(hold(&index).unwrap().is_none(), "a second keeper started beside the first");
        drop(first);
        assert!(hold(&index).unwrap().is_some(), "the lock of a keeper that went is free");
        let _ = std::fs::remove_dir_all(index.parent().unwrap());
    }

    #[test]
    fn the_other_processes_read_what_the_keeper_says() {
        let index = fresh_index("beat");
        assert_eq!(said(&index, TRUSTED_FOR), State::Off, "no keeper ever looked");
        let lock = hold(&index).unwrap().expect("nobody keeps this index yet");
        let upkeep = Arc::new(Upkeep::new());
        let mut looker = Looker::new(Arc::clone(&upkeep));
        looker.beat = Some(beat_path(&index));
        looker.look(seen(1, 1), |_| {
            assert_eq!(said(&index, TRUSTED_FOR), State::CatchingUp, "a first sync in progress is said to all");
            Ok(SyncReport::default())
        });
        assert_eq!(said(&index, TRUSTED_FOR), State::Current);
        looker.look(seen(1, 2), |_| Err("Cursor store open: locked".to_string()));
        assert_eq!(said(&index, TRUSTED_FOR), State::Off, "a sync that failed is said too");
        looker.retry_after = Duration::ZERO;
        looker.look(seen(1, 2), |_| Ok(SyncReport::default()));
        assert_eq!(said(&index, TRUSTED_FOR), State::Current);
        // Still alive long after it said so: it is reading what changed since.
        assert_eq!(said(&index, Duration::ZERO), State::CatchingUp);
        // The keeper exits, however it does: its last word is not trusted a second more.
        drop(lock);
        assert_eq!(said(&index, TRUSTED_FOR), State::Off);
        assert!(hold(&index).unwrap().is_some(), "asking whether the index is kept does not keep it");
        let _ = std::fs::remove_dir_all(index.parent().unwrap());
    }

    #[test]
    fn a_look_that_stopped_is_no_longer_trusted() {
        let mut upkeep = Upkeep::new();
        upkeep.mark_current();
        assert_eq!(upkeep.state(), State::Current);
        upkeep.trusted_for = Duration::ZERO;
        assert_eq!(upkeep.state(), State::Off);
    }

    #[test]
    fn a_source_slow_to_read_is_left_alone_in_proportion_and_the_others_go_on() {
        let mut looker = Looker::new(Arc::new(Upkeep::new()));
        looker.rest = REST;
        let mut read = Vec::new();
        looker.look(seen(1, 1), |_| Ok(SyncReport::default()));
        looker.resting = Resting::default();
        looker.look(seen(2, 1), |sources| {
            read.push(sources);
            std::thread::sleep(Duration::from_millis(500));
            Ok(SyncReport::default())
        });
        looker.look(seen(3, 2), |sources| {
            read.push(sources);
            Ok(SyncReport::default())
        });
        assert_eq!(read[1], CLAUDE_ONLY, "the slow one rests, the other is read");
        // What moved meanwhile was not forgotten.
        looker.resting = Resting::default();
        looker.look(seen(3, 2), |sources| {
            read.push(sources);
            Ok(SyncReport::default())
        });
        assert_eq!(read[2], Sources { cursor: true, cursor_host: false, claude: false });
        assert_eq!(read.len(), 3);
    }

    #[test]
    fn cursors_first_store_is_not_listed_at_every_look() {
        let mut looker = Looker::new(Arc::new(Upkeep::new()));
        looker.first_cursor_store_every = FIRST_CURSOR_STORE_EVERY;
        looker.look(seen(1, 1), |_| Ok(SyncReport::default()));
        looker.look(seen(2, 1), |_| panic!("listed again at once"));
        assert_eq!(looker.upkeep.state(), State::Current);
    }
}
