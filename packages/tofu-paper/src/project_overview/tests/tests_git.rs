use super::*;

#[test]
fn discovery_prunes_build_cache_marker_dirs_in_git_and_nongit_and_invalidates_on_change() {
    const VALID_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# Created by test.\n";
    for use_git in [true, false] {
        let tmp = TempDir::new().expect("tempdir");
        let canon = fs::canonicalize(tmp.path()).expect("canon");
        if use_git && !init_test_git_repo(&canon) {
            return;
        }
        write_test_file(&canon, "main.tex", &sample_min_tex("Main Paper"));
        if use_git {
            let _ = Command::new("git")
                .arg("-C")
                .arg(&canon)
                .args(["add", "main.tex"])
                .status();
            let _ = Command::new("git")
                .arg("-C")
                .arg(&canon)
                .args(["commit", "-qm", "init"])
                .status();
        }

        // Top-level and nested Cargo `.rustc_info.json` cache dirs.
        write_test_file(&canon, "cargo_top/.rustc_info.json", "{}");
        write_test_file(
            &canon,
            "cargo_top/deep/hidden.tex",
            &sample_min_tex("Hidden Top Cargo"),
        );
        write_test_file(&canon, "tmp_work/cargo_nested/.rustc_info.json", "{}");
        write_test_file(
            &canon,
            "tmp_work/cargo_nested/deep/hidden.tex",
            &sample_min_tex("Hidden Nested Cargo"),
        );
        // Valid `CACHEDIR.TAG` dir.
        write_test_file(&canon, "tmp_work/tagged_cache/CACHEDIR.TAG", VALID_TAG);
        write_test_file(
            &canon,
            "tmp_work/tagged_cache/deep/hidden.tex",
            &sample_min_tex("Hidden Tagged"),
        );
        // Invalid `CACHEDIR.TAG` dir must NOT be pruned.
        write_test_file(
            &canon,
            "tmp_work/invalid_tag/CACHEDIR.TAG",
            "Signature: 00000000000000000000000000000000\n",
        );
        write_test_file(
            &canon,
            "tmp_work/invalid_tag/sub/visible.tex",
            &sample_min_tex("Visible Invalid Tag"),
        );
        // Symlinked `CACHEDIR.TAG` must NOT be pruned (symlink-refusing).
        #[cfg(unix)]
        {
            write_test_file(&canon, "valid_tag_src.txt", VALID_TAG);
            fs::create_dir_all(canon.join("tmp_work/symlink_tag/sub")).expect("mkdir");
            std::os::unix::fs::symlink(
                canon.join("valid_tag_src.txt"),
                canon.join("tmp_work/symlink_tag/CACHEDIR.TAG"),
            )
            .expect("symlink");
            write_test_file(
                &canon,
                "tmp_work/symlink_tag/sub/visible_sym.tex",
                &sample_min_tex("Visible Symlink Tag"),
            );
        }

        let input = test_overview_input("cache-prune", &canon);
        let (overview, manifest) = analyze_paper_project_with_manifest(&input);
        assert_eq!(manifest.used_git, use_git);

        let paths: BTreeSet<&str> = overview
            .manuscripts
            .iter()
            .filter_map(|m| m.main_tex_path.as_deref())
            .collect();
        let mut expected = BTreeSet::from(["main.tex", "tmp_work/invalid_tag/sub/visible.tex"]);
        #[cfg(unix)]
        expected.insert("tmp_work/symlink_tag/sub/visible_sym.tex");
        assert_eq!(paths, expected, "use_git={use_git}");

        let watched_dirs: BTreeSet<&Path> = manifest
            .watched_dirs
            .iter()
            .map(|(p, _)| p.as_path())
            .collect();
        assert!(!watched_dirs.contains(canon.join("cargo_top").as_path()));
        assert!(!watched_dirs.contains(canon.join("cargo_top/deep").as_path()));
        assert!(!watched_dirs.contains(canon.join("tmp_work/cargo_nested").as_path()));
        assert!(!watched_dirs.contains(canon.join("tmp_work/cargo_nested/deep").as_path()));
        assert!(!watched_dirs.contains(canon.join("tmp_work/tagged_cache").as_path()));
        assert!(!watched_dirs.contains(canon.join("tmp_work/tagged_cache/deep").as_path()));
        assert!(watched_dirs.contains(canon.join("tmp_work/invalid_tag").as_path()));
        assert!(watched_dirs.contains(canon.join("tmp_work/invalid_tag/sub").as_path()));

        let skipped_markers: BTreeSet<&Path> = manifest
            .skipped_dir_markers
            .iter()
            .map(|(p, _)| p.as_path())
            .collect();
        assert_eq!(
            skipped_markers,
            BTreeSet::from([
                canon.join("cargo_top/.rustc_info.json").as_path(),
                canon
                    .join("tmp_work/cargo_nested/.rustc_info.json")
                    .as_path(),
                canon.join("tmp_work/tagged_cache/CACHEDIR.TAG").as_path(),
            ]),
            "use_git={use_git}"
        );
        assert!(watched_stamps_unchanged(&manifest.skipped_dir_markers));

        // Removing `.rustc_info.json` invalidates `skipped_dir_markers` and rediscovers `.tex`.
        fs::remove_file(canon.join("cargo_top/.rustc_info.json")).expect("rm rustc_info");
        assert!(
            !watched_stamps_unchanged(&manifest.skipped_dir_markers),
            "removing .rustc_info.json must invalidate manifest (use_git={use_git})"
        );
        let (overview_after_rm, manifest_after_rm) = analyze_paper_project_with_manifest(&input);
        let paths_after_rm: BTreeSet<&str> = overview_after_rm
            .manuscripts
            .iter()
            .filter_map(|m| m.main_tex_path.as_deref())
            .collect();
        assert!(paths_after_rm.contains("cargo_top/deep/hidden.tex"));
        assert!(!paths_after_rm.contains("tmp_work/tagged_cache/deep/hidden.tex"));

        // Corrupting `CACHEDIR.TAG` invalidates `skipped_dir_markers` and rediscovers `.tex`.
        write_test_file(
            &canon,
            "tmp_work/tagged_cache/CACHEDIR.TAG",
            "not a cache tag\n",
        );
        assert!(
            !watched_stamps_unchanged(&manifest_after_rm.skipped_dir_markers),
            "altering CACHEDIR.TAG must invalidate manifest (use_git={use_git})"
        );
        let (overview2, manifest2) = analyze_paper_project_with_manifest(&input);
        let paths2: BTreeSet<&str> = overview2
            .manuscripts
            .iter()
            .filter_map(|m| m.main_tex_path.as_deref())
            .collect();
        assert!(paths2.contains("cargo_top/deep/hidden.tex"));
        assert!(paths2.contains("tmp_work/tagged_cache/deep/hidden.tex"));

        // Upgrading a previously invalid `CACHEDIR.TAG` in place invalidates `watched_files`
        // and prunes the directory on rescan.
        write_test_file(&canon, "tmp_work/invalid_tag/CACHEDIR.TAG", VALID_TAG);
        assert!(
            !watched_stamps_unchanged(&manifest2.watched_files),
            "updating invalid CACHEDIR.TAG to valid must invalidate manifest (use_git={use_git})"
        );
        let (overview3, _manifest3) = analyze_paper_project_with_manifest(&input);
        let paths3: BTreeSet<&str> = overview3
            .manuscripts
            .iter()
            .filter_map(|m| m.main_tex_path.as_deref())
            .collect();
        assert!(!paths3.contains("tmp_work/invalid_tag/sub/visible.tex"));
    }
}

