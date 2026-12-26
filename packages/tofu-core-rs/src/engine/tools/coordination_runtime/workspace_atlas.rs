//! Single authority for owner-scoped cross-project read-only visibility and
//! deterministic project directory summaries.
//!
//! Separates write confinement (strictly bound to one project or isolated
//! worktree) from owner-scoped read-only visibility across all of an owner's
//! registered repositories (`data/config/folders.json` +
//! `project.coordination.binding.v1`, excluding router/watchdog homes).

use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use tofu_storage_client::StorageV2Client;

use super::{
    normalize_project_path, record_list_all, router_home_path, watchdog_home_path,
    COORDINATION_BINDING_NAMESPACE,
};
use crate::engine::tools::tool_role_policy::SessionRole;
use crate::engine::tools::ProductionToolPort;

/// Registered owner folder entry from `data/config/folders.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwnerRegisteredFolder {
    pub(crate) name: String,
    pub(crate) paths: Vec<PathBuf>,
}

/// Read owner-scoped folder presets from `<data_root>/config/folders.json`,
/// excluding router/watchdog homes and non-directory paths.
pub(crate) fn owner_registered_folders(data_root: &Path, owner: u64) -> Vec<OwnerRegisteredFolder> {
    let router_home = router_home_path(data_root, owner);
    let watchdog_home = watchdog_home_path(data_root, owner);
    let Ok(text) = std::fs::read_to_string(data_root.join("config").join("folders.json")) else {
        return Vec::new();
    };
    let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for row in rows {
        let row_owner = match row.get("ownerUserId") {
            None => Some(1),
            Some(value) => value.as_i64(),
        };
        if row_owner != Some(owner as i64) {
            continue;
        }
        let name = row
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let mut paths = Vec::new();
        let mut push_path = |raw: &str| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return;
            }
            let path = Path::new(trimmed);
            if !path.is_absolute() || path == Path::new("/") {
                return;
            }
            let normalized = normalize_project_path(trimmed);
            if normalized == router_home || normalized == watchdog_home {
                return;
            }
            let root = PathBuf::from(&normalized);
            if root.is_dir() && !paths.contains(&root) {
                paths.push(root);
            }
        };
        let mut found_list = false;
        for key in ["projectPaths", "readOnlyPaths"] {
            if let Some(items) = row.get(key).and_then(Value::as_array) {
                for item in items {
                    if let Some(raw) = item.as_str() {
                        push_path(raw);
                        found_list = true;
                    }
                }
            }
        }
        if !found_list {
            if let Some(raw) = row.get("projectPath").and_then(Value::as_str) {
                push_path(raw);
            }
        }
        if !paths.is_empty() {
            out.push(OwnerRegisteredFolder { name, paths });
        }
    }
    out
}

/// Extract explicitly configured writable (`projectPaths`) and read-only
/// (`readOnlyPaths`) workspace roots from a Turn config object.
pub fn extract_configured_workspace_roots(
    config: &Map<String, Value>,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let parse_paths = |key: &str| -> Vec<PathBuf> {
        config
            .get(key)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default()
    };
    (parse_paths("projectPaths"), parse_paths("readOnlyPaths"))
}

/// Whether `workspace` is the owner's virtual Global Router home directory
/// (`<data_root>/router/<owner_user_id>`).
pub(crate) fn is_owner_router_home(
    workspace: &Path,
    data_root: Option<&Path>,
    owner_user_id: u64,
) -> bool {
    let Some(root) = data_root else {
        return false;
    };
    let router_home = PathBuf::from(router_home_path(root, owner_user_id));
    if workspace == router_home {
        return true;
    }
    canonical_best_effort(workspace) == canonical_best_effort(&router_home)
}

/// Collect every owner-registered project root for owner-scoped read-only
/// cross-project visibility.
pub(crate) fn owner_project_workspace_roots(
    client: &StorageV2Client,
    data_root: &Path,
    owner: u64,
) -> Vec<PathBuf> {
    owner_project_workspace_roots_optional(Some(client), data_root, owner)
}

