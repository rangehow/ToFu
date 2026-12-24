//! Prepare a local folder for isolated Git writers through a private candidate.
//! Plain folders install a new repository exclusively. Unborn repositories
//! retain their Git metadata and publish through the native recovery journal.

use super::{lane_err, lanes_git, linear_checkpoint, project_identity};
use crate::error::{ProjectError, ProjectResult};
use crate::fs_compat::{open_regular_nofollow, read_regular_nofollow_bounded};
use crate::git_landing_engine::publication::{
    managed_adoption::{self, PreparedAdoption, UnbornRepository},
    record_working_input,
};
use crate::git_lanes_engine::{
    read_managed_manifest, TempDirGuard, BULK_DIRECTORY_FILES, LARGE_FILE_BYTES,
};
use crate::managed_repo_core::{
    ambiguous_payload, anchored_pattern, hidden_candidates, managed_exclude_bytes, outermost,
    plan_content, runtime_path, safe_relative_str, validate_shared_folders, write_exclude,
};
use crate::managed_repo_core::{mr_build_manifest, mr_validate_repo_layout};
use fs2::FileExt;
#[cfg(unix)]
use rustix::fs::{linkat, renameat_with, AtFlags, RenameFlags, CWD};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;

const ARTIFACT_PREFIX: &str = ".tofu";
const GIT_CONFIGURATION: &[(&str, &str)] = &[
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
];
const STAGING_PREFIX: &str = ".tofu_git_init_";
const GUIDANCE: &str = "AGENTS.md";
const GUIDES: &[&str] = &[GUIDANCE, "CLAUDE.md", ".cursorrules", "COPILOT.md"];
const RUNTIME_PARTS: &[&str] = &[
    ".git",
    ".mypy_cache",
    ".playwright-cli",
    ".project_sessions",
    ".pytest_cache",
    ".ruff_cache",
    ".venv",
    "__pycache__",
    "node_modules",
];
const RUNTIME_ROOTS: &[&str] = &[
    ".eval-runs",
    "abtest_workdir",
    "data",
    "eval-runs",
    "evaluation_results",
    "logs",
    "output",
    "swebench_workdir",
    "uploads",
];
const PROJECT_MANIFESTS: &[&str] = &[
    "pyproject.toml",
    "setup.py",
    "package.json",
    "deno.json",
    "deno.jsonc",
    "Cargo.toml",
    "go.mod",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "build.sbt",
    "composer.json",
    "Gemfile",
    "mix.exs",
    "pubspec.yaml",
    "Package.swift",
    "CMakeLists.txt",
    "meson.build",
    "MODULE.bazel",
    "cabal.project",
    "stack.yaml",
];

#[derive(Default)]
pub struct ManagedFolderOptions {
    pub apply: bool,
    pub hash: bool,
    pub nested_projects: Option<String>,
    pub shared_folders: Vec<String>,
}

fn os_error(error: std::io::Error) -> ProjectError {
    ProjectError::os(format!("Managed project folder: {error}"))
}

struct FolderPreparationLock<'a>(&'a File);

impl<'a> FolderPreparationLock<'a> {
    fn acquire(folder: &'a File) -> ProjectResult<Self> {
        FileExt::try_lock_exclusive(folder).map_err(|error| {
            ProjectError::workspace_busy(format!("Managed folder preparation is held: {error}"))
        })?;
        Ok(Self(folder))
    }
}

impl Drop for FolderPreparationLock<'_> {
    fn drop(&mut self) {
        // A concurrent fork can hold a duplicate until exec closes it.
        let _ = FileExt::unlock(self.0);
    }
}

fn path_text(path: &Path) -> ProjectResult<&str> {
    path.to_str()
        .ok_or_else(|| lane_err("Managed project folder paths must be UTF-8"))
}

fn exists(path: &Path) -> ProjectResult<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(os_error(error)),
    }
}

fn refusal(payload: &Value) -> ProjectError {
    let field = |key: &str| payload[key].as_str().unwrap_or_default();
    ProjectError::acceptance_refused(
        field("code"),
        field("reason"),
        payload["details"].clone(),
        field("remedy"),
    )
}

fn git_environment() -> HashMap<String, String> {
    HashMap::from([
        ("GIT_AUTHOR_NAME".into(), "Tofu Integration".into()),
        ("GIT_AUTHOR_EMAIL".into(), "integration@tofu.local".into()),
        ("GIT_COMMITTER_NAME".into(), "Tofu Integration".into()),
        (
            "GIT_COMMITTER_EMAIL".into(),
            "integration@tofu.local".into(),
        ),
    ])
}

