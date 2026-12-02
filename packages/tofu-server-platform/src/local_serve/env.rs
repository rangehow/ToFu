#![forbid(unsafe_code)]
//! Pure-Rust isolated environment inspection, path resolution, launcher env,
//! and installer planning (`lib/local_serve/_env.py`).

use crate::local_serve::plan::find_engine_spec;
use serde_json::{json, Map, Value};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const OLLAMA_TARBALL_URL: &str =
    "https://github.com/ollama/ollama/releases/latest/download/ollama-linux-amd64.tar.gz";
const LLAMACPP_LATEST_API: &str = "https://api.github.com/repos/ggml-org/llama.cpp/releases/latest";

fn tail_chars(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    let start = chars.len().saturating_sub(max_chars);
    chars[start..].iter().collect()
}

pub fn check_disk_budget(
    engine: &str,
    disk_free: Option<&Value>,
    disk_probe_error: Option<&str>,
) -> Value {
    let Some(spec) = find_engine_spec(engine) else {
        return json!({"ok": false, "error": format!("未知引擎: {engine}")});
    };
    let mut out = Map::new();
    out.insert("ok".into(), Value::Bool(true));
    out.insert("need_bytes".into(), Value::from(spec.disk_need_bytes));
    out.insert(
        "free_bytes".into(),
        disk_free.cloned().unwrap_or(Value::Null),
    );
    if let Some(err) = disk_probe_error {
        out.insert("disk_probe_error".into(), Value::String(err.to_string()));
    }
    Value::Object(out)
}

pub fn find_llama_server_in_dir(env_dir: &Path) -> Option<String> {
    if !env_dir.is_dir() {
        return None;
    }
    let mut stack = vec![env_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut subdirs: Vec<PathBuf> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let is_dir = entry
                .file_type()
                .map(|ft| ft.is_dir())
                .unwrap_or_else(|_| path.is_dir());
            if is_dir {
                subdirs.push(path);
            } else if entry.file_name().to_str() == Some("llama-server") {
                return Some(path.to_string_lossy().into_owned());
            }
        }
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }
    None
}

pub fn engine_status(
    engine: &str,
    serve_root: &str,
    which_ollama: Option<&str>,
    which_llama_server: Option<&str>,
) -> Value {
    if find_engine_spec(engine).is_none() {
        return json!({"installed": false, "error": format!("未知引擎: {engine}")});
    }
    let env_dir = Path::new(serve_root).join("envs").join(engine);
    if matches!(engine, "vllm" | "sglang") {
        let exe = if engine == "vllm" { "vllm" } else { "python" };
        let binary = env_dir.join("bin").join(exe);
        let installed = binary.is_file();
        return json!({
            "installed": installed,
            "binary": binary.to_string_lossy(),
            "system": false,
        });
    }
    if engine == "ollama" {
        if let Some(found) = which_ollama.filter(|s| !s.is_empty()) {
            return json!({
                "installed": true,
                "binary": found,
                "system": true,
            });
        }
        let binary = env_dir.join("bin").join("ollama");
        return json!({
            "installed": binary.is_file(),
            "binary": binary.to_string_lossy(),
            "system": false,
        });
    }
    if let Some(found) = which_llama_server.filter(|s| !s.is_empty()) {
        return json!({
            "installed": true,
            "binary": found,
            "system": true,
        });
    }
    let binary = find_llama_server_in_dir(&env_dir);
    json!({
        "installed": binary.is_some(),
        "binary": binary,
        "system": false,
    })
}

pub fn resolve_launcher(binary: Option<&str>, argv: &[String]) -> Value {
    let Some(bin) = binary.filter(|s| !s.is_empty()) else {
        return json!(argv);
    };
    let mut out = Vec::with_capacity(argv.len().max(1));
    out.push(bin.to_string());
    if argv.len() > 1 {
        out.extend_from_slice(&argv[1..]);
    }
    json!(out)
}

pub fn launcher_env(engine: &str, base_env: &Map<String, Value>, status: &Value) -> Value {
    let mut env = base_env.clone();
    if engine == "llamacpp" {
        let binary = status.get("binary").and_then(Value::as_str).unwrap_or("");
        let is_system = status
            .get("system")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let lib_dir = Path::new(binary)
            .parent()
            .and_then(|p| p.to_str())
            .unwrap_or("");
        if !lib_dir.is_empty() && !is_system {
            let prev = env
                .get("LD_LIBRARY_PATH")
                .and_then(Value::as_str)
                .unwrap_or("");
            let next = if prev.is_empty() {
                lib_dir.to_string()
            } else {
                format!("{lib_dir}:{prev}")
            };
            env.insert("LD_LIBRARY_PATH".to_string(), Value::String(next));
        }
    }
    Value::Object(env)
}

