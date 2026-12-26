use super::*;
use serde_json::json;

#[test]
fn extract_write_targets_and_segment_targets_cover_redirects_tools_and_git() {
    assert_eq!(extract_write_targets("   ", "."), Some(BTreeSet::new()));

    let redir = extract_write_targets("echo hi > out.txt && cat a >> log.txt", ".").unwrap();
    assert!(redir.contains("out.txt"), "{redir:?}");
    assert!(redir.contains("log.txt"), "{redir:?}");

    let cp_mv = extract_write_targets("cp src.rs dst.rs && mv old.rs new.rs", ".").unwrap();
    assert!(cp_mv.contains("dst.rs"), "{cp_mv:?}");
    assert!(cp_mv.contains("new.rs"), "{cp_mv:?}");
    assert!(cp_mv.contains("old.rs"), "{cp_mv:?}");

    let touch_rm = extract_write_targets("touch a.txt && rm b.txt", ".").unwrap();
    assert!(touch_rm.contains("a.txt"), "{touch_rm:?}");
    assert!(touch_rm.contains("b.txt"), "{touch_rm:?}");

    // Read-only git command yields empty write targets, mutating git returns None (opaque)
    assert_eq!(
        extract_write_targets("git status --porcelain", "."),
        Some(BTreeSet::new())
    );
    assert_eq!(extract_write_targets("git reset --hard HEAD", "."), None);
    assert_eq!(extract_write_targets("git status $FLAG", "."), None);

    // Sed in-place and formatter writes
    let sed_in = command_segment_targets("sed -i 's/a/b/' file.rs");
    assert!(sed_in.complete);
    assert!(sed_in.targets.iter().any(|t| t == "file.rs"), "{sed_in:?}");

    let sed_ro = command_segment_targets("sed 's/a/b/' file.rs");
    assert!(sed_ro.complete);
    assert!(sed_ro.targets.is_empty(), "{sed_ro:?}");

    // Shell outputs only excludes command operands
    let only_out = command_segment_literal_targets("cp src.rs dst.rs > report.txt", true);
    assert_eq!(only_out, vec!["report.txt"]);
    let all_t = command_segment_literal_targets("cp src.rs dst.rs > report.txt", false);
    assert!(all_t.contains(&"dst.rs".to_owned()), "{all_t:?}");
    assert!(all_t.contains(&"report.txt".to_owned()), "{all_t:?}");
}

#[test]
fn filter_changes_by_targets_matches_exact_dir_prefix_and_glob() {
    let changes = vec![
        json!({"rel_path": "src/a.rs"}),
        json!({"rel_path": "src/sub/b.rs"}),
        json!({"rel_path": "docs/readme.md"}),
        json!({"rel_path": "tests/c.rs"}),
    ];
    // None means unfiltered (opaque write set)
    assert_eq!(filter_changes_by_targets(&changes, None).len(), 4);
    // Empty slice means no targets matched
    assert!(filter_changes_by_targets(&changes, Some(&[])).is_empty());

    let targets = vec!["src/".to_owned(), "tests/*.rs".to_owned()];
    let kept = filter_changes_by_targets(&changes, Some(&targets));
    let paths: Vec<&str> = kept
        .iter()
        .filter_map(|v| v.get("rel_path").and_then(Value::as_str))
        .collect();
    assert_eq!(paths, vec!["src/a.rs", "src/sub/b.rs", "tests/c.rs"]);
}

#[test]
fn command_effect_verdict_checkout_mutation_and_approval_boundaries() {
    // Pure read-only commands
    for cmd in [
        "",
        "ls -la",
        "cat README.md | head -n 10",
        "git status --porcelain | wc -l",
        "cd packages && pwd",
        "rg -n foo src/",
    ] {
        assert_eq!(command_effect_verdict(cmd, false), "read-only", "{cmd:?}");
        assert_eq!(readonly_command_verdict(cmd), "read-only", "{cmd:?}");
        assert!(!run_command_requires_approval(cmd), "{cmd:?}");
        assert!(!is_destructive_command(cmd), "{cmd:?}");
        assert!(!command_checkout_mutation(cmd, "."), "{cmd:?}");
    }

    // Write / mutating commands
    for cmd in [
        "echo hi > out.txt",
        "sed -i 's/a/b/' src/lib.rs",
        "git commit -m test",
        "git reset --hard HEAD",
        "env FOO=1 ls",
        "cargo build",
        "echo $(date)",
    ] {
        assert_eq!(command_effect_verdict(cmd, false), "writes", "{cmd:?}");
        assert!(is_destructive_command(cmd), "{cmd:?}");
    }
    assert!(run_command_requires_approval("echo hi > out.txt"));
    assert!(command_checkout_mutation("echo hi > out.txt", "."));
    assert!(command_checkout_mutation("sed -i 's/a/b/' a.txt", "."));
    assert!(command_checkout_mutation("git add a.txt", "."));

    // Pytest read-only test-run gate
    assert_eq!(
        command_effect_verdict("pytest -p no:cacheprovider tests/", true),
        "pytest"
    );
    assert_eq!(
        command_effect_verdict("pytest -p no:cacheprovider -o cache_dir=/tmp/c", true),
        "pytest-unsafe"
    );
    assert_eq!(
        command_effect_verdict("pytest tests/", true),
        "pytest-unsafe"
    );
    assert_eq!(
        command_effect_verdict("PYTHONDONTWRITEBYTECODE=0 pytest -p no:cacheprovider", true),
        "pytest-unsafe"
    );
    assert_eq!(
        command_effect_verdict("PYTHONDONTWRITEBYTECODE=1 pytest -p no:cacheprovider", true),
        "read-only"
    );
    assert_eq!(
        command_effect_verdict("pytest -p no:cacheprovider", false),
        "writes"
    );
}

#[test]
fn formatter_writes_and_independent_runtime_command_classified_accurately() {
    let fmt_check = command_segment_formatter_writes("ruff format --check src/app.py");
    assert_eq!(
        fmt_check,
        Some((false, vec!["src/app.py".to_owned()], true, false))
    );
    let fmt_write = command_segment_formatter_writes("ruff format src/app.py");
    assert_eq!(
        fmt_write,
        Some((true, vec!["src/app.py".to_owned()], true, true))
    );
    let check_fix = command_segment_formatter_writes("ruff check --fix src/app.py");
    assert_eq!(
        check_fix,
        Some((true, vec!["src/app.py".to_owned()], true, true))
    );
    assert_eq!(command_segment_formatter_writes("rustfmt src/lib.rs"), None);
    assert!(independent_runtime_command("cargo test --lib"));
    assert!(independent_runtime_command(
        "FOO=1 python3.12 -c 'print(1)'"
    ));
    assert!(!independent_runtime_command("git --version"));
    assert!(!independent_runtime_command("rm -rf build"));
    assert!(!independent_runtime_command("echo $(date)"));
}