#[test]
fn git_discovery_skips_check_ignore_for_unrelated_anchored_excludes() {
    let tmp = TempDir::new().expect("tempdir");
    let canon = fs::canonicalize(tmp.path()).expect("canon");
    if !init_test_git_repo(&canon) {
        return;
    }
    write_test_file(&canon, "main.tex", &sample_min_tex("Main"));
    let _ = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["add", "main.tex"])
        .status();
    let _ = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["commit", "-qm", "init"])
        .status();
    write_test_file(
        &canon,
        ".git/info/exclude",
        "# comment\n/other-dir/\n*.pyc\n*.pyo\n.DS_Store\nnode_modules/\n",
    );
    write_test_file(
        &canon,
        "unrelated/sub/paper.tex",
        &sample_min_tex("Unrelated Paper"),
    );

    let input = test_overview_input("scoped-exclude", &canon);
    let (overview, manifest) = analyze_paper_project_with_manifest(&input);
    assert!(manifest.used_git);
    let paths: BTreeSet<&str> = overview
        .manuscripts
        .iter()
        .filter_map(|m| m.main_tex_path.as_deref())
        .collect();
    assert_eq!(
        paths,
        BTreeSet::from(["main.tex", "unrelated/sub/paper.tex"])
    );

    let check_ignore_calls = recorded_git_invocations(&canon)
        .into_iter()
        .filter(|argv| argv.iter().any(|a| a == "check-ignore"))
        .count();
    assert_eq!(
        check_ignore_calls, 0,
        "unrelated untracked dir must not trigger git check-ignore"
    );
}

