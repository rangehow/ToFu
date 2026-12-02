//! Pure-Rust Windows payload builder & NSIS wrapper helpers (`lib/desktop_dist/winbuilder.py`).

use std::fs::{self, File};
use std::path::Path;

use flate2::write::GzEncoder;
use flate2::Compression;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use url::Url;

use crate::desktop_dist::builder::{copy_dir_recursive, find_vendor_tofu_search_wheels};
use crate::desktop_dist::mirror::file_sha256;
use crate::desktop_dist::store::now_unix_f64;
use crate::desktop_dist::wintoolchain::GUEST_WINEPREFIX;
use crate::error::{OpsError, OpsResult};

const BUILD_EXTRAS: &[&str] = &[
    "pyinstaller",
    "pystray",
    "pillow",
    "psycopg2-binary",
    "pyautogui",
    "pyperclip",
    "psutil",
];

const ENV_ALLOW: &[&str] = &[
    "http_proxy",
    "https_proxy",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "no_proxy",
    "NO_PROXY",
    "WINEPREFIX",
    "HOME",
    "USER",
    "LANG",
    "LC_ALL",
    "TZ",
];

const NSI_PLACEHOLDERS: &[&str] = &[
    "@APP_VERSION@",
    "@PAYLOAD_DIR@",
    "@OUT_FILE@",
    "@ASSET_DIR@",
    "@ART_DIR@",
    "@APP_NAME@",
    "@APP_EXE@",
    "@INSTALL_DIR_NAME@",
];

const NUPKG_URL: &str = "https://www.nuget.org/api/v2/package/python/3.12.10";
const NUPKG_SHA256: &str = "0eb85c2dfccccf1b17352de4c397f69194035b7d37149eacc16f1147d93de3b8";
const TK_MSI_URL: &str = "https://www.python.org/ftp/python/3.12.10/amd64/tcltk.msi";
const TK_MSI_SHA256: &str = "55c96ffad69b1c834aa52e11b9ce41637a178ba6ad6607e83956044834276e2a";
const HOSTS_BEGIN: &str = "# TOFU-WINBUILD-HOSTS-BEGIN";
const HOSTS_END: &str = "# TOFU-WINBUILD-HOSTS-END";
const TOFUDB_WIN_TARGET: &str = "x86_64-pc-windows-gnu";

struct TargetSpec {
    app_dir: &'static str,
    exe: &'static str,
    payload_prefix: &'static str,
    residues: &'static [&'static str],
    app_name: &'static str,
    install_dir: &'static str,
    setup_prefix: &'static str,
    label: &'static str,
    kind: &'static str,
}

fn target_spec(target: &str) -> OpsResult<&'static TargetSpec> {
    static FULL: TargetSpec = TargetSpec {
        app_dir: "Tofu",
        exe: "Tofu.exe",
        payload_prefix: "payload",
        residues: &["data", "logs", "uploads", "project_sessions"],
        app_name: "Tofu",
        install_dir: "Tofu",
        setup_prefix: "Tofu-Setup",
        label: "Windows installer",
        kind: "full",
    };
    if target == "full" {
        Ok(&FULL)
    } else {
        Err(OpsError::key_error(format!("unknown target: {target}")))
    }
}

pub fn render_nsi_text(
    template_path: &Path,
    version: &str,
    payload_dir: &str,
    out_file: &str,
    target: &str,
    art_dir: &str,
) -> OpsResult<String> {
    let spec = target_spec(target)?;
    let raw = fs::read_to_string(template_path).map_err(|e| {
        OpsError::os_error(format!(
            "failed to read NSI template {}: {e}",
            template_path.display()
        ))
    })?;
    let asset_dir = Path::new(payload_dir)
        .join("_internal")
        .join("static")
        .join("icons");
    let asset_dir_str = asset_dir.to_string_lossy();
    let rendered = raw
        .replace("@APP_VERSION@", version)
        .replace("@PAYLOAD_DIR@", payload_dir)
        .replace("@OUT_FILE@", out_file)
        .replace("@ASSET_DIR@", &asset_dir_str)
        .replace("@ART_DIR@", art_dir)
        .replace("@APP_NAME@", spec.app_name)
        .replace("@APP_EXE@", spec.exe)
        .replace("@INSTALL_DIR_NAME@", spec.install_dir);

    let missing: Vec<&str> = NSI_PLACEHOLDERS
        .iter()
        .copied()
        .filter(|p| rendered.contains(p))
        .collect();
    if !missing.is_empty() {
        return Err(OpsError::runtime_error(format!(
            "NSI placeholders left unrendered: {missing:?}"
        )));
    }
    Ok(rendered)
}

