//! Pure-Rust structural `repo_map` tool powered by `ast_parser`:
//! extracts multi-language AST symbol outlines (signatures, hierarchy, exact
//! `start_line..=end_line` spans, and import edges — never function bodies) and
//! ranks workspace source files by true cross-file import + AST identifier
//! reference PageRank centrality.
//!
//! Standing invariants (Principles 3 & 5):
//! - `#![forbid(unsafe_code)]`
//! - Zero internal file-count, file-byte, symbol-count, or output-char caps:
//!   every real workspace source file is indexed unless explicitly filtered by
//!   caller-supplied `path`, `focus`, or `max_files`.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use tofu_project::read_tools_core::{gitignore_match, load_gitignore_patterns};
use tofu_resource_fabric::workspace_directory::ignored_directory;

use super::ast_parser::{parse_file, ImportEdge, Language, ParsedFile, SymbolKind, SymbolNode};
use super::fs_ops::{looks_binary, resolve_confined_path, workspace_relative_display};

#[derive(Debug, Clone)]
pub struct SymbolDef {
    pub name: String,
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub parent: Option<String>,
    pub line: usize,
    pub end_line: usize,
    pub signature: String,
}

impl From<&SymbolNode> for SymbolDef {
    fn from(node: &SymbolNode) -> Self {
        Self {
            name: node.name.clone(),
            qualified_name: node.qualified_name.clone(),
            kind: node.kind,
            parent: node.parent.clone(),
            line: node.start_line,
            end_line: node.end_line,
            signature: node.signature.clone(),
        }
    }
}

/// Indexed AST record for one workspace source file (shared by `repo_map` and
/// pure-Rust `code_symbols` fallbacks).
#[derive(Debug, Clone)]
pub struct IndexedSourceFile {
    pub path: PathBuf,
    pub rel: String,
    pub source: String,
    pub parsed: ParsedFile,
}

/// Extract language-aware structural AST definitions with exact 1-based line
/// spans and normalized signatures (zero arbitrary per-file symbol cap).
pub fn extract_file_definitions(text: &str, ext: &str) -> Vec<SymbolDef> {
    let Some(lang) = Language::from_ext(ext) else {
        return Vec::new();
    };
    let parsed = parse_file(text, lang);
    parsed.symbols.iter().map(SymbolDef::from).collect()
}

/// Recursively collect every non-ignored workspace source file under `scope_dir`
/// (zero arbitrary file-count or byte-size caps).
pub fn collect_workspace_source_files(
    canonical_root: &Path,
    scope_dir: &Path,
) -> Vec<(PathBuf, Language)> {
    let gitignore = load_gitignore_patterns(
        &canonical_root.to_string_lossy(),
        &[".gitignore".to_owned()],
    );
    let mut out = Vec::new();
    if scope_dir.is_file() {
        if let Some(lang) = Language::from_path(scope_dir) {
            out.push((scope_dir.to_path_buf(), lang));
        }
        return out;
    }
    collect_source_files_rec(canonical_root, scope_dir, &gitignore, &mut out);
    out
}

fn collect_source_files_rec(
    canonical_root: &Path,
    dir: &Path,
    gitignore: &[(String, bool)],
    out: &mut Vec<(PathBuf, Language)>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<(String, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .collect();
    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, path) in children {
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
            collect_source_files_rec(canonical_root, &path, gitignore, out);
        } else if let Some(lang) = Language::from_path(&path) {
            out.push((path, lang));
        }
    }
}

/// Parse every readable UTF-8 non-binary workspace source file under `scope_dir`
/// into an AST index (respecting optional `focus` path substring filter).
pub fn index_workspace_ast(
    canonical_root: &Path,
    scope_dir: &Path,
    focus: Option<&str>,
) -> Vec<IndexedSourceFile> {
    let source_files = collect_workspace_source_files(canonical_root, scope_dir);
    let focus_lower = focus
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    let mut entries = Vec::with_capacity(source_files.len());
    for (path, lang) in source_files {
        let rel = workspace_relative_display(canonical_root, &path);
        if let Some(ref f) = focus_lower {
            if !rel.to_lowercase().contains(f) {
                continue;
            }
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        if looks_binary(&bytes) {
            continue;
        }
        let source = String::from_utf8_lossy(&bytes).into_owned();
        let parsed = parse_file(&source, lang);
        entries.push(IndexedSourceFile {
            path,
            rel,
            source,
            parsed,
        });
    }
    entries
}

pub(super) fn repo_map_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {
                "type": "string",
                "description": "Optional subdirectory or file inside the workspace to map."
            },
            "focus": {
                "type": "string",
                "description": "Optional substring filter matching file paths."
            },
            "max_files": {
                "type": "integer",
                "minimum": 1,
                "description": "Optional caller limit on ranked files returned (omit for all indexed files)."
            }
        }
    })
}

