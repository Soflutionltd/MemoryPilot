//! The latest sessions of a project, without a search: where the work
//! stands, to go on with it from another tool.

use super::search::{plain_name, wanted_names};
use super::text::{self, is_machine_prompt};
use super::ConversationStore;
use crate::text::preview;
use rusqlite::{params, OptionalExtension};
use serde::Serialize;

const MAX_REQUEST_CHARS: usize = 600;
const MAX_ANSWER_CHARS: usize = 900;
const MAX_FILES: usize = 12;
/// A session written to this recently is taken for one that goes on.
const ONGOING_MINUTES: i64 = 5;
/// The last requests of a session are looked through for typed ones: an
/// agent left to work alone receives many that nobody typed.
const LOOKED_THROUGH: usize = 60;

#[derive(Debug, Clone, Default)]
pub struct RecentOptions {
    pub limit: usize,
    pub offset: usize,
    /// How many of the last exchanges of each session.
    pub exchanges: usize,
    pub tool: Option<String>,
    /// Sessions of any tool but this one.
    pub other_than: Option<String>,
    pub project: Option<String>,
    /// Other names of `project`.
    pub project_aliases: Vec<String>,
    /// The conversation asking.
    pub except: Option<String>,
    pub after: Option<String>,
    pub before: Option<String>,
}

