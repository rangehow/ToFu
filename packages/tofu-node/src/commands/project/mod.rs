//! Project (share-root) commands: the port of `packages/tofu-node/src`.
//!
//! Remote-project contract (docs/modules/remote_execution.md):
//!
//! * Path validation lives on the node: commands address files as `root` (a
//!   name from this node's own declared `share_roots`) plus a root-RELATIVE
//!   path. The real path of the target must stay inside the root: `..`,
//!   absolute paths, sibling-prefix attacks and symlink escapes are refused.
//! * Snapshot-before-write: every write to an existing file first copies it to
//!   `<root>/.tofu/file-history/<md5(abspath)>/<epoch_ns>`.
//! * Freshness gate: a write to an EXISTING file requires a read stamp from
//!   this node process and is refused when the file changed on disk since that
//!   read. A fresh `project_read_files` re-arms the stamp; the node's own
//!   successful write re-arms it too.
//!
//! Listings and searches port the `lib/project_mod` read tools the Python
//! node imports (`IGNORE_DIRS`, root `.gitignore`/`.ignore` rules, the
//! ripgrep regex and glob dialects, the same result text). The desktop file
//! reads (`files.rs`) resolve through [`shared_path`].

mod command_guard;
mod command_parser;
mod file_ops;
mod ignore_globs;
mod roots;
mod search;
mod semantics;
#[cfg(test)]
mod tests;

pub use command_guard::start_project_run;
pub(crate) use command_guard::verify_project_command;
pub(crate) use file_ops::decode_text;
pub use file_ops::{apply_diff, edit_file, list_dir, read_files, write_file};
#[cfg(test)]
pub(crate) use roots::{realpath, set_test_roots};
pub(crate) use roots::{resolve, shared_path};
pub use search::{find_files, grep_search};
pub(crate) use semantics::{local_time, py_repr, thousands, truthy};