/// Collect owner-registered project roots when storage may be absent (e.g.
/// standalone/embedded execution hosts with only `folders.json`).
pub fn owner_project_workspace_roots_optional(
    client: Option<&StorageV2Client>,
    data_root: &Path,
    owner: u64,
) -> Vec<PathBuf> {
    let router_home = router_home_path(data_root, owner);
    let watchdog_home = watchdog_home_path(data_root, owner);
    let binding_paths: Vec<String> = client
        .map(|storage| {
            record_list_all(
                storage,
                owner,
                COORDINATION_BINDING_NAMESPACE,
                Some(&format!("{owner}:")),
            )
            .unwrap_or_default()
            .iter()
            .filter_map(|row| {
                row.pointer("/value/projectPath")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect()
        })
        .unwrap_or_default();
    owner_project_workspace_roots_from(
        data_root,
        owner,
        &router_home,
        &watchdog_home,
        &binding_paths,
    )
}

pub(super) fn owner_project_workspace_roots_from(
    data_root: &Path,
    owner: u64,
    router_home: &str,
    watchdog_home: &str,
    binding_paths: &[String],
) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut push = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let path = Path::new(trimmed);
        if !path.is_absolute() || path == Path::new("/") {
            return;
        }
        let normalized = normalize_project_path(trimmed);
        if normalized == router_home || normalized == watchdog_home {
            return;
        }
        let root = PathBuf::from(&normalized);
        if !root.is_dir() || roots.contains(&root) {
            return;
        }
        roots.push(root);
    };

    for folder in owner_registered_folders(data_root, owner) {
        for path in folder.paths {
            push(&path.to_string_lossy());
        }
    }
    for raw in binding_paths {
        push(raw);
    }
    // Most specific root first so a nested project wins over its parent root.
    roots.sort_by_key(|root| std::cmp::Reverse(root.components().count()));
    roots
}

