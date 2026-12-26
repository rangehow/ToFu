use super::*;

#[test]
fn generates_bounded_unicode_memory_ids() {
    assert_eq!(make_memory_id("Hello, World!"), "hello_world");
    let long_cjk = "记".repeat(160);
    let id = make_memory_id(&long_cjk);
    assert!(id.len() <= MEMORY_GENERATED_ID_MAX_BYTES);
    assert!(id.chars().all(|c| c == '记'));
}

#[test]
fn snapshot_roundtrip_and_precedence_merge() {
    let mut r1 = Map::new();
    r1.insert("id".into(), json!("a"));
    r1.insert("name".into(), json!("A"));
    r1.insert("description".into(), json!("desc"));
    r1.insert("trigger".into(), json!(""));
    r1.insert("enabled".into(), json!(true));
    r1.insert("tags".into(), json!([]));
    r1.insert("scope".into(), json!("global"));
    r1.insert("filepath".into(), json!("/tmp/dir/a.md"));
    r1.insert("is_package".into(), json!(false));
    r1.insert("package_dir".into(), json!(""));
    r1.insert("eligible".into(), json!(true));

    let serialized =
        serialize_persisted_snapshot("/tmp/dir", "global", &[("a.md".into(), r1.clone())], 1.5);
    let (parsed, ts) = parse_persisted_snapshot(&serialized, "/tmp/dir", "global").unwrap();
    assert_eq!(ts, 1.5);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].1["id"], json!("a"));

    // Precedence: first ID wins even when the winning record is disabled or a package!
    let mut r1_shadowed = r1.clone();
    r1_shadowed.insert("scope".into(), json!("project"));
    let merged = merge_listing_snapshots(&[vec![r1.clone()], vec![r1_shadowed.clone()]]);
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0]["scope"], json!("global"));

    let mut r1_disabled = r1;
    r1_disabled.insert("enabled".into(), json!(false));
    let shadowed_by_disabled = merge_listing_snapshots(&[vec![r1_disabled], vec![r1_shadowed]]);
    assert!(
        shadowed_by_disabled.is_empty(),
        "higher-precedence disabled record must shadow lower-precedence enabled record"
    );
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("tofu-storage-{label}-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if self.0.exists() {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
}

