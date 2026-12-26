use super::*;

fn digits_key(len: usize) -> String {
    "0123456789".chars().cycle().take(len).collect()
}

fn author_year_key(len: usize) -> String {
    let mut key = String::from("smith2020");
    let mut next = 0usize;
    while key.len() < len {
        key.push((b'a' + (next % 26) as u8) as char);
        next += 1;
    }
    key.truncate(len);
    key
}

/// Wrap a logical TeX log line exactly as TeX does at `max_print_line`
/// (every `width` bytes, without preferring spaces).
fn wrap_tex_line(width: usize, line: &str) -> String {
    let mut wrapped = String::new();
    let mut start = 0usize;
    while start + width < line.len() {
        wrapped.push_str(&line[start..start + width]);
        wrapped.push('\n');
        start += width;
    }
    wrapped.push_str(&line[start..]);
    wrapped
}

fn string_list(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("array value")
        .iter()
        .map(|row| row.as_str().expect("string row").to_string())
        .collect()
}

#[test]
fn compile_log_parser_rejoins_real_natbib_wrapped_keys_for_all_lengths() {
    let log =
        include_str!("../../../tests/fixtures/compile_logs/pdflatex_natbib_keys_1_95.log.txt");
    // Real pdflatex broke the 41-character natbib citation warning between
    // "on" and "page"; numeric/author-year keys past 53 columns wrap inside
    // the key itself (53 columns for Reference, 45 for natbib Citation).
    assert!(
        log.contains("' on\n page"),
        "fixture must exercise natbib on/page wrap"
    );
    for key in [digits_key(41), author_year_key(41)] {
        assert!(
            log.contains(&format!(
                "Package natbib Warning: Citation `{key}' on\n page 1 undefined"
            )),
            "fixture must wrap the 41-char natbib citation between on and page"
        );
    }
    assert!(
        log.contains(&format!("{}\n", &digits_key(80)[..53])),
        "fixture must wrap a reference label key across physical lines"
    );
    assert!(
        log.contains(&format!("{}\n", &digits_key(80)[..45])),
        "fixture must wrap a citation key across physical lines"
    );
    let parsed = parse_compile_logs(log, None, None);
    let mut expected_refs = Vec::new();
    let mut expected_cites = Vec::new();
    for len in 1..=95 {
        expected_refs.push(digits_key(len));
        expected_refs.push(author_year_key(len));
        expected_cites.push(digits_key(len));
        expected_cites.push(author_year_key(len));
    }
    expected_refs.sort();
    expected_cites.sort();
    assert_eq!(
        string_list(&parsed["undefined_references"]),
        expected_refs,
        "every wrapped reference key 1..=95 must keep its exact identity"
    );
    assert_eq!(
        string_list(&parsed["undefined_citations"]),
        expected_cites,
        "every wrapped natbib citation key 1..=95 must keep its exact identity"
    );
    assert_eq!(parsed["clean"], false);
}

#[test]
fn compile_log_parser_rejoins_real_duplicate_label_warnings() {
    let log = include_str!(
        "../../../tests/fixtures/compile_logs/pdflatex_duplicate_labels_wrapped.log.txt"
    );
    let short = format!("dup:{}", "a".repeat(36));
    let long = format!("dup:{}", "b".repeat(86));
    assert_eq!(short.len(), 40);
    assert_eq!(long.len(), 90);
    assert!(
        log.contains("multiply define\nd."),
        "fixture must split the duplicate-label suffix"
    );
    assert!(
        log.contains(&format!("{}\n", &long[..57])),
        "fixture must wrap the duplicate-label key mid-key"
    );
    let parsed = parse_compile_logs(log, None, None);
    let mut expected = vec![short, long];
    expected.sort();
    assert_eq!(string_list(&parsed["duplicate_labels"]), expected);
}