struct Candidate<'a> {
    root: &'a Path,
    directory: PathBuf,
    env: HashMap<String, String>,
    shared_object_store: Option<PathBuf>,
}

impl<'a> Candidate<'a> {
    fn initialize(root: &'a Path, staging: &Path, format: Option<&str>) -> ProjectResult<Self> {
        let directory = staging.join("git");
        let env = git_environment();
        let format = format!("--object-format={}", format.unwrap_or("sha1"));
        lanes_git(
            root,
            &[
                "init",
                "-q",
                "--bare",
                "--template=",
                "--initial-branch=main",
                &format,
                path_text(&directory)?,
            ],
            &env,
            GIT_CONFIGURATION,
            "",
            None,
            true,
        )?;
        let candidate = Self {
            root,
            directory,
            env,
            shared_object_store: None,
        };
        let config_path = candidate.directory.join("config");
        let patched = read_regular_nofollow_bounded(&config_path, MAX_FRAME_BODY_BYTES as u64)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .filter(|cfg| cfg.contains("\tbare = true\n") && !cfg.contains("[tofu]"))
            .map(|cfg| {
                let mut updated = cfg.replacen(
                    "\tbare = true\n",
                    "\tbare = false\n\tlogAllRefUpdates = true\n\tautocrlf = false\n\texcludesFile = /dev/null\n",
                    1,
                );
                if !updated.ends_with('\n') {
                    updated.push('\n');
                }
                updated.push_str("[tofu]\n\tmanagedRepository = true\n\tlinearCheckpoint = true\n");
                updated
            });
        if let Some(updated) = patched {
            crate::state_file::write_atomic(&config_path, updated.as_bytes()).map_err(os_error)?;
        } else {
            for (key, value) in [
                ("core.bare", "false"),
                ("core.logAllRefUpdates", "true"),
                ("core.autocrlf", "false"),
                ("core.excludesFile", "/dev/null"),
                ("tofu.managedRepository", "true"),
                ("tofu.linearCheckpoint", "true"),
            ] {
                candidate.git(&["config", "--local", key, value], None)?;
            }
        }
        Ok(candidate)
    }

    fn git(&self, words: &[&str], input: Option<&[u8]>) -> ProjectResult<Vec<u8>> {
        let mut args = vec![
            "--git-dir",
            path_text(&self.directory)?,
            "--work-tree",
            path_text(self.root)?,
        ];
        let mut environment = GIT_CONFIGURATION.to_vec();
        if let Some(objects) = &self.shared_object_store {
            environment.push(("GIT_OBJECT_DIRECTORY", path_text(objects)?));
            args.extend(["-c", "core.fsync=loose-object"]);
        }
        args.extend_from_slice(words);
        let result = lanes_git(self.root, &args, &self.env, &environment, "", input, true)?;
        Ok(result.stdout)
    }

    fn paths(&self, words: &[&str]) -> ProjectResult<Vec<String>> {
        let bytes = self.git(words, None)?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| lane_err("Managed project contains a path that is not UTF-8"))?;
        Ok(text.split_terminator('\0').map(str::to_owned).collect())
    }

    fn excludes(&self, shared: &[String], skipped: &[String]) -> ProjectResult<()> {
        let parts = managed_exclude_parts();
        let roots = RUNTIME_ROOTS
            .iter()
            .map(|s| (*s).into())
            .collect::<Vec<_>>();
        write_exclude(
            path_text(&self.directory)?,
            shared,
            skipped,
            ARTIFACT_PREFIX,
            ".tofu*",
            &parts,
            &roots,
        )
    }

    fn baseline(&self, versioned: &[String], guidance: Option<&Path>) -> ProjectResult<String> {
        if !versioned.is_empty() {
            let mut paths = versioned.join("\0").into_bytes();
            paths.push(0);
            self.git(
                &[
                    "--literal-pathspecs",
                    "add",
                    "--pathspec-from-file=-",
                    "--pathspec-file-nul",
                ],
                Some(&paths),
            )?;
        }
        if let Some(guidance) = guidance {
            let object = self.git(&["hash-object", "-w", "--", path_text(guidance)?], None)?;
            let object = String::from_utf8_lossy(&object);
            let index = format!("100644,{},{}", object.trim(), GUIDANCE);
            self.git(&["update-index", "--add", "--cacheinfo", &index], None)?;
        }
        let tree = self.git(&["write-tree"], None)?;
        let tree = String::from_utf8_lossy(&tree);
        let commit = self.git(
            &[
                "commit-tree",
                tree.trim(),
                "-m",
                "Tofu baseline: project folder snapshot for isolated workers",
            ],
            None,
        )?;
        let commit = String::from_utf8_lossy(&commit).trim().to_owned();
        self.git(&["update-ref", "refs/heads/main", &commit], None)?;
        Ok(commit)
    }
}

