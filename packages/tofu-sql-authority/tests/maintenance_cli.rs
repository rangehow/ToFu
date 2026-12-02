//! CLI integration tests for all native SQLite maintenance subcommands in
//! `tofu-sql-authority`:
//!   status, preflight, backup, baseline, integrity-check, restore, retire-fastpath,
//!   integration-status, cutover-check, handoff, inspect, deep-clean.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rusqlite::Connection;
use serde_json::{json, Value};

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tofu-sql-authority"))
}

fn run(args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(bin());
    cmd.args(args);
    cmd.env_remove("TOFU_STORAGE_PROJECT_ROOT");
    cmd.env_remove("TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE");
    cmd.env_remove("TOFU_STORAGE_FASTPATH");
    cmd.env_remove("TOFU_STORAGE_FASTPATH_DIR");
    cmd.env_remove("TOFU_STORAGE_NATIVE_CHECKPOINT");
    cmd.env_remove("TOFU_STORAGE_CONNECTION_FILE");
    cmd.env("TOFU_STORAGE_SQLITE_READ_POOL", "1");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("run tofu-sql-authority")
}

fn parse_stdout(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "expected exit 0, got {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    serde_json::from_slice(&output.stdout).expect("valid stdout JSON")
}

fn parse_stderr_error(output: &Output) -> Value {
    assert_eq!(
        output.status.code(),
        Some(2),
        "expected exit 2, got {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    serde_json::from_slice(&output.stderr).expect("valid stderr JSON")
}

fn create_legacy_db(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE legacy_items(id INTEGER PRIMARY KEY, value TEXT NOT NULL);
         INSERT INTO legacy_items(value) VALUES ('kept');",
    )
    .unwrap();
}

#[test]
fn status_and_preflight_return_sqlite_health_and_durability_report() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap();

    let status_out = parse_stdout(&run(&["status", "--root", root, "--json"], &[]));
    assert_eq!(status_out["backend"], "sqlite");
    assert_eq!(status_out["ready"], true);
    assert_eq!(status_out["authority_implementation"], "rust");
    assert_eq!(status_out["preflight"]["atomic_replace"], true);
    assert_eq!(status_out["preflight"]["file_lock"], true);

    let preflight_out = parse_stdout(&run(&["preflight", "--root", root, "--json"], &[]));
    assert_eq!(preflight_out["atomic_replace"], true);
    assert_eq!(preflight_out["file_lock"], true);
    assert!(preflight_out["free_bytes"].as_u64().unwrap() > 0);
}

#[test]
fn offline_baseline_integrity_check_backup_and_restore_are_non_migrating_and_verified() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let root_str = root.to_str().unwrap();
    let authority = root.join("data/tofu.db");
    create_legacy_db(&authority);

    // Baseline must not migrate or add storage_meta tables.
    let baseline = parse_stdout(&run(&["baseline", "--root", root_str, "--json"], &[]));
    assert_eq!(baseline["backend"], "sqlite");
    assert_eq!(baseline["table_count"], 1);
    assert_eq!(baseline["index_count"], 0);
    assert_eq!(baseline["row_count"], 1);
    assert_eq!(baseline["schema_versions"], json!({"application": null, "storage": null}));
    assert_eq!(baseline["schema_sha256"].as_str().unwrap().len(), 64);
    let report_path = root.join(baseline["report"].as_str().unwrap());
    let report: Value = serde_json::from_slice(&fs::read(&report_path).unwrap()).unwrap();
    assert_eq!(report["tables"], json!([{"name": "legacy_items", "rows": 1}]));
    assert_eq!(report["schema_sha256"], baseline["schema_sha256"]);

    // Integrity check writes report and succeeds.
    let integrity = parse_stdout(&run(&["integrity-check", "--root", root_str, "--json"], &[]));
    assert_eq!(integrity["ok"], true);
    assert_eq!(integrity["result"], "ok");
    assert_eq!(integrity["backend"], "sqlite");
    assert!(root.join(integrity["report"].as_str().unwrap()).is_file());

    // Offline backup produces verified artifact + offline-exclusive manifest.
    let backup = parse_stdout(&run(&["backup", "--root", root_str, "--json"], &[]));
    assert_eq!(backup["ok"], true);
    let backup_file = root.join(backup["backup"].as_str().unwrap());
    let manifest_file = root.join(backup["manifest"].as_str().unwrap());
    assert!(backup_file.is_file());
    let manifest: Value = serde_json::from_slice(&fs::read(&manifest_file).unwrap()).unwrap();
    assert_eq!(manifest["source_mode"], "offline-exclusive");
    assert_eq!(manifest["sha256"], backup["sha256"]);

    // Verify authority was never migrated by offline commands.
    {
        let conn = Connection::open(&authority).unwrap();
        let tables: Vec<String> = {
            let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type='table'").unwrap();
            stmt.query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
        };
        assert_eq!(tables, vec!["legacy_items"]);
        // Mutate authority so we can prove restore brings back 'kept'.
        conn.execute("UPDATE legacy_items SET value = 'mutated'", []).unwrap();
    }

    // Restore without --confirm fails with exit 2.
    let no_confirm = run(&["restore", "--backup", backup_file.to_str().unwrap(), "--root", root_str], &[]);
    assert_eq!(no_confirm.status.code(), Some(2));

    // Restore with --confirm succeeds and archives previous authority.
    let restored = parse_stdout(&run(
        &["restore", "--backup", backup_file.to_str().unwrap(), "--confirm", "--root", root_str, "--json"],
        &[],
    ));
    assert_eq!(restored["ok"], true);
    assert!(restored["previous"].as_str().unwrap().starts_with("data/backups/pre-restore-"));
    {
        let conn = Connection::open(&authority).unwrap();
        let value: String = conn.query_row("SELECT value FROM legacy_items", [], |r| r.get(0)).unwrap();
        assert_eq!(value, "kept");
    }

    // Tampered backup is rejected fail-closed against its manifest.
    let mut tampered = fs::read(&backup_file).unwrap();
    tampered.extend_from_slice(b"tampered");
    fs::write(&backup_file, tampered).unwrap();
    let err = parse_stderr_error(&run(
        &["restore", "--backup", backup_file.to_str().unwrap(), "--confirm", "--root", root_str, "--json"],
        &[],
    ));
    assert_eq!(err["ok"], false);
    assert!(err["message"].as_str().unwrap().contains("manifest"));
}

