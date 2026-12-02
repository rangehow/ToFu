//! Pure-Rust project shell analysis, command safety guards, Git scope and
//! classification, glob/grep translation, insertion conflict resolution,
//! network/download intent analysis, and CLI daemon engine for Tofu.

pub mod ansi_normalize;
pub mod command_heredoc;
pub mod command_setup;
pub mod command_structure;
pub mod command_targets;
pub mod dangerous_cmd;
pub mod delete_guard;
pub mod delivery_retry;
pub mod difflib_compat;
pub mod download_intent;
pub mod edit_text;
pub mod error;
pub mod git_classify;
pub mod git_guard;
pub mod git_scope;
pub mod gitignore_suggest;
pub mod glob_match;
pub mod grep_circuit;
pub mod grep_redirect;
pub mod grep_translate;
pub mod guidance;
pub mod insertion_conflicts;
pub mod network_probe;
pub mod output_clean;
pub mod package_network;
pub mod rpc;
pub mod scan_grep_guard;
pub mod shell_lex;
pub mod shlex_compat;

pub use error::{ProjectError, ProjectResult};
