//! Pure-Rust userspace Wine toolchain helpers (`lib/desktop_dist/wintoolchain.py`).

use std::fs;
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Value};

use crate::desktop_dist::mirror::file_sha256;
use crate::error::{OpsError, OpsResult};

pub const PROOT_URL: &str = "https://proot.gitlab.io/proot/bin/proot";
pub const PROOT_SHA256: &str = "90375de3807212b8f948ff98ed66020f7c9cf7ea447c8734f1af02a2643c8d26";
pub const UBUNTU_BASE_URL: &str =
    "https://cdimage.ubuntu.com/ubuntu-base/releases/24.04/release/ubuntu-base-24.04.3-base-amd64.tar.gz";
pub const UBUNTU_BASE_SHA256: &str =
    "6bc2cde3930ad088b3bb46fa45279e96d25bc3810f209850ecbe4722711874f9";
pub const WINE_URL: &str =
    "https://github.com/Kron4ek/Wine-Builds/releases/download/11.14/wine-11.14-amd64.tar.xz";
pub const WINE_SHA256: &str = "0c1082b9c1b2ab0a85645ed3c83191dd60b557b28169733546d81fe599ad88b3";
pub const APT_PACKAGES: &[&str] = &[
    "libfreetype6",
    "libpng16-16t64",
    "libx11-6",
    "libxext6",
    "libxcb1",
    "libxrandr2",
    "libxi6",
    "libxcursor1",
    "libxinerama1",
    "libgl1",
    "libglib2.0-0t64",
    "libasound2t64",
    "libfontconfig1",
    "unzip",
];

pub const APT_KEY_ANCHOR: &str = "create_new_keyring() { if [ ! -r \"$FORCED_KEYRING\" ]; then TRUSTEDFILE='/dev/null'; FORCED_KEYRING=\"$TRUSTEDFILE\"; fi; }";
pub const APT_KEY_PATCHED: &str = "create_new_keyring() { true; }  # TOFU-TOOLCHAIN-PATCH: container seccomp blocks access(2) (ENOSYS); dash [ -r ] misfires -> forced keyring rewritten to /dev/null -> apt NO_PUBKEY";
pub const APT_KEY_MARKER: &str = "TOFU-TOOLCHAIN-PATCH";
pub const PROOT_BINDS: &[&str] = &["/dev", "/proc", "/sys"];
pub const GUEST_WINEPREFIX: &str = "/tmp/tofu_win_tc_wineprefix";
const PRELOADER_ARCHES: &[&str] = &["i386-unix", "x86_64-unix"];

