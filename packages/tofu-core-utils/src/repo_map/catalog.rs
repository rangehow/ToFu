//! Canonical extension catalogs, stop-word lists, generated-file markers,
//! and test-path classification rules for `repo_map`.

use crate::repo_map::wire::PyStr;

pub const SKIP_EXTENSIONS: &[&str] = &[
    ".a", ".bib", ".bin", ".bmp", ".cfg", ".css", ".csv", ".dll", ".dylib", ".eot", ".exe", ".gif",
    ".gz", ".html", ".ico", ".ini", ".jpeg", ".jpg", ".json", ".less", ".lock", ".map", ".md",
    ".mp3", ".mp4", ".o", ".pdf", ".png", ".psv", ".pyc", ".pyo", ".rst", ".scss", ".so", ".svg",
    ".tar", ".tex", ".toml", ".tsv", ".ttf", ".txt", ".wasm", ".wav", ".webp", ".whl", ".woff",
    ".woff2", ".xml", ".yaml", ".yml", ".zip",
];

pub const STOP_WORDS: &[&str] = &[
    "args", "build", "callback", "cls", "config", "context", "create", "data", "delete", "error",
    "get", "handle", "index", "init", "item", "key", "kwargs", "load", "logger", "main", "make",
    "manager", "match", "new", "node", "obj", "params", "process", "request", "response", "result",
    "results", "run", "save", "self", "set", "setup", "start", "state", "stop", "test", "tests",
    "update", "value",
];

/// Generated catalog extensions matching `lib/repo_map/_native_catalog.py`
/// (from grep-ast 0.9.0; kept in exact parity with `CATALOG_EXTENSIONS`).
/// Note: `_native_source_admission.is_code_path` lowercases the extension
/// before testing membership in `CATALOG_EXTENSIONS` (note `.R` / `.XCompose`
/// in the original set are case-sensitive in Python, so we match exact lowercase
/// membership identically!).
pub const CATALOG_EXTENSIONS: &[&str] = &[
    ".R",
    ".XCompose",
    ".adb",
    ".ads",
    ".agda",
    ".as",
    ".asm",
    ".astro",
    ".bash",
    ".bb",
    ".bbappend",
    ".bbclass",
    ".bean",
    ".bib",
    ".bicep",
    ".bzl",
    ".c",
    ".cairo",
    ".capnp",
    ".cc",
    ".chatito",
    ".cl",
    ".clar",
    ".clj",
    ".cljc",
    ".cljs",
    ".cls",
    ".cmake",
    ".cpon",
    ".cpp",
    ".cs",
    ".css",
    ".csv",
    ".cu",
    ".cuh",
    ".cxx",
    ".d",
    ".dart",
    ".dtd",
    ".edn",
    ".el",
    ".elm",
    ".erl",
    ".ex",
    ".exs",
    ".f",
    ".f03",
    ".f08",
    ".f90",
    ".f95",
    ".fc",
    ".fir",
    ".fish",
    ".fnl",
    ".frag",
    ".gd",
    ".gitattributes",
    ".gitcommit",
    ".gitignore",
    ".gleam",
    ".glsl",
    ".gn",
    ".gni",
    ".go",
    ".groovy",
    ".h",
    ".h++",
    ".ha",
    ".hack",
    ".hcl",
    ".heex",
    ".hlsl",
    ".hpp",
    ".hrl",
    ".hs",
    ".htm",
    ".html",
    ".hx",
    ".hxx",
    ".hypr",
    ".ino",
    ".inputrc",
    ".ispc",
    ".janet",
    ".java",
    ".jl",
    ".js",
    ".jsdoc",
    ".json",
    ".jsonnet",
    ".jsx",
    ".kdl",
    ".kt",
    ".kts",
    ".launch",
    ".ld",
    ".libsonnet",
    ".lisp",
    ".ll",
    ".lua",
    ".luadoc",
    ".luap",
    ".luau",
    ".m",
    ".magik",
    ".markdown",
    ".mat",
    ".md",
    ".mermaid",
    ".mjs",
    ".mk",
    ".ml",
    ".mli",
    ".mm",
    ".ninja",
    ".nix",
    ".nqc",
    ".nut",
    ".odin",
    ".org",
    ".pas",
    ".pem",
    ".pgn",
    ".php",
    ".pl",
    ".pm",
    ".po",
    ".pony",
    ".pot",
    ".pp",
    ".printf",
    ".prisma",
    ".properties",
    ".proto",
    ".ps1",
    ".psm1",
    ".psv",
    ".purs",
    ".py",
    ".qml",
    ".r",
    ".rb",
    ".re2c",
    ".rkt",
    ".ron",
    ".rq",
    ".rs",
    ".rst",
    ".rules",
    ".s",
    ".sc",
    ".scala",
    ".scm",
    ".scss",
    ".sh",
    ".smali",
    ".smithy",
    ".sol",
    ".sql",
    ".ss",
    ".sty",
    ".sv",
    ".svelte",
    ".svg",
    ".swift",
    ".tal",
    ".tcl",
    ".td",
    ".tex",
    ".tf",
    ".tfvars",
    ".thrift",
    ".toml",
    ".ts",
    ".tsv",
    ".tsx",
    ".twig",
    ".typ",
    ".ungram",
    ".v",
    ".vert",
    ".vhd",
    ".vhdl",
    ".vim",
    ".vimrc",
    ".vue",
    ".wgsl",
    ".xml",
    ".xsl",
    ".yuck",
    ".zig",
    ".zsh",
];

