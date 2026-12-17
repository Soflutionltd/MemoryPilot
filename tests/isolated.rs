//! Exercise the real MCP transport, including direct IDs, after restart.
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};

fn exchange(root: &Path, ids: [&str; 4], requests: &[(&str, Value)]) -> Vec<Value> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_MemoryPilot"))
        .arg("--isolated-stdio")
        .env_remove("MEMORYPILOT_DB")
        .env("MEMORYPILOT_HOME", root)
        .env("MEMORYPILOT_PRIVATE_OWNER", ids[0])
        .env("MEMORYPILOT_PRIVATE_APP", ids[1])
        .env("MEMORYPILOT_PRIVATE_PROJECT", ids[2])
        .env("MEMORYPILOT_PRIVATE_SESSION", ids[3])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut replies = Vec::new();
    for (index, (name, args)) in requests.iter().enumerate() {
        let request = json!({"jsonrpc":"2.0","id":index,"method":"tools/call","params":{"name":name,"arguments":args}});
        writeln!(input, "{request}").unwrap();
        let reply: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        assert_eq!(reply["id"], index);
        assert!(reply["result"]["content"][0]["text"].is_string(), "{reply}");
        replies.push(reply["result"].clone());
    }
    drop(input);
    assert!(child.wait().unwrap().success());
    replies
}

#[test]
fn separate_processes_cannot_cross_the_launcher_scope() {
    let root = std::env::temp_dir().join(format!(
        "mp-isolated-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_micros()
    ));
    std::fs::create_dir(&root).unwrap();
    let scope = ["one", "editor", "garden", "first"];
    let content = "The garden calendar marks violet tulips for October.";
    let saved = exchange(&root, scope, &[("add_memory", json!({"content":content}))]);
    let record: Value =
        serde_json::from_str(saved[0]["content"][0]["text"].as_str().unwrap()).unwrap();
    let id = record["id"].as_str().unwrap();
    let read = ("get_memory", json!({"id":id}));
    let original = exchange(
        &root,
        scope,
        &[
            read.clone(),
            ("memory_admin", json!({"action":"get_memory","id":id})),
            ("get_memory", json!({"id":id,"project":"other"})),
            ("add_memory", json!({"content":content,"kind":"preference"})),
            ("get_memory", json!({"id":id,"session_id":"other"})),
        ],
    );
    assert!(original[0].to_string().contains(content));
    assert!(original[1..].iter().all(|reply| reply["isError"] == true));
    for field in 0..4 {
        let mut other = scope;
        other[field] = "different";
        let replies = exchange(
            &root,
            other,
            &[
                read.clone(),
                ("get_memory", json!({"id":id,"history":true})),
                ("recall", json!({"compact":true})),
                ("get_user_profile", json!({})),
            ],
        );
        assert!(replies
            .iter()
            .all(|reply| !reply.to_string().contains(content)));
        assert!(replies[2..].iter().all(|reply| reply["isError"] != true));
    }
    assert!(exchange(&root, scope, &[read])[0]
        .to_string()
        .contains(content));
    std::fs::remove_dir_all(root).unwrap();
}
