use crate::common::RpcError;
use crate::slides::pptd::py_repr_str;
use regex::Regex;
use std::path::Path;
use std::sync::OnceLock;

pub const SCENE_ASSET_SUBDIR: &str = "assets";

pub const ALLOWED_EXTENSIONS: &[&str] = &[
    ".avif", ".gif", ".jpeg", ".jpg", ".mp4", ".otf", ".png", ".svg", ".ttf", ".webm", ".webp",
    ".woff", ".woff2",
];

fn ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)(?:src|href)\s*=\s*["']([^"']+)["']|url\(\s*["']?([^"')]+)["']?\s*\)"#)
            .expect("valid regex")
    })
}

pub fn ext_of(name: &str) -> Result<String, RpcError> {
    let stripped = name.trim().to_ascii_lowercase();
    if stripped.is_empty() {
        return Err(RpcError::asset_error("refusing an asset with no extension"));
    }
    let ext = if !stripped.contains('.') {
        format!(".{stripped}")
    } else if stripped.starts_with('.') && !stripped[1..].contains('.') {
        stripped
    } else {
        match stripped.rfind('.') {
            Some(idx) => stripped[idx..].to_string(),
            None => String::new(),
        }
    };
    if !ALLOWED_EXTENSIONS.contains(&ext.as_str()) {
        return Err(RpcError::asset_error(format!(
            "refusing asset with extension {} — allowed: {}",
            py_repr_str(&ext),
            ALLOWED_EXTENSIONS.join(", ")
        )));
    }
    Ok(ext)
}

pub fn extract_local_refs(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    for cap in ref_re().captures_iter(html) {
        let raw = cap
            .get(1)
            .or_else(|| cap.get(2))
            .map(|m| m.as_str())
            .unwrap_or("")
            .trim();
        if raw.is_empty() {
            continue;
        }
        let low = raw.to_ascii_lowercase();
        if low.starts_with("data:")
            || low.starts_with("http://")
            || low.starts_with("https://")
            || low.starts_with("//")
            || low.starts_with('#')
            || low.starts_with("mailto:")
            || low.starts_with("blob:")
        {
            continue;
        }
        out.push(raw.to_string());
    }
    out
}

fn normpath_posix(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let initial_slashes = if path.starts_with('/') {
        if path.starts_with("//") && !path.starts_with("///") {
            2
        } else {
            1
        }
    } else {
        0
    };
    let mut comps: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".." || (initial_slashes == 0 && comps.is_empty()) || comps.last() == Some(&"..")
        {
            comps.push(comp);
        } else if !comps.is_empty() {
            comps.pop();
        }
    }
    let mut out = "/".repeat(initial_slashes);
    out.push_str(&comps.join("/"));
    if out.is_empty() {
        ".".to_string()
    } else {
        out
    }
}

pub fn verify_asset_refs(html: &str, scene_dir: &str) -> Vec<String> {
    let mut findings = Vec::new();
    for raw_ref in extract_local_refs(html) {
        let clean = raw_ref
            .split('#')
            .next()
            .unwrap_or("")
            .split('?')
            .next()
            .unwrap_or("");
        if clean.is_empty() {
            continue;
        }
        if Path::new(clean).is_absolute() {
            findings.push(format!(
                "asset reference {} is an ABSOLUTE path — a composition may only reference files inside its own project directory (use {SCENE_ASSET_SUBDIR}/<name> after storing the asset)",
                py_repr_str(&raw_ref)
            ));
            continue;
        }
        let normalised = normpath_posix(clean);
        if normalised == ".." || normalised.starts_with("../") {
            findings.push(format!(
                "asset reference {} escapes the project root — the renderer rejects paths traversing above it; store the asset and reference it as {SCENE_ASSET_SUBDIR}/<name>",
                py_repr_str(&raw_ref)
            ));
            continue;
        }
        let full = Path::new(scene_dir).join(&normalised);
        if !full.is_file() {
            findings.push(format!(
                "asset reference {} does not exist in the scene directory — store the file first, then reference the path the store returned",
                py_repr_str(&raw_ref)
            ));
        }
    }
    findings
}
