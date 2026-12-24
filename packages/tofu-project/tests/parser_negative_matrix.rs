//! Negative-input matrix for every `tofu-project` parser that consumes data
//! produced outside this process: shell source typed by a human or a model,
//! DAG node payloads from the execution host, git stdout, ripgrep records,
//! CLI argv and dispatch identifiers.
//!
//! Two behaviours are asserted per case and nothing else:
//!
//! * **reject** — a governed [`ProjectError`] variant (never a panic, a hang,
//!   or an unbounded allocation), or `None`/`Err` for the `Option`/`Result`
//!   shims those parsers expose; and
//! * **accept** — the decoded value re-encodes to an equivalent value and
//!   satisfies the documented invariant (deterministic ordering, no silent
//!   truncation, ids preserved).
//!
//! Panics are collected with `catch_unwind` so a failure names the offending
//! input instead of aborting the whole matrix, but a collected panic always
//! fails the test.

use std::panic::{catch_unwind, AssertUnwindSafe};

use serde_json::{json, Value};

use tofu_project::command_heredoc::{
    command_admission_view, command_rewrite_text, command_stdin_intent_view,
    literal_heredoc_body_view,
};
use tofu_project::command_setup::{
    drop_continuations, literal_loop_values, scan, substitute_loop_reference, substitution_end,
};
use tofu_project::command_structure::{parse_shell_structure, ShellItem};
use tofu_project::copy_plan::parse_cp_argv;
use tofu_project::dag_pump::{compile_dag_plan, NodeInputSpec};
use tofu_project::dag_rpc;
use tofu_project::dispatch_changes_budget::parse_uuid_bytes;
use tofu_project::error::ProjectError;
use tofu_project::gitignore_suggest::parse_gitignore_dir_names;
use tofu_project::grep_engine_plan::parse_record_line;
use tofu_project::grep_translate::parse_grep_for_rg;
use tofu_project::insertion_conflicts::parse_stages;
use tofu_project::network_cmd::parse_ssh_g_output;
use tofu_project::read_tools_core::parse_display_match;

/// Adversarial single-input corpus shared by every text parser.
///
/// Deliberate omissions: no `\0` inside a shell string is required (the shell
/// scanner rejects a trailing escape, so it is covered), and no multi-megabyte
/// case — the corpus stays deterministic and fast.
fn text_corpus() -> Vec<(&'static str, String)> {
    let long_ascii = "a".repeat(64 * 1024);
    let long_utf8 = "日".repeat(8 * 1024);
    vec![
        ("empty", String::new()),
        ("spaces", "   \t  ".to_string()),
        ("newlines", "\n\n\r\n".to_string()),
        ("nul", "\0".to_string()),
        ("nul_inside", "echo a\0b".to_string()),
        ("control_chars", "\u{1}\u{2}\u{7}\u{1b}\u{1f}".to_string()),
        ("del_high", "\u{7f}\u{85}\u{9f}".to_string()),
        ("lone_quote", "'".to_string()),
        ("lone_dquote", "\"".to_string()),
        ("open_subst", "$(".to_string()),
        ("nested_subst", "$(a $(b $(c".to_string()),
        ("trailing_backslash", "echo abc\\".to_string()),
        ("backslash_crlf", "echo a\\\r\nb".to_string()),
        ("heredoc_open", "cat <<EOF".to_string()),
        ("heredoc_no_end", "cat <<EOF\nbody\n".to_string()),
        ("unterminated_braces", "echo ${a".to_string()),
        ("glob_star", "*".to_string()),
        ("glob_deep", "**/**/**/**".to_string()),
        ("redirect_loop", "> > > >".to_string()),
        ("pipes", "|||||".to_string()),
        ("non_ascii", "café ünïcode 日本語 🚀".to_string()),
        ("non_ascii_truncated", "日本語".to_string()),
        ("utf8_boundary_3", "日".to_string()),
        ("surrogate_like", "\u{fffd}\u{fffe}".to_string()),
        ("rtl", "\u{202e}abc".to_string()),
        ("combining", "a\u{0301}\u{0301}\u{0301}".to_string()),
        ("long_ascii", long_ascii),
        ("long_utf8", long_utf8),
        ("deep_parens", "(".repeat(1024)),
        ("deep_braces", "{".repeat(1024)),
        ("deep_quotes", "\"'".repeat(1024)),
        ("process_subst", "<(cat)".to_string()),
        ("arith", "$((1+$(2))))".to_string()),
        ("backtick", "`echo hi`".to_string()),
        ("ansi", "\u{1b}[31mred\u{1b}[0m".to_string()),
    ]
}

