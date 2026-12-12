//! Deep craft corpus index & reference lookup (port of `packages/tofu-media-studio/src`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::slides::pptd::py_repr_str;

pub const CRAFT_PACKS: &[&str] = &["hyperframes-motion", "hyperframes-design"];
pub const INDEX_FILES: &[&str] = &["rules-index.md", "blueprints-index.md"];
pub const MAX_REFERENCE_BYTES: usize = 24_000;
pub const MAX_INDEX_BYTES: usize = 40_000;

static PATH_ATTR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"path="([^"]+)""#).expect("valid regex"));

fn pack_dir(craft_root: &str, pack: &str) -> PathBuf {
    Path::new(craft_root).join(pack)
}

pub fn craft_available(craft_root: &str) -> bool {
    CRAFT_PACKS.iter().any(|p| pack_dir(craft_root, p).is_dir())
}

fn splitext_stem(name: &str) -> &str {
    // Matches Python os.path.splitext(name)[0] for a basename/token without path separators.
    // Leading dots are ignored when finding the extension separator.
    let bytes = name.as_bytes();
    let leading = bytes.iter().take_while(|&&b| b == b'.').count();
    if let Some(rel_dot) = name[leading..].rfind('.') {
        let idx = leading + rel_dot;
        if idx > leading {
            return &name[..idx];
        }
    }
    name
}

fn split_py_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split('\n')
        .enumerate()
        .filter_map(|(idx, line)| {
            let stripped = line.strip_suffix('\r').unwrap_or(line);
            if idx == 0 && text.is_empty() {
                None
            } else {
                Some(stripped)
            }
        })
        .collect::<Vec<_>>()
}

/// Remove index entries whose target file does not exist in `pack_dir`.
pub fn drop_dead_entries(body: &str, pack_dir: &str) -> String {
    let base = Path::new(pack_dir);
    let mut kept: Vec<&str> = Vec::new();
    // Match Python str.splitlines(): drop a single trailing empty line if body ends with '\n'.
    let lines: Vec<&str> = body.lines().collect();
    for line in lines {
        if let Some(caps) = PATH_ATTR_RE.captures(line) {
            if let Some(rel) = caps.get(1) {
                if !base.join(rel.as_str()).is_file() {
                    continue;
                }
            }
        }
        kept.push(line);
    }
    kept.join("\n")
}

/// Synthesise a listing for the design pack (`frame-presets/*/FRAME.md`).
pub fn design_index(craft_root: &str) -> String {
    let base = pack_dir(craft_root, "hyperframes-design").join("frame-presets");
    if !base.is_dir() {
        return String::new();
    }
    let Ok(rd) = fs::read_dir(&base) else {
        return String::new();
    };
    let mut presets: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    presets.sort();

    let mut lines: Vec<String> = Vec::new();
    for preset in presets {
        let path = base.join(&preset).join("FRAME.md");
        if !path.is_file() {
            continue;
        }
        let Ok(raw_body) = fs::read_to_string(&path) else {
            continue;
        };
        let head: String = raw_body.chars().take(1200).collect();
        let mut desc = String::new();
        let mut capturing = false;
        for raw in split_py_lines(&head) {
            let line = raw.trim();
            if let Some(rest) = line.strip_prefix("description:") {
                desc = rest.trim_matches(|c| c == ' ' || c == '>').to_string();
                capturing = true;
                continue;
            }
            if capturing {
                if line.is_empty() || line.ends_with(':') || line == "---" {
                    break;
                }
                if desc.is_empty() {
                    desc = line.to_string();
                } else {
                    desc = format!("{desc} {line}");
                }
            }
            if desc.chars().count() > 240 {
                break;
            }
        }
        let clipped: String = desc.chars().take(240).collect();
        lines.push(format!(
            "<{preset} path=\"frame-presets/{preset}/FRAME.md\">{clipped}</{preset}>"
        ));
    }
    if lines.is_empty() {
        return String::new();
    }
    format!(
        "### hyperframes-design / frame presets\n\
         Complete visual identities (palette, type scale, frame chrome). \
         Read one before authoring to lock a consistent look.\n\
         <presets>\n{}\n</presets>",
        lines.join("\n")
    )
}

/// Concatenated craft pack indexes bounded by `max_bytes` (Python char length).
pub fn craft_index(craft_root: &str, max_bytes: usize) -> String {
    if !craft_available(craft_root) {
        return String::new();
    }
    let mut chunks: Vec<String> = Vec::new();
    for pack in CRAFT_PACKS {
        let pdir = pack_dir(craft_root, pack);
        let pdir_str = pdir.to_string_lossy().to_string();
        for name in INDEX_FILES {
            let path = pdir.join(name);
            if !path.is_file() {
                continue;
            }
            let Ok(body) = fs::read_to_string(&path) else {
                continue;
            };
            let cleaned = drop_dead_entries(&body, &pdir_str);
            chunks.push(format!("### {pack} / {name}\n{}", cleaned.trim()));
        }
    }
    let design = design_index(craft_root);
    if !design.is_empty() {
        chunks.push(design);
    }
    if chunks.is_empty() {
        return String::new();
    }
    let out = chunks.join("\n\n");
    if out.chars().count() > max_bytes {
        let clipped: String = out.chars().take(max_bytes).collect();
        return format!("{clipped}\n…(index truncated)");
    }
    out
}

fn walk_for_token(dir: &Path, token: &str) -> Option<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return None;
    };
    let mut files: Vec<String> = Vec::new();
    let mut subdirs: Vec<PathBuf> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if let Ok(ft) = entry.file_type() {
            if ft.is_dir() {
                subdirs.push(path);
            } else if ft.is_file() {
                if let Ok(name) = entry.file_name().into_string() {
                    files.push(name);
                }
            }
        }
    }
    files.sort();
    subdirs.sort();

    if let Some(base_name) = dir.file_name().and_then(|s| s.to_str()) {
        if base_name.to_lowercase() == token && files.iter().any(|f| f == "FRAME.md") {
            return Some(dir.join("FRAME.md"));
        }
    }
    for fname in &files {
        if splitext_stem(fname).to_lowercase() == token {
            return Some(dir.join(fname));
        }
    }
    for sub in subdirs {
        if let Some(found) = walk_for_token(&sub, token) {
            return Some(found);
        }
    }
    None
}