pub fn op_deps_stamp(payload: &Value) -> OpsResult<Value> {
    let repo_root = payload
        .get("repo_root")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing repo_root"))?;
    let root = Path::new(repo_root);
    let mut h = Sha256::new();
    for name in ["requirements.txt", "tofu.spec"] {
        let data = fs::read(root.join(name))
            .map_err(|e| OpsError::os_error(format!("failed to read {name}: {e}")))?;
        h.update(&data);
    }
    h.update(BUILD_EXTRAS.join("\0").as_bytes());
    let hex_digest = hex::encode(h.finalize());
    Ok(Value::String(hex_digest[..16].to_owned()))
}

pub fn op_payload_path(payload: &Value) -> OpsResult<Value> {
    let payloads_dir = payload
        .get("payloads_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing payloads_dir"))?;
    let sha = payload.get("sha").and_then(Value::as_str).unwrap_or("");
    let stamp = payload.get("stamp").and_then(Value::as_str).unwrap_or("");
    let target = payload
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("full");
    let spec = target_spec(target)?;
    let short_sha: String = sha.chars().take(12).collect();
    let p = Path::new(payloads_dir).join(format!(
        "{}-{short_sha}-{stamp}.tar.gz",
        spec.payload_prefix
    ));
    let exists = p.is_file();
    Ok(json!({
        "path": p.to_string_lossy(),
        "exists": exists,
    }))
}

pub fn op_render_nsi(payload: &Value) -> OpsResult<Value> {
    let template_path = payload
        .get("template_path")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing template_path"))?;
    let version = payload.get("version").and_then(Value::as_str).unwrap_or("");
    let payload_dir = payload
        .get("payload_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let out_file = payload
        .get("out_file")
        .and_then(Value::as_str)
        .unwrap_or("");
    let target = payload
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("full");
    let art_dir = payload.get("art_dir").and_then(Value::as_str).unwrap_or("");

    let text = render_nsi_text(
        Path::new(template_path),
        version,
        payload_dir,
        out_file,
        target,
        art_dir,
    )?;
    Ok(Value::String(text))
}

pub fn op_wine_env(payload: &Value) -> OpsResult<Value> {
    let guest_wineprefix = payload
        .get("guest_wineprefix")
        .and_then(Value::as_str)
        .unwrap_or(GUEST_WINEPREFIX);
    let mut env = Map::new();
    if let Some(host_env) = payload.get("host_env").and_then(Value::as_object) {
        for (k, v) in host_env {
            if ENV_ALLOW.contains(&k.as_str()) {
                if let Some(s) = v.as_str() {
                    env.insert(k.clone(), Value::String(s.to_owned()));
                }
            }
        }
    }
    env.insert("WINEPREFIX".into(), json!(guest_wineprefix));
    env.insert("PATH".into(), json!("/usr/local/bin:/usr/bin:/bin"));
    if let Some(extra) = payload.get("extra").and_then(Value::as_object) {
        for (k, v) in extra {
            if let Some(s) = v.as_str() {
                env.insert(k.clone(), Value::String(s.to_owned()));
            }
        }
    }
    Ok(Value::Object(env))
}

pub fn op_wstep_prepare(payload: &Value) -> OpsResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let inner = payload.get("inner").and_then(Value::as_str).unwrap_or("");
    let cwd_z = payload
        .get("cwd_z")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let sentinel = payload
        .get("sentinel")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("TOFU_STEP_OK_{name}"));

    let full_inner = match cwd_z {
        Some(z) => format!("cd /d {z} && {inner}"),
        None => inner.to_owned(),
    };
    let cmd_str = format!("{full_inner} && echo {sentinel}");
    Ok(json!({
        "sentinel": sentinel,
        "cmd_str": cmd_str,
    }))
}

