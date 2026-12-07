//! Static ELF and NDK `llvm-readelf` checks for Android `libproot.so` and
//! `libproot-loader.so`, invoked by `android/native/build-proot.sh`.

use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

const PAGE_SIZE_16K: u64 = 0x4000;
const INTERPRETER: &str = "/system/bin/linker64";
const ANDROID_SYSTEM_LIBRARIES: &[&str] = &["libc.so", "libdl.so", "libm.so", "liblog.so"];
const PROOT_LIBRARIES: &[&str] = &["libproot.so", "libproot-loader.so"];
const READELF_VIEWS: &[(&str, &str)] = &[
    ("header", "-hW"),
    ("segments", "-lW"),
    ("dynamic", "-dW"),
    ("notes", "-nW"),
    ("versions", "-VW"),
];

struct ProotReport {
    lines: Vec<String>,
    exit_code: i32,
}

#[derive(Clone, Debug, Default)]
struct ReadelfViews {
    header: String,
    segments: String,
    dynamic: String,
    notes: String,
    versions: String,
}

pub fn run(args: &[String]) -> Result<ExitCode, String> {
    let (native_dir, build_dir) = match args {
        [native_dir] => (Path::new(native_dir), Path::new(native_dir).join("build")),
        [native_dir, build_dir] => (Path::new(native_dir), PathBuf::from(build_dir)),
        _ => {
            return Err(
                "android-check-proot: Expected ANDROID_NATIVE_DIR and optional BUILD_DIR".into(),
            )
        }
    };
    let sdk = env::var_os("ANDROID_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let report = check_proot_package(native_dir, &build_dir, sdk.as_deref())
        .map_err(|error| format!("android-check-proot: {error}"))?;
    for line in &report.lines {
        println!("{line}");
    }
    if report.exit_code == 0 {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::FAILURE)
    }
}

fn check_proot_package(
    native_dir: &Path,
    build_dir: &Path,
    sdk: Option<&Path>,
) -> Result<ProotReport, String> {
    let pins_path = native_dir.join("pins.env");
    let gradle = native_dir.join("../app/build.gradle.kts");
    let as_text = |path: &Path| {
        fs::read_to_string(path).map_err(|error| format!("reading {}: {error}", path.display()))
    };
    let pins = parse_pins_env(&as_text(&pins_path)?);
    let ndk = pins
        .get("NDK_VERSION")
        .map(String::as_str)
        .filter(|version| {
            !version.is_empty()
                && version
                    .split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        })
        .ok_or_else(|| "NDK_VERSION must be a pinned version".to_string())?;
    let sdk =
        sdk.ok_or_else(|| format!("set ANDROID_HOME to the Android SDK that holds ndk/{ndk}"))?;
    let readelf = sdk
        .join("ndk")
        .join(ndk)
        .join("toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-readelf");
    let min_sdk = parse_min_sdk(&as_text(&gradle)?, &gradle.to_string_lossy())?;
    let libs = build_dir.join("jniLibs/arm64-v8a");
    let mut views_by_lib = BTreeMap::new();
    for &name in PROOT_LIBRARIES {
        let path = libs.join(name);
        if path.is_file() {
            let mut views = ReadelfViews::default();
            for &(view, flag) in READELF_VIEWS {
                let result = Command::new(&readelf)
                    .arg(flag)
                    .arg(&path)
                    .env("LC_ALL", "C")
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|error| format!("running {}: {error}", readelf.display()))?;
                if !result.status.success() {
                    return Err(format!(
                        "llvm-readelf {flag} failed for {} ({}): {}",
                        path.display(),
                        result.status,
                        String::from_utf8_lossy(&result.stderr).trim()
                    ));
                }
                let stdout = String::from_utf8(result.stdout)
                    .map_err(|_| format!("llvm-readelf output is not UTF-8 for {name}"))?;
                match view {
                    "header" => views.header = stdout,
                    "segments" => views.segments = stdout,
                    "dynamic" => views.dynamic = stdout,
                    "notes" => views.notes = stdout,
                    "versions" => views.versions = stdout,
                    _ => {}
                }
            }
            views_by_lib.insert(name, views);
        }
    }
    format_proot_report(
        &libs,
        &native_dir.join("licenses"),
        min_sdk,
        &pins,
        &views_by_lib,
    )
}

