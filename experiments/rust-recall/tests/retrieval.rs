use serde_json::Value;
use std::{fs, process::Command};

#[test]
fn bilingual_regression() {
    let root = std::env::temp_dir().join(format!("recall-regression-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let count = match std::env::var("RECALL_MILLION").as_deref() {
        Ok("1") => "1000000",
        _ => "100000",
    };
    let run = |mode: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_rust-recall-lab"))
            .current_dir(&root)
            .args([mode, count])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    run("fixture");
    run("build");
    let path = root.join(format!("workload{count}.json"));
    let mut queries: Vec<String> = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let mut answers: Vec<u64> =
        serde_json::from_slice(&fs::read(root.join(format!("expected{count}.json"))).unwrap())
            .unwrap();
    let cases: Vec<(String, u64)> =
        serde_json::from_str(include_str!("../regression.json")).unwrap();
    for (query, answer) in cases {
        queries.push(query);
        answers.push(answer);
    }
    fs::write(path, serde_json::to_vec(&queries).unwrap()).unwrap();
    let output = run("native");
    fs::remove_dir_all(&root).unwrap();
    assert_eq!(output.lines().count(), 1 + answers.len() * 2);
    for (ordinal, line) in output.lines().skip(1).enumerate() {
        let record: Value = serde_json::from_str(line).unwrap();
        let index = ordinal % answers.len();
        assert_eq!(record["index"], index);
        assert_eq!(record["pass"], ordinal / answers.len());
        assert_eq!(record["abstain"], answers[index] == 0, "{}", queries[index]);
        if answers[index] != 0 {
            assert_eq!(record["top"][0], answers[index], "{}", queries[index]);
        }
    }
}
