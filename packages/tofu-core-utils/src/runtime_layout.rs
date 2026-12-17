//! Install-tree working-tree classification shared by self-update and runtime
//! maintenance.
//!
//! The checkout mixes three kinds of paths:
//! - tracked **source** that an update must never silently overwrite;
//! - mutable **runtime/user state** (`data/`, `logs/`, `.tofu/`, …) that churns
//!   on its own and must not block an update;
//! - **generated tracked output** (the published Vite graph) that every
//!   frontend build rewrites. It is reproducible, so it must not block an
//!   update either, but an update must restore only the exact paths the
//!   incoming revision touches.
//!
//! Keeping the registry in one crate makes `/api/v4/update/check`, the apply
//! path, and any future overlay use the same boundary. The registry is
//! data-only: no filesystem access, no environment reads, no policy knobs.

#![forbid(unsafe_code)]

/// Agent artifact prefix. Any path segment equal to `.tofu` or starting with
/// `.tofu` is install-tree state, including `.tofu-envs/` and `.tofu-install-cache/`.
pub const ARTIFACT_PREFIX: &str = ".tofu";

/// Mutable install-tree state that belongs to the user/runtime, never to an
/// update. These paths are excluded from source-update blocking checks.
pub const RUNTIME_STATE_PREFIXES: &[&str] = &[
    ".tofu/",
    "data/",
    "logs/",
    "uploads/",
    "outputs/",
    "overleaf_cache/",
    "lib/.project_sessions/",
];

/// Tracked, reproducible build output and transient Vite staging/swap
/// directories (`.vite-build-`, `.vite-restore-`, `.vite-old-`). A dirty tree
/// here is expected after a frontend build or publish/rollback and is safe to
/// restore from the base revision before a fast-forward; it never blocks an
/// update on its own.
pub const GENERATED_OUTPUT_PREFIXES: &[&str] = &[
    "static/vite/",
    "static/.vite-build-",
    "static/.vite-restore-",
    "static/.vite-old-",
];

