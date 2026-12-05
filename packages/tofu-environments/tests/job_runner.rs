#![cfg(target_os = "linux")]

use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;

fn spec(script: &str, outputs: &[&str], seconds: u64, bytes: u64) -> Value {
    json!({
        "version":1,"project":"fixture","command":["/bin/sh","-c",script],
        "source":{"uri":"file:///owned/source.zip","sha256":"0".repeat(64)},
        "resources":{"cpu":1,"memory_gib":1,"gpu_count":0},
        "limits":{"runtime_seconds":seconds,"gpu_seconds":0,"result_bytes":bytes},
        "outputs":outputs,"provider_options":{},
    })
}

fn run(root: &Path, spec: &Value) -> (bool, Value) {
    let file = root.join("job-spec.json");
    std::fs::write(&file, spec.to_string()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_tofu-job-runner"))
        .arg(&file)
        .arg("--workdir")
        .arg(root)
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let result = stdout.strip_prefix("TOFU_JOB_RESULT=").unwrap_or_else(|| {
        panic!(
            "Missing job receipt: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (
        output.status.success(),
        serde_json::from_str(result).unwrap(),
    )
}

#[test]
fn real_job_seals_an_owned_output_and_preserves_the_exit_code() {
    use sha2::{Digest, Sha256};
    let job = tempfile::tempdir().unwrap();
    let (success, result) = run(
        job.path(),
        &spec(
            "mkdir -p results; printf '{}' > results/report.json; printf done",
            &["results/report.json"],
            3,
            32,
        ),
    );
    assert!(success);
    assert_eq!(result["state"], "succeeded");
    assert_eq!(result["exit_code"], 0);
    assert_eq!(result["stdout"], "done");
    assert_eq!(
        result["outputs"],
        json!([{
            "name":"results/report.json","bytes":2,"sha256":format!("{:x}",Sha256::digest(b"{}")),
        }])
    );
    let (success, result) = run(job.path(), &spec("printf refused >&2; exit 9", &[], 3, 32));
    assert!(!success);
    assert_eq!(result["exit_code"], 9);
    assert_eq!(result["stderr"], "refused");
    assert_eq!(result["outputs"], json!([]));
}

#[test]
fn logs_and_files_spend_one_result_allowance() {
    let job = tempfile::tempdir().unwrap();
    let (success, result) = run(
        job.path(),
        &spec("printf abcde; printf fghij >&2; sleep 30", &[], 3, 8),
    );
    assert!(!success);
    assert_eq!(result["error"], "result_limit");
    assert_eq!(
        result["stdout"].as_str().unwrap().len() + result["stderr"].as_str().unwrap().len(),
        8
    );
    let (success, result) = run(
        job.path(),
        &spec("printf hello; printf bytes > report", &["report"], 3, 8),
    );
    assert!(!success);
    assert_eq!(result["error"], "result_limit");
    assert_eq!(result["outputs"], json!([]));
}

#[test]
fn rejected_output_types_and_missing_results_do_not_pass() {
    let job = tempfile::tempdir().unwrap();
    for (command, output, reason) in [
        (
            "printf safe > target; ln -s target redirect",
            "redirect",
            "invalid_output",
        ),
        (
            "mkdir -p target_dir; ln -s target_dir alias",
            "alias/missing",
            "invalid_output",
        ),
        ("mkfifo special", "special", "invalid_output"),
        ("true", "absent", "missing_output"),
    ] {
        let (success, result) = run(job.path(), &spec(command, &[output], 3, 64));
        assert!(!success);
        assert_eq!(result["error"], reason);
    }
}

#[test]
fn the_deadline_reclaims_a_descendant_even_after_its_leader_exits() {
    let job = tempfile::tempdir().unwrap();
    let (success, result) = run(job.path(), &spec("sleep 30 & echo $!; exit 0", &[], 1, 64));
    assert!(!success);
    assert_eq!(result["error"], "runtime_limit");
    let pid: u32 = result["stdout"].as_str().unwrap().trim().parse().unwrap();
    assert!(!Path::new(&format!("/proc/{pid}")).exists());
}