/// Runs `body` for every corpus entry and reports the entries that panicked.
fn assert_no_panic<T>(label: &str, mut body: impl FnMut(&str) -> T) {
    let mut failures: Vec<String> = Vec::new();
    for (name, input) in text_corpus() {
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            body(&input);
        }));
        if let Err(payload) = outcome {
            let detail = payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&str>().copied())
                .unwrap_or("<non-string panic>");
            failures.push(format!("{name} ({} bytes): {detail}", input.len()));
        }
    }
    assert!(
        failures.is_empty(),
        "{label} panicked on external input: {failures:?}"
    );
}

// ── shell source parsers ─────────────────────────────────────────────────────

#[test]
fn shell_structure_parser_never_panics_on_external_text() {
    assert_no_panic("parse_shell_structure", |input| {
        let char_len = input.chars().count();
        match parse_shell_structure(input) {
            Ok(items) => {
                let encoded = serde_json::to_value(&items).expect("shell items serialize");
                let decoded: Vec<ShellItem> =
                    serde_json::from_value(encoded).expect("shell items deserialize");
                assert_eq!(items, decoded, "round-trip diverged for {input:?}");
                assert_eq!(
                    parse_shell_structure(input),
                    Ok(items),
                    "parse_shell_structure not deterministic for {input:?}"
                );
            }
            Err(ProjectError::ShellStructureUnknown { reason, offset }) => {
                assert!(!reason.is_empty(), "empty reason for {input:?}");
                assert!(
                    offset <= char_len,
                    "offset {offset} > char_len {char_len} for {input:?}"
                );
            }
            Err(other) => panic!("unexpected error variant for {input:?}: {other:?}"),
        }
    });
    assert_no_panic("drop_continuations", |input| {
        let out = drop_continuations(input);
        assert!(out.len() <= input.len(), "grew input: {input:?} -> {out:?}");
        assert!(
            !out.contains("\\\n"),
            "continuation remained for {input:?}: {out:?}"
        );
        assert_eq!(drop_continuations(input), out, "non-deterministic");
    });
    assert_no_panic("command_admission_view", |input| {
        let out = command_admission_view(input);
        assert_eq!(
            out.chars().count(),
            input.chars().count(),
            "char length changed for {input:?}"
        );
        assert_eq!(command_admission_view(input), out, "non-deterministic");
    });
    assert_no_panic("literal_heredoc_body_view", |input| {
        let out = literal_heredoc_body_view(input);
        assert_eq!(
            out.chars().count(),
            input.chars().count(),
            "char length changed for {input:?}"
        );
        assert_eq!(literal_heredoc_body_view(input), out, "non-deterministic");
    });
    assert_no_panic("command_rewrite_text", |input| {
        let char_len = input.chars().count();
        let out = command_rewrite_text(input);
        if let Some(ref rw) = out {
            assert_eq!(
                rw.view.chars().count(),
                char_len,
                "rewrite view char count diverged for {input:?}"
            );
            for &(start, end) in &rw.ranges {
                assert!(
                    start <= end && end <= char_len,
                    "rewrite range ({start}, {end}) out of bounds ({char_len}) for {input:?}"
                );
            }
        }
        assert_eq!(command_rewrite_text(input), out, "non-deterministic");
    });
    assert_no_panic("command_stdin_intent_view", |input| {
        let (view, children) = command_stdin_intent_view(input);
        assert_eq!(
            view.chars().count(),
            input.chars().count(),
            "intent view char count diverged for {input:?}"
        );
        for (body, _) in &children {
            assert!(
                body.len() <= input.len(),
                "extracted stdin body larger than source for {input:?}"
            );
        }
        assert_eq!(
            command_stdin_intent_view(input),
            (view, children),
            "non-deterministic"
        );
    });
    assert_no_panic("scan_shell_words", |input| match scan(input, true) {
        Ok(tokens) => {
            let total_bytes: usize = tokens.iter().map(|(w, s)| w.len() + s.len()).sum();
            assert!(
                total_bytes <= input.len(),
                "scanned word bytes {total_bytes} > {} for {input:?}",
                input.len()
            );
            assert_eq!(scan(input, true), Ok(tokens), "non-deterministic");
        }
        Err(ProjectError::Value(msg)) => {
            assert!(!msg.is_empty(), "empty Value error for {input:?}");
        }
        Err(other) => panic!("unexpected scan(true) error for {input:?}: {other:?}"),
    });
    assert_no_panic("scan_shell_fragments", |input| match scan(input, false) {
        Ok(tokens) => {
            let total_bytes: usize = tokens.iter().map(|(w, s)| w.len() + s.len()).sum();
            assert!(
                total_bytes <= input.len(),
                "scanned fragment bytes {total_bytes} > {} for {input:?}",
                input.len()
            );
            assert_eq!(scan(input, false), Ok(tokens), "non-deterministic");
        }
        Err(ProjectError::Value(msg)) => {
            assert!(!msg.is_empty(), "empty Value error for {input:?}");
        }
        Err(other) => panic!("unexpected scan(false) error for {input:?}: {other:?}"),
    });
    assert_no_panic("literal_loop_values", |input| {
        let vals = literal_loop_values(input);
        if let Some(ref items) = vals {
            for item in items {
                assert!(
                    item.len() <= input.len(),
                    "loop item {item:?} exceeds input length for {input:?}"
                );
            }
        }
        assert_eq!(literal_loop_values(input), vals, "non-deterministic");
    });
    assert_no_panic("substitution_end_at_end", |input| {
        let start = input.len().saturating_sub(2);
        match substitution_end(input, start) {
            Ok(end) => {
                assert!(
                    start < end && end <= input.len() && input.is_char_boundary(end),
                    "invalid substitution_end {end} from {start} for {input:?}"
                );
            }
            Err(ProjectError::Value(msg)) => {
                assert_eq!(msg, "Unclosed substitution", "unexpected msg for {input:?}");
            }
            Err(other) => panic!("unexpected substitution_end error for {input:?}: {other:?}"),
        }
    });
    assert_no_panic("substitute_loop_reference", |input| {
        let out = substitute_loop_reference(input, "v", "x", &|_| true);
        assert_eq!(
            substitute_loop_reference(input, "v", "x", &|_| true),
            out,
            "non-deterministic"
        );
        if let Some(ref replaced) = out {
            assert!(
                replaced.len() <= input.len(),
                "replacing $v with single char x should not grow length for {input:?}"
            );
        }
    });
}

