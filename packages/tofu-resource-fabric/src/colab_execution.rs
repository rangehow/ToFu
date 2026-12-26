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
        let Some(name) = input.name.as_ref() else {
            return Err("Missing normalized Colab input name.".into());
        };
        if !names.insert(name.clone()) {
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
    pub fn validate(&self) -> Result<(), String> {
        if valid_run_id(&self.id) {
            Ok(())
        } else {
            Err("Invalid Colab run ID.".into())
        }
    }

    pub fn session_id(&self) -> &str {
        // The provider's lowercase, DNS-label session IDs also namespace the task directory.
        &self.id
    }

    pub fn try_execution_id(&self) -> Result<String, String> {
        self.validate()?;
        Ok(format_uuid_v4_from_hex(&self.id.as_bytes()[5..]))
    }

    pub fn execution_id(&self) -> String {
        if let Some(hex) = self
            .id
            .strip_prefix("crun-")
            .filter(|_| valid_run_id(&self.id))
        {
            format_uuid_v4_from_hex(hex.as_bytes())
        } else {
            let fallback = tofu_bytes_util::sha256_hex(self.id.as_bytes());
            format_uuid_v4_from_hex(&fallback.as_bytes()[..32])
        }
    }

    fn try_root_expression(&self) -> Result<String, String> {
        root_expression(&self.id, self.shared_files).ok_or_else(|| "Invalid Colab run ID.".into())
    }

    pub fn try_cell(&self, source: &str) -> Result<String, String> {
        let root = self.try_root_expression()?;
        let source = serde_json::to_string(source)
            .map_err(|_| "Python source string could not be serialized.".to_owned())?;
        Ok(render_cell_script(&root, &source))
    }

    pub fn cell(&self, source: &str) -> String {
        match self.try_cell(source) {
            Ok(script) => script,
            Err(message) => {
                let msg = serde_json::to_string(&message)
                    .unwrap_or_else(|_| "\"Invalid Colab run ID.\"".into());
                format!("raise ValueError({msg})\n")
            }
        }
    }

    pub fn try_probe(&self) -> Result<String, String> {
        let root = self.try_root_expression()?;
        Ok(render_probe_script(&root))
    }

    pub fn probe(&self) -> String {
        match self.try_probe() {
            Ok(script) => script,
            Err(message) => {
                let msg = serde_json::to_string(&message)
                    .unwrap_or_else(|_| "\"Invalid Colab run ID.\"".into());
                format!("raise ValueError({msg})\n")
            }
        }
    }
}

fn format_uuid_v4_from_hex(hex32: &[u8]) -> String {
    let mut raw = [b'0'; 32];
    let n = hex32.len().min(32);
    raw[..n].copy_from_slice(&hex32[..n]);
    raw[12] = b'4';
    let nibble = if raw[16].is_ascii_digit() {
        raw[16] - b'0'
    } else if (b'a'..=b'f').contains(&raw[16]) {
        raw[16] - b'a' + 10
    } else if (b'A'..=b'F').contains(&raw[16]) {
        raw[16] - b'A' + 10
    } else {
        0
    };
    raw[16] = b"89ab"[(nibble & 3) as usize];
    let hex: String = raw.iter().map(|&b| b as char).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

fn render_cell_script(root: &str, source: &str) -> String {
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
"#
    )
}

