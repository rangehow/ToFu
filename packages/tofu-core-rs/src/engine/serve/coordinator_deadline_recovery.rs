//! Adopt retained scheduler rows before the resident starts claiming deadline work.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;
use tofu_contracts::coordinator_deadline::{self as deadline, Recovery};
use tofu_core_utils::server_config::{default_conversation_model, read_saved};
use tofu_storage_client::StorageV2Client;

fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

pub(super) fn recover(client: &StorageV2Client, owner: u64, data_root: &Path) {
    let query = json!({"user_id":owner, "enabled_only":true, "limit":0});
    let tasks = match client.query("scheduler.task.list", query.as_object(), None, None) {
        Ok(Value::Array(tasks)) => tasks,
        Ok(_) => {
            eprintln!("Coordinator deadline recovery: scheduler returned an invalid task list");
            return;
        }
        Err(error) => {
            eprintln!("Coordinator deadline recovery: could not list owned schedules: {error}");
            return;
        }
    };
    let default_model = default_conversation_model(&read_saved(&data_root.join("config")));
    let mut retained: Vec<_> = tasks
        .iter()
        .filter_map(|row| {
            let (_, at) = deadline::retained_schedule(row, owner, digest)?;
            Some((at, row["id"].as_str()?, row))
        })
        .collect();
    retained.sort_unstable_by_key(|(at, id, _)| (*at, *id));
    for (_, id, row) in retained {
        let request = Recovery {
            user_id: owner,
            task_id: id.into(),
            default_model: default_model.clone(),
        };
        let payload = json!({
            "user_id":owner, "namespace":tofu_contracts::coordinator_board::namespace(),
            "key":id, (deadline::RECOVERY):request,
        });
        let identity = digest(&json!([row, payload]).to_string());
        let command = format!("recover-coordinator-deadline:{identity}");
        if let Err(error) = client.command("record.put", payload.as_object(), Some(&command), None)
        {
            eprintln!("Coordinator deadline recovery: could not recover {id}: {error}");
        }
    }
}