/// VCS and tool/build directories that must never be overwritten by a
/// whole-tree overlay. They are usually untracked, so they do not participate
/// in the tracked-source status check.
pub const VCS_BUILD_PREFIXES: &[&str] = &[
    ".git/",
    ".venv/",
    "venv/",
    "node_modules/",
    "__pycache__/",
    ".update_backup/",
    "target/",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkingTreeClass {
    /// Tracked source that an update would overwrite: commit or revert first.
    Source,
    /// Mutable user/runtime state: never blocks an update.
    Runtime,
    /// Reproducible generated tracked output: tolerated, and restored only
    /// where the incoming revision overlaps it.
    Generated,
}

/// Normalize a Git-reported path into the install-root-relative form used by
/// the registry. Handles leading `./` and Windows separators.
pub fn normalize_rel(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    match replaced.strip_prefix("./") {
        Some(rest) => rest.to_owned(),
        None => replaced,
    }
}

/// True when any path segment is an agent artifact (` .tofu`, `.tofu-envs`,
/// `.tofu-install-cache`, …). Git status emits forward slashes on every OS.
pub fn is_agent_artifact_path(path: &str) -> bool {
    path.split('/')
        .filter(|segment| !segment.is_empty())
        .any(|segment| segment == ARTIFACT_PREFIX || segment.starts_with(ARTIFACT_PREFIX))
}

fn matches_directory_prefix(path: &str, prefix: &str) -> bool {
    let dir = prefix.trim_end_matches('/');
    if dir.is_empty() {
        return false;
    }
    path == dir || path.starts_with(prefix)
}

fn matches_registered_prefix(path: &str, prefix: &str) -> bool {
    if prefix.ends_with('/') {
        matches_directory_prefix(path, prefix)
    } else {
        !prefix.is_empty() && path.starts_with(prefix)
    }
}

/// Classify one install-root-relative working-tree path.
pub fn classify_working_tree_path(path: &str) -> WorkingTreeClass {
    let path = normalize_rel(path);
    if path.is_empty() {
        return WorkingTreeClass::Source;
    }
    if is_agent_artifact_path(&path)
        || RUNTIME_STATE_PREFIXES
            .iter()
            .any(|prefix| matches_registered_prefix(&path, prefix))
    {
        return WorkingTreeClass::Runtime;
    }
    if GENERATED_OUTPUT_PREFIXES
        .iter()
        .any(|prefix| matches_registered_prefix(&path, prefix))
    {
        return WorkingTreeClass::Generated;
    }
    WorkingTreeClass::Source
}

/// True when a dirty path is tolerated by the update check. A tolerated path
/// never blocks `can_apply`; generated paths are additionally normalized where
/// the incoming revision overlaps them.
pub fn is_tolerated_working_tree_change(path: &str) -> bool {
    classify_working_tree_path(path) != WorkingTreeClass::Source
}

/// True when `path` is mutable runtime/user state.
pub fn is_runtime_state(path: &str) -> bool {
    classify_working_tree_path(path) == WorkingTreeClass::Runtime
}

/// True when `path` is reproducible generated tracked output.
pub fn is_generated_output(path: &str) -> bool {
    classify_working_tree_path(path) == WorkingTreeClass::Generated
}

/// True when a whole-tree overlay must skip this path.
pub fn is_overlay_skipped(path: &str) -> bool {
    let path = normalize_rel(path);
    if path.is_empty() {
        return false;
    }
    is_agent_artifact_path(&path)
        || RUNTIME_STATE_PREFIXES
            .iter()
            .chain(GENERATED_OUTPUT_PREFIXES.iter())
            .any(|prefix| matches_registered_prefix(&path, prefix))
        || VCS_BUILD_PREFIXES
            .iter()
            .any(|prefix| matches_directory_prefix(&path, prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_edits_block_and_every_state_class_is_tolerated() {
        for path in ["Cargo.toml", "packages/tofu-server/src/lib.rs", "VERSION"] {
            assert_eq!(
                classify_working_tree_path(path),
                WorkingTreeClass::Source,
                "{path}"
            );
            assert!(!is_tolerated_working_tree_change(path), "{path}");
        }
        for path in [
            ".tofu/skills/mine.md",
            ".tofu-envs/uv/bin/python",
            "data/app.db",
            "logs/server.log",
            "uploads/photo.png",
            "outputs/smoke.json",
            "overleaf_cache/project/main.tex",
            "lib/.project_sessions/s1/modifications.json",
        ] {
            assert_eq!(
                classify_working_tree_path(path),
                WorkingTreeClass::Runtime,
                "{path}"
            );
            assert!(is_runtime_state(path), "{path}");
            assert!(is_tolerated_working_tree_change(path), "{path}");
            assert!(is_overlay_skipped(path), "{path}");
        }
        for path in [
            "static/vite/manifest.json",
            "static/vite/assets/main-abc.js",
            "static/.vite-build-7yjnAN/index.html",
            "static/.vite-restore-123/manifest.json",
            "static/.vite-old-123/assets/a.js",
        ] {
            assert_eq!(
                classify_working_tree_path(path),
                WorkingTreeClass::Generated,
                "{path}"
            );
            assert!(is_generated_output(path), "{path}");
            assert!(is_tolerated_working_tree_change(path), "{path}");
            assert!(is_overlay_skipped(path), "{path}");
        }
    }

    #[test]
    fn prefixes_match_whole_segments_only() {
        assert_eq!(
            classify_working_tree_path("database/app.db"),
            WorkingTreeClass::Source
        );
        assert_eq!(
            classify_working_tree_path("static/vitefoo.js"),
            WorkingTreeClass::Source
        );
        assert_eq!(
            classify_working_tree_path("static/.vite-buildx/file"),
            WorkingTreeClass::Source
        );
        for path in [
            "static/app.js",
            "static/.vite-other/x",
            "static/.vite-restorex/file",
            "static/.vite-oldx/file",
        ] {
            assert_eq!(
                classify_working_tree_path(path),
                WorkingTreeClass::Source,
                "{path}"
            );
            assert!(!is_generated_output(path), "{path}");
            assert!(!is_tolerated_working_tree_change(path), "{path}");
            assert!(!is_overlay_skipped(path), "{path}");
        }
        assert_eq!(
            classify_working_tree_path("static/vitest/setup.ts"),
            WorkingTreeClass::Source
        );
        assert_eq!(
            classify_working_tree_path("uploads2/file"),
            WorkingTreeClass::Source
        );
        assert_eq!(
            classify_working_tree_path("packages/.tofu-test/file"),
            WorkingTreeClass::Runtime
        );
        assert_eq!(
            classify_working_tree_path("target/release/tofu-server"),
            WorkingTreeClass::Source
        );
        assert!(is_overlay_skipped("target/release/tofu-server"));
    }

    #[test]
    fn paths_are_normalized_before_classification() {
        assert_eq!(
            classify_working_tree_path("./static\\vite\\manifest.json"),
            WorkingTreeClass::Generated
        );
        assert_eq!(
            classify_working_tree_path("data\\app.db"),
            WorkingTreeClass::Runtime
        );
        assert_eq!(
            classify_working_tree_path("./packages/tofu-server/src/lib.rs"),
            WorkingTreeClass::Source
        );
    }
}
