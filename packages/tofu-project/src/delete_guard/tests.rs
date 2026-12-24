use std::collections::HashMap;

use super::*;

#[test]
fn delete_guard_catches_shallow_and_unset_collapse_and_allows_safe_deep() {
    let env: HashMap<String, String> = HashMap::new();
    let v1 = catastrophic_delete_detail(
        "rm -rf /",
        Some("/tmp/ws/sub"),
        Some(env.clone()),
        "/home/test",
        2,
        None,
    );
    assert!(v1.is_some());
    assert_eq!(v1.as_ref().unwrap().1, "shallow");

    let v2 = catastrophic_delete_detail(
        "rm -rf \"$UNSET/\"",
        Some("/tmp/ws/sub"),
        Some(env.clone()),
        "/home/test",
        2,
        None,
    );
    assert!(v2.is_some());
    assert!(v2.as_ref().unwrap().2.contains("$UNSET"));

    let v3 = catastrophic_delete_detail(
        "D=/tmp/a/b; rm -rf \"$D\"",
        Some("/tmp/ws/sub"),
        Some(env.clone()),
        "/home/test",
        2,
        None,
    );
    assert!(v3.is_none());

    let v4 = catastrophic_delete_detail(
        "echo 'rm -rf /'",
        Some("/tmp/ws/sub"),
        Some(env),
        "/home/test",
        2,
        None,
    );
    assert!(v4.is_none());
}

#[test]
fn could_run_delete_enforces_word_boundaries() {
    assert!(!could_run_delete(""));
    assert!(!could_run_delete("echo format platform arm"));
    assert!(!could_run_delete("cat my-rm rm.txt unlink_file arm64"));
    assert!(could_run_delete("rm -rf /tmp/a"));
    assert!(could_run_delete("/bin/rm foo"));
    assert!(could_run_delete("rmdir /tmp/empty"));
    assert!(could_run_delete("unlink /tmp/file"));
    assert!(could_run_delete("echo hi;rm a"));
}

#[test]
fn delete_guard_blocks_shallow_home_workspace_glob_unset_and_control_flow() {
    let env: HashMap<String, String> = HashMap::new();
    let judge = |cmd: &str| {
        catastrophic_delete_detail(
            cmd,
            Some("/tmp/ws/sub"),
            Some(env.clone()),
            "/home/test",
            2,
            None,
        )
    };

    // Shallow & root & glob collapse
    for cmd in [
        "rm -rf /",
        "rm -rf /etc",
        "rm -rf /*",
        "rm -rf /tmp/*",
        "rm -rf /tmp/..",
        "unlink /etc",
        "cd / && rm -rf etc",
        "D=/; rm -rf \"$D\"",
        "D=/tmp/a/b; unset D; rm -rf \"$D/\"",
        "for p in /tmp/a/b /etc; do rm -rf \"$p\"; done",
        "if false; then rm -rf /tmp/a/b; else rm -rf /etc; fi",
        "case x in x) rm -rf /etc;; esac",
        "nuke() { rm -rf \"$1\"; }; nuke /etc",
        "alias nuke='rm -rf'; nuke /etc",
        "eval 'rm -rf /etc'",
        "sudo rm -rf /etc",
        "env FOO=1 rm -rf /etc",
        "sh -c 'rm -rf /etc'",
        "bash <<'EOF'\nrm -rf /etc\nEOF",
        "echo 'rm -rf /etc' | sh",
        "xargs -0 rm -rf /etc",
        "find /tmp/ws/sub -exec rm -rf /etc +",
        "setsid rm -rf /etc",
    ] {
        let verdict = judge(cmd).unwrap_or_else(|| panic!("must block {cmd:?}"));
        assert_eq!(
            verdict.1, "shallow",
            "wrong reason for {cmd:?}: {verdict:?}"
        );
    }

    // Unset variable collapse names the offending variable
    let unset_brace = judge("rm -rf \"${EMPTY_DIR}/\"").expect("must block unset var");
    assert_eq!(unset_brace.1, "shallow");
    assert!(
        unset_brace.2.contains("$EMPTY_DIR"),
        "missing var name in {:?}",
        unset_brace.2
    );

    // Home directory protection
    for cmd in [
        "rm -rf ~",
        "rm -rf ~/",
        "rm -rf \"$HOME\"",
        "rm -rf /home/test",
    ] {
        let verdict = judge(cmd).unwrap_or_else(|| panic!("must block home {cmd:?}"));
        assert_eq!(verdict.1, "home", "wrong reason for {cmd:?}: {verdict:?}");
    }

    // Workspace directory itself and parent
    for cmd in ["rm -rf .", "rm -rf ./", "rm -rf /tmp/ws/sub", "rm -rf .."] {
        let verdict = judge(cmd).unwrap_or_else(|| panic!("must block workspace {cmd:?}"));
        assert_eq!(
            verdict.1, "workspace",
            "wrong reason for {cmd:?}: {verdict:?}"
        );
    }

    // Zero false positives on safe deep paths, quoted strings, and data heredocs
    for safe in [
        "rm -rf /tmp/ws/sub/target/debug",
        "rm -f build/output.o",
        "echo \"rm -rf /\"",
        "grep -n 'rm -rf /etc' README.md",
        "cat <<'EOF'\nrm -rf /\nunlink /etc/passwd\nEOF",
        "printf '%s\n' 'rm -rf ~'",
        "git status",
    ] {
        let verdict = judge(safe);
        assert!(verdict.is_none(), "false positive on {safe:?}: {verdict:?}");
    }
}