const GENERATED_MARKERS: &[&str] = &[
    "generated",
    ".min.js",
    ".min.css",
    ".bundle.js",
    "app-runtime.js",
    "/dist/",
    "/build/",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock",
];

const TEST_DIR_NAMES: &[&str] = &["tests", "test", "spec", "e2e", "specs", "__tests__"];

const TEST_NAME_PREFIXES: &[&str] = &["conftest.py", "test_", "spec_"];

const TEST_NAME_SUFFIXES: &[&str] = &[
    "_test.py",
    "_spec.py",
    ".test.ts",
    ".spec.ts",
    ".test.tsx",
    ".spec.tsx",
    ".test.js",
    ".spec.js",
    "_test.go",
    "_test.rs",
];

pub fn is_skip_extension(ext: &str) -> bool {
    SKIP_EXTENSIONS.binary_search(&ext).is_ok()
}

pub fn is_stop_word(word: &str) -> bool {
    STOP_WORDS.binary_search(&word).is_ok()
}

pub fn is_in_catalog(ext: &str) -> bool {
    CATALOG_EXTENSIONS.binary_search(&ext).is_ok()
}

pub fn is_generated(rel_path: &PyStr) -> bool {
    let lower = rel_path.to_lowercase();
    GENERATED_MARKERS.iter().any(|m| lower.contains_ascii(m))
}

/// Match Python's `outline._is_test_path(rel_path)` on path parts.
pub fn is_test_path(rel_path: &PyStr) -> bool {
    let lower = rel_path.to_lowercase();
    let slash = u32::from(b'/');
    let backslash = u32::from(b'\\');
    let parts: Vec<&[u32]> = lower
        .codepoints()
        .split(|&cp| cp == slash || cp == backslash)
        .collect();
    if parts.len() > 1 {
        for &part in &parts[..parts.len() - 1] {
            if part_matches_any_ascii(part, TEST_DIR_NAMES) {
                return true;
            }
        }
    }
    let Some(&name) = parts.last() else {
        return false;
    };
    TEST_NAME_PREFIXES
        .iter()
        .any(|p| starts_with_ascii(name, p))
        || TEST_NAME_SUFFIXES.iter().any(|s| ends_with_ascii(name, s))
}

fn part_matches_any_ascii(part: &[u32], choices: &[&str]) -> bool {
    choices.iter().any(|choice| {
        part.len() == choice.len()
            && part
                .iter()
                .zip(choice.bytes())
                .all(|(&cp, b)| cp == u32::from(b))
    })
}

fn starts_with_ascii(part: &[u32], prefix: &str) -> bool {
    part.len() >= prefix.len()
        && part
            .iter()
            .zip(prefix.bytes())
            .all(|(&cp, b)| cp == u32::from(b))
}

fn ends_with_ascii(part: &[u32], suffix: &str) -> bool {
    part.len() >= suffix.len()
        && part[part.len() - suffix.len()..]
            .iter()
            .zip(suffix.bytes())
            .all(|(&cp, b)| cp == u32::from(b))
}

/// Classify a path's extension for lazy admission:
/// returns `"py"`, `"skip"`, or the lowercase extension (e.g. `".js"`).
pub fn classify_extension(rel_path: &PyStr) -> String {
    let ext = rel_path.posix_ext_lower();
    if ext == ".py" {
        return "py".to_string();
    }
    if ext.is_empty() || is_skip_extension(&ext) {
        return "skip".to_string();
    }
    ext
}

/// Catalog-backed code path admission matching `_native_source_admission.is_code_path`.
pub fn is_catalog_code_path(rel_path: &PyStr) -> bool {
    let ext = rel_path.posix_ext_lower();
    if ext == ".py" {
        return true;
    }
    if ext.is_empty() || is_skip_extension(&ext) {
        return false;
    }
    is_in_catalog(&ext)
}

/// Check exact ASCII identifier regex `^[a-zA-Z_][a-zA-Z0-9_]*$`.
pub fn is_ascii_ident(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}