fn parse_pins_env(text: &str) -> BTreeMap<String, String> {
    let mut pins = BTreeMap::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = match line.split_once('=') {
            Some((k, v)) => (k, v),
            None => (line, ""),
        };
        pins.insert(key.to_string(), value.to_string());
    }
    pins
}

fn parse_min_sdk(text: &str, label: &str) -> Result<u32, String> {
    for line in text.lines() {
        let Some(rest) = line.trim_start().strip_prefix("minSdk") else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim_start();
        let digits_len = rest
            .bytes()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if digits_len > 0 {
            return rest[..digits_len]
                .parse::<u32>()
                .map_err(|_| "minSdk is outside the Android API number range".to_string());
        }
    }
    Err(format!("no minSdk in {label}"))
}

fn parse_hex_u64(raw: &str) -> Result<u64, String> {
    let stripped = raw
        .strip_prefix("0x")
        .or_else(|| raw.strip_prefix("0X"))
        .unwrap_or(raw);
    u64::from_str_radix(stripped, 16).map_err(|_| format!("invalid hex integer: {raw:?}"))
}

fn parse_load_segments(segments_view: &str) -> Result<Vec<(u64, u64, u64)>, String> {
    let mut rows = Vec::new();
    for line in segments_view.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.first() == Some(&"LOAD") && fields.len() >= 4 {
            let offset = parse_hex_u64(fields[1])?;
            let address = parse_hex_u64(fields[2])?;
            let alignment = parse_hex_u64(fields[fields.len() - 1])?;
            rows.push((offset, address, alignment));
        }
    }
    Ok(rows)
}

fn parse_needed(dynamic_view: &str) -> Vec<String> {
    const TAG: &str = "(NEEDED)";
    const PREFIX: &str = "Shared library: [";
    let mut libs = Vec::new();
    let mut rest = dynamic_view;
    while let Some(idx) = rest.find(TAG) {
        let after_tag = &rest[idx + TAG.len()..];
        if after_tag.chars().next().is_some_and(char::is_whitespace) {
            if let Some(after_prefix) = after_tag.trim_start().strip_prefix(PREFIX) {
                if let Some(end) = after_prefix.find(']') {
                    if end > 0 {
                        libs.push(after_prefix[..end].to_string());
                        rest = &after_prefix[end + 1..];
                        continue;
                    }
                }
            }
        }
        rest = after_tag;
    }
    libs
}

fn lower_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

fn parse_api_level(notes_view: &str) -> Option<u32> {
    const TAG: &str = "NT_ANDROID_TYPE_IDENT";
    const PREFIX: &str = "description data:";
    let mut rest = notes_view;
    while let Some(idx) = rest.find(TAG) {
        let after_tag = &rest[idx + TAG.len()..];
        if after_tag.chars().next().is_some_and(char::is_whitespace) {
            if let Some(after_prefix) = after_tag.trim_start().strip_prefix(PREFIX) {
                let raw = after_prefix.as_bytes();
                if raw.len() >= 12 {
                    let mut bytes = [0u8; 4];
                    let mut valid = true;
                    for (slot, chunk) in bytes.iter_mut().zip(raw[..12].chunks_exact(3)) {
                        if chunk[0] != b' ' {
                            valid = false;
                            break;
                        }
                        let (Some(hi), Some(lo)) =
                            (lower_hex_nibble(chunk[1]), lower_hex_nibble(chunk[2]))
                        else {
                            valid = false;
                            break;
                        };
                        *slot = (hi << 4) | lo;
                    }
                    if valid {
                        return Some(u32::from_le_bytes(bytes));
                    }
                }
            }
        }
        rest = after_tag;
    }
    None
}

