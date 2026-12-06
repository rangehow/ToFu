//! Verify the public log digest against stored incident evidence and baseline state.
use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};

const DIGEST: &str = "/api/v4/logs/digest";
const VIEWER_TOKEN: &str = "tofu_live_log_digest_fixture_viewer";
const ADMIN_TOKEN: &str = "tofu_live_log_digest_fixture_admin";

#[test]
fn sqlite_digest_falls_back_without_replacing_the_last_aggregate_baseline() {
    let root = scratch("sqlite-log-digest");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    for (id, token, scope) in [
        ("digest-viewer", VIEWER_TOKEN, "chat"),
        ("digest-admin", ADMIN_TOKEN, "admin"),
    ] {
        sidecar.seed(
            "credential.create",
            json!({
                "credential_id":id,"owner_user_id":1,"tenant_id":"",
                "name":id,"prefix":"tofu_live_","secret_hash":format!("{:x}",Sha256::digest(token)),
                "scopes":[scope],"rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":1.0,
            }),
            id,
        );
    }
    let journal = write_incidents(&root);
    let baseline = root.join("data/config/log_digest_baseline.json");
    std::fs::create_dir_all(baseline.parent().unwrap()).unwrap();
    let previous = br#"{"timestamp_ms":1,"rows":{"last-confirmed":{"count":9}}}"#;
    std::fs::write(&baseline, previous).unwrap();
    let server = start_server_at_connection(
        root,
        json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1}),
        |_, command| {
            command.env("TOFU_AUTH_MODE", "multi-user");
        },
    );
    let read = |token| {
        json_response(
            &request_with_token(server.address, "GET", DIGEST, Some(token)),
            200,
        )["data"]
            .clone()
    };

    let viewer = read(VIEWER_TOKEN);
    assert_eq!(viewer["unavailable"], true);
    assert_eq!(viewer["fallback"], "incident_journal");
    assert_eq!(viewer["summary"]["occurrences"], 3);
    assert_eq!(viewer["recurring_top"][0]["fingerprint"], "owned-outage");
    assert_eq!(viewer["recurring_top"].as_array().unwrap().len(), 1);
    assert!(!viewer.to_string().contains("foreign-outage"));
    for field in ["inventory", "maintenance", "evidence_paths", "policy"] {
        assert!(viewer["diagnostics"].get(field).is_none(), "{field}");
    }

    let admin = read(ADMIN_TOKEN);
    assert_eq!(admin["summary"]["occurrences"], 10);
    assert_eq!(admin["recurring_top"].as_array().unwrap().len(), 2);
    assert!(admin["diagnostics"]["inventory"].is_object());
    let head = request_with_token(server.address, "HEAD", DIGEST, Some(VIEWER_TOKEN));
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    assert_eq!(head.split_once("\r\n\r\n").unwrap().1, "");

    let legacy_sample = incident("Storage request 101 failed", "1", 2, false);
    let mut legacy_template = incident("", "1", 3, false);
    legacy_template["template"] = json!("Storage request 102 failed");
    std::fs::write(&journal, format!("{legacy_sample}\n{legacy_template}\n")).unwrap();
    let recovered = read(VIEWER_TOKEN);
    let rows = recovered["recurring_top"].as_array().unwrap();
    assert_eq!(recovered["fallback"], "incident_journal");
    assert_eq!(recovered["summary"]["occurrences"], 5);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["count"], 5);
    let (fingerprint, template) = tofu_server_platform::logging_pkg::fingerprint_text(
        "ERROR",
        "fixture.storage",
        "Storage request 101 failed",
        None,
    );
    assert_eq!(rows[0]["fingerprint"], fingerprint);
    assert_eq!(rows[0]["template"], template);

    std::fs::write(&journal, incident("", "1", 1, false).to_string()).unwrap();
    let unavailable = read(VIEWER_TOKEN);
    assert_eq!(unavailable["unavailable"], true);
    assert_eq!(unavailable["fallback"], "unavailable");
    assert_eq!(unavailable["recurring_top"], json!([]));
    assert_eq!(std::fs::read(&baseline).unwrap(), previous);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db through TOFUDB_CERTIFICATION_BIN"]
fn tofudb_digest_keeps_the_healthy_native_aggregate_path() {
    let root = scratch("tofudb-log-digest");
    write_incidents(&root);
    let authority = start_native_authority_for_owner(&root, 1, false);
    let (connection, _) = super::swarm_dispatch::connect(&root, &authority);
    let server = start_server_at_connection(root, connection, |_, _| {});
    let digest = json_response(&get(server.address, DIGEST), 200);
    assert!(digest["data"].get("fallback").is_none());
    assert!(digest["data"].get("unavailable").is_none());
    assert_eq!(digest["data"]["total_rows"], 0);
    assert_eq!(digest["data"]["recurring_top"], json!([]));
}

fn write_incidents(root: &Path) -> PathBuf {
    let logs = root.join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    let path = logs.join("incident.jsonl");
    let ours = incident("owned-outage", "1", 3, true);
    let theirs = incident("foreign-outage", "2", 7, true);
    std::fs::write(&path, format!("{ours}\n{theirs}\n")).unwrap();
    path
}

fn incident(id: &str, user: &str, count: i64, fingerprinted: bool) -> Value {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let mut incident = json!({
        "timestamp":timestamp,"level":"ERROR","logger":"fixture.storage","sample":id,
        "user_id":user,"occurrence_delta":count,
    });
    if fingerprinted {
        incident["fingerprint"] = json!(id);
    }
    incident
}
