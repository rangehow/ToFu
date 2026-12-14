use super::*;

fn table(name: &str, columns: Vec<Value>, primary_key: &str, indexes: Vec<Value>) -> Value {
    json!({
        "name": name,
        "columns": columns,
        "primary_key": [primary_key],
        "indexes": indexes,
    })
}

fn column(name: &str, column_type: &str) -> Value {
    json!({"name": name, "type": column_type})
}

fn operation(name: &str, action: &str, table: &str) -> Value {
    json!({"name": name, "action": action, "table": table})
}

fn manifest(tables: Vec<Value>, operations: Vec<Value>) -> Value {
    json!({
        "namespace": "alpha.beta",
        "version": 1,
        "tables": tables,
        "operations": operations,
    })
}

fn base_manifest() -> Value {
    manifest(
        vec![table(
            "items",
            vec![column("id", "string"), column("note", "string")],
            "id",
            vec![json!({"name": "by_note", "columns": ["note"]})],
        )],
        vec![operation("fetch", "get", "items")],
    )
}

#[test]
fn validation_normalizes_defaults_and_truthiness() {
    let normalized = validate_manifest(&base_manifest()).unwrap();
    assert_eq!(normalized["namespace"], "alpha.beta");
    assert_eq!(normalized["version"], 1);
    let first_table = &normalized["tables"][0];
    assert_eq!(first_table["columns"][0]["required"], false);
    assert_eq!(first_table["indexes"][0]["unique"], false);
    let operation = &normalized["operations"][0];
    assert_eq!(operation["kind"], "query");
    assert_eq!(operation["limit_max"], 100);
    assert!(operation.get("legacy_table").is_none());

    let coerced_table = table(
        "items",
        vec![json!({"name": "id", "type": "string", "required": "yes"})],
        "id",
        vec![json!({"name": "by_id", "columns": ["id"], "unique": 1})],
    );
    let coerced = validate_manifest(&json!({
        "namespace": "alpha.beta",
        "version": 2,
        "tables": [(coerced_table)],
        "operations": [
            {"name": "store", "action": "put", "table": "items", "kind": 0,
             "limit_max": true},
        ],
    }))
    .unwrap();
    assert_eq!(coerced["tables"][0]["columns"][0]["required"], true);
    assert_eq!(coerced["tables"][0]["indexes"][0]["unique"], true);
    assert_eq!(coerced["operations"][0]["kind"], "command");
    assert_eq!(coerced["operations"][0]["limit_max"], Value::Bool(true));
}

#[test]
fn validation_rejects_every_legacy_failure_shape() {
    let rejected = vec![
        Value::Null,
        json!("manifest"),
        json!({"version": 1, "tables": [1], "operations": [1]}),
        manifest(vec![], vec![operation("fetch", "get", "items")]),
        manifest(
            vec![table("items", vec![column("id", "string")], "id", vec![])],
            vec![],
        ),
    ];
    for value in rejected {
        assert!(is_incompatible(&validate_manifest(&value).unwrap_err()));
    }
    let mut bad_namespace = base_manifest();
    for namespace in ["AB", "a", "ab", "1abc", "-abc", "a b", &"a".repeat(129)] {
        bad_namespace["namespace"] = Value::from(namespace);
        assert!(validate_manifest(&bad_namespace).is_err(), "{namespace}");
    }
    for namespace in ["abc", &"a".repeat(128), "a.b-c_d"] {
        bad_namespace["namespace"] = Value::from(namespace);
        assert!(validate_manifest(&bad_namespace).is_ok(), "{namespace}");
    }
    let mut bad_version = base_manifest();
    for version in [json!(0), json!(-1), json!(1.0), json!(true), json!("1")] {
        bad_version["version"] = version;
        assert!(validate_manifest(&bad_version).is_err());
    }
    let mut bad_limit = base_manifest();
    for limit in [json!(0), json!(1001), json!(1.5), json!(false), json!("5")] {
        bad_limit["operations"][0]["limit_max"] = limit;
        assert!(validate_manifest(&bad_limit).is_err());
    }
    bad_limit["operations"][0]["limit_max"] = json!(1000);
    assert!(validate_manifest(&bad_limit).is_ok());
    let mut kind_mismatch = base_manifest();
    kind_mismatch["operations"][0]["kind"] = json!("command");
    assert!(validate_manifest(&kind_mismatch).is_err());
    let mut bad_table_ref = base_manifest();
    bad_table_ref["operations"][0]["table"] = json!("unknown");
    assert!(validate_manifest(&bad_table_ref).is_err());
    let mut bad_column_type = base_manifest();
    bad_column_type["tables"][0]["columns"][0]["type"] = json!("text");
    assert!(validate_manifest(&bad_column_type).is_err());
    let mut bad_primary_key = base_manifest();
    bad_primary_key["tables"][0]["primary_key"] = json!(["note"]);
    // 'note' is a declared column, so this is accepted…
    assert!(validate_manifest(&bad_primary_key).is_ok());
    bad_primary_key["tables"][0]["primary_key"] = json!(["missing"]);
    assert!(validate_manifest(&bad_primary_key).is_err());
    bad_primary_key["tables"][0]["primary_key"] = json!([]);
    assert!(validate_manifest(&bad_primary_key).is_err());
    let mut bad_index = base_manifest();
    bad_index["tables"][0]["indexes"] = json!([{"name": "bad", "columns": ["missing"]}]);
    assert!(validate_manifest(&bad_index).is_err());
    bad_index["tables"][0]["indexes"] = json!("x");
    assert!(validate_manifest(&bad_index).is_err());
    bad_index["tables"][0]["indexes"] = json!(0);
    assert!(validate_manifest(&bad_index).is_ok());
    let mut legacy_scan = base_manifest();
    legacy_scan["operations"] = json!([{
        "name": "scan", "action": "legacy_scan", "table": "items",
        "legacy_table": "legacy_items", "legacy_columns": ["id", "note"],
    }]);
    let normalized = validate_manifest(&legacy_scan).unwrap();
    assert_eq!(normalized["operations"][0]["legacy_order_by"], json!([]));
    legacy_scan["operations"][0]["legacy_order_by"] = json!(["id"]);
    assert!(validate_manifest(&legacy_scan).is_ok());
    legacy_scan["operations"][0]["legacy_order_by"] = json!(["missing"]);
    assert!(validate_manifest(&legacy_scan).is_err());
    legacy_scan["operations"][0]["legacy_columns"] = json!(["id", "id"]);
    assert!(validate_manifest(&legacy_scan).is_err());
}

