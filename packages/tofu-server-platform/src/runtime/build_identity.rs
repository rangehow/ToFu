#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/runtime/build_identity.py`.

use crate::error::{RpcError, RpcResult};
use crate::runtime::util::{map_io_error, opt_str, req_str};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

const MAX_REVISION_CHARS: usize = 64;

fn clean_revision(value: Option<&str>) -> String {
    let text = value.unwrap_or("").trim();
    if text.is_empty() || text.chars().count() > MAX_REVISION_CHARS {
        String::new()
    } else {
        text.to_string()
    }
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "runtime.build_identity.clean_revision" => {
            Ok(Value::String(clean_revision(opt_str(payload, "value"))))
        }
        "runtime.build_identity.resolve_precedence" => resolve_precedence(payload),
        "runtime.build_identity.checkout_revision" => checkout_revision(payload),
        "runtime.build_identity.write_revision" => write_revision(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown runtime.build_identity op: {op}"
        ))),
    }
}

fn resolve_precedence(payload: &Value) -> RpcResult<Value> {
    if let Some(base) = opt_str(payload, "meipass").filter(|s| !s.is_empty()) {
        if let Ok(text) = fs::read_to_string(Path::new(base).join("BUILD_REVISION")) {
            let bundled = clean_revision(Some(&text));
            if !bundled.is_empty() {
                return Ok(json!({
                    "revision": bundled,
                    "needs_checkout": false,
                }));
            }
        }
    }
    let declared = clean_revision(opt_str(payload, "env_revision"));
    if !declared.is_empty() {
        return Ok(json!({
            "revision": declared,
            "needs_checkout": false,
        }));
    }
    Ok(json!({
        "revision": "",
        "needs_checkout": true,
    }))
}

fn checkout_revision(payload: &Value) -> RpcResult<Value> {
    let root = req_str(payload, "root")?;
    let output = Command::new("git")
        .args(["-C", root, "rev-parse", "HEAD"])
        .stdin(Stdio::null())
        .output();
    match output {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            Ok(Value::String(clean_revision(Some(&stdout))))
        }
        _ => Ok(Value::String(String::new())),
    }
}

fn write_revision(payload: &Value) -> RpcResult<Value> {
    let root = req_str(payload, "root")?;
    let revision = opt_str(payload, "revision");
    let path = Path::new(root).join("BUILD_REVISION");
    let content = format!("{}\n", clean_revision(revision));
    fs::write(&path, content)
        .map_err(|e| map_io_error(&e, &format!("write {}", path.display())))?;
    Ok(Value::String(path.to_string_lossy().into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::util::random_hex;

    #[test]
    fn precedence_prefers_bundled_marker_over_env_then_requests_checkout() {
        let dir = std::env::temp_dir().join(format!("tofu-bi-test-{}", random_hex(6).unwrap()));
        fs::create_dir_all(&dir).unwrap();
        let written = dispatch(
            "runtime.build_identity.write_revision",
            &json!({"root": dir.to_string_lossy(), "revision": "abc123\n"}),
        )
        .unwrap();
        assert_eq!(
            written.as_str().unwrap(),
            dir.join("BUILD_REVISION").to_string_lossy()
        );
        assert_eq!(
            fs::read_to_string(dir.join("BUILD_REVISION")).unwrap(),
            "abc123\n"
        );

        let r1 = resolve_precedence(&json!({
            "meipass": dir.to_string_lossy(),
            "env_revision": "env456",
        }))
        .unwrap();
        assert_eq!(r1, json!({"revision": "abc123", "needs_checkout": false}));

        let r2 = resolve_precedence(&json!({
            "meipass": "",
            "env_revision": "env456",
        }))
        .unwrap();
        assert_eq!(r2, json!({"revision": "env456", "needs_checkout": false}));

        let r3 = resolve_precedence(&json!({})).unwrap();
        assert_eq!(r3, json!({"revision": "", "needs_checkout": true}));

        let _ = fs::remove_dir_all(&dir);
    }
}