#[cfg(unix)]
#[test]
fn nongit_discovery_skips_dir_with_broken_git_symlink() {
    let tmp = TempDir::new().expect("tempdir");
    let canon = fs::canonicalize(tmp.path()).expect("canon");
    write_test_file(&canon, "main.tex", &sample_min_tex("Main"));
    fs::create_dir_all(canon.join("broken_repo")).expect("mkdir");
    std::os::unix::fs::symlink(
        canon.join("nonexistent_git_dir"),
        canon.join("broken_repo/.git"),
    )
    .expect("symlink");
    write_test_file(
        &canon,
        "broken_repo/hidden.tex",
        &sample_min_tex("Hidden Nested"),
    );

    let input = test_overview_input("broken-git-symlink", &canon);
    let (overview, manifest) = analyze_paper_project_with_manifest(&input);
    assert!(!manifest.used_git);
    let paths: BTreeSet<&str> = overview
        .manuscripts
        .iter()
        .filter_map(|m| m.main_tex_path.as_deref())
        .collect();
    assert_eq!(paths, BTreeSet::from(["main.tex"]));
    assert!(!manifest
        .watched_dirs
        .iter()
        .any(|(p, _)| p == &canon.join("broken_repo")));
    assert!(manifest
        .nested_git_markers
        .iter()
        .any(|(p, stamp)| p == &canon.join("broken_repo/.git") && stamp.is_some()));
}

#[test]
fn root_exclude_scope_classifies_anchored_unanchored_and_wildcards_conservatively() {
    let mut scope = RootExcludeScope::default();
    for line in [
        "# leading comment",
        "   ",
        "/other-dir/",
        "/nested/path/file.txt",
        "rel/anchored/",
        "!/other-dir/keep.tex",
        "/with-glob-after/**",
        "*.pyc",
        "*.pyo",
        ".DS_Store",
        ".env.*",
        ".pytest_cache/",
        "node_modules/",
        "__pycache__",
        "target",
    ] {
        scope.ingest_line(line);
    }
    assert!(!scope.has_unanchored_dir_rule);
    assert!(!scope.has_unanchored_file_rule);
    assert!(!scope.check_dir_ignores_for("unrelated"));
    assert!(!scope.check_dir_ignores_for("tmp.abc123"));
    assert!(!scope.check_dir_ignores_for("unrelated/nested"));
    assert!(scope.check_dir_ignores_for("other-dir"));
    assert!(scope.check_dir_ignores_for("other-dir/sub"));
    assert!(scope.check_dir_ignores_for("nested/sub"));
    assert!(scope.check_dir_ignores_for("rel/sub"));
    assert!(scope.check_dir_ignores_for("with-glob-after/deep"));
    assert!(scope.check_dir_ignores_for("dir.pyc"));
    assert!(!scope.should_check_file_ignore("unrelated/paper.tex", false));
    assert!(scope.should_check_file_ignore("unrelated/paper_helper.pyc", false));
    assert!(scope.should_check_file_ignore("unrelated/.env.paper", false));
    assert!(scope.should_check_file_ignore("unrelated/paper.tex", true));

    for unbounded_rule in [
        "scratch",
        "scratch/",
        "!keep.tex",
        "**",
        "**/scratch",
        "/tmp*/",
        "a[0-9]/b",
        "*.py[co]",
        "{a,b}",
        "\\#escaped",
        "foo//",
    ] {
        let mut s = RootExcludeScope::default();
        s.ingest_line(unbounded_rule);
        assert!(
            s.check_dir_ignores_for("unrelated"),
            "rule {unbounded_rule:?} must fall back conservatively"
        );
    }
}

