use super::*;

#[test]
fn test_gom_due_reason_pack_and_loose_expiry() {
    let c = json!({"count": 7000, "packs": 60});
    assert!(gom_due_reason(&c, None, 6700, 50, 1000.0, 1).contains("gc.autoPackLimit 50"));
    let rec = json!({"finishedAt": 0.0, "looseAfter": 7000, "expireDays": 1});
    let c2 = json!({"count": 7000, "packs": 1});
    assert_eq!(gom_due_reason(&c2, Some(&rec), 6700, 50, 100.0, 1), "");
    assert!(gom_due_reason(&c2, Some(&rec), 6700, 50, 90000.0, 1).contains("expiry has passed"));
}

#[test]
fn test_lv_failed_ids_filters_by_known() {
    let out =
        "=== short test summary info ===\nFAILED tests/a.py::test_x - boom\nFAILED noise::bogus\n";
    let obs = vec![
        json!({"kind": "file", "collected": ["tests/a.py::test_x"], "executed": ["tests/a.py::test_x"], "failed": []}),
    ];
    assert_eq!(lv_failed_ids(out, &obs), vec!["tests/a.py::test_x"]);
}

#[test]
fn test_shlex_quote_matches_posix() {
    assert_eq!(shlex_quote(""), "''");
    assert_eq!(shlex_quote("a/b-c_1.txt"), "a/b-c_1.txt");
    assert_eq!(shlex_quote("hello world"), "'hello world'");
    assert_eq!(shlex_quote("it's"), "'it'\"'\"'s'");
}

#[test]
fn gom_counts_record_and_gie_index_rules_work_end_to_end() {
    let counts = gom_parse_object_counts(
        "count: 120\nsize: 480\nin-pack: 5000\npacks: 3\nsize-pack: 12000\n",
    );
    assert_eq!(counts["count"], 120);
    assert_eq!(counts["packs"], 3);
    let formatted = gom_format_counts("before", &Value::Object(counts.clone()));
    assert_eq!(
        formatted,
        "before: loose=120 loose_kib=480 packs=3 pack_kib=12000 garbage=0"
    );

    let dir = crate::tempdir_guard::TempDirGuard::new("gom-rec-").unwrap();
    let common_str = dir.path().to_str().unwrap();
    assert_eq!(gom_read_record(common_str), Value::Null);
    gom_record_pass(
        common_str,
        &json!({"count": 0, "packs": 1, "in-pack": 5120}),
        14,
        1005.0,
        1000,
    )
    .unwrap();
    let rec = gom_read_record(common_str);
    assert_eq!(rec["looseAfter"], 0);
    assert_eq!(rec["packsAfter"], 1);
    assert_eq!(rec["expireDays"], 14);

    assert!(gie_observes_index("status", &[]));
    assert!(gie_observes_index("diff", &["--cached".into()]));
    assert!(!gie_observes_index("log", &["-n".into(), "5".into()]));
    assert!(!gie_refreshes_despite_optional_locks("status", &[]));
    assert!(gie_refreshes_despite_optional_locks("diff", &[]));
    assert!(gie_refreshes_despite_optional_locks(
        "describe",
        &["--dirty".into()]
    ));
}

