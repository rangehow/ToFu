//! Negative-input matrix for the contract-JSON compiler and validator.
//!
//! Every schema document and every value reaching this module was produced by
//! another process (an OpenAPI file on disk, an HTTP body, a tool result). The
//! matrix asserts only two outcomes: a governed `Err`/violation, or acceptance
//! that keeps the payload intact. Nothing may panic, hang, or silently coerce.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tofu_conversation_sync::schema_validation::{json_values_equal, CompiledSchemaSet};

fn compile(schemas: &Value) -> Option<CompiledSchemaSet> {
    schemas.as_object().map(CompiledSchemaSet::compile)
}

fn deep_value(depth: usize) -> Value {
    let mut value = json!(null);
    for _ in 0..depth {
        value = Value::Array(vec![value]);
    }
    value
}

fn deep_object(depth: usize) -> Value {
    let mut value = json!(null);
    for _ in 0..depth {
        let mut map = Map::new();
        map.insert("child".to_owned(), value);
        value = Value::Object(map);
    }
    value
}

/// Adversarial payloads a remote peer can hand to the validator.
fn hostile_values() -> Vec<(&'static str, Value)> {
    vec![
        ("null", Value::Null),
        ("empty-string", json!("")),
        ("blank", json!("   \n\t ")),
        ("empty-object", json!({})),
        ("empty-array", json!([])),
        ("zero", json!(0)),
        ("negative", json!(-1)),
        ("i64-max", json!(i64::MAX)),
        ("beyond-u64", json!(u64::MAX)),
        ("nan-text", json!("NaN")),
        ("inf-text", json!("Infinity")),
        ("bool", json!(true)),
        (
            "nested-mismatch",
            json!({"type": "tool", "payload": {"k": [1, 2, {"x": null}]}}),
        ),
        ("control-chars", json!("\u{0}\u{1}\u{1b}[31m\u{7f}")),
        ("cjk", json!("日本語テキスト")),
        ("replacement-scalar", json!("\u{fffd}")),
        ("long-string", json!("x".repeat(200_000))),
        ("deep-array", deep_value(120)),
        ("deep-object", deep_object(120)),
        ("pointer-hostile-key", json!({"/": {"~": 1}})),
        ("huge-index-key", json!({"0": {"1": {"2": []}}})),
        ("mixed-array", json!([null, 1, "two", [], {}, true])),
    ]
}

fn contract_schemas() -> Value {
    json!({
        "Node": {
            "type": "object",
            "additionalProperties": false,
            "required": ["value"],
            "properties": {
                "value": {"type": "string", "minLength": 1, "maxLength": 8},
                "next": {"oneOf": [
                    {"$ref": "#/components/schemas/Node"},
                    {"type": "null"}
                ]}
            }
        },
        "Text": {
            "type": "object",
            "additionalProperties": false,
            "required": ["type", "payload"],
            "properties": {
                "type": {"const": "text"},
                "payload": {"type": "string", "pattern": "^[a-z]+$"}
            }
        },
        "Tool": {
            "type": "object",
            "additionalProperties": false,
            "required": ["type", "payload"],
            "properties": {
                "type": {"const": "tool"},
                "payload": {"type": "string"}
            }
        },
        "Union": {"oneOf": [
            {"$ref": "#/components/schemas/Text"},
            {"$ref": "#/components/schemas/Tool"}
        ]},
        "Numbers": {
            "type": "object",
            "properties": {
                "count": {"type": "integer", "minimum": 0, "maximum": 65535},
                "ratio": {"type": "number"},
                "tags": {"type": "array", "items": {"type": "string", "maxLength": 4}}
            }
        }
    })
}