#[test]
fn python_value_equality_coerces_bool_and_float_like_python() {
    assert!(python_value_eq(&json!(true), &json!(1)));
    assert!(python_value_eq(&json!(1), &json!(1.0)));
    assert!(python_value_eq(&json!(false), &json!(0)));
    assert!(!python_value_eq(&json!(true), &json!(2)));
    assert!(python_value_eq(
        &json!({"a": [1, {"b": true}]}),
        &json!({"a": [1.0, {"b": 1}]}),
    ));
    assert!(!python_value_eq(&json!({"a": 1}), &json!({"a": 1, "b": 2})));
}

#[test]
fn append_only_walk_accepts_growth_and_rejects_redefinition() {
    let previous = validate_manifest(&base_manifest()).unwrap();
    let build = |version: u64, tables: Vec<Value>, operations: Vec<Value>| {
        json!({
            "namespace": "alpha.beta",
            "version": version,
            "tables": tables,
            "operations": operations,
        })
    };
    let base_items_table = || {
        table(
            "items",
            vec![column("id", "string"), column("note", "string")],
            "id",
            vec![json!({"name": "by_note", "columns": ["note"]})],
        )
    };
    // Growth: new optional column, new non-unique index, new table, new op.
    let upgraded = validate_manifest(&build(
        2,
        vec![
            table(
                "items",
                vec![
                    column("id", "string"),
                    column("note", "string"),
                    column("extra", "json"),
                ],
                "id",
                vec![
                    json!({"name": "by_note", "columns": ["note"]}),
                    json!({"name": "by_extra", "columns": ["extra"]}),
                ],
            ),
            table("logs", vec![column("id", "string")], "id", vec![]),
        ],
        vec![
            operation("fetch", "get", "items"),
            operation("listing", "list", "items"),
        ],
    ))
    .unwrap();
    assert!(append_only_compatible(&previous, &upgraded));

    let reject = |mutated: Value| {
        let upgraded = validate_manifest(&mutated).unwrap();
        assert!(!append_only_compatible(&previous, &upgraded));
    };
    // Drop a column from the existing prefix.
    reject(build(
        2,
        vec![table("items", vec![column("id", "string")], "id", vec![])],
        vec![operation("fetch", "get", "items")],
    ));
    // Change the primary key.
    reject(build(
        2,
        vec![table(
            "items",
            vec![column("id", "string"), column("note", "string")],
            "note",
            vec![json!({"name": "by_note", "columns": ["note"]})],
        )],
        vec![operation("fetch", "get", "items")],
    ));
    // Require a new column.
    reject(build(
        2,
        vec![table(
            "items",
            vec![
                column("id", "string"),
                column("note", "string"),
                json!({"name": "extra", "type": "string", "required": true}),
            ],
            "id",
            vec![json!({"name": "by_note", "columns": ["note"]})],
        )],
        vec![operation("fetch", "get", "items")],
    ));
    // Add a unique index.
    reject(build(
        2,
        vec![table(
            "items",
            vec![column("id", "string"), column("note", "string")],
            "id",
            vec![
                json!({"name": "by_note", "columns": ["note"]}),
                json!({"name": "by_id", "columns": ["id"], "unique": true}),
            ],
        )],
        vec![operation("fetch", "get", "items")],
    ));
    // Change an operation.
    reject(build(
        2,
        vec![base_items_table()],
        vec![json!({"name": "fetch", "action": "get", "table": "items",
                    "limit_max": 50})],
    ));
    // Drop an operation against a two-op base.
    let two_op_previous = validate_manifest(&build(
        1,
        vec![table("items", vec![column("id", "string")], "id", vec![])],
        vec![
            operation("fetch", "get", "items"),
            operation("store", "put", "items"),
        ],
    ))
    .unwrap();
    let dropped = validate_manifest(&build(
        2,
        vec![table("items", vec![column("id", "string")], "id", vec![])],
        vec![operation("fetch", "get", "items")],
    ))
    .unwrap();
    assert!(!append_only_compatible(&two_op_previous, &dropped));
    // The limit_max bool/int quirk stays equal under Python coercion.
    let bool_previous = validate_manifest(&build(
        1,
        vec![table("items", vec![column("id", "string")], "id", vec![])],
        vec![json!({"name": "store", "action": "put", "table": "items",
                    "limit_max": true})],
    ))
    .unwrap();
    let int_upgraded = validate_manifest(&build(
        2,
        vec![table("items", vec![column("id", "string")], "id", vec![])],
        vec![json!({"name": "store", "action": "put", "table": "items",
                    "limit_max": 1})],
    ))
    .unwrap();
    assert!(append_only_compatible(&bool_previous, &int_upgraded));
}