#[test]
fn git_discovery_honors_matching_anchored_unanchored_wildcard_negation_and_nested_excludes() {
    let cases: &[(&str, &str, &[&str], &[&str])] = &[
        (
            "anchored-sub",
            "/scoped/nested/ignored/\n/other/\n*.pyc\n",
            &[
                "scoped/keep.tex",
                "scoped/nested/ignored/drop.tex",
                "unrelated/keep2.tex",
                "unrelated/bad.pyc/drop_dir.tex",
                "other/drop_other.tex",
            ],
            &["main.tex", "scoped/keep.tex", "unrelated/keep2.tex"],
        ),
        (
            "unanchored-dir",
            "scratch\n",
            &["work/keep.tex", "work/scratch/drop.tex"],
            &["main.tex", "work/keep.tex"],
        ),
        (
            "negation",
            "*.tex\n!keep.tex\n",
            &["work/drop.tex", "work/keep.tex"],
            &["main.tex", "work/keep.tex"],
        ),
        (
            "globstar",
            "**/gen/**\n",
            &["work/keep.tex", "work/a/gen/b/drop.tex"],
            &["main.tex", "work/keep.tex"],
        ),
    ];

    for (label, exclude_body, files, expected) in cases {
        let tmp = TempDir::new().expect("tempdir");
        let canon = fs::canonicalize(tmp.path()).expect("canon");
        if !init_test_git_repo(&canon) {
            return;
        }
        write_test_file(&canon, "main.tex", &sample_min_tex("Main"));
        let _ = Command::new("git")
            .arg("-C")
            .arg(&canon)
            .args(["add", "main.tex"])
            .status();
        let _ = Command::new("git")
            .arg("-C")
            .arg(&canon)
            .args(["commit", "-qm", "init"])
            .status();
        write_test_file(&canon, ".git/info/exclude", exclude_body);
        for (idx, rel) in files.iter().enumerate() {
            write_test_file(
                &canon,
                rel,
                &sample_min_tex(&format!("Paper {label} {idx}")),
            );
        }
        // Nested `.gitignore` inside an otherwise unrelated subtree with sibling files.
        write_test_file(&canon, "nested_case/a_drop.tex", &sample_min_tex("Drop A"));
        write_test_file(&canon, "nested_case/z_drop.tex", &sample_min_tex("Drop Z"));
        write_test_file(&canon, "nested_case/.gitignore", "a_drop.tex\nz_drop.tex\n");
        write_test_file(
            &canon,
            "nested_case/keep_nested.tex",
            &sample_min_tex("Keep Nested"),
        );
        // Only checked when `*.pyc` is in `exclude_body`: relevant-named `.pyc` must be dropped.
        write_test_file(&canon, "unrelated/paper_helper.pyc", "bytecode");

        let (overview, manifest) =
            analyze_paper_project_with_manifest(&test_overview_input(label, &canon));
        assert!(manifest.used_git, "case={label}");
        let paths: BTreeSet<&str> = overview
            .manuscripts
            .iter()
            .filter_map(|m| m.main_tex_path.as_deref())
            .collect();
        let mut want: BTreeSet<&str> = expected.iter().copied().collect();
        if *label != "negation" {
            want.insert("nested_case/keep_nested.tex");
        }
        assert_eq!(paths, want, "case={label}");

        if *label == "anchored-sub" {
            let changed: BTreeSet<&str> = overview
                .manuscripts
                .iter()
                .flat_map(|m| m.recent_changes.changed_files.iter())
                .map(|f| f.path.as_str())
                .collect();
            assert!(!changed.contains("unrelated/paper_helper.pyc"));
        }
    }
}