#[test]
fn restore_refuses_backup_outside_project_backups_dir() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let outside = root.join("outside.sqlite3");
    create_legacy_db(&outside);
    let err = parse_stderr_error(&run(
        &["restore", "--backup", outside.to_str().unwrap(), "--confirm", "--root", root.to_str().unwrap(), "--json"],
        &[],
    ));
    assert_eq!(err["ok"], false);
    assert!(err["message"].as_str().unwrap().contains("data/backups"));
}

#[test]
fn retire_fastpath_materializes_shadow_and_refuses_raw_commands_while_shadowed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let root_str = root.to_str().unwrap();
    let data_dir = root.join("data");
    fs::create_dir_all(&data_dir).unwrap();

    // Classic stale database.
    let classic = data_dir.join("tofu.db");
    {
        let conn = Connection::open(&classic).unwrap();
        conn.execute_batch(
            "CREATE TABLE storage_meta(meta_key TEXT PRIMARY KEY, meta_value TEXT NOT NULL);
             INSERT INTO storage_meta VALUES ('authority_uuid', 'old-classic');
             CREATE TABLE items(value TEXT NOT NULL);
             INSERT INTO items VALUES ('old');",
        )
        .unwrap();
    }

    // Fastpath shadow with current truth + incomplete rebase private files.
    let shadow_dir = data_dir.join("fastpath-shadow");
    fs::create_dir_all(&shadow_dir).unwrap();
    let snapshot = shadow_dir.join("snapshot.sqlite3");
    {
        let conn = Connection::open(&snapshot).unwrap();
        conn.execute_batch(
            "CREATE TABLE storage_meta(meta_key TEXT PRIMARY KEY, meta_value TEXT NOT NULL);
             INSERT INTO storage_meta VALUES ('authority_uuid', 'shadow-current');
             CREATE TABLE items(value TEXT NOT NULL);
             INSERT INTO items VALUES ('current');",
        )
        .unwrap();
    }
    let manifest = json!({
        "format": "tofu.fastpath-shadow.v1",
        "generation": 9,
        "authority_uuid": "shadow-current",
        "snapshot_bytes": fs::metadata(&snapshot).unwrap().len(),
        "wal_shipped_bytes": 0,
    });
    fs::write(shadow_dir.join("manifest.json"), serde_json::to_vec(&manifest).unwrap()).unwrap();
    fs::write(shadow_dir.join("snapshot.sqlite3.rebase-tmp"), b"incomplete-rebase").unwrap();
    fs::write(shadow_dir.join("snapshot.sqlite3.rebase-state.json"), b"{}").unwrap();

    // Raw-file commands refuse while shadow exists.
    for cmd in ["backup", "baseline", "integrity-check"] {
        let err = parse_stderr_error(&run(&[cmd, "--root", root_str, "--json"], &[]));
        assert_eq!(err["ok"], false);
        assert!(err["message"].as_str().unwrap().contains("fastpath shadow present"));
    }

    // retire-fastpath without --confirm fails with exit 2.
    assert_eq!(run(&["retire-fastpath", "--root", root_str], &[]).status.code(), Some(2));

    // retire-fastpath --confirm materializes shadow and preserves rollback.
    let retired = parse_stdout(&run(&["retire-fastpath", "--confirm", "--root", root_str, "--json"], &[]));
    assert_eq!(retired["ok"], true);
    assert_eq!(retired["generation"], 9);
    assert_eq!(retired["source"], "durable_shadow");
    assert_eq!(retired["next_step"], "set TOFU_STORAGE_FASTPATH=off before starting Tofu");
    assert_eq!(retired["reclaimed_private_bytes"], ("incomplete-rebase".len() + 2) as u64);
    assert!(!shadow_dir.exists());

    let conn = Connection::open(&classic).unwrap();
    let value: String = conn.query_row("SELECT value FROM items", [], |r| r.get(0)).unwrap();
    assert_eq!(value, "current");
    let previous = root.join(retired["previous"].as_str().unwrap());
    let prev_conn = Connection::open(&previous).unwrap();
    let prev_value: String = prev_conn.query_row("SELECT value FROM items", [], |r| r.get(0)).unwrap();
    assert_eq!(prev_value, "old");
}

