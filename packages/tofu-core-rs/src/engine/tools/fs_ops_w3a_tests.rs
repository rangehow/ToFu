//! W3A regression tests (and relocated V4A matrix test) for `fs_ops`.

use super::*;
use serde_json::json;

#[test]
fn apply_patch_codex_v4a_full_matrix_add_update_delete_move_crlf_rollback_and_hints() {
    let ws = tempfile::tempdir().unwrap();
    let mutex = FileEditMutex::new();

    fs::write(
        ws.path().join("dup.rs"),
        "fn alpha() {\r\n    let v = 1;\r\n    println!(\"{v}\");\r\n}\r\n\r\nfn beta() {\r\n    let v = 1;\r\n    println!(\"{v}\");\r\n}\r\n",
    )
    .unwrap();
    fs::write(
        ws.path().join("legacy.rs"),
        "pub fn version() -> &'static str {\n    \"v1\"\n}\n",
    )
    .unwrap();
    fs::write(ws.path().join("trash.txt"), "obsolete\n").unwrap();

    let v4a_patch = "\
*** Begin Patch
*** Add File: created/hello.rs
+pub fn hello() -> i32 {
+    42
+}
*** Update File: dup.rs
@@ fn beta()
     let v = 1;
-    println!(\"{v}\");
+    let doubled = v * 2;
+    println!(\"{doubled}\");
*** Update File: legacy.rs
*** Move to: modern/service.rs
@@ fn version
-    \"v1\"
+    \"v2\"
*** Delete File: trash.txt
*** End Patch
";
    let (msg, is_err) = tool_apply_patch(ws.path(), &mutex, &json!({"patch": v4a_patch}));
    assert!(!is_err, "Codex V4A patch failed: {msg}");
    assert!(msg.contains("applied patch to 4 file(s)"), "{msg}");
    assert!(
        msg.contains("@@ created/hello.rs:L1-3 (created; 3 lines) @@"),
        "receipt must include created file snippet: {msg}"
    );
    assert!(
        msg.contains("@@ dup.rs:L8-9 (was L8, delta +1; 10 lines) @@"),
        "receipt must include exact shifted post-edit hunk for dup.rs: {msg}"
    );
    assert!(
        msg.contains("@@ legacy.rs -> modern/service.rs (moved + updated; 3 lines) @@"),
        "receipt must include move receipt: {msg}"
    );
    assert!(msg.contains("@@ trash.txt (deleted) @@"), "{msg}");

    assert_eq!(
        fs::read_to_string(ws.path().join("created/hello.rs")).unwrap(),
        "pub fn hello() -> i32 {\n    42\n}\n"
    );
    let dup_after = fs::read_to_string(ws.path().join("dup.rs")).unwrap();
    assert!(
        dup_after.contains("fn alpha() {\r\n    let v = 1;\r\n    println!(\"{v}\");\r\n}"),
        "fn alpha must remain untouched with CRLF: {dup_after:?}"
    );
    assert!(
        dup_after.contains("fn beta() {\r\n    let v = 1;\r\n    let doubled = v * 2;\r\n    println!(\"{doubled}\");\r\n}"),
        "fn beta must be updated with CRLF preserved: {dup_after:?}"
    );
    assert!(
        !ws.path().join("legacy.rs").exists(),
        "moved source must be removed"
    );
    assert_eq!(
        fs::read_to_string(ws.path().join("modern/service.rs")).unwrap(),
        "pub fn version() -> &'static str {\n    \"v2\"\n}\n"
    );
    assert!(
        !ws.path().join("trash.txt").exists(),
        "deleted file must be removed"
    );

    let bad_v4a = "\
*** Begin Patch
*** Update File: dup.rs
@@ fn beta()
     let v = 1;
-    let double_typo = v * 2;
+    let doubled = v * 3;
*** End Patch
";
    let (hint_msg, hint_err) = tool_apply_patch(ws.path(), &mutex, &json!({"patch": bad_v4a}));
    assert!(hint_err, "mismatched V4A hunk must fail");
    assert!(
        hint_msg.contains("[hunk_not_found]")
            && hint_msg.contains("Closest match near lines")
            && hint_msg.contains("let doubled = v * 2;")
            && hint_msg.contains("`read_file`"),
        "apply_patch mismatch must attach closest-anchor numbered recovery hint: {hint_msg}"
    );

    fs::write(ws.path().join("blocker"), "not-a-dir").unwrap();
    let rb_v4a = "\
*** Begin Patch
*** Update File: created/hello.rs
@@ pub fn hello
-    42
+    999
*** Update File: modern/service.rs
*** Move to: moved2.rs
@@ fn version
-    \"v2\"
+    \"v3\"
*** Add File: blocker/impossible.rs
+fn boom() {}
*** End Patch
";
    let (rb_msg, rb_err) = tool_apply_patch(ws.path(), &mutex, &json!({"patch": rb_v4a}));
    assert!(rb_err && rb_msg.contains("rolled back"), "{rb_msg}");
    assert_eq!(
        fs::read_to_string(ws.path().join("created/hello.rs")).unwrap(),
        "pub fn hello() -> i32 {\n    42\n}\n",
        "file 1 must roll back to exact preimage"
    );
    assert_eq!(
        fs::read_to_string(ws.path().join("modern/service.rs")).unwrap(),
        "pub fn version() -> &'static str {\n    \"v2\"\n}\n",
        "moved source file must be restored on rollback"
    );
    assert!(
        !ws.path().join("moved2.rs").exists(),
        "moved destination file must be removed on rollback"
    );

    let escape_v4a = "\
*** Begin Patch
*** Update File: modern/service.rs
*** Move to: ../outside.rs
*** End Patch
";
    let (esc_msg, esc_err) = tool_apply_patch(ws.path(), &mutex, &json!({"patch": escape_v4a}));
    assert!(
        esc_err && esc_msg.contains("escapes workspace root"),
        "{esc_msg}"
    );
    assert!(ws.path().join("modern/service.rs").exists());

    let bad_unified = "\
--- a/dup.rs
+++ b/dup.rs
@@ -6,3 +6,3 @@
 fn beta() {
-    let v = 999;
+    let v = 2;
";
    let (u_hint, u_err) = tool_apply_patch(ws.path(), &mutex, &json!({"patch": bad_unified}));
    assert!(u_err, "mismatched unified diff hunk must fail");
    assert!(
        u_hint.contains("[hunk_not_found]")
            && u_hint.contains("Closest match near lines")
            && u_hint.contains("let v = 1;")
            && u_hint.contains("`read_file`"),
        "unified diff mismatch must attach closest-anchor recovery hint: {u_hint}"
    );

    let indent_v4a = "\
*** Begin Patch
*** Update File: created/hello.rs
@@ pub fn hello
-42
+84
*** End Patch
";
    let (ind_msg, ind_err) = tool_apply_patch(ws.path(), &mutex, &json!({"patch": indent_v4a}));
    assert!(!ind_err, "uniform indent drift V4A must apply: {ind_msg}");
    assert_eq!(
        fs::read_to_string(ws.path().join("created/hello.rs")).unwrap(),
        "pub fn hello() -> i32 {\n    84\n}\n"
    );

    let eof_v4a = "\
*** Begin Patch
*** Update File: created/hello.rs
@@
-    84
+    128
 }
*** End of File
*** End Patch
";
    let (eof_msg, eof_err) = tool_apply_patch(ws.path(), &mutex, &json!({"patch": eof_v4a}));
    assert!(!eof_err, "EOF-anchored V4A hunk must apply: {eof_msg}");
    assert_eq!(
        fs::read_to_string(ws.path().join("created/hello.rs")).unwrap(),
        "pub fn hello() -> i32 {\n    128\n}\n"
    );
}

#[cfg(unix)]
#[test]
fn resolve_confined_parent_and_leaf_confines_parents_without_following_leaf_symlink() {
    use std::os::unix::fs::symlink;

    let ws = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let canon_ws = fs::canonicalize(ws.path()).unwrap();

    fs::create_dir_all(ws.path().join("real_dir")).unwrap();
    fs::write(ws.path().join("target.txt"), "keep-me").unwrap();
    symlink(ws.path().join("target.txt"), ws.path().join("link.txt")).unwrap();
    symlink(ws.path().join("real_dir"), ws.path().join("dir_link")).unwrap();
    symlink(
        ws.path().join("target.txt"),
        ws.path().join("real_dir/nested_link"),
    )
    .unwrap();
    symlink(outside.path(), ws.path().join("escape_dir")).unwrap();
    symlink(
        outside.path().join("secret.txt"),
        ws.path().join("leaf_escape"),
    )
    .unwrap();

    assert_eq!(
        resolve_confined_parent_and_leaf(ws.path(), "link.txt").unwrap(),
        canon_ws.join("link.txt")
    );
    assert_eq!(
        resolve_confined_parent_and_leaf(ws.path(), "dir_link/nested_link").unwrap(),
        canon_ws.join("real_dir/nested_link")
    );
    assert_eq!(
        resolve_confined_parent_and_leaf(ws.path(), "leaf_escape").unwrap(),
        canon_ws.join("leaf_escape")
    );
    let err = resolve_confined_parent_and_leaf(ws.path(), "escape_dir/victim.txt")
        .expect_err("parent directory symlink escaping workspace must be rejected");
    assert!(err.contains("escapes workspace"), "{err}");
}

#[cfg(unix)]
#[test]
fn delete_file_and_move_file_act_on_symlink_itself_not_target() {
    use std::os::unix::fs::symlink;

    let ws = tempfile::tempdir().unwrap();
    let mutex = FileEditMutex::new();
    let target = ws.path().join("real.txt");
    let link_del = ws.path().join("link_del.txt");
    let link_mv = ws.path().join("link_mv.txt");
    let link_dst = ws.path().join("link_moved.txt");
    let dangling = ws.path().join("dangling.txt");
    fs::write(&target, "precious-content\n").unwrap();
    symlink(&target, &link_del).unwrap();
    symlink(&target, &link_mv).unwrap();
    symlink(ws.path().join("missing.txt"), &dangling).unwrap();

    // Deleting a symlink deletes the symlink itself and preserves its target.
    let (del_msg, del_err) = tool_delete_file(ws.path(), &mutex, &json!({"path": "link_del.txt"}));
    assert!(!del_err, "{del_msg}");
    assert!(fs::symlink_metadata(&link_del).is_err());
    assert_eq!(fs::read_to_string(&target).unwrap(), "precious-content\n");

    // Moving a symlink moves the symlink itself and preserves its target.
    let (mv_msg, mv_err) = tool_move_file(
        ws.path(),
        &mutex,
        &json!({"source": "link_mv.txt", "destination": "link_moved.txt"}),
    );
    assert!(!mv_err, "{mv_msg}");
    assert!(fs::symlink_metadata(&link_mv).is_err());
    assert!(fs::symlink_metadata(&link_dst)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read_to_string(&target).unwrap(), "precious-content\n");

    // Destination dangling symlink refuses silent overwrite when overwrite=false.
    let (clobber_msg, clobber_err) = tool_move_file(
        ws.path(),
        &mutex,
        &json!({"source": "link_moved.txt", "destination": "dangling.txt", "overwrite": false}),
    );
    assert!(
        clobber_err,
        "dangling destination must block overwrite=false"
    );
    assert!(clobber_msg.contains("already exists"), "{clobber_msg}");
}

#[test]
fn apply_patch_preserves_trailing_blank_lines_majority_lf_and_utf8_bom() {
    let ws = tempfile::tempdir().unwrap();
    let mutex = FileEditMutex::new();

    // 1. Trailing blank line in Update and Add must survive verbatim (`"a\n\n"` -> `"a2\n\n"`).
    fs::write(ws.path().join("blank.txt"), "a\n\n").unwrap();
    let patch = "\
*** Begin Patch
*** Update File: blank.txt
@@
-a
+a2
*** Add File: created_blank.txt
+hello
+
*** End Patch
";
    let (msg, err) = tool_apply_patch(ws.path(), &mutex, &json!({"patch": patch}));
    assert!(!err, "{msg}");
    assert_eq!(
        fs::read_to_string(ws.path().join("blank.txt")).unwrap(),
        "a2\n\n"
    );
    assert_eq!(
        fs::read_to_string(ws.path().join("created_blank.txt")).unwrap(),
        "hello\n\n"
    );

    // 2. Majority-LF file with one stray CRLF line must NOT be rewritten to all-CRLF.
    fs::write(
        ws.path().join("mixed.txt"),
        "line1\nline2\nline3\r\nline4\nline5\n",
    )
    .unwrap();
    let mixed_patch = "\
*** Begin Patch
*** Update File: mixed.txt
@@
-line1
+line1_updated
 line2
*** End Patch
";
    let (m_msg, m_err) = tool_apply_patch(ws.path(), &mutex, &json!({"patch": mixed_patch}));
    assert!(!m_err, "{m_msg}");
    let after_mixed = fs::read_to_string(ws.path().join("mixed.txt")).unwrap();
    assert!(
        !after_mixed.contains("\r\n"),
        "majority-LF file must not be converted to CRLF: {after_mixed:?}"
    );
    assert!(after_mixed.starts_with("line1_updated\nline2\n"));

    // 3. UTF-8 BOM preserved across apply_patch and edit_file (line-1 match + symbol edit).
    fs::write(
        ws.path().join("bom.rs"),
        "\u{FEFF}pub fn alpha() -> i32 {\n    1\n}\n",
    )
    .unwrap();
    let bom_patch = "\
*** Begin Patch
*** Update File: bom.rs
@@
 pub fn alpha() -> i32 {
-    1
+    2
 }
*** End Patch
";
    let (b_msg, b_err) = tool_apply_patch(ws.path(), &mutex, &json!({"patch": bom_patch}));
    assert!(!b_err, "{b_msg}");
    assert_eq!(
        fs::read_to_string(ws.path().join("bom.rs")).unwrap(),
        "\u{FEFF}pub fn alpha() -> i32 {\n    2\n}\n"
    );

    let ToolRun::Finished {
        output: e_msg,
        is_error: e_err,
    } = tool_edit_file(
        ws.path(),
        &mutex,
        &json!({
            "path": "bom.rs",
            "target": "pub fn alpha() -> i32 {",
            "replacement": "pub fn beta() -> i32 {"
        }),
        |_| panic!("local edit"),
    )
    else {
        panic!("expected finished edit_file outcome");
    };
    assert!(!e_err, "{e_msg}");
    assert_eq!(
        fs::read_to_string(ws.path().join("bom.rs")).unwrap(),
        "\u{FEFF}pub fn beta() -> i32 {\n    2\n}\n"
    );

    // 4. Editing a pure LF file with a CRLF replacement must keep the file LF.
    fs::write(ws.path().join("lf.txt"), "one\ntwo\nthree\n").unwrap();
    let ToolRun::Finished {
        output: lf_msg,
        is_error: lf_err,
    } = tool_edit_file(
        ws.path(),
        &mutex,
        &json!({
            "path": "lf.txt",
            "target": "two",
            "replacement": "two_a\r\ntwo_b"
        }),
        |_| panic!("local edit"),
    )
    else {
        panic!("expected finished edit_file outcome");
    };
    assert!(!lf_err, "{lf_msg}");
    assert_eq!(
        fs::read_to_string(ws.path().join("lf.txt")).unwrap(),
        "one\ntwo_a\ntwo_b\nthree\n"
    );
}
