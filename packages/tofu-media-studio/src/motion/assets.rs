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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tofu-media-assets-{tag}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn ext_of_and_verify_asset_refs_enforce_allowlist_and_scene_dir_confinement() {
        assert_eq!(ext_of("hero.PNG").unwrap(), ".png");
        assert_eq!(ext_of("woff2").unwrap(), ".woff2");

        let no_ext = ext_of("   ").unwrap_err();
        assert_eq!(no_ext.error_type, "AssetError");
        assert_eq!(no_ext.message, "refusing an asset with no extension");

        let bad_ext = ext_of("payload.sh").unwrap_err();
        assert_eq!(bad_ext.error_type, "AssetError");
        assert!(bad_ext
            .message
            .contains("refusing asset with extension '.sh'"));

        let dir = temp_dir("refs");
        std::fs::create_dir_all(dir.join("assets")).expect("assets");
        std::fs::write(dir.join("assets/ok.png"), b"png").expect("ok");

        let html = r#"
            <img src="https://example.com/remote.png"/>
            <img src="data:image/png;base64,AA=="/>
            <img src="assets/ok.png?v=1"/>
            <img src="/etc/passwd"/>
            <img src="../escape.png"/>
            <div style="background:url('assets/missing.webp')"></div>
        "#;
        let refs = extract_local_refs(html);
        assert_eq!(
            refs,
            vec![
                "assets/ok.png?v=1",
                "/etc/passwd",
                "../escape.png",
                "assets/missing.webp"
            ]
        );

        let findings = verify_asset_refs(html, dir.to_str().unwrap());
        assert_eq!(findings.len(), 3);
        assert!(findings[0].contains("ABSOLUTE path"), "{}", findings[0]);
        assert!(
            findings[1].contains("escapes the project root"),
            "{}",
            findings[1]
        );
        assert!(
            findings[2].contains("does not exist in the scene directory"),
            "{}",
            findings[2]
        );

        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
