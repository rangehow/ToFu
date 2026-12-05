//! Durable identities and the remote execution receipt for a single Colab cell.
//! This module builds provider code and projects evidence. It performs no I/O.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

pub const NAMESPACE: &str = "resource_fabric.colab.run.v1";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub id: String,
    pub owner: u64,
    pub conversation_id: String,
    pub task_id: String,
    pub allocation_id: String,
    pub grant_id: String,
    pub runtime: String,
    pub code_sha256: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub shared_files: bool,
    pub result: Option<RunResult>,
}

#[derive(Deserialize, Serialize)]
pub struct RunResult {
    pub state: Terminal,
    pub output: Option<Value>,
    pub kernel_closed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<FileReceipt>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Terminal {
    Succeeded,
    Failed,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileReceipt {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InputFile {
    pub path: String,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DownloadFile {
    pub path: String,
    pub to: String,
}

pub fn file_path(raw: &str) -> Result<String, String> {
    let path = crate::path::normalize_relative(raw).map_err(|error| error.to_string())?;
    if path.is_empty() || path.chars().any(char::is_control) {
        return Err("Use a workspace-relative file name.".into());
    }
    Ok(path)
}

pub fn remote_file_path(raw: &str) -> Result<String, String> {
    let path = file_path(raw)?;
    if matches!(path.split('/').next(), Some(".receipt" | ".receipt.tmp")) {
        return Err("That path is reserved for the Colab run receipt.".into());
    }
    Ok(path)
}

impl InputFile {
    pub fn normalize(&mut self) -> Result<(), String> {
        self.path = file_path(&self.path)?;
        let name = remote_file_path(self.name.as_deref().unwrap_or(&self.path))?;
        // Jupyter's default Contents API blocks hidden input paths.
        if name.split('/').any(|part| part.starts_with('.')) {
            return Err("Choose a visible Colab name for this input.".into());
        }
        self.name = Some(name);
        Ok(())
    }
}

pub fn normalize_inputs(value: Value) -> Result<Vec<InputFile>, String> {
    let mut inputs: Vec<InputFile> = serde_json::from_value(value)
        .map_err(|_| "Supply inputs as a list of Home paths with optional Colab names.")?;
    let mut names = BTreeSet::new();
    for input in &mut inputs {
        input.normalize()?;
        if !names.insert(input.name.as_ref().expect("normalized input").clone()) {
            return Err("Two inputs use the same Colab name.".into());
        }
    }
    for name in &names {
        if name
            .match_indices('/')
            .any(|(index, _)| names.contains(&name[..index]))
        {
            return Err("An input file cannot also be a Colab destination directory.".into());
        }
    }
    inputs.sort_unstable_by(|first, second| first.name.cmp(&second.name));
    Ok(inputs)
}

pub fn shared_directory(run_id: &str) -> Option<String> {
    valid_run_id(run_id).then(|| format!("/content/tofu-runs/{run_id}"))
}

pub fn valid_run_id(id: &str) -> bool {
    id.strip_prefix("crun-").is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    })
}

impl Run {
    pub fn session_id(&self) -> &str {
        // The provider's lowercase, DNS-label session IDs also namespace the task directory.
        &self.id
    }

    pub fn execution_id(&self) -> String {
        let mut raw = self.id[5..].as_bytes().to_vec();
        raw[12] = b'4';
        let nibble = if raw[16].is_ascii_digit() {
            raw[16] - b'0'
        } else {
            raw[16] - b'a' + 10
        };
        raw[16] = b"89ab"[(nibble & 3) as usize];
        let hex = String::from_utf8(raw).expect("validated receipt ID");
        format!(
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        )
    }

    fn root_expression(&self) -> String {
        root_expression(&self.id, self.shared_files).expect("validated receipt ID")
    }

    pub fn cell(&self, source: &str) -> String {
        // Separate payload escaping from remote Python. The user supplies Python
        // for Colab; this wrapper only creates the directory and keeps its receipt.
        let source = serde_json::to_string(source).expect("Python source string serializes");
        format!(
            r#"def _tofu_colab_run():
    import os
    import pathlib
    root = {root}
    root.mkdir(parents=True, exist_ok=True)
    receipt = root / ".receipt"
    with receipt.open("x", encoding="utf-8") as started:
        started.write("running")
        started.flush()
        os.fsync(started.fileno())
    def finish(status):
        temporary = root / ".receipt.tmp"
        temporary.write_text(status, encoding="utf-8")
        temporary.replace(receipt)
    os.chdir(root)
    try:
        import hashlib
        for item in globals().pop("_tofu_colab_inputs", []):
            file = (root / item["path"]).resolve(strict=True)
            if not file.is_relative_to(root.resolve()):
                raise ValueError("A Colab input escaped its run directory.")
            with file.open("rb") as stream:
                digest = hashlib.file_digest(stream, "sha256").hexdigest()
            if digest != item["sha256"]:
                raise ValueError("A Colab input did not match its Home checksum.")
        exec(compile({source}, "<Tofu Colab task>", "exec"), globals())
    except BaseException:
        finish("failed")
        raise
    else:
        finish("succeeded")
_tofu_colab_run()
"#,
            root = self.root_expression()
        )
    }

    pub fn probe(&self) -> String {
        format!(
            r#"def _tofu_colab_read_receipt():
    import pathlib
    receipt = {root} / ".receipt"
    try:
        state = receipt.read_text(encoding="utf-8")
    except FileNotFoundError:
        state = "missing"
    print(state if state in {{"failed", "succeeded", "running"}} else "unknown")
_tofu_colab_read_receipt()
"#,
            root = self.root_expression()
        )
    }
}

fn root_expression(run_id: &str, shared_files: bool) -> Option<String> {
    let shared = shared_directory(run_id)?;
    Some(if shared_files {
        format!("pathlib.Path({shared:?})")
    } else {
        format!("pathlib.Path.home() / \".tofu-colab\" / {run_id:?}")
    })
}

/// Verify a regular output relative to a run. Old and hidden outputs are
/// snapshotted to a visible, unique proxy path while their digests are read.
pub fn inspect_output(
    run_id: &str,
    shared_files: bool,
    path: &str,
    snapshot: &str,
) -> Result<String, String> {
    if !snapshot.strip_prefix("transfer-").is_some_and(|nonce| {
        nonce.len() == 32
            && nonce
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }) {
        return Err("Invalid Colab transfer ID.".into());
    }
    let root = root_expression(run_id, shared_files).ok_or("Invalid Colab run ID.")?;
    let relative =
        serde_json::to_string(&remote_file_path(path)?).expect("relative file path serializes");
    let visible = if shared_files { "True" } else { "False" };
    Ok(format!(
        r#"def _tofu_colab_inspect_output():
    import hashlib
    import json
    import os
    import pathlib
    import shutil
    import stat
    root = {root}
    if root.resolve(strict=True) != root:
        raise ValueError("The Colab run directory no longer has its original path.")
    path = root / {relative}
    if path.resolve(strict=True) != path:
        raise ValueError("The Colab output must be a file at its original path.")
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as stream:
        if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
            raise ValueError("The Colab output is not a regular file.")
        temporary = not {visible} or any(part.startswith(".") for part in path.parts)
        if temporary:
            staging = pathlib.Path("/content/tofu-transfer")
            staging.mkdir(exist_ok=True)
            if staging.resolve(strict=True) != staging:
                raise ValueError("The Colab staging directory is unavailable.")
            path = staging / "{snapshot}"
            with path.open("xb") as final:
                shutil.copyfileobj(stream, final)
            with path.open("rb") as final:
                digest = hashlib.file_digest(final, "sha256").hexdigest()
                length = os.fstat(final.fileno()).st_size
        else:
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
            length = os.fstat(stream.fileno()).st_size
    print(json.dumps({{"receipt":{{"path":str(path).lstrip("/"),"bytes":length,"sha256":digest}},"temporary":temporary}}))
_tofu_colab_inspect_output()
"#
    ))
}