struct Content {
    shared: Vec<String>,
    skipped: Vec<String>,
    versioned: Vec<String>,
    bytes: u64,
}

fn credential_path(path: &str) -> bool {
    path.split('/')
        .any(|part| part == ".env" || part.starts_with(".env."))
}

fn managed_exclude_parts() -> Vec<String> {
    RUNTIME_PARTS
        .iter()
        .chain([&".env", &".env.*"])
        .map(|part| (*part).into())
        .collect()
}

fn recorded_paths_or_empty(manifest: &Value, field: &str) -> Vec<String> {
    manifest
        .get(field)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.as_str().map(str::to_owned))
        .collect()
}

fn recorded_paths(manifest: &Value, field: &str) -> ProjectResult<Vec<String>> {
    let items = manifest
        .get(field)
        .and_then(Value::as_array)
        .ok_or_else(|| {
            lane_err(format!(
                "Managed folder manifest missing array field `{field}`"
            ))
        })?;
    items
        .iter()
        .map(|entry| {
            entry.as_str().map(str::to_owned).ok_or_else(|| {
                lane_err(format!(
                    "Managed folder manifest field `{field}` contains non-string entry"
                ))
            })
        })
        .collect()
}

pub(crate) fn refresh_managed_exclude(current: &[u8], manifest: &Value) -> Vec<u8> {
    managed_exclude_bytes(
        current,
        &recorded_paths_or_empty(manifest, "shared"),
        &recorded_paths_or_empty(manifest, "skipped"),
        ARTIFACT_PREFIX,
        ".tofu*",
        &managed_exclude_parts(),
        &RUNTIME_ROOTS
            .iter()
            .map(|path| (*path).into())
            .collect::<Vec<_>>(),
    )
}

