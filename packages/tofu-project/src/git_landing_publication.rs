//! Native orchestration for the checkout landing engine. A private recovery
//! record precedes file and index changes. The target ref moves last by CAS.

use super::*;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

const PENDING: &str = "tofu-landing-pending.json";

struct IndexLock {
    path: PathBuf,
    owner: PathBuf,
    _lease: File,
}

impl IndexLock {
    fn acquire(index: &Path) -> ProjectResult<Self> {
        let path = index.with_file_name("index.lock");
        let owner = index.with_file_name("tofu-landing-index-owner");
        let lease = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(index.with_file_name("tofu-landing-publication.lock"))?;
        lease.try_lock_exclusive().map_err(|error| {
            if error.kind() == std::io::ErrorKind::WouldBlock {
                ProjectError::WorkspaceBusy("Another native landing owns the index".into())
            } else {
                error.into()
            }
        })?;
        // The kernel releases the lease on process exit. Matching inodes prove
        // that any surviving Git lock came from this publisher.
        if Self::owns(&path, &owner) {
            fs::remove_file(&path)?;
        }
        match fs::remove_file(&owner) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&owner)?;
        let lock = Self {
            path,
            owner,
            _lease: lease,
        };
        fs::hard_link(&lock.owner, &lock.path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                ProjectError::WorkspaceBusy(format!(
                    "Git index lock exists at {}",
                    lock.path.display()
                ))
            } else {
                error.into()
            }
        })?;
        Ok(lock)
    }

    fn owns(path: &Path, owner: &Path) -> bool {
        match (fs::symlink_metadata(path), fs::symlink_metadata(owner)) {
            (Ok(path), Ok(owner)) => {
                path.is_file()
                    && owner.is_file()
                    && path.dev() == owner.dev()
                    && path.ino() == owner.ino()
            }
            _ => false,
        }
    }
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        if Self::owns(&self.path, &self.owner) {
            let _ = fs::remove_file(&self.path);
        }
        let _ = fs::remove_file(&self.owner);
    }
}

#[derive(Serialize, Deserialize)]
struct PendingLanding {
    branch_ref: String,
    head: String,
    commit: String,
    source: String,
    index_before: String,
    index_after: String,
    prepared_index: String,
    steps: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivery_ref: Option<String>,
}

fn read(path: &Path) -> ProjectResult<Vec<u8>> {
    fs::read(path).map_err(|error| landing_err(format!("reading {}: {error}", path.display())))
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn sync(path: &Path) -> ProjectResult<()> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|error| landing_err(format!("syncing {}: {error}", path.display())))
}

fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> ProjectResult<()> {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temporary = path.with_file_name(format!(".tofu-landing-{}-{seq}", std::process::id()));
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&temporary)
        .map_err(|error| landing_err(format!("creating {}: {error}", temporary.display())))?;
    let guard = PreparedLandingIndex(temporary);
    output
        .write_all(bytes)
        .and_then(|_| output.sync_all())
        .map_err(|error| landing_err(format!("writing {}: {error}", guard.0.display())))?;
    fs::rename(&guard.0, path)
        .map_err(|error| landing_err(format!("publishing {}: {error}", path.display())))?;
    sync(
        path.parent()
            .expect("publication files always have a parent"),
    )
}

pub(super) fn checkout(
    start: &Path,
    env: &HashMap<String, String>,
) -> ProjectResult<(String, PathBuf)> {
    let top = cl_git(
        start,
        &["rev-parse", "--show-toplevel"],
        env,
        &[],
        None,
        true,
    )?
    .stdout_str()
    .trim_end_matches('\n')
    .to_owned();
    let index = cl_git(
        Path::new(&top),
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        env,
        &[],
        None,
        true,
    )?
    .stdout_str();
    Ok((top, PathBuf::from(index.trim_end_matches('\n'))))
}

pub(super) fn pending_path(index: &Path) -> PathBuf {
    index.with_file_name(PENDING)
}

fn ok(value: &Value) -> bool {
    value["status"] == "ok"
}

fn string<'a>(value: &'a Value, field: &str) -> ProjectResult<&'a str> {
    value[field]
        .as_str()
        .ok_or_else(|| landing_err(format!("landing plan has no {field}")))
}

fn paths(steps: &[Value]) -> Vec<Value> {
    steps
        .iter()
        .map(|step| {
            json!({
                "path": step["path"],
                "old": step["old"],
                "new": step["new"],
                "current_kind": step["current"]["kind"],
                "current_fingerprint": step["current"]["fingerprint"],
            })
        })
        .collect()
}

fn index_entries(steps: &[Value]) -> Vec<Value> {
    steps
        .iter()
        .map(|step| {
            json!({
                "path": step["path"],
                "new_mode": step["new"]["mode"],
                "new_oid": step["new"]["oid"],
            })
        })
        .collect()
}

fn same_file(observed: &Value, expected: &Value) -> bool {
    observed["kind"] == expected["kind"]
        && observed["data_b64"] == expected["data_b64"]
        && observed["executable"] == expected["executable"]
}

fn after(step: &Value) -> Value {
    match step["action"].as_str() {
        Some("write") => json!({
            "kind": if step["new"]["mode"] == "120000" { "link" } else { "file" },
            "data_b64": step["data_b64"],
            "executable": step["executable"],
        }),
        Some("delete") => json!({"kind": "missing", "data_b64": "", "executable": false}),
        _ => step["current"].clone(),
    }
}

fn conflicts(paths: Vec<String>) -> Value {
    refused_json(
        "checkout paths changed since the landing plan",
        paths,
        "The recovery record and checkout edits were retained.",
    )
}

fn valid_landing_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\n', '\r', '\0'])
        && path.split('/').all(|component| {
            !component.is_empty()
                && component != "."
                && component != ".."
                && !component.eq_ignore_ascii_case(".git")
        })
}

