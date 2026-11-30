//! Keeps the conversation index current while a long-lived server runs.
//!
//! A search used to bring the index up to date itself before answering:
//! it waited 0.2 to 6 s for it, and the index was only as recent as the
//! last search or session end. A server that stays up looks at the
//! sources every few seconds instead, and reads the one that changed:
//! the search finds the index current and answers at once.

use super::{claude, cursor, ConversationStore, Sources, SyncOptions, SyncReport};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How often the sources are looked at: what is said in a session can be
/// found from another one this long after, plus the time to read it.
pub const LOOK_EVERY: Duration = Duration::from_secs(10);
/// The look compares sizes and dates. What it cannot see change (a title
/// kept in another file, an archive) is read at this pace all the same.
const SYNC_AT_LEAST_EVERY: Duration = Duration::from_secs(600);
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

/// One look after the other: remembers what the sources were at the last
/// sync that went through.
struct Looker {
    upkeep: Arc<Upkeep>,
    synced: Option<(Seen, Instant)>,
    failed_at: Option<Instant>,
    last_error: Option<String>,
    sync_at_least_every: Duration,
    retry_after: Duration,
}

impl Looker {
    fn new(upkeep: Arc<Upkeep>) -> Self {
        Self { upkeep, synced: None, failed_at: None, last_error: None, sync_at_least_every: SYNC_AT_LEAST_EVERY, retry_after: RETRY_AFTER }
    }

    /// `seen` is what the sources are now. Syncs the ones that differ
    /// from what was last read, or all of them when the last sync is old.
    fn look(&mut self, seen: Seen, sync: impl FnOnce(Sources) -> Result<SyncReport, String>) {
        if self.failed_at.is_some_and(|at| at.elapsed() < self.retry_after) {
            return;
        }
        let changed = match self.synced {
            Some((before, at)) if at.elapsed() < self.sync_at_least_every => {
                Sources { cursor: before.cursor != seen.cursor, claude: before.claude != seen.claude }
            }
            _ => Sources::ALL,
        };
        if !changed.cursor && !changed.claude {
            self.upkeep.mark_current();
            return;
        }
        self.upkeep.syncing.store(true, Ordering::Release);
        let _syncing = Syncing(&self.upkeep.syncing);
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
                let whole_at = self.synced.map(|(_, at)| at).filter(|_| changed != Sources::ALL);
                self.synced = Some((seen, whole_at.unwrap_or_else(Instant::now)));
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
    claude: u64,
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
    let (files, _) = claude::list_sessions(&claude::default_roots());
    for file in &files {
        seen.push_str(&file.path.to_string_lossy());
        seen.push(':');
        seen.push_str(&file.version);
        seen.push(';');
    }
    Seen { cursor, claude: super::hash_key(&seen) }
}

fn sync_index(path: &Path, sources: Sources) -> Result<SyncReport, String> {
    crate::secrets::ensure_known_secrets();
    let mut store = ConversationStore::open(path)?;
    let report = super::sync(&mut store, &SyncOptions { budget: None, sources });
    drop(store);
    // New messages are found by their words at once, by their meaning
    // once embedded. `None` when a catch-up is already running.
    drop(super::embed_pending_in_background(path.to_path_buf()));
    Ok(report)
}

static UPKEEP: OnceLock<Arc<Upkeep>> = OnceLock::new();

/// `MEMORYPILOT_CONVERSATIONS_WATCH=off` leaves the index to the searches
/// and the session hooks, as before.
pub fn disabled() -> bool {
    std::env::var("MEMORYPILOT_CONVERSATIONS_WATCH")
        .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false"))
        .unwrap_or(false)
}

/// What a search of this process can expect of the index.
pub fn state() -> State {
    UPKEEP.get().map_or(State::Off, |upkeep| upkeep.state())
}

/// Keeps the index at `path` current on a thread of its own, for as long
/// as the process lives. Once per process. An index that does not exist
/// yet is left to the first search or to `--index-conversations`: a
/// server does not start reading every conversation unasked.
pub fn start(path: PathBuf) -> Result<(), String> {
    let upkeep = Arc::new(Upkeep::new());
    if UPKEEP.set(Arc::clone(&upkeep)).is_err() {
        return Err("The conversation index is already kept up in this process".to_string());
    }
    std::thread::Builder::new()
        .name("mp-conversation-keeper".to_string())
        .spawn(move || {
            let mut looker = Looker::new(upkeep);
            loop {
                if path.exists() {
                    looker.look(look_at_sources(), |sources| sync_index(&path, sources));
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

    const CLAUDE_ONLY: Sources = Sources { cursor: false, claude: true };

    fn failed(error: &str) -> SyncReport {
        SyncReport { errors: vec![error.to_string()], ..SyncReport::default() }
    }

    fn seen(cursor: u64, claude: u64) -> Seen {
        Seen { cursor, claude }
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
        assert_eq!(read, [Sources::ALL, CLAUDE_ONLY, Sources::ALL], "everything at first, then what moved");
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

    #[test]
    fn a_look_that_stopped_is_no_longer_trusted() {
        let mut upkeep = Upkeep::new();
        upkeep.mark_current();
        assert_eq!(upkeep.state(), State::Current);
        upkeep.trusted_for = Duration::ZERO;
        assert_eq!(upkeep.state(), State::Off);
    }
}