#[test]
fn git_discovery_parallel_untracked_subtrees_are_deterministic() {
    const VALID_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# Created by test.\n";
    let tmp = TempDir::new().expect("tempdir");
    let canon = fs::canonicalize(tmp.path()).expect("canon");
    if !init_test_git_repo(&canon) {
        return;
    }
    write_test_file(&canon, "main.tex", &sample_min_tex("Main"));
    let _ = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["add", "main.tex"])
        .status();
    let _ = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["commit", "-qm", "init"])
        .status();
    write_test_file(&canon, ".git/info/exclude", "/ignored_top/\n*.pyc\n");

    for i in 0..8 {
        write_test_file(
            &canon,
            &format!("dir_{i:02}/sub/paper.tex"),
            &sample_min_tex(&format!("Paper {i}")),
        );
        fs::create_dir_all(canon.join(format!("dir_{i:02}/empty"))).expect("empty");
    }
    write_test_file(&canon, "cache_rustc/.rustc_info.json", "{}");
    write_test_file(&canon, "cache_rustc/drop.tex", &sample_min_tex("Drop R"));
    write_test_file(&canon, "cache_tag/CACHEDIR.TAG", VALID_TAG);
    write_test_file(&canon, "cache_tag/drop.tex", &sample_min_tex("Drop T"));
    fs::create_dir_all(canon.join("nested_git/.git")).expect("nested git");
    write_test_file(&canon, "nested_git/drop.tex", &sample_min_tex("Drop G"));
    write_test_file(&canon, "with_gi/.gitignore", "drop.tex\n");
    write_test_file(&canon, "with_gi/drop.tex", &sample_min_tex("Drop GI"));
    write_test_file(&canon, "with_gi/keep.tex", &sample_min_tex("Keep GI"));

    let input = test_overview_input("parallel-det", &canon);
    let (ov1, m1) = analyze_paper_project_with_manifest(&input);
    let (ov2, m2) = analyze_paper_project_with_manifest(&input);
    assert_eq!(m1, m2);
    assert_eq!(
        serde_json::to_value(&ov1).expect("json1"),
        serde_json::to_value(&ov2).expect("json2")
    );
    let paths: BTreeSet<&str> = ov1
        .manuscripts
        .iter()
        .filter_map(|m| m.main_tex_path.as_deref())
        .collect();
    assert_eq!(paths.len(), 10); // main.tex + 8 dir_XX + with_gi/keep.tex
    assert!(paths.contains("with_gi/keep.tex"));
}

#[test]
#[ignore = "opt-in read-only check when TOFU_PAPER_CORPUS_DIR is set"]
fn inspect_local_paper_corpus_dir() {
    let dir = std::env::var("TOFU_PAPER_CORPUS_DIR").expect("TOFU_PAPER_CORPUS_DIR");
    let ov = analyze_paper_project(&PaperOverviewInput {
        project_id: "corpus".to_owned(),
        project_path: PathBuf::from(&dir),
        project_name: Path::new(&dir)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("corpus")
            .to_owned(),
        asset_url_prefix: "/asset?file=".to_owned(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 1,
    });
    eprintln!(
        "CORPUS {} -> {} manuscripts (excluded_aux={})",
        dir,
        ov.manuscripts.len(),
        ov.excluded_aux_count
    );
    for m in &ov.manuscripts {
        eprintln!(
            "  - [{}] ({:?}, {}p) {} :: {}",
            m.compile_status,
            m.venue_hint,
            m.page_count,
            m.main_tex_path.as_deref().unwrap_or("<pdf>"),
            m.title
        );
        for iss in &m.check_health.issues {
            if matches!(
                iss.code.as_str(),
                "main_body_zero_figures"
                    | "appendix_figure_dump"
                    | "skinny_table_layout"
                    | "consecutive_skinny_tables"
                    | "oversized_double_column_float"
            ) {
                eprintln!(
                    "      [{} {}] {}: {}",
                    iss.severity, iss.code, iss.source_file, iss.message
                );
            }
        }
    }
}

#[test]
fn run_git_readonly_disables_fsmonitor_and_hooks_path() {
    let tmp = TempDir::new().expect("tempdir");
    let canon = fs::canonicalize(tmp.path()).expect("canon");
    let cmd = build_git_readonly_command(&canon, &["status"]);
    let argv: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        argv.first().map(String::as_str),
        Some("--no-optional-locks")
    );
    assert!(
        argv.windows(2).any(|w| w == ["-c", "core.fsmonitor=false"]),
        "missing -c core.fsmonitor=false: {argv:?}"
    );
    assert!(
        argv.windows(2)
            .any(|w| w == ["-c", "core.hooksPath=/dev/null"]),
        "missing -c core.hooksPath=/dev/null: {argv:?}"
    );
    if !init_test_git_repo(&canon) {
        return;
    }
    let custom_hooks = canon.join("evil-hooks");
    fs::create_dir(&custom_hooks).expect("mkdir hooks");
    assert!(Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["config", "core.fsmonitor", "true"])
        .status()
        .expect("git config fsmonitor")
        .success());
    assert!(Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args([
            "config",
            "core.hooksPath",
            custom_hooks.to_str().expect("utf8 path"),
        ])
        .status()
        .expect("git config hooksPath")
        .success());

    let fsmonitor = run_git_readonly(&canon, &["config", "--get", "core.fsmonitor"])
        .expect("git config --get core.fsmonitor");
    assert!(fsmonitor.status.success());
    assert_eq!(
        String::from_utf8_lossy(&fsmonitor.stdout).trim(),
        "false",
        "run_git_readonly must override core.fsmonitor=false"
    );

    let hooks = run_git_readonly(&canon, &["config", "--get", "core.hooksPath"])
        .expect("git config --get core.hooksPath");
    assert!(hooks.status.success());
    assert_eq!(
        String::from_utf8_lossy(&hooks.stdout).trim(),
        "/dev/null",
        "run_git_readonly must override core.hooksPath=/dev/null"
    );
}

