//! Embed the repository root `VERSION` at compile time so `tofu version`
//! remains accurate even when invoked outside a source checkout, and embed
//! `static/icons/tofu.ico` into the Windows `tofu` binary when a standard
//! Windows resource compiler (`rc`, `llvm-rc`, or `windres`) is available
//! (no extra crates required, keeping offline `Cargo.lock` untouched).

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let root_version_path = manifest_dir.join("../../VERSION");
    println!("cargo:rerun-if-changed={}", root_version_path.display());

    let app_version = std::fs::read_to_string(&root_version_path)
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned());

    println!("cargo:rustc-env=TOFU_APP_VERSION={app_version}");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        maybe_embed_windows_icon(&manifest_dir);
    }
}

fn find_windows_sdk_rc() -> Vec<PathBuf> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let arch_dirs: &[&str] = match std::env::consts::ARCH {
        "aarch64" => &["arm64", "x64", "x86"],
        "x86" => &["x86"],
        _ => &["x64", "x86"],
    };
    let mut found = Vec::new();
    for env_key in ["ProgramFiles(x86)", "ProgramFiles"] {
        let Ok(base) = std::env::var(env_key) else {
            continue;
        };
        let kits_bin = Path::new(&base).join(r"Windows Kits\10\bin");
        let Ok(entries) = std::fs::read_dir(&kits_bin) else {
            continue;
        };
        let mut versions: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        versions.sort();
        versions.reverse();
        for ver_dir in versions {
            for arch in arch_dirs {
                let candidate = ver_dir.join(arch).join("rc.exe");
                if candidate.is_file() {
                    found.push(candidate);
                }
            }
        }
    }
    found
}

fn try_compile_rc(tool: &Path, args: &[&std::ffi::OsStr], out_path: &Path) -> Option<bool> {
    let status = match Command::new(tool).args(args).status() {
        Ok(status) => status,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            println!(
                "cargo:warning=failed invoking Windows resource compiler {}: {err}",
                tool.display()
            );
            return Some(false);
        }
    };
    if status.success() && out_path.is_file() {
        Some(true)
    } else {
        println!(
            "cargo:warning=Windows resource compiler {} exited with {status}; skipping icon embedding",
            tool.display()
        );
        Some(false)
    }
}

fn maybe_embed_windows_icon(manifest_dir: &Path) {
    let icon_path = manifest_dir.join("../../static/icons/tofu.ico");
    println!("cargo:rerun-if-changed={}", icon_path.display());
    if !icon_path.is_file() {
        println!(
            "cargo:warning=Windows icon not found at {}; skipping icon embedding",
            icon_path.display()
        );
        return;
    }
    let Ok(out_dir) = std::env::var("OUT_DIR") else {
        return;
    };
    let out_dir = PathBuf::from(out_dir);
    let resolved_icon = std::fs::canonicalize(&icon_path).unwrap_or(icon_path);
    let raw_icon = resolved_icon.to_string_lossy();
    // Strip Win32 verbatim prefix because `rc.exe` rejects `\\?\` paths in `.rc` files.
    let clean_icon = raw_icon.strip_prefix(r"\\?\").unwrap_or(&raw_icon);
    if clean_icon.contains('"') || clean_icon.contains('\n') || clean_icon.contains('\r') {
        println!(
            "cargo:warning=Windows icon path contains unsupported characters; skipping icon embedding"
        );
        return;
    }
    let escaped_icon = clean_icon.replace('\\', "\\\\");
    let rc_path = out_dir.join("tofu.rc");
    if let Err(err) = std::fs::write(&rc_path, format!("1 ICON \"{escaped_icon}\"\n")) {
        println!("cargo:warning=failed writing {}: {err}", rc_path.display());
        return;
    }

    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if target_env == "gnu" {
        let obj_path = out_dir.join("tofu_icon.o");
        let mingw_prefix = match target_arch.as_str() {
            "aarch64" => "aarch64-w64-mingw32-windres",
            "x86" => "i686-w64-mingw32-windres",
            _ => "x86_64-w64-mingw32-windres",
        };
        let args = [
            std::ffi::OsStr::new("-i"),
            rc_path.as_os_str(),
            std::ffi::OsStr::new("-O"),
            std::ffi::OsStr::new("coff"),
            std::ffi::OsStr::new("-o"),
            obj_path.as_os_str(),
        ];
        for tool in [mingw_prefix, "windres", "llvm-windres"] {
            if let Some(ok) = try_compile_rc(Path::new(tool), &args, &obj_path) {
                if ok {
                    println!("cargo:rustc-link-arg-bin=tofu={}", obj_path.display());
                }
                return;
            }
        }
        println!(
            "cargo:warning=no windres tool found ({mingw_prefix}/windres/llvm-windres); building Windows tofu.exe without embedded icon"
        );
        return;
    }

    let res_path = out_dir.join("tofu_icon.res");
    let args = [
        std::ffi::OsStr::new("/fo"),
        res_path.as_os_str(),
        rc_path.as_os_str(),
    ];
    let mut candidates = vec![
        PathBuf::from("llvm-rc"),
        PathBuf::from("rc.exe"),
        PathBuf::from("rc"),
    ];
    candidates.extend(find_windows_sdk_rc());
    for tool in candidates {
        if let Some(ok) = try_compile_rc(&tool, &args, &res_path) {
            if ok {
                println!("cargo:rustc-link-arg-bin=tofu={}", res_path.display());
            }
            return;
        }
    }
    println!(
        "cargo:warning=no Windows resource compiler found (llvm-rc/rc.exe); building Windows tofu.exe without embedded icon"
    );
}
