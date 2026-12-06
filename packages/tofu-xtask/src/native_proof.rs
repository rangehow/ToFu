//! Run fixed native verification suites on executables built from a clean Git snapshot.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Instant;

struct Suite {
    name: &'static str,
    crate_dir: &'static str,
    binary: &'static str,
    tests: &'static [&'static str],
}

fn suite(args: &[String]) -> Result<Suite, String> {
    const USAGE: &str = "usage: tofu-xtask native-proof <engine-wire|sql-wire>";
    let [selection] = args else {
        return Err(USAGE.into());
    };
    match selection.as_str() {
        "engine-wire" => Ok(Suite {
            name: "engine-wire",
            crate_dir: "packages/tofu-core-rs",
            binary: "tofu-engine",
            tests: &["engine_session_golden"],
        }),
        "sql-wire" => Ok(Suite {
            name: "sql-wire",
            crate_dir: "packages/tofu-sql-authority",
            binary: "tofu-sql-authority",
            tests: &["pg_wire_v3", "maintenance_cli"],
        }),
        _ => Err(USAGE.into()),
    }
}

fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .map_err(|error| format!("could not start Git: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    String::from_utf8(output.stdout).map_err(|error| error.to_string())
}

fn digest(path: &Path) -> Result<String, String> {
    let error = |error: io::Error| format!("cannot hash {}: {error}", path.display());
    let mut file = File::open(path).map_err(error)?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(error)?;
        if count == 0 {
            return Ok(format!("{:x}", hash.finalize()));
        }
        hash.update(&buffer[..count]);
    }
}

fn artifact_paths(
    suite: &Suite,
    crate_dir: &Path,
    target_dir: &Path,
    scratch: &Path,
) -> Result<BTreeMap<String, PathBuf>, String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command
        .current_dir(crate_dir)
        .env("TMPDIR", scratch)
        .args([
            "test",
            "--locked",
            "--offline",
            "--release",
            "--no-run",
            "--message-format=json",
        ])
        .arg("--target-dir")
        .arg(target_dir);
    for name in suite.tests {
        command.args(["--test", name]);
    }
    let paths = reported_executables(&mut command, |item, name| {
        (name == suite.binary && is_binary_artifact(item))
            || (suite.tests.contains(&name) && item["target"]["kind"] == json!(["test"]))
    })?;
    if !paths.values().all(|path| path.starts_with(target_dir)) {
        return Err("Cargo reported a native proof executable outside its target directory".into());
    }
    if paths.len() != suite.tests.len() + 1 {
        return Err("Cargo did not produce the declared binary and test executables".into());
    }
    Ok(paths)
}

fn is_binary_artifact(item: &Value) -> bool {
    item["target"]["kind"] == json!(["bin"]) && item["profile"]["test"] == false
}

fn reported_executables(
    command: &mut Command,
    select: impl Fn(&Value, &str) -> bool,
) -> Result<BTreeMap<String, PathBuf>, String> {
    let output = command
        .output()
        .map_err(|error| format!("could not start Cargo: {error}"))?;
    io::stderr()
        .write_all(&output.stderr)
        .map_err(|error| error.to_string())?;
    let stdout = String::from_utf8(output.stdout).map_err(|error| error.to_string())?;
    let mut paths = BTreeMap::new();
    for line in stdout.lines() {
        let item: Value =
            serde_json::from_str(line).map_err(|error| format!("invalid Cargo report: {error}"))?;
        if let Some(message) = item["message"]["rendered"].as_str() {
            eprint!("{message}");
        }
        if item["reason"] != "compiler-artifact" {
            continue;
        }
        let (Some(path), Some(name)) =
            (item["executable"].as_str(), item["target"]["name"].as_str())
        else {
            continue;
        };
        if select(&item, name) {
            let path = Path::new(path)
                .canonicalize()
                .map_err(|error| error.to_string())?;
            if paths.insert(name.to_owned(), path).is_some() {
                return Err(format!("Cargo reported multiple executables for {name}"));
            }
        }
    }
    if !output.status.success() {
        return Err(format!(
            "native fixture build failed with {}",
            output.status
        ));
    }
    Ok(paths)
}

