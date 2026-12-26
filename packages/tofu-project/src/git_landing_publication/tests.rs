use super::*;
use crate::landing_ops_core::cl_apply_steps;

fn git(top: &Path, args: &[&str]) -> String {
    cl_git(top, args, &std::env::vars().collect(), &[], None, true)
        .unwrap()
        .stdout_str()
        .trim()
        .to_owned()
}

#[test]
fn managed_input_recovery_advances_the_same_commit_after_index_installation() {
    let directory = fixture();
    let root = directory.path();
    let env = HashMap::new();
    let (top, index) = checkout(root, &env).unwrap();
    let head = cl_rev(root, "HEAD", &env).unwrap();
    fs::write(root.join("one.txt"), b"current managed input\n").unwrap();
    let mut manifest = json!({"shared":[],"skipped":[]});
    let snapshot =
        crate::git_lanes_engine::capture_managed_input(&top, &env, &mut manifest).unwrap();
    let tree = snapshot["tree"].as_str().unwrap();
    let commit = git(
        root,
        &["commit-tree", tree, "-p", &head, "-m", "fixture input"],
    )
    .trim()
    .to_owned();
    let scratch = TempDirGuard::new("fixture-input-index-").unwrap();
    let temporary = scratch.path().join("index");
    cl_git(
        root,
        &["read-tree", tree],
        &env,
        &[("GIT_INDEX_FILE", temporary.to_str().unwrap())],
        None,
        true,
    )
    .unwrap();
    let before = read(&index).unwrap();
    let after = read(&temporary).unwrap();
    let record = PendingLanding {
        branch_ref: "refs/heads/main".into(),
        head: head.clone(),
        commit: commit.clone(),
        source: commit.clone(),
        index_before: hash(&before),
        index_after: hash(&after),
        prepared_index: encode_b64(&after),
        steps: Vec::new(),
        state: LandingState::InterruptedMidMutation,
        input_snapshot: true,
        managed_admin: Vec::new(),
        delivery_ref: None,
        delivery_mode: DeliveryMode::WorkingTree,
    };
    let journal = pending_path(&index);
    write_atomic(&journal, &serde_json::to_vec(&record).unwrap(), 0o600).unwrap();
    write_atomic(&index, &after, 0o600).unwrap();

    assert_eq!(cl_rev(root, "HEAD", &env).unwrap(), head);
    assert_eq!(record_working_input(root, &env, || Ok(())).unwrap(), commit);
    assert_eq!(cl_rev(root, "HEAD", &env).unwrap(), commit);
    assert_eq!(
        fs::read(root.join("one.txt")).unwrap(),
        b"current managed input\n"
    );
    assert_eq!(read(&index).unwrap(), after);
    assert!(!journal.exists());
}

#[test]
fn owned_worktree_delivery_keeps_head_index_and_later_edits() {
    let repo = fixture();
    let root = repo.path();
    fs::write(root.join("unchanged.txt"), "base text\n").unwrap();
    git(root, &["add", "--", "unchanged.txt"]);
    git(root, &["commit", "-qm", "Base"]);
    let base = git(root, &["rev-parse", "HEAD"]);
    git(root, &["switch", "-qc", "writer"]);
    fs::write(root.join("delivered.txt"), "approved task bytes\n").unwrap();
    git(root, &["add", "--", "delivered.txt"]);
    git(root, &["commit", "-qm", "Writer checkpoint"]);
    let checkpoint = git(root, &["rev-parse", "HEAD"]);
    git(root, &["switch", "-q", "main"]);
    fs::write(root.join("unchanged.txt"), "staged by the owner\n").unwrap();
    git(root, &["add", "--", "unchanged.txt"]);
    fs::write(root.join("private.txt"), "untracked owner bytes\n").unwrap();
    let mut env: HashMap<String, String> = std::env::vars().collect();
    env.insert("TOFU_LINEAR_GIT_CHECKPOINT".into(), "false".into());
    let key = "a".repeat(64);
    let (_, index) = checkout(root, &env).unwrap();
    let before = fs::read(index).unwrap();
    let delta = || AssignmentDelta {
        base: &base,
        checkpoint: &checkpoint,
        delivery_id: &key,
        workspace: &Value::Null,
    };
    let denied = deliver_assignment_delta(root, delta(), |_| false, &env)
        .expect_err("out-of-scope file must be refused");
    assert!(
        matches!(denied, ProjectError::Permission(ref msg) | ProjectError::Runtime(ref msg) if !msg.is_empty()),
        "unexpected refusal for out-of-scope delivery: {denied:?}"
    );
    assert!(!root.join("delivered.txt").exists());
    let apply =
        || deliver_assignment_delta(root, delta(), |path| path == "delivered.txt", &env).unwrap();
    let delivered = apply();
    assert_eq!(delivered["status"], "delivered", "{delivered}");
    assert_eq!(git(root, &["rev-parse", "HEAD"]), base);
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), before);
    assert_eq!(
        fs::read_to_string(root.join("delivered.txt")).unwrap(),
        "approved task bytes\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("unchanged.txt")).unwrap(),
        "staged by the owner\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("private.txt")).unwrap(),
        "untracked owner bytes\n"
    );
    fs::write(
        root.join("delivered.txt"),
        "owner edited after publication\n",
    )
    .unwrap();
    assert_eq!(apply()["commit"], delivered["commit"]);
    assert_eq!(
        fs::read_to_string(root.join("delivered.txt")).unwrap(),
        "owner edited after publication\n"
    );
}

#[test]
fn owned_branch_delivery_records_already_contained_delta_without_empty_commit() {
    let repo = fixture();
    let root = repo.path();
    git(root, &["commit", "--allow-empty", "-qm", "Base"]);
    let base = git(root, &["rev-parse", "HEAD"]);
    fs::write(root.join("delivered.txt"), "already published\n").unwrap();
    git(root, &["add", "--", "delivered.txt"]);
    git(root, &["commit", "-qm", "Reviewed changes"]);
    let checkpoint = git(root, &["rev-parse", "HEAD"]);
    let delivery_id = "b".repeat(64);
    let workspace = json!({"task_id":"work","origin":{
        "_projectDispatchAdmission":{"assignmentId":"assignment"}
    }});
    let mut env: HashMap<String, String> = std::env::vars().collect();
    env.insert("TOFU_LINEAR_GIT_CHECKPOINT".into(), "true".into());
    let apply = || {
        deliver_assignment_delta(
            root,
            AssignmentDelta {
                base: &base,
                checkpoint: &checkpoint,
                delivery_id: &delivery_id,
                workspace: &workspace,
            },
            |path| path == "delivered.txt",
            &env,
        )
    };
    let delivered = apply().unwrap();
    assert_eq!(delivered["mode"], "unchanged", "{delivered}");
    assert_eq!(git(root, &["rev-parse", "HEAD"]), checkpoint);
    assert_eq!(apply().unwrap()["commit"], delivered["commit"]);
    git(root, &["update-ref", "refs/heads/main", &base, &checkpoint]);
    let stale_err = apply().expect_err("rewound ref must refuse re-delivery");
    assert!(
        matches!(stale_err, ProjectError::WorkspaceBusy(ref msg) if msg.contains("no longer contains the reviewed delivery")),
        "unexpected error after rewinding main ref: {stale_err:?}"
    );
    assert_eq!(git(root, &["rev-parse", "HEAD"]), base);
}