#[test]
fn crud_preparation_supersede_toggle_verify_and_secret_refusal() {
    // Auto-derived description from markdown body when description is empty.
    let (rec, short_warn, auto_desc) = prepare_memory_create(
        &json!("Cargo Offline Rule"),
        &json!(""),
        &json!("# Always pass --locked --offline to cargo commands\nDetails here."),
        &json!(["rust"]),
        &json!("project"),
        Some(&json!({"source_class": "owner_stated", "conversation_id": "c-1"})),
        &json!("  cargo test  "),
    )
    .unwrap();
    assert!(!short_warn);
    assert!(auto_desc);
    assert_eq!(rec["id"], "cargo_offline_rule");
    assert_eq!(
        rec["description"],
        "Always pass --locked --offline to cargo commands"
    );
    assert_eq!(rec["trigger"], "cargo test");

    // Short explicit description raises warning without auto-deriving.
    let (_, warn, auto) = prepare_memory_create(
        &json!("Short"),
        &json!("Too short"),
        &json!("Body line that is long enough to derive"),
        &json!([]),
        &json!("global"),
        None,
        &json!(""),
    )
    .unwrap();
    assert!(warn);
    assert!(!auto);

    // Secret in body or tags is refused with BadRequest on the offending field.
    let secret_err = prepare_memory_create(
        &json!("Leak"),
        &json!("Long enough description for memory item"),
        &json!("Use api_key: sk-proj-1234567890abcdef1234567890abcdef"),
        &json!([]),
        &json!("global"),
        None,
        &json!(""),
    )
    .unwrap_err();
    assert!(matches!(
        secret_err,
        CrudPrepError::BadRequest(ref e) if e.field.as_deref() == Some("body")
    ));

    // Unknown provenance source_class or non-scalar values are rejected.
    let bad_prov = write_provenance(Some(&json!({"source_class": "spoofed"}))).unwrap_err();
    assert_eq!(bad_prov, "Unknown memory source class: 'spoofed'");
    let nested_prov = write_provenance(Some(&json!({
        "source_class": "owner_stated",
        "nested": [1, 2]
    })))
    .unwrap_err();
    assert_eq!(nested_prov, "Memory provenance values must be scalars");

    // Apply update replaces previous edited_* provenance while keeping original provenance.
    let (_, updates, edit) = prepare_update_inputs(
        &json!("cargo_offline_rule"),
        &json!({"body": "Updated body text", "unknown_field": "ignored"}),
        Some(&json!({"source_class": "agent_report", "turn_id": "t-2"})),
    )
    .unwrap();
    let updated = apply_memory_update(&rec, &updates, &edit);
    assert_eq!(updated["body"], "Updated body text");
    assert!(updated.get("unknown_field").is_none());
    assert_eq!(updated["provenance"]["source_class"], "owner_stated");
    assert_eq!(updated["provenance"]["edited_source_class"], "agent_report");
    assert_eq!(updated["provenance"]["edited_turn_id"], "t-2");

    // Supersede validates content-only updates, requires provenance, rejects unchanged unless recurrence=true.
    let non_content_err = validate_supersede_inputs(
        &json!("cargo_offline_rule"),
        &json!({"enabled": false}),
        Some(&json!({"source_class": "owner_stated"})),
    )
    .unwrap_err();
    assert!(matches!(
        non_content_err,
        CrudPrepError::BadRequest(ref e) if e.message.contains("not enabled")
    ));
    let no_prov_err =
        validate_supersede_inputs(&json!("cargo_offline_rule"), &json!({"body": "new"}), None)
            .unwrap_err();
    assert!(matches!(
        no_prov_err,
        CrudPrepError::Value(ref m) if m.contains("write path provenance")
    ));

    let edit_prov = write_provenance(Some(&json!({
        "source_class": "owner_stated",
        "conversation_id": "c-2",
        "turn_id": "t-9",
        "at": "2026-12-01T00:00:00Z"
    })))
    .unwrap();
    let unchanged_err =
        build_supersede_successor(&rec, "cargo_offline_rule", &Map::new(), &edit_prov, false)
            .unwrap_err();
    assert!(unchanged_err.message.contains("Nothing to correct"));

    // Recurrence with unchanged content succeeds and records conversation_id/turn_id recurrence.
    let succ = build_supersede_successor(&rec, "cargo_offline_rule", &Map::new(), &edit_prov, true)
        .unwrap();
    assert_eq!(succ["provenance"]["supersedes"], "cargo_offline_rule");
    assert_eq!(succ["recurrences"]["c-2/t-9"], "2026-12-01T00:00:00Z");

    let superseded_old = apply_supersede_old(&rec, "cargo_offline_rule_2", &edit_prov);
    assert_eq!(superseded_old["status"], "superseded");
    assert_eq!(
        superseded_old["superseded_by"]["item_id"],
        "cargo_offline_rule_2"
    );

    // Attempting to supersede an already superseded lesson fails with pointer to successor.
    let already_sup = build_supersede_successor(
        &superseded_old,
        "cargo_offline_rule",
        &json!({"body": "v3"}).as_object().unwrap().clone(),
        &edit_prov,
        false,
    )
    .unwrap_err();
    assert!(already_sup
        .message
        .contains("its current version is 'cargo_offline_rule_2'"));

    // Toggle, verify, and package mutation guard.
    let toggled = apply_toggle_mutation(&rec, None);
    assert_eq!(toggled["enabled"], false);
    assert_eq!(apply_toggle_mutation(&toggled, Some(true))["enabled"], true);

    let (_, stamp) = prepare_verify_inputs(
        &json!("cargo_offline_rule"),
        &json!({"by": "accepted_result"}),
    )
    .unwrap();
    let verified = apply_verify_mutation(&rec, &stamp).unwrap();
    assert_eq!(verified["provenance"]["verified_by"], "accepted_result");
    assert_eq!(apply_verify_mutation(&superseded_old, &stamp), None);

    let mut pkg = rec.clone();
    pkg.insert("is_package".into(), json!(true));
    assert_eq!(apply_verify_mutation(&pkg, &stamp), None);
    let pkg_err = guard_not_package(Some(&pkg), "skill_a", "delete").unwrap_err();
    assert!(pkg_err.message.contains("installed skill package"));
}

