#![forbid(unsafe_code)]
//! Static ELF and NDK `llvm-readelf` checks for Android `libproot.so` and
//! `libproot-loader.so`, called by the Android native build and ops CLI.

use base64::Engine as _;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use crate::error::{RpcError, RpcResult};

use super::req_str;

pub const PAGE_SIZE_16K: u64 = 0x4000;
pub const INTERPRETER: &str = "/system/bin/linker64";
pub const ANDROID_SYSTEM_LIBRARIES: &[&str] = &["libc.so", "libdl.so", "libm.so", "liblog.so"];
const PROOT_LIBRARIES: &[&str] = &["libproot.so", "libproot-loader.so"];
const READELF_VIEWS: &[(&str, &str)] = &[
    ("header", "-hW"),
    ("segments", "-lW"),
    ("dynamic", "-dW"),
    ("notes", "-nW"),
    ("versions", "-VW"),
];

/// Inspect the built Android package with the readelf shipped in the pinned NDK.
pub fn check_proot_package(
    native_dir: &Path,
    build_dir: &Path,
    sdk: Option<&Path>,
) -> RpcResult<Value> {
    let pins_path = native_dir.join("pins.env");
    let gradle = native_dir.join("../app/build.gradle.kts");
    let as_text = |path: &Path| {
        fs::read_to_string(path)
            .map_err(|error| RpcError::os_error(format!("reading {}: {error}", path.display())))
    };
    let pins = op_read_pins_env(&json!({"text": as_text(&pins_path)?}))?;
    let pins = pins.as_object().expect("pin parser returns an object");
    let ndk = pins
        .get("NDK_VERSION")
        .and_then(Value::as_str)
        .filter(|version| {
            !version.is_empty()
                && version
                    .split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        })
        .ok_or_else(|| RpcError::value_error("NDK_VERSION must be a pinned version"))?;
    let sdk = sdk.ok_or_else(|| {
        RpcError::value_error(format!(
            "set ANDROID_HOME to the Android SDK that holds ndk/{ndk}"
        ))
    })?;
    let readelf = sdk
        .join("ndk")
        .join(ndk)
        .join("toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-readelf");
    let min_sdk =
        op_app_min_sdk(&json!({"text":as_text(&gradle)?,"path":gradle.to_string_lossy()}))?;
    let min_sdk = min_sdk
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| RpcError::value_error("minSdk is outside the Android API number range"))?;
    let libs = build_dir.join("jniLibs/arm64-v8a");
    let mut views_by_lib = Map::new();
    for &name in PROOT_LIBRARIES {
        let path = libs.join(name);
        if path.is_file() {
            let mut views = Map::new();
            for &(view, flag) in READELF_VIEWS {
                let result = Command::new(&readelf)
                    .arg(flag)
                    .arg(&path)
                    .env("LC_ALL", "C")
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|error| {
                        RpcError::os_error(format!("running {}: {error}", readelf.display()))
                    })?;
                if !result.status.success() {
                    return Err(RpcError::runtime_error(format!(
                        "llvm-readelf {flag} failed for {} ({}): {}",
                        path.display(),
                        result.status,
                        String::from_utf8_lossy(&result.stderr).trim()
                    )));
                }
                let stdout = String::from_utf8(result.stdout).map_err(|_| {
                    RpcError::value_error(format!("llvm-readelf output is not UTF-8 for {name}"))
                })?;
                views.insert(view.into(), json!(stdout));
            }
            views_by_lib.insert(name.into(), Value::Object(views));
        }
    }
    format_proot_report(
        &libs,
        &native_dir.join("licenses"),
        min_sdk,
        pins,
        &views_by_lib,
    )
}

fn re_min_sdk() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^\s*minSdk\s*=\s*(\d+)").expect("valid regex"))
}

fn re_needed() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\(NEEDED\)\s+Shared library: \[([^\]]+)\]").expect("valid regex")
    })
}

fn re_api_level() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"NT_ANDROID_TYPE_IDENT\s+description data:((?: [0-9a-f]{2}){4})")
            .expect("valid regex")
    })
}

