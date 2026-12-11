//! Pure-Rust project shell analysis, command safety guards, Git scope and
//! classification, glob/grep translation, insertion conflict resolution,
//! network/download intent analysis, and CLI daemon engine for Tofu.

pub mod ansi_normalize;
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
pub mod delivery_retry;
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
pub mod git_classify;
pub mod git_guard;
pub mod git_landing_engine;
pub mod git_lanes_engine;
pub mod git_scope;
pub mod gitignore_suggest;
pub mod glob_match;
pub mod green_spine;
pub mod grep_circuit;
pub mod grep_engine_plan;
pub mod grep_redirect;
pub mod grep_translate;
pub mod guidance;
pub mod ignore_coverage;
pub mod insertion_conflicts;
pub mod journal_core;
pub mod landing_core;
pub mod landing_ops_core;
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
pub mod rpc;
pub mod run_cmd_core;
pub mod scan_grep_guard;
pub mod shell_find_core;
pub mod shell_lex;
pub mod shlex_compat;
pub mod state_file;
pub mod toolchains_core;
pub mod tools_display;
pub mod topology_tracker;
pub mod tree_index_core;
pub mod undo_intents_core;
pub mod workspace_guards;
pub mod workspace_meta;
pub mod write_lease_arbiter;

pub use error::{ProjectError, ProjectResult};