fn finish(
    top: &str,
    index: &Path,
    record_path: &Path,
    record: &PendingLanding,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let root = Path::new(top);
    let branch = cl_git(root, &["symbolic-ref", "-q", "HEAD"], env, &[], None, false)?.stdout_str();
    if branch.trim() != record.branch_ref || !cl_operations_in_progress(root, env)?.is_empty() {
        return Ok(conflicts(Vec::new()));
    }
    let head = cl_rev(root, &record.branch_ref, env)?;
    let index_hash = hash(&read(index)?);
    let working_tree = record.delivery_ref.is_some();
    if (working_tree && head != record.head)
        || (head != record.head && head != record.commit)
        || (index_hash != record.index_before && index_hash != record.index_after)
        || (head == record.commit && index_hash != record.index_after)
    {
        return Ok(conflicts(Vec::new()));
    }
    let prepared_index = if index_hash != record.index_after {
        let bytes = decode_b64(&record.prepared_index)?;
        if hash(&bytes) != record.index_after {
            return Err(landing_err("recovery index checksum does not match"));
        }
        Some(bytes)
    } else {
        None
    };

    let mut current_steps = Vec::new();
    let mut changed = Vec::new();
    for step in &record.steps {
        if step["action"] == "keep" {
            continue;
        }
        let path = string(step, "path")?;
        if !valid_landing_path(path) {
            return Err(landing_err("invalid path in landing recovery record"));
        }
        let current = cl_read_current(top, path, true)?;
        if same_file(&current, &after(step)) {
            continue;
        }
        if head == record.head && same_file(&current, &step["current"]) {
            current_steps.push((step, current));
        } else {
            changed.push(path.to_owned());
        }
    }
    if !changed.is_empty() {
        return Ok(conflicts(changed));
    }

    // Validate the entire remaining delta before writing, then check each
    // path again immediately before its atomic replacement.
    for (step, expected) in current_steps {
        let path = string(step, "path")?;
        let observed = cl_read_current(top, path, false)?;
        // Installing one new file may create the missing directory observed
        // for a later sibling. The sibling is still safe while its leaf is absent.
        let still_missing = expected["kind"] == "missing" && observed["kind"] == "missing";
        if !still_missing && observed["fingerprint"] != expected["fingerprint"] {
            return Ok(conflicts(vec![path.into()]));
        }
        cl_apply_steps(top, std::slice::from_ref(step), std::process::id())?;
    }

    let mut parents = BTreeSet::new();
    for step in &record.steps {
        if step["action"] == "keep" {
            continue;
        }
        let relative = string(step, "path")?;
        if !same_file(&cl_read_current(top, relative, true)?, &after(step)) {
            return Ok(conflicts(vec![relative.into()]));
        }
        let path = root.join(relative);
        if step["action"] == "write" && step["new"]["mode"] != "120000" {
            sync(&path)?;
        }
        for parent in path
            .ancestors()
            .skip(1)
            .take_while(|parent| parent.starts_with(root))
        {
            if parent.is_dir() {
                parents.insert(parent.to_path_buf());
            }
        }
    }
    for parent in parents.iter().rev() {
        sync(parent)?;
    }
    if let Some(bytes) = prepared_index {
        let mode = fs::metadata(index)
            .map_err(|error| landing_err(error.to_string()))?
            .permissions()
            .mode();
        write_atomic(index, &bytes, mode)?;
    }
    if let Some(reference) = &record.delivery_ref {
        let observed = delivery_ref(root, reference, env)?;
        if observed.as_deref() != Some(record.commit.as_str()) {
            if observed.is_some() {
                return Ok(conflicts(Vec::new()));
            }
            let update = format!(
                "verify {} {}\noption no-deref\ncreate {reference} {}\n",
                record.branch_ref, record.head, record.commit,
            );
            cl_git(
                root,
                &["update-ref", "--stdin"],
                env,
                &[],
                Some(update.as_bytes()),
                true,
            )?;
        }
    } else if head != record.commit {
        cl_git(
            root,
            &[
                "update-ref",
                "--no-deref",
                "-m",
                "tofu land",
                &record.branch_ref,
                &record.commit,
                &record.head,
            ],
            env,
            &[],
            None,
            true,
        )?;
    }
    fs::remove_file(record_path).map_err(|error| landing_err(error.to_string()))?;
    sync(record_path.parent().expect("recovery record has a parent"))?;
    let carried: Vec<_> = record
        .steps
        .iter()
        .filter(|step| step["carried"] == true)
        .map(|step| &step["path"])
        .collect();
    Ok(
        json!({"status": if working_tree { "delivered" } else { "landed" }, "commit": record.commit,
        "previous_head": record.head, "source": record.source, "carried_paths": carried}),
    )
}

