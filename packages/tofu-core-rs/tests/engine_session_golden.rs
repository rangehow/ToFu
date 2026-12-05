//! Replay the retained engine session corpus through the production binary.
//!
//! Every case of `tests/rust_parity_engine/cases.jsonl` runs through the
//! engine's `engine_session` boundary and must reproduce, byte for byte, the
//! parts captured in `tests/fixtures/engine_session_golden.json`.
//! No behavioural differences are skipped. A diagnosed difference still
//! fails this gate; same-process replay cannot certify crash recovery.

use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Stdio};

const CASES: &str = include_str!("../../../tests/rust_parity_engine/cases.jsonl");
const GOLDEN: &str = include_str!("fixtures/engine_session_golden.json");

#[test]
fn every_recorded_engine_session_matches_the_retained_wire_evidence() {
    let golden: Value = serde_json::from_str(GOLDEN).unwrap();
    let cases: Vec<Value> = CASES
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let expected_cases = golden["cases"].as_object().unwrap();
    assert!(!cases.is_empty(), "the engine corpus is empty");
    assert_eq!(
        cases.len(),
        expected_cases.len(),
        "orphaned or missing golden cases"
    );

    let mut child = Command::new(env!("CARGO_BIN_EXE_tofu-engine"))
        .arg("parity")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let output = std::thread::scope(|scope| {
        let cases = &cases;
        let write = scope.spawn(move || {
            for case in cases {
                let request =
                    json!({"id":case["name"],"boundary":"engine_session","input":case["input"]});
                writeln!(input, "{request}").unwrap();
            }
        });
        let output = child.wait_with_output().unwrap();
        write.join().unwrap();
        output
    });
    assert!(
        output.status.success(),
        "tofu-engine parity exited with {}",
        output.status
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let answers: Vec<_> = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("one JSON answer per line"))
        .collect();
    assert_eq!(
        cases.len(),
        answers.len(),
        "the process answered every request exactly once"
    );

    let mut seen = std::collections::HashSet::new();
    let mut differences = Vec::new();
    for (case, answer) in cases.iter().zip(answers) {
        let name = case["name"].as_str().unwrap();
        assert!(seen.insert(name), "duplicate case {name}");
        assert_eq!(answer["id"], name, "answer order and identity");
        assert!(
            answer.get("unsupported").is_none() && answer.get("error").is_none(),
            "{name}: the process refused the case: {answer}"
        );
        let expected = expected_cases
            .get(name)
            .unwrap_or_else(|| panic!("case {name} has no golden evidence"));
        let parts = answer["parts"]
            .as_array()
            .unwrap_or_else(|| panic!("{name}: the process refused the case: {answer}"));
        assert_eq!(
            parts
                .iter()
                .map(|part| part["name"].as_str())
                .collect::<Vec<_>>(),
            ["outcome", "requests", "tools", "fallbacks", "events"].map(Some),
            "{name}: part names"
        );
        for part in parts {
            let label = part["name"].as_str().unwrap();
            let actual =
                String::from_utf8(STANDARD.decode(part["b64"].as_str().unwrap()).unwrap()).unwrap();
            if expected[label].as_str() != Some(actual.as_str()) {
                differences.push(format!(
                    "{name}/{label}\n  expected: {}\n  observed: {actual}",
                    expected[label]
                ));
            }
        }
    }
    assert!(
        differences.is_empty(),
        "unexplained differences:\n{}",
        differences.join("\n")
    );
}