#[test]
fn shell_structure_rejects_unterminated_constructs_with_governed_error() {
    // Every case is an unterminated or misplaced construct. The parser must
    // report `ShellStructureUnknown` with a byte offset inside the input rather
    // than return a silently truncated script.
    for source in [
        "echo 'a",
        "echo \"a",
        "echo $(a",
        "case x in",
        "a;;",
        "echo ${a",
        "(",
        "$(",
        "${",
    ] {
        match parse_shell_structure(source) {
            Ok(items) => panic!("unterminated shell accepted: {source:?} -> {items:?}"),
            Err(ProjectError::ShellStructureUnknown { reason, offset }) => {
                assert!(!reason.is_empty(), "empty reason for {source:?}");
                assert!(offset <= source.len(), "offset {offset} outside {source:?}");
            }
            Err(other) => panic!("unexpected error variant for {source:?}: {other:?}"),
        }
    }
    // Depth is bounded, so deep nesting is rejected instead of exhausting the
    // stack.
    let deep = format!("{}{}", "$(".repeat(80), ")".repeat(80));
    assert!(
        matches!(
            parse_shell_structure(&deep),
            Err(ProjectError::ShellStructureUnknown { .. })
        ),
        "deep nesting was not rejected: {:?}",
        parse_shell_structure(&deep).map(|items| items.len())
    );
    // The word scanner reports its own governed rejections.
    for source in ["echo abc\\", "$(", "echo $(a", "echo \"a"] {
        assert!(
            matches!(scan(source, true), Err(ProjectError::Value(_))),
            "scan accepted {source:?}"
        );
    }
}

#[test]
fn accepted_shell_structure_round_trips_through_serde() {
    for source in [
        "echo hello",
        "a | b && c || d",
        "cat <<EOF > out.txt\nbody\nEOF",
        "for f in *.rs; do echo \"$f\"; done",
        "café 日本語 🚀 'quoted arg'",
    ] {
        let items = parse_shell_structure(source)
            .unwrap_or_else(|error| panic!("rejected valid shell {source:?}: {error:?}"));
        let encoded = serde_json::to_value(&items).expect("shell items serialize");
        let decoded: Vec<ShellItem> =
            serde_json::from_value(encoded.clone()).expect("shell items deserialize");
        assert_eq!(items, decoded, "encode/decode changed {source:?}");
        let reencoded = serde_json::to_value(&decoded).expect("shell items reserialize");
        assert_eq!(encoded, reencoded, "re-encode changed {source:?}");
    }
}

