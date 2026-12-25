use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

use super::command_guard::{check, command_timeout, validate_project_run};
use super::file_ops::*;
use super::ignore_globs::*;
use super::roots::*;
use super::search::*;
use super::semantics::*;

fn verdict(command: &str, cwd: &Path, root: &Path) -> Result<(), String> {
    check(command, cwd, root, Path::new("/home/someone"))
}

#[test]
fn delete_targets_stay_inside_the_root() {
    let tmp = tempfile::tempdir().unwrap();
    let root = realpath(tmp.path());
    let cwd = root.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    #[cfg(unix)]
    {
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), cwd.join("link")).unwrap();
        let error = verdict("rm -rf link/data", &cwd, &root).unwrap_err();
        assert!(error.contains("outside share root: 'link/data'"), "{error}");
    }
    for ok in [
        "rm -rf build",
        "rm -f a.txt b.txt && ls",
        "X=out; rm -rf \"$X\"/cache",
        "rm -- -weird",
        "cd sub && rm x",
        "rm -rf {a,b}/tmp",
        "echo rm -rf /",
        "git rm file",
        "echo 'shutdown'",
    ] {
        assert_eq!(verdict(ok, &cwd, &root), Ok(()), "{ok}");
    }
    let refusals = [
        ("rm -rf /", "catastrophic"),
        ("rm -rf .", "catastrophic"),
        ("rm -rf ..", "catastrophic"),
        ("rm -rf ../../elsewhere", "outside share root"),
        ("rm -rf /etc/passwd.d/x", "outside share root"),
        ("sudo rm -rf ~/old", "outside share root"),
        ("cd /tmp && rm -rf zzz-not-root/x", "outside share root"),
        (
            "rm -rf $UNSET_TOFU_TEST_VAR/x",
            "depends on $UNSET_TOFU_TEST_VAR",
        ),
        ("rm -rf $(cat list)", "unresolvable"),
        ("find . -exec rm {} \\;", "unresolvable"),
        ("find /etc -delete", "unresolvable"),
        ("find . -exec sh -c 'rm -rf /' \\;", "unresolvable"),
        ("ls | xargs rm", "unresolvable"),
        ("ls | xargs sh -c 'rm -rf /'", "catastrophic"),
        ("ls | xargs -I{} bash -c 'echo {}'", "unresolvable"),
        ("$(echo rm) -rf /", "unresolvable"),
        ("$UNKNOWN_CMD -rf /", "unresolvable"),
        ("bash -c 'rm -rf ../../x'", "outside share root"),
        ("sh -c -- 'rm -rf /'", "catastrophic"),
        ("sh -c -e -- 'rm -rf ../../x'", "outside share root"),
        ("echo $(rm -rf /etc/x)", "outside share root"),
        ("rm -rf 'unterminated", "unresolvable"),
        ("for f in *; do rm $f; done", "depends on $f"),
    ];
    for (command, expected) in refusals {
        let error = verdict(command, &cwd, &root).expect_err(command);
        assert!(error.contains(expected), "{command}: {error}");
    }
}

#[test]
fn dangerous_programs_are_refused_but_quoted_data_is_not() {
    let tmp = tempfile::tempdir().unwrap();
    let root = realpath(tmp.path());
    for bad in [
        "shutdown -h now",
        "sudo reboot",
        "mkfs.ext4 /dev/sdb",
        "dd if=/dev/zero of=/dev/sda",
        "echo x > /dev/sda",
        ":(){ :|:& };:",
        "chmod -R 777 /",
        "sh -c 'reboot'",
    ] {
        let error = verdict(bad, &root, &root).expect_err(bad);
        assert!(error.contains("dangerous-pattern"), "{bad}: {error}");
    }
    for ok in [
        "git commit -m 'fix reboot handling'",
        "grep shutdown log.txt",
        "dd if=a of=b",
    ] {
        assert_eq!(verdict(ok, &root, &root), Ok(()), "{ok}");
    }
}