/// Classify untracked content against the captured HEAD index. Explicit adds
/// keep Git's own ignore rules in force and never stage a directory by name.
pub(in crate::git_lanes_engine) fn stage_managed_input(
    root: &Path,
    env: &HashMap<String, String>,
    index_env: &[(&str, &str)],
    manifest: &mut Value,
) -> ProjectResult<()> {
    let git = |args: &[&str], input: Option<&[u8]>| {
        lanes_git(root, args, env, index_env, "", input, true)
    };
    let paths = |args: &[&str]| -> ProjectResult<Vec<String>> {
        let result = git(args, None)?;
        Ok(std::str::from_utf8(&result.stdout)
            .map_err(|_| lane_err("Managed project contains a path that is not UTF-8"))?
            .split_terminator('\0')
            .map(str::to_owned)
            .collect())
    };
    let parts = RUNTIME_PARTS.iter().map(|path| (*path).into()).collect();
    let roots = RUNTIME_ROOTS.iter().map(|path| (*path).into()).collect();
    let mut shared = recorded_paths(manifest, "shared")?;
    let mut skipped = recorded_paths(manifest, "skipped")?;
    let old: HashSet<&str> = shared.iter().chain(&skipped).map(String::as_str).collect();
    let already_excluded = |entry: &str| {
        Path::new(entry)
            .ancestors()
            .filter_map(Path::to_str)
            .any(|parent| old.contains(parent))
    };
    let mut untracked = paths(&["ls-files", "--others", "--exclude-standard", "-z"])?;
    untracked.retain(|path| {
        let entry = path.trim_end_matches('/');
        safe_relative_str(entry)
            && !credential_path(entry)
            && !runtime_path(entry, ARTIFACT_PREFIX, &parts, &roots)
            && !already_excluded(entry)
    });
    let tracked = paths(&["ls-files", "-z"])?;
    let plan = plan_content(
        path_text(root)?,
        &untracked,
        &tracked,
        manifest["policy"]["largeFileBytes"]
            .as_u64()
            .unwrap_or(LARGE_FILE_BYTES),
        manifest["policy"]["bulkDirectoryFiles"]
            .as_u64()
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(BULK_DIRECTORY_FILES),
        manifest["nestedProjects"].as_str(),
        &PROJECT_MANIFESTS
            .iter()
            .map(|path| (*path).into())
            .collect(),
    );
    shared.extend(
        plan["shared"]
            .as_object()
            .ok_or_else(|| lane_err("Managed content selection missing shared map"))?
            .keys()
            .cloned(),
    );
    skipped.extend(recorded_paths(&plan, "skipped")?);
    let known = shared.iter().chain(&skipped).cloned().collect();
    let occupied: HashSet<&Path> = tracked
        .iter()
        .flat_map(|path| Path::new(path).ancestors())
        .collect();
    let ignored = paths(&[
        "ls-files",
        "--others",
        "--ignored",
        "--exclude-standard",
        "--directory",
        "-z",
    ])?;
    shared.extend(
        hidden_candidates(&ignored, &known, ARTIFACT_PREFIX, &parts, &roots)
            .into_iter()
            .filter(|path| !credential_path(path) && !occupied.contains(Path::new(path))),
    );
    let shared = outermost(&shared);
    skipped.sort_unstable();
    skipped.dedup();
    let versioned = recorded_paths(&plan, "versioned")?;
    let references = shared.iter().map(String::as_str).collect::<HashSet<_>>();
    if versioned.iter().any(|path| {
        Path::new(path)
            .ancestors()
            .filter_map(Path::to_str)
            .any(|parent| references.contains(parent))
    }) {
        return Err(ProjectError::workspace_busy(
            "Managed ignore rules changed during discovery",
        ));
    }
    git(&["add", "-u"], None)?;
    if !versioned.is_empty() {
        let mut selected = versioned.join("\0").into_bytes();
        selected.push(0);
        git(
            &[
                "--literal-pathspecs",
                "add",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ],
            Some(&selected),
        )?;
        let added = paths(&[
            "diff",
            "--cached",
            "--diff-filter=A",
            "--raw",
            "--no-renames",
            "-z",
        ])?;
        let allowed: HashSet<&str> = versioned.iter().map(String::as_str).collect();
        let mut entries = added.chunks_exact(2);
        if entries.any(|entry| {
            !allowed.contains(entry[1].as_str())
                || !matches!(
                    entry[0].split_ascii_whitespace().nth(1),
                    Some("100644" | "100755" | "120000")
                )
        }) || !entries.remainder().is_empty()
        {
            return Err(ProjectError::workspace_busy(
                "A managed source changed during staging",
            ));
        }
    }
    manifest["shared"] = json!(shared);
    manifest["skipped"] = json!(skipped);
    Ok(())
}

