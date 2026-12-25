use std::fs;
use std::path::Path;

use crate::output;

use super::*;

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("packages/tofu-xtask sits two levels below repository root")
}

#[test]
fn committed_outputs_match_byte_for_byte() {
    let root = repo_root();
    let contract_yaml = fs::read_to_string(root.join(CONTRACT)).expect("read contract");
    let release_yaml = fs::read_to_string(root.join(API_RELEASE_CONTRACT)).expect("read release");
    let loaded = load(&contract_yaml, &release_yaml).expect("load contract");

    let rust_notes = output::rustfmt(
        root,
        RUST_NOTE_VOCABULARY_OUTPUT,
        render_rust_note_vocabulary(&loaded).unwrap(),
    )
    .unwrap();
    let rust_change_page = output::rustfmt(
        root,
        RUST_CHANGE_PAGE_OUTPUT,
        render_rust_change_page(&loaded).unwrap(),
    )
    .unwrap();
    let cases = [
        (RUST_NOTE_VOCABULARY_OUTPUT, rust_notes),
        (RUST_CHANGE_PAGE_OUTPUT, rust_change_page),
        (TYPESCRIPT_OUTPUT, render_typescript(&loaded).unwrap()),
    ];
    for (path, rendered) in cases {
        let committed = fs::read_to_string(root.join(path))
            .unwrap_or_else(|error| panic!("read {path}: {error}"));
        assert_eq!(rendered, committed, "byte mismatch in {path}");
    }
}

#[test]
fn rejects_invalid_retry_duplicate_keys_and_undeclared_fixed_query() {
    let root = repo_root();
    let contract_yaml = fs::read_to_string(root.join(CONTRACT)).expect("read contract");
    let release_yaml = fs::read_to_string(root.join(API_RELEASE_CONTRACT)).expect("read release");

    let dup = format!("{contract_yaml}\nopenapi: 3.1.0\n");
    let dup_err = load(&dup, &release_yaml)
        .err()
        .expect("duplicate top-level key must be rejected");
    assert!(
        dup_err.contains("duplicate entry with key \"openapi\""),
        "unexpected duplicate-key error: {dup_err}"
    );

    let mut loaded = load(&contract_yaml, &release_yaml).unwrap();
    loaded.document["x-tofu-command-retry"]["maxAttempts"] = Value::from(1);
    let err = render_typescript(&loaded).unwrap_err();
    assert!(err.contains("maxAttempts"), "{err}");

    let mut loaded = load(&contract_yaml, &release_yaml).unwrap();
    loaded.document["paths"]["/api/v4/conversations/{conversationId}/sync"]["get"]
        ["x-tofu-client-fixed-query"] = serde_json::json!({"undeclared": "refs"});
    let err = render_typescript(&loaded).unwrap_err();
    assert!(err.contains("fixes undeclared query"), "{err}");
}

#[test]
fn idempotent_commands_serialize_body_once_without_json_roundtrip() {
    let root = repo_root();
    let contract_yaml = fs::read_to_string(root.join(CONTRACT)).expect("read contract");
    let release_yaml = fs::read_to_string(root.join(API_RELEASE_CONTRACT)).expect("read release");
    let loaded = load(&contract_yaml, &release_yaml).expect("load contract");
    let rendered = render_typescript(&loaded).expect("render ts");
    assert!(
        !rendered.contains("JSON.parse(JSON.stringify("),
        "idempotent commands must serialize once without JSON.parse(JSON.stringify(...)) roundtrip"
    );
    assert!(
        rendered.contains("body: command.body, json: undefined"),
        "idempotent commands must pass pre-serialized immutable command.body across retries"
    );
}