/// Resolve the source-matched standalone authority for ordinary server tests.
/// Cargo reports the executable selected by this checkout's target settings.
pub fn server_test_authority(repository: &Path) -> Result<PathBuf, String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let manifest = repository.join("packages/tofu-db/Cargo.toml");
    let mut command = Command::new(cargo);
    command
        .current_dir(repository)
        .args(["build", "--locked", "--offline", "--manifest-path"])
        .arg(&manifest)
        .args(["--bin", "tofu-db", "--message-format=json"]);
    reported_executables(&mut command, |item, name| {
        name == "tofu-db"
            && is_binary_artifact(item)
            && item["manifest_path"].as_str().map(Path::new) == Some(manifest.as_path())
    })?
    .remove("tofu-db")
    .ok_or_else(|| {
        "Cargo did not produce the standalone tofu-db test authority from the selected checkout"
            .into()
    })
}

fn passed_count(stdout: &[u8]) -> Option<u64> {
    let stdout = std::str::from_utf8(stdout).ok()?;
    let summary = stdout
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("test result: ok. "))?;
    let (count, _) = summary.split_once(" passed;")?;
    count.parse().ok()
}

pub fn run(args: &[String], repository: &Path) -> Result<ExitCode, String> {
    let suite = suite(args)?;
    let started = Instant::now();
    if !git(
        repository,
        &["status", "--porcelain", "--untracked-files=normal"],
    )?
    .is_empty()
    {
        return Err("native proof requires a clean checkout".into());
    }
    let revision = git(repository, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let revision = revision.trim();
    let tree = git(repository, &["rev-parse", &format!("{revision}^{{tree}}")])?;

    let temporary = tempfile::Builder::new()
        .prefix("tofu-native-proof-")
        .tempdir()
        .map_err(|error| error.to_string())?;
    let scratch = temporary
        .path()
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let source = scratch.join("source");
    let archive = scratch.join("source.tar");
    let target = scratch.join("target");
    fs::create_dir(&source).map_err(|error| error.to_string())?;
    git(
        repository,
        &[
            "archive",
            "--format=tar",
            "--output",
            archive
                .to_str()
                .ok_or("the proof scratch path must be UTF-8")?,
            revision,
        ],
    )?;
    let unpacked = Command::new("tar")
        .current_dir(&source)
        .arg("-xf")
        .arg(&archive)
        .status()
        .map_err(|error| format!("could not unpack the committed snapshot: {error}"))?;
    if !unpacked.success() {
        return Err(format!("snapshot unpack failed with {unpacked}"));
    }
    let archive_sha256 = digest(&archive)?;
    let crate_dir = source.join(suite.crate_dir);
    let paths = artifact_paths(&suite, &crate_dir, &target, &scratch)?;
    let mut hashes = BTreeMap::new();
    for (name, path) in &paths {
        hashes.insert(name, digest(path)?);
    }
    let mut passed = true;
    let mut runs = Vec::new();
    for name in suite.tests {
        let output = Command::new(&paths[*name])
            .current_dir(&crate_dir)
            .env("TMPDIR", &scratch)
            .output()
            .map_err(|error| format!("{name} could not start: {error}"))?;
        io::stderr()
            .write_all(&output.stdout)
            .and_then(|()| io::stderr().write_all(&output.stderr))
            .map_err(|error| error.to_string())?;
        let count = passed_count(&output.stdout);
        let verified = output.status.success() && count.is_some_and(|count| count > 0);
        passed &= verified;
        runs.push(
            json!({"target":name,"status":output.status.code(),"passed":verified,"test_count":count}),
        );
    }
    for (name, path) in &paths {
        if hashes[name] != digest(path)? {
            return Err(format!("{name} changed while the verification ran"));
        }
    }
    println!(
        "{}",
        json!({
            "contract":"tofu.native-test-proof/v1","suite":suite.name,"commit":revision,
            "tree":tree.trim(),"source_archive_sha256":archive_sha256,"executable_sha256":hashes,
            "tests":runs,"passed":passed,"elapsed_ms":started.elapsed().as_millis() as u64,
        })
    );
    Ok(if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_proof_rejects_dirty_input_and_empty_test_evidence() {
        let directory = tempfile::tempdir().unwrap();
        git(directory.path(), &["init", "--quiet"]).unwrap();
        fs::write(directory.path().join("uncommitted"), "fixture").unwrap();
        let refusal = run(&["engine-wire".into()], directory.path()).unwrap_err();
        assert_eq!(refusal, "native proof requires a clean checkout");
        assert_eq!(
            passed_count(b"running 0 tests\ntest result: ok. 0 passed; 0 failed;"),
            Some(0)
        );
        assert_eq!(
            passed_count(b"test result: ok. 1 passed; 0 failed;"),
            Some(1)
        );
        assert_eq!(
            passed_count(b"test result: FAILED. 1 passed; 1 failed;"),
            None
        );
    }
}