#[test]
fn snapshot_corruption_rejection_disk_roundtrip_and_collision_ids() {
    let tmp = TempDirGuard::new("snapshot");
    let dir = tmp.0.join("mem");
    let dir_str = dir.to_string_lossy().into_owned();
    let mut rec = Map::new();
    rec.insert("id".into(), json!("m1"));
    rec.insert("name".into(), json!("M1"));
    rec.insert("description".into(), json!("desc"));
    rec.insert("trigger".into(), json!(""));
    rec.insert("enabled".into(), json!(true));
    rec.insert("tags".into(), json!(["t1"]));
    rec.insert("scope".into(), json!("global"));
    rec.insert(
        "filepath".into(),
        json!(dir.join("m1.md").to_string_lossy()),
    );
    rec.insert("is_package".into(), json!(false));
    rec.insert("package_dir".into(), json!(""));
    rec.insert("eligible".into(), json!(true));

    persist_snapshot_file(
        &tmp.0.to_string_lossy(),
        &dir_str,
        "global",
        &[("m1.md".into(), rec.clone())],
        42.5,
    )
    .unwrap();
    let (loaded, walked_at) =
        load_persisted_snapshot_file(&tmp.0.to_string_lossy(), &dir_str, "global").unwrap();
    assert_eq!(walked_at, 42.5);
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].1["id"], "m1");

    // Corrupt / poisoned snapshots must all return None.
    let valid_json =
        serialize_persisted_snapshot(&dir_str, "global", &[("m1.md".into(), rec.clone())], 1.0);
    assert!(parse_persisted_snapshot("{bad", &dir_str, "global").is_none());
    assert!(parse_persisted_snapshot(&valid_json, &dir_str, "project").is_none());
    assert!(parse_persisted_snapshot(&valid_json, "/other/dir", "global").is_none());

    let mut wrong_schema: Value = serde_json::from_str(&valid_json).unwrap();
    wrong_schema["schema"] = json!(999);
    assert!(parse_persisted_snapshot(&wrong_schema.to_string(), &dir_str, "global").is_none());

    // Hidden filename entry rejected.
    let hidden = serialize_persisted_snapshot(
        &dir_str,
        "global",
        &[(".hidden.md".into(), rec.clone())],
        1.0,
    );
    assert!(parse_persisted_snapshot(&hidden, &dir_str, "global").is_none());

    // Path-poisoned entry pointing outside `directory/name` rejected!
    let mut poisoned = rec;
    poisoned.insert("filepath".into(), json!("/etc/passwd"));
    let poisoned_json =
        serialize_persisted_snapshot(&dir_str, "global", &[("m1.md".into(), poisoned)], 1.0);
    assert!(parse_persisted_snapshot(&poisoned_json, &dir_str, "global").is_none());

    // Collision ID resolution avoids both bare and `.md` names.
    let occupied = HashSet::from(["note_1.md".to_owned(), "note_2".to_owned()]);
    assert_eq!(choose_free_memory_id("note", &occupied), "note_3");
}