#[test]
fn retire_fastpath_prefers_verified_local_front_tail() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let root_str = root.to_str().unwrap();
    let data_dir = root.join("data");
    fs::create_dir_all(&data_dir).unwrap();

    let classic = data_dir.join("tofu.db");
    {
        let conn = Connection::open(&classic).unwrap();
        conn.execute_batch(
            "CREATE TABLE storage_meta(meta_key TEXT PRIMARY KEY, meta_value TEXT NOT NULL);
             INSERT INTO storage_meta VALUES ('authority_uuid', 'old-classic');",
        )
        .unwrap();
    }

    let shadow_dir = data_dir.join("fastpath-shadow");
    fs::create_dir_all(&shadow_dir).unwrap();
    let snapshot = shadow_dir.join("snapshot.sqlite3");
    {
        let conn = Connection::open(&snapshot).unwrap();
        conn.execute_batch(
            "CREATE TABLE storage_meta(meta_key TEXT PRIMARY KEY, meta_value TEXT NOT NULL);
             INSERT INTO storage_meta VALUES ('authority_uuid', 'shared-lineage');
             CREATE TABLE items(value TEXT NOT NULL);
             INSERT INTO items VALUES ('shadow');",
        )
        .unwrap();
    }
    fs::write(
        shadow_dir.join("manifest.json"),
        serde_json::to_vec(&json!({
            "format": "tofu.fastpath-shadow.v1",
            "generation": 4,
            "authority_uuid": "shared-lineage",
            "snapshot_bytes": fs::metadata(&snapshot).unwrap().len(),
            "wal_shipped_bytes": 0,
        }))
        .unwrap(),
    )
    .unwrap();

    let local_dir = root.join("local-front");
    fs::create_dir_all(&local_dir).unwrap();
    let local_db = local_dir.join("tofu.db");
    {
        let conn = Connection::open(&local_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE storage_meta(meta_key TEXT PRIMARY KEY, meta_value TEXT NOT NULL);
             INSERT INTO storage_meta VALUES ('authority_uuid', 'shared-lineage');
             CREATE TABLE items(value TEXT NOT NULL);
             INSERT INTO items VALUES ('local-tail');",
        )
        .unwrap();
    }
    fs::write(
        local_dir.join("tofu-fastpath.json"),
        serde_json::to_vec(&json!({
            "authority_uuid": "shared-lineage",
            "shadow_dir": shadow_dir,
        }))
        .unwrap(),
    )
    .unwrap();

    let retired = parse_stdout(&run(
        &["retire-fastpath", "--confirm", "--root", root_str, "--json"],
        &[("TOFU_STORAGE_FASTPATH_DIR", local_dir.to_str().unwrap())],
    ));
    assert_eq!(retired["source"], "verified_local_front");
    let conn = Connection::open(&classic).unwrap();
    let value: String = conn.query_row("SELECT value FROM items", [], |r| r.get(0)).unwrap();
    assert_eq!(value, "local-tail");
}