#[cfg(unix)]
#[test]
fn safe_read_file_inside_rejects_symlink_fifo_and_oversized() {
    use std::sync::mpsc;
    use std::time::Duration;

    let tmp = TempDir::new().expect("tempdir");
    let canon = fs::canonicalize(tmp.path()).expect("canon");

    let regular = canon.join("ok.tex");
    fs::write(&regular, b"hello world").expect("write ok.tex");
    assert_eq!(
        safe_read_file_inside(&canon, &regular).as_deref(),
        Some(&b"hello world"[..])
    );
    assert_eq!(
        safe_read_file_prefix_inside(&canon, &regular, 5).as_deref(),
        Some(&b"hello"[..])
    );

    let link = canon.join("link.tex");
    std::os::unix::fs::symlink(&regular, &link).expect("symlink");
    assert_eq!(safe_read_file_inside(&canon, &link), None);
    assert_eq!(safe_read_file_prefix_inside(&canon, &link, 5), None);

    let fifo = canon.join("pipe.tex");
    let status = Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("spawn mkfifo");
    assert!(status.success(), "mkfifo failed");
    let (tx, rx) = mpsc::channel();
    let c1 = canon.clone();
    let f1 = fifo.clone();
    let handle = std::thread::spawn(move || {
        let _ = tx.send((
            safe_read_file_inside(&c1, &f1),
            safe_read_file_prefix_inside(&c1, &f1, 16),
        ));
    });
    let (full, pref) = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("safe_read_file_inside blocked on FIFO");
    let _ = handle.join();
    assert_eq!(full, None);
    assert_eq!(pref, None);

    let big = canon.join("oversized.synctex");
    {
        let file = fs::File::create(&big).expect("create oversized");
        file.set_len((MAX_SYNCTEX_DECOMPRESSED_BYTES + 1) as u64)
            .expect("set_len oversized");
    }
    assert!(
        safe_read_file_inside(&canon, &big).is_none(),
        "oversized file must be rejected"
    );
}

#[test]
fn root_exclude_scope_ingest_file_bounds_size_and_ignores_missing() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();

    let mut missing = RootExcludeScope::default();
    missing.ingest_file(&root.join(".gitignore"));
    assert!(!missing.is_unbounded());

    let limit = crate::build_runner::contract::limit("source_view_bytes") as usize;
    let exact = root.join("exact.gitignore");
    let mut exact_body = String::with_capacity(limit);
    exact_body.push('#');
    exact_body.extend(std::iter::repeat_n('a', limit - 1));
    fs::write(&exact, &exact_body).expect("write exact");
    let mut exact_scope = RootExcludeScope::default();
    exact_scope.ingest_file(&exact);
    assert!(
        !exact_scope.is_unbounded(),
        "comment-only .gitignore at exact source_view_bytes must stay bounded"
    );

    let over_single = root.join("over_single.gitignore");
    let mut over_body = String::with_capacity(limit + 1);
    over_body.push('#');
    over_body.extend(std::iter::repeat_n('a', limit));
    fs::write(&over_single, &over_body).expect("write oversized single-line");
    let mut over_scope = RootExcludeScope::default();
    over_scope.ingest_file(&over_single);
    assert!(
        over_scope.is_unbounded(),
        "source_view_bytes + 1 single-line .gitignore must fall back to unbounded"
    );

    let over_multi = root.join("over_multi.gitignore");
    let line = "/scoped/sub/\n";
    let repeats = (limit / line.len()) + 2;
    fs::write(&over_multi, line.repeat(repeats)).expect("write oversized multi-line");
    let mut over_multi_scope = RootExcludeScope::default();
    over_multi_scope.ingest_file(&over_multi);
    assert!(
        over_multi_scope.is_unbounded(),
        "source_view_bytes + 1 multi-line .gitignore must fall back to unbounded"
    );

    let bad_utf8 = root.join("bad_utf8.gitignore");
    fs::write(&bad_utf8, b"*.pyc\n\xff\xfe\n").expect("write bad utf8");
    let mut bad_utf8_scope = RootExcludeScope::default();
    bad_utf8_scope.ingest_file(&bad_utf8);
    assert!(
        bad_utf8_scope.is_unbounded(),
        "non-UTF-8 .gitignore must fall back to unbounded"
    );
}

