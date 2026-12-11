// Scratch read-only inspection binary (not part of any deliverable).
// usage: record_read <connection-file> <operation> <payload-json> [--page]
use serde_json::{json, Map, Value};
use std::path::Path;
use tofu_storage_client::{read_connection_file_for_owner, StorageV2Client};

fn rows_of(raw: &Value) -> Vec<Value> {
    match raw {
        Value::Array(items) => items.clone(),
        Value::Object(obj) => obj
            .get("records")
            .or_else(|| obj.get("items"))
            .or_else(|| obj.get("rows"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let conn = args.get(1).expect("connection file").clone();
    let op = args.get(2).expect("operation").clone();
    let payload_text = args.get(3).cloned().unwrap_or_else(|| "{}".into());
    let paged = args.iter().any(|a| a == "--page");
    let ids_file = args
        .iter()
        .position(|a| a == "--ids")
        .and_then(|i| args.get(i + 1))
        .cloned();
    let owner: u64 = 1;
    let cfg = match read_connection_file_for_owner(Path::new(&conn), Some(owner)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("config error: {e}");
            std::process::exit(2);
        }
    };
    let client = match StorageV2Client::new(cfg) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("client error: {}", e.diagnostic());
            std::process::exit(3);
        }
    };
    let base: Map<String, Value> = match serde_json::from_str::<Value>(&payload_text) {
        Ok(Value::Object(map)) => map,
        _ => {
            eprintln!("payload must be a JSON object");
            std::process::exit(5);
        }
    };
    if let Some(path) = ids_file {
        let text = std::fs::read_to_string(&path).expect("ids file");
        let mut out: Vec<Value> = Vec::new();
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let mut payload = base.clone();
            payload.insert("id".into(), json!(line));
            match client.query(&op, Some(&payload), None, None) {
                Ok(v) => out.push(v),
                Err(e) => {
                    eprintln!("query error for {line}: {}", e.diagnostic());
                    out.push(Value::Null);
                }
            }
        }
        println!("{}", serde_json::to_string(&out).unwrap());
        return;
    }
    if !paged {
        match client.query(&op, Some(&base), None, None) {
            Ok(v) => println!("{}", serde_json::to_string(&v).unwrap()),
            Err(e) => {
                eprintln!("query error: {}", e.diagnostic());
                std::process::exit(4);
            }
        }
        return;
    }
    let limit = base
        .get("limit")
        .and_then(Value::as_u64)
        .filter(|v| *v > 0)
        .unwrap_or(1000);
    let mut after = String::new();
    let mut all: Vec<Value> = Vec::new();
    loop {
        let mut payload = base.clone();
        payload.insert("limit".into(), json!(limit));
        if !after.is_empty() {
            payload.insert("after_key".into(), json!(after));
        }
        let raw = match client.query(&op, Some(&payload), None, None) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("query error: {}", e.diagnostic());
                std::process::exit(4);
            }
        };
        let items = rows_of(&raw);
        let n = items.len();
        let last_key = items
            .iter()
            .filter_map(|item| {
                item.get("key")
                    .or_else(|| item.get("record_key"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .next_back();
        all.extend(items);
        if n < limit as usize {
            break;
        }
        match last_key {
            Some(k) if k != after => after = k,
            _ => break,
        }
    }
    println!("{}", serde_json::to_string(&all).unwrap());
}