#[test]
fn compile_log_parser_rejoins_real_kernel_citation_warnings() {
    let log = include_str!(
        "../../../tests/fixtures/compile_logs/pdflatex_kernel_citations_wrapped.log.txt"
    );
    let lengths = [
        1, 12, 13, 24, 25, 32, 33, 34, 40, 41, 52, 53, 54, 55, 65, 79, 95,
    ];
    let mut expected: Vec<String> = lengths
        .iter()
        .enumerate()
        .map(|(idx, &len)| {
            if idx % 2 == 0 {
                digits_key(len)
            } else {
                author_year_key(len)
            }
        })
        .collect();
    expected.sort();
    let parsed = parse_compile_logs(log, None, None);
    assert_eq!(string_list(&parsed["undefined_citations"]), expected);
    assert_eq!(parsed["clean"], false);
}

fn expected_shape_keys(lengths: &[usize]) -> Vec<String> {
    let mut keys = Vec::new();
    for &len in lengths {
        keys.push(digits_key(len));
        keys.push(author_year_key(len));
    }
    keys.sort();
    keys
}

#[test]
fn compile_log_parser_rejoins_real_natbib_max_print_line_100_keys() {
    let log = include_str!(
        "../../../tests/fixtures/compile_logs/pdflatex_natbib_max_print_line_100.log.txt"
    );
    let lengths = [
        1usize, 13, 36, 45, 46, 53, 54, 60, 62, 66, 67, 74, 75, 80, 95,
    ];
    assert!(log.contains(&format!("{}\n", &digits_key(80)[..74])));
    assert!(log.contains(&format!("{}\n", &digits_key(80)[..66])));
    for key in [digits_key(62), author_year_key(62)] {
        assert!(log.contains(&format!(
            "Package natbib Warning: Citation `{key}' on\n page 1 undefined"
        )));
    }
    let expected = expected_shape_keys(&lengths);
    for key in [
        digits_key(60),
        author_year_key(60),
        digits_key(80),
        author_year_key(80),
        digits_key(95),
        author_year_key(95),
    ] {
        assert!(expected.contains(&key));
    }
    let parsed = parse_compile_logs(log, None, None);
    assert_eq!(string_list(&parsed["undefined_references"]), expected);
    assert_eq!(string_list(&parsed["undefined_citations"]), expected);
    assert_eq!(parsed["clean"], false);
    assert_eq!(parsed["parse_uncertain"], false);
}

#[test]
fn compile_log_parser_rejoins_real_natbib_max_print_line_60_keys() {
    let log = include_str!(
        "../../../tests/fixtures/compile_logs/pdflatex_natbib_max_print_line_60.log.txt"
    );
    let lengths = [1usize, 5, 6, 13, 14, 26, 27, 34, 35, 45, 60, 62, 80, 95];
    assert!(log.contains(&format!("{}\n", &digits_key(80)[..34])));
    assert!(log.contains(&format!("{}\n", &digits_key(80)[..26])));
    let expected = expected_shape_keys(&lengths);
    let parsed = parse_compile_logs(log, None, None);
    assert_eq!(string_list(&parsed["undefined_references"]), expected);
    assert_eq!(string_list(&parsed["undefined_citations"]), expected);
    assert_eq!(parsed["clean"], false);
    assert_eq!(parsed["parse_uncertain"], false);
}

#[test]
fn compile_log_parser_rejoins_warnings_at_arbitrary_max_print_line_widths() {
    for width in [60usize, 66, 79, 100, 120, 200] {
        let mut log = String::from("This is pdfTeX, Version 3.141592653\n");
        let mut expected_refs = Vec::new();
        let mut expected_cites = Vec::new();
        for (is_cite, key) in [
            (false, digits_key(60)),
            (false, author_year_key(80)),
            (false, digits_key(95)),
            (true, digits_key(60)),
            (true, author_year_key(80)),
            (true, digits_key(95)),
        ] {
            let msg = if is_cite {
                expected_cites.push(key.clone());
                format!(
                    "Package natbib Warning: Citation `{key}' on page 1 undefined on input line 5."
                )
            } else {
                expected_refs.push(key.clone());
                format!("LaTeX Warning: Reference `{key}' on page 1 undefined on input line 4.")
            };
            log.push_str(&wrap_tex_line(width, &msg));
            log.push('\n');
        }
        let duplicate_key = author_year_key(70);
        log.push_str(&wrap_tex_line(
            width,
            &format!("LaTeX Warning: Label `{duplicate_key}' multiply defined."),
        ));
        log.push('\n');
        expected_refs.sort();
        expected_cites.sort();
        let parsed = parse_compile_logs(&log, None, None);
        assert_eq!(
            string_list(&parsed["undefined_references"]),
            expected_refs,
            "refs at width {width}"
        );
        assert_eq!(
            string_list(&parsed["undefined_citations"]),
            expected_cites,
            "cites at width {width}"
        );
        assert_eq!(
            string_list(&parsed["duplicate_labels"]),
            vec![duplicate_key],
            "duplicate labels at width {width}"
        );
        assert_eq!(parsed["parse_uncertain"], false, "width {width}");
    }
}