use std::collections::BTreeSet;

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    outside: PathBuf,
    roots: Vec<Root>,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let base = realpath(tmp.path());
    let root = base.join("app");
    let outside = base.join("app-secrets");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(root.join("README.md"), "# app\nhello world\n").unwrap();
    fs::write(root.join("src").join("main.py"), "print('hello world')\n").unwrap();
    fs::write(outside.join("secret.txt"), "top secret\n").unwrap();
    let roots = vec![Root {
        name: "app".into(),
        path: root.clone(),
    }];
    Fixture {
        _tmp: tmp,
        root,
        outside,
        roots,
    }
}

fn rel(text: &str) -> Value {
    json!(text)
}

#[test]
fn resolve_refuses_every_escape() {
    let fx = fixture();
    let name = json!("app");
    let resolve = |path: &str| resolve_in(&fx.roots, Some(&name), Some(&rel(path)));
    assert!(resolve("README.md").is_ok());
    assert_eq!(resolve(".").unwrap().1, fx.root);
    assert!(resolve("../app-secrets/secret.txt")
        .unwrap_err()
        .contains("escapes share root"));
    assert!(resolve("src/../../app-secrets")
        .unwrap_err()
        .contains("escapes share root"));
    let absolute = fx.outside.join("secret.txt").display().to_string();
    assert!(resolve(&absolute).unwrap_err().contains("root-relative"));
    assert!(resolve("C:\\x").unwrap_err().contains("root-relative"));
    assert!(
        resolve_in(&fx.roots, Some(&json!("other")), Some(&rel("x")))
            .unwrap_err()
            .contains("unknown share root 'other'")
    );
    assert!(resolve_in(&[], Some(&name), Some(&rel("x")))
        .unwrap_err()
        .contains("no share_roots declared"));
    // A missing tail still resolves inside the root (new files).
    assert_eq!(
        resolve("new/a.txt").unwrap().1,
        fx.root.join("new").join("a.txt")
    );
}

#[cfg(unix)]
#[test]
fn symlinks_cannot_leave_the_root() {
    let fx = fixture();
    std::os::unix::fs::symlink(&fx.outside, fx.root.join("escape")).unwrap();
    std::os::unix::fs::symlink("../app-secrets/secret.txt", fx.root.join("rel-escape")).unwrap();
    std::os::unix::fs::symlink("README.md", fx.root.join("inside")).unwrap();
    let name = json!("app");
    let resolve = |path: &str| resolve_in(&fx.roots, Some(&name), Some(&rel(path)));
    assert!(resolve("escape/secret.txt")
        .unwrap_err()
        .contains("escapes share root"));
    assert!(resolve("rel-escape")
        .unwrap_err()
        .contains("escapes share root"));
    assert_eq!(resolve("inside").unwrap().1, fx.root.join("README.md"));
    // Desktop reads: the same containment over absolute / `~` / `..` paths.
    let shared = |path: &str| shared_path_in(&fx.roots, Some(&json!(path)));
    assert!(
        shared(&fx.root.join("escape/secret.txt").display().to_string())
            .unwrap_err()
            .contains("outside the shared folders")
    );
    assert!(shared(&format!("{}/../app-secrets/secret.txt", fx.root.display())).is_err());
    assert!(shared(&fx.outside.display().to_string()).is_err());
    assert!(shared("~/.ssh/id_rsa").is_err());
    assert!(shared("").is_err());
    assert_eq!(
        shared(&fx.root.join("inside").display().to_string()).unwrap(),
        fx.root.join("README.md")
    );
    assert!(shared_path_in(&[], Some(&json!("/")))
        .unwrap_err()
        .contains("no shared folders"));
}