#[test]
fn integration_status_reads_readonly_snapshot_and_fails_closed_without_creating_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let data_dir = root.join("data");
    fs::create_dir_all(&data_dir).unwrap();

    // Missing authority must fail closed with FileNotFoundError and leave directory untouched.
    let missing = parse_stderr_error(&run(
        &[
            "integration-status",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--project-root",
            "/project/a",
            "--user-id",
            "1",
            "--json",
        ],
        &[],
    ));
    assert_eq!(missing["ok"], false);
    assert_eq!(missing["error"], "FileNotFoundError");
    assert_eq!(fs::read_dir(&data_dir).unwrap().count(), 0);

    let db_path = data_dir.join("tofu.db");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE integration_workspaces (
                id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, project_root TEXT NOT NULL,
                task_id TEXT NOT NULL, title TEXT NOT NULL DEFAULT '', workspace_path TEXT NOT NULL,
                managed INTEGER NOT NULL DEFAULT 0, state TEXT NOT NULL DEFAULT 'running',
                base_sha TEXT NOT NULL DEFAULT '', checkpoint_sha TEXT NOT NULL DEFAULT '',
                candidate_sha TEXT NOT NULL DEFAULT '', error TEXT NOT NULL DEFAULT '',
                created_at REAL NOT NULL, updated_at REAL NOT NULL,
                UNIQUE(user_id, project_root, task_id));
             CREATE TABLE integration_workspace_meta (
                user_id INTEGER NOT NULL, project_root TEXT NOT NULL, task_id TEXT NOT NULL,
                origin_json TEXT NOT NULL DEFAULT '{}', updated_at REAL NOT NULL,
                PRIMARY KEY (user_id, project_root, task_id));
             CREATE TABLE integration_events (
                id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, project_root TEXT NOT NULL,
                task_id TEXT NOT NULL DEFAULT '', kind TEXT NOT NULL, message TEXT NOT NULL DEFAULT '',
                detail TEXT NOT NULL DEFAULT '', created_at REAL NOT NULL);
             INSERT INTO integration_workspaces VALUES
                (1, 1, '/project/a', 'task-a', 'A', '/work/a', 1, 'discarded',
                 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', '', '', 1.0, 2.0),
                (2, 1, '/project/a', 'task-b', 'B', '/work/b', 0, 'running', '', '', '', '', 1.0, 1.0),
                (3, 1, '/project/other', 'task-c', 'C', '/work/c', 0, 'running', '', '', '', '', 1.0, 1.0);
             INSERT INTO integration_workspace_meta VALUES
                (1, '/project/a', 'task-a',
                 '{\"sourceHead\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\"delivery\":{\"state\":\"blocked\",\"taskOutcome\":\"cancelled\"}}',
                 1.0);
             INSERT INTO integration_events VALUES
                (1, 1, '/project/a', 'task-a', 'checkpointed', 'saved', '', 1.0);",
        )
        .unwrap();
    }

    let status = parse_stdout(&run(
        &[
            "integration-status",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--project-root",
            "/project/a",
            "--user-id",
            "1",
            "--json",
        ],
        &[],
    ));
    assert_eq!(status["rows"].as_array().unwrap().len(), 2);
    assert_eq!(status["rows"][0]["task_id"], "task-a");
    assert_eq!(status["rows"][0]["managed"], 1);
    assert_eq!(status["rows"][0]["origin"]["delivery"]["taskOutcome"], "cancelled");
    assert_eq!(status["rows"][1]["task_id"], "task-b");
    assert_eq!(status["events"].as_array().unwrap().len(), 1);
    assert_eq!(status["events"][0]["kind"], "checkpointed");

    // Also supports `--root <authority_root> --user-id N` directly when project_root == root.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO integration_workspaces VALUES (4, 2, ?, 'task-root', 'R', '/work/r', 0, 'running', '', '', '', '', 3.0, 4.0)",
            [root.to_str().unwrap()],
        )
        .unwrap();
    }
    let by_root =
        parse_stdout(&run(&["integration-status", "--root", root.to_str().unwrap(), "--user-id", "2", "--json"], &[]));
    assert_eq!(by_root["rows"].as_array().unwrap().len(), 1);
    assert_eq!(by_root["rows"][0]["task_id"], "task-root");
    assert_eq!(by_root["events"], json!([]));

    // Confirm read-only: no schema_meta / storage_meta tables or lease files were created.
    assert!(!data_dir.join(".storage-sidecar.lock").exists());
    let conn = Connection::open(&db_path).unwrap();
    let table_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(table_count, 3);

    // Unprovable fastpath shadow refuses to read classic data/tofu.db.
    let shadow_dir = data_dir.join("fastpath-shadow");
    fs::create_dir_all(&shadow_dir).unwrap();
    fs::write(shadow_dir.join("manifest.json"), b"{\"generation\":1,\"authority_uuid\":\"abc\"}").unwrap();
    let shadowed = parse_stderr_error(&run(
        &[
            "integration-status",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--project-root",
            "/project/a",
            "--user-id",
            "1",
            "--json",
        ],
        &[],
    ));
    assert_eq!(shadowed["ok"], false);
    assert!(shadowed["message"].as_str().unwrap().contains("fastpath shadow"));
}

