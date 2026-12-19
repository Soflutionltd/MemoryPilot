//! The word rules are frozen. They were tuned question by question, until a
//! tuned set scored 800 out of 800 and an unseen one 546: another word makes
//! the known questions pass and tells nothing about the next one.
//!
//! The lab is outside the workspace: this test sits here so that the usual
//! test run, the CI and the release script all meet it.
//!
//! Lifting the freeze is a decision of the maintainer. Then run the
//! decision benchmark on the validation set before and after, note both
//! results in `frozen-rules.txt` and update the digests there.
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

#[test]
fn word_rules_do_not_change_without_a_decision() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("experiments/rust-recall");
    let frozen = fs::read_to_string(root.join("frozen-rules.txt")).unwrap();
    let mut checked = 0;
    for line in frozen.lines().filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let (digest, file) = line.split_once("  ").expect("digest, two spaces, file");
        let found: String = Sha256::digest(fs::read(root.join(file)).unwrap())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(found, digest, "{file} is frozen, see frozen-rules.txt");
        checked += 1;
    }
    assert_eq!(checked, 9, "a rule file left the freeze");
}
