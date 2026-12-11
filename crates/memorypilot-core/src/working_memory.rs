use std::collections::VecDeque;
use std::sync::{LazyLock, Mutex};

use serde::Serialize;
use uuid::Uuid;

const MAX_WORKING_ITEMS: usize = 256;
const MAX_CONTENT_CHARS: usize = 4_000;

static WORKING_MEMORY: LazyLock<Mutex<VecDeque<WorkingMemoryItem>>> =
    LazyLock::new(|| Mutex::new(VecDeque::with_capacity(MAX_WORKING_ITEMS)));

#[derive(Debug, Clone, Default)]
pub struct WorkingMemoryFilter {
    pub notebook: Option<Uuid>,
    pub project: Option<String>,
    pub session_id: Option<String>,
    pub thread_id: Option<String>,
    pub window_id: Option<String>,
    pub query: Option<String>,
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkingMemoryItem {
    #[serde(skip)]
    notebook: Option<Uuid>,
    pub id: String,
    pub content: String,
    pub project: Option<String>,
    pub tags: Vec<String>,
    pub importance: i32,
    pub session_id: Option<String>,
    pub thread_id: Option<String>,
    pub window_id: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkingMemoryClearReport {
    pub removed: usize,
    pub remaining: usize,
}

/// True when this process holds no working memory at all.
pub fn is_empty() -> bool {
    WORKING_MEMORY.lock().map(|items| items.is_empty()).unwrap_or(true)
}

pub fn remember(
    content: &str,
    project: Option<String>,
    tags: Vec<String>,
    importance: i32,
    session_id: Option<String>,
    thread_id: Option<String>,
    window_id: Option<String>,
) -> Result<WorkingMemoryItem, String> {
    remember_in(content, tags, importance, &WorkingMemoryFilter {
        project, session_id, thread_id, window_id, ..Default::default()
    })
}

/// A connection can multiplex several conversations. Only the writer gets
/// the new random handle; project and caller-supplied ids are just filters.
pub fn new_notebook() -> String {
    Uuid::new_v4().to_string()
}

pub fn notebook_exists(id: Uuid) -> bool {
    WORKING_MEMORY.lock().is_ok_and(|notes| notes.iter().any(|note| note.notebook == Some(id)))
}

pub fn remember_in(
    content: &str,
    tags: Vec<String>,
    importance: i32,
    scope: &WorkingMemoryFilter,
) -> Result<WorkingMemoryItem, String> {
    let content = content.trim();
    if content.is_empty() {
        return Err("content is required".into());
    }
    let content = truncate_chars(content, MAX_CONTENT_CHARS);
    let item = WorkingMemoryItem {
        notebook: scope.notebook,
        id: Uuid::new_v4().to_string(),
        content,
        project: scope.project.clone().and_then(normalize_optional),
        tags,
        importance: importance.clamp(1, 5),
        session_id: scope.session_id.clone().and_then(normalize_optional),
        thread_id: scope.thread_id.clone().and_then(normalize_optional),
        window_id: scope.window_id.clone().and_then(normalize_optional),
        created_at: chrono::Utc::now().to_rfc3339(),
    };

    let mut items = WORKING_MEMORY
        .lock()
        .map_err(|_| "working memory lock poisoned".to_string())?;
    if items.len() >= MAX_WORKING_ITEMS {
        // Retain FIFO within the exact write scope. Read filters may also
        // include global notes or other sessions and cannot authorize eviction.
        let oldest = items.iter().position(|note| {
            note.notebook == item.notebook
                && note.project == item.project
                && note.session_id == item.session_id
                && note.thread_id == item.thread_id
                && note.window_id == item.window_id
        }).ok_or("Working memory is full; no note saved. Free space in a notebook you control before retrying.")?;
        items.remove(oldest);
    }
    items.push_back(item.clone());
    Ok(item)
}

pub fn recall(filter: &WorkingMemoryFilter) -> Vec<WorkingMemoryItem> {
    let items = match WORKING_MEMORY.lock() {
        Ok(items) => items,
        Err(_) => return Vec::new(),
    };
    let query_terms = filter
        .query
        .as_deref()
        .map(significant_terms)
        .unwrap_or_default();

    let mut scored = items
        .iter()
        .rev()
        .filter(|item| item.notebook == filter.notebook)
        .filter(|item| matches_project(item, filter.project.as_deref()))
        .filter(|item| matches_scope(item, filter))
        .filter_map(|item| {
            let query_score = query_match_score(item, &query_terms);
            if !query_terms.is_empty() && query_score == 0 {
                return None;
            }
            let scope_score = scope_score(item, filter);
            Some((query_score, scope_score, item.importance, item.clone()))
        })
        .collect::<Vec<_>>();

    scored.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| right.1.cmp(&left.1))
            .then_with(|| right.2.cmp(&left.2))
            .then_with(|| right.3.created_at.cmp(&left.3.created_at))
    });

    scored
        .into_iter()
        .map(|(_, _, _, item)| item)
        .take(filter.limit.clamp(1, 50))
        .collect()
}

