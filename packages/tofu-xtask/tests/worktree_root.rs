#![cfg(unix)]

use serde_json::json;
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

fn checkout(root: &Path) {
    for file in [
        "contracts/api_v1.yaml",
        "packages/tofu-xtask/Cargo.toml",
        "packages/tofu-db/Cargo.toml",
    ] {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "").unwrap();
    }
}

#[test]
fn a_reused_xtask_build_selects_the_callers_checkout_and_checks_cargo_origin() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("selected-checkout");
    let competing_root = scratch.path().join("different-checkout");
    checkout(&root);
    checkout(&competing_root);
    let root = root.canonicalize().unwrap();
    let cargo = scratch.path().join("cargo-fixture");
    fs::write(
        &cargo,
        r#"#!/bin/sh
set -eu
test "$(pwd -P)" = "$TOFU_XTASK_EXPECTED_WORKTREE" || { echo "Wrong source checkout" >&2; exit 19; }
cat "$TOFU_XTASK_CARGO_REPORT"
"#,
    )
    .unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o700)).unwrap();
    let binary = scratch.path().join("report-tofu-db");
    fs::write(&binary, "synthetic cargo artifact").unwrap();
    let report = scratch.path().join("cargo-report.jsonl");
    let command = |directory: &Path, flags: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tofu-xtask"))
            .current_dir(directory)
            .arg("server-test-authority")
            .args(flags)
            .env("CARGO", &cargo)
            .env("TOFU_XTASK_EXPECTED_WORKTREE", &root)
            .env("TOFU_XTASK_CARGO_REPORT", &report)
            .output()
            .unwrap()
    };
    let write_report = |checkout: &Path| {
        fs::write(
            &report,
            json!({
                "reason":"compiler-artifact",
                "manifest_path":checkout.join("packages/tofu-db/Cargo.toml"),
                "target":{"name":"tofu-db","kind":["bin"]},
                "profile":{"test":false},
                "executable":binary,
            })
            .to_string(),
        )
        .unwrap();
    };
    write_report(&root);
    let output = command(&root.join("packages/tofu-xtask"), &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        binary.canonicalize().unwrap().to_str().unwrap()
    );

    let output = command(scratch.path(), &["--root", root.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    write_report(&competing_root);
    let wrong = command(&root, &[]);
    assert!(!wrong.status.success());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("from the selected checkout"));

    let missing = command(scratch.path(), &[]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("Use --root"));
}

#[test]
fn behavior_runs_related_specs_from_the_selected_checkout_and_requires_vitest() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path();
    checkout(root);
    let bin = root.join("node_modules/.bin");
    fs::create_dir_all(&bin).unwrap();
    let script = |name: &str, body: &str| {
        let path = bin.join(name);
        fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    };
    script("cargo", r#"echo '{"packages":[]}'"#);
    script("node", "exit 0");
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_tofu-xtask"))
            .current_dir(root)
            .env("CARGO", bin.join("cargo"))
            .env("PATH", &bin)
            .args(["test-behavior", "--files", "frontend/src/工具 test.ts"])
            .output()
            .unwrap()
    };
    let missing = run();
    assert!(
        !missing.status.success(),
        "a missing Vitest must fail the selected track"
    );
    assert!(String::from_utf8_lossy(&missing.stderr).contains("vitest"));
    script("vitest", r#"printf '%s\n' "$@" > received"#);
    let ok = run();
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert_eq!(
        fs::read_to_string(root.join("received")).unwrap(),
        "related\n--run\n--passWithNoTests\nfrontend/src/工具 test.ts\n"
    );
    script("vitest", "exit 1");
    assert!(!run().status.success());
}
