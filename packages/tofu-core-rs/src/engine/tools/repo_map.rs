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
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use serde_json::{json, Value};
use tofu_harness_index::{HybridDoc, HybridIndex, HybridQuery, IndexScope, MemKv};
use tofu_project::read_tools_core::CompiledGitignore;
use tofu_resource_fabric::workspace_directory::ignored_directory;

use super::ast_parser::{
    doc_comment_from_lines, parse_file, ImportEdge, Language, ParsedFile, SymbolKind, SymbolNode,
};
use super::fs_ops::{looks_binary, relative_display_from_canonical, resolve_confined_path};
use super::search::glob_matches;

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
    let gitignore = CompiledGitignore::from_dir(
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
    let rel_prefix = relative_display_from_canonical(canonical_root, scope_dir);
    let rel_prefix = if scope_dir == canonical_root {
        ""
    } else {
        rel_prefix.as_str()
    };
    collect_source_files_rec(scope_dir, rel_prefix, &gitignore, &mut out);
    out
}

fn collect_source_files_rec(
    dir: &Path,
    rel_prefix: &str,
    gitignore: &CompiledGitignore,
    out: &mut Vec<(PathBuf, Language)>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<(String, PathBuf, Option<fs::FileType>)> = entries
        .filter_map(|e| e.ok())
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let ft = e.file_type().ok();
            (name, e.path(), ft)
        })
        .collect();
    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, path, ft) in children {
        let file_type = match ft {
            Some(ft) => ft,
            None => match fs::symlink_metadata(&path) {
                Ok(meta) => meta.file_type(),
                Err(_) => continue,
            },
        };
        if file_type.is_symlink() {
            continue;
        }
        let is_dir = file_type.is_dir();
        if is_dir && ignored_directory(&name) {
            continue;
        }
        let rel = if rel_prefix.is_empty() {
            name
        } else {
            let mut s = String::with_capacity(rel_prefix.len() + 1 + name.len());
            s.push_str(rel_prefix);
            s.push('/');
            s.push_str(&name);
            s
        };
        if !gitignore.is_empty() && gitignore.is_ignored(&rel, is_dir) {
            continue;
        }
        if is_dir {
            collect_source_files_rec(&path, &rel, gitignore, out);
        } else if file_type.is_file() {
            if let Some(lang) = Language::from_path(&path) {
                out.push((path, lang));
            }
        }
    }
}

/// Exact per-file freshness stamp `(mtime_ns, byte_len)` for zero-TTL
/// incremental AST and `tofu-harness-index` symbol-index invalidation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileStamp {
    pub mtime_ns: i128,
    pub byte_len: u64,
}

fn file_stamp_from_meta(meta: &fs::Metadata) -> FileStamp {
    let mtime_ns = meta
        .modified()
        .ok()
        .map(|t| match t.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i128,
            Err(err) => -(err.duration().as_nanos() as i128),
        })
        .unwrap_or(0);
    FileStamp {
        mtime_ns,
        byte_len: meta.len(),
    }
}

/// Ranked codebase symbol search hit returned by [`search_workspace_symbols`].
#[derive(Debug, Clone, PartialEq)]
pub struct SymbolSearchHit {
    pub rel: String,
    pub start_line: usize,
    pub end_line: usize,
    pub kind: String,
    pub name: String,
    pub qualified_name: String,
    pub signature: String,
    pub doc_preview: Option<String>,
    pub score: f64,
    pub matched_terms: Vec<String>,
}

struct CachedAstFile {
    stamp: FileStamp,
    language: Language,
    entry: Arc<IndexedSourceFile>,
    symbol_doc_ids: Vec<String>,
}

struct WorkspaceAstCache {
    files: HashMap<PathBuf, CachedAstFile>,
    kv: MemKv,
    symbol_index: HybridIndex,
    symbol_doc_count: usize,
    parse_count: u64,
}

impl WorkspaceAstCache {
    fn new() -> Self {
        let scope =
            IndexScope::from_prefix(b"tofu/code_symbols".to_vec()).expect("static scope prefix");
        Self {
            files: HashMap::new(),
            kv: MemKv::new(),
            symbol_index: HybridIndex::cosine(scope),
            symbol_doc_count: 0,
            parse_count: 0,
        }
    }

