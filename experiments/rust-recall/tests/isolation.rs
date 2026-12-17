use std::process::Command;

#[test]
fn rejects_a_real_database_path() {
    let output = Command::new(env!("CARGO_BIN_EXE_rust-recall-lab"))
        .args(["build", "memory.db"])
        .output()
        .unwrap();
    assert!(!output.status.success());
}

#[test]
fn ranked_requires_explicit_weights() {
    check_missing_weights("ranked");
}

#[test]
fn verified_requires_explicit_weights() {
    check_missing_weights("verified");
    check_missing_weights("qa");
}

fn check_missing_weights(mode: &str) {
    let dir = std::env::temp_dir().join(format!("{mode}-missing-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let workload = dir.join("workload100000.json");
    std::fs::write(&workload, "[]").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_rust-recall-lab"))
        .current_dir(&dir)
        .env_remove("RECALL_QA_DIR")
        .env_remove("RECALL_RANK_TOKENIZER")
        .env_remove("RECALL_RANK_WEIGHTS")
        .args([mode, "100000"])
        .output()
        .unwrap();
    std::fs::remove_file(workload).unwrap();
    std::fs::remove_dir(dir).unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("NotPresent"));
}