/// Build module-path lookup keys for a file's workspace-relative path so
/// cross-file `ImportEdge`s resolve cleanly across Rust, TS/JS, Python, Go, and C/C++/Java.
fn register_file_module_keys(rel: &str, file_idx: usize, map: &mut HashMap<String, Vec<usize>>) {
    let mut insert = |key: String| {
        if !key.is_empty() {
            let bucket = map.entry(key).or_default();
            if bucket.last().copied() != Some(file_idx) {
                bucket.push(file_idx);
            }
        }
    };

    let normalized = rel.replace('\\', "/");
    insert(normalized.clone());
    if let Some(base) = normalized.rsplit('/').next() {
        insert(base.to_owned());
    }

    let without_ext = match normalized.rsplit_once('.') {
        Some((stem, _)) => stem,
        None => normalized.as_str(),
    };
    let parts: Vec<&str> = without_ext.split('/').filter(|p| !p.is_empty()).collect();
    // Register every trailing path suffix (e.g. `engine/tools/fs_ops`, `tools/fs_ops`, `fs_ops`)
    for start in 0..parts.len() {
        let joined = parts[start..].join("/");
        insert(joined);
    }

    // For index/module entry files (`mod.rs`, `lib.rs`, `index.*`, `__init__.py`), also register parent dir suffixes
    if let Some(&last) = parts.last() {
        if matches!(last, "mod" | "lib" | "index" | "__init__") && parts.len() >= 2 {
            let parent_parts = &parts[..parts.len() - 1];
            for start in 0..parent_parts.len() {
                insert(parent_parts[start..].join("/"));
            }
        }
    }
}

/// Resolve an `ImportEdge` from `from_rel` to candidate indexed file indices.
fn resolve_import_targets(
    from_rel: &str,
    from_lang: Language,
    edge: &ImportEdge,
    module_to_files: &HashMap<String, Vec<usize>>,
) -> Vec<usize> {
    let raw = edge.raw_path.trim();
    if raw.is_empty() {
        return Vec::new();
    }

    let mut candidates: Vec<String> = Vec::new();
    match from_lang {
        Language::Rust => {
            // Normalize `crate::a::b`, `super::a`, `self::a`
            let parent_dir = Path::new(from_rel)
                .parent()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            if let Some(rest) = raw.strip_prefix("self::") {
                let tail = rest.replace("::", "/");
                if !parent_dir.is_empty() {
                    candidates.push(format!("{parent_dir}/{tail}"));
                }
                candidates.push(tail);
            } else if raw.starts_with("super::") {
                let mut dir_parts: Vec<&str> =
                    parent_dir.split('/').filter(|s| !s.is_empty()).collect();
                let mut rest = raw;
                // In Rust, `super::` inside a non-mod.rs file goes to parent dir (same dir for siblings);
                // inside `mod.rs`/`lib.rs` it goes up one directory.
                let is_dir_mod = matches!(
                    Path::new(from_rel).file_stem().and_then(|s| s.to_str()),
                    Some("mod" | "lib" | "main")
                );
                let mut hops = 0usize;
                while let Some(next) = rest.strip_prefix("super::") {
                    hops += 1;
                    rest = next;
                }
                let pop_count = if is_dir_mod {
                    hops
                } else {
                    hops.saturating_sub(1)
                };
                for _ in 0..pop_count {
                    dir_parts.pop();
                }
                let tail = rest.replace("::", "/");
                if !dir_parts.is_empty() {
                    candidates.push(format!("{}/{tail}", dir_parts.join("/")));
                }
                candidates.push(tail);
            } else {
                let stripped = raw.strip_prefix("crate::").unwrap_or(raw);
                candidates.push(stripped.replace("::", "/"));
            }
            // Also try imported names as submodule files (e.g. `use super::fs_ops;` or `mod ast_parser;`)
            for name in &edge.imported_names {
                if !name.is_empty() && name != "*" && name != "self" {
                    let base = candidates.first().cloned().unwrap_or_default();
                    if !base.is_empty() && !base.ends_with(name) {
                        candidates.push(format!("{base}/{name}"));
                    }
                    candidates.push(name.clone());
                }
            }
        }
        Language::TypeScript => {
            if raw.starts_with("./") || raw.starts_with("../") {
                let parent_dir = Path::new(from_rel)
                    .parent()
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                let mut stack: Vec<&str> =
                    parent_dir.split('/').filter(|s| !s.is_empty()).collect();
                for seg in raw.split('/') {
                    match seg {
                        "" | "." => {}
                        ".." => {
                            stack.pop();
                        }
                        other => stack.push(other),
                    }
                }
                let resolved = stack.join("/");
                let no_ext = resolved
                    .strip_suffix(".js")
                    .or_else(|| resolved.strip_suffix(".ts"))
                    .or_else(|| resolved.strip_suffix(".tsx"))
                    .or_else(|| resolved.strip_suffix(".jsx"))
                    .unwrap_or(&resolved);
                candidates.push(no_ext.to_owned());
            } else {
                candidates.push(raw.to_owned());
            }
        }
        Language::Python => {
            let trimmed = raw.trim_start_matches('.');
            let dots = raw.len() - trimmed.len();
            if dots > 0 {
                let parent_dir = Path::new(from_rel)
                    .parent()
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                let mut stack: Vec<&str> =
                    parent_dir.split('/').filter(|s| !s.is_empty()).collect();
                for _ in 1..dots {
                    stack.pop();
                }
                if !trimmed.is_empty() {
                    for seg in trimmed.split('.') {
                        stack.push(seg);
                    }
                }
                candidates.push(stack.join("/"));
            }
            if !trimmed.is_empty() {
                candidates.push(trimmed.replace('.', "/"));
            }
        }
        Language::Go => {
            candidates.push(raw.to_owned());
            if let Some(last) = raw.rsplit('/').next() {
                candidates.push(last.to_owned());
            }
        }
        Language::CLike(_) => {
            candidates.push(raw.replace('.', "/"));
            let without_ext = match raw.rsplit_once('.') {
                Some((stem, _)) => stem,
                None => raw,
            };
            candidates.push(without_ext.replace('.', "/"));
        }
    }

    // Prefer the most specific candidate match first
    for cand in &candidates {
        if let Some(hits) = module_to_files.get(cand) {
            return hits.clone();
        }
    }
    // Fallback: progressively trim leading segments of the primary candidate
    if let Some(primary) = candidates.first() {
        let segs: Vec<&str> = primary.split('/').filter(|s| !s.is_empty()).collect();
        for start in 1..segs.len() {
            let sub = segs[start..].join("/");
            if let Some(hits) = module_to_files.get(&sub) {
                return hits.clone();
            }
        }
    }
    Vec::new()
}