fn canonical_best_effort(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Filter `owner_roots` to sibling roots not equal to any path in `excluded`
/// (compared canonically) while preserving deterministic ordering.
pub(crate) fn owner_sibling_read_only_roots(
    owner_roots: &[PathBuf],
    excluded: &[&Path],
) -> Vec<PathBuf> {
    let excluded_canon: Vec<PathBuf> = excluded.iter().map(|p| canonical_best_effort(p)).collect();
    let mut out: Vec<PathBuf> = Vec::new();
    let mut seen_canon: Vec<PathBuf> = Vec::new();
    for root in owner_roots {
        let canon = canonical_best_effort(root);
        if excluded_canon.contains(&canon) || seen_canon.contains(&canon) {
            continue;
        }
        seen_canon.push(canon);
        out.push(root.clone());
    }
    out
}

/// Single-authority workspace root resolver separating write confinement from
/// owner-scoped read-only cross-project visibility.
///
/// - **Writable roots** (`extra_workspace_roots`): preserved exactly as
///   configured; never widened with sibling projects.
/// - **Read-only roots** (`read_only_roots`): for coordination roles that plan,
///   route, or synthesize across the owner's portfolio (`GlobalRouterL0`,
///   `AttendedCoordinator`, `ProjectCoordinatorL1`), automatically includes
///   every other owner-registered project root (strictly scoped to
///   `owner_user_id`). `Watchdog` remains a control-plane monitor with zero
///   added filesystem roots.
pub fn resolve_role_workspace_roots(
    role: SessionRole,
    workspace_dir: &Path,
    configured_extra_roots: Vec<PathBuf>,
    mut configured_read_only_roots: Vec<PathBuf>,
    client: Option<&StorageV2Client>,
    data_root: Option<&Path>,
    owner_user_id: u64,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let grants_owner_read_visibility = matches!(
        role,
        SessionRole::GlobalRouterL0
            | SessionRole::AttendedCoordinator
            | SessionRole::ProjectCoordinatorL1
    );
    if grants_owner_read_visibility {
        if let Some(root) = data_root {
            let owner_roots = owner_project_workspace_roots_optional(client, root, owner_user_id);
            let mut excluded: Vec<&Path> = Vec::with_capacity(
                1 + configured_extra_roots.len() + configured_read_only_roots.len(),
            );
            excluded.push(workspace_dir);
            for p in &configured_extra_roots {
                excluded.push(p.as_path());
            }
            for p in &configured_read_only_roots {
                excluded.push(p.as_path());
            }
            configured_read_only_roots
                .extend(owner_sibling_read_only_roots(&owner_roots, &excluded));
        }
    }
    (configured_extra_roots, configured_read_only_roots)
}

/// Convenience binder for execution hosts: extract configured roots from
/// `config`, resolve owner-scoped read-only visibility for `role`, and attach
/// them onto `tools`.
pub fn attach_role_workspace_roots(
    tools: ProductionToolPort,
    role: SessionRole,
    workspace_dir: &Path,
    config: Option<&Map<String, Value>>,
    client: Option<&StorageV2Client>,
    data_root: Option<&Path>,
    owner_user_id: u64,
) -> ProductionToolPort {
    let (cfg_extra, cfg_ro) = config
        .map(extract_configured_workspace_roots)
        .unwrap_or_default();
    let (extra_roots, ro_roots) = resolve_role_workspace_roots(
        role,
        workspace_dir,
        cfg_extra,
        cfg_ro,
        client,
        data_root,
        owner_user_id,
    );
    if extra_roots.is_empty() && ro_roots.is_empty() {
        tools
    } else {
        tools.with_workspace_roots(extra_roots, ro_roots)
    }
}

/// Extract a deterministic, single-line semantic summary for a project root
/// from `.tofu/memory/STATE.md`, `README.md`, `readme.md`, or `AGENTS.md`
/// (reading only the leading header block so huge files never add I/O overhead).
pub(crate) fn summarize_project_directory(dir: &Path) -> Option<String> {
    if !dir.is_dir() {
        return None;
    }
    let candidates = [
        dir.join(".tofu").join("memory").join("STATE.md"),
        dir.join("README.md"),
        dir.join("readme.md"),
        dir.join("AGENTS.md"),
    ];
    for candidate in candidates {
        let Ok(file) = std::fs::File::open(&candidate) else {
            continue;
        };
        let mut buf = String::new();
        let _ = std::io::Read::take(file, 4096).read_to_string(&mut buf);
        if let Some(summary) = extract_markdown_brief(&buf) {
            return Some(summary);
        }
    }
    None
}

fn extract_markdown_brief(text: &str) -> Option<String> {
    let mut heading: Option<String> = None;
    let mut prose: Option<String> = None;
    let mut in_frontmatter = false;
    let mut in_code_fence = false;
    for (idx, raw_line) in text.lines().enumerate() {
        let trimmed = raw_line.trim();
        if idx == 0 && trimmed == "---" {
            in_frontmatter = true;
            continue;
        }
        if in_frontmatter {
            if trimmed == "---" || trimmed == "..." {
                in_frontmatter = false;
            }
            continue;
        }
        if trimmed.starts_with("```") {
            in_code_fence = !in_code_fence;
            continue;
        }
        if in_code_fence
            || trimmed.is_empty()
            || trimmed.starts_with("<!--")
            || trimmed.starts_with("[![")
            || trimmed.starts_with("![")
            || trimmed.chars().all(|c| matches!(c, '-' | '=' | '*' | '_'))
        {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('#') {
            let clean = rest.trim_start_matches('#').trim();
            if !clean.is_empty() && heading.is_none() {
                heading = Some(clean.to_owned());
            }
            continue;
        }
        let clean = trimmed
            .trim_start_matches('>')
            .trim_start_matches('-')
            .trim_start_matches('*')
            .trim();
        if !clean.is_empty() {
            prose = Some(clean.to_owned());
            break;
        }
    }
    let combined = match (heading, prose) {
        (Some(h), Some(p)) if !p.eq_ignore_ascii_case(&h) => format!("{h} — {p}"),
        (Some(h), _) => h,
        (None, Some(p)) => p,
        (None, None) => return None,
    };
    let single_line: String = combined.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.is_empty() {
        return None;
    }
    Some(single_line.chars().take(200).collect())
}

/// List non-hidden, non-ignored top-level entries for an owner workspace root
/// (reusing `tofu_resource_fabric::workspace_directory` ignore rules and entry
/// limit) so `get_router_projects` exposes umbrella directories and sibling
/// sub-projects without blind folder-name guessing.
pub(crate) fn top_level_workspace_entries(dir: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.')
            || tofu_resource_fabric::workspace_directory::ignored_directory(&name)
        {
            continue;
        }
        let is_dir = entry.file_type().ok().is_some_and(|ft| ft.is_dir());
        if is_dir {
            dirs.push(format!("{name}/"));
        } else {
            files.push(name);
        }
    }
    dirs.sort();
    files.sort();
    dirs.extend(files);
    dirs.truncate(tofu_resource_fabric::workspace_directory::DEFAULT_DIRECTORY_ENTRIES);
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolve_role_workspace_roots_grants_owner_scoped_read_only_visibility_without_widening_writes(
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let knowledge = root.join("knowledge-restored");
        let diffusion = root.join("diffusion-restored");
        let umbrella = root.join("portfolio");
        let other_owner = root.join("other-owner-repo");
        for dir in [&knowledge, &diffusion, &umbrella, &other_owner] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let data_root = root.join("data");
        std::fs::create_dir_all(data_root.join("config")).unwrap();
        let router_home = data_root.join("router").join("7");
        std::fs::create_dir_all(&router_home).unwrap();
        std::fs::write(
            data_root.join("config").join("folders.json"),
            json!([
                {"ownerUserId": 7, "name": "knowledge", "projectPath": knowledge.to_string_lossy()},
                {"ownerUserId": 7, "name": "diffusion", "projectPath": diffusion.to_string_lossy()},
                {"ownerUserId": 7, "name": "portfolio", "projectPath": umbrella.to_string_lossy()},
                {"ownerUserId": 8, "name": "foreign", "projectPath": other_owner.to_string_lossy()},
            ])
            .to_string(),
        )
        .unwrap();

        let canon = |p: &Path| p.canonicalize().unwrap();

        for role in [
            SessionRole::ProjectCoordinatorL1,
            SessionRole::AttendedCoordinator,
        ] {
            let (extra, ro) = resolve_role_workspace_roots(
                role,
                &knowledge,
                Vec::new(),
                Vec::new(),
                None,
                Some(&data_root),
                7,
            );
            assert!(extra.is_empty(), "{role:?}: {extra:?}");
            let ro_canon: Vec<PathBuf> = ro.iter().map(|p| canon(p)).collect();
            assert!(ro_canon.contains(&canon(&diffusion)), "{ro_canon:?}");
            assert!(ro_canon.contains(&canon(&umbrella)), "{ro_canon:?}");
            assert!(!ro_canon.contains(&canon(&knowledge)), "{ro_canon:?}");
            assert!(!ro_canon.contains(&canon(&other_owner)), "{ro_canon:?}");
        }

        let (extra_l0, ro_l0) = resolve_role_workspace_roots(
            SessionRole::GlobalRouterL0,
            &router_home,
            Vec::new(),
            Vec::new(),
            None,
            Some(&data_root),
            7,
        );
        assert!(extra_l0.is_empty(), "{extra_l0:?}");
        let ro_l0_canon: Vec<PathBuf> = ro_l0.iter().map(|p| canon(p)).collect();
        assert_eq!(ro_l0_canon.len(), 3, "{ro_l0_canon:?}");
        assert!(ro_l0_canon.contains(&canon(&knowledge)));
        assert!(ro_l0_canon.contains(&canon(&diffusion)));
        assert!(ro_l0_canon.contains(&canon(&umbrella)));
        assert!(!ro_l0_canon.contains(&canon(&other_owner)));

        for role in [SessionRole::Watchdog, SessionRole::Unspecified] {
            let (extra, ro) = resolve_role_workspace_roots(
                role,
                &knowledge,
                Vec::new(),
                Vec::new(),
                None,
                Some(&data_root),
                7,
            );
            assert!(extra.is_empty() && ro.is_empty(), "{role:?}");
        }
    }

    #[test]
    fn summarize_project_directory_prefers_state_md_then_readme_and_lists_top_level_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let proj_state = tmp.path().join("proj-state");
        std::fs::create_dir_all(proj_state.join(".tofu/memory")).unwrap();
        std::fs::write(
            proj_state.join(".tofu/memory/STATE.md"),
            "---\nowner: 1\n---\n# ACL 2027 Knowledge Track\nTracking 4 retrieval papers and shared benchmarks.\n",
        )
        .unwrap();
        std::fs::write(proj_state.join("README.md"), "# Old README\nFallback.\n").unwrap();
        let summary_state = summarize_project_directory(&proj_state).expect("STATE.md summary");
        assert!(
            summary_state.contains("ACL 2027 Knowledge Track")
                && summary_state.contains("Tracking 4 retrieval papers"),
            "{summary_state}"
        );

        let proj_readme = tmp.path().join("proj-readme");
        std::fs::create_dir_all(&proj_readme).unwrap();
        std::fs::write(
            proj_readme.join("README.md"),
            "[![CI](https://example.com/badge.svg)]\n# Diffusion Lab\nFast discrete diffusion papers for ACL.\n",
        )
        .unwrap();
        let summary_readme = summarize_project_directory(&proj_readme).expect("README summary");
        assert!(
            summary_readme.contains("Diffusion Lab")
                && summary_readme.contains("Fast discrete diffusion papers"),
            "{summary_readme}"
        );

        let umbrella = tmp.path().join("umbrella");
        std::fs::create_dir_all(umbrella.join("acl2027-papers")).unwrap();
        std::fs::create_dir_all(umbrella.join(".git")).unwrap();
        std::fs::create_dir_all(umbrella.join("node_modules")).unwrap();
        std::fs::write(umbrella.join("PAPER_PORTFOLIO.md"), "# Portfolio\n").unwrap();
        let entries = top_level_workspace_entries(&umbrella);
        assert!(
            entries.contains(&"acl2027-papers/".to_owned()),
            "{entries:?}"
        );
        assert!(
            entries.contains(&"PAPER_PORTFOLIO.md".to_owned()),
            "{entries:?}"
        );
        assert!(!entries.iter().any(|e| e.starts_with('.')), "{entries:?}");
        assert!(
            !entries.iter().any(|e| e.contains("node_modules")),
            "{entries:?}"
        );
    }
}