#[test]
fn cutover_check_scans_python_boundaries_and_server_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let root_str = root.to_str().unwrap();

    fs::create_dir_all(root.join("lib/storage/tofudb_migration")).unwrap();
    fs::create_dir_all(root.join("lib/storage_authority_sql")).unwrap();
    fs::write(root.join("lib/storage/tofudb_migration/ok.py"), "import sqlite3\n").unwrap();
    fs::write(root.join("lib/storage_authority_sql/ok.py"), "import sqlite3\n").unwrap();
    fs::write(root.join("lib/business.py"), "def ok():\n    return 1\n").unwrap();

    let clean = parse_stdout(&run(&["cutover-check", "--root", root_str, "--json"], &[]));
    assert_eq!(clean["ready"], true);
    assert_eq!(clean["static_boundary"]["ready"], true);
    assert_eq!(clean["static_boundary"]["violation_count"], 0);
    assert_eq!(clean["static_boundary"]["violations"], json!([]));
    assert_eq!(clean["ownership"]["quiescent"], true);

    // Direct sqlite3 import in business layer triggers violation.
    fs::write(root.join("lib/business.py"), "import sqlite3\nconn = sqlite3.connect('x')\n").unwrap();
    let dirty = parse_stdout(&run(&["cutover-check", "--root", root_str, "--json"], &[]));
    assert_eq!(dirty["ready"], false);
    assert_eq!(dirty["static_boundary"]["ready"], false);
    assert!(dirty["static_boundary"]["violation_count"].as_u64().unwrap() >= 1);

    // Remove violation and place a live .server.lock owned by current process PID.
    fs::write(root.join("lib/business.py"), "x = 1\n").unwrap();
    fs::create_dir_all(root.join("data")).unwrap();
    fs::write(
        root.join("data/.server.lock"),
        serde_json::to_vec(&json!({"pid": std::process::id(), "host": "localhost"})).unwrap(),
    )
    .unwrap();
    let owned = parse_stdout(&run(&["cutover-check", "--root", root_str, "--json"], &[]));
    assert_eq!(owned["ready"], false);
    assert_eq!(owned["static_boundary"]["ready"], true);
    assert_eq!(owned["ownership"]["quiescent"], false);
}

#[test]
fn handoff_checks_authority_records_forced_audit_and_refuses_shadow() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let root_str = root.to_str().unwrap();
    create_legacy_db(&root.join("data/tofu.db"));

    // Clean handoff succeeds.
    let ok = parse_stdout(&run(&["handoff", "--target-host", "host-b", "--root", root_str, "--json"], &[]));
    assert_eq!(ok["ok"], true);
    assert_eq!(ok["handoff"]["target_host"], "host-b");
    assert_eq!(ok["handoff"]["backend"], "sqlite");
    assert_eq!(ok["handoff"]["forced"], false);
    assert_eq!(ok["handoff"]["reason"], "");

    // --force without --reason is rejected.
    let no_reason =
        parse_stderr_error(&run(&["handoff", "--target-host", "host-b", "--force", "--root", root_str, "--json"], &[]));
    assert_eq!(no_reason["ok"], false);
    assert!(no_reason["message"].as_str().unwrap().contains("audit reason"));

    // --force with --reason succeeds and writes audit JSONL.
    let forced = parse_stdout(&run(
        &[
            "handoff",
            "--target-host",
            "host-b",
            "--force",
            "--reason",
            "planned failover",
            "--root",
            root_str,
            "--json",
        ],
        &[],
    ));
    assert_eq!(forced["ok"], true);
    assert_eq!(forced["handoff"]["forced"], true);
    assert_eq!(forced["handoff"]["reason"], "planned failover");
    let audit_text = fs::read_to_string(root.join("data/storage-handoff-audit.jsonl")).unwrap();
    assert!(audit_text.contains("planned failover"));

    // Fastpath shadow blocks handoff fail-closed.
    let shadow_dir = root.join("data/fastpath-shadow");
    fs::create_dir_all(&shadow_dir).unwrap();
    fs::write(shadow_dir.join("manifest.json"), b"{\"generation\":1,\"authority_uuid\":\"abc\"}").unwrap();
    let shadowed = parse_stderr_error(&run(&["handoff", "--target-host", "host-b", "--root", root_str, "--json"], &[]));
    assert_eq!(shadowed["ok"], false);
    assert!(shadowed["message"].as_str().unwrap().contains("fastpath shadow"));
}

