#![forbid(unsafe_code)]
//! Pure-Rust durable ledger validation and mutations (`lib/local_serve/_store.py`).

use serde_json::{json, Value};

fn validate_ledger(st: &Value) -> Result<&Vec<Value>, &'static str> {
    let Some(obj) = st.as_object() else {
        return Err("Managed deployment ledger has an invalid collection");
    };
    let Some(rows) = obj.get("instances").and_then(Value::as_array) else {
        return Err("Managed deployment ledger has an invalid collection");
    };
    for row in rows {
        let valid_id = row
            .as_object()
            .and_then(|r| r.get("id"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if !valid_id {
            return Err("Managed deployment ledger has an invalid identity record");
        }
    }
    Ok(rows)
}

pub fn list_instances(st: &Value) -> Value {
    let Some(rows) = st
        .as_object()
        .and_then(|o| o.get("instances"))
        .and_then(Value::as_array)
    else {
        return Value::Array(Vec::new());
    };
    Value::Array(rows.iter().filter(|r| r.is_object()).cloned().collect())
}

pub fn get_instance(st: &Value, instance_id: &str) -> Value {
    let Some(rows) = st
        .as_object()
        .and_then(|o| o.get("instances"))
        .and_then(Value::as_array)
    else {
        return Value::Null;
    };
    for row in rows {
        if row
            .as_object()
            .and_then(|r| r.get("id"))
            .and_then(Value::as_str)
            == Some(instance_id)
        {
            return row.clone();
        }
    }
    Value::Null
}

pub fn upsert_instance(st: &Value, record: &Value, now: f64) -> Value {
    if let Err(err) = validate_ledger(st) {
        return json!({"ok": false, "error": err});
    }
    let Some(rec_obj) = record.as_object() else {
        return json!({"ok": false, "error": "Managed deployment ledger has an invalid identity record"});
    };
    let mut rec = rec_obj.clone();
    rec.entry("created_at").or_insert_with(|| json!(now));
    rec.insert("updated_at".to_string(), json!(now));
    let target_id = rec.get("id").and_then(Value::as_str).map(ToOwned::to_owned);

    let mut new_st = st.clone();
    let rows = new_st
        .as_object_mut()
        .and_then(|o| o.get_mut("instances"))
        .and_then(Value::as_array_mut)
        .expect("validated ledger has instances array");

    let mut replaced = false;
    for row in rows.iter_mut() {
        if let Some(existing) = row.as_object() {
            if existing.get("id").and_then(Value::as_str) == target_id.as_deref() {
                if let Some(created) = existing.get("created_at") {
                    rec.insert("created_at".to_string(), created.clone());
                }
                *row = Value::Object(rec.clone());
                replaced = true;
                break;
            }
        }
    }
    let result = Value::Object(rec);
    if !replaced {
        rows.push(result.clone());
    }
    json!({"ok": true, "state": new_st, "result": result})
}

pub fn update_fields(st: &Value, instance_id: &str, fields: &Value, now: f64) -> Value {
    if let Err(err) = validate_ledger(st) {
        return json!({"ok": false, "error": err});
    }
    let mut new_st = st.clone();
    let rows = new_st
        .as_object_mut()
        .and_then(|o| o.get_mut("instances"))
        .and_then(Value::as_array_mut)
        .expect("validated ledger has instances array");

    let mut stored = Value::Null;
    for row in rows.iter_mut() {
        if row
            .as_object()
            .and_then(|r| r.get("id"))
            .and_then(Value::as_str)
            == Some(instance_id)
        {
            let old = row.as_object().expect("validated row is object");
            let created_at = old.get("created_at").cloned().unwrap_or_else(|| json!(now));
            let mut changed = old.clone();
            if let Some(patch) = fields.as_object() {
                for (k, v) in patch {
                    changed.insert(k.clone(), v.clone());
                }
            }
            changed.insert("created_at".to_string(), created_at);
            changed.insert("updated_at".to_string(), json!(now));
            let val = Value::Object(changed);
            *row = val.clone();
            stored = val;
            break;
        }
    }
    json!({"ok": true, "state": new_st, "result": stored})
}

pub fn remove_instance(st: &Value, instance_id: &str) -> Value {
    if let Err(err) = validate_ledger(st) {
        return json!({"ok": false, "error": err});
    }
    let mut new_st = st.clone();
    let rows = new_st
        .as_object_mut()
        .and_then(|o| o.get_mut("instances"))
        .and_then(Value::as_array_mut)
        .expect("validated ledger has instances array");

    let before = rows.len();
    rows.retain(|r| {
        r.as_object()
            .and_then(|o| o.get("id"))
            .and_then(Value::as_str)
            != Some(instance_id)
    });
    let removed = rows.len() < before;
    json!({"ok": true, "state": new_st, "result": removed})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_corruption_guards() {
        let empty = json!({"instances": []});
        let up = upsert_instance(&empty, &json!({"id": "ls_a", "status": "planned"}), 100.0);
        assert_eq!(up["ok"], true);
        assert_eq!(up["result"]["created_at"], 100.0);
        let st1 = up["state"].clone();

        let upd = update_fields(
            &st1,
            "ls_a",
            &json!({"status": "running", "pid": 42}),
            200.0,
        );
        assert_eq!(upd["ok"], true);
        assert_eq!(upd["result"]["created_at"], 100.0);
        assert_eq!(upd["result"]["updated_at"], 200.0);
        assert_eq!(upd["result"]["pid"], 42);
        let st2 = upd["state"].clone();

        let rm = remove_instance(&st2, "ls_a");
        assert_eq!(rm["ok"], true);
        assert_eq!(rm["result"], true);
        assert_eq!(list_instances(&rm["state"]).as_array().unwrap().len(), 0);

        for bad in [
            json!([]),
            json!({"instances": {}}),
            json!({"instances": [{}]}),
        ] {
            assert_eq!(upsert_instance(&bad, &json!({"id": "x"}), 1.0)["ok"], false);
            assert_eq!(update_fields(&bad, "x", &json!({}), 1.0)["ok"], false);
            assert_eq!(remove_instance(&bad, "x")["ok"], false);
        }
    }
}