#[test]
fn delivery_state_transitions_conflict_formatting_and_landing_notices() {
    assert_eq!(
        del_turn_outcome(
            &json!({"attemptId": "a1", "status": "interrupted"}),
            &json!({"currentAttemptId": "a1", "settlement": {"cause": "server_restart"}}),
            "retry_after_restart",
            &["user_abort".into()],
        ),
        "retry_after_restart"
    );
    assert_eq!(
        del_turn_outcome(
            &json!({"attemptId": "a1", "status": "failed"}),
            &json!({"currentAttemptId": "a1", "settlement": {"cause": "user_abort"}}),
            "retry_after_restart",
            &["user_abort".into()],
        ),
        "cancelled"
    );
    assert_eq!(
        del_turn_outcome(
            &json!({"attemptId": "old", "status": "failed"}),
            &json!({"currentAttemptId": "new"}),
            "retry_after_restart",
            &[],
        ),
        ""
    );

    let perm = del_classify_exception("Operation is forbidden by policy", Some("publish"));
    assert_eq!(perm["state"], "failed");
    assert_eq!(perm["phase"], "publish");
    let transient = del_classify_exception("transient lock timeout", None);
    assert_eq!(transient["state"], "blocked");
    assert_eq!(transient["phase"], "checkpoint");

    assert_eq!(
        del_resume_row_plan(
            &json!({"state": "completed"}),
            &json!({"state": "delivered"})
        ),
        "delivered"
    );
    assert_eq!(
        del_resume_row_plan(
            &json!({"state": "running"}),
            &json!({"state": "pending", "phase": "checkpoint"})
        ),
        "settle"
    );
    assert_eq!(
        del_resume_row_plan(
            &json!({"state": "completed"}),
            &json!({"state": "blocked", "phase": "publish"})
        ),
        "deliver"
    );
    assert_eq!(
        del_resume_row_plan(&json!({"state": "completed"}), &json!({"state": "failed"})),
        "skip"
    );

    let msg = tdd_format_merge_conflict(
        &["src/a.rs".into(), "static/app-runtime.js".into()],
        &json!({"src/a.rs": "both modified"}),
        &["static/app-runtime.js".into()],
    );
    assert!(msg.contains("src/a.rs (both modified)"), "{msg}");
    assert!(msg.contains("1 generated outputs rebuild"), "{msg}");

    let no_chg = tdd_delivered_without_publication(
        Some("cp1"),
        &json!({}),
        "head1",
        false,
        "cp1",
        false,
        false,
    );
    assert_eq!(no_chg["state"], "delivered");
    assert_eq!(no_chg["phase"], "no_changes");

    let shared_notice = radar_format_landing_notice(
        "feat/x",
        "refs/heads/main",
        "abcdef1234567890",
        "Add feature",
        &["src/lib.rs".into()],
        true,
    );
    assert!(shared_notice.contains("feat/x landed on main (merge abcdef1234"));
    assert!(shared_notice.contains("shared checkout"));

    let branch_notice = radar_format_landing_notice(
        "feat/x",
        "refs/heads/main",
        "abcdef1234567890",
        "Add feature",
        &["src/lib.rs".into()],
        false,
    );
    assert!(branch_notice.contains("Merge main into your branch"));
}