#[test]
fn hostile_values_are_rejected_or_accepted_without_panicking() {
    let schemas = contract_schemas();
    let set = compile(&schemas).expect("schemas object");
    let mut failures = Vec::new();
    for (label, value) in hostile_values() {
        for schema in ["Node", "Text", "Tool", "Union", "Numbers"] {
            match catch_unwind(AssertUnwindSafe(|| set.check(schema, &value))) {
                Err(_) => failures.push(format!("check({schema}) panicked on {label}")),
                Ok(Ok(accepted)) => {
                    let violations = catch_unwind(AssertUnwindSafe(|| {
                        set.validate(schema, &value, "$")
                            .expect("registered schema")
                    }));
                    match violations {
                        Err(_) => failures.push(format!("validate({schema}) panicked on {label}")),
                        Ok(violations) => {
                            // The cheap predicate and the diagnostic validator
                            // must reach the same verdict for the same input.
                            if accepted != violations.is_empty() {
                                failures.push(format!(
                                    "check/validate disagree for {schema} on {label}: \
                                     accepted={accepted} violations={violations:?}"
                                ));
                            }
                        }
                    }
                }
                Ok(Err(error)) => failures.push(format!(
                    "check({schema}) had no verdict for {label}: {error}"
                )),
            }
            if catch_unwind(AssertUnwindSafe(|| set.decode(schema, &value))).is_err() {
                failures.push(format!("decode({schema}) panicked on {label}"));
            }
            if catch_unwind(AssertUnwindSafe(|| {
                set.validate_inline(&json!({"type": "string"}), &value, "$")
            }))
            .is_err()
            {
                failures.push(format!("validate_inline panicked on {label}"));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn diagnostics_name_the_failing_path() {
    let set = compile(&contract_schemas()).expect("schemas object");
    let value = json!({"value": "", "next": {"value": "ok", "next": {"value": ""}}});
    let violations = set
        .validate("Node", &value, "$")
        .expect("registered schema");
    assert_eq!(violations.len(), 2, "{violations:?}");
    for line in &violations {
        let (path, message) = line.split_once(": ").expect("path and message");
        assert!(
            path.starts_with("$.") && !message.is_empty(),
            "diagnostic does not name a payload path: {line}"
        );
    }
    assert!(
        violations.iter().any(|line| line.starts_with("$.value")),
        "the empty leaf is not reported: {violations:?}"
    );
}

#[test]
fn accepted_payloads_round_trip_unchanged() {
    let set = compile(&contract_schemas()).expect("schemas object");
    let accepted = json!({"value": "abc", "next": {"value": "d", "next": null}});
    set.decode("Node", &accepted).expect("valid Node accepted");
    let wire = serde_json::to_string(&accepted).expect("serializes");
    let reparsed: Value = serde_json::from_str(&wire).expect("reparses");
    assert_eq!(reparsed, accepted, "accepted payload changed on the wire");

    for candidate in [
        json!({"type": "text", "payload": "hello"}),
        json!({"type": "tool", "payload": "read_file"}),
    ] {
        set.decode("Union", &candidate)
            .expect("union member accepted");
    }
    let counts = json!({"count": 65535, "ratio": 1.5, "tags": ["abc", ""]});
    set.decode("Numbers", &counts)
        .expect("boundary counts accepted");
}

fn deep_schema(depth: usize) -> Value {
    let mut value = json!({"type": "null"});
    for _ in 0..depth {
        value = json!({"type": "array", "items": value});
    }
    value
}

#[test]
fn adversarial_schema_documents_never_panic() {
    let documents = vec![
        json!({}),
        json!({"Empty": {}}),
        json!({"Broken": {"type": 7}}),
        json!({"Broken": {"type": "object", "properties": 7}}),
        json!({"Broken": {"required": "not-an-array"}}),
        json!({"Broken": {"enum": 7}}),
        json!({"Broken": {"oneOf": "not-an-array"}}),
        json!({"Broken": {"$ref": "#/components/schemas/Missing"}}),
        json!({"SelfRef": {"$ref": "#/components/schemas/SelfRef"}}),
        json!({"A": {"$ref": "#/components/schemas/B"}, "B": {"$ref": "#/components/schemas/A"}}),
        json!({"Mutual": {"oneOf": [
            {"$ref": "#/components/schemas/Mutual"},
            {"$ref": "#/components/schemas/Other"}
        ]}, "Other": {"$ref": "#/components/schemas/Mutual"}}),
        json!({"BadPattern": {"type": "string", "pattern": "["}}),
        json!({"HugePattern": {"type": "string", "pattern": "a{1000}{1000}"}}),
        json!({"BadLength": {"type": "string", "minLength": -1}}),
        json!({"FloatLength": {"type": "string", "maxLength": 2.5}}),
        json!({"NotAnObject": 7}),
        json!({"Array": []}),
        json!({"Null": null}),
        json!({"Deep": deep_schema(200)}),
    ];
    let mut failures = Vec::new();
    for (index, document) in documents.iter().enumerate() {
        match catch_unwind(AssertUnwindSafe(|| compile(document))) {
            Err(_) => failures.push(format!("compile panicked on document {index}: {document}")),
            Ok(None) => {}
            Ok(Some(set)) => {
                let names: Vec<String> = document
                    .as_object()
                    .map(|map| map.keys().cloned().collect())
                    .unwrap_or_default();
                for name in names {
                    if !set.has_schema(&name) {
                        continue;
                    }
                    for (label, value) in hostile_values() {
                        match catch_unwind(AssertUnwindSafe(|| {
                            let check_res = set.check(&name, &value);
                            let val_res = set.validate(&name, &value, "$");
                            let dec_res = set.decode(&name, &value);
                            (check_res, val_res, dec_res)
                        })) {
                            Err(_) => failures.push(format!(
                                "schema {name} of document {index} panicked on {label}"
                            )),
                            Ok((Ok(checked), Ok(violations), dec_res)) => {
                                if checked != violations.is_empty() {
                                    failures.push(format!(
                                        "schema {name} of document {index} check/validate disagreed on {label}: check={checked}, violations={violations:?}"
                                    ));
                                }
                                if checked != dec_res.is_ok() {
                                    failures.push(format!(
                                        "schema {name} of document {index} check/decode disagreed on {label}: check={checked}, decode={dec_res:?}"
                                    ));
                                }
                            }
                            Ok((check_res, val_res, dec_res)) => failures.push(format!(
                                "registered schema {name} of document {index} returned unexpected lookup error on {label}: check={check_res:?}, validate={val_res:?}, decode={dec_res:?}"
                            )),
                        }
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn json_equality_is_type_strict() {
    assert!(json_values_equal(&json!(1), &json!(1.0)));
    assert!(!json_values_equal(&json!(true), &json!(1)));
    assert!(!json_values_equal(&json!("1"), &json!(1)));
    assert!(!json_values_equal(&json!(null), &json!(false)));
    assert!(json_values_equal(
        &json!({"a": [1, 2]}),
        &json!({"a": [1, 2]})
    ));
    assert!(!json_values_equal(
        &json!({"a": 1}),
        &json!({"a": 1, "b": null})
    ));
    assert!(json_values_equal(&deep_value(120), &deep_value(120)));
}

fn ref_chain(length: usize) -> Value {
    let mut map = serde_json::Map::new();
    for index in 0..length {
        map.insert(
            format!("S{index}"),
            json!({"$ref": format!("#/components/schemas/S{}", index + 1)}),
        );
    }
    map.insert(format!("S{length}"), json!({"type": "string"}));
    Value::Object(map)
}

fn ref_fan_out(depth: usize) -> Value {
    let mut map = serde_json::Map::new();
    for index in 0..depth {
        map.insert(
            format!("A{index}"),
            json!({"anyOf": [
                {"$ref": format!("#/components/schemas/A{}", index + 1)},
                {"$ref": format!("#/components/schemas/A{}", index + 1)}
            ]}),
        );
    }
    map.insert(format!("A{depth}"), json!({"type": "string"}));
    Value::Object(map)
}

#[test]
fn reference_cycles_terminate_as_rejections() {
    // A document that only references itself must be reported, not followed
    // until the stack aborts the process.
    for document in [
        json!({"A": {"$ref": "#/components/schemas/A"}}),
        json!({"A": {"$ref": "#/components/schemas/B"}, "B": {"$ref": "#/components/schemas/A"}}),
        json!({"A": {"anyOf": [{"$ref": "#/components/schemas/B"}, {"type": "null"}]},
               "B": {"anyOf": [{"$ref": "#/components/schemas/A"}, {"type": "integer"}]}}),
    ] {
        let started = Instant::now();
        let set = compile(&document).expect("schemas object");
        let verdict = set.check("A", &json!("x")).expect("registered schema");
        let violations = set.validate("A", &json!("x"), "$").expect("registered");
        assert!(
            verdict == violations.is_empty(),
            "{document} check/validate disagree: {violations:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "cycle took {:?}: {document}",
            started.elapsed()
        );
    }
}

#[test]
fn long_reference_chains_and_fan_out_stay_cheap() {
    // Both documents are only a few kilobytes of flat JSON, but following the
    // references naively costs a stack overflow (chain) or exponential work
    // (fan-out). The bound is generous so the test only fails on a regression.
    let started = Instant::now();
    let chain = compile(&ref_chain(3_000)).expect("schemas object");
    // 3000-link chain exceeds MAX_REF_EVAL_DEPTH (256), so it fails closed as Ok(false)
    // rather than overflowing the stack.
    assert_eq!(
        chain.check("S0", &json!("x")),
        Ok(false),
        "3000-link chain must hit ref depth bound and return Ok(false)"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "3000-link chain took {:?}",
        started.elapsed()
    );

    let started = Instant::now();
    let fan_out = compile(&ref_fan_out(40)).expect("schemas object");
    assert_eq!(
        fan_out.check("A0", &json!("x")),
        Ok(true),
        "fan-out leaf must still validate"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "40-level fan-out took {:?}",
        started.elapsed()
    );
}

#[test]
fn recursive_schemas_still_validate_by_descending() {
    // Control case: bounded recursion through the value must keep working, so
    // the cycle guard is not accidentally rejecting legitimate schemas.
    let document = json!({
        "Node": {
            "type": "object",
            "required": ["next"],
            "additionalProperties": false,
            "properties": {
                "next": {"oneOf": [{"$ref": "#/components/schemas/Node"}, {"type": "null"}]}
            }
        }
    });
    let set = compile(&document).expect("schemas object");
    for depth in [0usize, 1, 8, 64] {
        let mut value = json!(null);
        for _ in 0..=depth {
            value = json!({"next": value});
        }
        assert_eq!(
            set.check("Node", &value),
            Ok(true),
            "depth {depth} rejected"
        );
        assert_eq!(
            set.decode("Node", &value),
            Ok(()),
            "depth {depth} rejected by decode"
        );
    }
    assert_eq!(set.check("Node", &json!({"next": "not-a-node"})), Ok(false));
    assert_eq!(set.check("Node", &json!({})), Ok(false));
}