fn content_plan(
    candidate: &Candidate<'_>,
    nested: Option<&str>,
    named: &[String],
    existing: Option<&UnbornRepository>,
) -> ProjectResult<Content> {
    candidate.excludes(named, &[])?;
    let mut paths = candidate.paths(&["ls-files", "--others", "--exclude-standard", "-z"])?;
    paths.retain(|path| !credential_path(path));
    if let Some(existing) = existing {
        paths.retain(|path| existing.allowed_paths().contains(path));
    }
    let manifests: HashSet<String> = PROJECT_MANIFESTS
        .iter()
        .map(|item| (*item).to_owned())
        .collect();
    let declared = paths.iter().any(|path| manifests.contains(path));
    if !declared && nested.is_none() {
        let projects = outermost(
            &paths
                .iter()
                .filter_map(|path| {
                    let (directory, name) = path.rsplit_once('/')?;
                    manifests.contains(name).then(|| directory.to_owned())
                })
                .collect::<Vec<_>>(),
        );
        if !projects.is_empty() {
            return Err(refusal(&ambiguous_payload(
                path_text(candidate.root)?,
                &projects,
            )));
        }
    }
    let plan = plan_content(
        path_text(candidate.root)?,
        &paths,
        &[],
        LARGE_FILE_BYTES,
        BULK_DIRECTORY_FILES,
        nested,
        &manifests,
    );
    let mut shared = named.to_vec();
    shared.extend(
        plan["shared"]
            .as_object()
            .ok_or_else(|| lane_err("Managed content plan missing shared map"))?
            .keys()
            .cloned(),
    );
    let skipped: Vec<String> =
        serde_json::from_value(plan["skipped"].clone()).map_err(|error| {
            lane_err(format!(
                "Managed content plan invalid skipped list: {error}"
            ))
        })?;
    let known: HashSet<String> = shared.iter().chain(&skipped).cloned().collect();
    let mut ignored = candidate.paths(&[
        "ls-files",
        "--others",
        "--ignored",
        "--exclude-standard",
        "--directory",
        "-z",
    ])?;
    if let Some(existing) = existing {
        ignored.extend_from_slice(existing.ignored_paths());
    }
    shared.extend(
        hidden_candidates(
            &ignored,
            &known,
            ARTIFACT_PREFIX,
            &RUNTIME_PARTS.iter().map(|s| (*s).into()).collect(),
            &RUNTIME_ROOTS.iter().map(|s| (*s).into()).collect(),
        )
        .into_iter()
        .filter(|path| !credential_path(path)),
    );
    let shared = outermost(&shared);
    let versioned: Vec<String> =
        serde_json::from_value(plan["versioned"].clone()).map_err(|error| {
            lane_err(format!(
                "Managed content plan invalid versioned list: {error}"
            ))
        })?;
    if versioned.iter().any(|path| {
        !safe_relative_str(path)
            || credential_path(path)
            || shared
                .iter()
                .any(|directory| path == directory || Path::new(path).starts_with(directory))
    }) {
        return Err(lane_err(
            "Managed project file selection changed while it was being prepared",
        ));
    }
    candidate.excludes(&shared, &skipped)?;
    Ok(Content {
        shared,
        skipped,
        versioned,
        bytes: plan["versioned_bytes"].as_u64().unwrap_or(0),
    })
}

fn generated_guidance(root: &Path, staging: &Path) -> ProjectResult<Option<PathBuf>> {
    for guide in GUIDES {
        if exists(&root.join(guide))? {
            return Ok(None);
        }
    }
    let guide = staging.join(GUIDANCE);
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .open(&guide)
        .map_err(os_error)?;
    file.write_all(b"# Project instructions\n\nTofu uses isolated Git checkouts for assigned work. Follow the project's existing conventions. Read shared reference files in place and place changes in the assigned checkout.\n")
        .map_err(os_error)?;
    file.sync_all().map_err(os_error)?;
    Ok(Some(guide))
}

fn sync_repository(directory: &Path) -> ProjectResult<()> {
    for item in fs::read_dir(directory).map_err(os_error)? {
        let item = item.map_err(os_error)?;
        if item.file_type().map_err(os_error)?.is_dir() {
            sync_repository(&item.path())?;
        } else {
            File::open(item.path())
                .and_then(|file| file.sync_all())
                .map_err(os_error)?;
        }
    }
    File::open(directory)
        .and_then(|file| file.sync_all())
        .map_err(os_error)
}

fn validate_root_identity(root: &Path, root_handle: &File) -> ProjectResult<()> {
    #[cfg(unix)]
    {
        let identity = root_handle.metadata().map_err(os_error)?;
        let current = root.symlink_metadata().map_err(os_error)?;
        if (identity.dev(), identity.ino()) != (current.dev(), current.ino()) {
            return Err(ProjectError::workspace_busy(
                "Managed project folder moved during preparation",
            ));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = root_handle;
        let current = root.symlink_metadata().map_err(os_error)?;
        if !current.is_dir() || fs::canonicalize(root).map_err(os_error)? != root {
            return Err(ProjectError::workspace_busy(
                "Managed project folder moved during preparation",
            ));
        }
        Ok(())
    }
}

fn install(
    root: &Path,
    root_handle: &File,
    candidate: &Path,
    guide: Option<&Path>,
) -> ProjectResult<()> {
    validate_root_identity(root, root_handle)?;
    #[cfg(unix)]
    {
        let relative = candidate
            .strip_prefix(root)
            .map_err(|_| lane_err("Managed repository candidate is outside the project folder"))?;
        if let Some(guide) = guide {
            linkat(CWD, guide, root_handle, GUIDANCE, AtFlags::empty())
                .map_err(|error| os_error(error.into()))?;
        }
        if let Err(error) = renameat_with(
            root_handle,
            relative,
            root_handle,
            ".git",
            RenameFlags::NOREPLACE,
        ) {
            if let Some(guide) = guide {
                let placed = root.join(GUIDANCE);
                if let (Ok(original), Ok(current)) =
                    (guide.symlink_metadata(), placed.symlink_metadata())
                {
                    if (original.dev(), original.ino()) == (current.dev(), current.ino()) {
                        let _ = fs::remove_file(placed);
                    }
                }
            }
            return Err(os_error(error.into()));
        }
        root_handle.sync_all().map_err(os_error)
    }
    #[cfg(not(unix))]
    {
        let _relative = candidate
            .strip_prefix(root)
            .map_err(|_| lane_err("Managed repository candidate is outside the project folder"))?;
        let git_target = root.join(".git");
        if exists(&git_target)? {
            return Err(os_error(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "Git directory already exists",
            )));
        }
        if let Some(guide) = guide {
            fs::hard_link(guide, root.join(GUIDANCE)).map_err(os_error)?;
        }
        if let Err(error) = fs::rename(candidate, &git_target) {
            if let Some(guide) = guide {
                let placed = root.join(GUIDANCE);
                if let (Ok(original), Ok(current)) = (
                    read_regular_nofollow_bounded(guide, MAX_FRAME_BODY_BYTES as u64),
                    read_regular_nofollow_bounded(&placed, MAX_FRAME_BODY_BYTES as u64),
                ) {
                    if original == current {
                        let _ = fs::remove_file(placed);
                    }
                }
            }
            return Err(os_error(error));
        }
        Ok(())
    }
}

