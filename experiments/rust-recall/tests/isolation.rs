use std::process::Command;

#[test]
fn rejects_a_real_database_path() {
    let output = Command::new(env!("CARGO_BIN_EXE_rust-recall-lab"))
        .args(["build", "memory.db"])
        .output()
        .unwrap();
    assert!(!output.status.success());
}