    fn delete_file_symbol_docs(&mut self, doc_ids: &[String]) {
        for doc_id in doc_ids {
            if self
                .symbol_index
                .delete(&mut self.kv, doc_id)
                .unwrap_or(false)
            {
                self.symbol_doc_count = self.symbol_doc_count.saturating_sub(1);
            }
        }
    }

    fn remove_cached_file(&mut self, path: &Path) {
        if let Some(old) = self.files.remove(path) {
            self.delete_file_symbol_docs(&old.symbol_doc_ids);
        }
    }

    fn index_file_symbols(&mut self, entry: &IndexedSourceFile) -> Vec<String> {
        if entry.parsed.symbols.is_empty() {
            return Vec::new();
        }
        let lines: Vec<_> = entry.source.lines().collect();
        let safe_rel = entry.rel.replace('\0', "_");
        let mut import_tokens: Vec<&str> = Vec::new();
        let mut seen_imports: HashSet<&str> = HashSet::new();
        for imp in &entry.parsed.imports {
            if !imp.raw_path.is_empty() && seen_imports.insert(imp.raw_path.as_str()) {
                import_tokens.push(imp.raw_path.as_str());
            }
            for name in &imp.imported_names {
                if !name.is_empty() && name != "*" && seen_imports.insert(name.as_str()) {
                    import_tokens.push(name.as_str());
                }
            }
        }
        let imports_summary = import_tokens.join(" ");
        let namespace = entry.parsed.language.name().to_owned();

        let mut doc_ids = Vec::with_capacity(entry.parsed.symbols.len());
        let mut docs = Vec::with_capacity(entry.parsed.symbols.len());
        for (sym_idx, sym) in entry.parsed.symbols.iter().enumerate() {
            let doc_id = format!("{safe_rel}#{}#{sym_idx}", sym.start_line);
            let doc_comment = doc_comment_from_lines(&lines, sym.start_line, entry.parsed.language);
            let doc_preview = doc_comment.as_deref().and_then(clean_doc_preview);

            let mut text = String::new();
            text.push_str(&sym.qualified_name);
            text.push(' ');
            if sym.name != sym.qualified_name {
                text.push_str(&sym.name);
                text.push(' ');
            }
            text.push_str(sym.kind.label());
            text.push(' ');
            text.push_str(&sym.signature);
            if let Some(ref doc) = doc_comment {
                text.push('\n');
                text.push_str(doc);
            }
            text.push('\n');
            text.push_str(&entry.rel);
            if !imports_summary.is_empty() {
                text.push('\n');
                text.push_str(&imports_summary);
            }

            let metadata = json!({
                "rel": entry.rel,
                "name": sym.name,
                "qualified_name": sym.qualified_name,
                "kind": sym.kind.label(),
                "start_line": sym.start_line,
                "end_line": sym.end_line,
                "signature": sym.signature,
                "doc": doc_preview,
            });

            doc_ids.push(doc_id.clone());
            docs.push(HybridDoc {
                id: doc_id,
                text,
                embedding: None,
                namespace: namespace.clone(),
                metadata,
                created_at_ms: 0,
            });
        }

        if self.symbol_index.upsert_batch(&mut self.kv, &docs).is_ok() {
            self.symbol_doc_count = self.symbol_doc_count.saturating_add(docs.len());
            return doc_ids;
        }
        Vec::new()
    }
}

fn clean_doc_preview(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let trimmed = line
            .trim()
            .trim_start_matches("///")
            .trim_start_matches("//!")
            .trim_start_matches("//")
            .trim_start_matches("/*")
            .trim_end_matches("*/")
            .trim_start_matches('*')
            .trim_start_matches('#')
            .trim();
        if trimmed.is_empty() || trimmed.starts_with('[') || trimmed.starts_with('@') {
            continue;
        }
        let clipped: String = trimmed.chars().take(120).collect();
        return Some(clipped);
    }
    None
}

fn workspace_ast_caches() -> &'static Mutex<HashMap<PathBuf, Arc<Mutex<WorkspaceAstCache>>>> {
    static CACHES: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<WorkspaceAstCache>>>>> =
        OnceLock::new();
    CACHES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn get_workspace_ast_cache(canonical_root: &Path) -> Arc<Mutex<WorkspaceAstCache>> {
    let mut map = workspace_ast_caches()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // `ResourceClass::Retention` hygiene: drop caches for deleted worktrees/directories.
    map.retain(|root, _| root.is_dir());
    Arc::clone(
        map.entry(canonical_root.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(WorkspaceAstCache::new()))),
    )
}