#[test]
fn delete_guard_enforces_workspace_containment_symlink_escape_and_git_metadata() {
    let dir = crate::tempdir_guard::TempDirGuard::new("delete-guard-").unwrap();
    let base = dir.path().canonicalize().unwrap();
    let ws = base.join("workspace");
    let outside = base.join("outside_victim");
    std::fs::create_dir_all(ws.join(".git")).unwrap();
    std::fs::write(ws.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::create_dir_all(ws.join("sub/cache")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let escape_link = ws.join("sub/escape");
    crate::fs_compat::symlink_auto(&outside, &escape_link).unwrap();

    let ws_str = ws.to_string_lossy().into_owned();
    let outside_str = outside.to_string_lossy().into_owned();
    let env: HashMap<String, String> = HashMap::new();

    // Safe deep delete inside workspace is allowed
    let ok = catastrophic_delete_detail(
        "rm -rf sub/cache",
        Some(&ws_str),
        Some(env.clone()),
        "/home/test",
        2,
        Some(ws_str.clone()),
    );
    assert!(
        ok.is_none(),
        "in-workspace deep subdir must be allowed: {ok:?}"
    );

    // Direct outside-workspace path is blocked by containment
    let out = catastrophic_delete_detail(
        &format!("rm -rf '{outside_str}'"),
        Some(&ws_str),
        Some(env.clone()),
        "/home/test",
        2,
        Some(ws_str.clone()),
    )
    .expect("outside workspace path must be blocked");
    assert_eq!(out.1, "containment", "{out:?}");

    // Symlink inside workspace pointing outside is blocked by containment
    let sym = catastrophic_delete_detail(
        "rm -rf sub/escape",
        Some(&ws_str),
        Some(env.clone()),
        "/home/test",
        2,
        Some(ws_str.clone()),
    )
    .expect("symlink escaping workspace must be blocked");
    assert_eq!(sym.1, "containment", "{sym:?}");

    // Repository .git metadata protection
    let repo = catastrophic_delete_detail(
        "rm -rf .git",
        Some(&ws_str),
        Some(env),
        "/home/test",
        2,
        Some(ws_str.clone()),
    )
    .expect(".git metadata deletion must be blocked");
    assert_eq!(repo.1, "repository", "{repo:?}");
}

#[test]
fn resolve_delete_targets_and_refusal_message_cover_all_shapes() {
    let env: HashMap<String, String> = HashMap::new();
    assert!(
        resolve_delete_targets("   ", Some("/tmp/ws"), Some(env.clone()), "/home/u").is_empty()
    );
    assert!(
        resolve_delete_targets("echo hi", Some("/tmp/ws"), Some(env.clone()), "/home/u").is_empty()
    );

    let rm_targets = resolve_delete_targets(
        "rm -rf -- a/b /tmp/x/y && rmdir empty_dir",
        Some("/tmp/ws"),
        Some(env.clone()),
        "/home/u",
    );
    assert_eq!(rm_targets.len(), 3);
    assert_eq!(
        rm_targets[0].candidates.as_deref(),
        Some(&["/tmp/ws/a/b".to_owned()][..])
    );
    assert!(rm_targets[0].unproven.is_empty());
    assert_eq!(
        rm_targets[1].candidates.as_deref(),
        Some(&["/tmp/x/y".to_owned()][..])
    );
    assert_eq!(
        rm_targets[2].candidates.as_deref(),
        Some(&["/tmp/ws/empty_dir".to_owned()][..])
    );

    // Unparseable shell with rm emits opaque target rather than silently returning empty
    let opaque = resolve_delete_targets(
        "rm -rf 'unterminated",
        Some("/tmp/ws"),
        Some(env),
        "/home/u",
    );
    assert_eq!(opaque.len(), 1);
    assert!(opaque[0].candidates.is_none());
    assert_eq!(opaque[0].unproven, vec!["<opaque>"]);

    // Refusal message formatting for all reasons and special character quoting
    assert!(delete_refusal_message("/", "shallow", "too shallow")
        .contains("refusing to delete top-level path '/'"));
    assert!(delete_refusal_message("~", "home", "home dir")
        .contains("refusing to delete the home directory '~'"));
    assert!(delete_refusal_message(".", "workspace", "ws")
        .contains("refusing to delete the workspace directory '.'"));
    assert!(delete_refusal_message(".git", "repository", "repo")
        .contains("refusing to delete the repository metadata '.git'"));
    assert!(delete_refusal_message("/etc/a", "containment", "outside")
        .contains("refusing to delete outside the workspace '/etc/a'"));
    let quoted = delete_refusal_message("a'b\n\x00", "other", "custom");
    assert!(quoted.contains("\"a'b\\n\\x00\""), "{quoted}");
}

#[test]
fn brace_sequence_extremes_do_not_overflow_or_panic() {
    let env: HashMap<String, String> = HashMap::new();
    // Full i64 range with step 1: span == u64::MAX, span / 1 + 1 must return Overflowed rather than panic.
    let huge = resolve_delete_targets(
        "rm -rf {-9223372036854775808..9223372036854775807}",
        Some("/tmp/ws"),
        Some(env.clone()),
        "/home/u",
    );
    assert_eq!(huge.len(), 1);
    assert!(huge[0].candidates.is_none());

    // Descending range with step == i64::MIN: -i64::MIN must not panic.
    let min_step_desc = resolve_delete_targets(
        "rm -rf {0..-1..-9223372036854775808}",
        Some("/tmp/ws"),
        Some(env.clone()),
        "/home/u",
    );
    assert_eq!(min_step_desc.len(), 1);
    let cands = min_step_desc[0].candidates.as_deref().unwrap();
    assert!(cands.iter().any(|c| c.ends_with("/0")), "{cands:?}");

    // Extreme descending range with step == i64::MIN produces two valid i64 elements via i128 math.
    let full_min_step = resolve_delete_targets(
        "rm -rf {9223372036854775807..-9223372036854775808..-9223372036854775808}",
        Some("/tmp/ws"),
        Some(env),
        "/home/u",
    );
    assert_eq!(full_min_step.len(), 1);
    let cands = full_min_step[0].candidates.as_deref().unwrap();
    assert!(
        cands.iter().any(|c| c.ends_with("/9223372036854775807"))
            && cands.iter().any(|c| c.ends_with("/-1")),
        "{cands:?}"
    );
}