#[test]
fn compile_log_parser_reports_only_final_pass_wrapped_warnings() {
    for (log, width) in [
        (
            include_str!("../../../tests/fixtures/compile_logs/latexmk_partial_long_keys.log.txt"),
            79usize,
        ),
        (
            include_str!(
                "../../../tests/fixtures/compile_logs/latexmk_max_print_line_100_partial.log.txt"
            ),
            100usize,
        ),
    ] {
        let resolved_ref = format!("sec:{}", author_year_key(37));
        let resolved_ref_long = format!("sec:{}", author_year_key(91));
        let resolved_cite = digits_key(41);
        let resolved_cite_long = digits_key(95);
        let missing_ref = format!("miss:{}", author_year_key(55));
        let missing_cite = format!("ghost{}", digits_key(55));
        assert_eq!(missing_ref.len(), 60);
        assert_eq!(missing_cite.len(), 60);
        let final_pos = log.rfind("This is pdfTeX").expect("final pass banner");
        let early = &log[..final_pos];
        let final_pass = &log[final_pos..];
        for (kind, key) in [
            ("Reference", &resolved_ref),
            ("Reference", &resolved_ref_long),
            ("Citation", &resolved_cite),
            ("Citation", &resolved_cite_long),
        ] {
            let marker = format!("{kind} `{}", &key[..20]);
            assert!(early.contains(&marker), "early pass must warn {kind} {key}");
            assert!(
                !final_pass.contains(&marker),
                "final pass must not warn resolved {kind} {key}"
            );
        }
        assert!(
            early.lines().any(|line| line.len() == width
                && (line.contains("Warning: Reference `") || line.contains("Warning: Citation `"))),
            "width {width}: early pass must contain width-wrapped warnings"
        );
        if width == 79 {
            assert!(early.contains("' on\n page"));
        }
        assert!(final_pass.contains("Warning: Reference `miss:"));
        assert!(final_pass.contains("Warning: Citation `ghost"));
        let parsed = parse_compile_logs(log, None, None);
        assert_eq!(
            string_list(&parsed["undefined_references"]),
            vec![missing_ref],
            "width {width}"
        );
        assert_eq!(
            string_list(&parsed["undefined_citations"]),
            vec![missing_cite],
            "width {width}"
        );
        assert_eq!(parsed["clean"], false);
        assert_eq!(parsed["parse_uncertain"], false, "width {width}");
    }
}