fn existing_repository(
    root: &Path,
    options: &ManagedFolderOptions,
) -> ProjectResult<Option<Value>> {
    let mut marker = false;
    for parent in root.ancestors() {
        if exists(&parent.join(".git"))? {
            marker = true;
            break;
        }
    }
    if !marker {
        return Ok(None);
    }
    let (top, common) = project_identity(root)?;
    let report = mr_validate_repo_layout(
        path_text(root)?,
        path_text(&top)?,
        path_text(&common)?,
        false,
    );
    if report["ok"] != true {
        return Err(refusal(&report));
    }
    let env = git_environment();
    let git = |args: &[&str]| lanes_git(root, args, &env, GIT_CONFIGURATION, "", None, false);
    let commit = git(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])?;
    if commit.code != 0 {
        let staged = git(&["ls-files", "-z"])?;
        let report = mr_validate_repo_layout(
            path_text(root)?,
            path_text(&top)?,
            path_text(&common)?,
            !staged.stdout.is_empty(),
        );
        if report["ok"] != true {
            return Err(refusal(&report));
        }
        return Ok(None);
    }
    let baseline = commit.stdout_str().trim().to_owned();
    let managed = git(&[
        "config",
        "--local",
        "--no-includes",
        "--bool",
        "--get",
        "tofu.managedRepository",
    ])?;
    if managed.stdout_str().trim() != "true" {
        return Ok(Some(
            json!({"state":"user_repository","root":root,"baseline":baseline}),
        ));
    }
    let manifest = read_managed_manifest(&common)
        .ok_or_else(|| lane_err("Managed project repository has an invalid content manifest"))?;
    if options
        .nested_projects
        .as_deref()
        .is_some_and(|decision| manifest["nestedProjects"] != decision)
        || (!options.shared_folders.is_empty()
            && manifest["sharedFolders"] != json!(options.shared_folders))
    {
        return Err(lane_err("The project already has a recorded folder policy"));
    }
    Ok(Some(json!({
        "state":"unchanged","root":root,"baseline":baseline,"shared":manifest["shared"],
        "skipped":manifest["skipped"],
    })))
}