#[test]
fn freshness_gate_and_snapshots() {
    let fx = fixture();
    let target = fx.root.join("README.md");
    assert!(check_write_allowed(&target)
        .unwrap_err()
        .contains("read-before-write"));
    assert!(check_write_allowed(&fx.root.join("new.txt")).is_ok());
    stamp_read(&target);
    assert!(check_write_allowed(&target).is_ok());
    fs::write(&target, "# app\nhello world\nEXTERNALLY EDITED\n").unwrap();
    assert!(check_write_allowed(&target)
        .unwrap_err()
        .contains("changed on disk"));
    stamp_read(&target);
    let snap = snapshot(&fx.root, &target).unwrap().unwrap();
    assert!(snap.starts_with(fx.root.join(".tofu").join("file-history")));
    assert_eq!(
        fs::read_to_string(snap).unwrap(),
        "# app\nhello world\nEXTERNALLY EDITED\n"
    );
    atomic_write(&target, "v2").unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), "v2");
    let names: BTreeSet<String> = fs::read_dir(&fx.root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        BTreeSet::from([".tofu".into(), "README.md".into(), "src".into()]),
        "no temp file left behind"
    );
}

#[test]
fn md5_and_base64_known_vectors() {
    assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
    assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(md5_hex(&[b'a'; 100]), "36a92cc94a9e0fa21f625f8bfb007adf");
    assert_eq!(base64_encode(b"Man"), "TWFu");
    assert_eq!(base64_encode(b"Ma"), "TWE=");
    assert_eq!(base64_encode(b"M"), "TQ==");
}

#[test]
fn python_reprs() {
    assert_eq!(py_repr("a'b"), "\"a'b\"");
    assert_eq!(py_repr("x\ny"), "'x\\ny'");
    assert_eq!(py_repr_value(None), "None");
    assert_eq!(thousands(1_234_567), "1,234,567");
    assert!(local_time(0).0 >= 1969);
    assert_eq!(utc_time(0), (1970, 1, 1, 0, 0, 0));
    assert_eq!(utc_time(951_782_400 + 3_723), (2000, 2, 29, 1, 2, 3));
    assert_eq!(utc_time(-1), (1969, 12, 31, 23, 59, 59));
}

#[test]
fn receipt_paths_are_root_relative() {
    assert_eq!(receipt_path(Some(&json!("./a//b.txt"))).unwrap(), "a/b.txt");
    assert_eq!(receipt_path(Some(&json!("a\\b"))).unwrap(), "a/b");
    for bad in ["/abs", "../x", ".", "c:/x"] {
        assert!(receipt_path(Some(&json!(bad))).is_err(), "{bad}");
    }
}

#[test]
fn globs_follow_the_ripgrep_dialect() {
    let glob = compile_glob("*.py", false).unwrap();
    assert!(glob.is_match("main.py") && glob.is_match("src/deep/Main.PY"));
    let anchored = compile_glob("src/*.py", false).unwrap();
    assert!(
        anchored.is_match("src/a.py")
            && !anchored.is_match("x/src/a.py")
            && !anchored.is_match("src/x/a.py")
    );
    assert!(compile_glob("*.{ts,js}", false).unwrap().is_match("a/b.js"));
    assert!(compile_glob("a**b", false).is_ok());
    for bad in [
        "", "!x", "#x", "x ", "dir/", "{a}", "x{,.js}", "[ab", "{a,b", "a}",
    ] {
        assert!(compile_glob(bad, false).is_err(), "{bad}");
    }
    assert!(
        fnmatch("main.py", "*.py")
            && fnmatch("a", "[!b]")
            && !fnmatch("b", "[!b]")
            && fnmatch("x/y", "x*")
    );
}

