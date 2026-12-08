//! Pure-Rust structural `repo_map` tool: extracts multi-language symbol
//! definitions (signatures + 1-based line numbers, never bodies) and ranks
//! files by cross-file reference PageRank centrality.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};
use tofu_project::read_tools_core::{gitignore_match, load_gitignore_patterns};
use tofu_resource_fabric::workspace_directory::ignored_directory;

use super::fs_ops::{looks_binary, resolve_confined_path, workspace_relative_display};

const MAX_REPO_MAP_FILES: usize = 3_000;
const MAX_REPO_MAP_FILE_BYTES: u64 = 512 * 1024;
const MAX_SYMBOLS_PER_FILE: usize = 80;
const MAX_OUTPUT_CHARS: usize = 32_000;

#[derive(Debug, Clone)]
pub struct SymbolDef {
    pub name: String,
    pub line: usize,
    pub signature: String,
}

fn rust_def_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(?:extern\s+\S+\s+)?(?:(fn|struct|enum|trait|type|const|static|mod)\s+([A-Za-z_][A-Za-z0-9_]*)|impl(?:<[^>]*>)?\s+(?:[A-Za-z0-9_:<>]+\s+for\s+)?([A-Za-z_][A-Za-z0-9_]*))",
        )
        .expect("rust def regex")
    })
}

fn py_def_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*(?:async\s+)?(?:def|class)\s+([A-Za-z_][A-Za-z0-9_]*)")
            .expect("py def regex")
    })
}

fn ts_js_def_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^\s*(?:export\s+(?:default\s+)?)?(?:declare\s+)?(?:async\s+)?(?:function|class|interface|type|enum)\s+([A-Za-z_$][A-Za-z0-9_$]*)|^\s*(?:export\s+)?const\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*=\s*(?:async\s*)?(?:\([^)]*\)|[A-Za-z_$][A-Za-z0-9_$]*)\s*=>",
        )
        .expect("ts/js def regex")
    })
}

fn go_def_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*(?:func\s+(?:\([^)]*\)\s*)?([A-Za-z_][A-Za-z0-9_]*)|type\s+([A-Za-z_][A-Za-z0-9_]*)\s+(?:struct|interface))")
            .expect("go def regex")
    })
}

fn c_like_def_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^\s*(?:public|private|protected|internal|static|final|abstract|virtual|inline|extern|template\s*<[^>]*>|\s)*(?:class|struct|enum|interface|namespace)\s+([A-Za-z_][A-Za-z0-9_]*)",
        )
        .expect("c-like def regex")
    })
}

fn ident_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b[A-Za-z_][A-Za-z0-9_]{2,}\b").expect("ident regex"))
}

fn supported_source_ext(path: &Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("rs") => Some("rs"),
        Some("py" | "pyi") => Some("py"),
        Some("ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs") => Some("ts"),
        Some("go") => Some("go"),
        Some("c" | "cc" | "cpp" | "cxx" | "h" | "hh" | "hpp" | "java" | "kt" | "swift" | "cs") => {
            Some("c")
        }
        _ => None,
    }
}

fn compact_signature(line: &str) -> String {
    let trimmed = line.trim();
    let without_body = trimmed.split('{').next().unwrap_or(trimmed).trim_end();
    if without_body.chars().count() <= 110 {
        without_body.to_owned()
    } else {
        let prefix: String = without_body.chars().take(109).collect();
        format!("{prefix}…")
    }
}

/// Extract language-aware top-level/member definitions with exact 1-based line numbers.
pub fn extract_file_definitions(text: &str, ext: &str, max_symbols: usize) -> Vec<SymbolDef> {
    let mut defs = Vec::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let trimmed = raw_line.trim_start();
        if trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with('#')
            || trimmed.starts_with("/*")
            || trimmed.starts_with('*')
        {
            continue;
        }
        let name_opt = match ext {
            "rs" => rust_def_re()
                .captures(raw_line)
                .and_then(|c| c.get(2).or_else(|| c.get(3)).map(|m| m.as_str().to_owned())),
            "py" => py_def_re()
                .captures(raw_line)
                .and_then(|c| c.get(1).map(|m| m.as_str().to_owned())),
            "ts" => ts_js_def_re()
                .captures(raw_line)
                .and_then(|c| c.get(1).or_else(|| c.get(2)).map(|m| m.as_str().to_owned())),
            "go" => go_def_re()
                .captures(raw_line)
                .and_then(|c| c.get(1).or_else(|| c.get(2)).map(|m| m.as_str().to_owned())),
            "c" => c_like_def_re()
                .captures(raw_line)
                .and_then(|c| c.get(1).map(|m| m.as_str().to_owned())),
            _ => None,
        };
        if let Some(name) = name_opt {
            if !name.is_empty() {
                defs.push(SymbolDef {
                    name,
                    line: idx + 1,
                    signature: compact_signature(raw_line),
                });
                if defs.len() >= max_symbols {
                    break;
                }
            }
        }
    }
    defs
}

