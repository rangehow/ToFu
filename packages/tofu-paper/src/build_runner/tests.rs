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
                "printf '%s\\n' \"$$\" > compiler.pid; exec /bin/sleep 30",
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
            std::thread::sleep(Duration::from_millis(10));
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