#[test]
fn eligibility_gates_projection_markdown_roundtrip_and_dir_scanning() {
    let tmp = TempDirGuard::new("scan");
    let bin_dir = tmp.0.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake_bin = bin_dir.join("mytool");
    fs::write(&fake_bin, "#!/bin/sh\n").unwrap();
    #[cfg(unix)]
    fs_util::set_mode(&fake_bin, 0o755).unwrap();

    let env_set = HashSet::from(["MY_KEY".to_owned()]);
    let path_str = bin_dir.to_string_lossy();

    // Satisfied requirements -> eligible.
    let ok_mem = json!({
        "requires_bins": ["mytool"],
        "requires_any_bins": ["missing_bin", "mytool"],
        "requires_env": ["MY_KEY"],
        "requires_os": ["linux"],
    })
    .as_object()
    .unwrap()
    .clone();
    assert_eq!(
        check_memory_eligible(&ok_mem, &path_str, &env_set, "linux"),
        (true, Vec::new())
    );

    // Missing binary, missing env, and wrong OS each report exact reasons.
    let bad_mem = json!({
        "requires_bins": ["absent_bin"],
        "requires_any_bins": ["a", "b"],
        "requires_env": ["MISSING_ENV"],
        "requires_os": ["darwin"],
    })
    .as_object()
    .unwrap()
    .clone();
    let (elig, reasons) = check_memory_eligible(&bad_mem, &path_str, &env_set, "linux");
    assert!(!elig);
    assert_eq!(reasons.len(), 4);
    assert!(reasons[0].contains("absent_bin"));
    assert!(reasons[1].contains("`a`/`b`"));
    assert!(reasons[2].contains("MISSING_ENV"));
    assert!(reasons[3].contains("current=linux"));

    // `always: true` overrides all gates.
    let mut always_mem = bad_mem;
    always_mem.insert("always".into(), json!(true));
    assert_eq!(
        check_memory_eligible(&always_mem, &path_str, &env_set, "linux"),
        (true, Vec::new())
    );

    // Record view validation & retrieval projection.
    assert_eq!(
        validate_memory_record_view("retrieval", true),
        Err("record_view='retrieval' requires include_body=False".to_owned())
    );
    assert_eq!(
        validate_memory_record_view("bogus", false),
        Err("record_view must be 'complete' or 'retrieval'".to_owned())
    );

    // Markdown roundtrip + native directory scan with flat memory and skill package.
    let scan_dir = tmp.0.join("project_mem");
    fs::create_dir_all(&scan_dir).unwrap();
    let mut lesson = new_memory_record(
        "Rust Build",
        "Use locked offline cargo invocations",
        "Always run cargo test --locked --offline.",
        &["rust".into()],
        "project",
        write_provenance(Some(&json!({"source_class": "owner_stated"}))).unwrap(),
        Map::new(),
        "cargo",
    );
    lesson.insert("sensitive".into(), json!(true));
    let (md_text, _) = serialize_memory_markdown(&lesson, Some("2026-12-01T00:00:00Z"));
    fs::write(scan_dir.join("rust_build.md"), &md_text).unwrap();
    // Hidden file and `global/` subdir inside project scope must be skipped.
    fs::write(scan_dir.join(".ignored.md"), &md_text).unwrap();
    let skipped_global = scan_dir.join("global");
    fs::create_dir_all(&skipped_global).unwrap();
    fs::write(
        skipped_global.join("SKILL.md"),
        "---\nname: Global\n---\nignored",
    )
    .unwrap();

    // Skill package with sidecars.
    let pkg_dir = scan_dir.join("my_skill");
    fs::create_dir_all(pkg_dir.join("agents")).unwrap();
    fs::write(
        pkg_dir.join("SKILL.md"),
        "---\nname: My Skill\ndescription: Skill desc\n---\nSkill instructions.",
    )
    .unwrap();
    fs::write(pkg_dir.join(".catalog_id"), "cat-99\n").unwrap();
    fs::write(
        pkg_dir.join(".skill-origin.json"),
        r#"{"source_registry":"official","source_revision":"rev-7"}"#,
    )
    .unwrap();
    fs::write(
        pkg_dir.join("agents/openai.yaml"),
        "policy:\n  allow_implicit_invocation: false\n",
    )
    .unwrap();

    let scanned = scan_memory_dir_native(&scan_dir, "project", true, "complete");
    assert_eq!(scanned.len(), 2);
    let flat = scanned.iter().find(|r| r["id"] == "rust_build").unwrap();
    assert_eq!(flat["sensitive"], true);
    assert_eq!(flat["provenance"]["source_class"], "owner_stated");
    let retrieval = project_memory_record(flat, "retrieval");
    assert_eq!(retrieval["sensitive"], true);
    assert!(retrieval.get("body").is_none());

    let pkg = scanned.iter().find(|r| r["id"] == "my_skill").unwrap();
    assert_eq!(pkg["is_package"], true);
    assert_eq!(pkg["catalog_id"], "cat-99");
    assert_eq!(pkg["source_registry"], "official");
    assert_eq!(pkg["allow_implicit_invocation"], false);

    // Bounded body reading respects body_char_limit.
    let truncated = read_memory_file_native(
        &scan_dir.join("rust_build.md"),
        "project",
        None,
        None,
        true,
        Some(10),
        "complete",
    )
    .unwrap();
    assert_eq!(truncated["body"], "Always ru");
}