/// Preview or prepare the exact project root for a writer. Applying a recorded
/// managed policy captures current versioned inputs before the writer binds.
pub fn prepare_managed_folder(
    root: &Path,
    options: &ManagedFolderOptions,
    before_apply: impl FnOnce() -> ProjectResult<()>,
) -> ProjectResult<Value> {
    if options.apply && options.hash {
        return Err(ProjectError::value("--hash is a preview option"));
    }
    let nested = options.nested_projects.as_deref();
    if !matches!(nested, None | Some("shared" | "versioned")) {
        return Err(ProjectError::value(
            "Nested-project decision must be shared or versioned",
        ));
    }
    let root = fs::canonicalize(root).map_err(os_error)?;
    if !root.is_dir() {
        return Err(ProjectError::value(
            "The managed project root must be a directory",
        ));
    }
    if !options.apply {
        if managed_adoption::pending(&root) {
            return Ok(json!({"state":"adoption_pending","root":root}));
        }
        if let Some(report) = existing_repository(&root, options)? {
            return Ok(report);
        }
    }
    let root_handle = File::open(&root).map_err(os_error)?;
    let env = git_environment();
    let _apply_lock = if options.apply {
        match FolderPreparationLock::acquire(&root_handle) {
            Ok(lock) => Some(lock),
            Err(busy) => {
                if !managed_adoption::pending(&root) {
                    if let Some(report) = existing_repository(&root, options)? {
                        if report["state"] != "unchanged" {
                            return Ok(report);
                        }
                    }
                }
                return Err(busy);
            }
        }
    } else {
        None
    };
    if options.apply {
        if managed_adoption::pending(&root) {
            let commit = managed_adoption::recover(&root, &env, || {
                validate_root_identity(&root, &root_handle)?;
                before_apply()
            })?
            .ok_or_else(|| lane_err("Managed adoption disappeared during recovery"))?;
            let mut report = existing_repository(&root, options)?
                .ok_or_else(|| lane_err("Recovered managed repository is unavailable"))?;
            if report["baseline"] != commit {
                return Err(lane_err("Recovered managed repository revision changed"));
            }
            report["state"] = json!("adopted");
            return Ok(report);
        }
        if let Some(mut report) = existing_repository(&root, options)? {
            if report["state"] == "unchanged" && linear_checkpoint(&root, &env)? {
                let baseline = record_working_input(&root, &env, || {
                    validate_root_identity(&root, &root_handle)?;
                    before_apply()
                })?;
                let refreshed = existing_repository(&root, options)?
                    .ok_or_else(|| lane_err("Refreshed managed repository is unavailable"))?;
                if refreshed["baseline"] != baseline {
                    return Err(ProjectError::workspace_busy(
                        "Managed revision changed after input capture",
                    ));
                }
                if report != refreshed {
                    report = refreshed;
                    report["state"] = json!("refreshed");
                }
            }
            return Ok(report);
        }
    }
    let unborn = exists(&root.join(".git"))?
        .then(|| UnbornRepository::open(&root, &env))
        .transpose()?;
    let shared_folders = validate_shared_folders(path_text(&root)?, &options.shared_folders)?;
    if shared_folders["ok"] != true {
        return Err(refusal(&shared_folders));
    }
    let shared_folders: Vec<String> = serde_json::from_value(shared_folders["folders"].clone())
        .map_err(|error| lane_err(format!("Invalid managed shared folders: {error}")))?;
    for folder in &shared_folders {
        let path = root.join(folder);
        if fs::canonicalize(&path).map_err(os_error)? != path {
            return Err(ProjectError::value(
                "A shared folder must be a real directory inside the project",
            ));
        }
    }
    let runtime_parts = RUNTIME_PARTS.iter().map(|entry| (*entry).into()).collect();
    let runtime_roots = RUNTIME_ROOTS.iter().map(|entry| (*entry).into()).collect();
    if shared_folders.iter().any(|path| {
        credential_path(path)
            || runtime_path(path, ARTIFACT_PREFIX, &runtime_parts, &runtime_roots)
            || anchored_pattern(path).is_none()
    }) {
        return Err(ProjectError::value(
            "Shared folders must exclude managed runtime and credential paths",
        ));
    }
    let temp = if options.apply {
        TempDirGuard::new_in(&root, STAGING_PREFIX)?
    } else {
        TempDirGuard::new("tofu-folder-preview-")?
    };
    let mut candidate = Candidate::initialize(
        &root,
        temp.path(),
        unborn.as_ref().map(UnbornRepository::object_format),
    )?;
    if let Some(repository) = &unborn {
        for (key, value) in repository.checkout_config() {
            candidate.git(&["config", "--local", key, value], None)?;
        }
        if let Some(exclude) = repository.exclude() {
            let info = candidate.directory.join("info");
            fs::create_dir_all(&info).map_err(os_error)?;
            crate::state_file::write_atomic(&info.join("exclude"), exclude).map_err(os_error)?;
        }
        if options.apply {
            candidate.shared_object_store = Some(root.join(".git/objects"));
        }
    }
    let content = content_plan(&candidate, nested, &shared_folders, unborn.as_ref())?;
    let guide = generated_guidance(&root, temp.path())?;
    let baseline = if options.apply || options.hash {
        Some(candidate.baseline(&content.versioned, guide.as_deref())?)
    } else {
        None
    };
    if options.apply {
        let baseline_commit = baseline
            .as_deref()
            .ok_or_else(|| lane_err("Managed folder apply missing baseline commit"))?;
        let manifest = mr_build_manifest(
            &content.shared,
            &content.skipped,
            baseline_commit,
            LARGE_FILE_BYTES as i64,
            BULK_DIRECTORY_FILES as i64,
            nested,
            &shared_folders,
        );
        let bytes =
            serde_json::to_vec_pretty(&manifest).map_err(|error| lane_err(error.to_string()))?;
        // The candidate directory is published by a single directory rename, but
        // the manifest itself is still written crash-consistently: an
        // interrupted staging write must never leave a readable partial manifest.
        crate::state_file::write_atomic(&candidate.directory.join("tofu-managed.json"), &bytes)
            .map_err(os_error)?;
        sync_repository(&candidate.directory)?;
        if let Some(repository) = unborn.as_ref() {
            prepare_adoption_config(&candidate, repository)?;
        }
        if let Some(repository) = unborn {
            let preserved_config = candidate.directory.join("tofu-adoption-config");
            let mut index_file =
                open_regular_nofollow(&candidate.directory.join("index")).map_err(os_error)?;
            let mut index = Vec::new();
            index_file.read_to_end(&mut index).map_err(os_error)?;
            let config =
                read_regular_nofollow_bounded(&preserved_config, MAX_FRAME_BODY_BYTES as u64)
                    .map_err(os_error)?;
            let exclude = read_regular_nofollow_bounded(
                &candidate.directory.join("info/exclude"),
                MAX_FRAME_BODY_BYTES as u64,
            )
            .map_err(os_error)?;
            let guide_bytes = guide
                .as_ref()
                .map(|path| read_regular_nofollow_bounded(path, MAX_FRAME_BODY_BYTES as u64))
                .transpose()
                .map_err(os_error)?;
            repository.publish(
                PreparedAdoption {
                    commit: baseline_commit,
                    index: &index,
                    config: &config,
                    exclude: &exclude,
                    manifest: &bytes,
                    guide: guide_bytes.as_deref(),
                },
                &env,
                || {
                    validate_root_identity(&root, &root_handle)?;
                    before_apply()
                },
            )?;
            return Ok(json!({
                "state":"adopted","root":root,"baseline":baseline,"shared":content.shared,
                "skipped":content.skipped,"versioned":content.versioned,"versionedBytes":content.bytes,
                "guidance":guide.map(|_| GUIDANCE),
            }));
        }
        before_apply()?;
        install(&root, &root_handle, &candidate.directory, guide.as_deref())?;
    }
    Ok(json!({
        "state":if options.apply {"created"} else {"preview"},
        "root":root,"baseline":baseline,"shared":content.shared,"skipped":content.skipped,
        "versioned":content.versioned,"versionedBytes":content.bytes,
        "guidance":guide.map(|_| GUIDANCE),
    }))
}

fn prepare_adoption_config(
    candidate: &Candidate<'_>,
    repository: &UnbornRepository,
) -> ProjectResult<()> {
    let file = candidate.directory.join("tofu-adoption-config");
    crate::state_file::write_atomic(&file, repository.config()).map_err(os_error)?;
    let path = path_text(&file)?;
    for key in ["tofu.managedRepository", "tofu.linearCheckpoint"] {
        candidate.git(
            &["config", "--file", path, "--replace-all", key, "true"],
            None,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preparation_releases_lock_while_a_duplicate_descriptor_is_open() {
        let temp = TempDirGuard::new("tofu-folder-lock-").unwrap();
        let root = File::open(temp.path()).unwrap();
        let unrelated_duplicate = root.try_clone().unwrap();
        let competing_open = File::open(temp.path()).unwrap();
        {
            let _guard = FolderPreparationLock::acquire(&root).unwrap();
            assert!(matches!(
                FolderPreparationLock::acquire(&competing_open),
                Err(ProjectError::WorkspaceBusy(_))
            ));
        }
        drop(root);
        let _another_preparation = FolderPreparationLock::acquire(&competing_open).unwrap();
        assert!(unrelated_duplicate.metadata().unwrap().is_dir());
    }
}
