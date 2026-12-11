//! Cursor's agent host, from its files to the index. The stores are made
//! here, in the form Cursor gives them.

use super::*;
use rusqlite::Connection;
use serde_json::{json, Value};

const SESSION: &str = "11111111-2222-4333-8444-555555555555";
const REQUEST: &str = "Ajoute le paiement par virement sur la page des tarifs";
const ANSWER: &str = "Le virement est branché sur la page des tarifs, avec le mandat signé à la commande.";

fn varint(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
    out
}

fn bytes(number: u64, content: &[u8]) -> Vec<u8> {
    [varint(number << 3 | 2), varint(content.len() as u64), content.to_vec()].concat()
}

fn number(number: u64, value: u64) -> Vec<u8> {
    [varint(number << 3), varint(value)].concat()
}

enum Step<'a> {
    Said(&'a str),
    Ran(&'a str),
    Edited(&'a str),
    Called(&'a str, &'a str, &'a str),
    Thought(&'a str),
}

/// A folder shaped like `~/.grok/agent-host-daemon`.
struct Host {
    root: PathBuf,
}

impl Host {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("mp-cursor-host-{}-{}", name, uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("sessions")).unwrap();
        Connection::open(root.join("data.sqlite"))
            .unwrap()
            .execute_batch("CREATE TABLE ItemTable (key TEXT UNIQUE, value BLOB)")
            .unwrap();
        Self { root }
    }

    fn session(&self, id: &str, title: &str) -> Connection {
        let dir = self.root.join("sessions").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let meta = json!({ "sessionId": id, "title": title, "createdAtMs": 1796810000000i64, "workspacePaths": ["/work/MonApp"] });
        std::fs::write(dir.join("meta.json"), meta.to_string()).unwrap();
        let conn = Connection::open(dir.join("session.sqlite")).unwrap();
        conn.execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE IF NOT EXISTS cursorDiskKV (key TEXT UNIQUE, value BLOB)").unwrap();
        conn
    }

    fn child_of(&self, parent: &str, child: &str) {
        Connection::open(self.root.join("data.sqlite"))
            .unwrap()
            .execute(
                "INSERT INTO ItemTable VALUES (?1, ?2)",
                rusqlite::params![format!("agentHostDaemon:subagentChild:{}:call-1", parent), format!("\"{}\"", child)],
            )
            .unwrap();
    }

    fn sync(&self, store: &mut ConversationStore) -> SyncReport {
        let mut report = SyncReport::default();
        sync_cursor_host(store, &self.root, &mut report, &|_| false).unwrap();
        assert!(report.errors.is_empty() && report.skipped.is_empty(), "{:?} {:?}", report.errors, report.skipped);
        report
    }

    fn store(&self) -> ConversationStore {
        ConversationStore::open(&self.root.join("conversations.db")).unwrap()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn put(conn: &Connection, content: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    let hash: [u8; 32] = sha2::Sha256::digest(content).into();
    let name: String = hash.iter().map(|byte| format!("{:02x}", byte)).collect();
    conn.execute("INSERT OR IGNORE INTO cursorDiskKV VALUES (?1, ?2)", rusqlite::params![format!("agentKv:blob:{}", name), content])
        .unwrap();
    hash
}

fn turn(conn: &Connection, index: usize, request_id: &str, message_id: &str, text: &str, at: u64, steps: &[Step]) {
    let user = put(conn, &[bytes(1, text.as_bytes()), bytes(2, message_id.as_bytes()), number(25, at)].concat());
    let mut body = bytes(1, &user);
    for (index, step) in steps.iter().enumerate() {
        let moment = at + 1_000 * (index as u64 + 1);
        let called = |number_of_tool: u64, request: Vec<u8>| {
            bytes(2, &[bytes(number_of_tool, &bytes(1, &request)), bytes(57, b"call-1"), number(59, moment)].concat())
        };
        let content = match step {
            Step::Said(text) => bytes(1, &[bytes(1, text.as_bytes()), number(2, moment), number(3, moment)].concat()),
            Step::Thought(text) => bytes(3, &bytes(1, text.as_bytes())),
            Step::Ran(command) => called(1, bytes(1, command.as_bytes())),
            Step::Edited(path) => called(12, [bytes(1, path.as_bytes()), bytes(6, b"contents")].concat()),
            Step::Called(server, tool, url) => {
                let entry = [bytes(1, b"url"), bytes(2, &bytes(3, url.as_bytes()))].concat();
                called(15, [bytes(1, b"full-name"), bytes(2, &entry), bytes(4, server.as_bytes()), bytes(5, tool.as_bytes())].concat())
            }
        };
        body.extend(bytes(2, &put(conn, &content)));
    }
    body.extend(bytes(3, request_id.as_bytes()));
    let hash = put(conn, &bytes(1, &body));
    conn.execute("INSERT OR REPLACE INTO cursorDiskKV VALUES (?1, ?2)", rusqlite::params![format!("agentHost:turns:{:012}", index), &hash[..]])
        .unwrap();
}

fn sent(conn: &Connection, index: usize, message: Value) {
    // `role` comes first in what Cursor writes.
    let rest = message.to_string();
    let role = message["role"].as_str().unwrap();
    let raw = format!("{{\"role\":\"{}\",{}", role, &rest[1..]);
    let hash = put(conn, raw.as_bytes());
    conn.execute("INSERT OR REPLACE INTO cursorDiskKV VALUES (?1, ?2)", rusqlite::params![format!("agentHost:prompt:{:012}", index), &hash[..]])
        .unwrap();
}

fn asked(conn: &Connection, index: usize, request_id: &str, text: &str) {
    sent(
        conn,
        index,
        json!({
            "role": "user",
            "content": [{ "type": "text", "text": format!("<timestamp>Wednesday, Dec 9, 2026, 11:02 AM (UTC+1)</timestamp>\n<user_query>\n{}\n</user_query>", text) }],
            "providerOptions": { "cursor": { "requestId": request_id } }
        }),
    );
}

fn rows(store: &ConversationStore, conversation: &str) -> Vec<(String, String)> {
    let mut statement = store
        .conn
        .prepare("SELECT source_key, text FROM segments WHERE conversation_id = ?1 AND role != 'title' ORDER BY at, id")
        .unwrap();
    statement.query_map([conversation], |row| Ok((row.get(0)?, row.get(1)?))).unwrap().map(Result::unwrap).collect()
}

fn key(rest: &str) -> String {
    format!("cursor:{}:{}", SESSION, rest)
}

#[test]
fn a_turn_is_read_with_its_dates_its_actions_and_the_files_it_edited() {
    let host = Host::new("turn");
    let conn = host.session(SESSION, "Virement");
    turn(
        &conn,
        0,
        "r1",
        "m1",
        REQUEST,
        1796810400000,
        &[
            Step::Thought("Je réfléchis longuement à la meilleure manière de brancher ce virement."),
            Step::Ran("gh pr create --title virement"),
            Step::Edited("/work/MonApp/src/tarifs.svelte"),
            Step::Called("browser", "navigate", "https://docs.example.com/sepa"),
            Step::Said(ANSWER),
        ],
    );
    let mut store = host.store();
    let report = host.sync(&mut store);
    assert_eq!(report.origins_updated, 1);
    assert_eq!(
        rows(&store, SESSION),
        [
            (key("m1"), REQUEST.to_string()),
            (key("m1#actions"), "Shell: gh pr create --title virement\nmcp__browser__navigate: https://docs.example.com/sepa".to_string()),
            (key("m1#answer"), ANSWER.to_string()),
        ],
        "what the agent thought is not what it said"
    );
    let (at, title, project): (String, String, String) = store
        .conn
        .query_row("SELECT updated_at, title, project FROM conversations WHERE id = ?1", [SESSION], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap();
    assert_eq!((at.as_str(), title.as_str(), project.as_str()), ("2026-12-09T10:00:05.000Z", "Virement", "MonApp"));
    let edited: String = store.conn.query_row("SELECT path FROM edits WHERE conversation_id = ?1", [SESSION], |row| row.get(0)).unwrap();
    assert_eq!(edited, "/work/MonApp/src/tarifs.svelte");
    assert_eq!(host.sync(&mut store).origins_updated, 0, "nothing moved, nothing is read");
}

/// Cursor writes a turn when the next one begins: until then it is only in
/// the messages sent to the model.
#[test]
fn the_turn_in_progress_is_found_at_once_and_once_only_when_it_is_over() {
    let host = Host::new("live");
    let conn = host.session(SESSION, "Virement");
    sent(&conn, 0, json!({ "role": "user", "content": "<user_info>macOS</user_info>" }));
    asked(&conn, 1, "r1", REQUEST);
    let mut store = host.store();
    host.sync(&mut store);
    let live = rows(&store, SESSION);
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].1, REQUEST);
    assert!(live[0].0.starts_with(&key("live-")));

    sent(
        &conn,
        2,
        json!({ "role": "assistant", "content": [
            { "type": "reasoning", "text": "Je réfléchis longuement à la meilleure manière de faire." },
            { "type": "text", "text": ANSWER },
            { "type": "tool-call", "toolName": "Shell", "args": { "command": "git push" } },
            { "type": "tool-call", "toolName": "StrReplace", "args": { "path": "/work/MonApp/a.svelte" } }
        ] }),
    );
    sent(&conn, 3, json!({ "role": "tool", "content": [{ "type": "tool-result", "result": "ok" }] }));
    host.sync(&mut store);
    let texts: Vec<String> = rows(&store, SESSION).into_iter().map(|(_, text)| text).collect();
    assert_eq!(texts, [REQUEST, ANSWER, "Shell: git push"], "the answer is there before the turn is over");

    // The next request begins: the first turn is written, under its own ids.
    turn(&conn, 0, "r1", "m1", REQUEST, 1796810520000, &[Step::Said(ANSWER), Step::Ran("git push")]);
    asked(&conn, 4, "r2", "Passe maintenant au prélèvement mensuel");
    host.sync(&mut store);
    let now = rows(&store, SESSION);
    let keys: Vec<&str> = now.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(now.len(), 4, "{keys:?}");
    assert_eq!(now.iter().filter(|(_, text)| text == REQUEST).count(), 1);
    assert!(keys.contains(&key("m1").as_str()) && keys.contains(&key("m1#answer").as_str()));
    assert_eq!(now.iter().filter(|(key, _)| key.contains(":live-")).count(), 1);

    // It is over in its turn, and nothing follows it.
    turn(&conn, 1, "r2", "m2", "Passe maintenant au prélèvement mensuel", 1796810620000, &[Step::Said(ANSWER)]);
    host.sync(&mut store);
    assert!(rows(&store, SESSION).iter().all(|(key, _)| !key.contains(":live-")));
}

/// Cursor moved its conversations with the ids of their messages.
#[test]
fn a_conversation_read_from_the_first_store_is_not_indexed_twice() {
    let host = Host::new("moved");
    let mut store = host.store();
    let message = |key: &str, role: Role, minute: u32, text: &str| Message {
        key: key.to_string(),
        role,
        at: Some(format!("2026-12-07T10:{:02}:00.000Z", minute)),
        order: None,
        text: text.to_string(),
        actions: Vec::new(),
        files: Vec::new(),
    };
    let source = SourceConversation {
        origin_id: SESSION.to_string(),
        root_id: SESSION.to_string(),
        tool: "cursor",
        title: Some("Virement".to_string()),
        workspace: Some("/work/MonApp".to_string()),
        created_at: None,
        version: "old".to_string(),
        source_path: None,
        branch: None,
    };
    let held = [
        message("m1", Role::User, 0, REQUEST),
        message("bubble-1", Role::Assistant, 1, ANSWER),
        message("m2", Role::User, 2, "Passe maintenant au prélèvement mensuel"),
    ];
    // The last turn was open: the first store left it unread.
    let mut seen = vec![hash_key("m1"), hash_key("bubble-1")];
    seen.sort_unstable();
    store.apply(&source, true, &held, &seen).unwrap();

    let conn = host.session(SESSION, "Virement");
    turn(&conn, 0, "r1", "m1", REQUEST, 1796637600000, &[Step::Said(ANSWER)]);
    turn(&conn, 1, "r2", "m2", "Passe maintenant au prélèvement mensuel", 1796637720000, &[Step::Said("Le prélèvement mensuel est en place, testé sur un compte fictif.")]);
    turn(&conn, 2, "r3", "m3", "Ajoute la facture en pièce jointe du mail", 1796810400000, &[Step::Said(ANSWER)]);
    host.sync(&mut store);
    let keys: Vec<String> = rows(&store, SESSION).into_iter().map(|(key, _)| key).collect();
    assert_eq!(keys, [key("m1"), key("m1#answer"), key("m2"), key("m2#answer"), key("m3"), key("m3#answer")]);
    assert_eq!(host.sync(&mut store).origins_updated, 0);
}

#[test]
fn a_sub_agent_is_filed_under_the_conversation_it_works_for() {
    const CHILD: &str = "99999999-2222-4333-8444-555555555555";
    let host = Host::new("child");
    let conn = host.session(SESSION, "Virement");
    turn(&conn, 0, "r1", "m1", REQUEST, 1796810400000, &[Step::Said(ANSWER)]);
    let child = host.session(CHILD, "Explore");
    turn(&child, 0, "", "c1", "Cherche où le mandat est signé dans le code", 1796810410000, &[Step::Said(ANSWER)]);
    host.child_of(SESSION, CHILD);
    let mut store = host.store();
    host.sync(&mut store);
    let conversations: i64 = store.conn.query_row("SELECT COUNT(*) FROM conversations", [], |row| row.get(0)).unwrap();
    assert_eq!(conversations, 1);
    assert_eq!(rows(&store, SESSION).len(), 4);
    let recent = store.recent(&recent::RecentOptions { limit: 5, exchanges: 3, ..Default::default() }, chrono::Utc::now()).unwrap();
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].last_exchanges.len(), 1, "what a sub-agent was asked is not what the user asked");
    assert_eq!(recent[0].last_exchanges[0].request, REQUEST);
}

#[test]
fn a_secret_of_the_turn_in_progress_is_masked_before_it_is_stored() {
    let host = Host::new("secret");
    let conn = host.session(SESSION, "Clé");
    // Made here, so that no file holds something shaped like a key.
    let secret = format!("ghp_{}", "a1B2c3D4e5F6".repeat(3));
    asked(&conn, 0, "r1", &format!("Range cette clé dans le coffre du projet : {}", secret));
    sent(&conn, 1, json!({ "role": "assistant", "content": [{ "type": "tool-call", "toolName": "Shell", "args": { "command": format!("gh auth login --with-token {}", secret) } }] }));
    let mut store = host.store();
    host.sync(&mut store);
    let held = rows(&store, SESSION);
    assert_eq!(held.len(), 2);
    assert!(held.iter().all(|(_, text)| !text.contains(&secret)));
}

#[test]
fn a_session_that_cannot_be_read_does_not_hold_back_the_others() {
    let host = Host::new("broken");
    let broken = host.root.join("sessions/broken");
    std::fs::create_dir_all(&broken).unwrap();
    std::fs::write(broken.join("session.sqlite"), "not a database").unwrap();
    std::fs::write(broken.join("meta.json"), "{}").unwrap();
    let conn = host.session(SESSION, "Virement");
    turn(&conn, 0, "r1", "m1", REQUEST, 1796810400000, &[Step::Said(ANSWER)]);
    let mut store = host.store();
    let mut report = SyncReport::default();
    sync_cursor_host(&mut store, &host.root, &mut report, &|_| false).unwrap();
    assert_eq!((report.origins_updated, report.skipped.len()), (1, 1), "{:?}", report.skipped);
    assert_eq!(rows(&store, SESSION).len(), 2);
}

#[test]
fn the_branch_is_read_from_the_files_of_git_in_a_worktree_too() {
    let host = Host::new("branch");
    let (repository, worktree) = (host.root.join("repository"), host.root.join("worktree"));
    let private = repository.join(".git/worktrees/worktree");
    std::fs::create_dir_all(&private).unwrap();
    std::fs::create_dir_all(worktree.join("src")).unwrap();
    std::fs::write(repository.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(private.join("HEAD"), "ref: refs/heads/wip/virement\n").unwrap();
    std::fs::write(worktree.join(".git"), format!("gitdir: {}\n", private.display())).unwrap();
    assert_eq!(branch_of(&repository.to_string_lossy()).as_deref(), Some("main"));
    assert_eq!(branch_of(&worktree.join("src").to_string_lossy()).as_deref(), Some("wip/virement"));
}

/// Cursor moved some conversations with the messages of their last turn
/// and not the turn itself, which the first store had already given.
#[test]
fn the_last_turn_of_a_conversation_that_moved_is_not_indexed_twice() {
    let host = Host::new("moved-open");
    let mut store = host.store();
    let conn = host.session(SESSION, "Virement");
    asked(&conn, 1, "r1", &format!("<system_reminder>Work alone.</system_reminder>\n{}", REQUEST));
    let meta = host.root.join("sessions").join(SESSION).join("meta.json");
    std::fs::write(&meta, json!({ "origin": "migrated-from-renderer-cas", "workspacePaths": null }).to_string()).unwrap();
    let source = SourceConversation {
        origin_id: SESSION.to_string(),
        root_id: SESSION.to_string(),
        tool: "cursor",
        title: None,
        workspace: None,
        created_at: None,
        version: "old".to_string(),
        source_path: None,
        branch: None,
    };
    let request = Message {
        key: "m1".to_string(),
        role: Role::User,
        at: Some("2026-12-07T10:00:00.000Z".to_string()),
        order: None,
        text: REQUEST.to_string(),
        actions: Vec::new(),
        files: Vec::new(),
    };
    store.apply(&source, true, &[request], &[hash_key("m1")]).unwrap();
    host.sync(&mut store);
    assert_eq!(rows(&store, SESSION), [(key("m1"), REQUEST.to_string())]);

    // It goes on in its new place.
    asked(&conn, 2, "r2", "Passe maintenant au prélèvement mensuel");
    host.sync(&mut store);
    let now = rows(&store, SESSION);
    assert_eq!(now.len(), 2);
    assert!(now[1].0.starts_with(&key("live-")));
}

#[test]
fn a_notice_of_cursor_is_no_request_and_a_request_said_twice_is_two() {
    let host = Host::new("notice");
    let conn = host.session(SESSION, "Virement");
    let notice = "<timestamp>Wednesday, Dec 9, 2026, 11:05 AM (UTC+1)</timestamp>\n<system_notification>\nA command is over.\n</system_notification>\n<user_query>Briefly inform the user about the task result.</user_query>";
    asked(&conn, 1, "r1", REQUEST);
    turn(&conn, 0, "r1", "m1", REQUEST, 1796810520000, &[Step::Said("Je lance les essais du paiement.")]);
    turn(&conn, 1, "r2", "m2", notice, 1796810620000, &[Step::Said(ANSWER)]);
    let mut store = host.store();
    host.sync(&mut store);
    let now = rows(&store, SESSION);
    assert_eq!(now.iter().filter(|(_, text)| text == REQUEST).count(), 1, "{now:?}");
    assert!(now.iter().all(|(key, text)| !key.contains(":live-") && !key.contains(":m2") && !text.contains("command is over") && !text.contains("Briefly")), "{now:?}");
    assert!(now.contains(&(key("m1#answer"), ANSWER.to_string())), "{now:?}");

    asked(&conn, 2, "r3", REQUEST);
    host.sync(&mut store);
    assert_eq!(rows(&store, SESSION).iter().filter(|(_, text)| text == REQUEST).count(), 2);
}

/// The folder of a sub-agent may be there before Cursor says whose it is.
#[test]
fn a_sub_agent_read_before_its_link_joins_its_conversation() {
    let host = Host::new("late-link");
    let child = "22222222-2222-4222-8222-222222222222";
    turn(&host.session(SESSION, "Virement"), 0, "r1", "m1", REQUEST, 1796810520000, &[Step::Said(ANSWER)]);
    let conn = host.session(child, "Essais");
    turn(&conn, 0, "c1", "k1", "Lance les essais du paiement", 1796810530000, &[Step::Said(ANSWER)]);
    let mut store = host.store();
    host.sync(&mut store);
    assert_eq!(rows(&store, child).len(), 2);

    host.child_of(SESSION, child);
    // Its own store has not changed since: another one has.
    asked(&host.session(SESSION, "Virement"), 1, "r1", REQUEST);
    host.sync(&mut store);
    assert_eq!((rows(&store, child).len(), rows(&store, SESSION).len()), (0, 4));
    let left: i64 = store.conn.query_row("SELECT COUNT(*) FROM conversations WHERE id = ?1", [child], |row| row.get(0)).unwrap();
    assert_eq!(left, 0);
    turn(&conn, 1, "c2", "k2", "Relance-les sur la version corrigée", 1796810630000, &[Step::Said(ANSWER)]);
    host.sync(&mut store);
    assert_eq!(rows(&store, child), [], "nothing is left under the sub-agent");
    assert_eq!(rows(&store, SESSION).len(), 6);
}

#[test]
fn without_the_list_of_sub_agents_the_known_sessions_are_still_read() {
    let host = Host::new("no-list");
    let conn = host.session(SESSION, "Virement");
    turn(&conn, 0, "r1", "m1", REQUEST, 1796810520000, &[Step::Said(ANSWER)]);
    let mut store = host.store();
    host.sync(&mut store);

    Connection::open(host.root.join("data.sqlite")).unwrap().execute_batch("ALTER TABLE ItemTable RENAME TO Elsewhere").unwrap();
    turn(&conn, 1, "r2", "m2", "Passe maintenant au prélèvement mensuel", 1796810620000, &[Step::Said(ANSWER)]);
    let unknown = "33333333-3333-4333-8333-333333333333";
    turn(&host.session(unknown, "Essais"), 0, "c1", "k1", "Lance les essais du paiement", 1796810530000, &[Step::Said(ANSWER)]);
    let mut report = SyncReport::default();
    sync_cursor_host(&mut store, &host.root, &mut report, &|_| false).unwrap();
    assert_eq!((report.origins_updated, report.skipped.len()), (1, 1), "{:?}", report.skipped);
    assert_eq!(rows(&store, SESSION).len(), 4);

    Connection::open(host.root.join("data.sqlite")).unwrap().execute_batch("ALTER TABLE Elsewhere RENAME TO ItemTable").unwrap();
    host.sync(&mut store);
    assert_eq!(rows(&store, unknown).len(), 2);
}
