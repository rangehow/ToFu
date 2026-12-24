//! Kernel evidence that a live process still references a local path.
//!
//! Used by managed-scratch reclamation. A directory is reclaimable only when
//! no process has it as cwd or an open file, and no process environment names
//! it as `TMPDIR`/`TMP`/`TEMP`. Environment evidence matters because a
//! background command may have no open descriptor inside its scratch root.

use std::fs;
use std::path::Path;

fn is_or_under(candidate: &Path, root: &Path) -> bool {
    if candidate == root {
        return true;
    }
    candidate
        .strip_prefix(root)
        .is_ok_and(|suffix| suffix.components().next().is_some())
}

fn process_number(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_digit()))
}

fn environment_references(path: &Path) -> bool {
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        if !process_number(&entry.file_name()) {
            continue;
        }
        let Ok(raw) = fs::read(entry.path().join("environ")) else {
            continue;
        };
        for item in raw.split(|byte| *byte == 0) {
            let Some(eq) = item.iter().position(|byte| *byte == b'=') else {
                continue;
            };
            let (key, value) = (&item[..eq], &item[eq + 1..]);
            if key != b"TMPDIR" && key != b"TMP" && key != b"TEMP" {
                continue;
            }
            let Ok(value) = std::str::from_utf8(value) else {
                continue;
            };
            if is_or_under(Path::new(value), path) {
                return true;
            }
        }
    }
    false
}

fn descriptor_or_cwd_references(path: &Path) -> bool {
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        if !process_number(&entry.file_name()) {
            continue;
        }
        let proc_dir = entry.path();
        if fs::read_link(proc_dir.join("cwd")).is_ok_and(|cwd| is_or_under(&cwd, path)) {
            return true;
        }
        let Ok(fds) = fs::read_dir(proc_dir.join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if fs::read_link(fd.path()).is_ok_and(|target| is_or_under(&target, path)) {
                return true;
            }
        }
    }
    false
}