#[test]
fn compile_log_parser_clean_final_pass_ignores_early_wrapped_warnings() {
    for (log, width) in [
        (
            include_str!("../../../tests/fixtures/compile_logs/latexmk_resolved_long_keys.log.txt"),
            79usize,
        ),
        (
            include_str!(
                "../../../tests/fixtures/compile_logs/latexmk_max_print_line_100_resolved.log.txt"
            ),
            100usize,
        ),
    ] {
        let final_pos = log.rfind("This is pdfTeX").expect("final pass banner");
        let early = &log[..final_pos];
        let final_pass = &log[final_pos..];
        assert!(early.contains("LaTeX Warning: Reference `"));
        assert!(early.contains("Warning: Citation `"));
        if width == 79 {
            assert!(early.contains("' on\n page"));
        }
        assert!(
            early.lines().any(|line| line.len() == width
                && (line.contains("Warning: Reference `") || line.contains("Warning: Citation `"))),
            "width {width}: early pass must contain width-wrapped warnings"
        );
        assert!(!final_pass.contains("Warning: Reference `"));
        assert!(!final_pass.contains("Warning: Citation `"));
        let parsed = parse_compile_logs(log, None, None);
        assert_eq!(parsed["clean"], true, "width {width}: {parsed}");
        assert_eq!(parsed["parse_uncertain"], false, "width {width}");
        assert!(string_list(&parsed["undefined_references"]).is_empty());
        assert!(string_list(&parsed["undefined_citations"]).is_empty());
        assert_eq!(parsed["overfull_count"], 0);
    }

    // An early pass with a truncated warning must not poison a converged
    // clean final pass.
    let converged = "This is pdfTeX, Version 3.141592653\n\
        LaTeX Warning: Reference `truncated-early-warning\n\
        This is pdfTeX, Version 3.141592653\n\
        Output written on main.pdf (1 page, 123 bytes).\n";
    let parsed = parse_compile_logs(converged, None, None);
    assert_eq!(parsed["clean"], true, "{parsed}");
    assert_eq!(parsed["parse_uncertain"], false, "{parsed}");
}

#[test]
fn compile_log_parser_does_not_join_unrelated_or_non_wrapped_lines() {
    // A complete warning whose text happens to be exactly `width` columns
    // long must not absorb the following line as a continuation.
    for width in [79usize, 100] {
        let complete_key = author_year_key(width - 64);
        let complete = format!(
            "LaTeX Warning: Reference `{complete_key}' on page 1 undefined on input line 4."
        );
        assert_eq!(complete.len(), width);
        let log = format!(
            "This is pdfTeX, Version 3.141592653\n{complete}\n' on page 2 undefined on input line 5.\n"
        );
        let parsed = parse_compile_logs(&log, None, None);
        assert_eq!(
            string_list(&parsed["undefined_references"]),
            vec![complete_key],
            "width {width}"
        );
        assert_eq!(parsed["parse_uncertain"], false, "width {width}");
    }

    // A width-exact complete warning immediately followed by a wrapped
    // warning keeps both warnings separate.
    for width in [60usize, 79, 100] {
        let complete_key = author_year_key(width - 48);
        let complete = format!("LaTeX Warning: Reference `{complete_key}' on page 1 undefined.");
        assert_eq!(complete.len(), width);
        let wrapped_key = digits_key(80);
        let wrapped = format!(
            "LaTeX Warning: Reference `{wrapped_key}' on page 2 undefined on input line 5."
        );
        let log = format!(
            "This is pdfTeX, Version 3.141592653\n{complete}\n{}\n",
            wrap_tex_line(width, &wrapped)
        );
        let mut expected = vec![complete_key, wrapped_key];
        expected.sort();
        let parsed = parse_compile_logs(&log, None, None);
        assert_eq!(
            string_list(&parsed["undefined_references"]),
            expected,
            "width {width}"
        );
        assert_eq!(parsed["parse_uncertain"], false, "width {width}");
    }

    // A warning broken before it could be a TeX wrap is malformed, not
    // wrapped: never stitch the next line into the key, and never call the
    // log clean while a warning line is unresolved.
    let broken = "This is pdfTeX, Version 3.141592653\n\
                  LaTeX Warning: Reference `short\n\
                  key' on page 1 undefined on input line 4.\n";
    let parsed = parse_compile_logs(broken, None, None);
    assert!(
        string_list(&parsed["undefined_references"]).is_empty(),
        "{parsed}"
    );
    assert_eq!(parsed["parse_uncertain"], true, "{parsed}");
    assert_eq!(parsed["clean"], false, "{parsed}");

    // A width-long unrelated line ending in a warning prefix must not absorb
    // the line after it into a fabricated key.
    for width in [79usize, 100] {
        let filler = format!("{}LaTeX Warning: Reference `fake", "x".repeat(width - 30));
        assert_eq!(filler.len(), width);
        let log = format!(
            "This is pdfTeX, Version 3.141592653\n{filler}\nreal' on page 1 undefined on input line 4.\n"
        );
        let parsed = parse_compile_logs(&log, None, None);
        assert!(
            string_list(&parsed["undefined_references"]).is_empty(),
            "width {width}: {parsed}"
        );
        assert_eq!(parsed["parse_uncertain"], false, "width {width}: {parsed}");
        assert_eq!(parsed["clean"], true, "width {width}: {parsed}");
    }

    // Adjacent wrapped warnings stay separate and preserve exact keys at
    // every width.
    for width in [60usize, 79, 100] {
        let key_a = author_year_key(60);
        let key_b = digits_key(60);
        let msg_a =
            format!("LaTeX Warning: Reference `{key_a}' on page 1 undefined on input line 4.");
        let msg_b = format!(
            "Package natbib Warning: Citation `{key_b}' on page 1 undefined on input line 5."
        );
        let log = format!(
            "This is pdfTeX, Version 3.141592653\n{}\n{}\n",
            wrap_tex_line(width, &msg_a),
            wrap_tex_line(width, &msg_b)
        );
        let parsed = parse_compile_logs(&log, None, None);
        assert_eq!(
            string_list(&parsed["undefined_references"]),
            vec![key_a],
            "width {width}"
        );
        assert_eq!(
            string_list(&parsed["undefined_citations"]),
            vec![key_b],
            "width {width}"
        );
        assert_eq!(parsed["parse_uncertain"], false, "width {width}");
    }
}