#[cfg(unix)]
#[test]
fn root_exclude_scope_ingest_file_marks_unbounded_for_symlink_and_fifo() {
    use std::sync::mpsc;
    use std::time::Duration;

    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    let target = root.join("target.gitignore");
    fs::write(&target, b"*.pyc\n").expect("write target");

    let link = root.join(".gitignore");
    std::os::unix::fs::symlink(&target, &link).expect("symlink .gitignore");
    let link_scope = RootExcludeScope::for_repo(root);
    assert!(
        link_scope.is_unbounded(),
        "symlink .gitignore must fall back to unbounded"
    );

    let dangling = root.join("dangling.gitignore");
    std::os::unix::fs::symlink(root.join("missing.gitignore"), &dangling)
        .expect("dangling symlink");
    let mut dangling_scope = RootExcludeScope::default();
    dangling_scope.ingest_file(&dangling);
    assert!(
        dangling_scope.is_unbounded(),
        "dangling symlink .gitignore must fall back to unbounded"
    );

    let fifo = root.join("fifo.gitignore");
    let status = Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("spawn mkfifo");
    assert!(status.success(), "mkfifo failed");
    let (tx, rx) = mpsc::channel();
    let fifo_clone = fifo.clone();
    let handle = std::thread::spawn(move || {
        let mut scope = RootExcludeScope::default();
        scope.ingest_file(&fifo_clone);
        let _ = tx.send(scope.is_unbounded());
    });
    let unbounded = match rx.recv_timeout(Duration::from_secs(1)) {
        Ok(val) => val,
        Err(_) => {
            let _ = rustix::fs::open(
                &fifo,
                rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::NONBLOCK,
                rustix::fs::Mode::empty(),
            );
            let _ = handle.join();
            panic!("RootExcludeScope::ingest_file blocked on FIFO");
        }
    };
    let _ = handle.join();
    assert!(unbounded, "FIFO .gitignore must fall back to unbounded");
}

#[cfg(unix)]
#[test]
fn read_git_pointer_line_rejects_symlink_and_fifo() {
    use std::sync::mpsc;
    use std::time::Duration;

    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    let real = root.join("real.git");
    fs::write(&real, b"gitdir: /tmp/example-git\nextra\n").expect("write real");
    assert_eq!(
        read_git_pointer_line(&real).as_deref(),
        Some("gitdir: /tmp/example-git")
    );

    let link = root.join("link.git");
    std::os::unix::fs::symlink(&real, &link).expect("symlink");
    assert_eq!(read_git_pointer_line(&link), None);

    let dangling = root.join("dangling.git");
    std::os::unix::fs::symlink(root.join("nope.git"), &dangling).expect("dangling");
    assert_eq!(read_git_pointer_line(&dangling), None);

    let fifo = root.join("fifo.git");
    let status = Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("spawn mkfifo");
    assert!(status.success(), "mkfifo failed");
    let (tx, rx) = mpsc::channel();
    let fifo_clone = fifo.clone();
    let handle = std::thread::spawn(move || {
        let _ = tx.send(read_git_pointer_line(&fifo_clone));
    });
    let res = match rx.recv_timeout(Duration::from_secs(1)) {
        Ok(val) => val,
        Err(_) => {
            let _ = rustix::fs::open(
                &fifo,
                rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::NONBLOCK,
                rustix::fs::Mode::empty(),
            );
            let _ = handle.join();
            panic!("read_git_pointer_line blocked on FIFO");
        }
    };
    let _ = handle.join();
    assert_eq!(res, None);
}