fn has_segment(segments_view: &str, kind: &str) -> bool {
    segments_view.split_inclusive('\n').any(|line| {
        line.trim_start()
            .strip_prefix(kind)
            .is_some_and(|rest| rest.chars().next().is_some_and(char::is_whitespace))
    })
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn contains_word(haystack: &str, word: &str) -> bool {
    let mut offset = 0;
    while let Some(pos) = haystack[offset..].find(word) {
        let start = offset + pos;
        let end = start + word.len();
        let before_ok = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|ch| !is_word_char(ch));
        let after_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|ch| !is_word_char(ch));
        if before_ok && after_ok {
            return true;
        }
        offset = start + 1;
        while offset < haystack.len() && !haystack.is_char_boundary(offset) {
            offset += 1;
        }
    }
    false
}

fn has_header_field(header: &str, field: &str, expected: &str) -> bool {
    header.lines().any(|line| {
        let Some(rest) = line.trim_start().strip_prefix(field) else {
            return false;
        };
        let Some(rest) = rest.strip_prefix(':') else {
            return false;
        };
        rest.chars().next().is_some_and(char::is_whitespace) && rest.trim() == expected
    })
}

fn has_elf_type(header: &str, kind: &str) -> bool {
    header.lines().any(|line| {
        let Some(rest) = line.trim_start().strip_prefix("Type:") else {
            return false;
        };
        if !rest.chars().next().is_some_and(char::is_whitespace) {
            return false;
        }
        let Some(after) = rest.trim_start().strip_prefix(kind) else {
            return false;
        };
        !after.chars().next().is_some_and(is_word_char)
    })
}

fn has_dynamic_flag(dynamic: &str, tag: &str, flag: &str) -> bool {
    dynamic.lines().any(|line| {
        line.find(tag)
            .is_some_and(|idx| contains_word(&line[idx + tag.len()..], flag))
    })
}