#[test]
fn compile_log_parser_does_not_let_truncated_warning_swallow_next_warning() {
    for width in [60usize, 79, 100] {
        let truncated = format!("LaTeX Warning: Reference `{}", "x".repeat(width - 26));
        assert_eq!(truncated.len(), width);
        let next_ref_key = digits_key(80);
        let next_ref = wrap_tex_line(
            width,
            &format!(
                "LaTeX Warning: Reference `{next_ref_key}' on page 1 undefined on input line 4."
            ),
        );
        let next_cite_key = author_year_key(60);
        let next_cite = wrap_tex_line(
            width,
            &format!(
                "Package natbib Warning: Citation `{next_cite_key}' on page 1 undefined on input line 5."
            ),
        );
        let complete_ref = "LaTeX Warning: Reference `real' on page 1 undefined on input line 6.";
        let log = format!(
            "This is pdfTeX, Version 3.141592653\n{truncated}\n{next_ref}\n{next_cite}\n{complete_ref}\n"
        );
        let mut expected_refs = vec![next_ref_key, "real".to_string()];
        expected_refs.sort();
        let parsed = parse_compile_logs(&log, None, None);
        assert_eq!(
            string_list(&parsed["undefined_references"]),
            expected_refs,
            "width {width}: {parsed}"
        );
        assert_eq!(
            string_list(&parsed["undefined_citations"]),
            vec![next_cite_key],
            "width {width}: {parsed}"
        );
        assert_eq!(parsed["parse_uncertain"], true, "width {width}: {parsed}");
        assert_eq!(parsed["clean"], false, "width {width}: {parsed}");

        // A width-long warning that closes its key but truncated before
        // `undefined` must not be treated as a reference nor consume the
        // next warning line.
        let partial_key = author_year_key(width - 37);
        let partial = format!("LaTeX Warning: Reference `{partial_key}' on page 1");
        assert_eq!(partial.len(), width);
        let log = format!(
            "This is pdfTeX, Version 3.141592653\n{partial}\nLaTeX Warning: Reference `real' on page 1 undefined on input line 5.\n"
        );
        let parsed = parse_compile_logs(&log, None, None);
        assert_eq!(
            string_list(&parsed["undefined_references"]),
            vec!["real".to_string()],
            "width {width}: {parsed}"
        );
        assert_eq!(parsed["parse_uncertain"], true, "width {width}: {parsed}");
        assert_eq!(parsed["clean"], false, "width {width}: {parsed}");
    }
}