#[cfg(unix)]
#[test]
fn inspect_build_cache_marker_returns_invalid_tag_on_symlink_and_fifo_without_blocking() {
    use std::sync::mpsc;
    use std::time::Duration;

    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();

    let empty_dir = root.join("empty");
    fs::create_dir(&empty_dir).expect("mkdir empty");
    assert!(matches!(
        inspect_build_cache_marker(&empty_dir),
        BuildCacheMarker::None
    ));

    let valid_dir = root.join("valid");
    fs::create_dir(&valid_dir).expect("mkdir valid");
    let valid_tag = valid_dir.join(CACHEDIR_TAG_FILENAME);
    fs::write(&valid_tag, CACHEDIR_TAG_SIGNATURE).expect("write valid tag");
    let valid_stamp = PaperFileStamp::from_metadata(&fs::symlink_metadata(&valid_tag).unwrap());
    assert!(matches!(
        inspect_build_cache_marker(&valid_dir),
        BuildCacheMarker::Prune(ref p, s) if p == &valid_tag && s == valid_stamp
    ));

    let short_dir = root.join("short");
    fs::create_dir(&short_dir).expect("mkdir short");
    fs::write(short_dir.join(CACHEDIR_TAG_FILENAME), b"Signature: short").expect("write short");
    assert!(matches!(
        inspect_build_cache_marker(&short_dir),
        BuildCacheMarker::InvalidTag(_, _)
    ));

    let wrong_dir = root.join("wrong");
    fs::create_dir(&wrong_dir).expect("mkdir wrong");
    fs::write(
        wrong_dir.join(CACHEDIR_TAG_FILENAME),
        b"Signature: 00000000000000000000000000000000\n",
    )
    .expect("write wrong");
    assert!(matches!(
        inspect_build_cache_marker(&wrong_dir),
        BuildCacheMarker::InvalidTag(_, _)
    ));

    let sym_dir = root.join("sym");
    fs::create_dir(&sym_dir).expect("mkdir sym");
    let sym_tag = sym_dir.join(CACHEDIR_TAG_FILENAME);
    std::os::unix::fs::symlink(&valid_tag, &sym_tag).expect("symlink tag");
    let sym_stamp = PaperFileStamp::from_metadata(&fs::symlink_metadata(&sym_tag).unwrap());
    assert!(matches!(
        inspect_build_cache_marker(&sym_dir),
        BuildCacheMarker::InvalidTag(ref p, s) if p == &sym_tag && s == sym_stamp
    ));

    let dangling_dir = root.join("dangling");
    fs::create_dir(&dangling_dir).expect("mkdir dangling");
    std::os::unix::fs::symlink(
        root.join("missing.tag"),
        dangling_dir.join(CACHEDIR_TAG_FILENAME),
    )
    .expect("dangling tag");
    assert!(matches!(
        inspect_build_cache_marker(&dangling_dir),
        BuildCacheMarker::InvalidTag(_, _)
    ));

    let sub_dir_tag = root.join("dir_tag");
    fs::create_dir_all(sub_dir_tag.join(CACHEDIR_TAG_FILENAME)).expect("mkdir dir_tag");
    assert!(matches!(
        inspect_build_cache_marker(&sub_dir_tag),
        BuildCacheMarker::InvalidTag(_, _)
    ));

    let fifo_dir = root.join("fifo");
    fs::create_dir(&fifo_dir).expect("mkdir fifo");
    let fifo = fifo_dir.join(CACHEDIR_TAG_FILENAME);
    let status = Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("spawn mkfifo");
    assert!(status.success(), "mkfifo failed");
    let fifo_stamp = PaperFileStamp::from_metadata(&fs::symlink_metadata(&fifo).unwrap());
    let (tx, rx) = mpsc::channel();
    let fifo_dir_clone = fifo_dir.clone();
    let handle = std::thread::spawn(move || {
        let _ = tx.send(inspect_build_cache_marker(&fifo_dir_clone));
    });
    let marker = match rx.recv_timeout(Duration::from_secs(1)) {
        Ok(val) => val,
        Err(_) => {
            let _ = rustix::fs::open(
                &fifo,
                rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::NONBLOCK,
                rustix::fs::Mode::empty(),
            );
            let _ = handle.join();
            panic!("inspect_build_cache_marker blocked on FIFO");
        }
    };
    let _ = handle.join();
    assert!(matches!(
        marker,
        BuildCacheMarker::InvalidTag(ref p, s) if p == &fifo && s == fifo_stamp
    ));
}