pub fn op_wstep_verify(payload: &Value) -> OpsResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let sentinel = payload
        .get("sentinel")
        .and_then(Value::as_str)
        .unwrap_or("");
    let stdout = payload.get("stdout").and_then(Value::as_str).unwrap_or("");
    if !stdout.contains(sentinel) {
        let chars: Vec<char> = stdout.chars().collect();
        let tail: String = if chars.len() > 300 {
            chars[chars.len() - 300..].iter().collect()
        } else {
            stdout.to_owned()
        };
        return Err(OpsError::runtime_error(format!(
            "wine step {name:?} failed (no sentinel; exit codes are unreliable under preloader-less wine). Log tail: {tail:?}"
        )));
    }
    Ok(json!({"ok": true}))
}

pub fn op_parse_pip_config(payload: &Value) -> OpsResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let mut index_url = String::new();
    let mut extra: Vec<String> = Vec::new();
    let mut trusted: Vec<String> = Vec::new();

    for line in text.lines() {
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim().rsplit(':').next().unwrap_or("");
        let val = raw_val.trim().trim_matches('\'').trim_matches('"');
        let vals: Vec<String> = val
            .split("\\n")
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        if key == "global.index-url" && !vals.is_empty() {
            index_url = vals[0].clone();
        } else if matches!(key, "install.extra-index-url" | "global.extra-index-url") {
            extra.extend(vals);
        } else if matches!(key, "install.trusted-host" | "global.trusted-host") {
            trusted.extend(vals);
        }
    }

    Ok(json!({
        "index_url": index_url,
        "extra": extra,
        "trusted": trusted,
    }))
}

pub fn op_pip_index_env(payload: &Value) -> OpsResult<Value> {
    let index_url = payload
        .get("index_url")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut extra: Vec<String> = payload
        .get("extra")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut trusted: Vec<String> = payload
        .get("trusted")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    if index_url.is_empty() {
        return Ok(json!({
            "fallback": true,
            "env": {"PIP_EXTRA_INDEX_URL": "https://pypi.org/simple"},
        }));
    }
    extra.push("https://pypi.org/simple".to_owned());
    trusted.push("pypi.org".to_owned());
    trusted.push("files.pythonhosted.org".to_owned());

    let mut env = Map::new();
    env.insert("PIP_INDEX_URL".into(), json!(index_url));
    if !extra.is_empty() {
        env.insert("PIP_EXTRA_INDEX_URL".into(), json!(extra.join(" ")));
    }
    if !trusted.is_empty() {
        env.insert("PIP_TRUSTED_HOST".into(), json!(trusted.join(" ")));
    }
    Ok(json!({
        "fallback": false,
        "extra_count": extra.len(),
        "env": Value::Object(env),
    }))
}

pub fn op_hosts_extract(payload: &Value) -> OpsResult<Value> {
    let index_url = payload
        .get("index_url")
        .and_then(Value::as_str)
        .unwrap_or("");
    let extra: Vec<&str> = payload
        .get("extra")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let mut urls: Vec<&str> = Vec::new();
    if !index_url.is_empty() {
        urls.push(index_url);
    }
    for u in extra {
        if !u.is_empty() {
            urls.push(u);
        }
    }
    if urls.is_empty() {
        urls = vec!["https://pypi.org/simple", "https://files.pythonhosted.org"];
    }

    let mut hosts = Vec::new();
    for u in urls {
        if let Ok(parsed) = Url::parse(u) {
            if let Some(host) = parsed.host_str() {
                if !host.is_empty() {
                    hosts.push(Value::String(host.to_owned()));
                }
            }
        }
    }
    Ok(Value::Array(hosts))
}

