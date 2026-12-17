use super::*;
use std::fs;

fn tex(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

const DOCUMENT: &str = "\\documentclass{article}\n\\begin{document}\nHi\n\\end{document}\n";

#[cfg(unix)]
#[test]
fn cancellation_waits_for_the_started_compiler_process_to_exit() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let cancelled = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let argv = [
                "/bin/sh",
                "-c",
                "printf '%s\\n' \"$$\" > compiler.pid.tmp && mv compiler.pid.tmp compiler.pid && exec /bin/sleep 30",
            ]
            .map(str::to_owned);
            process::run_command(
                &argv,
                root,
                &[],
                &root.join("build.log"),
                process::Bounds {
                    timeout: Some(Duration::from_secs(15)),
                    log_bytes: None,
                    inspect_output: None,
                },
                &|| cancelled.load(Ordering::Acquire),
            )
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let pid = loop {
            if let Ok(contents) = fs::read_to_string(root.join("compiler.pid")) {
                if let Ok(raw) = contents.trim().parse::<i32>() {
                    if let Some(pid) = rustix::process::Pid::from_raw(raw) {
                        break pid;
                    }
                }
            }
            assert!(Instant::now() < deadline, "compiler never started");
            std::thread::yield_now();
        };
        cancelled.store(true, Ordering::Release);
        assert_eq!(
            worker.join().unwrap(),
            Err(Fault::build("cancelled", "Paper build cancelled")),
        );
        assert_eq!(
            rustix::process::test_kill_process(pid),
            Err(rustix::io::Errno::SRCH)
        );
    });
}

#[test]
fn containment_refuses_escapes_and_outside_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    tex(&root.join("a.tex"), "x");
    tex(&dir.path().join("secret.tex"), "s");
    let inside = sources::contained_path(&root, Path::new("a.tex")).unwrap();
    assert_eq!(inside, sources::canonical(&root.join("a.tex")).unwrap());
    let refused = Fault::build("source_path", "Source must exist inside the project root");
    assert_eq!(
        sources::contained_path(&root, Path::new("../secret.tex")),
        Err(refused.clone())
    );
    assert_eq!(
        sources::contained_path(&root, &dir.path().join("secret.tex")),
        Err(refused.clone())
    );
    assert_eq!(
        sources::contained_path(&root, Path::new("missing.tex")),
        Err(refused.clone())
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(dir.path().join("secret.tex"), root.join("link.tex")).unwrap();
        assert_eq!(
            sources::contained_path(&root, Path::new("link.tex")),
            Err(refused.clone())
        );
        // The snapshot reports the outside grant through the same check.
        let main = root.join("main.tex");
        tex(&main, DOCUMENT);
        let never = || false;
        let error = sources::snapshot_sources(&root, &main, &dir.path().join("snap"), &never);
        assert_eq!(error.unwrap_err(), refused);
    }
}

#[test]
fn main_resolution_follows_directive_document_and_includes() {
    let dir = tempfile::tempdir().unwrap();
    let root = sources::canonical(dir.path()).unwrap();
    tex(
        &root.join("paper/main.tex"),
        &format!("{DOCUMENT}\\input{{sections/intro}}\n"),
    );
    tex(&root.join("paper/sections/intro.tex"), "Intro text\n");
    tex(
        &root.join("paper/sections/other.tex"),
        "% !TEX root = ../main.tex\nOther\n",
    );
    let main = root.join("paper/main.tex");
    let resolve =
        |edited: &str, main_file: &str| sources::resolve_main(&root, &root.join(edited), main_file);
    assert_eq!(resolve("paper/main.tex", "").unwrap(), main);
    assert_eq!(resolve("paper/sections/intro.tex", "").unwrap(), main);
    assert_eq!(resolve("paper/sections/other.tex", "").unwrap(), main);
    assert_eq!(
        resolve("paper/sections/intro.tex", "paper/main.tex").unwrap(),
        main
    );
    assert_eq!(
        resolve("paper/sections/intro.tex", "paper/sections/other.tex").unwrap_err(),
        Fault::build("main_file", "Configured main file has no documentclass")
    );
    // Two documents: the one including the edited file wins; neither is ambiguous.
    tex(&root.join("paper/draft.tex"), DOCUMENT);
    assert_eq!(resolve("paper/sections/intro.tex", "").unwrap(), main);
    tex(&root.join("paper/loose.tex"), "loose\n");
    assert_eq!(
        resolve("paper/loose.tex", "").unwrap_err(),
        Fault::build(
            "main_ambiguous",
            "Multiple main documents; configure the main file"
        )
    );
    tex(&root.join("notes/n.tex"), "n\n");
    fs::remove_file(root.join("paper/draft.tex")).unwrap();
    assert_eq!(
        resolve("notes/n.tex", "").unwrap_err(),
        Fault::build(
            "main_file",
            "No main document found; configure the main file"
        )
    );
}