#[test]
fn generated_i18n_must_match_the_merged_sources_before_publication() {
    let repo = fixture();
    let top = repo.path();
    let source = "frontend/src/i18n/locales/en.json";
    let generated = "frontend/src/i18n/contract.generated.ts";
    let generator = "scripts/gen_i18n_contract.mjs";
    for path in [source, generated, generator] {
        fs::create_dir_all(top.join(path).parent().unwrap()).unwrap();
    }
    fs::write(top.join(source), "original").unwrap();
    fs::write(top.join(generated), "original").unwrap();
    fs::write(
        top.join(generator),
        format!(
            "import {{readFileSync}} from 'node:fs';\nif (readFileSync('{source}', 'utf8') !== readFileSync('{generated}', 'utf8')) process.exit(1);\n"
        ),
    )
    .unwrap();
    git(top, &["add", "."]);
    git(top, &["commit", "-qm", "i18n authority"]);
    let root = git(top, &["rev-parse", "HEAD"]);
    let source_branch = "i18n-update";
    git(top, &["switch", "-qc", source_branch]);
    fs::write(top.join(source), "updated").unwrap();
    git(top, &["commit", "-qam", "update sources"]);
    git(top, &["switch", "--detach", &root]);
    git(top, &["switch", "-qc", "i18n-destination"]);
    let env = std::env::vars().collect();
    let refused = land(top, source_branch, &env).unwrap();
    assert_eq!(refused["status"], "refused", "{refused}");
    assert_eq!(git(top, &["rev-parse", "HEAD"]), root);
    git(top, &["switch", "--quiet", source_branch]);
    fs::write(top.join(generated), "updated").unwrap();
    git(top, &["commit", "-qam", "generate catalogs"]);
    git(top, &["switch", "--quiet", "i18n-destination"]);
    let accepted = land(top, source_branch, &env).unwrap();
    assert_eq!(accepted["status"], "landed", "{accepted}");
    assert_eq!(fs::read_to_string(top.join(generated)).unwrap(), "updated");
}

#[test]
fn generated_i18n_stages_html_template_helper_and_index_html() {
    let repo = fixture();
    let top = repo.path();
    let source = "frontend/src/i18n/locales/en.json";
    let generated = "frontend/src/i18n/generated/en.generated.core.json";
    let generator = "scripts/gen_i18n_contract.mjs";
    let helper = "scripts/i18n_html_templates.mjs";
    let index_html = "index.html";
    for path in [source, generated, generator, helper, index_html] {
        if let Some(parent) = top.join(path).parent() {
            fs::create_dir_all(parent).unwrap();
        }
    }
    fs::write(top.join(source), "original").unwrap();
    fs::write(top.join(generated), "original").unwrap();
    fs::write(top.join(index_html), "<div data-i18n=\"k\"></div>").unwrap();
    fs::write(
        top.join(helper),
        "export const i18nDataAttributes = /data-i18n=\"([^\"]+)\"/g;\n",
    )
    .unwrap();
    fs::write(
        top.join(generator),
        format!(
            "import {{readFileSync}} from 'node:fs';\nimport {{i18nDataAttributes}} from './i18n_html_templates.mjs';\nconst html = readFileSync('{index_html}', 'utf8');\nif (!i18nDataAttributes.test(html) || readFileSync('{source}', 'utf8') !== readFileSync('{generated}', 'utf8')) process.exit(1);\n"
        ),
    )
    .unwrap();
    git(top, &["add", "."]);
    git(top, &["commit", "-qm", "i18n split authority"]);
    git(top, &["switch", "-qc", "i18n-split"]);
    fs::write(top.join(source), "updated").unwrap();
    fs::write(top.join(generated), "updated").unwrap();
    git(top, &["commit", "-qam", "update split catalogs"]);
    git(top, &["switch", "--quiet", "main"]);
    let env = std::env::vars().collect();
    let accepted = land(top, "i18n-split", &env).unwrap();
    assert_eq!(accepted["status"], "landed", "{accepted}");
    assert_eq!(fs::read_to_string(top.join(generated)).unwrap(), "updated");
}

#[test]
fn styles_and_locales_must_both_match_before_publication() {
    let repo = fixture();
    let top = repo.path();
    let locale = "frontend/src/i18n/locales/en.json";
    let locale_out = "frontend/src/i18n/contract.generated.ts";
    let css = "frontend/src/styles/style.css";
    let css_out = "static/styles.css";
    let locale_gen = "scripts/gen_i18n_contract.mjs";
    let css_gen = "scripts/compose_frontend_styles.mjs";
    for path in [locale, locale_out, css, css_out, locale_gen, css_gen] {
        fs::create_dir_all(top.join(path).parent().unwrap()).unwrap();
    }
    for path in [locale, locale_out, css, css_out] {
        fs::write(top.join(path), "original").unwrap();
    }
    for (source, generated, generator) in
        [(locale, locale_out, locale_gen), (css, css_out, css_gen)]
    {
        fs::write(top.join(generator), format!(
            "import {{readFileSync}} from 'node:fs';\nif (readFileSync('{source}', 'utf8') !== readFileSync('{generated}', 'utf8')) process.exit(1);\n"
        )).unwrap();
    }
    fs::write(top.join("scripts/style_token_policy.mjs"), "").unwrap();
    git(top, &["add", "."]);
    git(top, &["commit", "-qm", "presentation authority"]);
    let before = git(top, &["rev-parse", "HEAD"]);
    git(top, &["switch", "-qc", "presentation"]);
    for path in [locale, locale_out, css] {
        fs::write(top.join(path), "updated").unwrap();
    }
    git(top, &["commit", "-qam", "update presentation"]);
    git(top, &["switch", "--quiet", "main"]);
    let env = std::env::vars().collect();
    let refused = land(top, "presentation", &env).unwrap();
    assert_eq!(refused["status"], "refused", "{refused}");
    assert_eq!(refused["paths"], json!(["styles"]));
    assert_eq!(git(top, &["rev-parse", "HEAD"]), before);
    git(top, &["switch", "--quiet", "presentation"]);
    fs::write(top.join(css_out), "updated").unwrap();
    git(top, &["commit", "-qam", "generate styles"]);
    git(top, &["switch", "--quiet", "main"]);
    let landed = land(top, "presentation", &env).unwrap();
    assert_eq!(landed["status"], "landed", "{landed}");
}

#[test]
fn runtime_must_match_the_merged_sources_before_publication() {
    let repo = fixture();
    let top = repo.path();
    let source = "frontend/src/runtime/sections/draft.js";
    let generated = "frontend/src/runtime/app-runtime.js";
    let generator = "scripts/compose_frontend_runtime.mjs";
    let analysis = "scripts/runtime_action_analysis.mjs";
    let panel = "static/settings_panels/general.html";
    for path in [source, generated, generator, analysis, panel] {
        fs::create_dir_all(top.join(path).parent().unwrap()).unwrap();
    }
    for path in [source, generated, "index.html", panel] {
        fs::write(top.join(path), "original").unwrap();
    }
    fs::write(top.join(analysis), "export const valid = true;\n").unwrap();
    fs::write(
        top.join(generator),
        format!(
            "import {{readFileSync}} from 'node:fs';\nimport {{valid}} from './runtime_action_analysis.mjs';\nif (!valid || !readFileSync('index.html') || !readFileSync('{panel}') || readFileSync('{source}', 'utf8') !== readFileSync('{generated}', 'utf8')) process.exit(1);\n"
        ),
    )
    .unwrap();
    git(top, &["add", "."]);
    git(top, &["commit", "-qm", "runtime authority"]);
    let before = git(top, &["rev-parse", "HEAD"]);
    git(top, &["switch", "-qc", "runtime-update"]);
    fs::write(top.join(source), "updated").unwrap();
    git(top, &["commit", "-qam", "update runtime source"]);
    git(top, &["switch", "--quiet", "main"]);
    let env = std::env::vars().collect();
    let refused = land(top, "runtime-update", &env).unwrap();
    assert_eq!(refused["status"], "refused", "{refused}");
    assert_eq!(refused["paths"], json!(["runtime"]));
    assert_eq!(git(top, &["rev-parse", "HEAD"]), before);
    git(top, &["switch", "--quiet", "runtime-update"]);
    fs::write(top.join(generated), "updated").unwrap();
    git(top, &["commit", "-qam", "generate runtime"]);
    git(top, &["switch", "--quiet", "main"]);
    let accepted = land(top, "runtime-update", &env).unwrap();
    assert_eq!(accepted["status"], "landed", "{accepted}");
    assert_eq!(fs::read_to_string(top.join(generated)).unwrap(), "updated");
}