pub fn clear(filter: &WorkingMemoryFilter, all: bool) -> WorkingMemoryClearReport {
    let mut items = match WORKING_MEMORY.lock() {
        Ok(items) => items,
        Err(_) => {
            return WorkingMemoryClearReport {
                removed: 0,
                remaining: 0,
            }
        }
    };

    let project = filter.project.clone().and_then(normalize_optional);
    let before = items.len();
    items.retain(|item| {
        if item.notebook != filter.notebook {
            return true;
        }
        // Reading a project may include global notes. Deleting it never does.
        !all && (item.project != project || !matches_scope(item, filter))
    });

    WorkingMemoryClearReport {
        removed: before.saturating_sub(items.len()),
        remaining: items.iter().filter(|item| item.notebook == filter.notebook).count(),
    }
}

fn normalize_optional(value: String) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_ascii_lowercase())
    }
}

fn truncate_chars(content: &str, max_chars: usize) -> String {
    let mut output = String::new();
    for character in content.chars().take(max_chars) {
        output.push(character);
    }
    output
}

fn matches_project(item: &WorkingMemoryItem, project: Option<&str>) -> bool {
    let Some(project) = project else {
        return item.project.is_none();
    };
    let project = project.trim().to_ascii_lowercase();
    item.project
        .as_deref()
        .map(|item_project| item_project == project)
        .unwrap_or(true)
}

fn matches_scope(item: &WorkingMemoryItem, filter: &WorkingMemoryFilter) -> bool {
    field_matches(filter.session_id.as_deref(), item.session_id.as_deref())
        && field_matches(filter.thread_id.as_deref(), item.thread_id.as_deref())
        && field_matches(filter.window_id.as_deref(), item.window_id.as_deref())
}

fn field_matches(expected: Option<&str>, actual: Option<&str>) -> bool {
    expected
        .map(|expected| {
            actual
                .map(|actual| actual.eq_ignore_ascii_case(expected.trim()))
                .unwrap_or(false)
        })
        .unwrap_or(true)
}

fn scope_score(item: &WorkingMemoryItem, filter: &WorkingMemoryFilter) -> i32 {
    let mut score = 0;
    if filter.thread_id.is_some() && filter.thread_id == item.thread_id {
        score += 4;
    }
    if filter.window_id.is_some() && filter.window_id == item.window_id {
        score += 2;
    }
    if filter.session_id.is_some() && filter.session_id == item.session_id {
        score += 1;
    }
    score
}

fn query_match_score(item: &WorkingMemoryItem, query_terms: &[String]) -> usize {
    if query_terms.is_empty() {
        return 0;
    }
    let haystack = format!(
        "{} {}",
        item.content.to_ascii_lowercase(),
        item.tags.join(" ").to_ascii_lowercase()
    );
    query_terms
        .iter()
        .filter(|term| haystack.contains(term.as_str()))
        .count()
}