fn re_type_dyn() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^\s*Type:\s+DYN\b").expect("valid regex"))
}

fn re_type_exec() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^\s*Type:\s+EXEC\b").expect("valid regex"))
}

fn re_flags1_pie() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\(FLAGS_1\).*\bPIE\b").expect("valid regex"))
}

fn re_flags_textrel() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\(FLAGS\).*\bTEXTREL\b").expect("valid regex"))
}

pub fn op_read_pins_env(payload: &Value) -> RpcResult<Value> {
    let text = if let Some(t) = payload.get("text").and_then(Value::as_str) {
        t.to_string()
    } else if let Some(path) = payload.get("path").and_then(Value::as_str) {
        fs::read_to_string(path)
            .map_err(|e| RpcError::os_error(format!("failed reading {path}: {e}")))?
    } else {
        return Err(RpcError::value_error("missing path or text"));
    };

    let mut pins = Map::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = match line.split_once('=') {
            Some((k, v)) => (k, v),
            None => (line, ""),
        };
        pins.insert(key.to_string(), Value::String(value.to_string()));
    }
    Ok(Value::Object(pins))
}

pub fn op_app_min_sdk(payload: &Value) -> RpcResult<Value> {
    let (label, text) = if let Some(t) = payload.get("text").and_then(Value::as_str) {
        (
            payload
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("<gradle>")
                .to_string(),
            t.to_string(),
        )
    } else if let Some(path) = payload.get("path").and_then(Value::as_str) {
        let content = fs::read_to_string(path)
            .map_err(|e| RpcError::os_error(format!("failed reading {path}: {e}")))?;
        (path.to_string(), content)
    } else {
        return Err(RpcError::value_error("missing path or text"));
    };

    let Some(caps) = re_min_sdk().captures(&text) else {
        return Err(RpcError::custom(
            "SystemExit",
            format!("no minSdk in {label}"),
        ));
    };
    let sdk: i64 = caps[1]
        .parse()
        .map_err(|_| RpcError::value_error("invalid minSdk integer"))?;
    Ok(json!(sdk))
}

fn parse_hex_u64(s: &str) -> RpcResult<u64> {
    let stripped = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    u64::from_str_radix(stripped, 16)
        .map_err(|_| RpcError::value_error(format!("invalid hex integer: {s:?}")))
}

pub fn parse_load_segments_internal(segments_view: &str) -> RpcResult<Vec<(u64, u64, u64)>> {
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

pub fn op_parse_readelf_load_segments(payload: &Value) -> RpcResult<Value> {
    let segments = req_str(payload, "segments")?;
    let rows = parse_load_segments_internal(segments)?;
    Ok(Value::Array(
        rows.into_iter()
            .map(|(off, addr, align)| json!([off, addr, align]))
            .collect(),
    ))
}

pub fn parse_needed_internal(dynamic_view: &str) -> Vec<String> {
    re_needed()
        .captures_iter(dynamic_view)
        .filter_map(|caps| caps.get(1).map(|m| m.as_str().to_string()))
        .collect()
}

pub fn op_parse_readelf_needed(payload: &Value) -> RpcResult<Value> {
    let dynamic = req_str(payload, "dynamic")?;
    Ok(Value::Array(
        parse_needed_internal(dynamic)
            .into_iter()
            .map(Value::String)
            .collect(),
    ))
}

pub fn parse_api_level_internal(notes_view: &str) -> Option<u32> {
    let caps = re_api_level().captures(notes_view)?;
    let hex_str: String = caps[1]
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    let bytes = hex::decode(&hex_str).ok()?;
    if bytes.len() != 4 {
        return None;
    }
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

pub fn op_parse_readelf_api_level(payload: &Value) -> RpcResult<Value> {
    let notes = req_str(payload, "notes")?;
    Ok(parse_api_level_internal(notes).map_or(Value::Null, |v| json!(v)))
}

pub fn has_segment_internal(segments_view: &str, kind: &str) -> RpcResult<bool> {
    let pattern = format!(r"(?m)^\s*{}\s", regex::escape(kind));
    let re = Regex::new(&pattern)
        .map_err(|e| RpcError::value_error(format!("invalid segment kind {kind:?}: {e}")))?;
    Ok(re.is_match(segments_view))
}

pub fn op_parse_readelf_has_segment(payload: &Value) -> RpcResult<Value> {
    let segments = req_str(payload, "segments")?;
    let kind = req_str(payload, "kind")?;
    Ok(Value::Bool(has_segment_internal(segments, kind)?))
}

fn view_str<'a>(views: &'a Map<String, Value>, key: &str) -> RpcResult<&'a str> {
    views
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error(key))
}