fn fixture() -> TempDirGuard {
    let dir = TempDirGuard::new("tofu-publication-test-").unwrap();
    let top = dir.path();
    git(top, &["init", "-b", "main"]);
    git(top, &["config", "user.name", "Landing Test"]);
    git(
        top,
        &["config", "user.email", "landing-test@example.invalid"],
    );
    fs::write(top.join("one.txt"), "first\n2\n3\n4\n5\nlast\n").unwrap();
    fs::write(top.join("two.txt"), "old\n").unwrap();
    git(top, &["add", "."]);
    git(top, &["commit", "-m", "base"]);
    git(top, &["switch", "-c", "topic"]);
    fs::write(top.join("one.txt"), "topic\n2\n3\n4\n5\nlast\n").unwrap();
    fs::write(top.join("two.txt"), "new\n").unwrap();
    git(top, &["commit", "-am", "topic"]);
    git(top, &["switch", "main"]);
    dir
}

#[test]
fn landing_keeps_disjoint_local_lines_and_unrelated_staging() {
    let dir = fixture();
    let top = dir.path();
    let previous = git(top, &["rev-parse", "HEAD"]);
    fs::write(top.join("one.txt"), "first\n2\n3\n4\n5\nlocal\n").unwrap();
    fs::write(top.join("staged.txt"), "unrelated").unwrap();
    git(top, &["add", "staged.txt"]);

    let receipt = land(top, "topic", &std::env::vars().collect()).unwrap();
    assert_eq!(receipt["status"], "landed", "{receipt}");
    assert_eq!(receipt["previous_head"], previous);
    assert_eq!(receipt["carried_paths"], json!(["one.txt"]));
    assert_eq!(git(top, &["rev-parse", "HEAD^1"]), previous);
    assert_eq!(
        git(top, &["rev-parse", "HEAD^2"]),
        git(top, &["rev-parse", "topic"])
    );
    assert_eq!(
        git(top, &["show", "HEAD:one.txt"]),
        "topic\n2\n3\n4\n5\nlast"
    );
    assert_eq!(
        fs::read_to_string(top.join("one.txt")).unwrap(),
        "topic\n2\n3\n4\n5\nlocal\n"
    );
    assert_eq!(git(top, &["diff", "--cached", "--name-only"]), "staged.txt");
    assert!(!top.join(".git").join(PENDING).exists());
    let retry = land(top, "topic", &std::env::vars().collect()).unwrap();
    assert_eq!(retry["status"], "already-merged", "{retry}");
}

#[test]
fn landing_creates_multiple_files_in_a_new_directory() {
    let dir = fixture();
    let top = dir.path();
    git(top, &["switch", "topic"]);
    fs::create_dir_all(top.join("created/nested")).unwrap();
    fs::write(top.join("created/nested/first"), "one").unwrap();
    fs::write(top.join("created/nested/second"), "two").unwrap();
    git(top, &["add", "created"]);
    git(top, &["commit", "-qm", "create new files"]);
    git(top, &["switch", "main"]);

    let receipt = land(top, "topic", &std::env::vars().collect()).unwrap();
    assert_eq!(receipt["status"], "landed", "{receipt}");
    assert_eq!(
        fs::read_to_string(top.join("created/nested/first")).unwrap(),
        "one"
    );
    assert_eq!(
        fs::read_to_string(top.join("created/nested/second")).unwrap(),
        "two"
    );
    assert!(!top.join(".git").join(PENDING).exists());
}

#[test]
fn another_git_index_lock_prevents_publication() {
    let dir = fixture();
    let top = dir.path();
    let previous = git(top, &["rev-parse", "HEAD"]);
    let lock = top.join(".git/index.lock");
    fs::write(&lock, "another writer").unwrap();
    let error = land(top, "topic", &std::env::vars().collect()).unwrap_err();
    assert!(matches!(error, ProjectError::WorkspaceBusy(_)));
    assert_eq!(git(top, &["rev-parse", "HEAD"]), previous);
    assert_eq!(fs::read_to_string(&lock).unwrap(), "another writer");
    assert!(!top.join(".git").join(PENDING).exists());
}

#[test]
fn a_real_overlap_refuses_before_writing_any_path() {
    let dir = fixture();
    let top = dir.path();
    let previous = git(top, &["rev-parse", "HEAD"]);
    let index = top.join(".git/index");
    let before = fs::read(&index).unwrap();
    fs::write(top.join("one.txt"), "mine\n2\n3\n4\n5\nlast\n").unwrap();
    let receipt = land(top, "topic", &std::env::vars().collect()).unwrap();
    assert_eq!(receipt["status"], "refused", "{receipt}");
    assert!(receipt["paths"][0]
        .as_str()
        .unwrap()
        .starts_with("one.txt:"));
    assert_eq!(git(top, &["rev-parse", "HEAD"]), previous);
    assert_eq!(fs::read(index).unwrap(), before);
    assert_eq!(fs::read_to_string(top.join("two.txt")).unwrap(), "old\n");
    assert!(!top.join(".git").join(PENDING).exists());
}

#[test]
fn reviewed_resolution_preserves_work_as_unstaged_and_rejects_stale_inputs() {
    let checkout = fixture();
    let bundle_parent = TempDirGuard::new("tofu-resolution-test-").unwrap();
    let bundle = bundle_parent.path().join("review");
    let top = checkout.path();
    let env = std::env::vars().collect();
    let previous = git(top, &["rev-parse", "HEAD"]);
    fs::write(top.join("one.txt"), "mine\n2\n3\n4\n5\nlast\n").unwrap();
    let prepared = prepare_resolution(top, "topic", &bundle, &env).unwrap();
    assert_eq!(prepared["status"], "prepared", "{prepared}");
    assert_eq!(git(top, &["rev-parse", "HEAD"]), previous);
    assert_eq!(
        fs::read_to_string(bundle.join("checkout/one.txt")).unwrap(),
        "mine\n2\n3\n4\n5\nlast\n"
    );
    fs::write(
        bundle.join("resolved/one.txt"),
        "topic and mine\n2\n3\n4\n5\nlast\n",
    )
    .unwrap();
    fs::write(top.join("one.txt"), "new edit\n2\n3\n4\n5\nlast\n").unwrap();
    assert_eq!(
        land_resolved(top, "topic", &bundle, &env).unwrap()["status"],
        "refused"
    );
    assert_eq!(git(top, &["rev-parse", "HEAD"]), previous);
    assert_eq!(fs::read_to_string(top.join("two.txt")).unwrap(), "old\n");
    fs::write(top.join("one.txt"), "mine\n2\n3\n4\n5\nlast\n").unwrap();

    let receipt = land_resolved(top, "topic", &bundle, &env).unwrap();
    assert_eq!(receipt["status"], "landed", "{receipt}");
    assert_eq!(receipt["carried_paths"], json!(["one.txt"]));
    assert_eq!(
        git(top, &["show", "HEAD:one.txt"]),
        "topic\n2\n3\n4\n5\nlast"
    );
    assert_eq!(
        fs::read_to_string(top.join("one.txt")).unwrap(),
        "topic and mine\n2\n3\n4\n5\nlast\n"
    );
    assert_eq!(git(top, &["diff", "--cached", "--name-only"]), "");
    assert_eq!(fs::read_to_string(top.join("two.txt")).unwrap(), "new\n");
}