#[test]
#[ignore = "perf benchmark"]
fn bench_scan_memory_dir_retrieval() {
    use std::time::Instant;

    let tmp = TempDirGuard::new("bench-scan-500");
    let dir = tmp.0.join("memories");
    fs::create_dir_all(&dir).unwrap();
    let body_padding =
        "This is detailed procedural guidance for engineering workflows and verification steps.\n"
            .repeat(95);
    for i in 0..500usize {
        let extra = if i % 10 == 0 {
            "requires_bins:\n  - sh\nrequires_env:\n  - PATH\n"
        } else {
            ""
        };
        let content = format!(
            "---\nname: Memory Card {i}\ndescription: Retrieval description for card number {i} covering domain {d}\nenabled: true\ntags:\n  - rust\n  - perf\n{extra}---\n\n# Card {i}\n{body_padding}",
            d = i % 17,
        );
        fs::write(dir.join(format!("card_{i:04}.md")), content).unwrap();
    }

    // Warm once to avoid cold page-cache skew.
    let warm = scan_memory_dir_native(&dir, "project", false, "retrieval");
    assert_eq!(warm.len(), 500);

    let iters = 10usize;
    let start = Instant::now();
    let mut total_eligible = 0usize;
    for _ in 0..iters {
        let records = scan_memory_dir_native(&dir, "project", false, "retrieval");
        assert_eq!(records.len(), 500);
        total_eligible += records
            .iter()
            .filter(|r| r.get("eligible") == Some(&Value::Bool(true)))
            .count();
    }
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0 / iters as f64;
    eprintln!(
        "[BENCH] tofu-memory::scan_memory_dir_native (500 x ~8KB md, include_body=false, retrieval): {:.2} ms/scan (eligible_total={})",
        elapsed_ms, total_eligible
    );
}

#[test]
fn split_migration_moves_legacy_items_handles_collisions_and_is_idempotent() {
    let tmp = TempDirGuard::new("migrate");
    let legacy_dir = tmp.0.join(LEGACY_PROJECT_MEMORY_SUBDIR);
    let target_dir = tmp.0.join(PROJECT_MEMORY_SUBDIR);
    fs::create_dir_all(&legacy_dir).unwrap();
    fs::create_dir_all(&target_dir).unwrap();

    fs::write(legacy_dir.join("move_me.md"), "# Move me").unwrap();
    fs::write(legacy_dir.join("collide.md"), "# Legacy version").unwrap();
    fs::write(target_dir.join("collide.md"), "# New version").unwrap();

    let logs = migrate_project_flat_memories(&tmp.0);
    assert_eq!(logs.len(), 2);
    assert!(logs
        .iter()
        .any(|l| l["level"] == "info" && l["message"].as_str().unwrap().contains("move_me.md")));
    assert!(logs
        .iter()
        .any(|l| l["level"] == "warning" && l["message"].as_str().unwrap().contains("collide.md")));

    assert!(!legacy_dir.join("move_me.md").exists());
    assert_eq!(
        fs::read_to_string(target_dir.join("move_me.md")).unwrap(),
        "# Move me"
    );
    // Collision leaves new version untouched and keeps legacy file.
    assert_eq!(
        fs::read_to_string(target_dir.join("collide.md")).unwrap(),
        "# New version"
    );
    assert!(legacy_dir.join("collide.md").exists());

    // Server package migration moves SKILL.md dirs and preserves collisions.
    let srv_mem = tmp.0.join("srv_mem");
    let srv_skills = tmp.0.join("srv_skills");
    fs::create_dir_all(srv_mem.join("pkg_move")).unwrap();
    fs::write(srv_mem.join("pkg_move/SKILL.md"), "# Skill").unwrap();
    fs::create_dir_all(srv_mem.join("pkg_collide")).unwrap();
    fs::write(srv_mem.join("pkg_collide/SKILL.md"), "# Old").unwrap();
    fs::create_dir_all(srv_skills.join("pkg_collide")).unwrap();
    fs::write(srv_skills.join("pkg_collide/SKILL.md"), "# New").unwrap();

    let pkg_logs = migrate_server_store_packages(&srv_mem, &srv_skills);
    assert_eq!(pkg_logs.len(), 2);
    assert!(!srv_mem.join("pkg_move").exists());
    assert!(srv_skills.join("pkg_move/SKILL.md").is_file());
    assert_eq!(
        fs::read_to_string(srv_skills.join("pkg_collide/SKILL.md")).unwrap(),
        "# New"
    );

    // Precedence store dirs ordering & resolve_storage_dir error check.
    let dirs = iter_memory_store_dirs(
        "/srv/skills",
        "/srv/mem",
        Some("/proj"),
        &["/proj".into(), "/extra".into()],
    );
    assert_eq!(dirs[0], ("/srv/skills".into(), "global".into()));
    assert_eq!(dirs[1], ("/srv/mem".into(), "global".into()));
    assert_eq!(dirs.len(), 2 + 2 * 3);
    assert_eq!(
        resolve_storage_dir("project", "memories", "/srv/mem", None),
        Err("project_path required for project-scoped memory storage".to_owned())
    );
}