#[test]
fn grep_output_matches_the_python_text() {
    let fx = fixture();
    fs::create_dir_all(fx.root.join("node_modules")).unwrap();
    fs::write(fx.root.join("node_modules").join("dep.js"), "hello world").unwrap();
    fs::create_dir_all(fx.root.join(".tofu")).unwrap();
    fs::write(fx.root.join(".tofu").join("snap"), "hello world").unwrap();
    fs::write(fx.root.join("ignored.log"), "hello world").unwrap();
    fs::write(fx.root.join(".gitignore"), "*.log\n").unwrap();
    fs::write(fx.root.join("bin.dat"), b"hello world\0").unwrap();
    let out = tool_grep(&fx.root, "HELLO world", None, 0, 50);
    assert_eq!(out, "grep \"HELLO world\" \u{2014} 2 matches:\n\nREADME.md\n2:hello world\nsrc/main.py\n1:print('hello world')");
    let single = tool_grep(&fx.root.join("README.md"), "hello", None, 0, 50);
    assert_eq!(
        single,
        "grep \"hello\" \u{2014} 1 matches:\n\n2:hello world"
    );
    let included = tool_grep(&fx.root, "hello", Some("*.py"), 0, 50);
    assert!(
        included.starts_with("grep \"hello\" (*.py) \u{2014} 1 matches:")
            && !included.contains("README")
    );
    assert!(tool_grep(&fx.root, "nothing-here", None, 0, 50)
        .starts_with("No matches found for: nothing-here\nHint:"));
    assert!(tool_grep(&fx.root, "(", None, 0, 50).starts_with("Invalid pattern:"));
    assert!(tool_grep(&fx.root, "x", Some("{a}"), 0, 50)
        .starts_with("Invalid pattern: `include` glob '{a}'"));
    assert_eq!(
        tool_grep(&fx.root.join("missing"), "x", None, 0, 50),
        "Path not found: .. Nothing was searched."
    );
}

#[test]
fn grep_cap_and_context_report_withheld_matches() {
    let fx = fixture();
    let lines: String = (1..=10).map(|i| format!("match {i}\nother\n")).collect();
    fs::write(fx.root.join("many.txt"), lines).unwrap();
    let out = tool_grep(&fx.root.join("many.txt"), "match", None, 0, 3);
    assert_eq!(
        out,
        "grep \"match\" \u{2014} 3 matches:\n\n1:match 1\n3:match 2\n5:match 3\n\u{2026} (3 shown \u{2014} 7 more matches: this file (7, lines 7\u{2013}19))\n[page with from_line=6]"
    );
    fs::create_dir_all(fx.root.join("two")).unwrap();
    fs::write(fx.root.join("two").join("a.txt"), "x\nx\n").unwrap();
    fs::write(fx.root.join("two").join("b.txt"), "y\nx\n").unwrap();
    assert_eq!(
        tool_grep(&fx.root.join("two"), "x", None, 0, 2),
        "grep \"x\" \u{2014} 2 matches:\n\na.txt\n1:x\n2:x\n\u{2026} (2 shown \u{2014} 1 more matches: b.txt (1, line 2))\n[page with from_line=3]"
    );
    assert_eq!(
        tool_grep(&fx.root.join("two"), "x", None, 1, 50),
        "grep \"x\" \u{2014} 3 matches:\n\na.txt\n1:x\n2:x\n--\nb.txt\n1-y\n2:x"
    );
    let ctx = tool_grep(&fx.root.join("many.txt"), "match (1|2|10)$", None, 1, 50);
    assert_eq!(ctx, "grep \"match (1|2|10)$\" \u{2014} 3 matches:\n\n1:match 1\n2-other\n3:match 2\n4-other\n--\n18-other\n19:match 10\n20-other");
}

#[test]
fn find_files_both_shapes() {
    let fx = fixture();
    fs::write(fx.root.join(".hidden.py"), "x").unwrap();
    fs::create_dir_all(fx.root.join("node_modules")).unwrap();
    fs::write(fx.root.join("node_modules").join("dep.py"), "x").unwrap();
    let out = tool_find_files(&fx.root, &fx.root, "*.py", None, 100, false, false, true);
    assert_eq!(
        out,
        "Files matching \"*.py\" (2 found):\n\n  .hidden.py (1B)\n  src/main.py (21B)"
    );
    let shell = tool_find_files(
        &fx.root,
        &fx.root,
        "*.py",
        Some("."),
        100,
        true,
        true,
        false,
    );
    assert_eq!(shell, "./.hidden.py\n./node_modules/dep.py\n./src/main.py");
    let capped = tool_find_files(&fx.root, &fx.root, "**/*.py", None, 1, false, false, true);
    assert!(
        capped.contains("(1 found)")
            && capped.contains("[results capped at 1; narrow the pattern or path]")
    );
    assert_eq!(
        tool_find_files(&fx.root, &fx.root, "*.rs", None, 100, false, false, true),
        "No files matching: *.rs"
    );
    assert_eq!(
        tool_find_files(
            &fx.root,
            &fx.root,
            "*.rs",
            Some("."),
            100,
            false,
            true,
            false
        ),
        ""
    );
}