#[test]
fn reviewed_text_addition_preserves_an_untracked_edit_without_staging_it() {
    let checkout = fixture();
    let bundle_parent = TempDirGuard::new("tofu-resolution-test-").unwrap();
    let bundle = bundle_parent.path().join("review");
    let top = checkout.path();
    let env = std::env::vars().collect();
    git(top, &["switch", "topic"]);
    fs::write(top.join("added.txt"), "committed version\n").unwrap();
    git(top, &["add", "added.txt"]);
    git(top, &["commit", "-m", "add text file"]);
    git(top, &["switch", "main"]);
    fs::write(top.join("added.txt"), "initial local text\n").unwrap();

    assert_eq!(land(top, "topic", &env).unwrap()["status"], "refused");
    let prepared = prepare_resolution(top, "topic", &bundle, &env).unwrap();
    assert_eq!(prepared["status"], "prepared", "{prepared}");
    assert_eq!(fs::read(bundle.join("base/added.txt")).unwrap(), b"");
    assert_eq!(
        fs::read(bundle.join("checkout/added.txt")).unwrap(),
        b"initial local text\n"
    );
    fs::write(bundle.join("resolved/added.txt"), "reviewed local text\n").unwrap();

    let head = git(top, &["rev-parse", "HEAD"]);
    fs::write(top.join("added.txt"), "concurrent local text\n").unwrap();
    assert_eq!(
        land_resolved(top, "topic", &bundle, &env).unwrap()["status"],
        "refused"
    );
    assert_eq!(git(top, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        fs::read(top.join("added.txt")).unwrap(),
        b"concurrent local text\n"
    );

    fs::write(top.join("added.txt"), "initial local text\n").unwrap();
    let receipt = land_resolved(top, "topic", &bundle, &env).unwrap();
    assert_eq!(receipt["status"], "landed", "{receipt}");
    assert_eq!(git(top, &["show", "HEAD:added.txt"]), "committed version");
    assert_eq!(git(top, &["diff", "--cached", "--name-only"]), "");
    assert_eq!(git(top, &["diff", "--name-only"]), "added.txt");
    assert_eq!(
        fs::read(top.join("added.txt")).unwrap(),
        b"reviewed local text\n"
    );
}

#[test]
fn prepare_keeps_a_compatible_carry_forward_ready_for_review() {
    let checkout = fixture();
    let bundle_parent = TempDirGuard::new("tofu-resolution-test-").unwrap();
    let bundle = bundle_parent.path().join("review");
    let top = checkout.path();
    let env = std::env::vars().collect();
    fs::write(top.join("one.txt"), "first\n2\n3\n4\n5\nlocal\n").unwrap();
    assert_eq!(
        prepare_resolution(top, "topic", &bundle, &env).unwrap()["status"],
        "prepared"
    );
    assert_eq!(
        fs::read_to_string(bundle.join("resolved/one.txt")).unwrap(),
        "topic\n2\n3\n4\n5\nlocal\n"
    );
    fs::write(bundle.join("resolved/one.txt"), "<<<<<<< checkout\n").unwrap();
    assert_eq!(
        land_resolved(top, "topic", &bundle, &env).unwrap()["status"],
        "refused"
    );
}

#[test]
fn recovery_resumes_partial_publication_and_refuses_intervening_edits() {
    let dir = fixture();
    let top = dir.path();
    let env = std::env::vars().collect();
    let (root, index) = checkout(top, &env).unwrap();
    let head = git(top, &["rev-parse", "HEAD"]);
    let source = git(top, &["rev-parse", "topic"]);
    let tree = git(top, &["rev-parse", "topic^{tree}"]);
    let plan = cl_plan_steps_rust(&root, &head, &tree, true, &[], &Map::new(), None, &env).unwrap();
    let steps = plan["steps"].as_array().unwrap().clone();
    let prepared = prepare_landing_index(
        &index,
        &root,
        &index_entries(&steps),
        head.len(),
        std::process::id(),
        &env,
    )
    .unwrap();
    let index_bytes = read(&prepared.0).unwrap();
    let commit =
        bl_commit_tree_rust(&root, &tree, &head, &source, "recovery fixture", &env).unwrap();
    let record = PendingLanding {
        branch_ref: "refs/heads/main".into(),
        head: head.clone(),
        commit: commit.clone(),
        source,
        index_before: hash(&read(&index).unwrap()),
        index_after: hash(&index_bytes),
        prepared_index: encode_b64(&index_bytes),
        steps,
        state: LandingState::InterruptedMidMutation,
        input_snapshot: false,
        managed_admin: Vec::new(),
        delivery_ref: None,
        delivery_mode: DeliveryMode::WorkingTree,
    };
    let journal = index.with_file_name(PENDING);
    write_atomic(&journal, &serde_json::to_vec(&record).unwrap(), 0o600).unwrap();
    cl_apply_steps(&root, &record.steps[..1], std::process::id()).unwrap();
    let abandoned_owner = index.with_file_name("tofu-landing-index-owner");
    let abandoned_lock = index.with_file_name("index.lock");
    File::create(&abandoned_owner).unwrap();
    fs::hard_link(&abandoned_owner, &abandoned_lock).unwrap();
    // Simulate a later editor after a publisher stopped mid-way.
    fs::write(top.join("two.txt"), "intervening edit\n").unwrap();
    let refusal = recover(top, &env).unwrap();
    assert_eq!(refusal["status"], "refused", "{refusal}");
    assert_eq!(refusal["paths"], json!(["two.txt"]));
    assert_eq!(git(top, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        fs::read_to_string(top.join("two.txt")).unwrap(),
        "intervening edit\n"
    );
    assert!(journal.exists());
    assert!(!abandoned_lock.exists());
    assert!(!abandoned_owner.exists());

    fs::write(top.join("two.txt"), "old\n").unwrap();
    assert_eq!(recover(top, &env).unwrap()["status"], "landed");
    assert_eq!(git(top, &["rev-parse", "HEAD"]), commit);
    assert_eq!(git(top, &["status", "--porcelain"]), "");
    assert!(!journal.exists());
}

#[test]
fn concurrent_disjoint_landings_all_succeed_via_blocking_lock_and_auto_replan() {
    let dir = TempDirGuard::new("landing-concurrent-replan-").unwrap();
    let top = dir.path();
    let env: HashMap<String, String> = std::env::vars().collect();
    git(top, &["init", "-b", "main"]);
    git(top, &["config", "user.name", "Test"]);
    git(top, &["config", "user.email", "test@example.com"]);
    fs::write(top.join("base.txt"), "base\n").unwrap();
    git(top, &["add", "base.txt"]);
    git(top, &["commit", "-m", "base"]);
    let base_sha = git(top, &["rev-parse", "HEAD"]);

    let mut branches = Vec::new();
    for idx in 0..6 {
        let branch = format!("topic-{idx}");
        git(top, &["checkout", "-b", &branch, &base_sha]);
        let name = format!("dir-{idx}/file-{idx}.txt");
        fs::create_dir_all(top.join(format!("dir-{idx}"))).unwrap();
        fs::write(top.join(&name), format!("content-{idx}\n")).unwrap();
        git(top, &["add", &name]);
        git(top, &["commit", "-m", &format!("add {name}")]);
        let tip = git(top, &["rev-parse", "HEAD"]);
        branches.push((branch, tip, name, format!("content-{idx}\n")));
    }
    git(top, &["checkout", "main"]);

    // Launch all 6 landings simultaneously on the same checkout.
    let barrier = std::sync::Barrier::new(branches.len());
    let outcomes: Vec<Value> = std::thread::scope(|scope| {
        let handles: Vec<_> = branches
            .iter()
            .map(|(branch, _, _, _)| {
                let b = branch.as_str();
                let barrier = &barrier;
                let env = &env;
                scope.spawn(move || {
                    barrier.wait();
                    land(top, b, env).unwrap()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    for receipt in &outcomes {
        assert_eq!(receipt["status"], "landed", "unexpected outcome: {receipt}");
    }
    assert_eq!(git(top, &["status", "--porcelain"]), "");
    for (_, tip, name, expected) in &branches {
        assert_eq!(
            fs::read_to_string(top.join(name)).unwrap(),
            *expected,
            "missing landed content for {name}"
        );
        assert_eq!(
            cl_git(
                top,
                &["merge-base", "--is-ancestor", tip, "HEAD"],
                &env,
                &[],
                None,
                false
            )
            .unwrap()
            .code,
            0,
            "branch tip {tip} must be ancestor of HEAD"
        );
    }
}

#[test]
fn batched_landing_preserves_unfiltered_files_symlinks_and_crlf_attributes() {
    let dir = TempDirGuard::new("landing-batched-smudge-").unwrap();
    let top = dir.path();
    let env: HashMap<String, String> = std::env::vars().collect();
    git(top, &["init", "-b", "main"]);
    git(top, &["config", "user.name", "Test"]);
    git(top, &["config", "user.email", "test@example.com"]);
    fs::write(
        top.join(".gitattributes"),
        "* text=auto eol=lf\n*.bat text eol=crlf\n",
    )
    .unwrap();
    git(top, &["add", ".gitattributes"]);
    git(top, &["commit", "-m", "base"]);

    git(top, &["checkout", "-b", "bulk"]);
    for idx in 0..24 {
        let name = format!("batch/file-{idx:02}.txt");
        fs::create_dir_all(top.join("batch")).unwrap();
        fs::write(top.join(&name), format!("line1-{idx}\nline2-{idx}\n")).unwrap();
    }
    fs::write(top.join("win.bat"), "echo hello\necho world\n").unwrap();
    crate::fs_compat::symlink_auto(Path::new("batch/file-00.txt"), &top.join("link.txt")).unwrap();
    git(top, &["add", "batch", "win.bat", "link.txt"]);
    git(
        top,
        &["commit", "-m", "add bulk files, crlf bat, and symlink"],
    );
    git(top, &["checkout", "main"]);

    let receipt = land(top, "bulk", &env).unwrap();
    assert_eq!(receipt["status"], "landed", "{receipt}");
    assert_eq!(git(top, &["status", "--porcelain"]), "");
    for idx in 0..24 {
        let name = format!("batch/file-{idx:02}.txt");
        assert_eq!(
            fs::read(top.join(&name)).unwrap(),
            format!("line1-{idx}\nline2-{idx}\n").into_bytes()
        );
    }
    // The `.bat` file has `eol=crlf`, so smudge MUST produce CRLF bytes.
    assert_eq!(
        fs::read(top.join("win.bat")).unwrap(),
        b"echo hello\r\necho world\r\n"
    );
    // The symlink target must be preserved verbatim.
    assert_eq!(
        fs::read_link(top.join("link.txt")).unwrap(),
        PathBuf::from("batch/file-00.txt")
    );
}

/// Journal a plain landing that stopped before it applied a single step: the
/// checkout's index and tree are still the plan's `index_before` state, and
/// `record.prepared_index` holds the bytes the plan staged.
fn recorded_landing(
    top: &Path,
    env: &HashMap<String, String>,
    state: LandingState,
) -> (PathBuf, PendingLanding) {
    let (root, index) = checkout(top, env).unwrap();
    let head = git(top, &["rev-parse", "HEAD"]);
    let source = git(top, &["rev-parse", "topic"]);
    let tree = git(top, &["rev-parse", "topic^{tree}"]);
    let plan = cl_plan_steps_rust(&root, &head, &tree, true, &[], &Map::new(), None, env).unwrap();
    let steps = plan["steps"].as_array().unwrap().clone();
    let prepared = prepare_landing_index(
        &index,
        &root,
        &index_entries(&steps),
        head.len(),
        std::process::id(),
        env,
    )
    .unwrap();
    let index_bytes = read(&prepared.0).unwrap();
    let commit =
        bl_commit_tree_rust(&root, &tree, &head, &source, "recovery fixture", env).unwrap();
    let record = PendingLanding {
        branch_ref: "refs/heads/main".into(),
        head,
        commit,
        source,
        index_before: hash(&read(&index).unwrap()),
        index_after: hash(&index_bytes),
        prepared_index: encode_b64(&index_bytes),
        steps,
        state,
        input_snapshot: false,
        managed_admin: Vec::new(),
        delivery_ref: None,
        delivery_mode: DeliveryMode::WorkingTree,
    };
    let journal = pending_path(&index);
    write_atomic(&journal, &serde_json::to_vec(&record).unwrap(), 0o600).unwrap();
    (index, record)
}

/// The record a process that reached its mutation window leaves behind.
fn interrupted_landing(top: &Path, env: &HashMap<String, String>) -> (PathBuf, PendingLanding) {
    recorded_landing(top, env, LandingState::InterruptedMidMutation)
}

/// The 2026-12-12 queue stop, reproduced: the attempt plans cleanly and its
/// first write is denied (a sandbox EPERM creating the first working file's
/// temporary), so it returns before it changes a single byte. A record left
/// behind then claims an interruption that never happened, and every later
/// landing refuses with `an interrupted landing is pending` until a person
/// runs recover-landing.
#[cfg(unix)]
#[test]
fn a_land_that_aborts_before_mutation_leaves_no_pending_record() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDirGuard::new("landing-pre-mutation-abort-").unwrap();
    let top = dir.path();
    let env: HashMap<String, String> = std::env::vars().collect();
    git(top, &["init", "-b", "main"]);
    git(top, &["config", "user.name", "Landing Test"]);
    git(
        top,
        &["config", "user.email", "landing-test@example.invalid"],
    );
    fs::create_dir(top.join("readonly")).unwrap();
    fs::write(top.join("readonly/one.txt"), "base\n").unwrap();
    git(top, &["add", "."]);
    git(top, &["commit", "-m", "base"]);
    git(top, &["switch", "-c", "topic"]);
    fs::write(top.join("readonly/one.txt"), "topic\n").unwrap();
    git(top, &["commit", "-am", "topic"]);
    git(top, &["switch", "main"]);
    let (_, index) = checkout(top, &env).unwrap();
    let journal = pending_path(&index);
    let head_before = cl_rev(top, "refs/heads/main", &env).unwrap();
    let index_before = fs::read(&index).unwrap();

    fs::set_permissions(top.join("readonly"), fs::Permissions::from_mode(0o500)).unwrap();
    let refusal = land(top, "topic", &env);
    fs::set_permissions(top.join("readonly"), fs::Permissions::from_mode(0o700)).unwrap();

    // The refusal is a report, not a raw errno from the middle of the file
    // set: it types the boundary, names the directory it cannot write and
    // says there is nothing to recover.
    let receipt = refusal.expect("a read-only directory must refuse the landing");
    assert_eq!(receipt["status"], json!("refused"), "{receipt}");
    assert_eq!(
        receipt["refusal"],
        json!("cannot-write-target-checkout"),
        "the failure names the boundary it hit: {receipt}"
    );
    assert_eq!(receipt["branch"], json!("topic"), "{receipt}");
    assert_eq!(
        receipt["paths"],
        json!([top.join("readonly").display().to_string()]),
        "the failure names the directory it cannot write: {receipt}"
    );
    assert!(
        receipt["advice"]
            .as_str()
            .unwrap_or_default()
            .contains("nothing to recover"),
        "the failure must say that no recovery is needed: {receipt}"
    );
    let error = receipt.to_string();
    assert_eq!(cl_rev(top, "refs/heads/main", &env).unwrap(), head_before);
    assert_eq!(
        fs::read(&index).unwrap(),
        index_before,
        "the attempt must abort before the index advances"
    );
    assert_eq!(
        fs::read_to_string(top.join("readonly/one.txt")).unwrap(),
        "base\n"
    );
    assert!(
        !journal.exists(),
        "a landing that mutated nothing must not leave a pending record ({error})"
    );

    // The next landing must not be wedged by an interruption that never
    // happened.
    let receipt = land(top, "topic", &env).unwrap();
    assert_eq!(receipt["status"], json!("landed"), "{receipt}");
    assert_eq!(
        cl_rev(top, "refs/heads/main", &env).unwrap(),
        receipt["commit"].as_str().unwrap()
    );
    assert!(!journal.exists());
}

/// The other half of the same stop: an attempt whose process died before it
/// could withdraw its record leaves one that names `aborted-before-mutation`.
/// It still points at the landing, but there is nothing to recover, so the
/// next landing replaces it instead of refusing until a person intervenes.
#[test]
fn a_pre_mutation_record_is_replaced_instead_of_wedging_the_next_landing() {
    let dir = fixture();
    let top = dir.path();
    let env: HashMap<String, String> = std::env::vars().collect();
    let (index, record) = recorded_landing(top, &env, LandingState::AbortedBeforeMutation);
    let journal = pending_path(&index);
    let head_before = cl_rev(top, "refs/heads/main", &env).unwrap();
    let index_before = fs::read(&index).unwrap();
    assert_eq!(
        read_record(&journal).unwrap().state,
        LandingState::AbortedBeforeMutation
    );

    let receipt = land(top, "topic", &env).unwrap();
    assert_eq!(receipt["status"], json!("landed"), "{receipt}");
    assert_eq!(
        receipt["replaced_pending"],
        json!("aborted-before-mutation")
    );
    assert_ne!(cl_rev(top, "refs/heads/main", &env).unwrap(), head_before);
    assert_ne!(fs::read(&index).unwrap(), index_before);
    assert_eq!(git(top, &["show", "main:two.txt"]), "new");
    assert_eq!(git(top, &["status", "--porcelain"]), "");
    assert!(!journal.exists(), "the replaced record must be gone");
    assert_ne!(record.commit, head_before);
}

/// A real interruption - the attempt reached its mutation window - still
/// refuses a new landing and still demands recovery. Recording the
/// pre-mutation outcome must not paper over that case.
#[test]
fn a_genuine_interruption_still_refuses_a_new_landing() {
    let dir = fixture();
    let top = dir.path();
    let env: HashMap<String, String> = std::env::vars().collect();
    let (index, record) = interrupted_landing(top, &env);
    let journal = pending_path(&index);
    let head_before = cl_rev(top, "refs/heads/main", &env).unwrap();
    assert_eq!(
        read_record(&journal).unwrap().state,
        LandingState::InterruptedMidMutation
    );

    let refusal = land(top, "topic", &env).unwrap();
    assert_eq!(refusal["status"], json!("refused"), "{refusal}");
    assert_eq!(
        refusal["reason"],
        json!("an interrupted landing is pending")
    );
    assert_eq!(refusal["advice"], json!("Run recover-landing."));
    assert_eq!(cl_rev(top, "refs/heads/main", &env).unwrap(), head_before);
    assert!(journal.exists(), "a real interruption keeps its record");

    // Recovery still finishes the landing the attempt started.
    let recovered = recover(top, &env).unwrap();
    assert_eq!(recovered["status"], json!("landed"), "{recovered}");
    assert_eq!(recovered["commit"], json!(record.commit));
    assert_eq!(git(top, &["rev-parse", "HEAD"]), record.commit);
    assert!(!journal.exists());
}

/// Recovery of a record that names `aborted-before-mutation` has nothing to
/// resume: it retires the record instead of publishing a merge nobody asked
/// for again.
#[test]
fn recovery_retires_a_pre_mutation_record_and_publishes_nothing() {
    let dir = fixture();
    let top = dir.path();
    let env: HashMap<String, String> = std::env::vars().collect();
    let (index, _record) = recorded_landing(top, &env, LandingState::AbortedBeforeMutation);
    let journal = pending_path(&index);
    let head_before = cl_rev(top, "refs/heads/main", &env).unwrap();
    let index_before = fs::read(&index).unwrap();

    let retired = recover(top, &env).unwrap();
    assert_eq!(retired["status"], json!("no_pending_landing"), "{retired}");
    assert_eq!(retired["discarded"], json!("aborted-before-mutation"));
    assert!(!journal.exists());
    assert_eq!(cl_rev(top, "refs/heads/main", &env).unwrap(), head_before);
    assert_eq!(fs::read(&index).unwrap(), index_before);
    assert_eq!(fs::read_to_string(top.join("two.txt")).unwrap(), "old\n");
    assert_eq!(git(top, &["status", "--porcelain"]), "");
}

#[test]
fn recover_accepts_a_stat_refreshed_index_with_identical_content() {
    let dir = fixture();
    let top = dir.path();
    let env: HashMap<String, String> = std::env::vars().collect();
    let (root, _) = checkout(top, &env).unwrap();
    let root = Path::new(&root);
    let (index, record) = interrupted_landing(top, &env);
    let journal = pending_path(&index);
    let planned_tree = committed_tree(root, &record.head, &env).unwrap();

    // The reported trigger: an ordinary `git status` from another process
    // between the interruption and the recovery. It refreshes the cached
    // stat data, rewriting `.git/index` bytes while staging exactly the
    // same content.
    let stale = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    fs::File::options()
        .write(true)
        .open(top.join("one.txt"))
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(stale))
        .unwrap();
    let status = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(top)
        .env_remove("GIT_OPTIONAL_LOCKS")
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&status.stdout).trim(), "");

    let refreshed = fs::read(&index).unwrap();
    assert_ne!(
        hash(&refreshed),
        record.index_before,
        "the stat refresh must rewrite the recorded index bytes"
    );
    assert_eq!(
        index_content_tree(root, &refreshed, &env).as_deref(),
        Some(planned_tree.as_str()),
        "the staged content must still be the plan's index_before tree"
    );
    assert_eq!(git(top, &["status", "--porcelain"]), "");

    let recovered = recover(top, &env).unwrap();
    assert_eq!(recovered["status"], "landed", "{recovered}");
    assert_eq!(recovered["commit"], record.commit);
    assert_eq!(git(top, &["rev-parse", "HEAD"]), record.commit);
    assert_eq!(
        fs::read(&index).unwrap(),
        decode_b64(&record.prepared_index).unwrap()
    );
    assert_eq!(git(top, &["status", "--porcelain"]), "");
    assert_eq!(fs::read_to_string(top.join("two.txt")).unwrap(), "new\n");
    assert!(!journal.exists());
}

#[test]
fn recover_refuses_an_index_whose_staged_tree_really_changed() {
    let dir = fixture();
    let top = dir.path();
    let env: HashMap<String, String> = std::env::vars().collect();
    let (root, _) = checkout(top, &env).unwrap();
    let root = Path::new(&root);
    let (index, record) = interrupted_landing(top, &env);
    let journal = pending_path(&index);

    // A genuine content change: a new path is staged, so the index tree
    // differs from both the plan's `index_before` and its prepared index.
    fs::write(top.join("staged.txt"), "unrelated staged content\n").unwrap();
    git(top, &["add", "--", "staged.txt"]);
    let staged = fs::read(&index).unwrap();
    let staged_tree = index_content_tree(root, &staged, &env).unwrap();
    assert_ne!(
        Some(staged_tree.as_str()),
        committed_tree(root, &record.head, &env).as_deref()
    );
    assert_ne!(
        Some(staged_tree.as_str()),
        index_content_tree(root, &decode_b64(&record.prepared_index).unwrap(), &env).as_deref()
    );

    let refusal = recover(top, &env).unwrap();
    assert_eq!(refusal["status"], "refused", "{refusal}");
    assert_eq!(
        refusal["reason"],
        "checkout paths changed since the landing plan"
    );
    assert_eq!(git(top, &["rev-parse", "HEAD"]), record.head);
    assert!(journal.exists());
    assert_eq!(
        fs::read(&index).unwrap(),
        staged,
        "the refusal must not touch the index"
    );
    assert_eq!(git(top, &["diff", "--cached", "--name-only"]), "staged.txt");
    assert_eq!(fs::read_to_string(top.join("two.txt")).unwrap(), "old\n");
}

#[test]
fn recover_retires_superseded_pending_record_only_when_source_is_ancestor_and_clean() {
    let directory = fixture();
    let root = directory.path();
    let env: HashMap<String, String> = std::env::vars().collect();
    let (_top, index) = checkout(root, &env).unwrap();
    let old_head = cl_rev(root, "HEAD", &env).unwrap();

    // Create a feature branch and a separate divergent commit on main.
    git(root, &["checkout", "-b", "feature"]);
    fs::write(root.join("feat.txt"), b"feature\n").unwrap();
    git(root, &["add", "feat.txt"]);
    git(root, &["commit", "-m", "feature commit"]);
    let source = cl_rev(root, "HEAD", &env).unwrap();

    git(root, &["checkout", "main"]);
    fs::write(root.join("other.txt"), b"other\n").unwrap();
    git(root, &["add", "other.txt"]);
    git(root, &["commit", "-m", "other commit on main"]);

    let before = read(&index).unwrap();
    let journal = pending_path(&index);
    let record = PendingLanding {
        branch_ref: "refs/heads/main".into(),
        head: old_head.clone(),
        commit: "0".repeat(40),
        source: source.clone(),
        index_before: hash(&before),
        index_after: "1".repeat(64),
        prepared_index: encode_b64(&before),
        steps: vec![json!({"action": "write", "path": "feat.txt"})],
        state: LandingState::InterruptedMidMutation,
        input_snapshot: false,
        managed_admin: Vec::new(),
        delivery_ref: None,
        delivery_mode: DeliveryMode::WorkingTree,
    };
    write_atomic(&journal, &serde_json::to_vec(&record).unwrap(), 0o600).unwrap();

    // 1. `source` is NOT yet on `main` -> recover MUST refuse and retain the journal.
    let refused = recover(root, &env).unwrap();
    assert_eq!(refused["status"], "refused", "{refused}");
    assert!(journal.exists());

    // 2. Merge `feature` externally onto `main`, then dirty `feat.txt` -> still refuses!
    git(
        root,
        &["merge", "--no-ff", "feature", "-m", "merge feature"],
    );
    fs::write(root.join("feat.txt"), b"local uncommitted edit\n").unwrap();
    let dirty_refused = recover(root, &env).unwrap();
    assert_eq!(dirty_refused["status"], "refused", "{dirty_refused}");
    assert!(journal.exists());

    // 3. Restore clean `feat.txt` -> now both `old_head` and `source` are ancestors of `main`
    //    and step paths are clean, so `recover` retires the superseded journal cleanly!
    fs::write(root.join("feat.txt"), b"feature\n").unwrap();
    let retired = recover(root, &env).unwrap();
    assert_eq!(retired["status"], "already-landed", "{retired}");
    assert_eq!(retired["source"], source);
    assert!(!journal.exists());
}

/// A checkout that carries the landing tool's crate, as the canonical
/// checkout does, with a `topic` branch ready to land.
fn checkout_with_landing_source() -> TempDirGuard {
    let directory = TempDirGuard::new("tofu-publication-source-pin-").unwrap();
    let top = directory.path();
    git(top, &["init", "-b", "main"]);
    git(top, &["config", "user.name", "Landing Test"]);
    git(
        top,
        &["config", "user.email", "landing-test@example.invalid"],
    );
    fs::write(top.join("one.txt"), "base\n").unwrap();
    fs::create_dir_all(top.join("packages/tofu-project/src")).unwrap();
    fs::write(
        top.join("packages/tofu-project/Cargo.toml"),
        "[package]\nname = \"tofu-project\"\n",
    )
    .unwrap();
    fs::write(
        top.join("packages/tofu-project/src/lib.rs"),
        format!(
            "{} 7b0483e45 tofu-landing-index-tree-\npub fn landing() {{}}\n",
            landing_source_pin::MARKER
        ),
    )
    .unwrap();
    fs::create_dir_all(top.join(".tofu")).unwrap();
    fs::write(
        top.join(".tofu/green-spine.json"),
        br#"{"checkCommand":"true"}"#,
    )
    .unwrap();
    git(top, &["add", "-A"]);
    git(top, &["commit", "-qm", "base with the landing source"]);
    git(top, &["switch", "-c", "topic"]);
    fs::write(top.join("one.txt"), "topic\n").unwrap();
    git(top, &["commit", "-am", "topic"]);
    git(top, &["switch", "main"]);
    directory
}

/// Every file under `root`, `.git` included, with its bytes.
fn snapshot(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(base: &Path, directory: &Path, into: &mut Vec<(PathBuf, Vec<u8>)>) {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(base, &path, into);
            } else {
                let relative = path.strip_prefix(base).unwrap().to_path_buf();
                into.push((relative, fs::read(&path).unwrap_or_default()));
            }
        }
    }
    let mut files = Vec::new();
    walk(root, root, &mut files);
    files.sort();
    files
}

/// The identity of a binary built from this checkout before its source moved
/// on: the 2026-12-12 shape, where `recover-landing` ran pre-fix code.
fn stale_pin(root: &Path) -> SourcePin {
    SourcePin::new(
        "0000000000000000000000000000000000000000000000000000000000000000",
        root.join("packages/tofu-project"),
    )
}

#[test]
fn a_current_binary_lands_into_a_checkout_that_carries_the_landing_source() {
    let directory = checkout_with_landing_source();
    let root = directory.path();
    let env = HashMap::new();
    let receipt = publish_with_pin(
        root,
        "topic",
        PublicationMode::Publish,
        &LandOptions::default(),
        &env,
        &SourcePin::running(),
    )
    .unwrap();
    assert_eq!(receipt["status"], json!("landed"), "{receipt}");
    assert_eq!(git(root, &["show", "main:one.txt"]), "topic");
}

#[test]
fn accepted_land_enqueues_the_green_spine_regression_sweep_once_per_commit() {
    use crate::green_spine::{
        green_spine_sweep_receipt, green_spine_sweep_receipts, GreenSpineSweepEnqueue,
        GreenSpineSweepStatus, GreenSpineSweepTrigger,
    };

    let directory = checkout_with_landing_source();
    let root = directory.path();
    let env = HashMap::new();
    let receipt = publish_with_pin(
        root,
        "topic",
        PublicationMode::Publish,
        &LandOptions::default(),
        &env,
        &SourcePin::running(),
    )
    .unwrap();
    assert_eq!(receipt["status"], json!("landed"), "{receipt}");
    let landed_commit = receipt["commit"].as_str().expect("landed commit");

    let sweep = green_spine_sweep_receipt(root, landed_commit)
        .expect("accepted land must enqueue a Green Spine sweep receipt");
    assert_eq!(sweep.revision, landed_commit);
    assert_eq!(sweep.trigger, GreenSpineSweepTrigger::Land);
    assert_eq!(sweep.status, GreenSpineSweepStatus::Pending);
    assert_eq!(green_spine_sweep_receipts(root).len(), 1);

    // The same merged commit, re-reported by the publisher, is a duplicate
    // request and creates no second receipt.
    let duplicate = crate::green_spine::enqueue_green_spine_sweep(
        root,
        landed_commit,
        GreenSpineSweepTrigger::Land,
    )
    .unwrap();
    assert!(
        matches!(duplicate, GreenSpineSweepEnqueue::Duplicate(_)),
        "{duplicate:?}"
    );
    assert_eq!(green_spine_sweep_receipts(root).len(), 1);
}

#[test]
fn a_current_binary_recovers_a_checkout_that_carries_the_landing_source() {
    let directory = checkout_with_landing_source();
    let root = directory.path();
    let env = HashMap::new();
    let recovered = recover_with_pin(root, &env, &SourcePin::running()).unwrap();
    assert_eq!(recovered["status"], json!("no_pending_landing"));
}

#[test]
fn a_stale_binary_refuses_to_land_and_touches_nothing() {
    let directory = checkout_with_landing_source();
    let root = directory.path();
    let future = ["tofu", "landing", "pub", "missing7a1c"].concat();
    fs::write(
        root.join("packages/tofu-project/src/future_fix.rs"),
        format!("// landing-fix: deadbeef5 {future}\npub fn f() {{}}\n"),
    )
    .unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "declare future landing fix"]);
    let env = HashMap::new();
    let (_, index) = checkout(root, &env).unwrap();
    let journal = pending_path(&index);
    let main_before = cl_rev(root, "refs/heads/main", &env).unwrap();
    let before = snapshot(root);

    let error = publish_with_pin(
        root,
        "topic",
        PublicationMode::Publish,
        &LandOptions::default(),
        &env,
        &stale_pin(root),
    )
    .unwrap_err();

    assert_eq!(error.error_type(), "ToolStale");
    let text = error.to_string();
    assert!(
        text.starts_with("tool-stale: landings would run pre-fix behavior;"),
        "{text}"
    );
    assert!(text.contains(&future), "{text}");
    assert!(text.contains(landing_source_pin::REBUILD), "{text}");
    assert_eq!(cl_rev(root, "refs/heads/main", &env).unwrap(), main_before);
    assert!(!journal.exists(), "a refusal must not write a journal");
    assert!(!root.join(".git/index.lock").exists());
    assert_eq!(snapshot(root), before, "a refusal must touch nothing");
}

