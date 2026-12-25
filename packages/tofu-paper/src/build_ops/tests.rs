use super::*;

#[test]
fn strict_base64_and_archive_helpers() {
    assert_eq!(base64_decode_strict("SGVsbG8=").unwrap(), b"Hello");
    assert_eq!(base64_decode_strict("YQ==").unwrap(), b"a");
    assert_eq!(base64_decode_strict(""), Ok(Vec::new()));
    assert_eq!(
        base64_decode_strict("SGVsbG8"),
        Err("invalid base64 length")
    );
    assert_eq!(
        base64_decode_strict("SGVs bG8="),
        Err("invalid base64 length")
    );
    assert_eq!(
        base64_decode_strict("SGVs bG="),
        Err("invalid base64 character")
    );
    assert_eq!(
        base64_decode_strict("YQ==YQ=="),
        Err("invalid base64 padding")
    );

    assert_eq!(
        archive_member_parts("./foo/bar/baz.tex").unwrap(),
        vec!["foo", "bar", "baz.tex"]
    );
    for unsafe_path in [
        "foo/bar/../baz.tex",
        "../baz.tex",
        "foo/..",
        "..\\baz.tex",
        "/etc/passwd",
        "\\windows\\system32\\evil.tex",
        "C:/evil.tex",
        "foo/bar\x07/baz.tex",
    ] {
        let err = archive_member_parts(unsafe_path).unwrap_err();
        assert_eq!(err.code(), Some("archive_path"), "{unsafe_path:?}");
        assert_eq!(
            err.message, "Archive member path is unsafe",
            "{unsafe_path:?}"
        );
    }
    let nul_err = archive_member_parts("a\0b").unwrap_err();
    assert_eq!(nul_err.error_type, "BuildError");
    assert_eq!(nul_err.code(), Some("archive_path"));
    assert_eq!(nul_err.message, "Archive member has an invalid name");

    let empty_err = archive_member_parts(".././").unwrap_err();
    assert_eq!(empty_err.code(), Some("archive_path"));
    assert_eq!(empty_err.message, "Archive member path is unsafe");

    assert_eq!(archive_sanitize_stem("", "paper.tar.gz"), "paper");
    assert_eq!(
        archive_sanitize_stem("arxiv-2501.00001", "x.bin"),
        "arxiv-2501.00001"
    );
}

#[test]
fn needle_to_line_unique_and_fallback() {
    let txt = "line1\nhello world\nline3\n";
    assert_eq!(needle_to_line(txt, "hello world"), Some(2));
    assert_eq!(needle_to_line("a\na\n", "a"), None);
}

#[test]
fn windows_cmdline_and_worker_args() {
    let cmd = format_windows_cmdline(&json!({
        "command": ["C:\\Windows\\System32\\cmd.exe", "/d", "/s", "/c", "echo \"hi\""]
    }))
    .unwrap();
    assert_eq!(
        cmd,
        "C:\\Windows\\System32\\cmd.exe /d /s /c \"echo \"hi\"\""
    );

    let parsed = parse_process_worker_args(&json!({
        "args": ["0", "5.0", "1024", "42", "/tmp/r", "/tmp/l", "/tmp", "echo", "hi"]
    }))
    .unwrap();
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["parent_pid"], 42);
}

#[test]
fn venue_year_and_viewers_and_pdf_report() {
    let err = check_venue_year_match(&json!({
        "received": 2025,
        "stems": ["neurips_2026"],
        "editions": [{"main_style_file": "neurips_2026.sty", "year": 2026, "conference": "NeurIPS"}],
    }))
    .unwrap_err();
    assert_eq!(err.error_type, "BuildError");
    assert_eq!(err.code(), Some("venue_year"));

    let v = parse_active_viewers_json(&json!({
        "raw": "{\"0123456789abcdef0123456789abcdef\": 1100, \"fedcba9876543210fedcba9876543210\": 900}",
        "now": 1000,
        "lifetime": 240,
    }))
    .unwrap();
    assert_eq!(v.as_object().unwrap().len(), 1);

    let rep = validate_pdf_validation_report(&json!({
        "report": {"valid": true, "error": null, "pages": 10, "objects": 50, "decoded_bytes": 1000, "observed_memory_bytes": 500},
        "returncode": 0,
        "memory": 0,
        "observed_memory": 800,
    }))
    .unwrap();
    assert_eq!(rep["observed_memory_bytes"], 800);
}

#[test]
fn scan_local_tex_documents_warns_on_oversized_tex_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = fs::canonicalize(dir.path()).expect("canonicalize tempdir");
    let big = root.join("big.tex");
    {
        let mut file = File::create(&big).expect("create big.tex");
        file.write_all(b"\\documentclass{article}\n")
            .expect("write header");
        file.set_len((MAX_TEX_SOURCE_BYTES + 1) as u64)
            .expect("extend sparse big.tex");
    }

    for rel in [".", "big.tex"] {
        let res = scan_local_tex_documents(&json!({
            "settings": {"projectPath": root.to_string_lossy()},
            "payload": {"path": rel},
        }))
        .expect("scan_local_tex_documents should return diagnostics instead of failing");
        assert_eq!(
            res["documents"].as_array().map(Vec::len),
            Some(0),
            "oversized .tex must not be discovered for path={rel}"
        );
        let diags = res["diagnostics"].as_array().expect("diagnostics array");
        assert!(
            diags
                .iter()
                .any(|d| { d["severity"] == "warning" && d["code"] == "source_limit" }),
            "expected source_limit warning for path={rel}, got: {diags:?}"
        );
    }

    let dir_err = read_regular_bounded(&root, &root, MAX_TEX_SOURCE_BYTES).unwrap_err();
    assert_eq!(dir_err.code(), Some("source_path"));
    assert_eq!(dir_err.message, "Paper inputs must be regular files");

    #[cfg(unix)]
    {
        let fifo = root.join("pipe.tex");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        let fifo_err = read_regular_bounded(&root, &fifo, MAX_TEX_SOURCE_BYTES).unwrap_err();
        assert_eq!(fifo_err.code(), Some("source_path"));
        assert_eq!(fifo_err.message, "Paper inputs must be regular files");
    }
}

#[test]
fn saved_document_build_links_the_v4_retained_document_pdf() {
    let doc_id = "a".repeat(64);
    let build_id = "b".repeat(32);
    let record = build_saved_document_record(&json!({
        "can_compile": true,
        "record": {
            "document_id": doc_id,
            "source": {
                "source": "local",
                "path": "main.tex",
                "project_root": "/tmp/project",
                "main_file": "main.tex",
                "label": "main.tex"
            },
            "receipt": {
                "document_id": doc_id,
                "build_id": build_id,
                "status": "success"
            }
        }
    }))
    .expect("saved document record");
    assert_eq!(
        record["build"]["pdf_url"],
        format!("/api/v4/paper/builds/{doc_id}/{build_id}/artifacts/document.pdf")
    );
}
