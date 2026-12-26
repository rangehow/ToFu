use super::*;

#[test]
fn buffer_edits_preserve_text_counts_and_every_failure_without_journal_copies() {
    for (source, target, replacement, all, lo, hi) in [
        ("éé\n尾", "é", "尾", true, None, None),
        ("a\r\nb\r\nc\r\n", "b", "x\ny", false, Some(2), Some(2)),
        ("a\r\nb\r\n", "a\nb", "x", false, None, None),
        ("    old  \n", "old", "new", false, None, None),
        ("x\nx\nx", "x", "", false, Some(2), None),
        ("x\nx\nx", "x", "", false, None, None),
        ("x\nx\nx", "x", "", false, Some(2), Some(2)),
        ("foo", "foo", "", false, None, None),
        ("abc", "absent", "def", false, None, None),
        ("abc", "abc", "def", false, None, Some(0)),
        ("abc", "abc", "def", false, Some(2), None),
    ] {
        let journal = compute_diff_in_line_range(source, "file", target, replacement, all, lo, hi);
        let buffer = edit_buffer_in_line_range(source, "file", target, replacement, all, lo, hi);
        if journal["ok"] == true {
            assert_eq!(journal["pre_edit_text"], source);
            assert_eq!(journal["original_content"], source);
            assert!(journal["reverse_patch"].is_object());
            assert_eq!(
                buffer,
                json!({"ok": true, "count": journal["count"], "new_content": journal["new_content"]})
            );
        } else {
            assert_eq!(buffer, journal);
        }
    }
}

#[test]
#[ignore = "release measurement of buffer editing, no timing assertion"]
fn bench_buffer_edit_and_journal() {
    let before = format!(
        "{}target\n{}",
        "unchanged\n".repeat(50_000),
        "unchanged\n".repeat(50_000)
    );
    for i in 0..12 {
        for j in 0..2 {
            let journal = (i + j) % 2 == 0;
            let edit = if journal {
                compute_diff_in_line_range
            } else {
                edit_buffer_in_line_range
            };
            let start = std::time::Instant::now();
            let outcome = edit(
                std::hint::black_box(&before),
                "f",
                "target",
                "after",
                false,
                None,
                None,
            );
            let elapsed = start.elapsed();
            assert_eq!(outcome["count"], 1);
            assert!(outcome["new_content"].as_str().unwrap().contains("after\n"));
            eprintln!(
                "edit sample={i} journal={journal} ns={}",
                elapsed.as_nanos()
            );
        }
    }
}

#[test]
fn reverse_roundtrip_matches_replacen() {
    // (new_content, replace, search, pre_edit_text)
    let cases = [
        ("hello world", "world", "there", "hello there"),
        ("hello there", "there", "world", "hello world"),
        ("abc", "", "X", "Xabc"),
        ("abc", "z", "y", "abc"),
        ("aXbXc", "X", "Y", "aYbXc"),
        ("aaa", "aa", "b", "ba"),
        ("short", "longer-replace", "s", "short"),
    ];
    for (new_content, replace, search, pre) in cases {
        let expected = new_content.replacen(replace, search, 1) == pre;
        assert_eq!(
            reverse_roundtrip_matches(new_content, replace, search, pre),
            expected,
            "case new={new_content:?} replace={replace:?} search={search:?} pre={pre:?}"
        );
    }
    // False cases: round-trip does not reproduce the original.
    assert!(!reverse_roundtrip_matches(
        "hello world",
        "world",
        "there",
        "hello world"
    ));
    assert!(reverse_roundtrip_matches("abc", "b", "x", "axc"));
    assert!(!reverse_roundtrip_matches("abc", "b", "x", "axcc"));
    assert!(!reverse_roundtrip_matches("abc", "b", "x", "abc"));
}

#[test]
fn decode_and_reindent() {
    assert_eq!(decode_unicode_escapes(r"a\u2014b\x21\n"), "a—b!\\n");
    let off = uniform_indent_offset(
        &["  foo".into(), "    bar".into()],
        &["    foo".into(), "      bar".into()],
        false,
    );
    assert_eq!(off, Some((String::new(), "  ".into())));
    assert_eq!(
        reindent_block(&["  foo".into(), "".into()], "  ", "    "),
        vec!["    foo".to_owned(), String::new()]
    );
}