pub fn op_hosts_write(payload: &Value) -> OpsResult<Value> {
    let rootfs_dir = payload
        .get("rootfs_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing rootfs_dir"))?;
    let lines: Vec<&str> = payload
        .get("lines")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if lines.is_empty() {
        return Ok(json!({"written": false}));
    }
    let hosts_path = Path::new(rootfs_dir).join("etc").join("hosts");
    let content = fs::read_to_string(&hosts_path).unwrap_or_default();
    let pattern = format!(
        "(?s){}.*?{}\n?",
        regex::escape(HOSTS_BEGIN),
        regex::escape(HOSTS_END)
    );
    let re =
        Regex::new(&pattern).map_err(|e| OpsError::runtime_error(format!("regex error: {e}")))?;
    let stripped = re.replace_all(&content, "");
    let block = format!("{HOSTS_BEGIN}\n{}\n{HOSTS_END}\n", lines.join("\n"));
    let final_text = format!("{}\n{block}", stripped.trim_end_matches('\n'));
    if let Some(parent) = hosts_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(&hosts_path, final_text).map_err(|e| {
        OpsError::os_error(format!("failed to write {}: {e}", hosts_path.display()))
    })?;
    Ok(json!({"written": true}))
}

pub fn op_conda_tools_cmd(payload: &Value) -> OpsResult<Value> {
    let conda = payload
        .get("conda")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing conda"))?;
    let cache_dir = payload
        .get("cache_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing cache_dir"))?;
    let package = payload
        .get("package")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing package"))?;

    let prefix = Path::new(cache_dir).join("tools");
    let verb = if prefix.join("conda-meta").is_dir() {
        "install"
    } else {
        "create"
    };
    let cmd = format!(
        "{conda} {verb} -y -p {} -c conda-forge {package}",
        prefix.display()
    );
    Ok(json!({"cmd": cmd, "verb": verb}))
}

pub fn op_tofudb_prep(payload: &Value) -> OpsResult<Value> {
    let cache_dir = payload
        .get("cache_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing cache_dir"))?;
    let local_root = payload
        .get("local_root")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing local_root"))?;
    let cargo_home = payload
        .get("cargo_home")
        .and_then(Value::as_str)
        .unwrap_or("");
    let host_path = payload
        .get("host_path")
        .and_then(Value::as_str)
        .unwrap_or("");

    let tools_bin = Path::new(cache_dir).join("tools").join("bin");
    let missing_tools: Vec<Value> = ["zig", "cargo-zigbuild"]
        .iter()
        .filter(|pkg| !tools_bin.join(pkg).is_file())
        .map(|pkg| json!(pkg))
        .collect();

    let target_dir = Path::new(local_root).join("tofudb-target");
    let cargo_bin = Path::new(cargo_home).join("bin");
    let sep = if cfg!(windows) { ";" } else { ":" };
    let new_path = [
        tools_bin.to_string_lossy().into_owned(),
        cargo_bin.to_string_lossy().into_owned(),
        host_path.to_owned(),
    ]
    .join(sep);

    let mut env = match payload.get("inherited_env").and_then(Value::as_object) {
        Some(obj) => obj.clone(),
        None => Map::new(),
    };
    env.insert("PATH".into(), json!(new_path));
    env.insert(
        "CARGO_TARGET_DIR".into(),
        Value::String(target_dir.to_string_lossy().into_owned()),
    );
    env.insert(
        "CFLAGS_x86_64_pc_windows_gnu".into(),
        json!("-Wno-error=date-time"),
    );

    Ok(json!({
        "missing_tools": missing_tools,
        "env": Value::Object(env),
        "target": TOFUDB_WIN_TARGET,
    }))
}

pub fn op_tofudb_stage(payload: &Value) -> OpsResult<Value> {
    let local_root = payload
        .get("local_root")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing local_root"))?;
    let src = payload
        .get("src")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing src"))?;

    let built = Path::new(local_root)
        .join("tofudb-target")
        .join(TOFUDB_WIN_TARGET)
        .join("release")
        .join("tofu-db.exe");
    let dest_dir = Path::new(src)
        .join("packages")
        .join("tofu-db")
        .join("target")
        .join("release");
    fs::create_dir_all(&dest_dir)
        .map_err(|e| OpsError::os_error(format!("mkdir {}: {e}", dest_dir.display())))?;
    let dest = dest_dir.join("tofu-db.exe");
    fs::copy(&built, &dest).map_err(|e| {
        OpsError::os_error(format!(
            "copy {} -> {}: {e}",
            built.display(),
            dest.display()
        ))
    })?;
    Ok(json!({"dest": dest.to_string_lossy()}))
}