fn verify_generated_tree(
    root: &Path,
    tree: &str,
    family: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<()> {
    let snapshot = TempDirGuard::new("tofu-landing-generated-")?;
    let archive = snapshot.path().join("candidate.tar");
    let archive_arg = format!("--output={}", archive.display());
    let generator = gi_command(family, true, "")?;
    let sources = match family {
        "i18n" => vec!["frontend/src/i18n".to_owned(), generator[1].clone()],
        "runtime" => gi_family_roots(&[family.to_owned()])?,
        "styles" => vec![
            "frontend/src".to_owned(),
            generator[1].clone(),
            "scripts/style_token_policy.mjs".to_owned(),
            "static/styles.css".to_owned(),
            "static/settings.css".to_owned(),
        ],
        _ => {
            return Err(landing_err(format!(
                "unsupported generated family: {family}"
            )))
        }
    };
    let mut archive_arguments = vec!["archive", &archive_arg, tree, "--"];
    archive_arguments.extend(sources.iter().map(String::as_str));
    cl_git(root, &archive_arguments, env, &[], None, true)?;
    let extracted = Command::new("tar")
        .args(["-xf"])
        .arg(&archive)
        .current_dir(snapshot.path())
        .output()
        .map_err(|error| landing_err(format!("extracting merged {family} sources: {error}")))?;
    if !extracted.status.success() {
        return Err(landing_err(format!(
            "could not extract merged {family} sources"
        )));
    }
    if matches!(family, "runtime" | "styles") && root.join("node_modules").is_dir() {
        std::os::unix::fs::symlink(
            root.join("node_modules"),
            snapshot.path().join("node_modules"),
        )?;
    }
    let verified = Command::new(&generator[0])
        .args(&generator[1..])
        .current_dir(snapshot.path())
        .output()
        .map_err(|error| landing_err(format!("running the {family} generator: {error}")))?;
    if !verified.status.success() {
        return Err(landing_err(format!(
            "merged {family} artifacts failed verification: {}",
            truncate_chars(String::from_utf8_lossy(&verified.stderr).trim(), 800)
        )));
    }
    Ok(())
}

const RESOLUTION_FORMAT: &str = "tofu.landing-resolution/v1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ResolutionPath {
    path: String,
    base_sha256: String,
    checkout_sha256: String,
    landed_sha256: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ResolutionManifest {
    format: String,
    branch_ref: String,
    head: String,
    source: String,
    tree: String,
    paths: Vec<ResolutionPath>,
}

struct ConflictInputs {
    path: ResolutionPath,
    base: Vec<u8>,
    checkout: Vec<u8>,
    landed: Vec<u8>,
    automatic: Option<Vec<u8>>,
}

enum PublicationMode<'a> {
    Publish,
    Queued { target: &'a str, branch: &'a str },
    Prepare(&'a Path),
    Resolve(&'a Path),
}

pub fn land(start: &Path, branch: &str, env: &HashMap<String, String>) -> ProjectResult<Value> {
    publish(start, branch, PublicationMode::Publish, env)
}

pub(super) fn land_queued(
    start: &Path,
    target: &str,
    branch: &str,
    source: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    publish(
        start,
        source,
        PublicationMode::Queued { target, branch },
        env,
    )
}

pub fn prepare_resolution(
    start: &Path,
    branch: &str,
    directory: &Path,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    publish(start, branch, PublicationMode::Prepare(directory), env)
}

pub fn land_resolved(
    start: &Path,
    branch: &str,
    directory: &Path,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    publish(start, branch, PublicationMode::Resolve(directory), env)
}

fn conflict_inputs(
    top: &str,
    step: &Value,
    env: &HashMap<String, String>,
) -> ProjectResult<Option<ConflictInputs>> {
    let path = string(step, "path")?;
    let Some(mode @ ("100644" | "100755")) = step["new"]["mode"].as_str() else {
        return Ok(None);
    };
    if step["current"]["kind"] != "file" {
        return Ok(None);
    }
    let base = match step["old"]["mode"].as_str() {
        Some(old_mode) if old_mode == mode => cl_smudged_rust(
            Path::new(top),
            path,
            mode,
            string(&step["old"], "oid")?,
            env,
        )?,
        None if step["old"].is_null() && step["current"]["executable"] == (mode == "100755") => {
            Vec::new()
        }
        _ => return Ok(None),
    };
    let landed = cl_smudged_rust(
        Path::new(top),
        path,
        mode,
        string(&step["new"], "oid")?,
        env,
    )?;
    let checkout = decode_b64(string(&step["current"], "data_b64")?)?;
    if [&base, &checkout, &landed]
        .iter()
        .any(|bytes| bytes.contains(&0) || std::str::from_utf8(bytes).is_err())
    {
        return Ok(None);
    }
    Ok(Some(ConflictInputs {
        path: ResolutionPath {
            path: path.to_owned(),
            base_sha256: hash(&base),
            checkout_sha256: hash(&checkout),
            landed_sha256: hash(&landed),
        },
        base,
        checkout,
        landed,
        automatic: if step["carried"] == true {
            Some(decode_b64(string(step, "data_b64")?)?)
        } else {
            None
        },
    }))
}

fn write_bundle(
    directory: &Path,
    manifest: &ResolutionManifest,
    inputs: &[ConflictInputs],
) -> ProjectResult<()> {
    std::fs::DirBuilder::new().mode(0o700).create(directory)?;
    for input in inputs {
        for (side, bytes) in [
            ("base", &input.base),
            ("checkout", &input.checkout),
            ("landed", &input.landed),
        ] {
            let path = directory.join(side).join(&input.path.path);
            fs::create_dir_all(path.parent().expect("resolution input has a parent"))?;
            write_atomic(&path, bytes, 0o600)?;
        }
        let path = directory.join("resolved").join(&input.path.path);
        fs::create_dir_all(path.parent().expect("resolution output has a parent"))?;
        if let Some(bytes) = &input.automatic {
            write_atomic(&path, bytes, 0o600)?;
        }
    }
    let data =
        serde_json::to_vec_pretty(manifest).map_err(|error| landing_err(error.to_string()))?;
    write_atomic(&directory.join("manifest.json"), &data, 0o600)
}

fn reviewed_text(directory: &Path, path: &str) -> ProjectResult<Option<Vec<u8>>> {
    let output = directory.join("resolved").join(path);
    match fs::symlink_metadata(&output) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let bytes = read(&output)?;
    if bytes.contains(&0)
        || std::str::from_utf8(&bytes).map_or(true, |text| {
            text.lines().any(|line| {
                ["<<<<<<<", "|||||||", ">>>>>>>"].iter().any(|marker| {
                    line.strip_prefix(marker)
                        .is_some_and(|tail| tail.is_empty() || tail.starts_with(' '))
                })
            })
        })
    {
        return Ok(None);
    }
    Ok(Some(bytes))
}

fn publish(
    start: &Path,
    branch: &str,
    mode: PublicationMode<'_>,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    if branch.is_empty() || branch.starts_with('-') {
        return Err(ProjectError::value("expected a branch name or commit"));
    }
    let (top, index) = checkout(start, env)?;
    let record_path = pending_path(&index);
    if record_path.exists() {
        return Ok(refused_json(
            "an interrupted landing is pending",
            Vec::new(),
            "Run recover-landing.",
        ));
    }
    let preflight = bl_land_now_preflight_rust(&top, branch, env)?;
    if !ok(&preflight) {
        return Ok(preflight);
    }
    let target = string(&preflight, "branch_ref")?;
    if let PublicationMode::Queued {
        target: expected, ..
    } = mode
    {
        if expected != target {
            return Err(landing_err("the integration checkout changed branches"));
        }
    }
    let validation =
        bl_land_now_validate_rust(&top, branch, target, string(&preflight, "source_ref")?, env)?;
    if !ok(&validation) {
        return Ok(validation);
    }
    let source = string(&validation, "source")?;
    let head_state = bl_loop_head_state_rust(&top, target, source, env)?;
    if !ok(&head_state) {
        return Ok(head_state);
    }
    let head = string(&head_state, "head")?;
    let merge = bl_merge_tree_in_memory_rust(&top, head, source, env)?;
    if !ok(&merge) {
        return Ok(merge);
    }
    let tree = string(&merge, "tree")?;
    let delta = cl_git(
        Path::new(&top),
        &[
            "diff",
            "--raw",
            "-z",
            "--no-renames",
            "--no-abbrev",
            "--no-ext-diff",
            head,
            tree,
        ],
        env,
        &[],
        None,
        true,
    )?;
    let delta = std::str::from_utf8(&delta.stdout)
        .map_err(|_| landing_err("landing requires UTF-8 Git paths"))?;
    let changes = cl_parse_changes(delta);
    let changed_paths: Vec<String> = changes
        .iter()
        .filter_map(|change| change[0].as_str().map(str::to_owned))
        .collect();
    if changed_paths.iter().any(|path| !valid_landing_path(path)) {
        return Ok(refused_json(
            "landing includes an unsupported Git path",
            Vec::new(),
            "",
        ));
    }
    let families = gi_affected_families(&changed_paths);
    for family in families {
        let (verification, command) = match family.as_str() {
            "i18n" => (
                verify_generated_tree(Path::new(&top), tree, &family, env),
                "npm run generate:i18n",
            ),
            "runtime" => (
                verify_generated_tree(Path::new(&top), tree, &family, env),
                "npm run generate:runtime",
            ),
            "styles" => (
                verify_generated_tree(Path::new(&top), tree, &family, env),
                "npm run generate:styles",
            ),
            _ => (
                Err(landing_err(
                    "landing requires generated-output reconciliation",
                )),
                "the owning generator",
            ),
        };
        if let Err(error) = verification {
            let mut outcome = refused_json(
                &error.to_string(),
                vec![family],
                &format!("Run {command} against the merged sources and retry."),
            );
            outcome["repair_kind"] = json!("generated_outputs");
            return Ok(outcome);
        }
    }
    let mut plan = cl_plan_steps_rust(
        &top,
        head,
        tree,
        validation["file_mode"] == true,
        &[],
        &Map::new(),
        Some(&changes),
        env,
    )?;
    let Value::Array(mut steps) = plan["steps"].take() else {
        return Err(landing_err("Git did not return landing steps"));
    };
    let refusals = plan["refusals"]
        .as_array()
        .ok_or_else(|| landing_err("Git did not return landing refusals"))?;
    if matches!(
        mode,
        PublicationMode::Publish | PublicationMode::Queued { .. }
    ) {
        if matches!(mode, PublicationMode::Queued { .. })
            && steps.iter().any(|step| step["carried"] == true)
        {
            return Err(ProjectError::WorkspaceBusy(
                "the integration checkout acquired local edits".into(),
            ));
        }
        if !refusals.is_empty() {
            return Ok(refused_json(
                "local edits overlap the landing",
                refusals.iter().map(|row| format!("{}: {}", row[0].as_str().unwrap_or(""), row[1].as_str().unwrap_or(""))).collect(),
                "Use prepare-landing --resolution-dir <new directory> to review overlapping text, or resolve structural changes separately.",
            ));
        }
    } else {
        let mut inputs = Vec::new();
        let mut blocked = Vec::new();
        for row in refusals {
            let path = row[0].as_str().unwrap_or_default();
            let step = steps.iter().find(|step| step["path"] == path);
            if let Some(step) = step {
                let reason = row[1].as_str();
                let text_overlap = reason == Some(LOCAL_TEXT_OVERLAP);
                let add_collision = step["old"].is_null()
                    && reason == Some(crate::landing_ops_core::LOCAL_ADDITION_COLLISION);
                if text_overlap || add_collision {
                    if let Some(input) = conflict_inputs(&top, step, env)? {
                        inputs.push(input);
                        continue;
                    }
                }
            }
            blocked.push(format!(
                "{path}: {}",
                row[1].as_str().unwrap_or("unsupported conflict")
            ));
        }
        if !blocked.is_empty() {
            return Ok(refused_json(
                "landing has conflicts outside regular text files",
                blocked,
                "",
            ));
        }
        for step in steps
            .iter()
            .filter(|step| step["carried"] == true && step["action"] == "write")
        {
            if let Some(input) = conflict_inputs(&top, step, env)? {
                inputs.push(input);
            }
        }
        inputs.sort_by(|left, right| left.path.path.cmp(&right.path.path));
        let manifest = ResolutionManifest {
            format: RESOLUTION_FORMAT.to_owned(),
            branch_ref: target.to_owned(),
            head: head.to_owned(),
            source: source.to_owned(),
            tree: tree.to_owned(),
            paths: inputs.iter().map(|input| input.path.clone()).collect(),
        };
        match mode {
            PublicationMode::Prepare(directory) => {
                if inputs.is_empty() {
                    return Ok(
                        json!({"status":"no_conflicts","previous_head":head,"source":source}),
                    );
                }
                write_bundle(directory, &manifest, &inputs)?;
                return Ok(
                    json!({"status":"prepared","directory":directory,"paths":manifest.paths.iter().map(|entry| &entry.path).collect::<Vec<_>>() }),
                );
            }
            PublicationMode::Resolve(directory) => {
                let expected: ResolutionManifest = serde_json::from_slice(&read(
                    &directory.join("manifest.json"),
                )?)
                .map_err(|error| landing_err(format!("invalid resolution manifest: {error}")))?;
                if expected != manifest {
                    return Ok(refused_json(
                        "resolution inputs changed",
                        Vec::new(),
                        "Prepare a fresh resolution and review the changed inputs.",
                    ));
                }
                for input in &manifest.paths {
                    let Some(bytes) = reviewed_text(directory, &input.path)? else {
                        return Ok(refused_json(
                            "resolution is missing or contains conflict markers",
                            vec![input.path.clone()],
                            "Write the reviewed text under resolved/.",
                        ));
                    };
                    let step = steps
                        .iter_mut()
                        .find(|step| step["path"] == input.path)
                        .expect("resolution path comes from the landing plan");
                    step["action"] = json!("write");
                    step["data_b64"] = json!(encode_b64(&bytes));
                    step["carried"] = json!(true);
                    step["executable"] = json!(step["new"]["mode"] == "100755");
                }
            }
            PublicationMode::Publish | PublicationMode::Queued { .. } => unreachable!(),
        }
    }
    let unsupported: Vec<String> = steps
        .iter()
        .filter(|step| step["current"]["kind"] == "blocked")
        .filter_map(|step| step["path"].as_str().map(str::to_owned))
        .collect();
    if !unsupported.is_empty() {
        return Ok(refused_json(
            "landing changes a file into a directory",
            unsupported,
            "",
        ));
    }
    let commit = bl_commit_tree_rust(
        &top,
        tree,
        head,
        source,
        &format!(
            "Merge '{}' into '{}'",
            match mode {
                PublicationMode::Queued { branch, .. } => branch,
                _ => string(&preflight, "label")?,
            },
            string(&preflight, "target")?
        ),
        env,
    )?;

    if matches!(mode, PublicationMode::Queued { .. })
        && !cl_git(
            Path::new(&top),
            &["status", "--porcelain", "-z"],
            env,
            &[],
            None,
            true,
        )?
        .stdout
        .is_empty()
    {
        return Err(ProjectError::WorkspaceBusy(
            "the integration checkout has local edits".into(),
        ));
    }
    let _lock = IndexLock::acquire(&index)?;
    if record_path.exists() {
        return Ok(refused_json(
            "an interrupted landing is pending",
            Vec::new(),
            "Run recover-landing.",
        ));
    }
    let metadata = paths(&steps);
    let revalidation =
        cl_revalidate_rust(&top, target, head, &metadata, &Map::new(), &[], &[], env)?;
    if !ok(&revalidation) {
        return Ok(revalidation);
    }
    let before = hash(&read(&index)?);
    let prepared = prepare_landing_index(
        &index,
        &top,
        &index_entries(&steps),
        head.len(),
        std::process::id(),
        env,
    )?;
    let index_bytes = read(&prepared.0)?;
    let record = PendingLanding {
        branch_ref: target.into(),
        head: head.into(),
        commit,
        source: source.into(),
        index_before: before,
        index_after: hash(&index_bytes),
        prepared_index: encode_b64(&index_bytes),
        steps,
        delivery_ref: None,
    };
    write_atomic(
        &record_path,
        &serde_json::to_vec(&record).map_err(|error| landing_err(error.to_string()))?,
        0o600,
    )?;
    finish(&top, &index, &record_path, &record, env)
}

fn delivery_ref(
    root: &Path,
    reference: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<Option<String>> {
    if !reference
        .strip_prefix("refs/tofu/worktree-delivery/")
        .is_some_and(|id| id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err(landing_err("invalid owned worktree delivery reference"));
    }
    if cl_git(
        root,
        &["symbolic-ref", "--quiet", reference],
        env,
        &[],
        None,
        false,
    )?
    .code
        == 0
    {
        return Err(landing_err("worktree delivery reference is symbolic"));
    }
    let result = cl_git(
        root,
        &["rev-parse", "--verify", "--quiet", reference],
        env,
        &[],
        None,
        false,
    )?;
    match result.code {
        0 => Ok(Some(result.stdout_str().trim().to_owned())),
        1 if result.stderr.is_empty() => Ok(None),
        _ => Err(landing_err("cannot read worktree delivery reference")),
    }
}

/// Apply an approved checkpoint's delta using the ordinary landing journal
/// and path preimages. The Git receipt ties publication to the approved delta.
pub fn deliver_worktree_delta(
    checkout_root: &Path,
    base: &str,
    checkpoint: &str,
    approved_delivery: &str,
    allow_path: impl Fn(&str) -> bool,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let (top, index) = checkout(checkout_root, env)?;
    let root = Path::new(&top);
    let reference = format!("refs/tofu/worktree-delivery/{approved_delivery}");
    let validate_oid = |oid: &str| {
        matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
    };
    if !validate_oid(base) || !validate_oid(checkpoint) || base.len() != checkpoint.len() {
        return Err(landing_err("invalid worktree delivery revisions"));
    }
    let record_path = pending_path(&index);
    if record_path.exists() || delivery_ref(root, &reference, env)?.is_some() {
        let _lock = IndexLock::acquire(&index)?;
        if let Some(receipt) = previous_delivery(
            &top,
            &index,
            &record_path,
            &reference,
            base,
            checkpoint,
            env,
        )? {
            return Ok(receipt);
        }
    }
    let branch_output = cl_git(root, &["symbolic-ref", "-q", "HEAD"], env, &[], None, false)?;
    if branch_output.code != 0 {
        return Err(ProjectError::workspace_busy(
            "Canonical worktree delivery requires an attached branch",
        ));
    }
    let branch = branch_output.stdout_str();
    let branch = branch.trim();
    let head = cl_rev(root, branch, env)?;
    if cl_git(
        root,
        &["merge-base", "--is-ancestor", base, checkpoint],
        env,
        &[],
        None,
        false,
    )?
    .code
        != 0
    {
        return Err(landing_err(
            "checkpoint does not contain its registered delivery base",
        ));
    }
    let approved = cl_git(
        root,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            base,
            checkpoint,
            "--",
        ],
        env,
        &[],
        None,
        true,
    )?;
    let approved = std::str::from_utf8(&approved.stdout)
        .map_err(|_| landing_err("worktree delivery contains a non-UTF-8 path"))?;
    if approved
        .split_terminator('\0')
        .any(|path| !valid_landing_path(path) || !allow_path(path))
    {
        return Err(landing_err(
            "worktree delivery exceeds the approved file scope",
        ));
    }
    let merge = cl_git(
        root,
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "-z",
            "--merge-base",
            base,
            &head,
            checkpoint,
        ],
        env,
        &[],
        None,
        false,
    )?;
    if merge.code == 1 {
        let stdout = merge.stdout_str();
        let paths = stdout
            .split('\0')
            .skip(1)
            .take_while(|path| !path.is_empty())
            .map(str::to_owned)
            .collect();
        return Ok(refused_json(
            "checkpoint overlaps canonical changes",
            paths,
            "",
        ));
    }
    let output = merge.stdout_str();
    let tree = output.split('\0').next().unwrap_or_default().trim();
    if merge.code != 0 || !validate_oid(tree) {
        return Err(landing_err("Git could not prepare the worktree delivery"));
    }
    let plan = cl_plan_steps_rust(&top, &head, tree, true, &[], &Map::new(), None, env)?;
    if !plan["refusals"].as_array().is_some_and(Vec::is_empty) {
        return Ok(refused_json(
            "local checkout changes overlap the delivery",
            Vec::new(),
            "",
        ));
    }
    let steps = plan["steps"]
        .as_array()
        .ok_or_else(|| landing_err("Git delivery returned no steps"))?;
    for step in steps {
        let path = string(step, "path")?;
        if !valid_landing_path(path) || !allow_path(path) {
            return Err(landing_err(
                "worktree delivery exceeds the approved file scope",
            ));
        }
    }
    let message = delivery_message(base, checkpoint);
    let mut args = vec!["commit-tree", tree, "-p", &head];
    if head != checkpoint {
        args.extend(["-p", checkpoint]);
    }
    args.extend(["-m", &message]);
    let identity = [
        ("GIT_AUTHOR_NAME", "Tofu Workspace Delivery"),
        ("GIT_AUTHOR_EMAIL", "delivery@tofu.local"),
        ("GIT_COMMITTER_NAME", "Tofu Workspace Delivery"),
        ("GIT_COMMITTER_EMAIL", "delivery@tofu.local"),
    ];
    let commit = cl_git(root, &args, env, &identity, None, true)?
        .stdout_str()
        .trim()
        .to_owned();
    let _lock = IndexLock::acquire(&index)?;
    if let Some(receipt) = previous_delivery(
        &top,
        &index,
        &record_path,
        &reference,
        base,
        checkpoint,
        env,
    )? {
        return Ok(receipt);
    }
    let revalidation = cl_revalidate_rust(
        &top,
        branch,
        &head,
        &paths(steps),
        &Map::new(),
        &[],
        &[],
        env,
    )?;
    if !ok(&revalidation) {
        return Ok(revalidation);
    }
    let index_hash = hash(&read(&index)?);
    let record = PendingLanding {
        branch_ref: branch.to_owned(),
        head,
        commit,
        source: checkpoint.to_owned(),
        index_before: index_hash.clone(),
        index_after: index_hash,
        prepared_index: String::new(),
        steps: steps.clone(),
        delivery_ref: Some(reference),
    };
    write_atomic(
        &record_path,
        &serde_json::to_vec(&record).map_err(|error| landing_err(error.to_string()))?,
        0o600,
    )?;
    finish(&top, &index, &record_path, &record, env)
}

