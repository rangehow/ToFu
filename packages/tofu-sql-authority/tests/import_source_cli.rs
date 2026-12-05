use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rusqlite::Connection;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tofu_sql_authority::lease::ProjectLease;

const AUTHORITY: &str = "79b0a09e-ec04-4d52-ad7c-ca3d06b59369";

fn fixture(directory: &Path, name: &str) -> PathBuf {
    let path = directory.join(name);
    tofu_sql_authority::maintenance::init_sqlite(&path).unwrap();
    let db = Connection::open(&path).unwrap();
    db.execute("INSERT INTO storage_meta VALUES ('authority_uuid', ?1)", [AUTHORITY]).unwrap();
    path
}

fn preflight(path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tofu-sql-authority"))
        .args(["preflight-import-source", "--db"])
        .arg(path)
        .arg("--json")
        .output()
        .unwrap()
}

fn refused(path: &Path, message: &str) {
    let output = preflight(path);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["ok"], false);
    assert!(error["message"].as_str().unwrap().contains(message), "{error}");
}

#[test]
fn inventory_binds_the_snapshot_without_rewriting_harmless_companions() {
    let root = tempfile::tempdir().unwrap();
    let path = fixture(root.path(), "source ? # %.sqlite");
    let companions = [
        (path.with_file_name("source ? # %.sqlite-wal"), Vec::new()),
        (path.with_file_name("source ? # %.sqlite-shm"), b"stale WAL index bytes".to_vec()),
        (path.with_file_name("source ? # %.sqlite-journal"), vec![0; 512]),
    ];
    for (companion, bytes) in &companions {
        fs::write(companion, bytes).unwrap();
    }
    let before = fs::read(&path).unwrap();
    let output = preflight(&path);
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["scope"], "sqlite-import-source-preflight");
    assert_eq!(report["authorityUuid"], AUTHORITY);
    assert_eq!(report["schemaVersion"], tofu_sql_authority::schema::contract().version);
    assert_eq!(report["sourceSha256"], format!("{:x}", Sha256::digest(&before)));
    assert_eq!(report["sourceBytes"], before.len());
    assert_eq!(report["legacyPlanId"], "tofu-db.offline-import.v29");
    assert!(report["tables"].as_array().unwrap().iter().any(|table| {
        table["table"] == "storage_conversations" && table["legacyDomains"].as_array().unwrap().len() >= 2
    }));
    assert_eq!(fs::read(path).unwrap(), before);
    for (companion, bytes) in companions {
        assert_eq!(fs::read(companion).unwrap(), bytes);
    }
}

#[test]
fn refuses_a_wal_only_commit_without_touching_main_wal_or_shm() {
    let root = tempfile::tempdir().unwrap();
    let path = fixture(root.path(), "source.sqlite");
    let db = Connection::open(&path).unwrap();
    let mode: String = db.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0)).unwrap();
    assert_eq!(mode, "wal");
    let before_commit = fs::read(&path).unwrap();
    db.execute("INSERT INTO storage_meta VALUES ('wal_only_test', 'committed')", []).unwrap();
    assert_eq!(fs::read(&path).unwrap(), before_commit, "this commit must only be in WAL");
    let wal = root.path().join("source.sqlite-wal");
    let shm = root.path().join("source.sqlite-shm");
    let wal_bytes = fs::read(&wal).unwrap();
    let shm_bytes = fs::read(&shm).unwrap();
    assert!(!wal_bytes.is_empty());
    refused(&path, "nonempty WAL");
    assert_eq!(fs::read(&path).unwrap(), before_commit);
    assert_eq!(fs::read(&wal).unwrap(), wal_bytes);
    assert_eq!(fs::read(&shm).unwrap(), shm_bytes);
    let checkpoint: (i64, i64, i64) =
        db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
    assert_eq!(checkpoint, (0, 0, 0));
    let after_checkpoint = fs::read(&path).unwrap();
    assert_ne!(before_commit, after_checkpoint);
    let checkpoint_shm = fs::read(&shm).unwrap();
    assert!(fs::read(&wal).unwrap().is_empty());
    let output = preflight(&path);
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["sourceSha256"], format!("{:x}", Sha256::digest(&after_checkpoint)));
    assert_eq!(fs::read(path).unwrap(), after_checkpoint);
    assert!(fs::read(wal).unwrap().is_empty());
    assert_eq!(fs::read(shm).unwrap(), checkpoint_shm);
}