/// Resolve a reference by loose name across craft packs, or return `""`.
pub fn resolve_reference(craft_root: &str, name: &str) -> String {
    let token_raw = name.trim().to_lowercase().replace(' ', "-");
    if token_raw.is_empty() || token_raw.contains("..") || token_raw.starts_with('/') {
        return String::new();
    }
    let token = splitext_stem(&token_raw).to_string();
    for pack in CRAFT_PACKS {
        let base = pack_dir(craft_root, pack);
        if !base.is_dir() {
            continue;
        }
        if let Some(found) = walk_for_token(&base, &token) {
            return found.to_string_lossy().to_string();
        }
    }
    String::new()
}

/// Full text of one rule / blueprint / frame preset, or an honest miss message.
pub fn craft_reference(craft_root: &str, name: &str, max_bytes: usize) -> String {
    if !craft_available(craft_root) {
        return "The craft corpus is not available on this host — author from \
                the composition contract and craft guide you were given."
            .to_string();
    }
    let path_str = resolve_reference(craft_root, name);
    if path_str.is_empty() {
        return format!(
            "No craft reference named {}. Use exactly the name the \
             index printed (e.g. \"kinetic-beat-slam\").",
            py_repr_str(name)
        );
    }
    let body = match fs::read_to_string(&path_str) {
        Ok(b) => b,
        Err(e) => {
            return format!("Could not read the reference {}: {e}", py_repr_str(name));
        }
    };
    let clipped = if body.chars().count() > max_bytes {
        let head: String = body.chars().take(max_bytes).collect();
        format!("{head}\n…(truncated)")
    } else {
        body
    };
    let rel = Path::new(&path_str)
        .strip_prefix(Path::new(craft_root))
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or(path_str);
    format!("# craft reference: {rel}\n\n{clipped}")
}
