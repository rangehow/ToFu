//! Git input for the test and delivery planners. Each owner of a move must
//! see its own path, even when Git would normally fold the pair into a rename.
use std::path::Path;
use std::process::Command;

pub(crate) fn records(root: &Path, args: &[&str]) -> Result<Vec<String>, String> {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .map_err(|error| format!("failed to run git: {error}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let names = String::from_utf8(out.stdout)
        .map_err(|e| format!("git {} returned a non-UTF-8 path: {e}", args.join(" ")))?;
    Ok(names.split_terminator('\0').map(str::to_owned).collect())
}

pub(crate) fn diff(root: &Path, revision: &str) -> Result<Vec<String>, String> {
    records(
        root,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            "--end-of-options",
            revision,
            "--",
        ],
    )
}