pub fn op_tk_check(payload: &Value) -> OpsResult<Value> {
    let rootfs_dir = payload
        .get("rootfs_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing rootfs_dir"))?;
    let cache_dir = payload
        .get("cache_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing cache_dir"))?;

    let tools = Path::new(rootfs_dir)
        .join("opt")
        .join("winpy")
        .join("tools");
    let markers = [
        tools.join("DLLs").join("_tkinter.pyd"),
        tools.join("Lib").join("tkinter"),
        tools.join("tcl"),
    ];
    let already_grafted = markers.iter().all(|m| m.exists());
    let msi = Path::new(cache_dir).join("python-tcltk.msi");
    let staging = Path::new(rootfs_dir).join("work").join("tcltk-graft");
    if !already_grafted {
        let _ = fs::remove_dir_all(&staging);
        fs::create_dir_all(&staging)
            .map_err(|e| OpsError::os_error(format!("mkdir {}: {e}", staging.display())))?;
    }
    Ok(json!({
        "already_grafted": already_grafted,
        "msi_path": msi.to_string_lossy(),
        "msi_exists": msi.is_file(),
        "msi_url": TK_MSI_URL,
        "msi_sha256": TK_MSI_SHA256,
        "staging_dir": staging.to_string_lossy(),
    }))
}

pub fn op_tk_graft(payload: &Value) -> OpsResult<Value> {
    let rootfs_dir = payload
        .get("rootfs_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing rootfs_dir"))?;
    let staging_dir = payload
        .get("staging_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing staging_dir"))?;

    let tools = Path::new(rootfs_dir)
        .join("opt")
        .join("winpy")
        .join("tools");
    let staging = Path::new(staging_dir);

    for name in ["_tkinter.pyd", "tcl86t.dll", "tk86t.dll", "zlib1.dll"] {
        let src = staging.join("DLLs").join(name);
        let dest = tools.join("DLLs").join(name);
        if src.is_file() && !dest.is_file() {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| OpsError::os_error(format!("mkdir {}: {e}", parent.display())))?;
            }
            fs::copy(&src, &dest)
                .map_err(|e| OpsError::os_error(format!("copy {}: {e}", dest.display())))?;
        }
    }

    for rel in ["Lib/tkinter", "tcl"] {
        let src = staging.join(rel);
        let dest = tools.join(rel);
        if src.is_dir() && !dest.is_dir() {
            copy_dir_recursive(&src, &dest)?;
        }
    }

    let markers = [
        tools.join("DLLs").join("_tkinter.pyd"),
        tools.join("Lib").join("tkinter"),
        tools.join("tcl"),
    ];
    let missing: Vec<String> = markers
        .iter()
        .filter(|m| !m.exists())
        .map(|m| m.to_string_lossy().into_owned())
        .collect();
    if !missing.is_empty() {
        return Err(OpsError::runtime_error(format!(
            "tcl/tk graft incomplete: {missing:?}"
        )));
    }
    let _ = fs::remove_dir_all(staging);
    Ok(json!({"grafted": true}))
}

pub fn op_tofu_search_source(payload: &Value) -> OpsResult<Value> {
    let repo_root = payload
        .get("repo_root")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing repo_root"))?;
    let workdir = payload
        .get("workdir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing workdir"))?;

    let root = Path::new(repo_root);
    let member = root.join("packages").join("tofu-search");
    if member.join("pyproject.toml").is_file() {
        let dest = Path::new(workdir).join("tofu-search");
        if !dest.join("pyproject.toml").is_file() {
            copy_dir_recursive(&member, &dest)?;
        }
        return Ok(Value::String(dest.to_string_lossy().into_owned()));
    }
    let wheels = find_vendor_tofu_search_wheels(root);
    if let Some(last) = wheels.last() {
        let fname = last.file_name().unwrap_or_default();
        let dest = Path::new(workdir).join(fname);
        fs::copy(last, &dest)
            .map_err(|e| OpsError::os_error(format!("copy wheel {}: {e}", dest.display())))?;
        return Ok(Value::String(dest.to_string_lossy().into_owned()));
    }
    Ok(Value::String("tofu-search".to_owned()))
}