fn prune_ast_caches_locked(map: &mut HashMap<PathBuf, Arc<Mutex<WorkspaceAstCache>>>) -> usize {
    let before = map.len();
    map.retain(|root, _| root.is_dir());
    before.saturating_sub(map.len())
}

/// `ResourceClass::Retention` cleanup: evict AST & symbol caches belonging to
/// workspace/worktree directories that no longer exist on disk.
pub fn prune_ast_caches() -> usize {
    let mut map = workspace_ast_caches()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    prune_ast_caches_locked(&mut map)
}

/// Cumulative count of per-file AST parses performed for `workspace` in the
/// incremental `FileStamp` cache (useful for telemetry and deterministic tests).
pub fn ast_cache_parse_count(workspace: &Path) -> u64 {
    let Ok(canonical_root) = fs::canonicalize(workspace) else {
        return 0;
    };
    let map = workspace_ast_caches()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(cache_arc) = map.get(&canonical_root).cloned() else {
        return 0;
    };
    drop(map);
    let cache = cache_arc.lock().unwrap_or_else(|e| e.into_inner());
    cache.parse_count
}

fn sync_workspace_ast_cache(
    canonical_root: &Path,
    scope_dir: &Path,
    focus: Option<&str>,
) -> Vec<Arc<IndexedSourceFile>> {
    let root = fs::canonicalize(canonical_root).unwrap_or_else(|_| canonical_root.to_path_buf());
    let canonical_scope = fs::canonicalize(scope_dir).unwrap_or_else(|_| scope_dir.to_path_buf());
    let source_files = collect_workspace_source_files(&root, &canonical_scope);
    let focus_lower = focus
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);

    let cache_arc = get_workspace_ast_cache(&root);
    let mut cache = cache_arc.lock().unwrap_or_else(|e| e.into_inner());

    let mut seen_paths: HashSet<PathBuf> = HashSet::with_capacity(source_files.len());
    let mut matched: Vec<Arc<IndexedSourceFile>> = Vec::with_capacity(source_files.len());

    for (path, lang) in source_files {
        let Ok(meta) = fs::metadata(&path) else {
            cache.remove_cached_file(&path);
            continue;
        };
        let stamp = file_stamp_from_meta(&meta);
        seen_paths.insert(path.clone());

        let cached_hit = cache.files.get(&path).and_then(|cached| {
            (cached.stamp == stamp && cached.language == lang).then(|| Arc::clone(&cached.entry))
        });

        let entry_arc = if let Some(hit) = cached_hit {
            hit
        } else {
            let Ok(bytes) = fs::read(&path) else {
                cache.remove_cached_file(&path);
                continue;
            };
            if looks_binary(&bytes) {
                cache.remove_cached_file(&path);
                continue;
            }
            let rel = relative_display_from_canonical(&root, &path);
            let source = String::from_utf8_lossy(&bytes).into_owned();
            let parsed = parse_file(&source, lang);
            cache.parse_count = cache.parse_count.saturating_add(1);
            cache.remove_cached_file(&path);

            let entry = Arc::new(IndexedSourceFile {
                path: path.clone(),
                rel,
                source,
                parsed,
            });
            let symbol_doc_ids = cache.index_file_symbols(&entry);
            cache.files.insert(
                path.clone(),
                CachedAstFile {
                    stamp,
                    language: lang,
                    entry: Arc::clone(&entry),
                    symbol_doc_ids,
                },
            );
            entry
        };

        if let Some(ref f) = focus_lower {
            if !entry_arc.rel.to_lowercase().contains(f) {
                continue;
            }
        }
        matched.push(entry_arc);
    }

    // Evict any cached entries within `canonical_scope` that were deleted or became ignored.
    let stale_paths: Vec<PathBuf> = cache
        .files
        .keys()
        .filter(|p| {
            (p.as_path() == canonical_scope.as_path() || p.starts_with(&canonical_scope))
                && !seen_paths.contains(*p)
        })
        .cloned()
        .collect();
    for stale in stale_paths {
        cache.remove_cached_file(&stale);
    }

    matched
}