#[test]
fn post_edit_hunk_receipt_reports_exact_shifted_lines_and_3_line_context() {
    let mut before_lines: Vec<String> = (1..=25).map(|i| format!("line_{i:02}")).collect();
    let before = format!("{}\n", before_lines.join("\n"));

    // Hunk 1 replaces line_05 with 4 lines (+3 line shift for everything below).
    // Hunk 2 replaces original line_20 (now post-edit line 23!) with 1 line.
    before_lines[19] = "line_20_updated".to_owned();
    before_lines.splice(
        4..5,
        [
            "inserted_a".to_owned(),
            "inserted_b".to_owned(),
            "inserted_c".to_owned(),
            "inserted_d".to_owned(),
        ],
    );
    let after = format!("{}\n", before_lines.join("\n"));

    let hunks = compute_post_edit_hunks(&before, &after, DIFF_CONTEXT_LINES);
    assert_eq!(
        hunks.len(),
        2,
        "distant hunks must remain distinct: {hunks:?}"
    );
    assert_eq!(hunks[0].old_start, 5);
    assert_eq!(hunks[0].old_len, 1);
    assert_eq!(hunks[0].new_start, 5);
    assert_eq!(hunks[0].new_len, 4);
    assert_eq!(hunks[0].line_shift, 0);
    assert_eq!(hunks[0].line_delta, 3);
    // 3 lines before (L2-4) + 4 changed (L5-8) + 3 lines after (L9-11) = 10 lines.
    assert_eq!(hunks[0].lines.first().map(|l| l.0), Some(2));
    assert_eq!(hunks[0].lines.last().map(|l| l.0), Some(11));

    assert_eq!(hunks[1].old_start, 20);
    assert_eq!(hunks[1].new_start, 23);
    assert_eq!(hunks[1].line_shift, 3);
    assert_eq!(hunks[1].line_delta, 0);
    // 3 lines before (L20-22) + 1 changed (L23) + 3 lines after (L24-26) = 7 lines.
    assert_eq!(hunks[1].lines.first().map(|l| l.0), Some(20));
    assert_eq!(hunks[1].lines.last().map(|l| l.0), Some(26));

    let receipt = format_post_edit_hunk_receipt("src/demo.rs", &before, &after);
    assert!(
        receipt.contains("@@ src/demo.rs:L5-8 (was L5, delta +3; 28 lines) @@"),
        "{receipt}"
    );
    assert!(
        receipt.contains("@@ src/demo.rs:L23 (was L20, shifted +3; 28 lines) @@"),
        "{receipt}"
    );
    assert!(receipt.contains("+   5\tinserted_a"), "{receipt}");
    assert!(receipt.contains("+  23\tline_20_updated"), "{receipt}");
    assert!(receipt.contains("   20\tline_17"), "{receipt}");
    assert!(receipt.contains("   26\tline_23"), "{receipt}");
}

#[test]
fn post_edit_hunk_receipt_merges_overlapping_context_and_handles_large_files() {
    // Two edits 2 lines apart must merge cleanly into one continuous snippet.
    let before = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\n";
    let after = "l1\nL2\nl3\nl4\nL5\nl6\nl7\nl8\n";
    let hunks = compute_post_edit_hunks(before, after, DIFF_CONTEXT_LINES);
    assert_eq!(hunks.len(), 1, "overlapping 3-line windows must merge");
    assert_eq!(hunks[0].lines.len(), 8);

    // Large file (2,000 lines) with distant edits exercises Patience LIS anchoring.
    let mut big_before: Vec<String> = (1..=2_000).map(|i| format!("row_{i:04}")).collect();
    let before_str = format!("{}\n", big_before.join("\n"));
    big_before[9] = "row_0010_mod".to_owned();
    big_before[1_989] = "row_1990_mod".to_owned();
    let after_str = format!("{}\n", big_before.join("\n"));
    let big_hunks = compute_post_edit_hunks(&before_str, &after_str, DIFF_CONTEXT_LINES);
    assert_eq!(big_hunks.len(), 2);
    assert_eq!(big_hunks[0].new_start, 10);
    assert_eq!(big_hunks[1].new_start, 1990);
}