fn delivery_message(base: &str, checkpoint: &str) -> String {
    format!("Record worktree delivery\n\nTofu-Base: {base}\nTofu-Checkpoint: {checkpoint}")
}

fn previous_delivery(
    top: &str,
    index: &Path,
    record_path: &Path,
    reference: &str,
    base: &str,
    checkpoint: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<Option<Value>> {
    let root = Path::new(top);
    let existing = if record_path.exists() {
        let record: PendingLanding = serde_json::from_slice(&read(record_path)?)
            .map_err(|error| landing_err(format!("invalid landing recovery record: {error}")))?;
        if record.delivery_ref.as_deref() != Some(reference) || record.source != checkpoint {
            return Err(ProjectError::workspace_busy(
                "Another checkout change requires recovery",
            ));
        }
        Some((record.commit.clone(), Some(record)))
    } else {
        delivery_ref(root, reference, env)?.map(|commit| (commit, None))
    };
    let Some((commit, pending)) = existing else {
        return Ok(None);
    };
    let proof = cl_git(
        root,
        &["show", "-s", "--format=%B", &commit],
        env,
        &[],
        None,
        true,
    )?;
    if proof.stdout_str().trim_end() != delivery_message(base, checkpoint) {
        return Err(landing_err(
            "worktree delivery receipt belongs to another checkpoint",
        ));
    }
    if let Some(record) = pending {
        return finish(top, index, record_path, &record, env).map(Some);
    }
    let head = cl_rev(root, &format!("{commit}^1"), env)?;
    Ok(Some(
        json!({"status":"delivered","commit":commit,"previous_head":head,"source":checkpoint}),
    ))
}

pub fn recover(start: &Path, env: &HashMap<String, String>) -> ProjectResult<Value> {
    let (top, index) = checkout(start, env)?;
    let record_path = pending_path(&index);
    if !record_path.exists() {
        return Ok(json!({"status": "no_pending_landing"}));
    }
    let _lock = IndexLock::acquire(&index)?;
    if !record_path.exists() {
        return Ok(json!({"status": "no_pending_landing"}));
    }
    let record: PendingLanding = serde_json::from_slice(&read(&record_path)?)
        .map_err(|error| landing_err(format!("invalid landing recovery record: {error}")))?;
    finish(&top, &index, &record_path, &record, env)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(top: &Path, args: &[&str]) -> String {
        cl_git(top, args, &std::env::vars().collect(), &[], None, true)
            .unwrap()
            .stdout_str()
            .trim()
            .to_owned()
    }

    #[test]
    fn owned_worktree_delivery_keeps_head_index_and_later_edits() {
        let repo = fixture();
        let root = repo.path();
        fs::write(root.join("unchanged.txt"), "base text\n").unwrap();
        git(root, &["add", "--", "unchanged.txt"]);
        git(root, &["commit", "-qm", "Base"]);
        let base = git(root, &["rev-parse", "HEAD"]);
        git(root, &["switch", "-qc", "writer"]);
        fs::write(root.join("delivered.txt"), "approved task bytes\n").unwrap();
        git(root, &["add", "--", "delivered.txt"]);
        git(root, &["commit", "-qm", "Writer checkpoint"]);
        let checkpoint = git(root, &["rev-parse", "HEAD"]);
        git(root, &["switch", "-q", "main"]);
        fs::write(root.join("unchanged.txt"), "staged by the owner\n").unwrap();
        git(root, &["add", "--", "unchanged.txt"]);
        fs::write(root.join("private.txt"), "untracked owner bytes\n").unwrap();
        let env = std::env::vars().collect();
        let key = "a".repeat(64);
        let (_, index) = checkout(root, &env).unwrap();
        let before = fs::read(index).unwrap();
        assert!(deliver_worktree_delta(root, &base, &checkpoint, &key, |_| false, &env).is_err());
        assert!(!root.join("delivered.txt").exists());
        let apply = || {
            deliver_worktree_delta(
                root,
                &base,
                &checkpoint,
                &key,
                |path| path == "delivered.txt",
                &env,
            )
            .unwrap()
        };
        let delivered = apply();
        assert_eq!(delivered["status"], "delivered", "{delivered}");
        assert_eq!(git(root, &["rev-parse", "HEAD"]), base);
        assert_eq!(fs::read(root.join(".git/index")).unwrap(), before);
        assert_eq!(
            fs::read_to_string(root.join("delivered.txt")).unwrap(),
            "approved task bytes\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("unchanged.txt")).unwrap(),
            "staged by the owner\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("private.txt")).unwrap(),
            "untracked owner bytes\n"
        );
        fs::write(
            root.join("delivered.txt"),
            "owner edited after publication\n",
        )
        .unwrap();
        assert_eq!(apply()["commit"], delivered["commit"]);
        assert_eq!(
            fs::read_to_string(root.join("delivered.txt")).unwrap(),
            "owner edited after publication\n"
        );
    }

    #[test]
    fn generated_i18n_must_match_the_merged_sources_before_publication() {
        let repo = fixture();
        let top = repo.path();
        let source = "frontend/src/i18n/locales/en.json";
        let generated = "frontend/src/i18n/contract.generated.ts";
        let generator = "scripts/gen_i18n_contract.mjs";
        for path in [source, generated, generator] {
            fs::create_dir_all(top.join(path).parent().unwrap()).unwrap();
        }
        fs::write(top.join(source), "original").unwrap();
        fs::write(top.join(generated), "original").unwrap();
        fs::write(
            top.join(generator),
            format!(
                "import {{readFileSync}} from 'node:fs';\nif (readFileSync('{source}', 'utf8') !== readFileSync('{generated}', 'utf8')) process.exit(1);\n"
            ),
        )
        .unwrap();
        git(top, &["add", "."]);
        git(top, &["commit", "-qm", "i18n authority"]);
        let root = git(top, &["rev-parse", "HEAD"]);
        let source_branch = "i18n-update";
        git(top, &["switch", "-qc", source_branch]);
        fs::write(top.join(source), "updated").unwrap();
        git(top, &["commit", "-qam", "update sources"]);
        git(top, &["switch", "--detach", &root]);
        git(top, &["switch", "-qc", "i18n-destination"]);
        let env = std::env::vars().collect();
        let refused = land(top, source_branch, &env).unwrap();
        assert_eq!(refused["status"], "refused", "{refused}");
        assert_eq!(git(top, &["rev-parse", "HEAD"]), root);
        git(top, &["switch", "--quiet", source_branch]);
        fs::write(top.join(generated), "updated").unwrap();
        git(top, &["commit", "-qam", "generate catalogs"]);
        git(top, &["switch", "--quiet", "i18n-destination"]);
        let accepted = land(top, source_branch, &env).unwrap();
        assert_eq!(accepted["status"], "landed", "{accepted}");
        assert_eq!(fs::read_to_string(top.join(generated)).unwrap(), "updated");
    }

    #[test]
    fn styles_and_locales_must_both_match_before_publication() {
        let repo = fixture();
        let top = repo.path();
        let locale = "frontend/src/i18n/locales/en.json";
        let locale_out = "frontend/src/i18n/contract.generated.ts";
        let css = "frontend/src/styles/style.css";
        let css_out = "static/styles.css";
        let locale_gen = "scripts/gen_i18n_contract.mjs";
        let css_gen = "scripts/compose_frontend_styles.mjs";
        for path in [locale, locale_out, css, css_out, locale_gen, css_gen] {
            fs::create_dir_all(top.join(path).parent().unwrap()).unwrap();
        }
        for path in [locale, locale_out, css, css_out] {
            fs::write(top.join(path), "original").unwrap();
        }
        for (source, generated, generator) in
            [(locale, locale_out, locale_gen), (css, css_out, css_gen)]
        {
            fs::write(top.join(generator), format!(
                "import {{readFileSync}} from 'node:fs';\nif (readFileSync('{source}', 'utf8') !== readFileSync('{generated}', 'utf8')) process.exit(1);\n"
            )).unwrap();
        }
        fs::write(top.join("scripts/style_token_policy.mjs"), "").unwrap();
        fs::write(top.join("static/settings.css"), "").unwrap();
        git(top, &["add", "."]);
        git(top, &["commit", "-qm", "presentation authority"]);
        let before = git(top, &["rev-parse", "HEAD"]);
        git(top, &["switch", "-qc", "presentation"]);
        for path in [locale, locale_out, css] {
            fs::write(top.join(path), "updated").unwrap();
        }
        git(top, &["commit", "-qam", "update presentation"]);
        git(top, &["switch", "--quiet", "main"]);
        let env = std::env::vars().collect();
        let refused = land(top, "presentation", &env).unwrap();
        assert_eq!(refused["status"], "refused", "{refused}");
        assert_eq!(refused["paths"], json!(["styles"]));
        assert_eq!(git(top, &["rev-parse", "HEAD"]), before);
        git(top, &["switch", "--quiet", "presentation"]);
        fs::write(top.join(css_out), "updated").unwrap();
        git(top, &["commit", "-qam", "generate styles"]);
        git(top, &["switch", "--quiet", "main"]);
        let landed = land(top, "presentation", &env).unwrap();
        assert_eq!(landed["status"], "landed", "{landed}");
    }

    #[test]
    fn runtime_must_match_the_merged_sources_before_publication() {
        let repo = fixture();
        let top = repo.path();
        let source = "frontend/src/runtime/sections/draft.js";
        let generated = "frontend/src/runtime/app-runtime.js";
        let generator = "scripts/compose_frontend_runtime.mjs";
        let analysis = "scripts/runtime_action_analysis.mjs";
        let panel = "static/settings_panels/general.html";
        for path in [source, generated, generator, analysis, panel] {
            fs::create_dir_all(top.join(path).parent().unwrap()).unwrap();
        }
        for path in [source, generated, "index.html", panel] {
            fs::write(top.join(path), "original").unwrap();
        }
        fs::write(top.join(analysis), "export const valid = true;\n").unwrap();
        fs::write(
            top.join(generator),
            format!(
                "import {{readFileSync}} from 'node:fs';\nimport {{valid}} from './runtime_action_analysis.mjs';\nif (!valid || !readFileSync('index.html') || !readFileSync('{panel}') || readFileSync('{source}', 'utf8') !== readFileSync('{generated}', 'utf8')) process.exit(1);\n"
            ),
        )
        .unwrap();
        git(top, &["add", "."]);
        git(top, &["commit", "-qm", "runtime authority"]);
        let before = git(top, &["rev-parse", "HEAD"]);
        git(top, &["switch", "-qc", "runtime-update"]);
        fs::write(top.join(source), "updated").unwrap();
        git(top, &["commit", "-qam", "update runtime source"]);
        git(top, &["switch", "--quiet", "main"]);
        let env = std::env::vars().collect();
        let refused = land(top, "runtime-update", &env).unwrap();
        assert_eq!(refused["status"], "refused", "{refused}");
        assert_eq!(refused["paths"], json!(["runtime"]));
        assert_eq!(git(top, &["rev-parse", "HEAD"]), before);
        git(top, &["switch", "--quiet", "runtime-update"]);
        fs::write(top.join(generated), "updated").unwrap();
        git(top, &["commit", "-qam", "generate runtime"]);
        git(top, &["switch", "--quiet", "main"]);
        let accepted = land(top, "runtime-update", &env).unwrap();
        assert_eq!(accepted["status"], "landed", "{accepted}");
        assert_eq!(fs::read_to_string(top.join(generated)).unwrap(), "updated");
    }

    fn fixture() -> TempDirGuard {
        let dir = TempDirGuard::new("tofu-publication-test-").unwrap();
        let top = dir.path();
        git(top, &["init", "-b", "main"]);
        git(top, &["config", "user.name", "Landing Test"]);
        git(
            top,
            &["config", "user.email", "landing-test@example.invalid"],
        );
        fs::write(top.join("one.txt"), "first\n2\n3\n4\n5\nlast\n").unwrap();
        fs::write(top.join("two.txt"), "old\n").unwrap();
        git(top, &["add", "."]);
        git(top, &["commit", "-m", "base"]);
        git(top, &["switch", "-c", "topic"]);
        fs::write(top.join("one.txt"), "topic\n2\n3\n4\n5\nlast\n").unwrap();
        fs::write(top.join("two.txt"), "new\n").unwrap();
        git(top, &["commit", "-am", "topic"]);
        git(top, &["switch", "main"]);
        dir
    }

    #[test]
    fn landing_keeps_disjoint_local_lines_and_unrelated_staging() {
        let dir = fixture();
        let top = dir.path();
        let previous = git(top, &["rev-parse", "HEAD"]);
        fs::write(top.join("one.txt"), "first\n2\n3\n4\n5\nlocal\n").unwrap();
        fs::write(top.join("staged.txt"), "unrelated").unwrap();
        git(top, &["add", "staged.txt"]);

        let receipt = land(top, "topic", &std::env::vars().collect()).unwrap();
        assert_eq!(receipt["status"], "landed", "{receipt}");
        assert_eq!(receipt["previous_head"], previous);
        assert_eq!(receipt["carried_paths"], json!(["one.txt"]));
        assert_eq!(git(top, &["rev-parse", "HEAD^1"]), previous);
        assert_eq!(
            git(top, &["rev-parse", "HEAD^2"]),
            git(top, &["rev-parse", "topic"])
        );
        assert_eq!(
            git(top, &["show", "HEAD:one.txt"]),
            "topic\n2\n3\n4\n5\nlast"
        );
        assert_eq!(
            fs::read_to_string(top.join("one.txt")).unwrap(),
            "topic\n2\n3\n4\n5\nlocal\n"
        );
        assert_eq!(git(top, &["diff", "--cached", "--name-only"]), "staged.txt");
        assert!(!top.join(".git").join(PENDING).exists());
        let retry = land(top, "topic", &std::env::vars().collect()).unwrap();
        assert_eq!(retry["status"], "already-merged", "{retry}");
    }

    #[test]
    fn landing_creates_multiple_files_in_a_new_directory() {
        let dir = fixture();
        let top = dir.path();
        git(top, &["switch", "topic"]);
        fs::create_dir_all(top.join("created/nested")).unwrap();
        fs::write(top.join("created/nested/first"), "one").unwrap();
        fs::write(top.join("created/nested/second"), "two").unwrap();
        git(top, &["add", "created"]);
        git(top, &["commit", "-qm", "create new files"]);
        git(top, &["switch", "main"]);

        let receipt = land(top, "topic", &std::env::vars().collect()).unwrap();
        assert_eq!(receipt["status"], "landed", "{receipt}");
        assert_eq!(
            fs::read_to_string(top.join("created/nested/first")).unwrap(),
            "one"
        );
        assert_eq!(
            fs::read_to_string(top.join("created/nested/second")).unwrap(),
            "two"
        );
        assert!(!top.join(".git").join(PENDING).exists());
    }

    #[test]
    fn another_git_index_lock_prevents_publication() {
        let dir = fixture();
        let top = dir.path();
        let previous = git(top, &["rev-parse", "HEAD"]);
        let lock = top.join(".git/index.lock");
        fs::write(&lock, "another writer").unwrap();
        let error = land(top, "topic", &std::env::vars().collect()).unwrap_err();
        assert!(matches!(error, ProjectError::WorkspaceBusy(_)));
        assert_eq!(git(top, &["rev-parse", "HEAD"]), previous);
        assert_eq!(fs::read_to_string(&lock).unwrap(), "another writer");
        assert!(!top.join(".git").join(PENDING).exists());
    }

    #[test]
    fn a_real_overlap_refuses_before_writing_any_path() {
        let dir = fixture();
        let top = dir.path();
        let previous = git(top, &["rev-parse", "HEAD"]);
        let index = top.join(".git/index");
        let before = fs::read(&index).unwrap();
        fs::write(top.join("one.txt"), "mine\n2\n3\n4\n5\nlast\n").unwrap();
        let receipt = land(top, "topic", &std::env::vars().collect()).unwrap();
        assert_eq!(receipt["status"], "refused", "{receipt}");
        assert!(receipt["paths"][0]
            .as_str()
            .unwrap()
            .starts_with("one.txt:"));
        assert_eq!(git(top, &["rev-parse", "HEAD"]), previous);
        assert_eq!(fs::read(index).unwrap(), before);
        assert_eq!(fs::read_to_string(top.join("two.txt")).unwrap(), "old\n");
        assert!(!top.join(".git").join(PENDING).exists());
    }

    #[test]
    fn reviewed_resolution_preserves_work_as_unstaged_and_rejects_stale_inputs() {
        let checkout = fixture();
        let bundle_parent = TempDirGuard::new("tofu-resolution-test-").unwrap();
        let bundle = bundle_parent.path().join("review");
        let top = checkout.path();
        let env = std::env::vars().collect();
        let previous = git(top, &["rev-parse", "HEAD"]);
        fs::write(top.join("one.txt"), "mine\n2\n3\n4\n5\nlast\n").unwrap();
        let prepared = prepare_resolution(top, "topic", &bundle, &env).unwrap();
        assert_eq!(prepared["status"], "prepared", "{prepared}");
        assert_eq!(git(top, &["rev-parse", "HEAD"]), previous);
        assert_eq!(
            fs::read_to_string(bundle.join("checkout/one.txt")).unwrap(),
            "mine\n2\n3\n4\n5\nlast\n"
        );
        fs::write(
            bundle.join("resolved/one.txt"),
            "topic and mine\n2\n3\n4\n5\nlast\n",
        )
        .unwrap();
        fs::write(top.join("one.txt"), "new edit\n2\n3\n4\n5\nlast\n").unwrap();
        assert_eq!(
            land_resolved(top, "topic", &bundle, &env).unwrap()["status"],
            "refused"
        );
        assert_eq!(git(top, &["rev-parse", "HEAD"]), previous);
        assert_eq!(fs::read_to_string(top.join("two.txt")).unwrap(), "old\n");
        fs::write(top.join("one.txt"), "mine\n2\n3\n4\n5\nlast\n").unwrap();

        let receipt = land_resolved(top, "topic", &bundle, &env).unwrap();
        assert_eq!(receipt["status"], "landed", "{receipt}");
        assert_eq!(receipt["carried_paths"], json!(["one.txt"]));
        assert_eq!(
            git(top, &["show", "HEAD:one.txt"]),
            "topic\n2\n3\n4\n5\nlast"
        );
        assert_eq!(
            fs::read_to_string(top.join("one.txt")).unwrap(),
            "topic and mine\n2\n3\n4\n5\nlast\n"
        );
        assert_eq!(git(top, &["diff", "--cached", "--name-only"]), "");
        assert_eq!(fs::read_to_string(top.join("two.txt")).unwrap(), "new\n");
    }

    #[test]
    fn reviewed_text_addition_preserves_an_untracked_edit_without_staging_it() {
        let checkout = fixture();
        let bundle_parent = TempDirGuard::new("tofu-resolution-test-").unwrap();
        let bundle = bundle_parent.path().join("review");
        let top = checkout.path();
        let env = std::env::vars().collect();
        git(top, &["switch", "topic"]);
        fs::write(top.join("added.txt"), "committed version\n").unwrap();
        git(top, &["add", "added.txt"]);
        git(top, &["commit", "-m", "add text file"]);
        git(top, &["switch", "main"]);
        fs::write(top.join("added.txt"), "initial local text\n").unwrap();

        assert_eq!(land(top, "topic", &env).unwrap()["status"], "refused");
        let prepared = prepare_resolution(top, "topic", &bundle, &env).unwrap();
        assert_eq!(prepared["status"], "prepared", "{prepared}");
        assert_eq!(fs::read(bundle.join("base/added.txt")).unwrap(), b"");
        assert_eq!(
            fs::read(bundle.join("checkout/added.txt")).unwrap(),
            b"initial local text\n"
        );
        fs::write(bundle.join("resolved/added.txt"), "reviewed local text\n").unwrap();

        let head = git(top, &["rev-parse", "HEAD"]);
        fs::write(top.join("added.txt"), "concurrent local text\n").unwrap();
        assert_eq!(
            land_resolved(top, "topic", &bundle, &env).unwrap()["status"],
            "refused"
        );
        assert_eq!(git(top, &["rev-parse", "HEAD"]), head);
        assert_eq!(
            fs::read(top.join("added.txt")).unwrap(),
            b"concurrent local text\n"
        );

        fs::write(top.join("added.txt"), "initial local text\n").unwrap();
        let receipt = land_resolved(top, "topic", &bundle, &env).unwrap();
        assert_eq!(receipt["status"], "landed", "{receipt}");
        assert_eq!(git(top, &["show", "HEAD:added.txt"]), "committed version");
        assert_eq!(git(top, &["diff", "--cached", "--name-only"]), "");
        assert_eq!(git(top, &["diff", "--name-only"]), "added.txt");
        assert_eq!(
            fs::read(top.join("added.txt")).unwrap(),
            b"reviewed local text\n"
        );
    }

    #[test]
    fn prepare_keeps_a_compatible_carry_forward_ready_for_review() {
        let checkout = fixture();
        let bundle_parent = TempDirGuard::new("tofu-resolution-test-").unwrap();
        let bundle = bundle_parent.path().join("review");
        let top = checkout.path();
        let env = std::env::vars().collect();
        fs::write(top.join("one.txt"), "first\n2\n3\n4\n5\nlocal\n").unwrap();
        assert_eq!(
            prepare_resolution(top, "topic", &bundle, &env).unwrap()["status"],
            "prepared"
        );
        assert_eq!(
            fs::read_to_string(bundle.join("resolved/one.txt")).unwrap(),
            "topic\n2\n3\n4\n5\nlocal\n"
        );
        fs::write(bundle.join("resolved/one.txt"), "<<<<<<< checkout\n").unwrap();
        assert_eq!(
            land_resolved(top, "topic", &bundle, &env).unwrap()["status"],
            "refused"
        );
    }

    #[test]
    fn recovery_resumes_partial_publication_and_refuses_intervening_edits() {
        let dir = fixture();
        let top = dir.path();
        let env = std::env::vars().collect();
        let (root, index) = checkout(top, &env).unwrap();
        let head = git(top, &["rev-parse", "HEAD"]);
        let source = git(top, &["rev-parse", "topic"]);
        let tree = git(top, &["rev-parse", "topic^{tree}"]);
        let plan =
            cl_plan_steps_rust(&root, &head, &tree, true, &[], &Map::new(), None, &env).unwrap();
        let steps = plan["steps"].as_array().unwrap().clone();
        let prepared = prepare_landing_index(
            &index,
            &root,
            &index_entries(&steps),
            head.len(),
            std::process::id(),
            &env,
        )
        .unwrap();
        let index_bytes = read(&prepared.0).unwrap();
        let commit =
            bl_commit_tree_rust(&root, &tree, &head, &source, "recovery fixture", &env).unwrap();
        let record = PendingLanding {
            branch_ref: "refs/heads/main".into(),
            head: head.clone(),
            commit: commit.clone(),
            source,
            index_before: hash(&read(&index).unwrap()),
            index_after: hash(&index_bytes),
            prepared_index: encode_b64(&index_bytes),
            steps,
            delivery_ref: None,
        };
        let journal = index.with_file_name(PENDING);
        write_atomic(&journal, &serde_json::to_vec(&record).unwrap(), 0o600).unwrap();
        cl_apply_steps(&root, &record.steps[..1], std::process::id()).unwrap();
        let abandoned_owner = index.with_file_name("tofu-landing-index-owner");
        let abandoned_lock = index.with_file_name("index.lock");
        File::create(&abandoned_owner).unwrap();
        fs::hard_link(&abandoned_owner, &abandoned_lock).unwrap();
        // Simulate a later editor after a publisher stopped mid-way.
        fs::write(top.join("two.txt"), "intervening edit\n").unwrap();
        let refusal = recover(top, &env).unwrap();
        assert_eq!(refusal["status"], "refused", "{refusal}");
        assert_eq!(refusal["paths"], json!(["two.txt"]));
        assert_eq!(git(top, &["rev-parse", "HEAD"]), head);
        assert_eq!(
            fs::read_to_string(top.join("two.txt")).unwrap(),
            "intervening edit\n"
        );
        assert!(journal.exists());
        assert!(!abandoned_lock.exists());
        assert!(!abandoned_owner.exists());

        fs::write(top.join("two.txt"), "old\n").unwrap();
        assert_eq!(recover(top, &env).unwrap()["status"], "landed");
        assert_eq!(git(top, &["rev-parse", "HEAD"]), commit);
        assert_eq!(git(top, &["status", "--porcelain"]), "");
        assert!(!journal.exists());
    }
}