fn render_probe_script(root: &str) -> String {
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
"#
    )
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
    let relative = serde_json::to_string(&remote_file_path(path)?)
        .map_err(|_| "Relative file path could not be serialized.".to_owned())?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_run(shared_files: bool) -> Run {
        Run {
            id: format!("crun-{}", "a".repeat(32)),
            owner: 7,
            conversation_id: "conv-1".into(),
            task_id: "task-1".into(),
            allocation_id: "alloc-1".into(),
            grant_id: "grant-1".into(),
            runtime: "gpu-t4".into(),
            code_sha256: "b".repeat(64),
            shared_files,
            result: None,
        }
    }

    #[test]
    fn run_id_validation_execution_uuid_and_shared_directory_paths() {
        let valid_id = format!("crun-{}", "0123456789abcdef".repeat(2));
        assert!(valid_run_id(&valid_id));
        assert_eq!(
            shared_directory(&valid_id),
            Some(format!("/content/tofu-runs/{valid_id}"))
        );

        for invalid in [
            "crun-short",
            &format!("crun-{}", "A".repeat(32)),
            &format!("other-{}", "a".repeat(32)),
            &format!("crun-{}", "g".repeat(32)),
        ] {
            assert!(!valid_run_id(invalid), "expected invalid: {invalid}");
            assert_eq!(shared_directory(invalid), None);
        }

        // execution_id formats a valid RFC 4122 v4 UUID (version nibble '4', variant in 8/9/a/b).
        let run = sample_run(true);
        assert_eq!(run.session_id(), run.id);
        let exec_id = run.execution_id();
        let parts: Vec<&str> = exec_id.split('-').collect();
        assert_eq!(parts.len(), 5);
        assert_eq!(
            [
                parts[0].len(),
                parts[1].len(),
                parts[2].len(),
                parts[3].len(),
                parts[4].len()
            ],
            [8, 4, 4, 4, 12]
        );
        assert!(parts[2].starts_with('4'));
        assert!(matches!(parts[3].as_bytes()[0], b'8' | b'9' | b'a' | b'b'));
    }

    #[test]
    fn input_and_remote_path_normalization_blocks_receipt_hidden_duplicates_and_dir_conflicts() {
        assert_eq!(file_path("./data/train.csv").unwrap(), "data/train.csv");
        assert!(file_path("").unwrap_err().contains("workspace-relative"));
        assert!(file_path("../secret").unwrap_err().contains("escapes"));
        assert!(remote_file_path(".receipt")
            .unwrap_err()
            .contains("reserved for the Colab run receipt"));
        assert!(remote_file_path(".receipt.tmp/x")
            .unwrap_err()
            .contains("reserved for the Colab run receipt"));

        // Valid inputs sort canonically by destination Colab name.
        let inputs = normalize_inputs(json!([
            {"path": "b/two.txt"},
            {"path": "a/one.txt", "name": "alpha/one.txt"}
        ]))
        .unwrap();
        assert_eq!(inputs[0].name.as_deref(), Some("alpha/one.txt"));
        assert_eq!(inputs[1].name.as_deref(), Some("b/two.txt"));

        // Hidden destination path rejected.
        let hidden =
            normalize_inputs(json!([{"path": "a.txt", "name": ".hidden/a.txt"}])).unwrap_err();
        assert!(hidden.contains("visible Colab name"));

        // Duplicate destination name rejected.
        let dup = normalize_inputs(json!([
            {"path": "a.txt", "name": "same.txt"},
            {"path": "b.txt", "name": "same.txt"}
        ]))
        .unwrap_err();
        assert!(dup.contains("same Colab name"));

        // File/directory prefix collision rejected.
        let prefix = normalize_inputs(json!([
            {"path": "a.txt", "name": "dir"},
            {"path": "b.txt", "name": "dir/sub.txt"}
        ]))
        .unwrap_err();
        assert!(prefix.contains("cannot also be a Colab destination directory"));
    }

    #[test]
    fn cell_probe_and_inspect_output_embed_safe_roots_and_validate_transfer_nonce() {
        let shared_run = sample_run(true);
        let cell = shared_run.cell("print(\"hi\")");
        assert!(cell.contains("/content/tofu-runs/crun-"));
        assert!(cell.contains("hashlib.file_digest"));
        assert!(cell.contains("finish(\"succeeded\")"));
        assert!(cell.contains("finish(\"failed\")"));

        let private_run = sample_run(false);
        let probe = private_run.probe();
        assert!(probe.contains("pathlib.Path.home() / \".tofu-colab\""));
        assert!(probe.contains("state in {\"failed\", \"succeeded\", \"running\"}"));

        let nonce = format!("transfer-{}", "f".repeat(32));
        let inspect = inspect_output(&shared_run.id, true, "out/model.bin", &nonce).unwrap();
        assert!(inspect.contains("O_NOFOLLOW"));
        assert!(inspect.contains(&nonce));
        assert!(inspect.contains("\"out/model.bin\""));

        assert_eq!(
            inspect_output(&shared_run.id, true, "out/model.bin", "bad-nonce").unwrap_err(),
            "Invalid Colab transfer ID."
        );
        assert_eq!(
            inspect_output("bad-run", true, "out/model.bin", &nonce).unwrap_err(),
            "Invalid Colab run ID."
        );
        assert!(inspect_output(&shared_run.id, true, ".receipt", &nonce)
            .unwrap_err()
            .contains("reserved"));
    }

    #[test]
    fn malformed_run_id_never_panics_and_fails_closed() {
        let mut bad = sample_run(true);
        bad.id = "bad".into();
        assert!(bad.validate().is_err());
        assert!(bad.try_execution_id().is_err());
        assert!(bad.try_cell("print(1)").is_err());
        assert!(bad.try_probe().is_err());
        // Legacy infallible methods never panic even on a malformed Run::id.
        let fallback_uuid = bad.execution_id();
        assert_eq!(fallback_uuid.len(), 36);
        assert!(bad.cell("print(1)").contains("raise ValueError"));
        assert!(bad.probe().contains("raise ValueError"));
    }
}
