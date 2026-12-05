//! Adopt an empty Git repository through the native publication journal.

use super::*;
use rustix::fs::{open, Mode, OFlags};
use std::io::Read;

const ADOPTION: &str = "tofu-managed-adoption-pending.json";
const GUIDANCE: &str = "AGENTS.md";
const CHECKOUT_CONFIG: &[&str] = &["core.autocrlf", "core.eol", "core.safecrlf"];

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AdminFile {
    Config,
    Exclude,
    Manifest,
}

impl AdminFile {
    fn path(self, index: &Path) -> ProjectResult<PathBuf> {
        let directory = index
            .parent()
            .ok_or_else(|| landing_err("Git index has no directory"))?;
        let info = directory.join("info");
        if !fs::symlink_metadata(directory)?.is_dir() {
            return Err(landing_err("Git administrative directory is redirected"));
        }
        if self == Self::Exclude {
            match fs::symlink_metadata(&info) {
                Ok(metadata) if !metadata.is_dir() => {
                    return Err(landing_err("Git excludes directory is redirected"));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(match self {
            Self::Config => directory.join("config"),
            Self::Exclude => info.join("exclude"),
            Self::Manifest => directory.join("tofu-managed.json"),
        })
    }

    fn read(self, index: &Path) -> ProjectResult<Option<(Vec<u8>, u32)>> {
        let path = self.path(index)?;
        let mut input = match open(
            &path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => File::from(fd),
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(error) => return Err(std::io::Error::from(error).into()),
        };
        let metadata = input.metadata()?;
        if !metadata.is_file() {
            return Err(landing_err(
                "Git administrative path is not an ordinary file",
            ));
        }
        let mut bytes = Vec::new();
        input.read_to_end(&mut bytes)?;
        Ok(Some((bytes, metadata.permissions().mode())))
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct AdminWrite {
    file: AdminFile,
    before: Option<String>,
    after: String,
    prepared: String,
}

impl AdminWrite {
    fn new(file: AdminFile, original: Option<&[u8]>, prepared: &[u8]) -> Self {
        Self {
            file,
            before: original.map(hash),
            after: hash(prepared),
            prepared: encode_b64(prepared),
        }
    }
}

pub(super) struct PreparedAdmin {
    file: AdminFile,
    path: PathBuf,
    contents: Vec<u8>,
    mode: u32,
    before: Option<String>,
}

pub(super) fn prepare_admin(
    index: &Path,
    writes: &[AdminWrite],
) -> ProjectResult<(Option<OwnedGitLock>, Vec<PreparedAdmin>)> {
    if writes.is_empty() {
        return Ok((None, Vec::new()));
    }
    let kinds = writes
        .iter()
        .map(|write| write.file)
        .collect::<BTreeSet<_>>();
    if writes.len() != 3 || kinds.len() != 3 {
        return Err(landing_err(
            "Managed adoption has invalid administrative writes",
        ));
    }
    let lock = OwnedGitLock::acquire(&AdminFile::Config.path(index)?, "config")?;
    let mut prepared = Vec::new();
    for write in writes {
        let current = write.file.read(index)?;
        let current_hash = current.as_ref().map(|(bytes, _)| hash(bytes));
        if current_hash.as_deref() == Some(&write.after) {
            continue;
        }
        if current_hash != write.before {
            return Err(ProjectError::workspace_busy(
                "Git administration changed during managed adoption",
            ));
        }
        let bytes = decode_b64(&write.prepared)?;
        if hash(&bytes) != write.after {
            return Err(landing_err("Managed adoption metadata checksum changed"));
        }
        prepared.push(PreparedAdmin {
            file: write.file,
            path: write.file.path(index)?,
            contents: bytes,
            mode: current.map(|(_, mode)| mode).unwrap_or(0o600),
            before: write.before.clone(),
        });
    }
    Ok((Some(lock), prepared))
}

pub(super) fn install_admin(index: &Path, prepared: Vec<PreparedAdmin>) -> ProjectResult<()> {
    for add in prepared {
        let current = add.file.read(index)?.map(|(bytes, _)| hash(&bytes));
        if current != add.before {
            return Err(ProjectError::workspace_busy(
                "Git administration changed during managed adoption",
            ));
        }
        let parent = add.path.parent().expect("admin path parent");
        if !parent.exists() {
            fs::create_dir(parent)?;
            sync(parent.parent().expect("Git info directory parent"))?;
        }
        write_atomic(&add.path, &add.contents, add.mode)?;
    }
    Ok(())
}

pub(super) fn install_guidance(root: &Path, step: &Value) -> ProjectResult<()> {
    if step["path"] != GUIDANCE
        || step["action"] != "write"
        || step["new"]["mode"] != "100644"
        || step["current"]["kind"] != "missing"
    {
        return Err(landing_err("Invalid create-only project guidance"));
    }
    let sequence = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = root.join(format!(".tofu-guidance-{}-{sequence}", std::process::id()));
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&path)?;
    let temporary = PreparedLandingIndex(path);
    output.write_all(&decode_b64(string(step, "data_b64")?)?)?;
    output.sync_all()?;
    fs::hard_link(&temporary.0, root.join(GUIDANCE))?;
    Ok(())
}

pub(crate) struct UnbornRepository {
    top: String,
    index: PathBuf,
    branch: String,
    index_bytes: Vec<u8>,
    config: Vec<u8>,
    exclude: Option<Vec<u8>>,
    object_format: String,
    allowed_paths: HashSet<String>,
    ignored_paths: Vec<String>,
    checkout_config: Vec<(&'static str, String)>,
}

impl UnbornRepository {
    pub(crate) fn open(root: &Path, env: &HashMap<String, String>) -> ProjectResult<Self> {
        let (top, index) = checkout(root, env)?;
        if root != Path::new(&top) || index != root.join(".git/index") {
            return Err(landing_err(
                "Managed adoption requires the primary local Git checkout",
            ));
        }
        let branch = unborn_branch(root, env)?;
        let format = cl_git(
            root,
            &["rev-parse", "--show-object-format"],
            env,
            &[],
            None,
            true,
        )?
        .stdout_str()
        .trim()
        .to_owned();
        if !matches!(format.as_str(), "sha1" | "sha256")
            || !fs::symlink_metadata(root.join(".git/objects"))?.is_dir()
        {
            return Err(landing_err(
                "Managed adoption requires a local Git object store",
            ));
        }
        let (config, _) = AdminFile::Config
            .read(&index)?
            .ok_or_else(|| landing_err("The unborn repository has no local Git configuration"))?;
        let exclude = AdminFile::Exclude.read(&index)?.map(|(bytes, _)| bytes);
        if AdminFile::Manifest.read(&index)?.is_some() {
            return Err(landing_err(
                "An unborn repository already has a managed manifest",
            ));
        }
        let index_bytes = read_index(&index, true)?;
        let list = |args: &[&str]| -> ProjectResult<Vec<String>> {
            let listed = cl_git(root, args, env, &[], None, true)?;
            Ok(std::str::from_utf8(&listed.stdout)
                .map_err(|_| {
                    landing_err("The unborn repository contains a path that is not UTF-8")
                })?
                .split_terminator('\0')
                .map(str::to_owned)
                .collect())
        };
        let allowed_paths = list(&["ls-files", "--others", "--exclude-standard", "-z"])?
            .into_iter()
            .collect();
        let ignored_paths = list(&[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "-z",
        ])?;
        let mut checkout_config = Vec::new();
        for key in CHECKOUT_CONFIG {
            let value = cl_git(
                root,
                &["config", "--null", "--get", key],
                env,
                &[],
                None,
                false,
            )?;
            match value.code {
                0 => {
                    let value = std::str::from_utf8(&value.stdout)
                        .map_err(|_| landing_err("Git checkout configuration is not UTF-8"))?;
                    checkout_config.push((*key, value.trim_end_matches('\0').to_owned()));
                }
                1 => (),
                _ => return Err(landing_err("Unable to read Git checkout configuration")),
            }
        }
        Ok(Self {
            top,
            index,
            branch,
            index_bytes,
            config,
            exclude,
            object_format: format,
            allowed_paths,
            ignored_paths,
            checkout_config,
        })
    }

    pub(crate) fn object_format(&self) -> &str {
        &self.object_format
    }

    pub(crate) fn config(&self) -> &[u8] {
        &self.config
    }

    pub(crate) fn exclude(&self) -> Option<&[u8]> {
        self.exclude.as_deref()
    }

    pub(crate) fn allowed_paths(&self) -> &HashSet<String> {
        &self.allowed_paths
    }

    pub(crate) fn ignored_paths(&self) -> &[String] {
        &self.ignored_paths
    }

    pub(crate) fn checkout_config(&self) -> &[(&'static str, String)] {
        &self.checkout_config
    }

    pub(crate) fn publish(
        self,
        candidate: PreparedAdoption<'_>,
        env: &HashMap<String, String>,
        before_apply: impl FnOnce() -> ProjectResult<()>,
    ) -> ProjectResult<()> {
        let root = Path::new(&self.top);
        let _lease = IndexLock::acquire(&self.index)?;
        let journal = journal_path(&self.index);
        if pending_path(&self.index).exists()
            || pending(root)
            || unborn_branch(root, env)? != self.branch
            || read_index(&self.index, true)? != self.index_bytes
        {
            return Err(ProjectError::workspace_busy(
                "Unborn Git state changed during preparation",
            ));
        }
        if cl_rev(root, candidate.commit, env)? != candidate.commit {
            return Err(landing_err(
                "Managed candidate commit was not imported into the repository",
            ));
        }
        let mut steps = Vec::new();
        if let Some(guide) = candidate.guide {
            let current = cl_read_current(&self.top, GUIDANCE, true)?;
            if current["kind"] != "missing" {
                return Err(ProjectError::workspace_busy(
                    "Project guidance appeared during preparation",
                ));
            }
            steps.push(json!({
                "path":GUIDANCE,"action":"write","current":current,"create_only":true,
                "new":{"mode":"100644"},"executable":false,"data_b64":encode_b64(guide),
            }));
        }
        let record = PendingLanding {
            branch_ref: self.branch,
            head: String::new(),
            commit: candidate.commit.into(),
            source: candidate.commit.into(),
            index_before: hash(&self.index_bytes),
            index_after: hash(candidate.index),
            prepared_index: encode_b64(candidate.index),
            steps,
            input_snapshot: true,
            managed_admin: vec![
                AdminWrite::new(AdminFile::Config, Some(&self.config), candidate.config),
                AdminWrite::new(
                    AdminFile::Exclude,
                    self.exclude.as_deref(),
                    candidate.exclude,
                ),
                AdminWrite::new(AdminFile::Manifest, None, candidate.manifest),
            ],
            delivery_ref: None,
            delivery_mode: DeliveryMode::WorkingTree,
        };
        // Validate before writing the recovery intent. The finish path rechecks
        // the locked preimages, including when a previous attempt was interrupted.
        drop(prepare_admin(&self.index, &record.managed_admin)?);
        before_apply()?;
        write_atomic(
            &journal,
            &serde_json::to_vec(&record).map_err(|error| landing_err(error.to_string()))?,
            0o600,
        )?;
        complete(&self.top, &self.index, &journal, &record, env)?;
        Ok(())
    }
}

pub(crate) struct PreparedAdoption<'a> {
    pub(crate) commit: &'a str,
    pub(crate) index: &'a [u8],
    pub(crate) config: &'a [u8],
    pub(crate) exclude: &'a [u8],
    pub(crate) manifest: &'a [u8],
    pub(crate) guide: Option<&'a [u8]>,
}

fn unborn_branch(root: &Path, env: &HashMap<String, String>) -> ProjectResult<String> {
    let branch = cl_git(root, &["symbolic-ref", "-q", "HEAD"], env, &[], None, true)?
        .stdout_str()
        .trim()
        .to_owned();
    if !branch.starts_with("refs/heads/")
        || !cl_rev(root, &branch, env)?.is_empty()
        || !cl_operations_in_progress(root, env)?.is_empty()
        || !cl_git(root, &["for-each-ref", "--count=1"], env, &[], None, true)?
            .stdout
            .is_empty()
        || !cl_git(root, &["ls-files", "-z"], env, &[], None, true)?
            .stdout
            .is_empty()
    {
        return Err(ProjectError::workspace_busy(
            "Managed adoption requires an unborn branch and an empty index",
        ));
    }
    Ok(branch)
}

pub(crate) fn pending(root: &Path) -> bool {
    root.join(".git").join(ADOPTION).symlink_metadata().is_ok()
}

pub(super) fn journal_path(index: &Path) -> PathBuf {
    index.with_file_name(ADOPTION)
}

pub(crate) fn recover(
    root: &Path,
    env: &HashMap<String, String>,
    before_apply: impl FnOnce() -> ProjectResult<()>,
) -> ProjectResult<Option<String>> {
    let (top, index) = checkout(root, env)?;
    if Path::new(&top) != root || index != root.join(".git/index") {
        return Err(landing_err(
            "Managed adoption recovery requires the primary local Git checkout",
        ));
    }
    let journal = journal_path(&index);
    let _lock = IndexLock::acquire(&index)?;
    if !pending(root) {
        return Ok(None);
    }
    if pending_path(&index).exists() {
        return Err(ProjectError::workspace_busy(
            "Another Git publication is pending",
        ));
    }
    let fd = open(
        &journal,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(std::io::Error::from)?;
    let file = File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(landing_err(
            "Managed adoption receipt must be an ordinary file",
        ));
    }
    let record: PendingLanding = serde_json::from_reader(file)
        .map_err(|error| landing_err(format!("Invalid managed adoption receipt: {error}")))?;
    before_apply()?;
    let finished = complete(&top, &index, &journal, &record, env)?;
    Ok(Some(string(&finished, "commit")?.to_owned()))
}

fn complete(
    top: &str,
    index: &Path,
    journal: &Path,
    record: &PendingLanding,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    if !record.input_snapshot
        || !record.head.is_empty()
        || record.managed_admin.is_empty()
        || record.delivery_ref.is_some()
    {
        return Err(landing_err("Invalid managed adoption operation"));
    }
    let result = finish(top, index, journal, record, env)?;
    if result["status"] != "landed" || result["commit"] != record.commit {
        return Err(ProjectError::workspace_busy(
            "Managed adoption needs recovery",
        ));
    }
    Ok(result)
}