#[test]
fn list_dir_rows_hide_ignored_and_keep_shell_entries() {
    let fx = fixture();
    fs::create_dir_all(fx.root.join(".tofu")).unwrap();
    fs::create_dir_all(fx.root.join("node_modules")).unwrap();
    let (rows, truncated, scanned) =
        scan_directory_entries(&fx.root, true, true, true, false).unwrap();
    let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["src", "README.md"]);
    assert!(!truncated && scanned == 4);
    let (rows, _, _) = scan_directory_entries(&fx.root, true, false, false, true).unwrap();
    assert_eq!(rows.len(), 4);
}

fn declare(fx: &Fixture) {
    set_test_roots(Some(vec![("app".into(), fx.root.clone())]));
}

#[test]
fn commands_read_write_and_refuse_like_python() {
    let fx = fixture();
    declare(&fx);
    let read = read_files(&json!({"root": "app", "path": "README.md"}));
    assert_eq!(
        read,
        json!({"path": "README.md", "content": "# app\nhello world\n", "truncated": false, "size": 18})
    );
    let created = write_file(&json!({"root": "app", "path": "new/a.txt", "content": "fresh"}));
    assert_eq!(created, json!({"path": "new/a.txt", "bytes": 5}));
    let refused = write_file(&json!({"root": "app", "path": "src/main.py", "content": "x"}));
    assert!(refused["error"]
        .as_str()
        .unwrap()
        .contains("read-before-write"));
    let written = write_file(
        &json!({"root": "app", "path": "README.md", "content": "v2", "file_receipts_version": 1}),
    );
    assert_eq!(written["file_receipts_version"], 1);
    assert_eq!(written["output"]["bytes"], 2);
    assert!(written["output"]["snapshot"]
        .as_str()
        .unwrap()
        .contains(".tofu"));
    assert_eq!(written["file_changes"][0]["path"], "README.md");
    assert_eq!(written["file_changes"][0]["action"], "written");
    // Our own write re-armed the stamp.
    assert!(
        write_file(&json!({"root": "app", "path": "README.md", "content": "v3"}))
            .get("error")
            .is_none()
    );
    let escape = write_file(&json!({"root": "app", "path": "../app-secrets/x", "content": "x"}));
    assert!(escape["error"]
        .as_str()
        .unwrap()
        .contains("escapes share root"));
    assert!(!fx.outside.join("x").exists());
    let image = fx.root.join("pic.png");
    fs::write(&image, b"\x89PNG\r\n\x1a\n").unwrap();
    let read = read_files(&json!({"root": "app", "path": "pic.png"}));
    assert_eq!(read["media"], ".png");
    assert_eq!(read["base64"], "iVBORw0KGgo=");
    assert!(
        read_files(&json!({"root": "app", "path": "nope.txt"}))["error"]
            .as_str()
            .unwrap()
            .contains("not a file: 'nope.txt'")
    );
    let listed = list_dir(&json!({"root": "app"}));
    assert_eq!(listed["path"], ".");
    let names: Vec<&str> = listed["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["new", "src", "pic.png", "README.md"]);
    assert!(listed["entries"][2]["modified"]
        .as_str()
        .unwrap()
        .contains('T'));
    assert!(grep_search(&json!({"root": "app", "pattern": "  "}))["error"].is_string());
    assert!(
        grep_search(&json!({"root": "app", "pattern": "hello"}))["matches"]
            .as_str()
            .unwrap()
            .contains("src/main.py")
    );
    assert!(
        find_files(&json!({"root": "app", "pattern": "*.py"}))["files"]
            .as_str()
            .unwrap()
            .contains("src/main.py")
    );
    set_test_roots(None);
}

#[test]
fn apply_diff_and_edit_file_semantics() {
    let fx = fixture();
    declare(&fx);
    fs::write(fx.root.join("dup.txt"), "aa bb aa").unwrap();
    let diff = |extra: Value| {
        let mut params = json!({"root": "app", "path": "dup.txt", "search": "aa", "replace": "zz"});
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        apply_diff(&params)
    };
    assert!(diff(json!({}))["error"]
        .as_str()
        .unwrap()
        .contains("read-before-write"));
    read_files(&json!({"root": "app", "path": "dup.txt"}));
    assert!(diff(json!({}))["error"]
        .as_str()
        .unwrap()
        .contains("matches 2 locations"));
    assert!(diff(json!({"search": "nope"}))["error"]
        .as_str()
        .unwrap()
        .contains("not found"));
    assert_eq!(diff(json!({"replace_all": true}))["replacements"], 2);
    assert_eq!(
        fs::read_to_string(fx.root.join("dup.txt")).unwrap(),
        "zz bb zz"
    );

    let sample = fx.root.join("sample.txt");
    fs::write(&sample, "A\r\nC\r\n").unwrap();
    read_files(&json!({"root": "app", "path": "sample.txt"}));
    let out = edit_file(
        &json!({"root": "app", "edits": [{"path": "sample.txt", "anchor": "A\nC", "content": "A\nB\nC"}]}),
    );
    assert_eq!(out, json!("Applied 1/1 edits\n[1] OK sample.txt [replace]"));
    assert_eq!(fs::read(&sample).unwrap(), b"A\nB\nC\n");
    fs::write(&sample, "A\r\nC\r\n").unwrap();
    read_files(&json!({"root": "app", "path": "sample.txt"}));
    let out = edit_file(&json!({"root": "app", "path": "sample.txt", "edits": [
        {"anchor": "A\r\n", "content": "A\r\nB\r\n"},
        {"anchor": "missing", "content": "x"},
        {"operation": "insert_after", "anchor": "A", "content": "x"},
        {"path": "../app-secrets/secret.txt", "anchor": "top", "content": "x"},
        "not an object",
    ]}));
    let out = out.as_str().unwrap();
    assert!(out.starts_with("Applied 1/5 edits (4 failed)\n[1] OK sample.txt [replace]\n[2] FAIL sample.txt: anchor text not found"), "{out}");
    assert!(out.contains("[3] FAIL sample.txt: `operation` is retired"));
    assert!(out.contains("[4] FAIL ../app-secrets/secret.txt: path escapes share root"));
    assert!(out.contains("[5] FAIL ?: edit must be an object"));
    assert_eq!(fs::read(&sample).unwrap(), b"A\r\nB\r\nC\r\n");
    assert_eq!(
        fs::read_to_string(fx.outside.join("secret.txt")).unwrap(),
        "top secret\n"
    );
    fs::write(&sample, "changed elsewhere").unwrap();
    let stale = edit_file(
        &json!({"root": "app", "edits": [{"path": "sample.txt", "anchor": "changed", "content": "x"}]}),
    );
    assert!(stale.as_str().unwrap().contains("changed on disk"));
    assert_eq!(
        edit_file(&json!({"root": "app", "edits": []})),
        json!({"error": "edits must be a non-empty array"})
    );
    set_test_roots(None);
}

#[test]
fn run_validation_refuses_before_starting() {
    let fx = fixture();
    declare(&fx);
    let refuse = |params: Value| validate_project_run(&params).err().unwrap_or_default();
    assert!(
        refuse(json!({"root": "app", "command": "ls", "workdir": ".."}))
            .contains("escapes share root")
    );
    assert!(
        refuse(json!({"root": "app", "command": "ls", "workdir": "README.md"}))
            .contains("workdir is not a directory: 'README.md'")
    );
    assert!(refuse(json!({"root": "app", "command": "  "}))
        .contains("command must be a non-empty string"));
    assert!(refuse(json!({"root": "app", "command": "shutdown -h now"})).contains("blocked"));
    assert_eq!(
        refuse(json!({"root": "app", "command": "sh -c 'dd if=/dev/null of=/dev/null count=0'"})),
        "command blocked by dangerous-pattern guard"
    );
    assert!(validate_project_run(&json!({
        "root": "app",
        "command": "cat > x.py <<'EOF'\nexecutor.shutdown(wait=True)\nEOF"
    }))
    .is_ok());
    assert!(refuse(json!({"root": "app", "command": "rm -rf /"})).contains("blocked"));
    assert!(
        refuse(json!({"root": "app", "command": "rm -rf ../app-secrets"}))
            .contains("outside share root")
    );
    assert!(
        refuse(json!({"root": "app", "command": "ls", "timeout": "inf"}))
            .contains("nonnegative and finite")
    );
    let spec = validate_project_run(
        &json!({"root": "app", "command": "rm -rf src/old", "workdir": "src", "timeout": 5}),
    )
    .unwrap();
    assert_eq!((spec.cwd, spec.timeout), (fx.root.join("src"), Some(5.0)));
    set_test_roots(None);
}

#[test]
fn timeouts_parse_like_python() {
    assert_eq!(command_timeout(Some(&json!(1.5))), Ok(Some(1.5)));
    assert_eq!(command_timeout(Some(&json!("2"))), Ok(Some(2.0)));
    assert!(command_timeout(Some(&json!(-1))).is_err());
    assert!(command_timeout(Some(&json!(true))).is_err());
    assert_eq!(command_timeout(None), Ok(None));
}

#[test]
fn partial_edit_batch_and_apply_diff_emit_distinct_receipts() {
    let fx = fixture();
    declare(&fx);
    let created = write_file(&json!({
        "root": "app",
        "path": "main.tex",
        "content": "first version",
        "file_receipts_version": 1,
    }));
    assert_eq!(created["file_receipts_version"], 1);
    assert_eq!(created["file_changes"][0]["action"], "created");
    let id1 = created["file_changes"][0]["changeId"]
        .as_str()
        .unwrap()
        .to_string();

    let legacy = write_file(&json!({
        "root": "app",
        "path": "legacy.tex",
        "content": "v0",
        "file_receipts_version": 0,
    }));
    assert!(legacy.get("file_receipts_version").is_none());

    let batch = edit_file(&json!({
        "root": "app",
        "file_receipts_version": 1,
        "edits": [
            {"path": "main.tex", "operation": "replace", "anchor": "first", "content": "second"},
            {"path": "main.tex", "operation": "replace", "anchor": "missing", "content": "bad"},
            {"path": "main.tex", "operation": "replace", "anchor": "second", "content": "third"},
        ],
    }));
    let changes = batch["file_changes"].as_array().unwrap();
    assert_eq!(changes.len(), 2);
    assert_ne!(changes[0]["changeId"], changes[1]["changeId"]);
    assert_ne!(changes[0]["changeId"], id1);
    let out = batch["output"].as_str().unwrap();
    assert!(
        out.contains("Applied 2/3") && out.contains("1 failed"),
        "{out}"
    );

    let patched = apply_diff(&json!({
        "root": "app",
        "path": "main.tex",
        "search": "third",
        "replace": "fourth",
        "file_receipts_version": 1,
    }));
    assert_eq!(patched["file_changes"][0]["action"], "patched");
    assert_eq!(
        fs::read_to_string(fx.root.join("main.tex")).unwrap(),
        "fourth version"
    );
    set_test_roots(None);
}