fn significant_terms(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(|term| {
            term.trim_matches(|character: char| {
                !character.is_alphanumeric() && character != '-' && character != '_'
            })
            .to_ascii_lowercase()
        })
        .filter(|term| term.len() >= 3)
        .filter(|term| {
            !matches!(
                term.as_str(),
                "the" | "and" | "for" | "with" | "pour" | "les"
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The working memory is one store for the whole process: a test holds
    /// this from its first write to its last read.
    static STORE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn hold_store() -> std::sync::MutexGuard<'static, ()> {
        STORE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn clear_all() {
        let _ = clear(&WorkingMemoryFilter::default(), true);
    }

    #[test]
    fn saturation_only_replaces_the_oldest_note_in_the_exact_write_scope() {
        let _store = hold_store();
        clear_all();
        let private = WorkingMemoryFilter {
            notebook: Some(Uuid::new_v4()),
            project: Some("demo".into()),
            session_id: Some("first".into()),
            limit: 10,
            ..Default::default()
        };
        let shared = WorkingMemoryFilter { notebook: None, ..private.clone() };
        let busy = WorkingMemoryFilter { notebook: Some(Uuid::new_v4()), ..private.clone() };
        let other = WorkingMemoryFilter { session_id: Some("second".into()), ..busy.clone() };
        for scope in [&private, &shared, &other] {
            remember_in("protected", vec![], 3, scope).unwrap();
        }
        for index in 3..MAX_WORKING_ITEMS {
            remember_in(&format!("note{index}"), vec![], 3, &busy).unwrap();
        }
        for scope in [
            WorkingMemoryFilter { notebook: Some(Uuid::new_v4()), ..busy.clone() },
            WorkingMemoryFilter { project: None, ..busy.clone() },
            WorkingMemoryFilter { thread_id: Some("new".into()), ..busy.clone() },
            WorkingMemoryFilter { window_id: Some("new".into()), ..shared.clone() },
        ] {
            assert!(remember_in("rejected", vec![], 3, &scope).unwrap_err().contains("full"));
        }
        remember_in("newest", vec![], 3, &busy).unwrap();
        for scope in [&private, &shared, &other] {
            assert_eq!(recall(scope)[0].content, "protected");
        }
        {
            let items = WORKING_MEMORY.lock().unwrap();
            assert_eq!(items.len(), MAX_WORKING_ITEMS);
            assert_eq!(items[3].content, "note4");
            assert_eq!(items.back().unwrap().content, "newest");
        }
        remember_in("shared update", vec![], 3, &shared).unwrap();
        assert_eq!(recall(&private)[0].content, "protected");
        assert_eq!(recall(&shared)[0].content, "shared update");
        for scope in [&private, &busy, &shared] {
            clear(scope, true);
        }
    }

    #[test]
    fn a_private_notebook_cannot_be_read_or_cleared_by_guessing_scope() {
        let _store = hold_store();
        let private = WorkingMemoryFilter {
            notebook: Some(Uuid::new_v4()), session_id: Some("same".into()),
            project: Some("lilas".into()), ..Default::default()
        };
        let item = remember_in("private", vec![], 3, &private).unwrap();
        assert!(serde_json::to_value(item).unwrap().get("notebook").is_none());
        for notebook in [None, Some(Uuid::new_v4())] {
            let other = WorkingMemoryFilter { notebook, ..private.clone() };
            assert!(recall(&other).is_empty());
            clear(&other, true);
            assert_eq!(recall(&private).len(), 1);
        }
        assert_eq!(clear(&private, true).removed, 1);
    }

    #[test]
    fn clearing_a_project_preserves_global_and_sibling_notes() {
        let _store = hold_store();
        let global = WorkingMemoryFilter { notebook: Some(Uuid::new_v4()), limit: 8, ..Default::default() };
        let lilas = WorkingMemoryFilter { project: Some("Lilas".into()), ..global.clone() };
        let kiwi = WorkingMemoryFilter { project: Some("Kiwi".into()), ..global.clone() };
        for scope in [&global, &lilas, &kiwi] {
            remember_in("test", vec![], 3, scope).unwrap();
        }
        assert_eq!(recall(&global).len(), 1);
        assert_eq!(clear(&lilas, false).removed, 1);
        assert_eq!(recall(&kiwi).len(), 2);
        assert_eq!(clear(&global, true).removed, 2);
    }

    #[test]
    fn remembers_and_recalls_scoped_items() {
        let _store = hold_store();
        clear_all();
        let _ = remember(
            "Current task is refactoring the MCP working memory.",
            Some("MemoryPilot".into()),
            vec!["scratchpad".into()],
            4,
            Some("session-a".into()),
            Some("thread-a".into()),
            None,
        )
        .expect("remember");
        let _ = remember(
            "Other project note",
            Some("Other".into()),
            Vec::new(),
            3,
            Some("session-b".into()),
            None,
            None,
        )
        .expect("remember other");

        let recalled = recall(&WorkingMemoryFilter {
            project: Some("memorypilot".into()),
            session_id: Some("session-a".into()),
            query: Some("working memory".into()),
            limit: 5,
            ..WorkingMemoryFilter::default()
        });

        assert_eq!(recalled.len(), 1);
        assert!(recalled[0].content.contains("working memory"));
    }

    #[test]
    fn clear_removes_only_matching_scope() {
        let _store = hold_store();
        clear_all();
        let _ = remember(
            "Keep me",
            Some("memorypilot".into()),
            Vec::new(),
            3,
            Some("keep".into()),
            None,
            None,
        )
        .expect("remember keep");
        let _ = remember(
            "Remove me",
            Some("memorypilot".into()),
            Vec::new(),
            3,
            Some("remove".into()),
            None,
            None,
        )
        .expect("remember remove");

        let report = clear(
            &WorkingMemoryFilter {
                project: Some("memorypilot".into()),
                session_id: Some("remove".into()),
                ..WorkingMemoryFilter::default()
            },
            false,
        );

        assert_eq!(report.removed, 1);
        assert_eq!(
            recall(&WorkingMemoryFilter {
                project: Some("memorypilot".into()),
                limit: 10,
                ..WorkingMemoryFilter::default()
            })
            .len(),
            1
        );
    }
}