/// Rank indexed source files by PageRank centrality over true cross-file
/// AST `ImportEdge`s and non-comment/non-string AST identifier references.
pub fn rank_indexed_files(entries: &[IndexedSourceFile]) -> Vec<f64> {
    let n = entries.len();
    if n == 0 {
        return Vec::new();
    }

    let mut def_to_files: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut module_to_files: HashMap<String, Vec<usize>> = HashMap::new();
    for (file_idx, entry) in entries.iter().enumerate() {
        register_file_module_keys(&entry.rel, file_idx, &mut module_to_files);
        let mut seen_defs: HashSet<&str> = HashSet::new();
        for sym in &entry.parsed.symbols {
            if sym.name.len() >= 2 && seen_defs.insert(sym.name.as_str()) {
                def_to_files
                    .entry(sym.name.as_str())
                    .or_default()
                    .push(file_idx);
            }
        }
    }

    let n_f64 = n as f64;
    let mut out_edges: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n];
    for (u, entry) in entries.iter().enumerate() {
        let mut weights: BTreeMap<usize, f64> = BTreeMap::new();

        // 1. Direct cross-file AST import edges (unit mass per resolved import)
        for imp in &entry.parsed.imports {
            let targets =
                resolve_import_targets(&entry.rel, entry.parsed.language, imp, &module_to_files);
            let distinct_targets: Vec<usize> = targets.into_iter().filter(|&v| v != u).collect();
            if !distinct_targets.is_empty() {
                let w = 1.0 / (distinct_targets.len() as f64);
                for v in distinct_targets {
                    *weights.entry(v).or_insert(0.0) += w;
                }
            }
        }

        // 2. AST-derived non-comment, non-string identifier reference edges (smooth IDF weighting, zero magic cutoffs)
        let mut ref_names: HashSet<&str> = HashSet::new();
        for occ in &entry.parsed.references {
            if occ.name.len() >= 2 {
                ref_names.insert(occ.name.as_str());
            }
        }
        for ident in ref_names {
            let Some(targets) = def_to_files.get(ident) else {
                continue;
            };
            let target_count = targets.len() as f64;
            let idf = (1.0 + n_f64 / target_count).ln();
            let w = idf / target_count;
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

    // Standard Brin-Page PageRank (d = 0.85), iterating to numerical convergence (L1 < 1e-9).
    let damping = 0.85f64;
    let base = (1.0 - damping) / n_f64;
    let mut rank = vec![1.0 / n_f64; n];
    for _ in 0..100 {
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
        let dangling_share = damping * dangling / n_f64;
        let mut delta = 0.0;
        for (i, r) in next.iter_mut().enumerate() {
            *r += dangling_share;
            delta += (*r - rank[i]).abs();
        }
        rank = next;
        if delta < 1e-9 {
            break;
        }
    }
    rank
}

/// Format a file's AST symbol outline with hierarchical nesting and exact line spans.
pub fn format_symbol_outline(symbols: &[SymbolNode]) -> String {
    let mut out = String::new();
    for sym in symbols {
        let indent = if sym.parent.is_some() { "    " } else { "  " };
        let span = if sym.end_line > sym.start_line {
            format!("L{}-L{}", sym.start_line, sym.end_line)
        } else {
            format!("L{}", sym.start_line)
        };
        out.push_str(&format!("{indent}{span}: {}\n", sym.signature));
    }
    out
}

/// Execute `repo_map` returning a PageRank-ordered structural AST outline.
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
        .filter(|s| !s.is_empty());
    let max_files = args
        .get("max_files")
        .or_else(|| args.get("maxFiles"))
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n >= 1);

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

    let entries: Vec<IndexedSourceFile> = index_workspace_ast(&canonical_root, &scope_dir, focus)
        .into_iter()
        .filter(|e| !e.parsed.symbols.is_empty())
        .collect();

    if entries.is_empty() {
        return ("(no source definitions found in scope)".into(), false);
    }

    let rank = rank_indexed_files(&entries);
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by(|&a, &b| {
        rank[b]
            .partial_cmp(&rank[a])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| entries[a].rel.cmp(&entries[b].rel))
    });

    let total_symbols: usize = entries.iter().map(|e| e.parsed.symbols.len()).sum();
    let limit = max_files.unwrap_or(order.len());
    let mut out = String::new();
    out.push_str(&format!(
        "# Repo Map ({} source files indexed, {} AST symbols, ranked by cross-file import + reference centrality)\n",
        entries.len(),
        total_symbols
    ));
    for idx in order.into_iter().take(limit) {
        let entry = &entries[idx];
        out.push_str(&format!("\n{}:\n", entry.rel));
        out.push_str(&format_symbol_outline(&entry.parsed.symbols));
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

    #[test]
    fn repo_map_ignores_comment_and_string_mentions_for_pagerank_and_has_no_symbol_or_output_caps()
    {
        let ws = std::env::temp_dir().join(format!(
            "tofu-repomap-nocap-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&ws);
        fs::create_dir_all(ws.join("src")).unwrap();

        // Real central file with > 100 symbols (previously silently truncated at 80!)
        let mut big = String::from("pub struct RealCore {}\n");
        for i in 0..120 {
            big.push_str(&format!(
                "pub fn core_helper_{i}(x: usize) -> usize {{ x + {i} }}\n"
            ));
        }
        fs::write(ws.join("src/real_core.rs"), &big).unwrap();

        // Decoy file whose symbol is ONLY mentioned inside comments & raw strings of callers
        fs::write(ws.join("src/decoy.rs"), "pub struct DecoyPhantom {}\n").unwrap();

        for i in 0..5 {
            fs::write(
                ws.join(format!("src/caller_{i}.rs")),
                "use super::real_core::RealCore;\n// DecoyPhantom DecoyPhantom DecoyPhantom\npub fn run() {\n    let s = r#\"DecoyPhantom DecoyPhantom\"#;\n    let _ = (RealCore {}, s);\n}\n",
            )
            .unwrap();
        }

        let (out, err) = tool_repo_map(&ws, &json!({}));
        assert!(!err, "{out}");
        assert!(
            out.contains("core_helper_119"),
            "all 120 symbols must be emitted without silent 80-symbol cap"
        );
        let pos_real = out.find("src/real_core.rs:").unwrap();
        let pos_decoy = out.find("src/decoy.rs:").unwrap();
        assert!(
            pos_real < pos_decoy,
            "real_core imported/referenced in code must outrank decoy only named in comments/strings:\n{out}"
        );

        let _ = fs::remove_dir_all(&ws);
    }
}