fn elf_problems(views: &ReadelfViews) -> Result<Vec<String>, String> {
    let mut problems = Vec::new();
    for (field, value) in [
        ("Class", "ELF64"),
        ("Data", "2's complement, little endian"),
        ("Machine", "AArch64"),
    ] {
        if !has_header_field(&views.header, field, value) {
            problems.push(format!("ELF {field} is not {value}"));
        }
    }

    let segments = parse_load_segments(&views.segments)?;
    if segments.is_empty() {
        problems.push("no LOAD segment".to_string());
    }
    for (offset, address, alignment) in segments {
        if alignment < PAGE_SIZE_16K {
            problems.push(format!(
                "LOAD at {address:#x} is aligned to {alignment:#x}, below {PAGE_SIZE_16K:#x}"
            ));
        } else if offset % PAGE_SIZE_16K != address % PAGE_SIZE_16K {
            problems.push(format!(
                "LOAD at {address:#x} has offset {offset:#x}, not congruent modulo {PAGE_SIZE_16K:#x}"
            ));
        }
    }

    if views.versions.contains("GLIBC_") {
        problems.push("references glibc symbol versions".to_string());
    }
    Ok(problems)
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn format_py_bytes_repr(bytes: &[u8]) -> String {
    let mut out = String::from("b'");
    for &b in bytes {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'\'' => out.push_str("\\'"),
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            0x20..=0x7e => out.push(b as char),
            other => {
                let _ = write!(out, "\\x{other:02x}");
            }
        }
    }
    out.push('\'');
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn proot_problems(
    views: &ReadelfViews,
    contents: &[u8],
    min_sdk: u32,
    unbundle_loader_dir: &str,
) -> Result<Vec<String>, String> {
    let mut problems = elf_problems(views)?;

    if !has_elf_type(&views.header, "DYN") || !has_dynamic_flag(&views.dynamic, "(FLAGS_1)", "PIE")
    {
        problems.push("not a PIE".to_string());
    }
    if !views
        .segments
        .contains(&format!("[Requesting program interpreter: {INTERPRETER}]"))
    {
        problems.push(format!("interpreter is not {INTERPRETER}"));
    }

    let mut foreign = BTreeSet::new();
    for lib in parse_needed(&views.dynamic) {
        if !ANDROID_SYSTEM_LIBRARIES.contains(&lib.as_str()) {
            foreign.insert(lib);
        }
    }
    if !foreign.is_empty() {
        let joined: Vec<String> = foreign.into_iter().collect();
        problems.push(format!(
            "NEEDED outside Android system libraries: {}",
            joined.join(", ")
        ));
    }

    for tag in ["RPATH", "RUNPATH", "TEXTREL"] {
        if views.dynamic.contains(&format!("({tag})")) {
            problems.push(format!("has DT_{tag}"));
        }
    }
    if has_dynamic_flag(&views.dynamic, "(FLAGS)", "TEXTREL") {
        problems.push("has text relocations".to_string());
    }

    let api_level = parse_api_level(&views.notes);
    if api_level != Some(min_sdk) {
        let shown = api_level.map_or_else(|| "None".to_string(), |v| v.to_string());
        problems.push(format!(
            "built for API level {shown}, but the app's minSdk is {min_sdk}"
        ));
    }

    let loader_needle = format!("{unbundle_loader_dir}/loader\0");
    for needle in [b"PROOT_LOADER\0".as_slice(), loader_needle.as_bytes()] {
        if !contains_subslice(contents, needle) {
            problems.push(format!(
                "no {}: not built with PROOT_UNBUNDLE_LOADER={unbundle_loader_dir}",
                format_py_bytes_repr(needle)
            ));
        }
    }

    Ok(problems)
}

fn loader_problems(views: &ReadelfViews) -> Result<Vec<String>, String> {
    let mut problems = elf_problems(views)?;
    if !has_elf_type(&views.header, "EXEC") {
        problems.push("not a static executable (ELF type is not EXEC)".to_string());
    }
    for kind in ["INTERP", "DYNAMIC"] {
        if has_segment(&views.segments, kind) {
            problems.push(format!("has a PT_{kind} segment"));
        }
    }
    Ok(problems)
}

fn format_proot_report(
    libs_dir: &Path,
    licenses_dir: &Path,
    min_sdk: u32,
    pins: &BTreeMap<String, String>,
    views_by_lib: &BTreeMap<&str, ReadelfViews>,
) -> Result<ProotReport, String> {
    let unbundle_loader_dir = pins
        .get("PROOT_UNBUNDLE_LOADER")
        .map(String::as_str)
        .ok_or_else(|| "missing PROOT_UNBUNDLE_LOADER".to_string())?;
    let gpl3_sha = pins
        .get("GPL3_SHA256")
        .map(String::as_str)
        .ok_or_else(|| "missing GPL3_SHA256".to_string())?;

    let mut lines = Vec::new();
    let mut failed = false;

    for &name in PROOT_LIBRARIES {
        let path = libs_dir.join(name);
        if !path.is_file() {
            lines.push(format!("FAIL {name}: missing {}", path.display()));
            failed = true;
            continue;
        }
        let contents = fs::read(&path)
            .map_err(|error| format!("failed reading {}: {error}", path.display()))?;
        let views = views_by_lib
            .get(name)
            .ok_or_else(|| format!("missing readelf views for {name}"))?;
        let digest = sha256_hex(&contents);
        lines.push(format!(
            "== {name}  size={}  sha256={digest}",
            contents.len()
        ));
        for seg_line in views.segments.lines() {
            if has_segment(seg_line, "LOAD") || seg_line.contains("program interpreter") {
                lines.push(format!("  {}", seg_line.trim()));
            }
        }
        let needed = parse_needed(&views.dynamic);
        if needed.is_empty() {
            lines.push("  NEEDED (none)".to_string());
        } else {
            for lib in needed {
                lines.push(format!("  NEEDED {lib}"));
            }
        }

        let problems = if name == "libproot.so" {
            proot_problems(views, &contents, min_sdk, unbundle_loader_dir)?
        } else {
            loader_problems(views)?
        };
        for problem in &problems {
            lines.push(format!("FAIL {name}: {problem}"));
        }
        if problems.is_empty() {
            lines.push(format!("PASS {name}"));
        } else {
            lines.push(format!("FAIL {name}: {} problem(s)", problems.len()));
            failed = true;
        }
    }

    let gpl3 = licenses_dir.join("GPL-3.0.txt");
    let gpl3_bytes =
        fs::read(&gpl3).map_err(|error| format!("failed reading {}: {error}", gpl3.display()))?;
    if sha256_hex(&gpl3_bytes) != gpl3_sha {
        lines.push("FAIL licenses: GPL-3.0.txt does not match GPL3_SHA256".to_string());
        failed = true;
    }
    for licence in ["proot-COPYING", "talloc-LICENSE"] {
        if !licenses_dir.join(licence).is_file() {
            lines.push(format!("FAIL licenses: missing {licence}"));
            failed = true;
        }
    }
    lines.push(if failed {
        "FAIL".to_string()
    } else {
        "PASS all checks".to_string()
    });
    Ok(ProotReport {
        lines,
        exit_code: if failed { 1 } else { 0 },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_proot_views() -> ReadelfViews {
        ReadelfViews {
            header: "  Class:                             ELF64\n  Data:                              2's complement, little endian\n  Type:                              DYN (Shared object file)\n  Machine:                           AArch64\n".to_string(),
            segments: "  Type           Offset   VirtAddr           PhysAddr           FileSiz  MemSiz   Flg Align\n  INTERP         0x0002a8 0x00000000000002a8 0x00000000000002a8 0x000015 0x000015 R   0x1\n      [Requesting program interpreter: /system/bin/linker64]\n  LOAD           0x000000 0x0000000000000000 0x0000000000000000 0x016e14 0x016e14 R   0x4000\n  LOAD           0x016e14 0x000000000001ae14 0x000000000001ae14 0x029eac 0x029eac R E 0x4000\n  DYNAMIC        0x041c30 0x0000000000049c30 0x0000000000049c30 0x000180 0x000180 RW  0x8\n".to_string(),
            dynamic: "  0x0000000000000001 (NEEDED)       Shared library: [libdl.so]\n  0x0000000000000001 (NEEDED)       Shared library: [libc.so]\n  0x000000000000001e (FLAGS)        BIND_NOW\n  0x000000006ffffffb (FLAGS_1)      NOW PIE\n".to_string(),
            notes: "  Android              0x00000084\tNT_ANDROID_TYPE_IDENT\n   description data: 1a 00 00 00 72 32 37 64 00 00\n".to_string(),
            versions: String::new(),
        }
    }

    fn sample_loader_views(proot: &ReadelfViews) -> ReadelfViews {
        ReadelfViews {
            header: proot
                .header
                .replace("DYN (Shared object file)", "EXEC (Executable file)"),
            segments: "  LOAD           0x000000 0x0000000000200000 0x0000000000200000 0x000120 0x000120 R   0x4000\n  LOAD           0x004000 0x0000005400000000 0x0000005400000000 0x000400 0x000400 R E 0x4000\n".to_string(),
            dynamic: String::new(),
            notes: String::new(),
            versions: String::new(),
        }
    }

    #[test]
    fn shippable_proot_and_loader_pass() {
        let views = sample_proot_views();
        let contents = b"\x7fELF...PROOT_LOADER\0.../PROOT_LOADER-unset/loader\0...";
        let probs = proot_problems(&views, contents, 26, "/PROOT_LOADER-unset").unwrap();
        assert!(probs.is_empty(), "{probs:?}");

        let loader_views = sample_loader_views(&views);
        assert!(loader_problems(&loader_views).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn package_verification_reads_pinned_tools_and_refuses_failed_checks() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let native = root.path().join("native");
        let app = root.path().join("app");
        let sdk = root.path().join("sdk");
        let bin = sdk.join("ndk/27.3.13750724/toolchains/llvm/prebuilt/linux-x86_64/bin");
        let build = root.path().join("build");
        let libs = build.join("jniLibs/arm64-v8a");
        for directory in [&native.join("licenses"), &app, &bin, &libs] {
            fs::create_dir_all(directory).unwrap();
        }
        let license = b"fixture GPL text";
        let digest = sha256_hex(license);
        fs::write(
            native.join("pins.env"),
            format!(
                "NDK_VERSION=27.3.13750724\nPROOT_UNBUNDLE_LOADER=/PROOT_LOADER-unset\nGPL3_SHA256={digest}\n"
            ),
        )
        .unwrap();
        fs::write(native.join("licenses/GPL-3.0.txt"), license).unwrap();
        for name in ["proot-COPYING", "talloc-LICENSE"] {
            fs::write(native.join("licenses").join(name), b"fixture license").unwrap();
        }
        fs::write(app.join("build.gradle.kts"), b"    minSdk = 26\n").unwrap();
        fs::write(
            libs.join("libproot.so"),
            b"\x7fELF...PROOT_LOADER\0.../PROOT_LOADER-unset/loader\0...",
        )
        .unwrap();
        fs::write(libs.join("libproot-loader.so"), b"\x7fELF fixture").unwrap();
        let elf = bin.join("llvm-readelf");
        fs::write(&elf, b"#!/bin/sh\nset -eu\ncat -- \"$2.${1#-}\"\n").unwrap();
        fs::set_permissions(&elf, fs::Permissions::from_mode(0o700)).unwrap();
        let proot = sample_proot_views();
        for (name, views) in [
            ("libproot.so", proot.clone()),
            ("libproot-loader.so", sample_loader_views(&proot)),
        ] {
            for (flag, text) in [
                ("hW", &views.header),
                ("lW", &views.segments),
                ("dW", &views.dynamic),
                ("nW", &views.notes),
                ("VW", &views.versions),
            ] {
                fs::write(libs.join(format!("{name}.{flag}")), text).unwrap();
            }
        }
        let report = check_proot_package(&native, &build, Some(&sdk)).unwrap();
        assert_eq!(report.exit_code, 0, "{:?}", report.lines);

        fs::write(libs.join("libproot.so.VW"), b"Name: GLIBC_2.17").unwrap();
        let report = check_proot_package(&native, &build, Some(&sdk)).unwrap();
        assert_eq!(report.exit_code, 1);
        assert!(report.lines.iter().any(|line| line.contains("glibc")));

        fs::remove_file(libs.join("libproot.so.VW")).unwrap();
        let err = check_proot_package(&native, &build, Some(&sdk))
            .err()
            .expect("missing view must fail");
        assert!(err.contains("llvm-readelf -VW failed"), "{err}");
    }

    #[test]
    fn proot_defects_are_detected() {
        let mut views = sample_proot_views();
        views.notes =
            "  Android              0x00000084\tNT_ANDROID_TYPE_IDENT\n   description data: 18 00 00 00 72 32 37 64 00 00\n"
                .to_string();
        views.versions = "  0x0001: Name: GLIBC_2.17".to_string();
        let probs = proot_problems(&views, b"PROOT_LOADER\0", 26, "/PROOT_LOADER-unset").unwrap();
        assert!(probs.iter().any(|msg| msg.contains("API level 24")));
        assert!(probs.iter().any(|msg| msg.contains("glibc")));
        assert!(probs
            .iter()
            .any(|msg| msg.contains("PROOT_UNBUNDLE_LOADER")));
    }

    #[test]
    fn read_pins_and_min_sdk_parse() {
        let pins = parse_pins_env(
            "# comment\nNDK_VERSION=27.3.13750724\nPROOT_UNBUNDLE_LOADER=/PROOT_LOADER-unset\n",
        );
        assert_eq!(
            pins.get("NDK_VERSION").map(String::as_str),
            Some("27.3.13750724")
        );

        let sdk = parse_min_sdk(
            "android {\n    defaultConfig {\n        minSdkVersion = 21\n        minSdk = 26 // API 26\n    }\n}\n",
            "build.gradle.kts",
        )
        .unwrap();
        assert_eq!(sdk, 26);
    }

    #[test]
    fn word_and_segment_matchers_respect_boundaries() {
        assert!(!has_elf_type("  Type: DYNAMIC\n", "DYN"));
        assert!(has_elf_type("  Type: DYN (Shared object file)\n", "DYN"));
        assert!(!has_dynamic_flag("  (FLAGS_1) PIECE\n", "(FLAGS_1)", "PIE"));
        assert!(has_dynamic_flag(
            "  (FLAGS_1) NOW PIE\n",
            "(FLAGS_1)",
            "PIE"
        ));
        assert!(!has_segment("  LOADER 0x0\n", "LOAD"));
        assert!(has_segment("  LOAD 0x0\n", "LOAD"));
    }
}