#[cfg(unix)]
#[test]
fn rejects_symlinks_and_fifos_and_writes_atomically() {
    use crate::fs_compat::make_fifo;
    use crate::state_file::run_nonblocking_fifo;
    use crate::tempdir_guard::TempDirGuard;
    use std::os::unix::fs::{symlink, PermissionsExt};

    let dir = TempDirGuard::new("del-ver-nf-").unwrap();
    let fake_bin = dir.path().join("bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let fake_rm = fake_bin.join("rm");
    fs::write(&fake_rm, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&fake_rm, fs::Permissions::from_mode(0o755)).unwrap();

    let ws = dir.path().join("ws");
    let shim_dir = ws.join(".tofu_sandbox/bin");
    fs::create_dir_all(&shim_dir).unwrap();
    let shim_rm = shim_dir.join("rm");

    let victim = dir.path().join("victim-rm");
    fs::write(&victim, b"keep-me").unwrap();
    fs::set_permissions(&victim, fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&victim, &shim_rm).unwrap();
    let res = ps_ensure_shim_dir(&ws.to_string_lossy(), &fake_bin.to_string_lossy());
    assert_eq!(res["error"], Value::Null, "{res}");
    assert_eq!(fs::read(&victim).unwrap(), b"keep-me");
    assert_eq!(
        fs::metadata(&victim).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let shim_meta = fs::symlink_metadata(&shim_rm).unwrap();
    assert!(shim_meta.file_type().is_file());
    assert_eq!(shim_meta.permissions().mode() & 0o777, 0o755);

    let exact_body = fs::read(&shim_rm).unwrap();
    let victim_same = dir.path().join("victim-rm-same");
    fs::write(&victim_same, &exact_body).unwrap();
    fs::remove_file(&shim_rm).unwrap();
    symlink(&victim_same, &shim_rm).unwrap();
    let res2 = ps_ensure_shim_dir(&ws.to_string_lossy(), &fake_bin.to_string_lossy());
    assert_eq!(res2["error"], Value::Null, "{res2}");
    assert!(fs::symlink_metadata(&shim_rm)
        .unwrap()
        .file_type()
        .is_file());

    fs::remove_file(&shim_rm).unwrap();
    make_fifo(&shim_rm);
    let (ws_s, fb_s) = (
        ws.to_string_lossy().into_owned(),
        fake_bin.to_string_lossy().into_owned(),
    );
    let res3 = run_nonblocking_fifo(&shim_rm, "ps_ensure_shim_dir", move || {
        ps_ensure_shim_dir(&ws_s, &fb_s)
    });
    assert_eq!(res3["error"], Value::Null, "{res3}");
    let shim_meta3 = fs::symlink_metadata(&shim_rm).unwrap();
    assert!(shim_meta3.file_type().is_file());
    assert_eq!(shim_meta3.permissions().mode() & 0o777, 0o755);

    // gom_record_pass & gom_read_record
    let gom_dir = dir.path().join("gom");
    fs::create_dir_all(&gom_dir).unwrap();
    let gom_s = gom_dir.to_string_lossy().into_owned();
    let gom_vt = dir.path().join("gom-vt");
    let gom_vs = dir.path().join("gom-vs");
    fs::write(&gom_vt, b"keep-t").unwrap();
    fs::write(&gom_vs, b"keep-s").unwrap();
    symlink(&gom_vt, gom_dir.join("tofu-maintenance.json")).unwrap();
    symlink(&gom_vs, gom_dir.join(".tofu-maintenance.json.4242")).unwrap();
    gom_record_pass(&gom_s, &json!({"count": 1, "packs": 2}), 7, 10.0, 4242).unwrap();
    assert_eq!(fs::read(&gom_vt).unwrap(), b"keep-t");
    assert_eq!(fs::read(&gom_vs).unwrap(), b"keep-s");
    assert!(fs::symlink_metadata(gom_dir.join("tofu-maintenance.json"))
        .unwrap()
        .file_type()
        .is_file());

    let valid_gom = dir.path().join("valid-gom.json");
    fs::write(&valid_gom, r#"{"looseAfter":1}"#).unwrap();
    fs::remove_file(gom_dir.join("tofu-maintenance.json")).unwrap();
    symlink(&valid_gom, gom_dir.join("tofu-maintenance.json")).unwrap();
    assert_eq!(gom_read_record(&gom_s), Value::Null);
    fs::remove_file(gom_dir.join("tofu-maintenance.json")).unwrap();
    let gom_fifo = gom_dir.join("tofu-maintenance.json");
    make_fifo(&gom_fifo);
    let gs = gom_s.clone();
    assert_eq!(
        run_nonblocking_fifo(&gom_fifo, "gom_read_record", move || gom_read_record(&gs)),
        Value::Null
    );

    // gie_resolve_index_path, ts_admin_dir, ts_spare_head, radar_find_checkout
    let admin = dir.path().join("admin");
    let common = dir.path().join("common");
    fs::create_dir_all(&admin).unwrap();
    fs::create_dir_all(&common).unwrap();
    let co = dir.path().join("co");
    fs::create_dir_all(&co).unwrap();
    let co_s = co.to_string_lossy().into_owned();
    let real_ptr = dir.path().join("real-ptr");
    fs::write(&real_ptr, format!("gitdir: {}\n", admin.display())).unwrap();
    symlink(&real_ptr, co.join(".git")).unwrap();
    assert!(gie_resolve_index_path(&co_s, None, None, Some(&co_s)).is_err());
    assert_eq!(ts_admin_dir(&co_s), None);
    assert_eq!(radar_find_checkout(&co_s, ""), Value::Null);
    fs::remove_file(co.join(".git")).unwrap();

    let git_fifo = co.join(".git");
    make_fifo(&git_fifo);
    let c1 = co_s.clone();
    assert!(
        run_nonblocking_fifo(&git_fifo, "gie_resolve_index_path", move || {
            gie_resolve_index_path(&c1, None, None, Some(&c1))
        })
        .is_err()
    );
    let c2 = co_s.clone();
    assert_eq!(
        run_nonblocking_fifo(&git_fifo, "ts_admin_dir", move || ts_admin_dir(&c2)),
        None
    );
    let c3 = co_s.clone();
    assert_eq!(
        run_nonblocking_fifo(&git_fifo, "radar_find_checkout .git", move || {
            radar_find_checkout(&c3, "")
        }),
        Value::Null
    );

    fs::remove_file(&git_fifo).unwrap();
    fs::write(co.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
    let real_head = dir.path().join("real-head");
    fs::write(&real_head, format!("{}\n", "a".repeat(40))).unwrap();
    symlink(&real_head, admin.join("HEAD")).unwrap();
    assert_eq!(ts_spare_head(&co_s), "");
    fs::remove_file(admin.join("HEAD")).unwrap();
    let head_fifo = admin.join("HEAD");
    make_fifo(&head_fifo);
    let c4 = co_s.clone();
    assert_eq!(
        run_nonblocking_fifo(&head_fifo, "ts_spare_head", move || ts_spare_head(&c4)),
        ""
    );

    let real_cd = dir.path().join("real-cd");
    fs::write(&real_cd, format!("{}\n", common.display())).unwrap();
    symlink(&real_cd, admin.join("commondir")).unwrap();
    assert_eq!(radar_find_checkout(&co_s, ""), Value::Null);
    fs::remove_file(admin.join("commondir")).unwrap();
    let cd_fifo = admin.join("commondir");
    make_fifo(&cd_fifo);
    let c5 = co_s.clone();
    assert_eq!(
        run_nonblocking_fifo(&cd_fifo, "radar_find_checkout commondir", move || {
            radar_find_checkout(&c5, "")
        }),
        Value::Null
    );

    // ts_name_repository & ts_discover_warm_roots
    let warm_root = dir.path().join("warm-root");
    let warm_entry = warm_root.join("slot-1");
    let real_repo = dir.path().join("real-repo");
    fs::create_dir_all(&warm_entry).unwrap();
    fs::create_dir_all(&real_repo).unwrap();
    let repo_s = real_repo.to_string_lossy().into_owned();
    let repo_vt = dir.path().join("repo-vt");
    let repo_vs = dir.path().join("repo-vs");
    fs::write(&repo_vt, &repo_s).unwrap();
    fs::write(&repo_vs, b"keep-s").unwrap();
    symlink(&repo_vt, warm_entry.join(".repository")).unwrap();
    symlink(&repo_vs, warm_entry.join(".repository.sfx")).unwrap();
    assert!(ts_discover_warm_roots(&warm_root.to_string_lossy(), ".repository").is_empty());
    ts_name_repository(&warm_entry.to_string_lossy(), &repo_s, "sfx").unwrap();
    assert_eq!(fs::read(&repo_vs).unwrap(), b"keep-s");
    assert!(fs::symlink_metadata(warm_entry.join(".repository"))
        .unwrap()
        .file_type()
        .is_file());
    fs::remove_file(warm_entry.join(".repository")).unwrap();
    let rep_fifo = warm_entry.join(".repository");
    make_fifo(&rep_fifo);
    let wr_s = warm_root.to_string_lossy().into_owned();
    assert!(
        run_nonblocking_fifo(&rep_fifo, "ts_discover_warm_roots", move || {
            ts_discover_warm_roots(&wr_s, ".repository")
        })
        .is_empty()
    );
    let we_s = warm_entry.to_string_lossy().into_owned();
    let rs_clone = repo_s.clone();
    run_nonblocking_fifo(&rep_fifo, "ts_name_repository", move || {
        ts_name_repository(&we_s, &rs_clone, "sfx").unwrap()
    });
    assert!(fs::symlink_metadata(warm_entry.join(".repository"))
        .unwrap()
        .file_type()
        .is_file());

    // lv_read_observations
    let obs_dir = dir.path().join("obs");
    fs::create_dir_all(&obs_dir).unwrap();
    let real_obs = dir.path().join("real-obs.jsonl");
    fs::write(&real_obs, "{\"kind\":\"file\"}\n").unwrap();
    symlink(&real_obs, obs_dir.join("a.jsonl")).unwrap();
    assert!(lv_read_observations(&obs_dir.to_string_lossy()).is_empty());
    fs::remove_file(obs_dir.join("a.jsonl")).unwrap();
    let obs_fifo = obs_dir.join("a.jsonl");
    make_fifo(&obs_fifo);
    let od_s = obs_dir.to_string_lossy().into_owned();
    assert!(
        run_nonblocking_fifo(&obs_fifo, "lv_read_observations", move || {
            lv_read_observations(&od_s)
        })
        .is_empty()
    );

    // radar_write_json_atomic
    let rw_dir = dir.path().join("rw");
    fs::create_dir_all(&rw_dir).unwrap();
    let rw_vt = dir.path().join("rw-vt");
    let rw_vs = dir.path().join("rw-vs");
    fs::write(&rw_vt, b"keep-t").unwrap();
    fs::write(&rw_vs, b"keep-s").unwrap();
    let rw_target = rw_dir.join("writer.json");
    symlink(&rw_vt, &rw_target).unwrap();
    symlink(&rw_vs, rw_dir.join(".tmp-nonce1")).unwrap();
    radar_write_json_atomic(
        &rw_target.to_string_lossy(),
        &json!({"b": 1, "a": 2}),
        "nonce1",
    )
    .unwrap();
    assert_eq!(fs::read(&rw_vt).unwrap(), b"keep-t");
    assert_eq!(fs::read(&rw_vs).unwrap(), b"keep-s");
    assert!(fs::symlink_metadata(&rw_target)
        .unwrap()
        .file_type()
        .is_file());
    assert_eq!(fs::read_to_string(&rw_target).unwrap(), r#"{"a":2,"b":1}"#);
}

#[test]
fn rejects_oversized_delivery_verify_files() {
    use crate::tempdir_guard::TempDirGuard;
    use crate::worktree_prune::MAX_GIT_POINTER_BYTES;
    use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;

    let dir = TempDirGuard::new("del-ver-sz-").unwrap();
    let ptr_over = MAX_GIT_POINTER_BYTES as usize + 1;
    let pay_over = MAX_PAYLOAD_BYTES + 1;

    let gom_dir = dir.path().join("gom");
    fs::create_dir_all(&gom_dir).unwrap();
    let mut big = br#"{"looseAfter":1}"#.to_vec();
    big.resize(pay_over, b' ');
    fs::write(gom_dir.join("tofu-maintenance.json"), &big).unwrap();
    assert_eq!(gom_read_record(&gom_dir.to_string_lossy()), Value::Null);

    let obs_dir = dir.path().join("obs");
    fs::create_dir_all(&obs_dir).unwrap();
    big.clear();
    big.extend_from_slice(br#"{"kind":"file"}"#);
    big.resize(pay_over - 1, b' ');
    big.push(b'\n');
    fs::write(obs_dir.join("a.jsonl"), &big).unwrap();
    assert!(lv_read_observations(&obs_dir.to_string_lossy()).is_empty());

    let admin = dir.path().join("admin");
    let common = dir.path().join("common");
    let co = dir.path().join("co");
    fs::create_dir_all(&admin).unwrap();
    fs::create_dir_all(&common).unwrap();
    fs::create_dir_all(&co).unwrap();
    let co_s = co.to_string_lossy().into_owned();

    let mut ptr = format!("gitdir: {}", admin.display()).into_bytes();
    ptr.resize(ptr_over, b' ');
    fs::write(co.join(".git"), &ptr).unwrap();
    assert!(gie_resolve_index_path(&co_s, None, None, Some(&co_s)).is_err());
    assert_eq!(ts_admin_dir(&co_s), None);
    assert_eq!(radar_find_checkout(&co_s, ""), Value::Null);

    fs::write(co.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
    let mut head = "a".repeat(40).into_bytes();
    head.resize(ptr_over, b' ');
    fs::write(admin.join("HEAD"), &head).unwrap();
    assert_eq!(ts_spare_head(&co_s), "");

    let mut cd = common.to_string_lossy().as_bytes().to_vec();
    cd.resize(ptr_over, b' ');
    fs::write(admin.join("commondir"), &cd).unwrap();
    assert_eq!(radar_find_checkout(&co_s, ""), Value::Null);
}
