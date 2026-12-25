use std::collections::BTreeSet;

use serde_json::{json, Value};

use crate::test_behavior::WorkspaceGraph;

use super::planner::*;
use super::probe::*;

use crate::test_behavior::WorkspaceCrate;

pub(super) fn sample_graph() -> WorkspaceGraph {
    WorkspaceGraph::from_crates(vec![
        WorkspaceCrate {
            name: "tofu-contracts".into(),
            rel_dir: "packages/tofu-contracts".into(),
            normal_deps: vec![],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-front-host".into(),
            rel_dir: "packages/tofu-front-rs/host".into(),
            normal_deps: vec!["tofu-contracts".into()],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-core-rs".into(),
            rel_dir: "packages/tofu-core-rs".into(),
            normal_deps: vec!["tofu-contracts".into()],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-server".into(),
            rel_dir: "packages/tofu-server".into(),
            normal_deps: vec!["tofu-front-host".into(), "tofu-core-rs".into()],
            dev_deps: vec!["tofu-db".into(), "tofu-sql-authority".into()],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-sql-authority".into(),
            rel_dir: "packages/tofu-sql-authority".into(),
            normal_deps: vec![],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-harness-index".into(),
            rel_dir: "packages/tofu-harness-index".into(),
            normal_deps: vec![],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-db".into(),
            rel_dir: "packages/tofu-db".into(),
            normal_deps: vec!["tofu-contracts".into(), "tofu-harness-index".into()],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
        WorkspaceCrate {
            name: "tofu-manager".into(),
            rel_dir: "packages/tofu-manager".into(),
            normal_deps: vec![],
            dev_deps: vec![],
            test_targets: BTreeSet::new(),
        },
    ])
}

pub(super) fn healthy_live() -> LiveSnapshot {
    LiveSnapshot {
        server_up: true,
        server_pid: Some(4242),
        live_boot_id: Some("boot-healthy-1".into()),
        manager_up: true,
        running_revision: Some("a".repeat(40)),
        running_binary_sha: Some("1".repeat(64)),
        release_slot_sha: Some("1".repeat(64)),
        release_slot_verified: true,
        frontend_bundle_present: true,
        disk_frontend_manifest_sha: Some("4".repeat(64)),
        release_slot_frontend_manifest_sha: Some("4".repeat(64)),
        live_frontend_ok: true,
        live_frontend_degraded: false,
        manager_running_sha: Some("2".repeat(64)),
        manager_published_sha: Some("2".repeat(64)),
        manager_published: Some(true),
        manager_identity: Some("running".into()),
        manager_allowed_projects: Vec::new(),
        manager_source_project_path: None,
        has_slot_server: true,
        has_slot_engine: true,
        has_slot_sql_authority: true,
        has_slot_manager: true,
        has_tofu_db: true,
        tofu_db_sha: Some("6".repeat(64)),
        running_tofu_db_sha: Some("6".repeat(64)),
    }
}

#[test]
fn parse_probe_spec_handles_methods_statuses_and_json_paths() {
    let p1 = parse_probe_spec("/api/health").unwrap();
    assert_eq!(p1.method, "GET");
    assert_eq!(p1.path, "/api/health");
    assert_eq!(p1.expected_statuses, vec![200]);
    assert_eq!(p1.json_expect, None);

    let p2 = parse_probe_spec("GET:/api/v4/router/office/payroll:200,401").unwrap();
    assert_eq!(p2.method, "GET");
    assert_eq!(p2.path, "/api/v4/router/office/payroll");
    assert_eq!(p2.expected_statuses, vec![200, 401]);

    let p3 = parse_probe_spec("GET:/api/health:200=frontend.state:ready").unwrap();
    assert_eq!(
        p3.json_expect,
        Some(("frontend.state".to_owned(), "ready".to_owned()))
    );

    let patch_err = parse_probe_spec("PATCH:/api/x:200").unwrap_err();
    assert!(
        patch_err.contains("unsupported HTTP method 'PATCH'"),
        "unexpected probe method error: {patch_err}"
    );
    let path_err = parse_probe_spec("GET:no-leading-slash:200").unwrap_err();
    assert!(
        path_err.contains("path 'no-leading-slash' must start with '/'"),
        "unexpected probe path error: {path_err}"
    );
}

#[test]
fn ship_plan_selects_minimal_scope_from_cargo_graph() {
    let graph = sample_graph();
    let live = healthy_live();

    // 1. Doc-only change with verified healthy live server -> NoOp
    let docs = compute_ship_plan(
        &graph,
        &["docs/README.md".into()],
        &live,
        false,
        false,
        false,
    );
    assert_eq!(docs.mode, ShipMode::NoOp);
    assert!(!docs.build.any_rust() && !docs.build.frontend);

    // 2. Frontend-only change -> FrontendOnly (0 Rust builds, 0 restart)
    let fe = compute_ship_plan(
        &graph,
        &["frontend/src/features/world/app.ts".into()],
        &live,
        false,
        false,
        false,
    );
    assert_eq!(fe.mode, ShipMode::FrontendOnly);
    assert!(fe.build.frontend);
    assert!(!fe.build.any_rust());

    // 3. Front-host change -> Incremental server + multicall engine hardlink
    //    (zero extra cargo bin target; reuses frontend, sql_authority, tofu_db, manager).
    let host = compute_ship_plan(
        &graph,
        &["packages/tofu-front-rs/host/src/routes/router/office_payroll.rs".into()],
        &live,
        false,
        false,
        false,
    );
    assert_eq!(host.mode, ShipMode::Incremental);
    assert!(host.build.server);
    assert!(host.build.engine);
    assert!(host.build.uses_multicall_engine());
    assert!(!host.build.sql_authority);
    assert!(!host.build.tofu_db);
    assert!(!host.build.manager);
    assert!(!host.build.frontend);
    assert_eq!(host.build.built_roles(), vec!["server", "engine"]);
    assert_eq!(
        host.build.reused_roles(),
        vec!["frontend", "sql_authority", "tofu_db", "manager"]
    );
    assert_eq!(
        host.build.cargo_build_args(),
        vec![
            "build",
            "--locked",
            "--offline",
            "--release",
            "-p",
            "tofu-server",
            "--bin",
            "tofu-server",
        ]
    );

    // 3b. Direct `BuildSelection { server: true, .. }` still treats engine as
    //     multicall-refreshed (never leaving a split stale tofu-engine).
    let server_flag_only = BuildSelection {
        server: true,
        ..Default::default()
    };
    assert!(server_flag_only.uses_multicall_engine());
    assert_eq!(server_flag_only.built_roles(), vec!["server", "engine"]);
    assert!(!server_flag_only.reused_roles().contains(&"engine"));

    // 3c. TofuDB-only change -> Incremental ONLY tofu-db!
    let db_only = compute_ship_plan(
        &graph,
        &["packages/tofu-db/src/authority_gc.rs".into()],
        &live,
        false,
        false,
        false,
    );
    assert_eq!(db_only.mode, ShipMode::Incremental);
    assert!(db_only.build.tofu_db);
    assert!(!db_only.build.server && !db_only.build.engine && !db_only.build.sql_authority);
    assert!(!db_only.build.manager && !db_only.build.frontend);
    assert_eq!(db_only.build.built_roles(), vec!["tofu_db"]);
    assert_eq!(
        db_only.build.cargo_build_args(),
        vec![
            "build",
            "--locked",
            "--offline",
            "--release",
            "-p",
            "tofu-db",
            "--bin",
            "tofu-db",
        ]
    );

    // 3d. TofuDB dependency crate change -> Incremental tofu-db!
    let db_dep = compute_ship_plan(
        &graph,
        &["packages/tofu-harness-index/src/lib.rs".into()],
        &live,
        false,
        false,
        false,
    );
    assert_eq!(db_dep.mode, ShipMode::Incremental);
    assert!(db_dep.build.tofu_db);
    assert!(!db_dep.build.server && !db_dep.build.manager);

    // 4. Integration-test-only edit -> NoOp (never triggers release binary rebuild)
    let test_only = compute_ship_plan(
        &graph,
        &["packages/tofu-front-rs/host/tests/office_payroll.rs".into()],
        &live,
        false,
        false,
        false,
    );
    assert_eq!(test_only.mode, ShipMode::NoOp);

    // 5. Manager-only change -> Incremental manager only + activate_manager
    let mgr = compute_ship_plan(
        &graph,
        &["packages/tofu-manager/src/http.rs".into()],
        &live,
        false,
        false,
        false,
    );
    assert_eq!(mgr.mode, ShipMode::Incremental);
    assert!(mgr.build.manager && mgr.activate_manager);
    assert!(!mgr.build.server && !mgr.build.engine && !mgr.build.tofu_db);

    // 6. Cargo.lock change -> Full 5-binary rebuild (including tofu_db)
    let lock = compute_ship_plan(&graph, &["Cargo.lock".into()], &live, false, false, false);
    assert_eq!(lock.mode, ShipMode::Full);
    assert!(lock.build.all_rust());
    assert!(lock.build.tofu_db);

    // 7. Unverified slot with matching binaries -> ReverifyOnly (no rebuild, no restart)
    let mut unverified = live.clone();
    unverified.release_slot_verified = false;
    let rev = compute_ship_plan(&graph, &[], &unverified, false, false, false);
    assert_eq!(rev.mode, ShipMode::ReverifyOnly);
}

#[test]
fn http_chunked_decoder_parses_loopback_responses() {
    let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n7;ext=1\r\n{\"ok\": \r\n5\r\ntrue}\r\n0\r\n\r\n";
    let resp = parse_http_response(raw).unwrap();
    assert_eq!(resp.status, 200);
    let parsed: Value = serde_json::from_slice(&resp.body).unwrap();
    assert_eq!(parsed["ok"], Value::Bool(true));

    let plain = b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\n{}";
    let plain_resp = parse_http_response(plain).unwrap();
    assert_eq!(plain_resp.status, 201);
    assert_eq!(plain_resp.body, b"{}");

    let missing_sep = parse_http_response(b"HTTP/1.1 200 OK").err().unwrap();
    assert!(
        missing_sep.contains("connection closed before end of HTTP response headers"),
        "{missing_sep}"
    );
    let bad_status = parse_http_response(b"BROKEN\r\n\r\n").err().unwrap();
    assert!(
        bad_status.contains("invalid HTTP status line"),
        "{bad_status}"
    );
    let bad_cl = parse_http_response(b"HTTP/1.1 200 OK\r\nContent-Length: bad\r\n\r\n")
        .err()
        .unwrap();
    assert!(
        bad_cl.contains("invalid HTTP Content-Length header"),
        "{bad_cl}"
    );
    let bad_hex = decode_chunked_body(b"zz\r\nhi\r\n").err().unwrap();
    assert!(
        bad_hex.contains("invalid HTTP chunk size: \"zz\""),
        "{bad_hex}"
    );
    let trunc = decode_chunked_body(b"a\r\nhi").err().unwrap();
    assert!(trunc.contains("chunked"), "{trunc}");
}

#[test]
fn parse_probe_spec_loopback_url_and_json_helpers_cover_error_and_match_paths() {
    for method in ["HEAD", "POST", "PUT", "DELETE"] {
        let parsed = parse_probe_spec(&format!("{method}:/api/check:204")).unwrap();
        assert_eq!(parsed.method, method);
        assert_eq!(parsed.expected_statuses, vec![204]);
    }
    assert!(parse_probe_spec("   ")
        .unwrap_err()
        .contains("empty --probe spec"));
    assert!(parse_probe_spec("/api/health=ok")
        .unwrap_err()
        .contains("must be 'path:value'"));
    assert!(parse_probe_spec("/api/health=:true")
        .unwrap_err()
        .contains("empty JSON field path"));
    assert!(parse_probe_spec("relative-path")
        .unwrap_err()
        .contains("path must start with '/'"));
    assert!(parse_probe_spec("/api/health:99")
        .unwrap_err()
        .contains("out of 100..=599"));
    assert!(parse_probe_spec("/api/health:99999")
        .unwrap_err()
        .contains("invalid HTTP status"));

    let doc = json!({
        "ok": true,
        "flag": false,
        "empty": null,
        "count": 42,
        "nested": { "name": "tofu", "tags": ["a", "b"] }
    });
    assert!(json_value_matches(
        json_dot_lookup(&doc, "ok").unwrap(),
        "TRUE"
    ));
    assert!(json_value_matches(
        json_dot_lookup(&doc, "flag").unwrap(),
        "false"
    ));
    assert!(json_value_matches(
        json_dot_lookup(&doc, "empty").unwrap(),
        "null"
    ));
    assert!(json_value_matches(
        json_dot_lookup(&doc, "count").unwrap(),
        "42"
    ));
    assert!(json_value_matches(
        json_dot_lookup(&doc, "nested.name").unwrap(),
        "tofu"
    ));
    assert!(json_value_matches(
        json_dot_lookup(&doc, "nested.tags").unwrap(),
        "[\"a\",\"b\"]"
    ));
    assert!(json_dot_lookup(&doc, "nested.missing").is_none());

    assert_eq!(
        parse_loopback_base("http://127.0.0.1:15000/").unwrap(),
        ("127.0.0.1".to_owned(), 15000)
    );
    assert!(parse_loopback_base("https://127.0.0.1:15000")
        .unwrap_err()
        .contains("expected http://"));
    assert!(parse_loopback_base("http://127.0.0.1")
        .unwrap_err()
        .contains("missing port"));
    assert!(parse_loopback_base("http://127.0.0.1:notaport")
        .unwrap_err()
        .contains("invalid port"));
}

#[test]
fn build_selection_modes_and_remaining_ship_plan_branches() {
    let graph = sample_graph();
    let live = healthy_live();

    assert_eq!(ShipMode::NoOp.as_str(), "no-op");
    assert_eq!(ShipMode::ReverifyOnly.as_str(), "reverify-only");
    assert_eq!(ShipMode::FrontendOnly.as_str(), "frontend-only");
    assert_eq!(ShipMode::Incremental.as_str(), "incremental");
    assert_eq!(ShipMode::Full.as_str(), "full");

    let forced_fe = compute_ship_plan(&graph, &[], &live, false, true, false);
    assert_eq!(forced_fe.mode, ShipMode::FrontendOnly);
    assert_eq!(forced_fe.build.built_roles(), vec!["frontend"]);
    assert_eq!(
        forced_fe.build.reused_roles(),
        vec!["server", "engine", "sql_authority", "tofu_db", "manager"]
    );

    let forced_full = compute_ship_plan(&graph, &[], &live, true, false, true);
    assert_eq!(forced_full.mode, ShipMode::Full);
    assert!(!forced_full.build.frontend);
    assert!(forced_full.build.all_rust());
    let args = forced_full.build.cargo_build_args();
    assert!(forced_full.build.uses_multicall_engine());
    assert_eq!(
        args,
        vec![
            "build",
            "--locked",
            "--offline",
            "--release",
            "-p",
            "tofu-server",
            "--bin",
            "tofu-server",
            "-p",
            "tofu-sql-authority",
            "--bin",
            "tofu-sql-authority",
            "-p",
            "tofu-db",
            "--bin",
            "tofu-db",
            "-p",
            "tofu-manager",
            "--bin",
            "tofu-manager",
        ]
    );
    // Standalone engine-only selection still builds `tofu-engine` directly.
    let engine_only = BuildSelection {
        engine: true,
        ..Default::default()
    };
    assert!(!engine_only.uses_multicall_engine());
    assert_eq!(
        engine_only.cargo_build_args(),
        vec![
            "build",
            "--locked",
            "--offline",
            "--release",
            "-p",
            "tofu-core-rs",
            "--bin",
            "tofu-engine",
        ]
    );

    // Missing reusable release slot -> Full build
    let mut no_slot = live.clone();
    no_slot.has_slot_engine = false;
    let full_from_slot = compute_ship_plan(&graph, &[], &no_slot, false, false, false);
    assert_eq!(full_from_slot.mode, ShipMode::Full);
    assert!(full_from_slot.build.frontend);
    assert!(full_from_slot.build.tofu_db);

    let mut unknown_base = live.clone();
    unknown_base.running_revision = None;
    let no_revision = compute_ship_plan(&graph, &[], &unknown_base, false, false, false);
    assert_eq!(no_revision.mode, ShipMode::Full);
    assert_eq!(
        no_revision.build.built_roles(),
        full_from_slot.build.built_roles()
    );

    // contracts/ change builds frontend + server + engine + tofu_db (tofu-contracts dependents)
    let contract_plan = compute_ship_plan(
        &graph,
        &["contracts/api_v1.yaml".into()],
        &live,
        false,
        false,
        false,
    );
    assert_eq!(contract_plan.mode, ShipMode::Incremental);
    assert!(contract_plan.build.frontend);
    assert!(contract_plan.build.server);
    assert!(contract_plan.build.engine);
    assert!(contract_plan.build.tofu_db);
    assert!(!contract_plan.build.sql_authority);
    assert!(!contract_plan.build.manager);

    // Missing frontend bundle + missing manager slot + missing tofu-db while building sql_authority
    let mut drifted = live.clone();
    drifted.frontend_bundle_present = false;
    drifted.has_slot_manager = false;
    drifted.has_tofu_db = false;
    drifted.tofu_db_sha = None;
    drifted.manager_published_sha = None;
    let sql_plan = compute_ship_plan(
        &graph,
        &["packages/tofu-sql-authority/src/lib.rs".into()],
        &drifted,
        false,
        false,
        false,
    );
    assert_eq!(sql_plan.mode, ShipMode::Incremental);
    assert!(sql_plan.build.sql_authority);
    assert!(sql_plan.build.tofu_db);
    assert!(sql_plan.build.frontend);
    assert!(sql_plan.build.manager);
    assert!(sql_plan.activate_manager);

    // Manager drifted when slot manager exists still adds manager to Rust builds (plus multicall engine)
    let mut mgr_drift = live.clone();
    mgr_drift.manager_published_sha = Some("3".repeat(64));
    let host_drift = compute_ship_plan(
        &graph,
        &["packages/tofu-front-rs/host/src/lib.rs".into()],
        &mgr_drift,
        false,
        false,
        false,
    );
    assert_eq!(host_drift.mode, ShipMode::Incremental);
    assert!(
        host_drift.build.server
            && host_drift.build.engine
            && host_drift.build.manager
            && host_drift.activate_manager
    );

    // Live server binary mismatches slot while slot has server -> Incremental (NEVER ReverifyOnly!)
    let mut mismatch = live.clone();
    mismatch.running_binary_sha = Some("9".repeat(64));
    let mismatched = compute_ship_plan(&graph, &[], &mismatch, false, false, false);
    assert_eq!(mismatched.mode, ShipMode::Incremental);
    assert!(!mismatched.build.any_rust());

    // Dead server while slot is verified and diff is empty -> Incremental (NEVER ReverifyOnly!)
    let mut down = live.clone();
    down.server_up = false;
    let down_plan = compute_ship_plan(&graph, &[], &down, false, false, false);
    assert_eq!(down_plan.mode, ShipMode::Incremental);
    assert!(!down_plan.build.any_rust());

    // Degraded live frontend with matching live binary -> ReverifyOnly
    let mut degraded = live;
    degraded.live_frontend_degraded = true;
    let deg_plan = compute_ship_plan(&graph, &[], &degraded, false, false, false);
    assert_eq!(deg_plan.mode, ShipMode::ReverifyOnly);
}

#[test]
fn ship_plan_flags_unpublished_or_path_replaced_manager_as_drifted_when_slot_exists() {
    let graph = sample_graph();
    let live = healthy_live();

    // Baseline healthy published running manager -> NoOp, no activation.
    let ok = compute_ship_plan(&graph, &[], &live, false, false, false);
    assert_eq!(ok.mode, ShipMode::NoOp);
    assert!(!ok.activate_manager);

    // Same SHA, but running from unpublished target/release while manager-current exists -> drift.
    let mut unpublished = live.clone();
    unpublished.manager_published = Some(false);
    let unpub_plan = compute_ship_plan(&graph, &[], &unpublished, false, false, false);
    assert_eq!(unpub_plan.mode, ShipMode::Incremental);
    assert!(unpub_plan.activate_manager);
    assert!(!unpub_plan.build.manager);

    // Same SHA and published path class, but inode was replaced (path-replaced) -> drift.
    let mut replaced = live.clone();
    replaced.manager_identity = Some("path-replaced".into());
    let replaced_plan = compute_ship_plan(&graph, &[], &replaced, false, false, false);
    assert_eq!(replaced_plan.mode, ShipMode::Incremental);
    assert!(replaced_plan.activate_manager);

    // When another Rust crate changes alongside path drift, activate_manager stays true.
    let host_replaced = compute_ship_plan(
        &graph,
        &["packages/tofu-front-rs/host/src/lib.rs".into()],
        &unpublished,
        false,
        false,
        false,
    );
    assert_eq!(host_replaced.mode, ShipMode::Incremental);
    assert!(host_replaced.build.server && host_replaced.activate_manager);

    // Without manager-current slot on disk, path drift alone does not trigger manager activation
    // when running SHA is absent.
    let mut no_slot = live;
    no_slot.has_slot_manager = false;
    no_slot.manager_running_sha = None;
    no_slot.manager_published_sha = None;
    no_slot.manager_published = Some(false);
    no_slot.manager_identity = Some("path-replaced".into());
    let no_slot_plan = compute_ship_plan(&graph, &[], &no_slot, false, false, false);
    assert_eq!(no_slot_plan.mode, ShipMode::NoOp);
    assert!(!no_slot_plan.activate_manager);
}

#[test]
fn ship_plan_requires_matching_live_slot_before_frontend_only() {
    let graph = sample_graph();
    let live = healthy_live();
    let fe_only = vec!["frontend/src/features/world/app.ts".to_owned()];

    // Server down + frontend-only change must NOT pick FrontendOnly; it must
    // rebuild the frontend and republish/restart via Incremental.
    let mut down = live.clone();
    down.server_up = false;
    let down_plan = compute_ship_plan(&graph, &fe_only, &down, false, false, false);
    assert_eq!(down_plan.mode, ShipMode::Incremental);
    assert!(down_plan.build.frontend && !down_plan.build.any_rust());

    // Live binary differs from current slot + frontend-only change -> Incremental, not FrontendOnly.
    let mut mismatch = live.clone();
    mismatch.running_binary_sha = Some("9".repeat(64));
    let mismatch_plan = compute_ship_plan(&graph, &fe_only, &mismatch, false, false, false);
    assert_eq!(mismatch_plan.mode, ShipMode::Incremental);
    assert!(mismatch_plan.build.frontend && !mismatch_plan.build.any_rust());

    // Live reachable without a reported binary digest + frontend-only change -> not FrontendOnly.
    let mut missing_sha = live.clone();
    missing_sha.running_binary_sha = None;
    let missing_sha_plan = compute_ship_plan(&graph, &fe_only, &missing_sha, false, false, false);
    assert_eq!(missing_sha_plan.mode, ShipMode::Incremental);
    assert!(missing_sha_plan.build.frontend && !missing_sha_plan.build.any_rust());

    // Matching live slot + unverified receipt + frontend-only change STILL picks
    // FrontendOnly (which runs reverify after refreshing the frontend).
    let mut unverified = live.clone();
    unverified.release_slot_verified = false;
    let unverified_plan = compute_ship_plan(&graph, &fe_only, &unverified, false, false, false);
    assert_eq!(unverified_plan.mode, ShipMode::FrontendOnly);
    assert!(unverified_plan.build.frontend && !unverified_plan.build.any_rust());

    // Explicit --frontend-only still overrides automatic planning even when down.
    let forced = compute_ship_plan(&graph, &fe_only, &down, false, true, false);
    assert_eq!(forced.mode, ShipMode::FrontendOnly);
    assert!(forced.build.frontend);
}

#[test]
fn ship_plan_rebuilds_frontend_when_disk_manifest_differs_from_release_slot() {
    let graph = sample_graph();
    let live = healthy_live();
    let rust_only = vec!["packages/tofu-front-rs/host/src/lib.rs".to_owned()];
    let fe_only = vec!["frontend/src/features/world/app.ts".to_owned()];

    // 1. Stale disk manifest vs unverified release slot receipt on Rust-only ship -> rebuild FE.
    let mut stale = live.clone();
    stale.release_slot_verified = false;
    stale.release_slot_frontend_manifest_sha = Some("4".repeat(64));
    stale.disk_frontend_manifest_sha = Some("9".repeat(64));
    let stale_plan = compute_ship_plan(&graph, &rust_only, &stale, false, false, false);
    assert_eq!(stale_plan.mode, ShipMode::Incremental);
    assert!(stale_plan.build.frontend);
    assert!(
        stale_plan.reasons.iter().any(|r| r.contains("differs")),
        "expected mismatch reason, got {:?}",
        stale_plan.reasons
    );

    // 2. skip_frontend still skips even on mismatch.
    let skipped = compute_ship_plan(&graph, &rust_only, &stale, false, false, true);
    assert!(!skipped.build.frontend);

    // 3. Unreadable/missing disk digest when receipt records a digest -> rebuild FE.
    let mut unreadable_disk = stale.clone();
    unreadable_disk.disk_frontend_manifest_sha = None;
    let unreadable_plan =
        compute_ship_plan(&graph, &rust_only, &unreadable_disk, false, false, false);
    assert!(unreadable_plan.build.frontend);

    // 4. Matching digests on an unverified slot keep frontend reused and preserve
    //    ReverifyOnly (empty diff) and FrontendOnly (FE-only diff).
    let mut matching = live.clone();
    matching.release_slot_verified = false;
    let reuse_plan = compute_ship_plan(&graph, &rust_only, &matching, false, false, false);
    assert_eq!(reuse_plan.mode, ShipMode::Incremental);
    assert!(!reuse_plan.build.frontend);
    let rev_plan = compute_ship_plan(&graph, &[], &matching, false, false, false);
    assert_eq!(rev_plan.mode, ShipMode::ReverifyOnly);
    assert!(!rev_plan.build.frontend);
    let fe_plan = compute_ship_plan(&graph, &fe_only, &matching, false, false, false);
    assert_eq!(fe_plan.mode, ShipMode::FrontendOnly);
    assert!(fe_plan.build.frontend);

    // 5. Unverified slot with missing receipt digest:
    //    - empty diff + matching live slot stays ReverifyOnly (no rebuild)
    //    - FE-only diff + matching live slot stays FrontendOnly
    //    - Rust change or mismatched live slot rebuilds FE when disk digest is missing,
    //      while a present disk digest without a receipt digest keeps frontend reused.
    let mut no_receipt_none = live.clone();
    no_receipt_none.release_slot_verified = false;
    no_receipt_none.release_slot_frontend_manifest_sha = None;
    no_receipt_none.disk_frontend_manifest_sha = None;

    let rev_none = compute_ship_plan(&graph, &[], &no_receipt_none, false, false, false);
    assert_eq!(rev_none.mode, ShipMode::ReverifyOnly);
    assert!(!rev_none.build.frontend);
    let fe_none = compute_ship_plan(&graph, &fe_only, &no_receipt_none, false, false, false);
    assert_eq!(fe_none.mode, ShipMode::FrontendOnly);
    assert!(fe_none.build.frontend);
    let rust_none = compute_ship_plan(&graph, &rust_only, &no_receipt_none, false, false, false);
    assert_eq!(rust_none.mode, ShipMode::Incremental);
    assert!(rust_none.build.frontend);
    let mut mismatch_none = no_receipt_none;
    mismatch_none.running_binary_sha = Some("8".repeat(64));
    let restart_none = compute_ship_plan(&graph, &[], &mismatch_none, false, false, false);
    assert_eq!(restart_none.mode, ShipMode::Incremental);
    assert!(restart_none.build.frontend);

    let mut no_receipt_some = live.clone();
    no_receipt_some.release_slot_verified = false;
    no_receipt_some.release_slot_frontend_manifest_sha = None;
    no_receipt_some.disk_frontend_manifest_sha = Some("4".repeat(64));
    let rust_some = compute_ship_plan(&graph, &rust_only, &no_receipt_some, false, false, false);
    assert_eq!(rust_some.mode, ShipMode::Incremental);
    assert!(!rust_some.build.frontend);
    let mut mismatch_some = no_receipt_some;
    mismatch_some.running_binary_sha = Some("8".repeat(64));
    let restart_some = compute_ship_plan(&graph, &[], &mismatch_some, false, false, false);
    assert_eq!(restart_some.mode, ShipMode::Incremental);
    assert!(!restart_some.build.frontend);
}

#[test]
fn ship_plan_rebuilds_consumers_for_compiled_in_lib_and_embedded_assets() {
    use std::path::Path;

    let live = healthy_live();
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("repo root");
    let real_graph =
        crate::test_behavior::load_workspace_graph(repo_root).expect("load workspace graph");

    // 1. `lib/model_info/data/openai.json` is included into `tofu-front-host` -> rebuilds server + engine.
    let recipe_plan = compute_ship_plan(
        &real_graph,
        &["lib/model_info/data/openai.json".into()],
        &live,
        false,
        false,
        false,
    );
    assert_eq!(recipe_plan.mode, ShipMode::Incremental);
    assert!(recipe_plan.build.server && recipe_plan.build.engine);

    // 2. `lib/model_info/media_model_facts.json` is included into `tofu-media-studio` & `tofu-model-routing`.
    let facts_plan = compute_ship_plan(
        &real_graph,
        &["lib/model_info/media_model_facts.json".into()],
        &live,
        false,
        false,
        false,
    );
    assert_eq!(facts_plan.mode, ShipMode::Incremental);
    assert!(facts_plan.build.server && facts_plan.build.engine);

    // 3. `lib/motion_video/vendor/gsap-3.14.2.min.js` is included into `tofu-media-studio`.
    let motion_plan = compute_ship_plan(
        &real_graph,
        &["lib/motion_video/vendor/gsap-3.14.2.min.js".into()],
        &live,
        false,
        false,
        false,
    );
    assert_eq!(motion_plan.mode, ShipMode::Incremental);
    assert!(motion_plan.build.server && motion_plan.build.engine);

    // 4. `frontend/src/i18n/languages.json` is embedded in `tofu-contracts` -> MUST NOT be FrontendOnly!
    //    Because every runtime crate depends on `tofu-contracts` AND frontend changes, all 5 binaries + FE rebuild (Full).
    let lang_plan = compute_ship_plan(
        &real_graph,
        &["frontend/src/i18n/languages.json".into()],
        &live,
        false,
        false,
        false,
    );
    assert_eq!(lang_plan.mode, ShipMode::Full);
    assert!(
        lang_plan.build.frontend
            && lang_plan.build.server
            && lang_plan.build.engine
            && lang_plan.build.sql_authority
            && lang_plan.build.tofu_db
            && lang_plan.build.manager
    );

    // 5. `static/icons/tofu.ico` is embedded in `tofu-front-host` -> MUST NOT be NoOp!
    let icon_plan = compute_ship_plan(
        &real_graph,
        &["static/icons/tofu.ico".into()],
        &live,
        false,
        false,
        false,
    );
    assert_eq!(icon_plan.mode, ShipMode::Incremental);
    assert!(icon_plan.build.server && icon_plan.build.engine);

    // 6. Self-check: every `include_str!`/`include_bytes!` under `packages/` that references
    //    `lib/...` MUST map to a non-empty consumer list in `compiled_in_lib_crates`.
    let out = std::process::Command::new("git")
        .args([
            "-C",
            &repo_root.to_string_lossy(),
            "grep",
            "-n",
            "-E",
            r#"include_(str|bytes)!\([^)]*lib/"#,
            "packages/",
        ])
        .output()
        .expect("git grep lib/ includes");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut checked = 0usize;
    for line in stdout.lines() {
        if let Some(pos) = line.find("lib/") {
            let tail = &line[pos..];
            if let Some(end) = tail.find('"') {
                let asset = &tail[..end];
                checked += 1;
                assert!(
                    !compiled_in_lib_crates(asset).is_empty(),
                    "embedded asset '{asset}' in `{line}` is missing from ship::planner::compiled_in_lib_crates"
                );
            }
        }
    }
    assert!(
        checked >= 5,
        "expected at least 5 compiled-in lib/ includes, found {checked}"
    );
}

#[test]
fn ship_plan_recognizes_settings_panels_styles_and_frontend_build_scripts_as_frontend_paths() {
    let graph = sample_graph();
    let live = healthy_live();

    for path in [
        "static/settings_panels/general.html",
        "static/styles.css",
        "static/project-integration.css",
        "scripts/compose_frontend_runtime.mjs",
        "scripts/compose_frontend_styles.mjs",
        "scripts/build_frontend.mjs",
        "scripts/gen_i18n_contract.mjs",
        "scripts/frontend_vendor_assets.mjs",
        "scripts/compose_settings_panels.mjs",
    ] {
        assert!(
            is_frontend_path(path),
            "expected is_frontend_path({path:?}) == true"
        );
        let plan = compute_ship_plan(&graph, &[path.to_owned()], &live, false, false, false);
        assert_eq!(
            plan.mode,
            ShipMode::FrontendOnly,
            "{path} should trigger FrontendOnly ship mode, not {:?}",
            plan.mode
        );
        assert!(
            plan.build.frontend && !plan.build.any_rust(),
            "{path} should rebuild frontend only; got {:?}",
            plan.build
        );
    }

    // Non-frontend scripts must NOT trigger a frontend rebuild.
    assert!(!is_frontend_path("scripts/deploy_local.sh"));
    assert!(!is_frontend_path("scripts/check_chassis_guardrails.mjs"));
}