fn elf_header_checks() -> &'static [(&'static str, &'static str, Regex)] {
    static CHECKS: OnceLock<Vec<(&'static str, &'static str, Regex)>> = OnceLock::new();
    CHECKS.get_or_init(|| {
        [
            ("Class", "ELF64"),
            ("Data", "2's complement, little endian"),
            ("Machine", "AArch64"),
        ]
        .into_iter()
        .map(|(field, value)| {
            let pattern = format!(r"(?m)^\s*{field}:\s+{}\s*$", regex::escape(value));
            (
                field,
                value,
                Regex::new(&pattern).expect("valid header regex"),
            )
        })
        .collect()
    })
}

pub fn elf_problems_internal(views: &Map<String, Value>) -> RpcResult<Vec<String>> {
    let mut problems = Vec::new();
    let header = view_str(views, "header")?;
    let segments_view = view_str(views, "segments")?;
    let versions = view_str(views, "versions")?;

    for (field, value, re) in elf_header_checks() {
        if !re.is_match(header) {
            problems.push(format!("ELF {field} is not {value}"));
        }
    }

    let segments = parse_load_segments_internal(segments_view)?;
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

    if versions.contains("GLIBC_") {
        problems.push("references glibc symbol versions".to_string());
    }
    Ok(problems)
}

pub fn op_elf_problems(payload: &Value) -> RpcResult<Value> {
    let views = payload
        .get("views")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("views must be an object"))?;
    Ok(Value::Array(
        elf_problems_internal(views)?
            .into_iter()
            .map(Value::String)
            .collect(),
    ))
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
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
            other => out.push_str(&format!("\\x{other:02x}")),
        }
    }
    out.push('\'');
    out
}

pub fn op_proot_problems(payload: &Value) -> RpcResult<Value> {
    let views = payload
        .get("views")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("views must be an object"))?;
    let min_sdk = payload
        .get("min_sdk")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::type_error("min_sdk must be an integer"))?
        as u32;
    let unbundle_loader_dir = req_str(payload, "unbundle_loader_dir")?;

    let contents: Vec<u8> = if let Some(b64) = payload.get("contents_b64").and_then(Value::as_str) {
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| RpcError::value_error(format!("invalid contents_b64: {e}")))?
    } else if let Some(path) = payload.get("contents_path").and_then(Value::as_str) {
        fs::read(path).map_err(|e| RpcError::os_error(format!("failed reading {path}: {e}")))?
    } else {
        return Err(RpcError::value_error(
            "missing contents_b64 or contents_path",
        ));
    };

    let mut problems = elf_problems_internal(views)?;
    let header = view_str(views, "header")?;
    let segments = view_str(views, "segments")?;
    let dynamic = view_str(views, "dynamic")?;
    let notes = view_str(views, "notes")?;

    if !re_type_dyn().is_match(header) || !re_flags1_pie().is_match(dynamic) {
        problems.push("not a PIE".to_string());
    }
    if !segments.contains(&format!("[Requesting program interpreter: {INTERPRETER}]")) {
        problems.push(format!("interpreter is not {INTERPRETER}"));
    }

    let mut foreign: BTreeSet<String> = BTreeSet::new();
    for lib in parse_needed_internal(dynamic) {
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
        if dynamic.contains(&format!("({tag})")) {
            problems.push(format!("has DT_{tag}"));
        }
    }
    if re_flags_textrel().is_match(dynamic) {
        problems.push("has text relocations".to_string());
    }

    let api_level = parse_api_level_internal(notes);
    if api_level != Some(min_sdk) {
        let shown = api_level.map_or_else(|| "None".to_string(), |v| v.to_string());
        problems.push(format!(
            "built for API level {shown}, but the app's minSdk is {min_sdk}"
        ));
    }

    let loader_needle = format!("{unbundle_loader_dir}/loader\0");
    for needle in [b"PROOT_LOADER\0".as_slice(), loader_needle.as_bytes()] {
        if !contains_subslice(&contents, needle) {
            problems.push(format!(
                "no {}: not built with PROOT_UNBUNDLE_LOADER={unbundle_loader_dir}",
                format_py_bytes_repr(needle)
            ));
        }
    }

    Ok(Value::Array(
        problems.into_iter().map(Value::String).collect(),
    ))
}

