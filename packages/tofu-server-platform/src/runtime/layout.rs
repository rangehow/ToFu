#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/runtime/runtime_layout.py`.

use crate::error::{RpcError, RpcResult};
use crate::runtime::util::{opt_str, req_str};
use serde_json::{json, Value};

pub const ARTIFACT_PREFIX: &str = ".tofu";
pub const ARTIFACT_GITIGNORE: &str = ".tofu*";

pub struct InstallStateEntry {
    pub prefix: &'static str,
    pub category: &'static str,
    pub tracked: bool,
    pub comment: &'static str,
}

pub const INSTALL_STATE: &[InstallStateEntry] = &[
    InstallStateEntry {
        prefix: "data/",
        category: "data",
        tracked: false,
        comment: "databases (*.db), per-project config, fetched-file staging",
    },
    InstallStateEntry {
        prefix: "logs/",
        category: "logs",
        tracked: false,
        comment: "application logs (contain queries / personal content)",
    },
    InstallStateEntry {
        prefix: "uploads/",
        category: "uploads",
        tracked: false,
        comment: "user-uploaded images",
    },
    InstallStateEntry {
        prefix: "outputs/",
        category: "output",
        tracked: false,
        comment: "eval / smoke-test output (transient)",
    },
    InstallStateEntry {
        prefix: "overleaf_cache/",
        category: "cache",
        tracked: false,
        comment: "fetched Overleaf projects (regenerable cache)",
    },
    InstallStateEntry {
        prefix: "lib/.project_sessions/",
        category: "data",
        tracked: false,
        comment: "per-project undo/redo history — <session>/modifications.json pre-image blobs of edited files (personal conversation content)",
    },
];

pub const VCS_BUILD_PREFIXES: &[&str] = &[
    ".git/",
    ".venv/",
    "venv/",
    "node_modules/",
    "__pycache__/",
    ".update_backup/",
];

fn default_runtime_state_prefixes() -> Vec<String> {
    let mut out = Vec::with_capacity(1 + INSTALL_STATE.len());
    out.push(".tofu/".to_string());
    for e in INSTALL_STATE {
        out.push(e.prefix.to_string());
    }
    out
}

fn default_overlay_skip_prefixes() -> Vec<String> {
    let mut out = default_runtime_state_prefixes();
    for p in VCS_BUILD_PREFIXES {
        out.push((*p).to_string());
    }
    out
}

fn normalize_rel(rel: &str) -> String {
    let replaced = rel.replace('\\', "/");
    match replaced.strip_prefix("./") {
        Some(rest) => rest.to_string(),
        None => replaced,
    }
}

fn has_agent_artifact_segment(rel: &str) -> bool {
    rel.split('/')
        .filter(|seg| !seg.is_empty())
        .any(|seg| seg == ARTIFACT_PREFIX || seg.starts_with(ARTIFACT_PREFIX))
}

fn matches_prefixes(rel: &str, prefixes: &[String]) -> bool {
    for p in prefixes {
        if let Some(dir) = p.strip_suffix('/') {
            let trimmed = dir.trim_end_matches('/');
            if rel == trimmed || rel.starts_with(p.as_str()) {
                return true;
            }
        } else if rel.starts_with(p.as_str()) {
            return true;
        }
    }
    false
}

fn extract_optional_prefixes(payload: &Value) -> Option<Vec<String>> {
    payload
        .get("prefixes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "runtime.layout.registry" => {
            let install_state: Vec<Value> = INSTALL_STATE
                .iter()
                .map(|e| json!([e.prefix, e.category, e.tracked, e.comment]))
                .collect();
            let runtime_prefixes = default_runtime_state_prefixes();
            let vcs_prefixes: Vec<&str> = VCS_BUILD_PREFIXES.to_vec();
            let overlay_prefixes = default_overlay_skip_prefixes();
            Ok(json!({
                "install_state": install_state,
                "runtime_state_prefixes": runtime_prefixes,
                "vcs_build_prefixes": vcs_prefixes,
                "overlay_skip_prefixes": overlay_prefixes,
                "artifact_gitignore": ARTIFACT_GITIGNORE,
            }))
        }
        "runtime.layout.is_runtime_state" => {
            let rel = normalize_rel(req_str(payload, "rel")?);
            if rel.is_empty() {
                return Ok(Value::Bool(false));
            }
            if has_agent_artifact_segment(&rel) {
                return Ok(Value::Bool(true));
            }
            let prefixes =
                extract_optional_prefixes(payload).unwrap_or_else(default_runtime_state_prefixes);
            Ok(Value::Bool(matches_prefixes(&rel, &prefixes)))
        }
        "runtime.layout.is_overlay_skipped" => {
            let rel = normalize_rel(req_str(payload, "rel")?);
            if rel.is_empty() {
                return Ok(Value::Bool(false));
            }
            if has_agent_artifact_segment(&rel) {
                return Ok(Value::Bool(true));
            }
            let prefixes =
                extract_optional_prefixes(payload).unwrap_or_else(default_overlay_skip_prefixes);
            Ok(Value::Bool(matches_prefixes(&rel, &prefixes)))
        }
        "runtime.layout.gitignore_lines" => {
            let entries: Vec<(String, String)> =
                if let Some(arr) = payload.get("install_state").and_then(Value::as_array) {
                    arr.iter()
                        .filter_map(|item| {
                            let pair = item.as_array()?;
                            let p = pair.first()?.as_str()?.to_string();
                            let c = pair.get(1)?.as_str()?.to_string();
                            Some((p, c))
                        })
                        .collect()
                } else {
                    INSTALL_STATE
                        .iter()
                        .map(|e| (e.prefix.to_string(), e.comment.to_string()))
                        .collect()
                };
            let artifact_glob =
                opt_str(payload, "artifact_gitignore").unwrap_or(ARTIFACT_GITIGNORE);
            let mut lines = Vec::with_capacity(entries.len() * 2 + 2);
            for (prefix, comment) in entries {
                lines.push(format!("# {comment}"));
                if prefix.ends_with('/') {
                    lines.push(prefix);
                } else {
                    lines.push(format!("{prefix}*"));
                }
            }
            lines.push(
                "# assistant memories / file-history / trash (any .tofu* artifact)".to_string(),
            );
            lines.push(artifact_glob.to_string());
            Ok(json!(lines))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown runtime.layout op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_registry_and_classification() {
        let reg = dispatch("runtime.layout.registry", &json!({})).unwrap();
        assert_eq!(
            reg["runtime_state_prefixes"],
            json!([
                ".tofu/",
                "data/",
                "logs/",
                "uploads/",
                "outputs/",
                "overleaf_cache/",
                "lib/.project_sessions/"
            ])
        );
        assert_eq!(
            dispatch(
                "runtime.layout.is_runtime_state",
                &json!({"rel": "./data/tofu.db"})
            )
            .unwrap(),
            json!(true)
        );
        assert_eq!(
            dispatch(
                "runtime.layout.is_runtime_state",
                &json!({"rel": ".git/config"})
            )
            .unwrap(),
            json!(false)
        );
        assert_eq!(
            dispatch(
                "runtime.layout.is_overlay_skipped",
                &json!({"rel": ".git/config"})
            )
            .unwrap(),
            json!(true)
        );
        // Custom neutered prefix list drops data/.
        assert_eq!(
            dispatch(
                "runtime.layout.is_runtime_state",
                &json!({"rel": "data/tofu.db", "prefixes": [".tofu/", "logs/"]})
            )
            .unwrap(),
            json!(false)
        );
    }
}