#[test]
fn distinguishes_upgrade_required_from_unknown_or_malformed_sources() {
    let root = tempfile::tempdir().unwrap();
    for (name, version, message) in [
        ("older.sqlite", "71", "upgrade a disposable copy"),
        ("newer.sqlite", "9000", "unsupported source schema version"),
        ("malformed.sqlite", "unknown", "invalid source schema version"),
    ] {
        let path = fixture(root.path(), name);
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE storage_meta SET meta_value=?1 WHERE meta_key='schema_version'", [version])
            .unwrap();
        refused(&path, message);
    }
}

#[test]
fn refuses_missing_unknown_and_unmapped_schema_data() {
    let root = tempfile::tempdir().unwrap();
    for (name, change, expected) in [
        ("missing.sqlite", "DROP TABLE storage_conversation_turns", "missing table storage_conversation_turns"),
        ("incomplete.sqlite", "ALTER TABLE storage_meta RENAME COLUMN meta_value TO other", "source schema version"),
        ("no-identity.sqlite", "DELETE FROM storage_meta WHERE meta_key='authority_uuid'", "authority UUID is missing"),
        ("unknown.sqlite", "CREATE TABLE unknown_legacy_rows(value TEXT)", "unknown table unknown_legacy_rows"),
        (
            "unmapped.sqlite",
            "INSERT INTO storage_scheduled_tasks(id,user_id,name,schedule,command)
                 VALUES ('fixture',1,'fixture','* * * * *','true');
             INSERT INTO storage_scheduled_task_run_history VALUES (1,'fixture',1,'{}');",
            "populated table storage_scheduled_task_run_history",
        ),
    ] {
        let path = fixture(root.path(), name);
        Connection::open(&path).unwrap().execute_batch(change).unwrap();
        refused(&path, expected);
    }
}

#[test]
fn refuses_unsettled_attempts_and_nonmaterialized_turn_heads() {
    let root = tempfile::tempdir().unwrap();
    let path = fixture(root.path(), "source.sqlite");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "INSERT INTO storage_conversations(id,user_id,created_at_ms,updated_at_ms) VALUES ('c',1,1,1);
         INSERT INTO storage_conversation_turns(
             turn_id,conversation_id,user_id,ordinal,actor,status,current_attempt_id,
             projection_json,projection_revision,projection_materialized_revision,created_at,updated_at
         ) VALUES ('t','c',1,1,'assistant','running','a','{}',1,0,1,1);
         INSERT INTO storage_generation_attempts(
             attempt_id,conversation_id,turn_id,command_id,task_id,operation,status,base_projection_revision,created_at
         ) VALUES ('a','c','t','cmd','conversation-attempt:a','generate','running',0,1);",
    )
    .unwrap();
    refused(&path, "unsettled");
    db.execute_batch(
        "UPDATE storage_conversation_turns SET status='completed';
         UPDATE storage_generation_attempts SET status='completed';",
    )
    .unwrap();
    refused(&path, "nonmaterialized Turn projection");
}

#[test]
fn refuses_the_live_authority_lease_without_rewriting_its_artifacts() {
    let root = tempfile::tempdir().unwrap();
    let path = fixture(root.path(), "source.sqlite");
    let lease = ProjectLease::acquire(root.path(), None).unwrap();
    let lease_path = root.path().join(".storage-sidecar-lease.json");
    let lock_path = root.path().join(".storage-sidecar.lock");
    let stamp = fs::read(&lease_path).unwrap();
    let lock = fs::read(&lock_path).unwrap();
    refused(&path, "holds the project lease");
    assert_eq!(fs::read(&lease_path).unwrap(), stamp);
    assert_eq!(fs::read(&lock_path).unwrap(), lock);
    drop(lease);
    let stopped_stamp = fs::read(&lease_path).unwrap();
    let output = preflight(&path);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(lease_path).unwrap(), stopped_stamp);
    assert_eq!(fs::read(lock_path).unwrap(), lock);
}