pub fn op_loader_problems(payload: &Value) -> RpcResult<Value> {
    let views = payload
        .get("views")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("views must be an object"))?;
    let mut problems = elf_problems_internal(views)?;
    let header = view_str(views, "header")?;
    let segments = view_str(views, "segments")?;

    if !re_type_exec().is_match(header) {
        problems.push("not a static executable (ELF type is not EXEC)".to_string());
    }
    for kind in ["INTERP", "DYNAMIC"] {
        if has_segment_internal(segments, kind)? {
            problems.push(format!("has a PT_{kind} segment"));
        }
    }
    Ok(Value::Array(
        problems.into_iter().map(Value::String).collect(),
    ))
}

pub fn op_format_proot_report(payload: &Value) -> RpcResult<Value> {
    let libs_dir = Path::new(req_str(payload, "libs_dir")?);
    let licenses_dir = Path::new(req_str(payload, "licenses_dir")?);
    let min_sdk = payload
        .get("min_sdk")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::type_error("min_sdk must be an integer"))?
        as u32;
    let pins = payload
        .get("pins")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("pins must be an object"))?;
    let views_by_lib = payload
        .get("views_by_lib")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("views_by_lib must be an object"))?;
    format_proot_report(libs_dir, licenses_dir, min_sdk, pins, views_by_lib)
}