fn init_full_schema(db_path: &Path) {
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let conn = Connection::open(db_path).unwrap();
    conn.execute_batch(
        "PRAGMA auto_vacuum=INCREMENTAL; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; BEGIN IMMEDIATE;",
    )
    .unwrap();
    {
        let session = tofu_sql_authority::session::Session::new(&conn, "test", None, true);
        tofu_sql_authority::schema::initialize_schema(&session).unwrap();
    }
    conn.execute_batch("COMMIT;").unwrap();
}

#[test]
fn inspect_reads_conversation_turns_archive_and_fails_closed_when_missing_or_shadowed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let root_str = root.to_str().unwrap();

    // Missing authority fails closed with FileNotFoundError.
    let missing = parse_stderr_error(&run(&["inspect", "--conv-id", "c-1", "--root", root_str, "--json"], &[]));
    assert_eq!(missing["ok"], false);
    assert_eq!(missing["error"], "FileNotFoundError");

    // Initialize full sidecar schema.
    let db_path = root.join("data/tofu.db");
    init_full_schema(&db_path);
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
        conn.execute(
            "INSERT INTO storage_conversations
             (id, user_id, title, messages_json, created_at_ms, updated_at_ms, settings_json, msg_count, search_text, rev)
             VALUES ('conv-1', 1, 'Inspect Demo', '[]', 1000, 2000, '{}', 2, '', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO storage_conversation_turns
             (turn_id, conversation_id, user_id, presentation_id, lane_id, parent_turn_id, ordinal, actor, kind,
              run_id, status, current_attempt_id, projection_json, projection_revision,
              model_context_display_offset, settlement_json, created_at, updated_at)
             VALUES
             ('t-1', 'conv-1', 1, 'p-1', 'main', NULL, 1, 'user', 'prompt', 'r-1', 'committed', NULL,
              '{\"role\":\"user\",\"content\":\"hello inspect\"}', 1, 0, '{}', 1000, 1000),
             ('t-2', 'conv-1', 1, 'p-2', 'main', 't-1', 2, 'assistant', 'reply', 'r-1', 'committed', 'att-1',
              '{\"role\":\"assistant\",\"content\":\"world reply\"}', 1, 0, '{}', 1100, 1100)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO storage_compaction_archives
             (archive_id, conversation_id, archive_scope, user_id, messages_json, summary, receipt_json,
              trigger, task_id, round_num, model, tokens_before, tokens_after, msgs_before, msgs_after,
              reason, payload_size, created_at_ms)
             VALUES ('arch-1', 'conv-1', '', 1, '[{\"role\":\"user\",\"content\":\"older\"}]',
              'earlier summary', '{}', 'force', 'task-1', 1, 'demo', 100, 50, 2, 1, 'manual', 40, 900)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO storage_generation_attempts
             (attempt_id, conversation_id, turn_id, command_id, task_id, operation, status,
              base_projection_revision, error_json, created_at, settled_at)
             VALUES ('att-1', 'conv-1', 't-2', 'cmd-1', 'task-1', 'reply', 'failed', 1,
              '{\"message\":\"timeout\"}', 1050, 1090)",
            [],
        )
        .unwrap();
        conn.execute_batch("COMMIT;").unwrap();
    }

    let report =
        parse_stdout(&run(&["inspect", "--conv-id", "conv-1", "--db", db_path.to_str().unwrap(), "--json"], &[]));
    assert_eq!(report["authority"]["source"], "explicit");
    assert_eq!(report["document"]["metadata"]["id"], "conv-1");
    assert_eq!(report["document"]["metadata"]["title"], "Inspect Demo");
    assert_eq!(report["document"]["messages"].as_array().unwrap().len(), 2);
    assert_eq!(report["document"]["messages"][0]["content"], "hello inspect");
    assert_eq!(report["archives"].as_array().unwrap().len(), 1);
    assert_eq!(report["archives"][0]["id"], "arch-1");
    assert!(report["attempt_ids"].as_array().unwrap().iter().any(|v| v == "att-1"));
    assert_eq!(report["attempt_errors"].as_array().unwrap().len(), 1);
    assert!(report["probes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["table"] == "storage_conversation_turns" && p["present"] == true));

    // Non-existent conversation returns document=null cleanly.
    let missing_conv =
        parse_stdout(&run(&["inspect", "--conv-id", "no-such-conv", "--db", db_path.to_str().unwrap(), "--json"], &[]));
    assert!(missing_conv["document"].is_null());
}

#[test]
fn deep_clean_analyze_offline_low_space_no_vacuum_and_retire_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let root_str = root.to_str().unwrap();
    let db_path = root.join("data/tofu.db");

    // Create full sidecar schema + bloated storage_attempt_events / storage_events / storage_records / archives.
    init_full_schema(&db_path);
    {
        let conn = Connection::open(&db_path).unwrap();
        let big_payload = "A".repeat(32_768);
        let old_ms = 1_000_000i64;
        conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
        conn.execute(
            "INSERT INTO storage_generation_attempts
             (attempt_id, conversation_id, turn_id, command_id, task_id, operation, status,
              base_projection_revision, created_at, settled_at)
             VALUES ('att-old', 'c-1', 't-1', 'cmd-old', 't-done', 'reply', 'completed', 1, ?, ?)",
            rusqlite::params![old_ms, old_ms],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO storage_attempt_events
             (attempt_id, sequence, conversation_id, turn_id, projection_revision, type, payload_json, payload_bytes, created_at)
             VALUES ('att-old', 1, 'c-1', 't-1', 1, 'delta', ?, ?, ?)",
            rusqlite::params![format!("{{\"text\":\"{big_payload}\"}}"), (big_payload.len() + 12) as i64, old_ms],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO storage_events
             (task_id, sequence, stream_kind, event_type, event_kind, event_json, created_at_ms)
             VALUES ('t-done', 1, 'task', 'chunk', 'streaming', ?, ?)",
            rusqlite::params![format!("{{\"text\":\"{big_payload}\"}}").into_bytes(), old_ms],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO storage_records (namespace, record_key, value_json, version, updated_at_ms)
             VALUES ('task_results', 't-done', ?, 1, ?)",
            rusqlite::params![format!("{{\"content\":\"{big_payload}\",\"status\":\"completed\"}}"), old_ms],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO storage_compaction_archives
             (archive_id, conversation_id, archive_scope, user_id, messages_json, summary, receipt_json,
              trigger, task_id, round_num, model, tokens_before, tokens_after, msgs_before, msgs_after,
              reason, payload_size, created_at_ms)
             VALUES ('arch-big', 'c-1', 'main', 1, ?, 'sum', '{}', 'force', 't-done', 1, 'demo', 100, 50, 1, 1, 'r', 100, ?)",
            rusqlite::params![format!("[{{\"role\":\"assistant\",\"content\":\"{big_payload}\"}}]", ), old_ms],
        )
        .unwrap();
        conn.execute_batch("COMMIT; PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    }

    // 1. Analyze succeeds read-only.
    let analysis = parse_stdout(&run(&["deep-clean", "--analyze", "--root", root_str, "--json"], &[]));
    assert!(analysis["header"]["bytes"].as_u64().unwrap() > 0);
    assert!(analysis["tables"]["storage_attempt_events"]["row_count"].as_u64().unwrap() >= 1);
    assert!(analysis["compaction_plan"]["offline_maintenance"].is_object());

    // 2. --offline without --confirm fails with RuntimeError (exit 2).
    let no_confirm = parse_stderr_error(&run(&["deep-clean", "--offline", "--root", root_str, "--json"], &[]));
    assert_eq!(no_confirm["ok"], false);
    assert_eq!(no_confirm["error"], "RuntimeError");

    // 3. --offline --confirm runs full compaction, shrinks DB, and preserves rollback artifact.
    let compacted = parse_stdout(&run(&["deep-clean", "--offline", "--confirm", "--root", root_str, "--json"], &[]));
    assert_eq!(compacted["ok"], true);
    assert_eq!(compacted["vacuum"], true);
    assert_eq!(compacted["reclaim_mode"], "verified-copy");
    assert_eq!(compacted["deleted_rows"], 1);
    let retained_path = PathBuf::from(compacted["retained"].as_str().unwrap());
    assert!(retained_path.is_file());
    let rollback_name = retained_path.file_name().unwrap().to_str().unwrap();

    // 4. --low-space --confirm runs in-place incremental vacuum path.
    let low_space =
        parse_stdout(&run(&["deep-clean", "--offline", "--low-space", "--confirm", "--root", root_str, "--json"], &[]));
    assert_eq!(low_space["ok"], true);
    assert_eq!(low_space["reclaim_mode"], "incremental-low-space");

    // 5. --no-vacuum --confirm runs without vacuum.
    let no_vac =
        parse_stdout(&run(&["deep-clean", "--offline", "--no-vacuum", "--confirm", "--root", root_str, "--json"], &[]));
    assert_eq!(no_vac["ok"], true);
    assert_eq!(no_vac["vacuum"], false);

    // 6. --retire-rollback --confirm deletes the retained rollback artifact.
    let retired = parse_stdout(&run(
        &["deep-clean", "--retire-rollback", rollback_name, "--confirm", "--root", root_str, "--json"],
        &[],
    ));
    assert_eq!(retired["ok"], true);
    assert_eq!(retired["retired"], rollback_name);
    assert!(!retained_path.exists());
}

#[test]
fn init_sqlite_and_settle_source_cli() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("data").join("tofu.db");
    let db_str = db.to_str().unwrap();

    // 1. init-sqlite initializes canonical schema and reports schema_version.
    let init = parse_stdout(&run(&["init-sqlite", "--db", db_str, "--json"], &[]));
    assert_eq!(init["ok"], true);
    assert!(init["schema_version"].as_i64().unwrap() >= 1);
    assert!(db.is_file());

    // Seed one running conversation attempt + checkpoint.
    {
        let conn = Connection::open(&db).unwrap();
        let projection = r#"{"content":"partial"}"#;
        conn.execute_batch(
            "BEGIN IMMEDIATE;
             INSERT INTO storage_conversations(id,user_id,created_at_ms,updated_at_ms) VALUES ('c1',1,1,1);
             INSERT INTO storage_conversation_turns(
                 turn_id,conversation_id,user_id,ordinal,actor,status,current_attempt_id,
                 projection_json,projection_revision,projection_checkpoint_revision,created_at,updated_at
             ) VALUES ('t1','c1',1,1,'assistant','running','a1','{}',1,1,1,1);
             INSERT INTO storage_generation_attempts(
                 attempt_id,conversation_id,turn_id,command_id,task_id,operation,status,
                 base_projection_revision,created_at
             ) VALUES ('a1','c1','t1','cmd1','conversation-attempt:a1','generate','running',0,1);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO storage_turn_projection_checkpoints(
                 turn_id,conversation_id,user_id,attempt_id,projection_revision,
                 projection_json,projection_bytes,updated_at
             ) VALUES ('t1','c1',1,'a1',1,?,?,1)",
            rusqlite::params![projection, projection.len() as i64],
        )
        .unwrap();
        conn.execute_batch("COMMIT;").unwrap();
    }

    // 2. settle-source dry-run reports counts and writes nothing.
    let dry = parse_stdout(&run(&["settle-source", "--db", db_str, "--json"], &[]));
    assert_eq!(dry["ok"], true);
    assert_eq!(dry["executed"], false);
    assert_eq!(dry["settled"], 0);
    assert_eq!(dry["before"]["runningAttempts"], 1);
    assert_eq!(dry["after"]["runningAttempts"], 1);

    // 3. settle-source --execute settles the turn and clears checkpoints.
    let settled = parse_stdout(&run(&["settle-source", "--db", db_str, "--execute", "--json"], &[]));
    assert_eq!(settled["ok"], true);
    assert_eq!(settled["executed"], true);
    assert_eq!(settled["settled"], 1);
    assert_eq!(settled["after"]["runningAttempts"], 0);
    assert_eq!(settled["after"]["projectionCheckpoints"], 0);

    // 4. Relative path and .server.lock refuse cleanly.
    let rel_err = parse_stderr_error(&run(&["settle-source", "--db", "relative/tofu.db", "--json"], &[]));
    assert_eq!(rel_err["ok"], false);
    assert!(rel_err["message"].as_str().unwrap().contains("absolute"));

    fs::write(db.parent().unwrap().join(".server.lock"), "1@host\n").unwrap();
    let lock_err = parse_stderr_error(&run(&["settle-source", "--db", db_str, "--json"], &[]));
    assert_eq!(lock_err["ok"], false);
    assert!(lock_err["message"].as_str().unwrap().contains("stop the server"));
}