#[test]
fn compile_log_parser_marks_truncated_warning_uncertain_and_never_clean() {
    let cases = [
        "This is pdfTeX, Version 3.141592653\n\
         LaTeX Warning: Reference `cut-off-reference\n"
            .to_string(),
        "This is pdfTeX, Version 3.141592653\n\
         Package natbib Warning: Citation `cut-off-citation"
            .to_string(),
        "This is pdfTeX, Version 3.141592653\n\
         LaTeX Warning: Label `cut-off-label\n"
            .to_string(),
        "This is pdfTeX, Version 3.141592653\n\
         LaTeX Warning: Reference `short\n\
         not a continuation\n"
            .to_string(),
        format!(
            "This is pdfTeX, Version 3.141592653\nLaTeX Warning: Reference `{}\n\n",
            "y".repeat(53)
        ),
        format!(
            "This is pdfTeX, Version 3.141592653\nLaTeX Warning: Reference `{}\n",
            "z".repeat(74)
        ),
    ];
    for log in cases {
        let parsed = parse_compile_logs(&log, None, None);
        assert_eq!(parsed["parse_uncertain"], true, "{parsed}");
        assert_eq!(parsed["clean"], false, "{parsed}");
        assert!(string_list(&parsed["undefined_references"]).is_empty());
        assert!(string_list(&parsed["undefined_citations"]).is_empty());
    }
}

#[test]
fn compile_log_parser_rejoins_synthetic_midline_file_prefix_wrapped_warning() {
    let wrapped = include_str!(
        "../../../tests/fixtures/compile_logs/synthetic_midline_file_prefix_wrapped_79.log.txt"
    );
    let unwrapped = include_str!(
        "../../../tests/fixtures/compile_logs/synthetic_midline_file_prefix_unwrapped.log.txt"
    );
    assert!(
        wrapped
            .lines()
            .any(|line| line.len() == 79 && line.ends_with("undefin")),
        "fixture must hard-wrap the mid-line warning before `undefined`"
    );
    assert!(unwrapped.contains("LaTeX Warning: Reference `foo'"));
    let parsed_unwrapped = parse_compile_logs(unwrapped, None, None);
    assert_eq!(
        string_list(&parsed_unwrapped["undefined_references"]),
        vec!["foo".to_string()]
    );
    let parsed = parse_compile_logs(wrapped, None, None);
    assert_eq!(
        string_list(&parsed["undefined_references"]),
        vec!["foo".to_string()],
        "mid-line file prefix wrap must recover foo: {parsed}"
    );
    assert_eq!(parsed["clean"], false, "{parsed}");
    assert_eq!(parsed["parse_uncertain"], false, "{parsed}");

    // Nested TeX file-stack tokens before the mid-line warning also count.
    let nested_logical = "(./main.tex (./sections/intro.tex LaTeX Warning: Reference `foo' on page 1 undefined on input line 4.";
    let nested = format!(
        "This is pdfTeX, Version 3.141592653\n{}\n",
        wrap_tex_line(79, nested_logical)
    );
    assert!(nested
        .lines()
        .any(|line| line.len() == 79 && !line.contains("undefined")));
    let parsed = parse_compile_logs(&nested, None, None);
    assert_eq!(
        string_list(&parsed["undefined_references"]),
        vec!["foo".to_string()],
        "{parsed}"
    );
    assert_eq!(parsed["parse_uncertain"], false, "{parsed}");
}

#[test]
fn compile_log_parser_rejoins_synthetic_midline_long_keys_wrapped() {
    let log = include_str!(
        "../../../tests/fixtures/compile_logs/synthetic_midline_long_keys_wrapped_79.log.txt"
    );
    let parsed = parse_compile_logs(log, None, None);
    assert_eq!(
        string_list(&parsed["undefined_references"]),
        vec![digits_key(80)],
        "{parsed}"
    );
    assert_eq!(
        string_list(&parsed["undefined_citations"]),
        vec![author_year_key(60)],
        "{parsed}"
    );
    assert_eq!(parsed["clean"], false, "{parsed}");
    assert_eq!(parsed["parse_uncertain"], false, "{parsed}");

    // A mid-line duplicate label wraps the same way as references/citations.
    let duplicate_key = author_year_key(80);
    let logical = format!("(./main.tex LaTeX Warning: Label `{duplicate_key}' multiply defined.");
    let log = format!(
        "This is pdfTeX, Version 3.141592653\n{}\n",
        wrap_tex_line(79, &logical)
    );
    let parsed = parse_compile_logs(&log, None, None);
    assert_eq!(
        string_list(&parsed["duplicate_labels"]),
        vec![duplicate_key],
        "{parsed}"
    );
    assert_eq!(parsed["parse_uncertain"], false, "{parsed}");
}