/// Whether any live process still uses `path`. Missing `/proc` evidence is
/// reported as not referenced; callers must pair this with owner evidence
/// (a kernel process identity or a legacy grace period).
pub fn references(path: &Path) -> bool {
    environment_references(path) || descriptor_or_cwd_references(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};

    struct ChildGuard(Option<Child>);

    impl ChildGuard {
        fn spawn(mut cmd: Command) -> Self {
            Self(Some(cmd.spawn().expect("spawn child process")))
        }

        fn close_stdin_and_wait(&mut self) {
            let mut child = self.0.take().expect("child still running");
            drop(child.stdin.take());
            let status = child.wait().expect("wait for child exit");
            assert!(
                status.success(),
                "expected clean EOF exit from child, got {status}"
            );
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                drop(child.stdin.take());
                if child.try_wait().ok().flatten().is_none() {
                    child.kill().ok();
                }
                child.wait().ok();
            }
        }
    }

    fn blocking_cat_command() -> Command {
        let mut cmd = Command::new("/bin/cat");
        cmd.stdin(Stdio::piped()).stdout(Stdio::null());
        cmd
    }

    #[test]
    fn is_or_under_enforces_path_component_boundaries() {
        let root = Path::new("/tmp/tofu-scratch/job");
        assert!(is_or_under(root, root));
        assert!(is_or_under(Path::new("/tmp/tofu-scratch/job/"), root));
        assert!(is_or_under(Path::new("/tmp/tofu-scratch/job/sub"), root));
        assert!(is_or_under(
            Path::new("/tmp/tofu-scratch/job/sub/deep/file.txt"),
            root
        ));
        assert!(!is_or_under(
            Path::new("/tmp/tofu-scratch/job-sibling"),
            root
        ));
        assert!(!is_or_under(Path::new("/tmp/tofu-scratch"), root));
    }

    #[test]
    fn a_child_tmpdir_keeps_a_path_referenced_until_exit() {
        let base = tempfile::tempdir().expect("tempdir");
        let path = base.path().join("live");
        fs::create_dir_all(&path).expect("create live dir");

        let mut cmd = blocking_cat_command();
        cmd.env("TMPDIR", &path);
        let mut child = ChildGuard::spawn(cmd);

        assert!(references(&path));
        child.close_stdin_and_wait();
        assert!(!references(&path));
    }

    #[test]
    fn a_sibling_prefix_is_not_a_reference() {
        let base = tempfile::tempdir().expect("tempdir");
        let path = base.path().join("prefix");
        let sibling = base.path().join("prefix-sibling");
        fs::create_dir_all(&path).expect("create target dir");
        fs::create_dir_all(&sibling).expect("create sibling dir");

        let mut cmd = blocking_cat_command();
        cmd.env("TMPDIR", &sibling).current_dir(&sibling);
        let mut child = ChildGuard::spawn(cmd);

        assert!(
            references(&sibling),
            "live child referencing sibling must keep sibling referenced"
        );
        assert!(
            !references(&path),
            "sibling path sharing string prefix must not keep target referenced"
        );

        child.close_stdin_and_wait();
        assert!(!references(&sibling));
        assert!(!references(&path));
    }

    #[test]
    fn nested_child_cwd_open_fd_and_tmp_variants_keep_root_referenced_until_exit() {
        let base = tempfile::tempdir().expect("tempdir");
        let root = base.path().join("root");
        let nested = root.join("nested").join("deep");
        let sibling = base.path().join("root-other");
        fs::create_dir_all(&nested).expect("create nested dir");
        fs::create_dir_all(&sibling).expect("create sibling dir");

        // 1. Nested cwd holds root referenced (and sibling stays unreferenced).
        let mut cwd_cmd = blocking_cat_command();
        cwd_cmd.current_dir(&nested);
        let mut cwd_child = ChildGuard::spawn(cwd_cmd);
        assert!(references(&root));
        assert!(references(&nested));
        assert!(!references(&sibling));
        cwd_child.close_stdin_and_wait();
        assert!(!references(&root));

        // 2. Open file descriptor inside nested dir holds root referenced.
        let held_file = nested.join("held.log");
        let file = fs::File::create(&held_file).expect("create held file");
        let mut fd_cmd = Command::new("/bin/cat");
        fd_cmd.stdin(Stdio::piped()).stdout(Stdio::from(file));
        let mut fd_child = ChildGuard::spawn(fd_cmd);
        assert!(references(&root));
        assert!(references(&held_file));
        fd_child.close_stdin_and_wait();
        assert!(!references(&root));

        // 3. TMP and TEMP env vars count; unrelated env vars do not.
        for var in ["TMP", "TEMP"] {
            let mut env_cmd = blocking_cat_command();
            env_cmd.env(var, &nested);
            let mut env_child = ChildGuard::spawn(env_cmd);
            assert!(references(&root), "{var} nested path must reference root");
            env_child.close_stdin_and_wait();
            assert!(!references(&root), "{var} must clear after child exit");
        }

        let mut ignored_cmd = blocking_cat_command();
        ignored_cmd.env("TOFU_UNRELATED_SCRATCH_VAR", &nested);
        let mut ignored_child = ChildGuard::spawn(ignored_cmd);
        assert!(
            !references(&root),
            "unrelated env vars must not mark path referenced"
        );
        ignored_child.close_stdin_and_wait();
    }

    #[test]
    #[cfg(unix)]
    fn symlink_cwd_references_canonical_target_and_symlink_tmpdir_references_link_path() {
        use std::os::unix::fs::symlink;

        let base = tempfile::tempdir().expect("tempdir");
        let canonical_base = fs::canonicalize(base.path()).expect("canonicalize tempdir");
        let target = canonical_base.join("real-dir");
        let nested_target = target.join("child");
        let link = canonical_base.join("link-dir");
        fs::create_dir_all(&nested_target).expect("create nested target");
        symlink(&target, &link).expect("create directory symlink");

        // Kernel resolves /proc/<pid>/cwd through the symlink to the real target directory.
        let mut cwd_cmd = blocking_cat_command();
        cwd_cmd.current_dir(link.join("child"));
        let mut cwd_child = ChildGuard::spawn(cwd_cmd);
        assert!(
            references(&target),
            "cwd entered via symlink must reference the real target directory"
        );
        cwd_child.close_stdin_and_wait();
        assert!(!references(&target));

        // /proc/<pid>/environ preserves the literal symlink path in TMPDIR.
        let mut env_cmd = blocking_cat_command();
        env_cmd.env("TMPDIR", link.join("child"));
        let mut env_child = ChildGuard::spawn(env_cmd);
        assert!(
            references(&link),
            "TMPDIR pointing beneath symlink must reference the symlink path"
        );
        env_child.close_stdin_and_wait();
        assert!(!references(&link));
    }
}