pub fn op_smoke_finalize(payload: &Value) -> OpsResult<Value> {
    let dist = payload
        .get("dist")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing dist"))?;
    let workdir = payload
        .get("workdir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing workdir"))?;
    let target = payload
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("full");
    let stderr = payload.get("stderr").and_then(Value::as_str).unwrap_or("");
    let spec = target_spec(target)?;

    let err_re = Regex::new(r"Traceback \(most recent call last\)|ModuleNotFoundError|ImportError")
        .map_err(|e| OpsError::runtime_error(format!("regex error: {e}")))?;
    if err_re.is_match(stderr) {
        return Err(OpsError::runtime_error(
            "boot smoke stderr carries a traceback — see winbuild.log",
        ));
    }

    let app_dir = Path::new(dist).join(spec.app_dir);
    for residue in spec.residues {
        let p = app_dir.join(residue);
        if p.exists() {
            let _ = fs::remove_dir_all(&p);
        }
    }

    let staging = Path::new(workdir).join("staging");
    copy_dir_recursive(&app_dir, &staging.join(spec.app_dir))?;
    Ok(Value::String(staging.to_string_lossy().into_owned()))
}

pub fn op_compile_prepare(payload: &Value) -> OpsResult<Value> {
    let template_path = payload
        .get("template_path")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing template_path"))?;
    let payload_dir = payload
        .get("payload_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing payload_dir"))?;
    let version = payload.get("version").and_then(Value::as_str).unwrap_or("");
    let workdir = payload
        .get("workdir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing workdir"))?;
    let art_dir = payload.get("art_dir").and_then(Value::as_str).unwrap_or("");
    let target = payload
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("full");
    let spec = target_spec(target)?;

    if !Path::new(payload_dir).join(spec.exe).is_file() {
        return Err(OpsError::runtime_error(format!(
            "payload has no {}: {payload_dir}",
            spec.exe
        )));
    }
    let name = format!("{}-{version}-win64.exe", spec.setup_prefix);
    let out_file = Path::new(workdir).join(&name);
    let out_file_str = out_file.to_string_lossy().into_owned();
    let nsi = render_nsi_text(
        Path::new(template_path),
        version,
        payload_dir,
        &out_file_str,
        target,
        art_dir,
    )?;
    let script = Path::new(workdir).join("installer.nsi");
    fs::write(&script, nsi)
        .map_err(|e| OpsError::os_error(format!("failed to write {}: {e}", script.display())))?;
    Ok(json!({
        "name": name,
        "out_file": out_file_str,
        "script": script.to_string_lossy(),
    }))
}

pub fn op_verify_output(payload: &Value) -> OpsResult<Value> {
    let out_file = payload
        .get("out_file")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing out_file"))?;
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let p = Path::new(out_file);
    let size = fs::metadata(p)
        .map(|m| if m.is_file() { m.len() } else { 0 })
        .unwrap_or(0);
    if size == 0 {
        return Err(OpsError::runtime_error(format!(
            "makensis produced no {name}"
        )));
    }
    Ok(json!({"size": size}))
}