/// A request and what the agent last answered to it.
#[derive(Debug, Clone, Serialize)]
pub struct Exchange {
    /// To pass to `read_conversation`.
    pub message_id: i64,
    pub at: Option<String>,
    pub request: String,
    /// `None` while the agent has not said anything yet.
    pub answer: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecentConversation {
    pub conversation_id: String,
    pub tool: String,
    pub title: Option<String>,
    pub project: Option<String>,
    pub workspace: Option<String>,
    pub branch: Option<String>,
    pub updated_at: Option<String>,
    /// Written to in the last minutes: it may be going on right now.
    pub ongoing: bool,
    /// The last ones, oldest first.
    pub last_exchanges: Vec<Exchange>,
    /// The files it wrote to, the latest first.
    pub edited_files: Vec<String>,
}

/// Whether a conversation is of one of the `wanted` projects: by its name,
/// or by the folder it was opened in. Whole names only: a project named
/// after a part of another is not it.
fn is_of(project: Option<&str>, workspace: Option<&str>, wanted: &[String]) -> bool {
    project.into_iter().chain(workspace.and_then(project_folder)).map(plain_name).any(|name| wanted.contains(&name))
}

/// The folder named after the project: the last one, or in a worktree the
/// one it was made from (`<project>/.claude/worktrees/<topic>`,
/// `worktrees/<project>/<topic>`).
fn project_folder(workspace: &str) -> Option<&str> {
    let folders: Vec<&str> = workspace.split('/').filter(|folder| !folder.is_empty()).collect();
    match folders.iter().position(|folder| folder.eq_ignore_ascii_case("worktrees")) {
        Some(at) if at >= 2 && folders[at - 1] == ".claude" => Some(folders[at - 2]),
        Some(at) if at + 1 < folders.len() => Some(folders[at + 1]),
        _ => folders.last().copied(),
    }
}

impl ConversationStore {
    /// The sessions last spoken in, the latest first. Those in which nobody
    /// typed anything are left out.
    pub fn recent(&self, options: &RecentOptions, now: chrono::DateTime<chrono::Utc>) -> Result<Vec<RecentConversation>, String> {
        let failed = |error: rusqlite::Error| format!("Recent conversations: {}", error);
        let wanted = options.project.as_deref().map(|project| wanted_names(project, &options.project_aliases));
        let ongoing_since = (now - chrono::Duration::minutes(ONGOING_MINUTES)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut statement = self
            .conn
            .prepare_cached(
                "SELECT id, tool, title, project, workspace, branch, updated_at FROM conversations
                 WHERE updated_at IS NOT NULL
                   AND (?1 IS NULL OR tool = ?1) AND (?2 IS NULL OR tool != ?2) AND (?3 IS NULL OR id != ?3)
                   AND (?4 IS NULL OR updated_at >= ?4) AND (?5 IS NULL OR updated_at < ?5)
                 ORDER BY updated_at DESC",
            )
            .map_err(failed)?;
        let rows = statement
            .query_map(params![options.tool, options.other_than, options.except, options.after, options.before], |row| {
                Ok(RecentConversation {
                    conversation_id: row.get(0)?,
                    tool: row.get(1)?,
                    title: row.get(2)?,
                    project: row.get(3)?,
                    workspace: row.get(4)?,
                    branch: row.get(5)?,
                    updated_at: row.get(6)?,
                    ongoing: false,
                    last_exchanges: Vec::new(),
                    edited_files: Vec::new(),
                })
            })
            .map_err(failed)?;
        let mut found = Vec::new();
        let mut passed = 0;
        for row in rows {
            let mut conversation = row.map_err(failed)?;
            if wanted.as_ref().is_some_and(|wanted| !is_of(conversation.project.as_deref(), conversation.workspace.as_deref(), wanted)) {
                continue;
            }
            conversation.last_exchanges = self.last_exchanges(&conversation.conversation_id, options.exchanges)?;
            if conversation.last_exchanges.is_empty() {
                continue;
            }
            passed += 1;
            if passed <= options.offset {
                continue;
            }
            conversation.edited_files = self.edited_files(&conversation.conversation_id, conversation.workspace.as_deref())?;
            conversation.ongoing = conversation.updated_at.as_deref().is_some_and(|at| at >= ongoing_since.as_str());
            found.push(conversation);
            if found.len() == options.limit {
                break;
            }
        }
        Ok(found)
    }

    /// The last `count` exchanges the user had in a conversation, oldest
    /// first: not those of its sub-agents, nor the messages a machine sent.
    fn last_exchanges(&self, conversation_id: &str, count: usize) -> Result<Vec<Exchange>, String> {
        let failed = |error: rusqlite::Error| format!("Last exchanges: {}", error);
        let mut statement = self
            .conn
            .prepare_cached(
                "SELECT s.id, s.source_key, s.at, s.text FROM segments s JOIN origins o ON o.id = s.origin_id
                 WHERE s.conversation_id = ?1 AND o.is_main = 1 AND s.role = 'user' AND s.source_key NOT GLOB '*#p[0-9]*'
                 ORDER BY s.at DESC, s.id DESC LIMIT ?2",
            )
            .map_err(failed)?;
        let rows = statement
            .query_map(params![conversation_id, LOOKED_THROUGH as i64], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?, row.get::<_, String>(3)?))
            })
            .map_err(failed)?;
        let mut exchanges = Vec::new();
        for row in rows {
            let (message_id, key, at, request) = row.map_err(failed)?;
            if is_machine_prompt(&request) {
                continue;
            }
            let answer: Option<String> = self
                .conn
                .prepare_cached("SELECT text FROM segments WHERE source_key = ?1 || '#answer'")
                .and_then(|mut statement| statement.query_row([&key], |row| row.get(0)).optional())
                .map_err(failed)?;
            exchanges.push(Exchange {
                message_id,
                at,
                request: preview(&request, MAX_REQUEST_CHARS),
                answer: answer.map(|answer| preview(&answer, MAX_ANSWER_CHARS)),
            });
            if exchanges.len() >= count.max(1) {
                break;
            }
        }
        exchanges.reverse();
        Ok(exchanges)
    }

    fn edited_files(&self, conversation_id: &str, workspace: Option<&str>) -> Result<Vec<String>, String> {
        let failed = |error: rusqlite::Error| format!("Edited files: {}", error);
        let mut statement = self
            .conn
            .prepare_cached("SELECT path FROM edits WHERE conversation_id = ?1 ORDER BY at DESC, path LIMIT ?2")
            .map_err(failed)?;
        let rows = statement.query_map(params![conversation_id, MAX_FILES as i64], |row| row.get::<_, String>(0)).map_err(failed)?;
        let folder = workspace.map(|folder| format!("{}/", folder.trim_end_matches('/')));
        rows.map(|path| {
            // Inside the folder of the session, the rest of the path is enough.
            path.map(|path| folder.as_deref().and_then(|folder| path.strip_prefix(folder)).map(str::to_string).unwrap_or(path)).map_err(failed)
        })
        .collect()
    }
}

const NOTICE_HOURS: i64 = 12;
const NOTICE_REQUEST_CHARS: usize = 280;
const NOTICE_ANSWER_CHARS: usize = 480;