#[test]
fn a_stale_binary_refuses_recovery_before_it_reads_the_journal() {
    let directory = checkout_with_landing_source();
    let root = directory.path();
    let future = ["tofu", "landing", "rec", "missing7a2d"].concat();
    let future_file = root.join("packages/tofu-project/src/future_fix.rs");
    fs::write(
        &future_file,
        format!("// landing-fix: deadbeef6 {future}\npub fn f() {{}}\n"),
    )
    .unwrap();
    let env = HashMap::new();
    let (_, index) = checkout(root, &env).unwrap();
    let journal = pending_path(&index);
    // Junk on purpose: the guard must refuse before the record is read, so
    // the refusal is `tool-stale` and not the record's own parse error.
    fs::write(&journal, b"{\"branch_ref\":\"refs/heads/main\"}\n").unwrap();
    let main_before = cl_rev(root, "refs/heads/main", &env).unwrap();
    let before = snapshot(root);

    let error = recover_with_pin(root, &env, &stale_pin(root)).unwrap_err();
    assert_eq!(error.error_type(), "ToolStale", "{error}");
    assert_eq!(cl_rev(root, "refs/heads/main", &env).unwrap(), main_before);
    assert_eq!(snapshot(root), before, "a refusal must touch nothing");

    // Once the uncompiled future marker is absent, recovery reads the journal normally.
    fs::remove_file(&future_file).unwrap();
    let read = recover_with_pin(root, &env, &SourcePin::running()).unwrap_err();
    assert_ne!(read.error_type(), "ToolStale", "{read}");
}