pub fn op_wrap_commit(payload: &Value) -> OpsResult<Value> {
    let out_file = payload
        .get("out_file")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing out_file"))?;
    let store_dir = payload
        .get("store_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing store_dir"))?;
    let version = payload.get("version").and_then(Value::as_str).unwrap_or("");
    let sha = payload.get("sha").and_then(Value::as_str).unwrap_or("");
    let target = payload
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("full");
    let spec = target_spec(target)?;

    let out_path = Path::new(out_file);
    let name = out_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| OpsError::value_error("invalid out_file"))?;
    let dest = Path::new(store_dir).join(name);
    fs::copy(out_path, &dest).map_err(|e| {
        OpsError::os_error(format!(
            "failed to copy installer to {}: {e}",
            dest.display()
        ))
    })?;
    let size = fs::metadata(&dest)
        .map_err(|e| OpsError::os_error(format!("stat failed: {e}")))?
        .len();
    let digest = file_sha256(&dest)?;

    Ok(json!({
        "dest": dest.to_string_lossy(),
        "entry": {
            "os": "windows",
            "arch": "x86_64",
            "label": spec.label,
            "filename": name,
            "size": size,
            "sha256": digest,
            "source": "built",
            "version": version,
            "kind": spec.kind,
            "fetched_at": now_unix_f64(),
            "git_sha": sha,
        },
    }))
}

pub fn op_cache_payload(payload: &Value) -> OpsResult<Value> {
    let staging = payload
        .get("staging")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing staging"))?;
    let dest = payload
        .get("dest")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing dest"))?;
    let target = payload
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("full");
    let spec = target_spec(target)?;

    let dest_path = Path::new(dest);
    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| OpsError::os_error(format!("mkdir {}: {e}", parent.display())))?;
    }
    let part_path = Path::new(&format!("{dest}.part")).to_path_buf();
    let src_dir = Path::new(staging).join(spec.app_dir);

    let pack_res: OpsResult<()> = (|| {
        let fh = File::create(&part_path).map_err(|e| {
            OpsError::os_error(format!("failed to create {}: {e}", part_path.display()))
        })?;
        let encoder = GzEncoder::new(fh, Compression::default());
        let mut tar_builder = tar::Builder::new(encoder);
        tar_builder.follow_symlinks(false);
        tar_builder
            .append_dir_all(spec.app_dir, &src_dir)
            .map_err(|e| OpsError::os_error(format!("tar pack failed: {e}")))?;
        let encoder = tar_builder
            .into_inner()
            .map_err(|e| OpsError::os_error(format!("tar finish failed: {e}")))?;
        let fh = encoder
            .finish()
            .map_err(|e| OpsError::os_error(format!("gzip finish failed: {e}")))?;
        fh.sync_all()
            .map_err(|e| OpsError::os_error(format!("fsync failed: {e}")))?;
        drop(fh);
        fs::rename(&part_path, dest_path)
            .map_err(|e| OpsError::os_error(format!("replace failed: {e}")))?;
        Ok(())
    })();

    if let Err(err) = pack_res {
        let _ = fs::remove_file(&part_path);
        return Err(err);
    }
    let size = fs::metadata(dest_path)
        .map_err(|e| OpsError::os_error(format!("stat failed: {e}")))?
        .len();
    Ok(json!({"dest": dest, "size": size}))
}

pub fn op_winpy_check(payload: &Value) -> OpsResult<Value> {
    let rootfs_dir = payload
        .get("rootfs_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing rootfs_dir"))?;
    let cache_dir = payload
        .get("cache_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing cache_dir"))?;
    let dest_dir = Path::new(rootfs_dir).join("opt").join("winpy");
    let exe = dest_dir.join("tools").join("python.exe");
    let nupkg = Path::new(cache_dir).join("python-nuget.nupkg");
    if !exe.is_file() {
        fs::create_dir_all(&dest_dir)
            .map_err(|e| OpsError::os_error(format!("mkdir {}: {e}", dest_dir.display())))?;
    }
    Ok(json!({
        "dest_dir": dest_dir.to_string_lossy(),
        "exe": exe.to_string_lossy(),
        "exe_exists": exe.is_file(),
        "nupkg": nupkg.to_string_lossy(),
        "nupkg_exists": nupkg.is_file(),
        "nupkg_url": NUPKG_URL,
        "nupkg_sha256": NUPKG_SHA256,
    }))
}

