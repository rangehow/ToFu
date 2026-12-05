//! The private operator pipe maintains source identity across a killed process.
mod common;

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tofu_db::authority::AuthorityDatabase;

struct Session {
    process: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    target: String,
    request_id: u64,
}

impl Session {
    fn open(path: &Path, tenant: &str, owner: &str) -> Self {
        let mut process = Command::new(common::native_binary())
            .args(["migration-session", "--data-dir"])
            .arg(path)
            .args(["--tenant-id", tenant, "--owner-id", owner, "--execute"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = process.stdin.take().unwrap();
        let output = BufReader::new(process.stdout.take().unwrap());
        let mut session = Self {
            process,
            input,
            output,
            target: String::new(),
            request_id: 0,
        };
        let ready = session.read();
        assert_eq!(ready["format"], "tofu-db.offline-migration.v1");
        assert_eq!(ready["tenant_id"].as_u64(), Some(tenant.parse().unwrap()));
        assert_eq!(ready["owner_id"].as_u64(), Some(owner.parse().unwrap()));
        session.target = ready["authority_uuid"].as_str().unwrap().into();
        session
    }

    fn read(&mut self) -> Value {
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn call(&mut self, operation: &str, payload: Value) -> Value {
        self.request_id += 1;
        let deadline = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis()
            + 60_000;
        let request = json!({
            "request_id": self.request_id, "target_authority_uuid": self.target,
            "operation": operation, "payload": payload, "deadline_unix_ms": deadline,
            "command_id": format!("import-fixture-{}", self.request_id),
        });
        writeln!(self.input, "{request}").unwrap();
        self.input.flush().unwrap();
        let response = self.read();
        assert_eq!(response["request_id"], self.request_id);
        response
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Interrupt between committed receipts and any graceful process teardown.
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn source() -> Value {
    json!({
        "sourceAuthorityUuid": "21e577d9-5235-46fe-8b13-233cec47e570",
        "sourceSchemaVersion": 73,
        "sourceSha256": "2".repeat(64),
        "sourceBytes": 4096,
        "planId": "tofu-db.offline-import.v29",
        "planSha256": "a".repeat(64),
    })
}

#[test]
fn source_binding_recovers_after_kill_and_fences_other_owners_and_staged_uploads() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("authority");
    std::fs::create_dir(&path).unwrap();
    drop(AuthorityDatabase::initialize(&path).unwrap());
    let mut first = Session::open(&path, "7", "11");
    let target = first.target.clone();
    first.target = "eea91255-b0cc-485c-95f3-3f7d4fe7c445".into();
    assert_eq!(
        first.call("migration.source.bind", source())["message"],
        "migration target authority identity differs"
    );
    first.target.clone_from(&target);
    let mut malformed = source();
    malformed["sourceSha256"] = json!("A".repeat(64));
    assert_eq!(
        first.call("migration.source.bind", malformed)["error_code"],
        "database_protocol_error"
    );
    let mut unsupported = source();
    unsupported["planId"] = json!("tofu-db.offline-import.v999");
    assert_eq!(
        first.call("migration.source.bind", unsupported)["message"],
        "unknown SQLite migration plan identity"
    );
    let saved = first.call("migration.source.bind", source());
    assert_eq!(saved["ok"], true, "{saved}");
    assert_eq!(saved["value"]["inserted"], true);
    let binding = saved["value"]["binding"].clone();
    assert_eq!(
        binding,
        json!({"source": source(), "targetAuthorityUuid": target})
    );
    drop(first);

    let mut resumed = Session::open(&path, "7", "12");
    let restore_op = "migration.record.restore";
    let restore = json!({
        "namespace": "prefs", "key": "owner-12", "value_json": "{}", "version": 1,
        "updated_at_ms": 1,
    });
    let blocked = "confirm the durable SQLite migration source binding first";
    assert_eq!(
        resumed.call(restore_op, restore.clone())["message"],
        blocked
    );
    assert_eq!(
        resumed.call("migration.turn.transfer.begin", json!({}))["message"],
        blocked
    );
    for (field, alternative) in [
        ("sourceSha256", json!("3".repeat(64))),
        ("sourceBytes", json!(8192)),
        (
            "sourceAuthorityUuid",
            json!("e24d7d63-9a23-4a44-a0c9-c0d9f5768ece"),
        ),
        ("sourceSchemaVersion", json!(74)),
        ("planSha256", json!("b".repeat(64))),
    ] {
        let mut different = source();
        different[field] = alternative;
        assert_eq!(
            resumed.call("migration.source.bind", different)["error_code"],
            "database_conflict",
            "{field}"
        );
    }
    let resumed_receipt = resumed.call("migration.source.bind", source());
    assert_eq!(
        resumed_receipt["value"],
        json!({"inserted": false, "binding": binding})
    );
    assert_eq!(
        resumed.call(restore_op, restore.clone())["value"]["inserted"],
        true
    );
    let mut different = source();
    different["planSha256"] = json!("f".repeat(64));
    assert_eq!(
        resumed.call("migration.source.bind", different)["error_code"],
        "database_conflict"
    );
    assert_eq!(
        resumed.call(restore_op, restore.clone())["message"],
        blocked
    );
    drop(resumed);

    // An unrelated tenant can still use the existing unbound operator protocol.
    let mut unrelated = Session::open(&path, "8", "12");
    assert_eq!(
        unrelated.call(restore_op, restore)["value"]["inserted"],
        true
    );
    assert_eq!(
        unrelated.call("migration.source.bind", source())["message"],
        "bind the SQLite source before using an unbound migration session"
    );
}