#[test]
fn compile_log_parser_synthetic_midline_adjacent_records_keep_next_warning() {
    let log = include_str!(
        "../../../tests/fixtures/compile_logs/synthetic_midline_adjacent_records_79.log.txt"
    );
    let expected_key = digits_key(60);
    let parsed = parse_compile_logs(log, None, None);
    assert_eq!(
        string_list(&parsed["undefined_references"]),
        vec![expected_key],
        "truncated mid-line warning must not swallow the next wrapped warning: {parsed}"
    );
    for key in string_list(&parsed["undefined_references"]) {
        assert!(!key.contains("LaTeX Warning"), "{key}");
        assert!(!key.contains("xxxxxxxx"), "{key}");
    }
    assert_eq!(parsed["parse_uncertain"], true, "{parsed}");
    assert_eq!(parsed["clean"], false, "{parsed}");
}

#[test]
fn compile_log_parser_synthetic_ordinary_text_not_misjudged() {
    let log = include_str!("../../../tests/fixtures/compile_logs/synthetic_ordinary_text.log.txt");
    let parsed = parse_compile_logs(log, None, None);
    assert!(string_list(&parsed["undefined_references"]).is_empty());
    assert!(string_list(&parsed["undefined_citations"]).is_empty());
    assert_eq!(parsed["parse_uncertain"], false, "{parsed}");
    assert_eq!(parsed["clean"], true, "{parsed}");

    // Prose after a file token is not a warning start, even if it quotes a
    // warning prefix followed by ordinary text.
    let prose = "This is pdfTeX, Version 3.141592653\n\
                 (./main.tex ordinary prose with LaTeX Warning: Reference `not-a-warning\n\
                 still ordinary text\n";
    let parsed = parse_compile_logs(prose, None, None);
    assert!(string_list(&parsed["undefined_references"]).is_empty());
    assert_eq!(parsed["parse_uncertain"], false, "{parsed}");
    assert_eq!(parsed["clean"], true, "{parsed}");
}

#[test]
fn compile_log_parser_rejoins_real_width_key_continuation_starting_package_delta() {
    for (width, log) in [
        (
            60usize,
            include_str!(
                "../../../tests/fixtures/compile_logs/pdflatex_label_package_delta_max_print_line_60.log.txt"
            ),
        ),
        (
            79usize,
            include_str!(
                "../../../tests/fixtures/compile_logs/pdflatex_label_package_delta_max_print_line_79.log.txt"
            ),
        ),
        (
            100usize,
            include_str!(
                "../../../tests/fixtures/compile_logs/pdflatex_label_package_delta_max_print_line_100.log.txt"
            ),
        ),
        (
            120usize,
            include_str!(
                "../../../tests/fixtures/compile_logs/pdflatex_label_package_delta_max_print_line_120.log.txt"
            ),
        ),
    ] {
        let key = format!("{}Package delta", "k".repeat(width - 26));
        assert!(
            log.lines()
                .any(|line| line.len() == width
                    && line.starts_with("LaTeX Warning: Reference `")),
            "width {width}: fixture must wrap exactly after the repeated key prefix"
        );
        assert!(
            log.contains("Package delta' on page 1 undefined"),
            "width {width}: continuation line must start with Package delta"
        );
        let parsed = parse_compile_logs(log, None, None);
        assert_eq!(
            string_list(&parsed["undefined_references"]),
            vec![key],
            "width {width}: {parsed}"
        );
        assert_eq!(parsed["parse_uncertain"], false, "width {width}: {parsed}");
        assert_eq!(parsed["clean"], false, "width {width}: {parsed}");
    }
}