#[test]
fn snapshot_freezes_supported_inputs_with_the_python_digest() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("p");
    tex(&root.join("main.tex"), DOCUMENT);
    tex(&root.join("fig/a.png"), "png");
    tex(&root.join("main.pdf"), "stale output");
    tex(&root.join("notes.md"), "ignored");
    tex(&root.join(".hidden/x.tex"), "ignored");
    tex(&root.join("node_modules/x.tex"), "ignored");
    let never = || false;
    let snapshot =
        sources::snapshot_sources(&root, &root.join("main.tex"), &dir.path().join("s"), &never)
            .unwrap();
    let paths: Vec<&str> = snapshot.files.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, ["fig/a.png", "main.tex"]);
    assert_eq!(snapshot.main_file, "main.tex");
    let rows: Vec<Value> = snapshot.files.iter().map(|r| r.to_json()).collect();
    let text = pyjson::dumps(&Value::Array(rows));
    assert!(text.starts_with(r#"[{"path":"fig/a.png","sha256":""#));
    assert_eq!(
        snapshot.digest,
        sources::hex(&sha2::Sha256::digest(text.as_bytes()))
    );
    let cancelled = || true;
    let error = sources::snapshot_sources(
        &root,
        &root.join("main.tex"),
        &dir.path().join("t"),
        &cancelled,
    );
    assert_eq!(
        error.unwrap_err(),
        Fault::build("cancelled", "Paper build cancelled")
    );
    let inside =
        sources::snapshot_sources(&root, &root.join("main.tex"), &root.join("out"), &never);
    assert_eq!(
        inside.unwrap_err(),
        Fault::build(
            "source_path",
            "Snapshot output must be outside the project source tree"
        )
    );
}

#[test]
fn tex_log_diagnostics_match_the_python_parser() {
    let dir = tempfile::tempdir().unwrap();
    let root = sources::canonical(dir.path()).unwrap();
    let log = "./main.tex:5: Undefined control sequence.\nl.5 \\foo\n\
               LaTeX Warning: Citation `x' on page 1 undefined on input line 7.\n\
               ! Emergency stop.\n<*> ./main.tex\nl.9 \n";
    let rows = compiler::parse_diagnostics(log, &root, &root);
    assert_eq!(
        rows,
        vec![
            json!({"severity": "error", "code": "tex_error", "message": "Undefined control sequence.", "file": "main.tex", "line": 5}),
            json!({"severity": "warning", "code": "undefined_citation", "message": "LaTeX Warning: Citation `x' on page 1 undefined on input line 7.", "file": "main.tex", "line": 7}),
            json!({"severity": "error", "code": "tex_error", "message": "! Emergency stop.", "file": "main.tex", "line": 9}),
        ]
    );
}

use sha2::Digest;

#[test]
fn contract_validates_receipt_invariants_and_rejects_broken_success_or_duplicates() {
    assert!(contract::limit("diagnostics") > 0);
    assert!(contract::source_suffixes().contains(&".tex"));
    let valid_receipt = json!({
        "schema_version": 1,
        "build_id": "1".repeat(32),
        "document_id": "2".repeat(64),
        "owner_user_id": 7,
        "target": "desktop",
        "source_digest": "a".repeat(64),
        "version_verified": true,
        "main_file": "main.tex",
        "engine": "pdflatex",
        "toolchain": "pdfTeX 3.14",
        "status": "success",
        "started_at": 1000,
        "completed_at": 1050,
        "artifacts": [
            {"name": "document.pdf", "sha256": "b".repeat(64), "size_bytes": 42},
            {"name": "build.log", "sha256": "c".repeat(64), "size_bytes": 12}
        ],
        "diagnostics": []
    });
    assert_eq!(
        contract::validate(&valid_receipt, "PaperBuildReceiptV1"),
        Ok(())
    );

    // Non-integer schema_version fails with exact field name.
    let mut bad_ver = valid_receipt.clone();
    bad_ver["schema_version"] = json!("1");
    assert_eq!(
        contract::validate(&bad_ver, "PaperBuildReceiptV1"),
        Err(Fault::build(
            "build_contract",
            "Invalid paper build field: schema_version"
        ))
    );

    // Duplicate artifact names fail closed.
    let mut dup_art = valid_receipt.clone();
    dup_art["artifacts"] = json!([
        {"name": "document.pdf", "sha256": "b".repeat(64), "size_bytes": 42},
        {"name": "document.pdf", "sha256": "c".repeat(64), "size_bytes": 12}
    ]);
    assert_eq!(
        contract::validate(&dup_art, "PaperBuildReceiptV1"),
        Err(Fault::build("build_contract", "Duplicate build artifact"))
    );

    // Success without document.pdf fails closed.
    let mut no_pdf = valid_receipt.clone();
    no_pdf["artifacts"] =
        json!([{"name": "build.log", "sha256": "c".repeat(64), "size_bytes": 12}]);
    assert_eq!(
        contract::validate(&no_pdf, "PaperBuildReceiptV1"),
        Err(Fault::build(
            "build_contract",
            "Successful build requires a PDF and no errors"
        ))
    );

    // Success with an error diagnostic fails closed.
    let mut with_err = valid_receipt.clone();
    with_err["diagnostics"] = json!([{
        "severity": "error", "code": "tex_error", "message": "boom", "file": "main.tex", "line": 3
    }]);
    assert_eq!(
        contract::validate(&with_err, "PaperBuildReceiptV1"),
        Err(Fault::build(
            "build_contract",
            "Successful build requires a PDF and no errors"
        ))
    );

    // Unexpected extra field rejected by additionalProperties: false.
    let mut extra = valid_receipt;
    extra["unexpected"] = json!(true);
    let extra_err = contract::validate(&extra, "PaperBuildReceiptV1").unwrap_err();
    assert_eq!(extra_err.code(), Some("build_contract"));
}

#[cfg(unix)]
#[test]
fn process_runner_enforces_exit_codes_timeouts_log_limits_and_inspection_faults() {
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let never = || false;

    // 1. Exit code passthrough and captured output log.
    let log1 = root.join("ok.log");
    let rc = process::run_command(
        &[
            "/bin/sh".into(),
            "-c".into(),
            "printf 'hello\\n'; exit 7".into(),
        ],
        root,
        &[],
        &log1,
        process::Bounds {
            timeout: Some(Duration::from_secs(5)),
            log_bytes: Some(1024),
            inspect_output: None,
        },
        &never,
    )
    .unwrap();
    assert_eq!(rc, 7);
    assert_eq!(fs::read_to_string(&log1).unwrap(), "hello\n");

    // 2. Missing executable returns `compile_unavailable`.
    let missing_err = process::run_command(
        &["/nonexistent/tofu-fake-tex-binary".into()],
        root,
        &[],
        &root.join("missing.log"),
        process::Bounds {
            timeout: Some(Duration::from_secs(5)),
            log_bytes: None,
            inspect_output: None,
        },
        &never,
    )
    .unwrap_err();
    assert_eq!(missing_err.code(), Some("compile_unavailable"));

    // 3. Pre-cancelled returns `cancelled` without creating a log file.
    let cancel_log = root.join("cancelled.log");
    let cancelled = || true;
    assert_eq!(
        process::run_command(
            &["/bin/true".into()],
            root,
            &[],
            &cancel_log,
            process::Bounds {
                timeout: None,
                log_bytes: None,
                inspect_output: None,
            },
            &cancelled,
        ),
        Err(Fault::build("cancelled", "Paper build cancelled"))
    );
    assert!(!cancel_log.exists());

    // 4. Zero-duration timeout classifies as `compile_timeout`.
    let timeout_err = process::run_command(
        &["/bin/sleep".into(), "30".into()],
        root,
        &[],
        &root.join("timeout.log"),
        process::Bounds {
            timeout: Some(Duration::ZERO),
            log_bytes: None,
            inspect_output: None,
        },
        &never,
    )
    .unwrap_err();
    assert_eq!(timeout_err.code(), Some("compile_timeout"));

    // 5. Log byte limit terminates noisy command with `output_limit` and truncates the log.
    let noisy_log = root.join("noisy.log");
    let limit_err = process::run_command(
        &[
            "/bin/sh".into(),
            "-c".into(),
            "printf '0123456789abcdef0123456789abcdef'; exec /bin/sleep 30".into(),
        ],
        root,
        &[],
        &noisy_log,
        process::Bounds {
            timeout: Some(Duration::from_secs(5)),
            log_bytes: Some(16),
            inspect_output: None,
        },
        &never,
    )
    .unwrap_err();
    assert_eq!(limit_err.code(), Some("output_limit"));
    assert_eq!(fs::metadata(&noisy_log).unwrap().len(), 16);

    // 6. Output inspection hook aborts a running build with its exact fault.
    let inspect = || Err(Fault::build("output_path", "forbidden symlink"));
    let inspect_err = process::run_command(
        &["/bin/sleep".into(), "30".into()],
        root,
        &[],
        &root.join("inspect.log"),
        process::Bounds {
            timeout: Some(Duration::from_secs(5)),
            log_bytes: None,
            inspect_output: Some(&inspect),
        },
        &never,
    )
    .unwrap_err();
    assert_eq!(
        inspect_err,
        Fault::build("output_path", "forbidden symlink")
    );
}

#[test]
fn compile_snapshot_rejects_invalid_owner_engine_and_records_cancelled_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("src");
    tex(&root.join("main.tex"), DOCUMENT);
    let never = || false;
    let snapshot = sources::snapshot_sources(
        &root,
        &root.join("main.tex"),
        &dir.path().join("snap"),
        &never,
    )
    .unwrap();

    let doc_id = "d".repeat(64);
    // Owner < 1 fails before creating the build directory.
    let no_owner = compiler::compile_snapshot(
        &snapshot,
        &dir.path().join("b-owner"),
        &compiler::Identity {
            owner_user_id: 0,
            document_id: doc_id.clone(),
            build_id: "1".repeat(32),
            engine: "pdflatex".into(),
        },
        &never,
    )
    .err()
    .unwrap();
    assert_eq!(
        no_owner,
        Fault::build("owner", "Paper build requires an explicit owner")
    );

    // Unsupported engine fails closed at the receipt contract boundary.
    let bad_engine = compiler::compile_snapshot(
        &snapshot,
        &dir.path().join("b-engine"),
        &compiler::Identity {
            owner_user_id: 7,
            document_id: doc_id.clone(),
            build_id: "2".repeat(32),
            engine: "tectonic".into(),
        },
        &never,
    )
    .err()
    .unwrap();
    assert_eq!(
        bad_engine,
        Fault::build("build_contract", "Invalid paper build field: engine")
    );

    // Pre-cancelled compile writes a `cancelled` receipt with zero PDF artifacts.
    let cancelled = || true;
    let canc_build = compiler::compile_snapshot(
        &snapshot,
        &dir.path().join("b-cancel"),
        &compiler::Identity {
            owner_user_id: 7,
            document_id: doc_id,
            build_id: "3".repeat(32),
            engine: "pdflatex".into(),
        },
        &cancelled,
    )
    .unwrap();
    assert_eq!(canc_build.receipt["status"], "cancelled");
    assert_eq!(canc_build.receipt["diagnostics"][0]["code"], "cancelled");
    assert!(canc_build.receipt["artifacts"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
#[ignore = "requires a local latexmk and pdflatex installation"]
fn explicit_build_returns_final_page_labels_without_publishing_auxiliary_files() {
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir(project.path().join("paper")).unwrap();
    std::fs::write(
        project.path().join("paper/draft.tex"),
        r"\documentclass{article}
\begin{document}
\section{First}\label{fig:overview}
\newpage
\section{Body end}\label{tofu-pipeline-body-end}
\newpage
Appendix
\end{document}",
    )
    .unwrap();
    let result = build_project_explicit(
        project.path(),
        "paper/draft.tex",
        7,
        &"a".repeat(64),
        &"b".repeat(32),
        "pdflatex",
        &|| false,
    )
    .unwrap();
    assert_eq!(result.receipt["status"], "success", "{}", result.receipt);
    assert!(result
        .aux_labels
        .contains(r"\newlabel{fig:overview}{{1}{1}"));
    assert!(result
        .aux_labels
        .contains(r"\newlabel{tofu-pipeline-body-end}{{2}{2}"));
    assert!(result
        .artifacts
        .iter()
        .all(|(name, _)| !name.ends_with(".aux")));
}

#[test]
fn fault_formatting_relative_paths_and_temporary_directory_readonly_cleanup() {
    let f = Fault::build("compile_failed", &"x".repeat(1500));
    assert_eq!(f.code(), Some("compile_failed"));
    assert!(f.python_text().starts_with("BuildError: "));
    assert_eq!(f.command_error().len(), "BuildError: ".len() + 1000);
    assert_eq!(Fault::Value("bad".into()).python_text(), "ValueError: bad");
    assert_eq!(Fault::Key("k".into()).code(), None);

    assert_eq!(
        relative_posix(Path::new("/a/b"), Path::new("/a/b/c/d.tex")).as_deref(),
        Some("c/d.tex")
    );
    assert_eq!(
        relative_posix(Path::new("/a/b"), Path::new("/a/b")).as_deref(),
        Some(".")
    );
    assert_eq!(relative_posix(Path::new("/a/b"), Path::new("/x/y")), None);

    let parent = tempfile::tempdir().unwrap();
    let created_path = {
        let tmp = TemporaryDirectory::create(Some(parent.path())).unwrap();
        let locked = tmp.path.join("ro.txt");
        fs::write(&locked, b"readonly").unwrap();
        let mut perms = fs::metadata(&locked).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&locked, perms).unwrap();
        tmp.path.clone()
    };
    assert!(!created_path.exists());
}