/// Parse every readable UTF-8 non-binary workspace source file under `scope_dir`
/// into an incremental `FileStamp`-invalidated AST index (zero TTLs, zero arbitrary
/// file caps; modifying 1 file re-parses strictly 1 file).
pub fn index_workspace_ast(
    canonical_root: &Path,
    scope_dir: &Path,
    focus: Option<&str>,
) -> Vec<IndexedSourceFile> {
    sync_workspace_ast_cache(canonical_root, scope_dir, focus)
        .into_iter()
        .map(|arc| (*arc).clone())
        .collect()
}

/// Query the per-workspace incremental `tofu_harness_index::HybridIndex` over
/// AST symbol definitions (`qualified_name`, `signature`, doc comments, imports,
/// and path), returning ranked `file:start_line-end_line` symbol spans.
pub fn search_workspace_symbols(
    canonical_root: &Path,
    scope_dir: &Path,
    query: &str,
    file_glob: Option<&str>,
    limit: usize,
) -> Result<Vec<SymbolSearchHit>, String> {
    let trimmed = query.trim();
    if trimmed.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }

    let root = fs::canonicalize(canonical_root).unwrap_or_else(|_| canonical_root.to_path_buf());
    let canonical_scope = fs::canonicalize(scope_dir).unwrap_or_else(|_| scope_dir.to_path_buf());

    // Refresh incremental FileStamp AST cache & HybridIndex in O(stat) on warm cache.
    let _ = sync_workspace_ast_cache(&root, &canonical_scope, None);

    let scope_is_file = canonical_scope.is_file();
    let scope_rel = if canonical_scope == root {
        String::new()
    } else {
        relative_display_from_canonical(&root, &canonical_scope)
    };
    let needs_post_filter = !scope_rel.is_empty() || file_glob.is_some();

    let cache_arc = get_workspace_ast_cache(&root);
    let cache = cache_arc.lock().unwrap_or_else(|e| e.into_inner());
    let fetch_limit = if needs_post_filter {
        cache.symbol_doc_count.max(limit).max(1)
    } else {
        limit.max(1)
    };

    let raw_hits = cache
        .symbol_index
        .search(&cache.kv, &HybridQuery::text(trimmed, fetch_limit))
        .map_err(|err| format!("symbol index search failed: {err}"))?;

    let scope_prefix = if scope_rel.is_empty() || scope_is_file {
        String::new()
    } else {
        format!("{}/", scope_rel.trim_end_matches('/'))
    };

    let mut out = Vec::with_capacity(limit.min(raw_hits.len()));
    for hit in raw_hits {
        let Some(rel) = hit.metadata.get("rel").and_then(Value::as_str) else {
            continue;
        };
        if !scope_rel.is_empty() {
            if scope_is_file {
                if rel != scope_rel {
                    continue;
                }
            } else if rel != scope_rel && !rel.starts_with(&scope_prefix) {
                continue;
            }
        }
        if let Some(glob_pat) = file_glob {
            if !glob_matches(glob_pat, rel) {
                continue;
            }
        }
        let start_line = hit
            .metadata
            .get("start_line")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(1);
        let end_line = hit
            .metadata
            .get("end_line")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(start_line);
        let kind = hit
            .metadata
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("symbol")
            .to_owned();
        let name = hit
            .metadata
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let qualified_name = hit
            .metadata
            .get("qualified_name")
            .and_then(Value::as_str)
            .unwrap_or(&name)
            .to_owned();
        let signature = hit
            .metadata
            .get("signature")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let doc_preview = hit
            .metadata
            .get("doc")
            .and_then(Value::as_str)
            .map(str::to_owned);

        out.push(SymbolSearchHit {
            rel: rel.to_owned(),
            start_line,
            end_line,
            kind,
            name,
            qualified_name,
            signature,
            doc_preview,
            score: hit.bm25_score.unwrap_or(hit.score),
            matched_terms: hit.matched_terms,
        });
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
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
        Err(err) => {
            return (
                format!(
                    "Error: workspace root unavailable ({}): {err}",
                    workspace.display()
                ),
                true,
            )
        }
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
    fn repo_map_missing_workspace_error_names_the_root_path() {
        let missing = std::env::temp_dir().join(format!(
            "tofu-repomap-missing-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&missing);
        let (out, err) = tool_repo_map(&missing, &json!({}));
        assert!(err, "{out}");
        assert!(out.contains("workspace root unavailable"), "{out}");
        assert!(
            out.contains(&missing.display().to_string()),
            "missing workspace error must name the path: {out}"
        );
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

    #[test]
    fn incremental_file_stamp_ast_cache_reparses_strictly_one_modified_file_and_updates_symbol_index(
    ) {
        let ws = std::env::temp_dir().join(format!(
            "tofu-repomap-inc-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&ws);
        fs::create_dir_all(ws.join("src")).unwrap();

        for i in 0..8 {
            let body = if i == 3 {
                "/// Legacy frobnicator placeholder.\npub fn obsolete_frobnicator_token(v: usize) -> usize { v + 3 }\n".to_owned()
            } else {
                format!(
                    "/// Module {i} worker helper.\npub fn helper_module_{i}(v: usize) -> usize {{ v + {i} }}\n"
                )
            };
            fs::write(ws.join(format!("src/mod_{i}.rs")), body).unwrap();
        }
        let canon = fs::canonicalize(&ws).unwrap();

        // Cold pass parses all 8 files.
        let first = index_workspace_ast(&canon, &canon, None);
        assert_eq!(first.len(), 8);
        assert_eq!(ast_cache_parse_count(&ws), 8);

        // Second pass with no edits re-parses strictly 0 files!
        let second = index_workspace_ast(&canon, &canon, None);
        assert_eq!(second.len(), 8);
        assert_eq!(ast_cache_parse_count(&ws), 8);

        // Edit strictly 1 file (different byte_len) -> re-parses strictly 1 file!
        fs::write(
            ws.join("src/mod_3.rs"),
            "/// Verifies JWT bearer cryptographic signature claims.\npub fn verify_jwt_signature_claims(token: &str) -> bool { !token.is_empty() }\n",
        )
        .unwrap();
        let third = index_workspace_ast(&canon, &canon, None);
        assert_eq!(third.len(), 8);
        assert_eq!(
            ast_cache_parse_count(&ws),
            9,
            "modifying 1 file must re-parse strictly 1 file"
        );

        // HybridIndex reflects updated symbol and purged old symbol immediately.
        let hits =
            search_workspace_symbols(&canon, &canon, "jwt signature claims", None, 5).unwrap();
        assert!(!hits.is_empty());
        assert_eq!(hits[0].rel, "src/mod_3.rs");
        assert_eq!(hits[0].name, "verify_jwt_signature_claims");

        let old_hits =
            search_workspace_symbols(&canon, &canon, "obsolete_frobnicator", None, 5).unwrap();
        assert!(
            !old_hits
                .iter()
                .any(|h| h.name == "obsolete_frobnicator_token"),
            "stale symbol from modified file must be removed: {old_hits:?}"
        );
        assert!(
            old_hits.is_empty(),
            "unique stale symbol must yield zero hits after replacement: {old_hits:?}"
        );

        // Deleting 1 file parses 0 files and removes its symbols from the index.
        fs::remove_file(ws.join("src/mod_3.rs")).unwrap();
        let fourth = index_workspace_ast(&canon, &canon, None);
        assert_eq!(fourth.len(), 7);
        assert_eq!(ast_cache_parse_count(&ws), 9);
        let after_del =
            search_workspace_symbols(&canon, &canon, "verify_jwt_signature_claims", None, 5)
                .unwrap();
        assert!(after_del.is_empty());

        assert!(
            workspace_ast_caches()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&canon),
            "indexed workspace must be resident before removal"
        );
        let _ = fs::remove_dir_all(&ws);
        // Evict deleted workspace from the process-global cache. Under parallel
        // `cargo test --lib`, a sibling test's `get_workspace_ast_cache` may
        // have opportunistically evicted `canon` first, so assert absence from
        // the global map and exercise `prune_ast_caches_locked` directly for
        // the exact eviction count and live-entry retention contract.
        let _ = prune_ast_caches();
        assert!(
            !workspace_ast_caches()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&canon),
            "deleted workspace must not remain in the AST cache after pruning"
        );

        let live_dir = std::env::temp_dir();
        let mut isolated = HashMap::new();
        isolated.insert(
            canon.clone(),
            Arc::new(Mutex::new(WorkspaceAstCache::new())),
        );
        isolated.insert(
            live_dir.clone(),
            Arc::new(Mutex::new(WorkspaceAstCache::new())),
        );
        assert_eq!(prune_ast_caches_locked(&mut isolated), 1);
        assert!(!isolated.contains_key(&canon));
        assert!(isolated.contains_key(&live_dir));
    }
}