#[test]
fn compile_log_parser_adjacent_real_record_not_swallowed_by_package_delta_key() {
    for width in [60usize, 79, 100, 120] {
        let first = format!("LaTeX Warning: Reference `{}", "k".repeat(width - 26));
        assert_eq!(first.len(), width);
        let next_ref = "LaTeX Warning: Reference `real' on page 1 undefined on input line 6.";

        // A real warning record after the truncated line must stay separate.
        let package_warning =
            "Package natbib Warning: Citation `foo' on page 1 undefined on input line 5.";
        let log = format!(
            "This is pdfTeX, Version 3.141592653\n{first}\n{package_warning}\n{next_ref}\n"
        );
        let parsed = parse_compile_logs(&log, None, None);
        assert_eq!(
            string_list(&parsed["undefined_references"]),
            vec!["real".to_string()],
            "width {width}: {parsed}"
        );
        assert_eq!(
            string_list(&parsed["undefined_citations"]),
            vec!["foo".to_string()],
            "width {width}: {parsed}"
        );
        assert_eq!(parsed["parse_uncertain"], true, "width {width}: {parsed}");
        assert_eq!(parsed["clean"], false, "width {width}: {parsed}");

        // A different package record is not a key continuation either.
        let package_record = "Package delta Warning: unrelated package diagnostic";
        let log =
            format!("This is pdfTeX, Version 3.141592653\n{first}\n{package_record}\n{next_ref}\n");
        let parsed = parse_compile_logs(&log, None, None);
        assert_eq!(
            string_list(&parsed["undefined_references"]),
            vec!["real".to_string()],
            "width {width}: {parsed}"
        );
        assert_eq!(parsed["parse_uncertain"], true, "width {width}: {parsed}");
        assert_eq!(parsed["clean"], false, "width {width}: {parsed}");
        for key in string_list(&parsed["undefined_references"]) {
            assert!(!key.contains("Package"), "{key}");
            assert!(!key.contains("kkkk"), "{key}");
        }
    }
}

#[test]
fn compile_log_parser_marks_eof_truncated_warning_headers_uncertain() {
    for (label, log) in [
        (
            "reference",
            include_str!(
                "../../../tests/fixtures/compile_logs/synthetic_eof_truncated_reference_header.log.txt"
            ),
        ),
        (
            "citation",
            include_str!(
                "../../../tests/fixtures/compile_logs/synthetic_eof_truncated_citation_header.log.txt"
            ),
        ),
        (
            "label",
            include_str!(
                "../../../tests/fixtures/compile_logs/synthetic_eof_truncated_label_header.log.txt"
            ),
        ),
        (
            "natbib citation",
            include_str!(
                "../../../tests/fixtures/compile_logs/synthetic_eof_truncated_natbib_citation_header.log.txt"
            ),
        ),
        (
            "midline reference",
            include_str!(
                "../../../tests/fixtures/compile_logs/synthetic_eof_truncated_midline_reference_header.log.txt"
            ),
        ),
    ] {
        assert!(!log.ends_with(' '), "{label}: fixture must end without a space");
        let parsed = parse_compile_logs(log, None, None);
        assert_eq!(parsed["parse_uncertain"], true, "{label}: {parsed}");
        assert_eq!(parsed["clean"], false, "{label}: {parsed}");
        assert!(string_list(&parsed["undefined_references"]).is_empty());
        assert!(string_list(&parsed["undefined_citations"]).is_empty());
        assert!(string_list(&parsed["duplicate_labels"]).is_empty());
    }

    // Ordinary prose that merely ends with the same words is not uncertain.
    let prose = "This is pdfTeX, Version 3.141592653\n\
                 ordinary prose ending with LaTeX Warning: Reference\n";
    let parsed = parse_compile_logs(prose, None, None);
    assert_eq!(parsed["parse_uncertain"], false, "{parsed}");
    assert_eq!(parsed["clean"], true, "{parsed}");
}