pub fn uv_bootstrap_plan(serve_root: &str, which_uv: Option<&str>) -> Value {
    if let Some(found) = which_uv.filter(|s| !s.is_empty()) {
        return json!({"ready": true, "uv": found});
    }
    let tools = Path::new(serve_root).join("tools").join("uv-venv");
    let candidate = tools.join("bin").join("uv");
    let cand_str = candidate.to_string_lossy().into_owned();
    if candidate.is_file() {
        return json!({"ready": true, "uv": cand_str});
    }
    let tools_str = tools.to_string_lossy().into_owned();
    let pip_str = tools.join("bin").join("pip").to_string_lossy().into_owned();
    json!({
        "ready": false,
        "candidate": cand_str,
        "venv_cmd": ["python3", "-m", "venv", tools_str],
        "pip_cmd": [pip_str, "install", "uv"],
    })
}

pub fn uv_install_plan(engine: &str, uv: &str, serve_root: &str) -> Value {
    let Some(spec) = find_engine_spec(engine) else {
        return json!({"ok": false, "error": format!("未知引擎: {engine}")});
    };
    let env_dir = Path::new(serve_root).join("envs").join(engine);
    let python = env_dir.join("bin").join("python");
    let env_dir_str = env_dir.to_string_lossy().into_owned();
    let python_str = python.to_string_lossy().into_owned();
    let needs_venv = !python.is_file();
    let venv_cmd = vec![uv.to_string(), "venv".to_string(), env_dir_str.clone()];
    let mut pip_cmd = vec![
        uv.to_string(),
        "pip".to_string(),
        "install".to_string(),
        "--python".to_string(),
        python_str,
    ];
    for pkg in spec.packages {
        pip_cmd.push((*pkg).to_string());
    }
    for arg in spec.uv_args {
        pip_cmd.push((*arg).to_string());
    }
    json!({
        "ok": true,
        "env_dir": env_dir_str,
        "needs_venv": needs_venv,
        "venv_cmd": venv_cmd,
        "pip_cmd": pip_cmd,
        "display": spec.display,
    })
}

pub fn ollama_install_plan(serve_root: &str, which_ollama: Option<&str>) -> Value {
    if let Some(found) = which_ollama.filter(|s| !s.is_empty()) {
        return json!({
            "action": "system",
            "result": {"ok": true, "env_dir": null, "binary": found, "system": true},
        });
    }
    let env_dir = Path::new(serve_root).join("envs").join("ollama");
    let binary = env_dir.join("bin").join("ollama");
    let tmp_dir = Path::new(serve_root).join("tmp");
    let tarball = tmp_dir.join("ollama-linux-amd64.tar.gz");
    let needs_download = !binary.is_file();
    if needs_download {
        let _ = fs::create_dir_all(&tmp_dir);
        let _ = fs::create_dir_all(&env_dir);
    }
    json!({
        "action": "managed",
        "env_dir": env_dir.to_string_lossy(),
        "binary": binary.to_string_lossy(),
        "tarball": tarball.to_string_lossy(),
        "url": OLLAMA_TARBALL_URL,
        "needs_download": needs_download,
    })
}

pub fn llamacpp_install_plan(serve_root: &str, which_llama: Option<&str>) -> Value {
    let env_dir = Path::new(serve_root).join("envs").join("llamacpp");
    let binary = which_llama
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| find_llama_server_in_dir(&env_dir));
    let tmp_dir = Path::new(serve_root).join("tmp");
    let zip_path = tmp_dir.join("llamacpp.zip");
    if binary.is_none() {
        let _ = fs::create_dir_all(&tmp_dir);
        let _ = fs::create_dir_all(&env_dir);
    }
    json!({
        "env_dir": env_dir.to_string_lossy(),
        "binary": binary,
        "needs_download": binary.is_none(),
        "latest_api": LLAMACPP_LATEST_API,
        "zip_path": zip_path.to_string_lossy(),
    })
}

