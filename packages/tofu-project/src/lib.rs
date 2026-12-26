//! Pure-Rust project shell analysis, command safety guards, Git scope and
//! classification, glob/grep translation, insertion conflict resolution,
//! network/download intent analysis, and CLI daemon engine for Tofu.

pub mod ansi_normalize;
pub(crate) mod candidate_worktree;
pub mod command_heredoc;
pub mod command_setup;
pub mod command_structure;
pub mod command_targets;
pub mod context_core;
pub mod copy_plan;
pub mod dag_pump;
pub mod dag_rpc;
pub mod dangerous_cmd;
pub mod delete_guard;
pub mod delivery_harness;
pub mod delivery_manifest;
pub mod delivery_verify_core;
pub mod difflib_compat;
pub mod dispatch_changes_budget;
pub mod dispatch_continuation_delegation;
pub mod dispatch_core;
pub mod dispatch_repo_core;
pub mod dispatch_repo_ext;
pub mod dispatch_retry;
pub mod download_intent;
pub mod edit_text;
pub mod error;
#[cfg(unix)]
pub mod file_undo_journal;
#[cfg(unix)]
pub mod file_write_journal;
pub(crate) mod fs_compat;
pub mod git_classify;
pub mod git_guard;
pub mod git_landing_engine;
pub mod git_lanes_engine;
pub mod git_scope;
pub mod gitignore_suggest;
pub mod glob_match;
pub mod green_spine;
pub mod green_spine_config;
pub mod grep_circuit;
pub mod grep_engine_plan;
pub mod grep_redirect;
pub mod grep_translate;
pub mod guidance;
pub mod insertion_conflicts;
pub mod journal_core;
pub mod landing_core;
pub mod landing_ops_core;
pub mod landing_source_pin;
pub mod landing_verification;
pub mod managed_repo_core;
pub mod modifications_cmd_core;
pub mod network_cmd;
pub mod network_probe;
pub mod output_clean;
pub mod package_network;
pub mod post_edit_checks;
pub mod project_cli;
pub mod project_lifecycle;
pub mod pycache_policy;
pub mod radar_queue_core;
pub mod read_tools_core;
pub mod run_cmd_core;
pub mod scan_grep_guard;
pub mod shell_find_core;
pub mod shell_lex;
pub mod shlex_compat;
pub mod state_file;
pub mod toolchains_core;
pub mod topology_tracker;
pub mod tree_index_core;
pub mod undo_intents_core;
pub mod wip_replay;
pub mod wip_snapshot;
pub mod workspace_meta;
pub mod worktree_prune;
pub mod write_lease_arbiter;

pub use error::{ProjectError, ProjectResult};

#[cfg(test)]
pub(crate) mod tempdir_guard {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    pub(crate) struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        pub(crate) fn new(prefix: &str) -> std::io::Result<Self> {
            let pid = std::process::id();
            for _ in 0..64 {
                let seq = SEQ.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!("{prefix}{pid}-{seq}"));
                match crate::fs_compat::create_dir_private(&path) {
                    Ok(()) => return Ok(Self(path)),
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(err) => return Err(err),
                }
            }
            Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "failed to allocate temporary directory after 64 attempts",
            ))
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn new_creates_private_0700_directory() {
        let guard = TempDirGuard::new("tofu-tdg-mode-").expect("create tempdir");
        let meta = std::fs::symlink_metadata(guard.path()).expect("symlink_metadata");
        assert!(meta.is_dir());
        assert_eq!(crate::fs_compat::permissions_mode(&meta) & 0o777, 0o700);
    }
}