#[test]
fn compute_diff_in_line_range_disambiguates_and_preserves_crlf() {
    let content = "fn a() {\r\n    x = 1;\r\n}\r\nfn b() {\r\n    x = 1;\r\n}\r\n";
    // Scoped to lines 4-6 resolves the second `x = 1;` unambiguously while keeping CRLF.
    let ok = compute_diff_in_line_range(
        content,
        "mod.rs",
        "x = 1;",
        "x = 99;",
        false,
        Some(4),
        Some(6),
    );
    assert_eq!(ok["ok"], true, "{ok}");
    assert_eq!(
        ok["new_content"],
        "fn a() {\r\n    x = 1;\r\n}\r\nfn b() {\r\n    x = 99;\r\n}\r\n"
    );

    // Still ambiguous when range covers both occurrences, reporting file-global line numbers.
    let amb = compute_diff_in_line_range(
        content,
        "mod.rs",
        "x = 1;",
        "x = 99;",
        false,
        Some(1),
        Some(6),
    );
    assert_eq!(amb["ok"], false);
    assert_eq!(amb["errorKind"], EK_AMBIGUOUS_MATCH);
    let err_msg = amb["error"].as_str().unwrap_or("");
    assert!(
        err_msg.contains("line 2") && err_msg.contains("line 5"),
        "ambiguous error must report global line numbers: {err_msg}"
    );

    // Invalid ranges fail closed.
    assert_eq!(
        compute_diff_in_line_range(content, "mod.rs", "x", "y", false, Some(0), Some(2))["ok"],
        false
    );
    assert_eq!(
        compute_diff_in_line_range(content, "mod.rs", "x", "y", false, Some(5), Some(2))["ok"],
        false
    );
    assert_eq!(
        compute_diff_in_line_range(content, "mod.rs", "x", "y", false, Some(99), None)["ok"],
        false
    );
}

#[test]
fn parse_patch_handles_codex_v4a_and_unified_diff_and_rejects_malformed() {
    let v4a = "\
*** Begin Patch
*** Add File: src/new_mod.rs
+pub fn greet() -> &'static str {
+    \"hi\"
+}
*** Update File: src/old.rs
*** Move to: src/renamed.rs
@@ impl Engine
@@ fn run(&self)
 let a = 1;
-    let b = 2;
+    let b = 3;
*** End of File
*** Delete File: src/dead.rs
*** End Patch
";
    let parsed = parse_patch(v4a).expect("valid Codex V4A patch");
    assert_eq!(parsed.format, PatchFormat::CodexV4a);
    assert_eq!(parsed.files.len(), 3);
    assert_eq!(parsed.files[0].action, FilePatchAction::Add);
    assert_eq!(parsed.files[0].rel_path, "src/new_mod.rs");
    assert_eq!(parsed.files[0].hunks[0].new_lines.len(), 3);

    assert_eq!(
        parsed.files[1].action,
        FilePatchAction::Update {
            move_to: Some("src/renamed.rs".to_owned())
        }
    );
    assert_eq!(
        parsed.files[1].hunks[0].context_headers,
        vec!["impl Engine".to_owned(), "fn run(&self)".to_owned()]
    );
    assert!(parsed.files[1].hunks[0].is_eof);

    assert_eq!(parsed.files[2].action, FilePatchAction::Delete);
    assert_eq!(parsed.files[2].rel_path, "src/dead.rs");

    // Malformed V4A cases fail closed.
    for (bad, needle) in [
        (
            "*** Begin Patch\n*** Delete File: a.rs\n",
            "missing *** End Patch",
        ),
        (
            "*** Update File: a.rs\n@@ fn x\n-a\n+b\n",
            "expected '*** Begin Patch'",
        ),
        (
            "*** Begin Patch\n*** Add File: a.rs\nnot_prefixed\n*** End Patch\n",
            "expected '+' prefix",
        ),
        (
            "*** Begin Patch\n*** Update File: a.rs\n*** End Patch\n",
            "no hunks and no Move to",
        ),
        (
            "*** Begin Patch\n*** End Patch\n",
            "contains no file operations",
        ),
    ] {
        let err = parse_patch(bad).expect_err(&format!("expected error for {bad:?}"));
        assert!(err.contains(needle), "expected {needle:?} in {err:?}");
    }
}