fn format_proot_report(
    libs_dir: &Path,
    licenses_dir: &Path,
    min_sdk: u32,
    pins: &Map<String, Value>,
    views_by_lib: &Map<String, Value>,
) -> RpcResult<Value> {
    let unbundle_loader_dir = pins
        .get("PROOT_UNBUNDLE_LOADER")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error("PROOT_UNBUNDLE_LOADER"))?;
    let gpl3_sha = pins
        .get("GPL3_SHA256")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error("GPL3_SHA256"))?;

    let mut lines: Vec<String> = Vec::new();
    let mut failed = false;

    for &name in PROOT_LIBRARIES {
        let path = libs_dir.join(name);
        if !path.is_file() {
            lines.push(format!("FAIL {name}: missing {}", path.display()));
            failed = true;
            continue;
        }
        let contents = fs::read(&path)
            .map_err(|e| RpcError::os_error(format!("failed reading {}: {e}", path.display())))?;
        let views_val = views_by_lib
            .get(name)
            .ok_or_else(|| RpcError::key_error(name))?;
        let views = views_val
            .as_object()
            .ok_or_else(|| RpcError::type_error("views entry must be an object"))?;
        let digest = hex::encode(Sha256::digest(&contents));
        lines.push(format!(
            "== {name}  size={}  sha256={digest}",
            contents.len()
        ));
        for seg_line in view_str(views, "segments")?.lines() {
            if has_segment_internal(seg_line, "LOAD")? || seg_line.contains("program interpreter") {
                lines.push(format!("  {}", seg_line.trim()));
            }
        }
        let needed = parse_needed_internal(view_str(views, "dynamic")?);
        if needed.is_empty() {
            lines.push("  NEEDED (none)".to_string());
        } else {
            for lib in needed {
                lines.push(format!("  NEEDED {lib}"));
            }
        }

        let problems_val = if name == "libproot.so" {
            op_proot_problems(&json!({
                "views": Value::Object(views.clone()),
                "contents_b64": base64::engine::general_purpose::STANDARD.encode(&contents),
                "min_sdk": min_sdk,
                "unbundle_loader_dir": unbundle_loader_dir,
            }))?
        } else {
            op_loader_problems(&json!({ "views": Value::Object(views.clone()) }))?
        };
        let problems = problems_val.as_array().cloned().unwrap_or_default();
        for p in &problems {
            if let Some(msg) = p.as_str() {
                lines.push(format!("FAIL {name}: {msg}"));
            }
        }
        if problems.is_empty() {
            lines.push(format!("PASS {name}"));
        } else {
            lines.push(format!("FAIL {name}: {} problem(s)", problems.len()));
            failed = true;
        }
    }

    let gpl3 = licenses_dir.join("GPL-3.0.txt");
    let gpl3_bytes = fs::read(&gpl3)
        .map_err(|e| RpcError::os_error(format!("failed reading {}: {e}", gpl3.display())))?;
    if hex::encode(Sha256::digest(&gpl3_bytes)) != gpl3_sha {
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
    Ok(json!({
        "lines": lines,
        "exit_code": if failed { 1 } else { 0 },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_proot_views() -> Value {
        json!({
            "header": "  Class:                             ELF64\n  Data:                              2's complement, little endian\n  Type:                              DYN (Shared object file)\n  Machine:                           AArch64\n",
            "segments": "  Type           Offset   VirtAddr           PhysAddr           FileSiz  MemSiz   Flg Align\n  INTERP         0x0002a8 0x00000000000002a8 0x00000000000002a8 0x000015 0x000015 R   0x1\n      [Requesting program interpreter: /system/bin/linker64]\n  LOAD           0x000000 0x0000000000000000 0x0000000000000000 0x016e14 0x016e14 R   0x4000\n  LOAD           0x016e14 0x000000000001ae14 0x000000000001ae14 0x029eac 0x029eac R E 0x4000\n  DYNAMIC        0x041c30 0x0000000000049c30 0x0000000000049c30 0x000180 0x000180 RW  0x8\n",
            "dynamic": "  0x0000000000000001 (NEEDED)       Shared library: [libdl.so]\n  0x0000000000000001 (NEEDED)       Shared library: [libc.so]\n  0x000000000000001e (FLAGS)        BIND_NOW\n  0x000000006ffffffb (FLAGS_1)      NOW PIE\n",
            "notes": "  Android              0x00000084\tNT_ANDROID_TYPE_IDENT\n   description data: 1a 00 00 00 72 32 37 64 00 00\n",
            "versions": "",
        })
    }

    fn sample_loader_views(proot: &Value) -> Value {
        json!({
            "header": proot["header"].as_str().unwrap().replace("DYN (Shared object file)", "EXEC (Executable file)"),
            "segments": "  LOAD           0x000000 0x0000000000200000 0x0000000000200000 0x000120 0x000120 R   0x4000\n  LOAD           0x004000 0x0000005400000000 0x0000005400000000 0x000400 0x000400 R E 0x4000\n",
            "dynamic": "",
            "notes": "",
            "versions": "",
        })
    }

    #[test]
    fn shippable_proot_and_loader_pass() {
        let views = sample_proot_views();
        let contents = b"\x7fELF...PROOT_LOADER\0.../PROOT_LOADER-unset/loader\0...";
        let b64 = base64::engine::general_purpose::STANDARD.encode(contents);
        let probs = op_proot_problems(&json!({
            "views": views,
            "contents_b64": b64,
            "min_sdk": 26,
            "unbundle_loader_dir": "/PROOT_LOADER-unset",
        }))
        .unwrap();
        assert_eq!(probs, json!([]));

        let loader_views = sample_loader_views(&views);
        assert_eq!(
            op_loader_problems(&json!({"views": loader_views})).unwrap(),
            json!([])
        );
    }

    #[cfg(unix)]
    #[test]
    fn package_verification_reads_pinned_tools_and_refuses_failed_checks() {
        use std::os::unix::fs::PermissionsExt;
        use std::path::PathBuf;
        use std::time::{SystemTime, UNIX_EPOCH};

        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = Fixture(std::env::temp_dir().join(format!("tofu-proot {id}")));
        let native = root.0.join("native");
        let app = root.0.join("app");
        let sdk = root.0.join("sdk");
        let bin = sdk.join("ndk/27.3.13750724/toolchains/llvm/prebuilt/linux-x86_64/bin");
        let build = root.0.join("build");
        let libs = build.join("jniLibs/arm64-v8a");
        for directory in [&native.join("licenses"), &app, &bin, &libs] {
            fs::create_dir_all(directory).unwrap();
        }
        let license = b"fixture GPL text";
        let digest = hex::encode(Sha256::digest(license));
        fs::write(native.join("pins.env"), format!(
            "NDK_VERSION=27.3.13750724\nPROOT_UNBUNDLE_LOADER=/PROOT_LOADER-unset\nGPL3_SHA256={digest}\n"
        )).unwrap();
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
            for &(view, flag) in READELF_VIEWS {
                let flag = flag.trim_start_matches('-');
                fs::write(
                    libs.join(format!("{name}.{flag}")),
                    views[view].as_str().unwrap(),
                )
                .unwrap();
            }
        }
        let report = check_proot_package(&native, &build, Some(&sdk)).unwrap();
        assert_eq!(report["exit_code"], 0, "{report}");

        fs::write(libs.join("libproot.so.VW"), b"Name: GLIBC_2.17").unwrap();
        let report = check_proot_package(&native, &build, Some(&sdk)).unwrap();
        assert_eq!(report["exit_code"], 1);
        assert!(report["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| { line.as_str().unwrap().contains("glibc") }));
        fs::remove_file(libs.join("libproot.so.VW")).unwrap();
        assert!(check_proot_package(&native, &build, Some(&sdk))
            .unwrap_err()
            .message
            .contains("llvm-readelf -VW failed"));
    }

    #[test]
    fn proot_defects_are_detected() {
        let mut views = sample_proot_views();
        views["notes"] = json!(
            "  Android              0x00000084\tNT_ANDROID_TYPE_IDENT\n   description data: 18 00 00 00 72 32 37 64 00 00\n"
        );
        views["versions"] = json!("  0x0001: Name: GLIBC_2.17");
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"PROOT_LOADER\0");
        let probs = op_proot_problems(&json!({
            "views": views,
            "contents_b64": b64,
            "min_sdk": 26,
            "unbundle_loader_dir": "/PROOT_LOADER-unset",
        }))
        .unwrap();
        let arr = probs.as_array().unwrap();
        assert!(arr
            .iter()
            .any(|v| v.as_str().unwrap().contains("API level 24")));
        assert!(arr.iter().any(|v| v.as_str().unwrap().contains("glibc")));
        assert!(arr
            .iter()
            .any(|v| v.as_str().unwrap().contains("PROOT_UNBUNDLE_LOADER")));
    }

    #[test]
    fn read_pins_and_min_sdk_parse() {
        let pins = op_read_pins_env(&json!({
            "text": "# comment\nNDK_VERSION=27.3.13750724\nPROOT_UNBUNDLE_LOADER=/PROOT_LOADER-unset\n"
        }))
        .unwrap();
        assert_eq!(pins["NDK_VERSION"], "27.3.13750724");

        let sdk = op_app_min_sdk(&json!({
            "path": "build.gradle.kts",
            "text": "android {\n    defaultConfig {\n        minSdk = 26\n    }\n}\n"
        }))
        .unwrap();
        assert_eq!(sdk, json!(26));
    }
}