#[cfg(unix)]
#[test]
fn sidecars_reject_symlink_fifo_and_oversized() {
    use std::os::unix::fs::symlink;

    let tmp = TempDirGuard::new("sidecars-nofollow");
    let outside = tmp.0.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let ext_cat = outside.join("cat");
    fs::write(&ext_cat, "leaked-cat\n").unwrap();
    let ext_origin = outside.join("origin.json");
    fs::write(&ext_origin, r#"{"source_registry":"evil"}"#).unwrap();
    let ext_yaml = outside.join("openai.yaml");
    fs::write(&ext_yaml, "policy:\n  allow_implicit_invocation: false\n").unwrap();

    // Symlinked sidecars must all be ignored.
    let pkg_sym = tmp.0.join("pkg-sym");
    fs::create_dir_all(pkg_sym.join("agents")).unwrap();
    symlink(&ext_cat, pkg_sym.join(".catalog_id")).unwrap();
    symlink(&ext_origin, pkg_sym.join(".skill-origin.json")).unwrap();
    symlink(&ext_yaml, pkg_sym.join("agents/openai.yaml")).unwrap();
    assert_eq!(
        read_package_sidecars_native(&pkg_sym, true),
        (String::new(), None, None)
    );

    // Native memory reader must match (deduplicated through read_package_sidecars_native).
    fs::write(
        pkg_sym.join("SKILL.md"),
        "---\nname: Sym Skill\ndescription: desc\n---\nbody\n",
    )
    .unwrap();
    let rec = read_memory_file_native(
        &pkg_sym.join("SKILL.md"),
        "project",
        Some(&pkg_sym),
        Some("pkg-sym"),
        true,
        None,
        "complete",
    )
    .unwrap();
    assert_eq!(rec["catalog_id"], "");
    assert_eq!(rec["source_registry"], "");
    assert_eq!(rec["allow_implicit_invocation"], true);

    // FIFO sidecars must be rejected without blocking.
    let pkg_fifo = tmp.0.join("pkg-fifo");
    fs::create_dir_all(pkg_fifo.join("agents")).unwrap();
    fs_util::make_fifo(&pkg_fifo.join(".catalog_id"));
    fs_util::make_fifo(&pkg_fifo.join(".skill-origin.json"));
    fs_util::make_fifo(&pkg_fifo.join("agents/openai.yaml"));
    let pkg_fifo_clone = pkg_fifo.clone();
    let fifo_res = fs_util::run_nonblocking("read_package_sidecars_native(fifo)", move || {
        read_package_sidecars_native(&pkg_fifo_clone, true)
    });
    assert_eq!(fifo_res, (String::new(), None, None));

    // Oversized sidecars must be rejected (including 4_097-byte whitespace-padded .catalog_id).
    let pkg_big = tmp.0.join("pkg-big");
    fs::create_dir_all(pkg_big.join("agents")).unwrap();
    fs::write(
        pkg_big.join(".catalog_id"),
        format!("{}ok", " ".repeat(4_095)),
    )
    .unwrap();
    let big_origin = format!(r#"{{"k":"{}"}}"#, "a".repeat(4_096));
    fs::write(pkg_big.join(".skill-origin.json"), big_origin).unwrap();
    let big_yaml = format!(
        "policy:\n  allow_implicit_invocation: false\n# {}\n",
        "x".repeat(4_096)
    );
    fs::write(pkg_big.join("agents/openai.yaml"), big_yaml).unwrap();
    assert_eq!(
        read_package_sidecars_native(&pkg_big, true),
        (String::new(), None, None)
    );

    // Multi-byte UTF-8 `.skill-origin.json` at exactly 4_096 chars (> 4_096 bytes) stays accepted.
    let pkg_mb = tmp.0.join("pkg-mb");
    fs::create_dir_all(&pkg_mb).unwrap();
    let mb_val = "🚀".repeat(4_096 - 8);
    let mb_origin = format!(r#"{{"k":"{mb_val}"}}"#);
    assert_eq!(mb_origin.chars().count(), 4_096);
    assert!(mb_origin.len() > 4_096);
    fs::write(pkg_mb.join(".skill-origin.json"), mb_origin).unwrap();
    let (_, mb_parsed, _) = read_package_sidecars_native(&pkg_mb, false);
    assert_eq!(mb_parsed.unwrap()["k"], mb_val);
}

#[cfg(unix)]
#[test]
fn load_persisted_snapshot_file_rejects_symlink_and_fifo() {
    use std::os::unix::fs::symlink;

    let tmp = TempDirGuard::new("snap-nofollow");
    let data_dir = tmp.0.join("data");
    let mem_dir = tmp.0.join("mem");
    let data_str = data_dir.to_string_lossy().into_owned();
    let mem_str = mem_dir.to_string_lossy().into_owned();
    persist_snapshot_file(&data_str, &mem_str, "global", &[], 12.0).unwrap();
    let snap_path = persisted_snapshot_path(&data_str, &mem_str, "global");

    let real_copy = tmp.0.join("real_snapshot.json");
    fs::rename(&snap_path, &real_copy).unwrap();
    symlink(&real_copy, &snap_path).unwrap();
    assert!(load_persisted_snapshot_file(&data_str, &mem_str, "global").is_none());

    fs::remove_file(&snap_path).unwrap();
    fs_util::make_fifo(&snap_path);
    let d = data_str.clone();
    let m = mem_str.clone();
    let res = fs_util::run_nonblocking("load_persisted_snapshot_file(fifo)", move || {
        load_persisted_snapshot_file(&d, &m, "global")
    });
    assert!(res.is_none());
}

#[cfg(unix)]
#[test]
fn read_bounded_memory_source_and_copy_dir_skip_symlink_and_fifo() {
    use std::os::unix::fs::symlink;

    let tmp = TempDirGuard::new("src-copy-nofollow");
    let secret = tmp.0.join("secret.md");
    fs::write(&secret, "---\nname: Secret\n---\nbody\n").unwrap();
    let link = tmp.0.join("link.md");
    symlink(&secret, &link).unwrap();
    assert!(read_bounded_memory_source(&link, true, None).is_none());
    assert!(read_bounded_memory_source(&link, false, None).is_none());

    let fifo = tmp.0.join("pipe.md");
    fs_util::make_fifo(&fifo);
    let f1 = fifo.clone();
    assert!(
        fs_util::run_nonblocking("read_bounded_memory_source(full, fifo)", move || {
            read_bounded_memory_source(&f1, true, None)
        })
        .is_none()
    );
    let f2 = fifo.clone();
    assert!(
        fs_util::run_nonblocking("read_bounded_memory_source(head, fifo)", move || {
            read_bounded_memory_source(&f2, false, None)
        })
        .is_none()
    );

    // copy_dir_recursive must copy regular files and skip symlinks without following them.
    let src = tmp.0.join("src_pkg");
    let dst = tmp.0.join("dst_pkg");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("SKILL.md"), "# Skill").unwrap();
    symlink(&secret, src.join("escape.md")).unwrap();
    fs_util::make_fifo(&src.join("pipe"));
    let src_c = src.clone();
    let dst_c = dst.clone();
    fs_util::run_nonblocking("copy_dir_recursive", move || {
        copy_dir_recursive(&src_c, &dst_c)
    })
    .unwrap();
    assert_eq!(fs::read_to_string(dst.join("SKILL.md")).unwrap(), "# Skill");
    assert!(fs::symlink_metadata(dst.join("escape.md")).is_err());
    assert!(fs::symlink_metadata(dst.join("pipe")).is_err());

    // copy_regular_nofollow rejects a pre-existing symlink destination without modifying target.
    let victim = tmp.0.join("victim.md");
    fs::write(&victim, "untouched").unwrap();
    let dst_link = tmp.0.join("dst_link.md");
    symlink(&victim, &dst_link).unwrap();
    assert!(copy_regular_nofollow(&src.join("SKILL.md"), &dst_link).is_err());
    assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
    assert!(fs::symlink_metadata(&dst_link)
        .unwrap()
        .file_type()
        .is_symlink());
}
