//! W3A regression tests (and relocated search tests) for `search`.

use super::*;

fn w3a_scratch_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tofu-search-w3a-{label}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn subdir_grep_does_not_build_root_tree_index_on_cold_cache() {
    let ws = w3a_scratch_dir("subdir_no_root_index");
    let canon = fs::canonicalize(&ws).unwrap();
    fs::create_dir_all(ws.join("sub")).unwrap();
    fs::create_dir_all(ws.join("other")).unwrap();
    fs::write(ws.join("sub/hit.rs"), "const TARGET_SUB: u32 = 42;\n").unwrap();
    fs::write(ws.join("other/big.rs"), "const OTHER: u32 = 1;\n").unwrap();

    if let Ok(mut cache) = tree_index_cache().lock() {
        cache.remove(&canon);
    }
    let (out, err) = tool_grep_search(&ws, &json!({"query": "TARGET_SUB", "path": "sub"}));
    assert!(!err, "{out}");
    assert!(out.contains("sub/hit.rs:1:"), "{out}");
    let cached_after_subdir = tree_index_cache().lock().unwrap().contains_key(&canon);
    assert!(
        !cached_after_subdir,
        "subdirectory grep on a cold cache must walk only the subdirectory, not build the full root tree index"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn grep_prefilter_handles_crlf_anchors_inline_flags_and_parallel_batches() {
    let ws = w3a_scratch_dir("prefilter_crlf_batch");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(
        ws.join("src/crlf.txt"),
        "first_line\r\nexact_end\r\nthird\r\n",
    )
    .unwrap();
    fs::write(ws.join("src/mixed.txt"), "Alpha\nBETA\n").unwrap();

    let (crlf_out, crlf_err) = tool_grep_search(&ws, &json!({"query": "^exact_end$"}));
    assert!(!crlf_err, "{crlf_out}");
    assert!(crlf_out.contains("src/crlf.txt:2:exact_end"), "{crlf_out}");

    let (flag_out, flag_err) = tool_grep_search(&ws, &json!({"query": "(?i)^beta$"}));
    assert!(!flag_err, "{flag_out}");
    assert!(flag_out.contains("src/mixed.txt:2:BETA"), "{flag_out}");

    let (batch_out, batch_err) = tool_grep_search(
        &ws,
        &json!({
            "searches": [
                {"query": "first_line", "path": "src"},
                {"query": "BETA", "path": "src"},
                {"query": "exact_end", "path": "src", "context_lines": 1}
            ]
        }),
    );
    assert!(!batch_err, "{batch_out}");
    let idx0 = batch_out.find("=== search[0]").expect("search[0]");
    let idx1 = batch_out.find("=== search[1]").expect("search[1]");
    let idx2 = batch_out.find("=== search[2]").expect("search[2]");
    assert!(
        idx0 < idx1 && idx1 < idx2,
        "batch order must be deterministic: {batch_out}"
    );
    assert!(
        batch_out.contains("src/crlf.txt-1-first_line"),
        "{batch_out}"
    );
    assert!(
        batch_out.contains("src/crlf.txt:2:exact_end"),
        "{batch_out}"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn glob_match_segments_memoized_handles_pathological_double_stars_in_polynomial_time() {
    let pattern = "**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/nope.rs";
    let path = "a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q/r/s/t/u/v/w/x/y/z/other.rs";
    let started = Instant::now();
    assert!(!glob_matches(pattern, path));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "glob_matches took too long on multi-** pattern: {:?}",
        started.elapsed()
    );
    assert!(glob_matches("a/**/b/**/c.rs", "a/x/y/b/z/c.rs"));
    assert!(glob_matches("a/**/b/**/c.rs", "a/b/c.rs"));
    assert!(!glob_matches("a/**/b/**/c.rs", "a/b/d.rs"));
}

#[test]
fn rg_timeout_and_cancellation_errors_propagate_instead_of_falling_back() {
    let timeout_res = classify_rg_exec_result(Err(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "domain command timed out",
    )));
    let (msg, is_err) = timeout_res.expect_err("TimedOut must propagate as error, not None");
    assert!(is_err && msg.contains("timed out"), "{msg}");

    let cancel_res = classify_rg_exec_result(Err(std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        "domain command cancelled",
    )));
    let (msg, is_err) = cancel_res.expect_err("Interrupted must propagate as error, not None");
    assert!(is_err && msg.contains("cancelled"), "{msg}");

    let not_found_res = classify_rg_exec_result(Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "rg not installed",
    )));
    assert!(
        not_found_res
            .expect("NotFound should allow fallback")
            .is_none(),
        "NotFound must return Ok(None) to allow pure-Rust fallback"
    );

    // Pre-cancelled token inside try_rg_search returns cancelled error directly.
    let ws = w3a_scratch_dir("rg_cancel");
    let canon = fs::canonicalize(&ws).unwrap();
    let cancel = CancelToken::new();
    cancel.cancel("test_cancel");
    let res = try_rg_search(
        &canon, &canon, "needle", None, false, false, 0, None, false, false, 10, &cancel,
    );
    let (out, err) = res.expect("cancelled try_rg_search must return Some(error)");
    assert!(err && out.contains("cancelled"), "{out}");
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn tfix_disk_index_records_subdir_mtimes_and_rejects_traversal_paths() {
    let ws = w3a_scratch_dir("tfix_subdir_and_path");
    let canon = fs::canonicalize(&ws).unwrap();
    fs::create_dir_all(ws.join("src/nested")).unwrap();
    fs::write(ws.join("src/nested/a.rs"), "pub fn a() {}\n").unwrap();

    persist_workspace_tree_index(&ws).unwrap();
    let loaded = try_load_tfix_disk_index(&canon).expect("fresh .tfix must load");
    assert!(
        loaded
            .dir_mtimes
            .iter()
            .any(|(d, _)| d == &canon.join("src/nested")),
        "loaded .tfix must record subdirectory mtimes: {:?}",
        loaded.dir_mtimes
    );
    assert!(
        loaded
            .dir_mtimes
            .iter()
            .any(|(d, _)| d == &canon.join("src")),
        "loaded .tfix must record parent subdirectory mtimes: {:?}",
        loaded.dir_mtimes
    );

    // Relative path validator rejects traversal, absolute, NUL, and backslash paths.
    assert!(is_safe_tfix_rel_path("src/nested/a.rs"));
    assert!(!is_safe_tfix_rel_path("../etc/passwd"));
    assert!(!is_safe_tfix_rel_path("src/../../etc/passwd"));
    assert!(!is_safe_tfix_rel_path("/etc/passwd"));
    assert!(!is_safe_tfix_rel_path("a\0b.rs"));
    assert!(!is_safe_tfix_rel_path(""));

    // Crafted .tfix with traversal entry must be rejected by try_load_tfix_disk_index.
    let target = canon.join(".tofu").join("tree_index.tfix");
    let now_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
        + 60.0;
    tree_index_core::persist_write(
        &canon.to_string_lossy(),
        now_s,
        &["../outside.rs".to_owned()],
        &[10],
        &[0],
        &[],
        &target.to_string_lossy(),
    )
    .unwrap();
    assert!(
        try_load_tfix_disk_index(&canon).is_none(),
        ".tfix containing .. traversal path must be rejected"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[cfg(unix)]
#[test]
fn open_grep_file_with_nofollow_refuses_symlinks() {
    use std::os::unix::fs::symlink;

    let ws = w3a_scratch_dir("grep_nofollow");
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("secret.txt");
    fs::write(&secret, "TOP_SECRET_MARKER\n").unwrap();
    let link = ws.join("escape.txt");
    symlink(&secret, &link).unwrap();

    assert!(
        open_grep_file(&link, true).is_err(),
        "O_NOFOLLOW must refuse opening a symlinked indexed file"
    );
    let regular = ws.join("ok.txt");
    fs::write(&regular, "ok\n").unwrap();
    assert!(open_grep_file(&regular, true).is_ok());

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn root_anchored_gitignore_and_explicit_ignored_worktree_target_find_matches() {
    let ws = w3a_scratch_dir("anchored_and_worktree");
    fs::write(ws.join(".gitignore"), "/tools/\n/data/\n.tofu*\n*.log\n").unwrap();

    fs::create_dir_all(ws.join("tools")).unwrap();
    fs::write(ws.join("tools/root_ignored.rs"), "needle_anchor\n").unwrap();
    fs::create_dir_all(ws.join("packages/core/src/tools")).unwrap();
    fs::write(
        ws.join("packages/core/src/tools/search.rs"),
        "fn needle_anchor() {}\n",
    )
    .unwrap();
    fs::create_dir_all(ws.join("data")).unwrap();
    fs::write(ws.join("data/root_data.json"), "needle_anchor\n").unwrap();
    fs::create_dir_all(ws.join("lib/model_info/data")).unwrap();
    fs::write(
        ws.join("lib/model_info/data/openai.json"),
        "\"needle_anchor\"\n",
    )
    .unwrap();

    let wt = ws.join(".tofu/worktrees/wt1");
    fs::create_dir_all(wt.join("src")).unwrap();
    fs::create_dir_all(wt.join("target")).unwrap();
    fs::write(wt.join(".git"), "gitdir: ../../../.git/worktrees/wt1\n").unwrap();
    fs::write(wt.join(".gitignore"), "*.log\n").unwrap();
    fs::write(wt.join("src/app.rs"), "fn needle_worktree() {}\n").unwrap();
    fs::write(wt.join("src/noise.log"), "needle_worktree\n").unwrap();
    fs::write(wt.join("target/gen.rs"), "needle_worktree\n").unwrap();

    let (root_out, root_err) = tool_grep_search(&ws, &json!({"query": "needle_anchor"}));
    assert!(!root_err, "{root_out}");
    assert!(
        root_out.contains("packages/core/src/tools/search.rs:1:"),
        "{root_out}"
    );
    assert!(
        root_out.contains("lib/model_info/data/openai.json:1:"),
        "{root_out}"
    );
    assert!(!root_out.contains("tools/root_ignored.rs"), "{root_out}");
    assert!(!root_out.contains("data/root_data.json"), "{root_out}");

    let (sub_out, sub_err) = tool_grep_search(
        &ws,
        &json!({"query": "needle_anchor", "path": "packages/core/src/tools"}),
    );
    assert!(!sub_err, "{sub_out}");
    assert!(
        sub_out.contains("packages/core/src/tools/search.rs:1:"),
        "{sub_out}"
    );

    let (wt_out, wt_err) = tool_grep_search(
        &ws,
        &json!({"query": "needle_worktree", "path": ".tofu/worktrees/wt1"}),
    );
    assert!(!wt_err, "{wt_out}");
    assert!(
        wt_out.contains(".tofu/worktrees/wt1/src/app.rs:1:"),
        "explicitly targeted worktree must return matches: {wt_out}"
    );
    assert!(!wt_out.contains("noise.log"), "{wt_out}");
    assert!(!wt_out.contains("target/gen.rs"), "{wt_out}");

    let (glob_out, glob_err) = tool_glob(
        &ws,
        &json!({"pattern": "*.rs", "path": ".tofu/worktrees/wt1"}),
    );
    assert!(!glob_err, "{glob_out}");
    assert!(
        glob_out.contains(".tofu/worktrees/wt1/src/app.rs"),
        "{glob_out}"
    );
    assert!(!glob_out.contains("target/gen.rs"), "{glob_out}");

    let _ = fs::remove_dir_all(&ws);
}