#[test]
fn git_landing_publication_reads_large_pending_receipt_and_rejects_oversized_manifest() {
    let limit = git_lanes_engine::METADATA_SUBPROCESS_MAX_OUTPUT_BYTES;
    let scratch = TempDirGuard::new("tofu-landing-bound-").unwrap();
    let receipt_path = scratch.path().join("pending.json");
    let record = PendingLanding {
        branch_ref: "refs/heads/main".into(),
        head: "a".repeat(40),
        commit: "b".repeat(40),
        source: "c".repeat(40),
        index_before: "0".repeat(64),
        index_after: "1".repeat(64),
        prepared_index: String::new(),
        steps: Vec::new(),
        state: LandingState::AbortedBeforeMutation,
        input_snapshot: false,
        managed_admin: Vec::new(),
        delivery_ref: None,
        delivery_mode: DeliveryMode::WorkingTree,
    };
    let mut encoded = serde_json::to_vec(&record).unwrap();
    encoded.resize(limit + 1, b' ');
    fs::write(&receipt_path, &encoded).unwrap();
    // Large self-written PendingLanding journals (>8 MiB) must remain readable
    // so large diffs never wedge `land` or `recover-landing`.
    assert_eq!(
        read_record(&receipt_path).unwrap().state,
        LandingState::AbortedBeforeMutation
    );
    #[cfg(unix)]
    {
        let link = scratch.path().join("pending-link.json");
        std::os::unix::fs::symlink(&receipt_path, &link).unwrap();
        assert!(
            read_record(&link).is_err(),
            "read_record must still reject symlinks"
        );
    }

    let checkout = fixture();
    let bundle_parent = TempDirGuard::new("tofu-resolution-bound-").unwrap();
    let bundle = bundle_parent.path().join("review");
    let top = checkout.path();
    let env = std::env::vars().collect();
    git(top, &["switch", "topic"]);
    fs::write(top.join("added.txt"), "committed version\n").unwrap();
    git(top, &["add", "added.txt"]);
    git(top, &["commit", "-m", "add text file"]);
    git(top, &["switch", "main"]);
    fs::write(top.join("added.txt"), "initial local text\n").unwrap();
    assert_eq!(
        prepare_resolution(top, "topic", &bundle, &env).unwrap()["status"],
        "prepared"
    );
    fs::write(bundle.join("resolved/added.txt"), "reviewed\n").unwrap();
    let manifest_path = bundle.join("manifest.json");
    let mut manifest = fs::read(&manifest_path).unwrap();
    manifest.resize(limit + 1, b' ');
    fs::write(&manifest_path, &manifest).unwrap();
    let manifest_err = land_resolved(top, "topic", &bundle, &env).unwrap_err();
    assert!(
        manifest_err.to_string().contains("exceeds maximum size"),
        "{manifest_err}"
    );
}