#[test]
fn shell_words_preserve_every_input_byte() {
    // Word scanning must not invent, drop or duplicate text: every returned word
    // is a slice of the input, and the multiset of non-space characters is
    // preserved.
    for source in ["echo café", "echo 日本語", "a\u{1}b", "echo 'a b'"] {
        let words = scan(source, true).unwrap_or_else(|e| panic!("{source:?}: {e:?}"));
        for (word, _separator) in &words {
            assert!(
                source.contains(word.as_str()),
                "invented word {word:?} for {source:?}"
            );
        }
        let mut input_chars: Vec<char> = source.chars().filter(|c| !c.is_whitespace()).collect();
        let mut word_chars: Vec<char> = words
            .iter()
            .flat_map(|(word, _)| word.chars())
            .filter(|c| !c.is_whitespace())
            .collect();
        input_chars.sort_unstable();
        word_chars.sort_unstable();
        assert_eq!(
            word_chars, input_chars,
            "scan changed the characters of {source:?}"
        );
    }
}
// ── DAG node definitions (fed by the execution host) ─────────────────────────

fn valid_spec(id: &str) -> NodeInputSpec {
    NodeInputSpec {
        node_id: id.to_string(),
        title: format!("task {id}"),
        prompt_spec: "do the thing".to_string(),
        depends_on: Vec::new(),
        read_scopes: vec!["packages/tofu-project".to_string()],
        write_scopes: vec!["packages/tofu-project/src".to_string()],
        allow_repo_wide_write: false,
        allow_barrier_dep: false,
        acceptance_checks: Vec::new(),
        model: None,
        max_retries: 1,
    }
}

#[test]
fn dag_compile_rejects_semantic_boundaries_with_string_error() {
    // Every rejection is a governed `Err(String)`; the DAG must never be
    // accepted with a silently repaired topology.
    let cases: Vec<(&str, Vec<NodeInputSpec>)> = vec![
        ("no nodes", Vec::new()),
        ("blank id", vec![valid_spec("   ")]),
        ("duplicate id", vec![valid_spec("a"), valid_spec("a")]),
        ("unknown dep", {
            let mut spec = valid_spec("a");
            spec.depends_on = vec!["ghost".to_string()];
            vec![spec]
        }),
        ("self dep", {
            let mut spec = valid_spec("a");
            spec.depends_on = vec![" a ".to_string()];
            vec![spec]
        }),
        ("cycle", {
            let mut a = valid_spec("a");
            a.depends_on = vec!["b".to_string()];
            a.allow_barrier_dep = true;
            let mut b = valid_spec("b");
            b.depends_on = vec!["a".to_string()];
            b.allow_barrier_dep = true;
            vec![a, b]
        }),
        ("absolute scope", {
            let mut spec = valid_spec("a");
            spec.write_scopes = vec!["/etc/passwd".to_string()];
            vec![spec]
        }),
        ("traversal scope", {
            let mut spec = valid_spec("a");
            spec.write_scopes = vec!["../outside".to_string()];
            vec![spec]
        }),
        ("root wide write", {
            let mut spec = valid_spec("a");
            spec.write_scopes = vec![".".to_string()];
            vec![spec]
        }),
        ("null byte scope", {
            let mut spec = valid_spec("a");
            spec.write_scopes = vec!["a\0b".to_string()];
            vec![spec]
        }),
    ];
    for (label, specs) in cases {
        let err = compile_dag_plan(1, None, specs)
            .expect_err(&format!("{label} must be rejected by compile_dag_plan"));
        assert!(
            !err.trim().is_empty(),
            "{label} produced empty error message"
        );
    }
}

#[test]
fn dag_compile_preserves_ids_and_ordering() {
    let specs = vec![valid_spec("beta"), valid_spec("alpha"), valid_spec("gamma")];
    let nodes = compile_dag_plan(7, Some("dir-1".to_string()), specs).expect("valid DAG compiles");
    let ids: Vec<&str> = nodes.keys().map(String::as_str).collect();
    assert_eq!(ids, vec!["alpha", "beta", "gamma"], "node order unstable");
    for (id, node) in &nodes {
        assert_eq!(id, &node.node_id, "map key diverged from node_id");
        assert_eq!(node.dag_revision, 7);
        assert_eq!(node.source_directive_id.as_deref(), Some("dir-1"));
    }
}