/// Lexical absolute path normalization matching Python `os.path.abspath`.
fn lexical_abspath(raw: &str, cwd: Option<&str>) -> PathBuf {
    let p = Path::new(raw);
    let base = if p.is_absolute() {
        p.to_path_buf()
    } else if let Some(c) = cwd {
        Path::new(c).join(p)
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(p)
    };
    let mut out = PathBuf::new();
    for comp in base.components() {
        match comp {
            Component::Prefix(pref) => out.push(pref.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match fs::metadata(path) {
        Ok(m) => m.is_file() && (m.permissions().mode() & 0o111) != 0,
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

pub fn apt_key_is_patched(rootfs_dir: &str) -> bool {
    let path = Path::new(rootfs_dir)
        .join("usr")
        .join("bin")
        .join("apt-key");
    fs::read_to_string(path).is_ok_and(|s| s.contains(APT_KEY_MARKER))
}

pub fn preloaders_present(wine_tree: &str) -> bool {
    PRELOADER_ARCHES.iter().any(|arch| {
        Path::new(wine_tree)
            .join("lib")
            .join("wine")
            .join(arch)
            .join("wine-preloader")
            .is_file()
    })
}

pub fn op_guest_z(payload: &Value) -> OpsResult<Value> {
    let rootfs_raw = payload
        .get("rootfs_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing rootfs_dir"))?;
    let host_path = payload
        .get("host_path")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing host_path"))?;
    let cwd = payload.get("cwd").and_then(Value::as_str);

    let rootfs = lexical_abspath(rootfs_raw, cwd);
    let ap = lexical_abspath(host_path, cwd);

    let Ok(rel) = ap.strip_prefix(&rootfs) else {
        return Err(OpsError::value_error(format!(
            "{host_path} is outside the guest rootfs ({}) — wine cannot reach it",
            rootfs.display()
        )));
    };
    if rel.as_os_str().is_empty() {
        return Ok(Value::String("Z:".to_owned()));
    }
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    Ok(Value::String(format!("Z:\\{}", parts.join("\\"))))
}

pub fn op_is_provisioned(payload: &Value) -> OpsResult<Value> {
    let cache_dir = payload
        .get("cache_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rootfs_dir = payload
        .get("rootfs_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let wine_dir = payload
        .get("wine_dir")
        .and_then(Value::as_str)
        .unwrap_or("");

    let ok = is_executable(&Path::new(cache_dir).join("proot"))
        && Path::new(rootfs_dir)
            .join("usr")
            .join("bin")
            .join("sh")
            .is_file()
        && apt_key_is_patched(rootfs_dir)
        && Path::new(wine_dir).join("bin").join("wine").is_file()
        && !preloaders_present(wine_dir);
    Ok(Value::Bool(ok))
}

pub fn op_apt_key_patched(payload: &Value) -> OpsResult<Value> {
    let rootfs_dir = payload
        .get("rootfs_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(Value::Bool(apt_key_is_patched(rootfs_dir)))
}

pub fn op_patch_apt_key(payload: &Value) -> OpsResult<Value> {
    let path = payload
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing path"))?;
    let src = fs::read_to_string(path)
        .map_err(|e| OpsError::os_error(format!("failed to read {path}: {e}")))?;
    if src.contains(APT_KEY_MARKER) {
        return Ok(json!({"patched": false}));
    }
    if !src.contains(APT_KEY_ANCHOR) {
        return Err(OpsError::runtime_error(
            "apt-key anchor missing (version drift) — the seccomp workaround needs re-pointing, not skipping",
        ));
    }
    let updated = src.replace(APT_KEY_ANCHOR, APT_KEY_PATCHED);
    fs::write(path, updated)
        .map_err(|e| OpsError::os_error(format!("failed to write {path}: {e}")))?;
    Ok(json!({"patched": true}))
}

pub fn op_preloaders_present(payload: &Value) -> OpsResult<Value> {
    let wine_tree = payload
        .get("wine_tree")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(Value::Bool(preloaders_present(wine_tree)))
}

pub fn op_strip_preloaders(payload: &Value) -> OpsResult<Value> {
    let wine_tree = payload
        .get("wine_tree")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut disabled = Vec::new();
    for arch in PRELOADER_ARCHES {
        let p = Path::new(wine_tree)
            .join("lib")
            .join("wine")
            .join(arch)
            .join("wine-preloader");
        if p.is_file() {
            let bak = PathBuf::from(format!("{}.bak", p.to_string_lossy()));
            fs::rename(&p, &bak).map_err(|e| {
                OpsError::os_error(format!("failed to rename {}: {e}", p.display()))
            })?;
            disabled.push(Value::String(p.to_string_lossy().into_owned()));
        }
    }
    Ok(json!({"disabled": disabled}))
}

pub fn op_guest_proot_argv(payload: &Value) -> OpsResult<Value> {
    let cache_dir = payload
        .get("cache_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rootfs_dir = payload
        .get("rootfs_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let fake_root = payload
        .get("fake_root")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut argv = vec![Path::new(cache_dir)
        .join("proot")
        .to_string_lossy()
        .into_owned()];
    if fake_root {
        argv.push("-0".to_owned());
    }
    argv.push("-r".to_owned());
    argv.push(rootfs_dir.to_owned());
    for b in PROOT_BINDS {
        argv.push("-b".to_owned());
        argv.push((*b).to_owned());
    }
    argv.push("-b".to_owned());
    argv.push("/etc/resolv.conf".to_owned());
    Ok(json!(argv))
}

pub fn op_wineprefix_host_sides(payload: &Value) -> OpsResult<Value> {
    let rootfs_dir = payload
        .get("rootfs_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut translated = PathBuf::from(rootfs_dir);
    for seg in GUEST_WINEPREFIX.trim_start_matches('/').split('/') {
        translated.push(seg);
    }
    Ok(json!([translated.to_string_lossy(), GUEST_WINEPREFIX,]))
}

pub fn op_smoke_verdict(payload: &Value) -> OpsResult<Value> {
    let text = payload.get("stdout").and_then(Value::as_str).unwrap_or("");
    if !text.contains("wine-") {
        return Err(OpsError::runtime_error(format!(
            "wine smoke failed — no version in: {text:?}"
        )));
    }
    let last_line = text.trim().lines().last().unwrap_or("").to_owned();
    Ok(Value::String(last_line))
}

pub fn op_verify_and_commit(payload: &Value) -> OpsResult<Value> {
    let part_path = payload
        .get("part_path")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing part_path"))?;
    let dest_path = payload
        .get("dest_path")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing dest_path"))?;
    let expected = payload
        .get("expected_sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing expected_sha256"))?;
    let url = payload.get("url").and_then(Value::as_str).unwrap_or("");

    let actual = file_sha256(Path::new(part_path))?;
    if actual != expected {
        let _ = fs::remove_file(part_path);
        let got_prefix = &actual[..actual.len().min(16)];
        let exp_prefix = &expected[..expected.len().min(16)];
        return Err(OpsError::runtime_error(format!(
            "sha256 mismatch for {url}: got {got_prefix}…, pinned {exp_prefix}…"
        )));
    }
    fs::rename(part_path, dest_path)
        .map_err(|e| OpsError::os_error(format!("failed to replace {dest_path}: {e}")))?;
    Ok(json!({"sha256": actual}))
}

pub fn op_stage_plan(payload: &Value) -> OpsResult<Value> {
    let cache_dir = payload
        .get("cache_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let local_root = payload
        .get("local_root")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rootfs_dir = payload
        .get("rootfs_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let wine_dir = payload
        .get("wine_dir")
        .and_then(Value::as_str)
        .unwrap_or("");

    let proot_dest = Path::new(cache_dir).join("proot");
    let rootfs_sh = Path::new(rootfs_dir).join("usr").join("bin").join("sh");
    let ubuntu_tarball = Path::new(cache_dir).join("ubuntu-base.tar.gz");
    let apt_sentinel = Path::new(local_root).join(".apt-libs-ok");
    let wine_bin = Path::new(wine_dir).join("bin").join("wine");
    let wine_tarball = Path::new(cache_dir).join("wine-kron4ek.tar.xz");

    let mut base_proot = vec![
        proot_dest.to_string_lossy().into_owned(),
        "-0".to_owned(),
        "-r".to_owned(),
        rootfs_dir.to_owned(),
    ];
    for b in PROOT_BINDS {
        base_proot.push("-b".to_owned());
        base_proot.push((*b).to_owned());
    }
    base_proot.push("-b".to_owned());
    base_proot.push("/etc/resolv.conf".to_owned());

    let mut apt_update = base_proot.clone();
    apt_update.extend(["/usr/bin/apt-get".to_owned(), "update".to_owned()]);

    let mut apt_install = base_proot;
    apt_install.extend([
        "/usr/bin/apt-get".to_owned(),
        "install".to_owned(),
        "-y".to_owned(),
        "--no-install-recommends".to_owned(),
    ]);
    apt_install.extend(APT_PACKAGES.iter().map(|s| (*s).to_owned()));

    Ok(json!({
        "proot": {
            "dest": proot_dest.to_string_lossy(),
            "ready": is_executable(&proot_dest),
            "url": PROOT_URL,
            "sha256": PROOT_SHA256,
        },
        "rootfs": {
            "ready": rootfs_sh.is_file(),
            "tarball": ubuntu_tarball.to_string_lossy(),
            "tarball_exists": ubuntu_tarball.is_file(),
            "url": UBUNTU_BASE_URL,
            "sha256": UBUNTU_BASE_SHA256,
            "extract_argv": ["tar", "-p", "-xzf", ubuntu_tarball.to_string_lossy(), "-C", rootfs_dir],
        },
        "guest_libs": {
            "sentinel": apt_sentinel.to_string_lossy(),
            "ready": apt_sentinel.is_file(),
            "update_argv": apt_update,
            "install_argv": apt_install,
        },
        "wine_tree": {
            "dest": wine_dir,
            "ready": wine_bin.is_file(),
            "tarball": wine_tarball.to_string_lossy(),
            "tarball_exists": wine_tarball.is_file(),
            "url": WINE_URL,
            "sha256": WINE_SHA256,
            "extract_argv": ["tar", "-p", "-xJf", wine_tarball.to_string_lossy(), "-C", wine_dir, "--strip-components=1"],
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_z_maps_inside_and_rejects_outside() {
        let ok = op_guest_z(&json!({
            "rootfs_dir": "/tmp/tc/rootfs",
            "host_path": "/tmp/tc/rootfs/tmp/work"
        }))
        .unwrap();
        assert_eq!(ok, "Z:\\tmp\\work");

        let root = op_guest_z(&json!({
            "rootfs_dir": "/tmp/tc/rootfs",
            "host_path": "/tmp/tc/rootfs"
        }))
        .unwrap();
        assert_eq!(root, "Z:");

        assert!(op_guest_z(&json!({
            "rootfs_dir": "/tmp/tc/rootfs",
            "host_path": "/etc/hostname"
        }))
        .is_err());
    }

    #[test]
    fn proot_argv_uses_bare_r_never_dash_cap_r() {
        let argv = op_guest_proot_argv(&json!({
            "cache_dir": "/c",
            "rootfs_dir": "/r",
            "fake_root": true
        }))
        .unwrap();
        let arr: Vec<&str> = argv
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(arr.contains(&"-0"));
        assert!(arr.contains(&"-r"));
        assert!(!arr.contains(&"-R"));
        assert!(arr.contains(&"/etc/resolv.conf"));
    }

    #[test]
    fn stage_plan_contains_pinned_artifacts_and_bare_r_apt_argv() {
        let plan = op_stage_plan(&json!({
            "cache_dir": "/c",
            "local_root": "/l",
            "rootfs_dir": "/l/rootfs",
            "wine_dir": "/l/wine-k"
        }))
        .unwrap();
        assert_eq!(plan["proot"]["sha256"], PROOT_SHA256);
        let install_argv: Vec<&str> = plan["guest_libs"]["install_argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(install_argv.contains(&"-0"));
        assert!(install_argv.contains(&"-r"));
        assert!(!install_argv.contains(&"-R"));
        assert!(install_argv.contains(&"libfreetype6"));
    }
}