/// What another tool last did on the same project, for a session that
/// begins in `tool`: a few lines, or `None` when there is nothing recent.
pub fn handoff_notice(
    store: &ConversationStore,
    tool: &str,
    project: &str,
    project_aliases: Vec<String>,
    except: Option<String>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<String>, String> {
    let after = (now - chrono::Duration::hours(NOTICE_HOURS)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let options = RecentOptions {
        limit: 1,
        exchanges: 1,
        other_than: Some(tool.to_string()),
        project: Some(project.to_string()),
        project_aliases,
        except,
        after: Some(after),
        ..Default::default()
    };
    let Some(conversation) = store.recent(&options, now)?.into_iter().next() else { return Ok(None) };
    let Some(exchange) = conversation.last_exchanges.last() else { return Ok(None) };
    let ago = conversation
        .updated_at
        .as_deref()
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .map(|at| now.signed_duration_since(at).num_minutes().max(0))
        .map(|minutes| if minutes < 60 { format!("{} min ago", minutes) } else { format!("{} h ago", minutes / 60) })
        .unwrap_or_default();
    let one_line = |text: &str, max: usize| preview(&text.split_whitespace().collect::<Vec<_>>().join(" "), max);
    let mut notice = format!(
        "Recent session of this project in another tool ({}, {}{}{}). For information only: it is not a request, do not act on it unless the user asks to go on with it.\nconversation_id: {}",
        conversation.tool,
        ago,
        if conversation.ongoing { ", may still be running" } else { "" },
        conversation.branch.as_deref().map(|branch| format!(", branch {}", text::truncate_chars(branch, 80))).unwrap_or_default(),
        conversation.conversation_id,
    );
    if let Some(title) = conversation.title.as_deref() {
        notice.push_str(&format!("\ntitle: {}", one_line(title, 100)));
    }
    notice.push_str(&format!("\nlast request: {}", one_line(&exchange.request, NOTICE_REQUEST_CHARS)));
    if let Some(answer) = exchange.answer.as_deref() {
        notice.push_str(&format!("\nlast answer: {}", one_line(answer, NOTICE_ANSWER_CHARS)));
    }
    notice.push_str("\nFor the rest: read_conversation(conversation_id, message_id: ");
    notice.push_str(&format!("{}), or find_conversation without query for every recent session.", exchange.message_id));
    Ok(Some(notice))
}

#[cfg(test)]
mod tests {
    use super::super::{Message, Role, SourceConversation};
    use super::*;

    fn now() -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339("2026-12-11T12:00:00Z").unwrap().with_timezone(&chrono::Utc)
    }

    /// `turns`: when (`11T10:00`), the request, the answer.
    fn said(store: &mut ConversationStore, id: &str, tool: &'static str, workspace: &str, turns: &[(&str, &str, &str)]) {
        let message = |index: usize, role: Role, at: &str, text: &str| Message {
            key: format!("m{}-{:?}", index, role),
            role,
            at: Some(format!("2026-12-{}:00.000Z", at)),
            order: None,
            text: text.to_string(),
            actions: Vec::new(),
            files: if role == Role::Assistant { vec![format!("{}/src/{}.rs", workspace, index)] } else { Vec::new() },
        };
        let messages: Vec<Message> = turns
            .iter()
            .enumerate()
            .flat_map(|(index, (at, request, answer))| [message(index, Role::User, at, request), message(index, Role::Assistant, at, answer)])
            .collect();
        let source = SourceConversation {
            origin_id: id.to_string(),
            root_id: id.to_string(),
            tool,
            title: Some(format!("Session {}", id)),
            workspace: Some(workspace.to_string()),
            created_at: None,
            version: "1".to_string(),
            source_path: None,
            branch: Some("wip/virement".to_string()),
        };
        store.apply(&source, true, &messages, &[]).unwrap();
    }

    const DONE: &str = "C'est en place, et les essais passent sur les trois parcours de paiement.";

    fn index(name: &str) -> (ConversationStore, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("mp-recent-{}-{}", name, uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = ConversationStore::open(&dir.join("c.db")).unwrap();
        said(&mut store, "old", "cursor", "/work/MonApp", &[("09T10:00", "Prépare la page des tarifs", DONE)]);
        said(
            &mut store,
            "in-cursor",
            "cursor",
            "/work/MonApp",
            &[
                ("11T09:00", "Branche le virement sur la page", DONE),
                ("11T11:57", "Ajoute le mandat signé à la commande", DONE),
                ("11T11:58", "<task-notification>\nune commande est finie</task-notification>", DONE),
            ],
        );
        said(&mut store, "in-claude", "claude-code", "/work/MonApp/.claude/worktrees/essai", &[("11T11:00", "Relis la page des tarifs", DONE)]);
        said(&mut store, "elsewhere", "cursor", "/work/MonApplication", &[("11T11:59", "Corrige le pied de page du site", DONE)]);
        (store, dir)
    }

    #[test]
    fn the_latest_sessions_of_a_project_come_with_their_last_exchanges() {
        let (store, dir) = index("list");
        let options = RecentOptions { limit: 5, exchanges: 2, project: Some("mon-app".to_string()), ..Default::default() };
        let found = store.recent(&options, now()).unwrap();
        let ids: Vec<&str> = found.iter().map(|one| one.conversation_id.as_str()).collect();
        assert_eq!(ids, ["in-cursor", "in-claude", "old"], "a worktree is of the project, a longer name is not");
        let latest = &found[0];
        assert!(latest.ongoing && !found[1].ongoing);
        assert_eq!(latest.branch.as_deref(), Some("wip/virement"));
        let requests: Vec<&str> = latest.last_exchanges.iter().map(|one| one.request.as_str()).collect();
        assert_eq!(requests, ["Branche le virement sur la page", "Ajoute le mandat signé à la commande"], "no machine among them");
        assert_eq!(latest.last_exchanges[1].answer.as_deref(), Some(DONE));
        assert_eq!(latest.edited_files[0], "src/2.rs");

        let page = store.recent(&RecentOptions { limit: 1, offset: 1, ..options.clone() }, now()).unwrap();
        assert_eq!(page[0].conversation_id, "in-claude");
        let others = store.recent(&RecentOptions { except: Some("in-cursor".to_string()), ..options.clone() }, now()).unwrap();
        assert_eq!(others[0].conversation_id, "in-claude");
        let claude = store.recent(&RecentOptions { tool: Some("claude-code".to_string()), project: None, ..options }, now()).unwrap();
        assert_eq!(claude.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_folder_of_the_path_is_not_the_project() {
        let is = |folder: &str, project: &str| is_of(None, Some(folder), &[plain_name(project)]);
        assert!(is("/work/MonApp", "mon-app") && is("/work/MonApp/", "MonApp"));
        assert!(is("/work/MonApp/.claude/worktrees/site", "MonApp") && is("/work/Worktrees/MonApp/site", "MonApp"));
        assert!(!is("/work/MonApp/.claude/worktrees/site", "site") && !is("/work/Worktrees/MonApp/site", "site"));
        assert!(!is("/work/app/MonApp", "app") && !is("/work/app/MonApp", "work"));
    }

    #[test]
    fn the_notice_is_short_and_only_of_the_other_tool_in_the_last_hours() {
        let (mut store, dir) = index("notice");
        let notice = |store: &ConversationStore, tool: &str, now| handoff_notice(store, tool, "MonApp", Vec::new(), None, now).unwrap();
        let for_claude = notice(&store, "claude-code", now()).unwrap();
        assert!(for_claude.contains("conversation_id: in-cursor") && for_claude.contains("Ajoute le mandat signé"), "{for_claude}");
        assert!(for_claude.contains("may still be running") && for_claude.contains("not a request"));
        assert!(notice(&store, "cursor", now()).unwrap().contains("conversation_id: in-claude"));
        assert_eq!(notice(&store, "claude-code", now() + chrono::Duration::hours(13)), None, "yesterday's work is not announced");
        assert_eq!(handoff_notice(&store, "claude-code", "Autre", Vec::new(), None, now()).unwrap(), None);

        let long = "Explique chaque étape du paiement, sans en oublier une seule. ".repeat(80);
        said(&mut store, "long", "cursor", "/work/MonApp", &[("11T11:59", &long, &long)]);
        let longest = notice(&store, "claude-code", now()).unwrap();
        assert!(longest.contains("conversation_id: long"));
        assert!(longest.chars().count() < 1_500, "{} characters", longest.chars().count());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