fn collect_source_files(
    canonical_root: &Path,
    dir: &Path,
    gitignore: &[(String, bool)],
    out: &mut Vec<(PathBuf, &'static str)>,
) {
    if out.len() >= MAX_REPO_MAP_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<(String, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .collect();
    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, path) in children {
        if out.len() >= MAX_REPO_MAP_FILES {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let is_dir = meta.is_dir();
        if is_dir && ignored_directory(&name) {
            continue;
        }
        let rel = workspace_relative_display(canonical_root, &path);
        if gitignore_match(&rel, is_dir, gitignore) {
            continue;
        }
        if is_dir {
            collect_source_files(canonical_root, &path, gitignore, out);
        } else if meta.len() <= MAX_REPO_MAP_FILE_BYTES {
            if let Some(ext) = supported_source_ext(&path) {
                out.push((path, ext));
            }
        }
    }
}

pub(super) fn repo_map_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {
                "type": "string",
                "description": "Optional subdirectory inside the workspace to map."
            },
            "focus": {
                "type": "string",
                "description": "Optional substring filter matching file paths."
            },
            "max_files": {
                "type": "integer",
                "minimum": 1,
                "maximum": 500,
                "description": "Maximum ranked files to include in the outline."
            }
        }
    })
}

/// Execute `repo_map` returning a PageRank-ordered symbol outline.
pub fn tool_repo_map(workspace: &Path, args: &Value) -> (String, bool) {
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(".");
    let focus = args
        .get("focus")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase());
    let max_files = args
        .get("max_files")
        .or_else(|| args.get("maxFiles"))
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(120)
        .clamp(1, 500);

    let canonical_root = match fs::canonicalize(workspace) {
        Ok(r) => r,
        Err(err) => return (format!("Error: workspace root unavailable: {err}"), true),
    };
    let scope_dir = match resolve_confined_path(workspace, raw_path) {
        Ok(p) => p,
        Err(err) => return (format!("Error running repo_map in {raw_path}: {err}"), true),
    };
    if !scope_dir.exists() {
        return (
            format!("Error running repo_map: path {raw_path} does not exist"),
            true,
        );
    }

    let gitignore = load_gitignore_patterns(
        &canonical_root.to_string_lossy(),
        &[".gitignore".to_owned()],
    );
    let mut source_files = Vec::new();
    if scope_dir.is_file() {
        if let Some(ext) = supported_source_ext(&scope_dir) {
            source_files.push((scope_dir, ext));
        }
    } else {
        collect_source_files(&canonical_root, &scope_dir, &gitignore, &mut source_files);
    }

    struct FileEntry {
        rel: String,
        defs: Vec<SymbolDef>,
        refs: HashSet<String>,
    }

    let mut entries: Vec<FileEntry> = Vec::new();
    let mut def_to_files: HashMap<String, Vec<usize>> = HashMap::new();

    for (path, ext) in source_files {
        let rel = workspace_relative_display(&canonical_root, &path);
        if let Some(ref f) = focus {
            if !rel.to_lowercase().contains(f) {
                continue;
            }
        }
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let mut bytes = Vec::new();
        if file
            .take(MAX_REPO_MAP_FILE_BYTES)
            .read_to_end(&mut bytes)
            .is_err()
            || looks_binary(&bytes)
        {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let defs = extract_file_definitions(&text, ext, MAX_SYMBOLS_PER_FILE);
        if defs.is_empty() {
            continue;
        }
        let file_idx = entries.len();
        for def in &defs {
            if def.name.len() >= 3 {
                def_to_files
                    .entry(def.name.clone())
                    .or_default()
                    .push(file_idx);
            }
        }
        // Sample identifiers for cross-file reference graph (bounded per file).
        let mut refs = HashSet::new();
        for m in ident_re().find_iter(&text).take(4_000) {
            refs.insert(m.as_str().to_owned());
        }
        entries.push(FileEntry { rel, defs, refs });
    }

    if entries.is_empty() {
        return ("(no source definitions found in scope)".into(), false);
    }

    // Build directed cross-file reference graph: file u -> file v when u mentions a
    // symbol uniquely or selectively defined in v (ignoring ubiquitous names defined in > 8 files).
    let n = entries.len();
    let mut out_edges: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n];
    for (u, entry) in entries.iter().enumerate() {
        let mut weights: BTreeMap<usize, f64> = BTreeMap::new();
        for ident in &entry.refs {
            let Some(targets) = def_to_files.get(ident) else {
                continue;
            };
            if targets.len() > 8 {
                continue;
            }
            let w = 1.0 / (targets.len() as f64);
            for &v in targets {
                if v != u {
                    *weights.entry(v).or_insert(0.0) += w;
                }
            }
        }
        let total: f64 = weights.values().sum();
        if total > 0.0 {
            out_edges[u] = weights.into_iter().map(|(v, w)| (v, w / total)).collect();
        }
    }

    // Damped PageRank (15 iterations, d = 0.85)
    let damping = 0.85f64;
    let base = (1.0 - damping) / (n as f64);
    let mut rank = vec![1.0 / (n as f64); n];
    for _ in 0..15 {
        let mut next = vec![base; n];
        let mut dangling = 0.0;
        for u in 0..n {
            if out_edges[u].is_empty() {
                dangling += rank[u];
            } else {
                for &(v, prob) in &out_edges[u] {
                    next[v] += damping * rank[u] * prob;
                }
            }
        }
        let dangling_share = damping * dangling / (n as f64);
        for r in &mut next {
            *r += dangling_share;
        }
        rank = next;
    }

    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| {
        rank[b]
            .partial_cmp(&rank[a])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| entries[a].rel.cmp(&entries[b].rel))
    });

    let mut out = String::new();
    out.push_str(&format!(
        "# Repo Map ({} source files indexed, ranked by cross-file reference centrality)\n",
        entries.len()
    ));
    let mut shown_files = 0usize;
    for idx in order.into_iter().take(max_files) {
        let entry = &entries[idx];
        let mut block = format!("\n{}:\n", entry.rel);
        for def in &entry.defs {
            block.push_str(&format!("  L{}: {}\n", def.line, def.signature));
        }
        if out.len() + block.len() > MAX_OUTPUT_CHARS && shown_files > 0 {
            out.push_str(&format!(
                "\n[truncated at {} chars; narrow with path= or focus=]\n",
                MAX_OUTPUT_CHARS
            ));
            break;
        }
        out.push_str(&block);
        shown_files += 1;
    }
    (out, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn repo_map_ranks_central_definition_file_first() {
        let ws = std::env::temp_dir().join(format!(
            "tofu-repomap-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&ws);
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(
            ws.join("src/core_engine.rs"),
            "pub struct CoreLedger {}\npub fn execute_turn_kernel() {}\n",
        )
        .unwrap();
        fs::write(
            ws.join("src/a.rs"),
            "pub fn caller_a() { let _ = CoreLedger {}; execute_turn_kernel(); }\n",
        )
        .unwrap();
        fs::write(
            ws.join("src/b.rs"),
            "pub fn caller_b() { let _ = CoreLedger {}; execute_turn_kernel(); }\n",
        )
        .unwrap();
        fs::write(ws.join("src/leaf.rs"), "pub fn unused_leaf() {}\n").unwrap();

        let (out, err) = tool_repo_map(&ws, &json!({}));
        assert!(!err, "{out}");
        let pos_core = out.find("src/core_engine.rs:").expect("core file present");
        let pos_leaf = out.find("src/leaf.rs:").expect("leaf file present");
        assert!(
            pos_core < pos_leaf,
            "expected central file to outrank leaf:\n{out}"
        );
        assert!(out.contains("L1: pub struct CoreLedger"), "{out}");

        let _ = fs::remove_dir_all(&ws);
    }
}