pub fn finalize_binary(engine: &str, env_dir: &str, binary: Option<&str>) -> Value {
    let resolved = if engine == "llamacpp" {
        binary
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| find_llama_server_in_dir(Path::new(env_dir)))
    } else {
        binary
            .filter(|s| !s.is_empty() && Path::new(s).is_file())
            .map(ToOwned::to_owned)
    };
    let Some(bin_path) = resolved else {
        let kind = if engine == "ollama" {
            "ollama_missing"
        } else {
            "llamacpp_missing"
        };
        return format_env_error(kind, engine, "");
    };
    #[cfg(unix)]
    {
        if let Ok(meta) = fs::metadata(&bin_path) {
            let mut perms = meta.permissions();
            perms.set_mode(perms.mode() | 0o100);
            let _ = fs::set_permissions(&bin_path, perms);
        }
    }
    json!({"ok": true, "env_dir": env_dir, "binary": bin_path})
}

pub fn select_llamacpp_asset(meta: &Value) -> Value {
    if let Some(assets) = meta.get("assets").and_then(Value::as_array) {
        for asset in assets {
            let name = asset.get("name").and_then(Value::as_str).unwrap_or("");
            if name.contains("-bin-ubuntu-x64") && name.contains(".zip") {
                if let Some(url) = asset
                    .get("browser_download_url")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let filename = url.rsplit('/').next().unwrap_or(url);
                    return json!({
                        "ok": true,
                        "url": url,
                        "filename": filename,
                    });
                }
            }
        }
    }
    json!({
        "ok": false,
        "error": "最新发布中没有 ubuntu-x64 预编译包；请手动安装 llama.cpp 后重试",
    })
}

pub fn format_env_error(kind: &str, engine: &str, detail: &str) -> Value {
    let display = find_engine_spec(engine)
        .map(|s| s.display)
        .unwrap_or(engine);
    let msg = match kind {
        "unknown_engine" => format!("未知引擎: {engine}"),
        "uv_missing" => {
            "无法准备 uv 安装器（PATH 无 uv，且自动引导失败）；请手动安装 uv 后重试".to_string()
        }
        "venv_failed" => format!("创建隔离环境失败: {}", tail_chars(detail, 400)),
        "pip_failed" => format!("{display} 安装失败: {}", tail_chars(detail, 600)),
        "install_exc" => format!("{display} 安装失败: {detail}"),
        "missing_binary" => format!("{display} 安装后仍找不到可执行文件"),
        "ollama_missing" => "Ollama 解包后未找到 bin/ollama".to_string(),
        "llamacpp_missing" => "llama.cpp 解包后未找到 llama-server".to_string(),
        "llamacpp_lookup" => format!("无法查询 llama.cpp 发布信息: {detail}"),
        _ => format!("{display} 安装失败: {detail}"),
    };
    json!({"ok": false, "error": msg})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_budget_and_launcher_env() {
        let ok = check_disk_budget("vllm", Some(&json!(0)), None);
        assert_eq!(ok["ok"], true);
        assert_eq!(ok["free_bytes"], 0);

        let err = check_disk_budget("vllm", None, Some("probe unavailable"));
        assert_eq!(err["ok"], true);
        assert!(err["free_bytes"].is_null());
        assert_eq!(err["disk_probe_error"], "probe unavailable");

        assert_eq!(check_disk_budget("nope", None, None)["ok"], false);

        let env = launcher_env(
            "llamacpp",
            &serde_json::from_value(json!({"LD_LIBRARY_PATH": "/existing"})).unwrap(),
            &json!({"binary": "/srv/envs/llamacpp/build/llama-server", "system": false}),
        );
        assert_eq!(env["LD_LIBRARY_PATH"], "/srv/envs/llamacpp/build:/existing");
    }

    #[test]
    fn select_llamacpp_asset_matches_ubuntu_zip() {
        let meta = json!({
            "assets": [
                {"name": "llama-b1-bin-macos.zip", "browser_download_url": "https://x/mac.zip"},
                {"name": "llama-b1-bin-ubuntu-x64.zip", "browser_download_url": "https://x/llama-b1-bin-ubuntu-x64.zip"}
            ]
        });
        let found = select_llamacpp_asset(&meta);
        assert_eq!(found["ok"], true);
        assert_eq!(found["filename"], "llama-b1-bin-ubuntu-x64.zip");

        let miss = select_llamacpp_asset(&json!({"assets": []}));
        assert_eq!(miss["ok"], false);
        assert!(miss["error"].as_str().unwrap().contains("预编译包"));
    }
}
