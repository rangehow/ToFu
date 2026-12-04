//! Durable identities and the remote execution receipt for a single Colab cell.
//! This module builds provider code and projects evidence. It performs no I/O.

use serde::{Deserialize, Serialize};
use serde_json::Value;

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
    pub result: Option<RunResult>,
}

#[derive(Deserialize, Serialize)]
pub struct RunResult {
    pub state: Terminal,
    pub output: Option<Value>,
    pub kernel_closed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Terminal {
    Succeeded,
    Failed,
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

    pub fn cell(&self, source: &str) -> String {
        // Separate payload escaping from remote Python. The user supplies Python
        // for Colab; this wrapper only creates the directory and keeps its receipt.
        let source = serde_json::to_string(source).expect("Python source string serializes");
        format!(
            r#"def _tofu_colab_run():
    import os
    import pathlib
    root = pathlib.Path.home() / ".tofu-colab" / "{session}"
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
        exec(compile({source}, "<Tofu Colab task>", "exec"), globals())
    except BaseException:
        finish("failed")
        raise
    else:
        finish("succeeded")
_tofu_colab_run()
"#,
            session = self.session_id()
        )
    }

    pub fn probe(&self) -> String {
        format!(
            r#"def _tofu_colab_read_receipt():
    import pathlib
    receipt = pathlib.Path.home() / ".tofu-colab" / "{session}" / ".receipt"
    try:
        state = receipt.read_text(encoding="utf-8")
    except FileNotFoundError:
        state = "missing"
    print(state if state in {{"failed", "succeeded", "running"}} else "unknown")
_tofu_colab_read_receipt()
"#,
            session = self.session_id()
        )
    }
}