pub fn op_find_tool(payload: &Value) -> OpsResult<Value> {
    let cache_dir = payload
        .get("cache_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing cache_dir"))?;
    let tool = payload
        .get("tool")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing tool"))?;
    let exe = Path::new(cache_dir).join("tools").join("bin").join(tool);
    Ok(json!({
        "path": exe.to_string_lossy(),
        "exists": exe.is_file(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wine_env_scrubs_poison_and_keeps_allowlist() {
        let env = op_wine_env(&json!({
            "host_env": {
                "PIP_REQUIRE_VIRTUALENV": "1",
                "PYTHONPATH": "/bad",
                "CONDA_PREFIX": "/bad",
                "https_proxy": "http://proxy:8412",
                "PATH": "/host/bin"
            },
            "guest_wineprefix": "/tmp/tofu_win_tc_wineprefix"
        }))
        .unwrap();
        let obj = env.as_object().unwrap();
        assert!(!obj.contains_key("PIP_REQUIRE_VIRTUALENV"));
        assert!(!obj.contains_key("PYTHONPATH"));
        assert_eq!(obj["https_proxy"], "http://proxy:8412");
        assert_eq!(obj["PATH"], "/usr/local/bin:/usr/bin:/bin");
        assert_eq!(obj["WINEPREFIX"], "/tmp/tofu_win_tc_wineprefix");
    }

    #[test]
    fn pip_config_parsing_and_env_translation() {
        let parsed = op_parse_pip_config(&json!({
            "text": "global.index-url='http://pip.corp.example/simple/'\ninstall.extra-index-url='\\nhttp://pypi.corp.example/simple/'\ninstall.trusted-host='\\npip.corp.example\\npypi.corp.example'\n"
        }))
        .unwrap();
        assert_eq!(parsed["index_url"], "http://pip.corp.example/simple/");
        let env_res = op_pip_index_env(&parsed).unwrap();
        assert_eq!(
            env_res["env"]["PIP_EXTRA_INDEX_URL"],
            "http://pypi.corp.example/simple/ https://pypi.org/simple"
        );
        assert_eq!(
            env_res["env"]["PIP_TRUSTED_HOST"],
            "pip.corp.example pypi.corp.example pypi.org files.pythonhosted.org"
        );
    }

    #[test]
    fn wstep_sentinel_protocol() {
        let prep = op_wstep_prepare(&json!({
            "name": "demo",
            "inner": "python -m pip install x",
            "cwd_z": "Z:\\some\\dir"
        }))
        .unwrap();
        assert_eq!(
            prep["cmd_str"],
            "cd /d Z:\\some\\dir && python -m pip install x && echo TOFU_STEP_OK_demo"
        );
        assert!(op_wstep_verify(&json!({
            "name": "demo",
            "sentinel": "TOFU_STEP_OK_demo",
            "stdout": "boom happened"
        }))
        .is_err());
        assert!(op_wstep_verify(&json!({
            "name": "demo",
            "sentinel": "TOFU_STEP_OK_demo",
            "stdout": "ok\nTOFU_STEP_OK_demo\n"
        }))
        .is_ok());
    }

    #[test]
    fn hosts_extract_and_write_are_idempotent() {
        let hosts = op_hosts_extract(&json!({
            "index_url": "http://pip.corp.example/simple/",
            "extra": ["http://pypi.corp.example/simple/"]
        }))
        .unwrap();
        assert_eq!(hosts, json!(["pip.corp.example", "pypi.corp.example"]));

        let fallback = op_hosts_extract(&json!({"index_url": "", "extra": []})).unwrap();
        assert_eq!(fallback, json!(["pypi.org", "files.pythonhosted.org"]));

        let dir = std::env::temp_dir().join(format!("tofu_wb_hosts_test_{}", std::process::id()));
        let etc = dir.join("etc");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&etc).unwrap();
        fs::write(etc.join("hosts"), "127.0.0.1 localhost\n").unwrap();
        let payload = json!({
            "rootfs_dir": dir.to_string_lossy(),
            "lines": ["10.0.0.9\tpip.corp.example"]
        });
        op_hosts_write(&payload).unwrap();
        op_hosts_write(&payload).unwrap();
        let text = fs::read_to_string(etc.join("hosts")).unwrap();
        assert!(text.contains("127.0.0.1 localhost"));
        assert_eq!(text.matches(HOSTS_BEGIN).count(), 1);
        assert_eq!(text.matches("10.0.0.9\tpip.corp.example").count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