#[test]
fn git_landing_publication_read_index_missing_unbounded_and_nofollow() {
    let scratch = TempDirGuard::new("tofu-landing-index-").unwrap();
    let missing = scratch.path().join("missing-index");
    assert!(read_index(&missing, true).unwrap().is_empty());
    assert!(read_index(&missing, false).is_err());

    let large_len = git_lanes_engine::METADATA_SUBPROCESS_MAX_OUTPUT_BYTES + 1;
    let large = scratch.path().join("large-index");
    fs::write(&large, vec![b'x'; large_len]).unwrap();
    assert_eq!(read_index(&large, false).unwrap().len(), large_len);
    assert_eq!(read(&large).unwrap().len(), large_len);

    #[cfg(unix)]
    {
        let target = scratch.path().join("real-index");
        fs::write(&target, b"DIRC").unwrap();
        let link = scratch.path().join("link-index");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(read_index(&link, false).is_err());
        assert!(read_index(&link, true).is_err());
        assert!(read(&link).is_err());

        let dangling = scratch.path().join("dangling-index");
        std::os::unix::fs::symlink(scratch.path().join("nope"), &dangling).unwrap();
        assert!(read_index(&dangling, true).is_err());

        let fifo = scratch.path().join("fifo-index");
        crate::fs_compat::make_fifo(&fifo);
        let fifo_req = fifo.clone();
        assert!(
            crate::state_file::run_nonblocking_fifo(&fifo, "read_index(false)", move || {
                read_index(&fifo_req, false)
            })
            .is_err()
        );
        let fifo_opt = fifo.clone();
        assert!(
            crate::state_file::run_nonblocking_fifo(&fifo, "read_index(true)", move || {
                read_index(&fifo_opt, true)
            })
            .is_err()
        );
        let fifo_read = fifo.clone();
        assert!(
            crate::state_file::run_nonblocking_fifo(&fifo, "read(fifo)", move || {
                read(&fifo_read)
            })
            .is_err()
        );

        assert!(write_staged_index(&link, b"new").is_err());
        assert_eq!(fs::read(&target).unwrap(), b"DIRC");
        assert!(write_staged_index(&fifo, b"new").is_err());
    }
}
