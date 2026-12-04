//! The SQL authority rejects writes based on a title superseded by a manual rename.

use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tofu_sql_authority::backend::{Backend, Config};
use tofu_sql_authority::ops::registry;

#[test]
fn conversation_metadata_title_guard_preserves_an_intervening_rename() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(directory.path().to_path_buf())).unwrap();
    let deadline = || Instant::now() + Duration::from_secs(10);
    let command = |operation: &str, id: &str, value: Value| {
        use sha2::{Digest, Sha256};
        let digest = hex::encode(Sha256::digest(value.to_string()));
        let spec = &registry()[operation];
        let payload = value.as_object().unwrap();
        backend
            .command(
                operation,
                &digest,
                Some(id),
                &|session| {
                    let result = (spec.handler)(session, payload)?;
                    match spec.after {
                        Some(after) => after(session, operation, payload, result),
                        None => Ok(result),
                    }
                },
                deadline(),
                spec.receipt_required,
                spec.transaction_timeout_s,
            )
            .unwrap()
    };
    let conversation = "title-guard";
    let owner = 11;
    command(
        "conversation.create",
        "title-guard-create",
        json!({
            "conv_id":conversation,"user_id":owner,"title":"Initial","updated_at":5,
        }),
    );
    let rename = |id, updates| {
        command(
            "conversation.metadata.update",
            id,
            json!({
                "conv_id":conversation,"user_id":owner,"updates":updates,
            }),
        )
    };
    let by_owner = json!({"conv_id":conversation, "user_id":owner});
    let read = || {
        backend
            .query(
                |session| (registry()["conversation.get"].handler)(session, by_owner.as_object().unwrap()),
                deadline(),
            )
            .unwrap()["metadata"]
            .clone()
    };

    let applied = rename("first-title", json!({"title":"First result","expected_title":"Initial"}));
    assert_eq!(applied["applied"], true);
    let manual = rename("manual-title", json!({"title":"Manual name"}));
    assert_eq!(manual["applied"], true);
    let before = read();
    assert_eq!(before["title"], "Manual name");
    let stale = || {
        rename(
            "stale-title",
            json!({
                "title":"Stale result", "expected_title":"First result", "updated_at":6,
            }),
        )
    };
    let conflict = json!({"applied":false,"missing":false,"conflict":true,"rev":before["rev"]});
    assert_eq!(stale(), conflict);
    assert_eq!(stale(), conflict);
    assert_eq!(read(), before);
    backend.close();
}