#[test]
fn dag_compile_is_deterministic_and_round_trips_through_json() {
    let build = || {
        let mut child = valid_spec("child");
        child.depends_on = vec!["parent".to_string()];
        child.read_scopes = vec!["packages/tofu-project/src".to_string()];
        vec![valid_spec("parent"), child]
    };
    let first = compile_dag_plan(3, None, build()).expect("valid DAG");
    let second = compile_dag_plan(3, None, build()).expect("valid DAG");
    assert_eq!(first, second, "compile_dag_plan is not deterministic");

    let encoded = serde_json::to_value(&first).expect("nodes serialize");
    let decoded: std::collections::BTreeMap<String, _> =
        serde_json::from_value(encoded.clone()).expect("nodes deserialize");
    assert_eq!(first, decoded, "DAG node map did not round trip");
}

#[test]
fn dag_rpc_payloads_reject_bad_types_with_governed_errors() {
    let payloads = [
        json!(null),
        json!([]),
        json!({}),
        json!("not an object"),
        json!({ "project_path": 42, "dag_revision": "x" }),
        json!({
            "project_path": "p",
            "dag_revision": -1,
            "max_parallel_slots": 0,
            "now_ms": 0,
            "specs": "not-an-array"
        }),
        json!({
            "project_path": "p",
            "dag_revision": u64::MAX,
            "max_parallel_slots": u64::MAX,
            "now_ms": i64::MIN,
            "specs": []
        }),
        json!({
            "project_path": "p",
            "dag_revision": 1,
            "max_parallel_slots": 1,
            "now_ms": 1,
            "specs": [{ "node_id": 1 }]
        }),
        json!({
            "project_path": "p",
            "dag_revision": 1,
            "max_parallel_slots": 1,
            "now_ms": 1,
            "specs": [{
                "node_id": "a",
                "title": "t",
                "prompt_spec": "p",
                "read_scopes": "not-a-list",
                "write_scopes": ["x"]
            }]
        }),
    ];
    let mut failures = Vec::new();
    for payload in payloads {
        let outcome = catch_unwind(AssertUnwindSafe(|| dag_rpc::compile_and_pump(&payload)));
        match outcome {
            Err(_) => failures.push(format!("panicked on {payload}")),
            Ok(Ok(value)) => failures.push(format!("accepted {payload} -> {value}")),
            Ok(Err(error)) => match error {
                ProjectError::Value(_) => {}
                other => failures.push(format!("wrong variant for {payload}: {other:?}")),
            },
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

fn running_node_json(node_id: &str, step_count: u32, touched: u32) -> Value {
    json!({
        "nodeId": node_id,
        "dagRevision": 1,
        "specFingerprint": "fp",
        "sourceDirectiveId": null,
        "title": "t",
        "promptSpec": "p",
        "dependsOn": [],
        "unmetDepsCount": 0,
        "waveIndex": 0,
        "criticalPathWeight": 0,
        "readScopes": [],
        "writeScopes": [],
        "allowRepoWideWrite": false,
        "allowBarrierDep": false,
        "acceptanceChecks": [],
        "resolvedDecisionNotes": [],
        "maxRetries": 1,
        "retryCount": 0,
        "state": {
            "status": "running",
            "worker_conv_id": "w",
            "attempt_id": "att",
            "isolation": { "isolation": "read_only" },
            "started_at_ms": 1,
            "lease_expires_at_ms": 1,
            "step_count": step_count,
            "last_tool_name": null,
            "touched_files_count": touched
        }
    })
}

#[test]
fn dag_rpc_accepts_a_well_formed_running_node() {
    // Control case for the two tests below: proves this payload shape really is
    // accepted, so their assertions are not vacuous.
    let payload = json!({
        "nodes": { "a": running_node_json("a", 3, 2) },
        "node_id": "a",
        "tool_name": "read_file",
        "touched_files_delta": 1,
        "now_ms": 10
    });
    let value = dag_rpc::step_heartbeat(&payload).expect("well formed heartbeat accepted");
    let state = &value["nodes"]["a"]["state"];
    assert_eq!(state["step_count"], json!(4), "step count did not advance");
    assert_eq!(
        state["touched_files_count"],
        json!(3),
        "counter not applied"
    );
    assert_eq!(state["last_tool_name"], json!("read_file"));
}

#[test]
fn dag_rpc_node_arrays_keeps_distinct_nodes_and_rejects_duplicate_ids() {
    // Distinct ids must all survive the round trip.
    let distinct = json!({
        "nodes": [running_node_json("a", 1, 0), running_node_json("b", 2, 0)],
        "node_id": "a",
        "tool_name": null,
        "touched_files_delta": 0,
        "now_ms": 1
    });
    let value = dag_rpc::step_heartbeat(&distinct).expect("distinct nodes accepted");
    let nodes = value["nodes"].as_object().expect("nodes object");
    assert_eq!(nodes.len(), 2, "a distinct node was dropped: {value}");

    // Two nodes sharing one id are ambiguous: the payload must be rejected
    // rather than silently keeping only the last one.
    let duplicate = json!({
        "nodes": [running_node_json("a", 5, 0), running_node_json("a", 7, 0)],
        "node_id": "a",
        "tool_name": null,
        "touched_files_delta": 0,
        "now_ms": 1
    });
    match dag_rpc::step_heartbeat(&duplicate) {
        Err(ProjectError::Value(msg)) => {
            assert!(!msg.is_empty(), "empty error message for duplicate node_id");
        }
        Err(other) => panic!("expected ProjectError::Value for duplicate node_id, got {other:?}"),
        Ok(value) => {
            let step_count = value["nodes"]["a"]["state"]["step_count"].as_u64();
            panic!(
                "duplicate node ids were silently collapsed (step_count {step_count:?}): {value}"
            );
        }
    }

    // An object key that disagrees with the node's own id is corruption, not a
    // rename: reject it instead of returning a map whose key lies.
    let mismatch = json!({
        "nodes": { "zzz": running_node_json("a", 1, 0) },
        "node_id": "a",
        "tool_name": null,
        "touched_files_delta": 0,
        "now_ms": 1
    });
    match dag_rpc::step_heartbeat(&mismatch) {
        Err(ProjectError::Value(msg)) => {
            assert!(
                !msg.is_empty(),
                "empty error message for key/node_id mismatch"
            );
        }
        Err(other) => panic!("expected ProjectError::Value for key mismatch, got {other:?}"),
        Ok(value) => panic!("key/node_id mismatch accepted: {value}"),
    }
}

#[test]
fn dag_rpc_rejects_out_of_range_step_counters() {
    // `touched_files_delta` arrives as u64 but the pump keeps a saturating u32
    // counter, so the RPC boundary must reject (or saturate) instead of wrapping
    // the delta modulo 2^32.
    for delta in [u32::MAX as u64 + 1, u32::MAX as u64 + 5, u64::MAX] {
        let payload = json!({
            "nodes": { "a": running_node_json("a", 0, 0) },
            "node_id": "a",
            "tool_name": null,
            "touched_files_delta": delta,
            "now_ms": 1
        });
        match dag_rpc::step_heartbeat(&payload) {
            Err(ProjectError::Value(msg)) => {
                assert!(
                    !msg.is_empty(),
                    "empty error message for out-of-range delta {delta}"
                );
            }
            Err(other) => panic!("unexpected error for delta {delta}: {other:?}"),
            Ok(value) => {
                let touched = value["nodes"]["a"]["state"]["touched_files_count"]
                    .as_u64()
                    .unwrap_or(0);
                assert_eq!(
                    touched,
                    u32::MAX as u64,
                    "delta {delta} wrapped to {touched} instead of saturating"
                );
            }
        }
    }

    // In-range deltas still accumulate exactly, up to the counter ceiling.
    let payload = json!({
        "nodes": { "a": running_node_json("a", 0, 4_000_000_000) },
        "node_id": "a",
        "tool_name": null,
        "touched_files_delta": 294_967_295,
        "now_ms": 1
    });
    let value = dag_rpc::step_heartbeat(&payload).expect("in-range delta accepted");
    assert_eq!(
        value["nodes"]["a"]["state"]["touched_files_count"],
        json!(u32::MAX),
        "in-range delta did not accumulate exactly"
    );
}
// ── identifiers, git stdout, ripgrep records, argv ───────────────────────────

#[test]
fn uuid_parser_rejects_non_hex_without_panicking() {
    // A UUID is 32 ASCII hex digits. This case is exactly 32 *bytes* long but
    // contains a two-byte scalar at an odd offset, so byte-slicing the filtered
    // text used to split mid-character and panic.
    let boundary_split = format!("abc\u{e9}{}", "f".repeat(27));
    assert_eq!(boundary_split.len(), 32, "fixture must be 32 bytes");

    let cases = vec![
        String::new(),
        "   ".to_string(),
        "\0".to_string(),
        "not-a-uuid".to_string(),
        "0".to_string(),
        boundary_split,
        format!("{{\u{65e5}{}}}", "0".repeat(30)),
        "ab\u{e9}cdef0123456789abcdef0123456789".to_string(),
        "\u{65e5}\u{672c}\u{8a9e}".to_string(),
        "urn:uuid:zzzzzzzz-0000-0000-0000-00000000000".to_string(),
        "f".repeat(64),
        // 32 characters, but not hex digits.
        "g".repeat(32),
        // Right alphabet, wrong length.
        "0".repeat(31),
        format!("{}\u{0301}", "0".repeat(31)),
    ];
    let mut failures = Vec::new();
    for input in cases {
        match catch_unwind(AssertUnwindSafe(|| parse_uuid_bytes(&input))) {
            Err(_) => failures.push(format!("panicked on {input:?}")),
            Ok(Ok(bytes)) => failures.push(format!("accepted non-UUID {input:?} -> {bytes:?}")),
            Ok(Err(ProjectError::Value(_))) => {}
            Ok(Err(other)) => failures.push(format!("wrong variant for {input:?}: {other:?}")),
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn uuid_parser_round_trips_canonical_forms() {
    for input in [
        "00000000-0000-0000-0000-000000000000",
        "{6ba7b811-9dad-11d1-80b4-00c04fd430c8}",
        "urn:uuid:6ba7b8119dad11d180b400c04fd430c8",
    ] {
        let bytes = parse_uuid_bytes(input).unwrap_or_else(|e| panic!("{input:?}: {e:?}"));
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex.len(), 32);
        let reparsed = parse_uuid_bytes(&hex).expect("canonical hex reparses");
        assert_eq!(bytes, reparsed, "canonical form did not round trip");
    }
}

#[test]
fn git_stdout_parsers_tolerate_truncation_and_invalid_utf8() {
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty", Vec::new()),
        ("nul_only", vec![0, 0, 0]),
        ("no_tab", b"100644 abc".to_vec()),
        ("tab_only", b"\t".to_vec()),
        ("truncated_header", b"100644 abc".to_vec()),
        (
            "invalid_utf8",
            vec![
                b'1', b'0', b'0', b'6', b'4', b'4', b' ', 0xff, 0xfe, b'\t', b'p', 0x80,
            ],
        ),
        (
            "huge_stage",
            format!("100644 abc {}\tp", u64::MAX).into_bytes(),
        ),
        ("negative_stage", b"100644 abc -1\tp".to_vec()),
        ("extra_fields", b"100644 abc 3 extra\tp".to_vec()),
    ];
    let mut failures = Vec::new();
    for (label, bytes) in cases {
        match catch_unwind(AssertUnwindSafe(|| parse_stages("p", &bytes))) {
            Err(_) => failures.push(format!("parse_stages panicked on {label}")),
            Ok(stages) => {
                for (stage, (mode, _sha)) in &stages {
                    if !matches!(stage, 1..=3) {
                        failures.push(format!("{label}: kept out-of-range stage {stage} ({mode})"));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");

    // A well-formed record must keep its stage, mode and sha.
    let parsed = parse_stages("p", b"100644 aaa 1\tp\x00100755 bbb 2\tp\x00");
    assert_eq!(
        parsed.get(&1),
        Some(&("100644".to_string(), "aaa".to_string()))
    );
    assert_eq!(
        parsed.get(&2),
        Some(&("100755".to_string(), "bbb".to_string()))
    );
    assert_eq!(parsed.len(), 2);
}

#[test]
fn record_line_parsers_never_panic_and_round_trip() {
    for input in [
        "",
        "\0",
        "0:",
        "12:",
        "12:a",
        "999999999999999999999999999:a",
        "path\0\u{65e5}\u{672c}:1:x",
        "\u{1}\u{2}\0",
        &"9".repeat(4096),
    ] {
        let (rec, disp) = catch_unwind(AssertUnwindSafe(|| {
            (parse_record_line(input), parse_display_match(input))
        }))
        .unwrap_or_else(|_| panic!("record line parsers panicked on {input:?}"));
        assert_eq!(
            rec, disp,
            "parse_record_line and parse_display_match diverged on {input:?}"
        );
        if let Some(ref payload) = rec.0 {
            assert!(
                payload.len() <= input.len(),
                "parsed payload exceeded input len on {input:?}"
            );
        }
    }
    // Accepted records re-parse to the same line number.
    let (path, line) = parse_record_line("12:payload");
    assert_eq!(line, Some(12));
    let (dpath, dline) = parse_display_match("12:payload");
    assert_eq!((path, line), (dpath, dline));
}

#[test]
fn argv_parsers_never_panic_and_reject_unknown_shapes() {
    let arrays: Vec<Vec<String>> = vec![
        vec![],
        vec![String::new()],
        vec!["\0".into()],
        vec!["-".into()],
        vec!["--".into()],
        vec!["--".into(), "--".into()],
        vec!["-r".into(), "--".into(), "-x".into()],
        vec!["\u{65e5}".into(), "-r".into()],
        vec!["-".repeat(4096)],
        vec!["--preserve=".into()],
        (0..64).map(|_| "-r".to_string()).collect(),
    ];
    for argv in &arrays {
        let (plan_sources, grep_out) = catch_unwind(AssertUnwindSafe(|| {
            let plan = parse_cp_argv(argv);
            let grep = parse_grep_for_rg("rg", "grep", argv, ".", &[]);
            (
                plan.map(|p| p.sources),
                grep.map(|g| (g.translated_patterns, g.resolved_operands)),
            )
        }))
        .unwrap_or_else(|_| panic!("argv parser panicked on {argv:?}"));
        if let Some(sources) = plan_sources {
            assert!(
                sources.len() <= argv.len(),
                "cp sources exceeded argv len for {argv:?}"
            );
        }
        if let Some((patterns, operands)) = grep_out {
            assert!(
                patterns.len() + operands.len() <= argv.len() + 1,
                "grep translation unexpectedly exploded for {argv:?}"
            );
        }
    }

    // A positional-only argv must stay a valid copy plan with both operands.
    let plan = parse_cp_argv(&["a".into(), "b".into()]).expect("plain copy parses");
    assert_eq!(plan.sources.len(), 1);
    assert_eq!(plan.sources[0].display, "a");
    assert_eq!(plan.dest, "b");
}

#[test]
fn ssh_output_parser_is_lossless_for_hostname_lines() {
    let (host, port, proxied) = parse_ssh_g_output(
        "hostname Target.Example\nport 2222\nproxycommand none\n",
        "fallback",
        None,
    );
    assert_eq!(host, "target.example");
    assert_eq!(port, 2222);
    assert!(!proxied);

    for stdout in [
        "",
        " ",
        "\u{1}\u{2}",
        "port\n",
        "port \u{65e5}",
        "hostname",
        &"hostname a\n".repeat(256),
    ] {
        let (host, port, _proxied) = catch_unwind(AssertUnwindSafe(|| {
            parse_ssh_g_output(stdout, "fallback", Some(22))
        }))
        .unwrap_or_else(|_| panic!("parse_ssh_g_output panicked on {stdout:?}"));
        assert!(
            !host.is_empty() && host == host.to_ascii_lowercase(),
            "unexpected host {host:?} for {stdout:?}"
        );
        assert_eq!(port, 22, "port should remain fallback 22 for {stdout:?}");
    }
}

#[test]
fn gitignore_dir_names_drop_wildcards_and_traversal() {
    let names = parse_gitignore_dir_names(
        "# comment\n/target/\n*.log\nnode_modules/\n../escape\n!keep\nname with space\n",
    );
    assert!(names.contains("target"));
    assert!(names.contains("node_modules"));
    for rejected in ["*.log", "..", "escape", "keep"] {
        assert!(
            !names.contains(rejected),
            "unexpected entry {rejected} in {names:?}"
        );
    }
    for text in ["", "\0", "\u{65e5}/", &"/".repeat(1024)] {
        let parsed = catch_unwind(AssertUnwindSafe(|| parse_gitignore_dir_names(text)))
            .unwrap_or_else(|_| panic!("parse_gitignore_dir_names panicked on {text:?}"));
        for name in &parsed {
            assert!(
                !name.is_empty() && !name.contains('/') && !name.contains('*') && name != "..",
                "invalid dir name {name:?} from {text:?}"
            );
        }
    }
}

#[test]
fn dag_payloads_survive_deeply_nested_json() {
    // Deeply nested but valid JSON must be either rejected or handled without
    // stack exhaustion in our own recursion.
    let mut nested = Value::Null;
    for _ in 0..96 {
        nested = json!([nested]);
    }
    let payload = json!({
        "project_path": "p",
        "dag_revision": 1,
        "max_parallel_slots": 1,
        "now_ms": 1,
        "specs": nested,
    });
    let result = catch_unwind(AssertUnwindSafe(|| dag_rpc::compile_and_pump(&payload)))
        .expect("deeply nested payload must not panic");
    match result {
        Err(ProjectError::Value(msg)) => {
            assert!(!msg.is_empty(), "empty error for deeply nested specs");
        }
        other => panic!("expected ProjectError::Value for deeply nested specs, got {other:?}"),
    }
}
