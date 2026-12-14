use std::fs;
use std::path::Path;

/// `packages/tofu-project/src/config.IGNORE_DIRS`.
pub(super) const IGNORE_DIRS: &[&str] = &[
    ".git",
    ".tofu",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
    "env",
    ".idea",
    ".vscode",
    ".next",
    "dist",
    "build",
    ".cache",
    ".tox",
    ".mypy_cache",
    ".pytest_cache",
    "target",
    "vendor",
    ".bundle",
    "coverage",
    ".nyc_output",
    ".eggs",
    ".sass-cache",
    "bower_components",
    ".parcel-cache",
    ".turbo",
    ".vercel",
    ".output",
    ".nuxt",
    ".svelte-kit",
    ".angular",
    "obj",
    "bin",
    ".project_indexes",
    "logs",
    "data",
    ".project_sessions",
    "swebench_workdir",
    "abtest_workdir",
    ".eval-runs",
    "eval-runs",
    "evaluation_results",
    "sb-cli-reports",
    "jobs",
    "trials",
    "overleaf_cache",
    ".ruff_cache",
    "uploads",
    ".migrate_backup",
];
/// `tree_index_coverage.IGNORE_RULE_FILES`.
pub(super) const IGNORE_RULE_FILES: &[&str] = &[".gitignore", ".ignore"];

// ── Search: globs, ignore rules, grep, find ─────────────────────────

/// `glob_match.compile_glob`: ripgrep's glob dialect (globset) with the same
/// refused spellings as the Python node.
pub(super) fn compile_glob(
    glob: &str,
    case_sensitive: bool,
) -> Result<globset::GlobMatcher, String> {
    if glob.is_empty() {
        return Err("empty glob: use '*' to select every file".into());
    }
    if glob.starts_with('!') {
        return Err("a leading '!' would make ripgrep exclude these files instead of selecting them: name the files to select, or match a literal '!' with '\\!'".into());
    }
    if glob.starts_with('#') {
        return Err("a leading '#' makes ripgrep read the glob as a comment and select every file: match a literal '#' with '\\#'".into());
    }
    if glob.ends_with(char::is_whitespace) && !glob.ends_with("\\ ") {
        return Err("trailing whitespace is dropped by ripgrep but kept by fd: remove it, or match a trailing space with '\\ '".into());
    }
    if glob.ends_with('/') {
        return Err("a trailing '/' selects directories only, never files: use 'dir/**' for the files below a directory".into());
    }
    check_glob_structure(glob)?;
    let anchored = glob.contains('/');
    let text = glob.strip_prefix('/').unwrap_or(glob);
    let full = if anchored {
        text.to_string()
    } else {
        format!("**/{text}")
    };
    globset::GlobBuilder::new(&full)
        .literal_separator(true)
        .backslash_escape(true)
        .case_insensitive(!case_sensitive)
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|e| e.kind().to_string())
}

pub(super) fn check_glob_structure(glob: &str) -> Result<(), String> {
    let chars: Vec<char> = glob.chars().collect();
    let mut groups: Vec<(usize, Vec<bool>)> = Vec::new();
    let mark = |groups: &mut Vec<(usize, Vec<bool>)>| {
        if let Some(last) = groups.last_mut().and_then(|g| g.1.last_mut()) {
            *last = true;
        }
    };
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                if i + 1 == chars.len() {
                    return Err(
                        "trailing '\\' escapes nothing: match a literal backslash with '[\\]'"
                            .into(),
                    );
                }
                mark(&mut groups);
                i += 2;
                continue;
            }
            '[' => {
                let mut j = i + 1;
                if j < chars.len() && (chars[j] == '!' || chars[j] == '^') {
                    j += 1;
                }
                let mut first = true;
                loop {
                    if j >= chars.len() {
                        return Err("unclosed character class: add the missing ']' or match a literal '[' with '[[]'".into());
                    }
                    let c = chars[j];
                    j += 1;
                    if c == ']' && !first {
                        break;
                    }
                    first = false;
                }
                mark(&mut groups);
                i = j;
                continue;
            }
            '{' => {
                mark(&mut groups);
                groups.push((i, vec![false]));
            }
            ',' if !groups.is_empty() => groups.last_mut().expect("group").1.push(false),
            '}' => {
                let Some((start, branches)) = groups.pop() else {
                    return Err("'}' closes no brace group: match a literal '}' with '[}]'".into());
                };
                let source: String = chars[start..=i].iter().collect();
                if branches.iter().any(|b| !b) {
                    return Err(format!("brace group '{source}' has an empty alternative, which ripgrep ignores: list every alternative in full, e.g. '{{name,name.js}}' instead of 'name{{,.js}}'"));
                }
                if branches.len() < 2 {
                    return Err(format!("brace group '{source}' needs two or more comma-separated alternatives; match literal braces with '[{{]' and '[}}]'"));
                }
            }
            _ => mark(&mut groups),
        }
        i += 1;
    }
    if !groups.is_empty() {
        return Err(
            "unclosed brace group: add the missing '}' or match a literal '{' with '[{]'".into(),
        );
    }
    Ok(())
}

pub(super) fn glob_rejection(field: &str, glob: &str, error: &str) -> String {
    format!(
        "Invalid pattern: `{field}` glob '{glob}': {error}.\nNothing was searched. Globs use ripgrep syntax: `*`, `?`, `[abc]`, `\\` escapes and `{{a,b}}` alternatives, e.g. `*.{{ts,js}}`."
    )
}

/// Python `fnmatch.fnmatchcase`: `*` (any run, '/' included), `?`, `[...]`/`[!...]`.
pub(super) fn fnmatch(name: &str, pattern: &str) -> bool {
    enum Tok {
        Star,
        Any,
        Class(bool, Vec<(char, char)>),
        Lit(char),
    }
    let p: Vec<char> = pattern.chars().collect();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < p.len() {
        match p[i] {
            '*' => {
                if !matches!(toks.last(), Some(Tok::Star)) {
                    toks.push(Tok::Star);
                }
            }
            '?' => toks.push(Tok::Any),
            '[' => {
                let mut j = i + 1;
                if j < p.len() && p[j] == '!' {
                    j += 1;
                }
                if j < p.len() && p[j] == ']' {
                    j += 1;
                }
                while j < p.len() && p[j] != ']' {
                    j += 1;
                }
                if j >= p.len() {
                    toks.push(Tok::Lit('['));
                } else {
                    let mut body: &[char] = &p[i + 1..j];
                    let negated = body.first() == Some(&'!');
                    if negated {
                        body = &body[1..];
                    }
                    let mut ranges = Vec::new();
                    let mut k = 0;
                    while k < body.len() {
                        if k + 2 < body.len() && body[k + 1] == '-' {
                            ranges.push((body[k], body[k + 2]));
                            k += 3;
                        } else {
                            ranges.push((body[k], body[k]));
                            k += 1;
                        }
                    }
                    toks.push(Tok::Class(negated, ranges));
                    i = j;
                }
            }
            c => toks.push(Tok::Lit(c)),
        }
        i += 1;
    }
    let s: Vec<char> = name.chars().collect();
    let one = |tok: &Tok, c: char| match tok {
        Tok::Any => true,
        Tok::Lit(l) => *l == c,
        Tok::Class(neg, ranges) => ranges.iter().any(|(lo, hi)| *lo <= c && c <= *hi) != *neg,
        Tok::Star => false,
    };
    let (mut si, mut ti) = (0, 0);
    let mut backtrack: Option<(usize, usize)> = None;
    while si < s.len() {
        if ti < toks.len() && matches!(toks[ti], Tok::Star) {
            backtrack = Some((ti, si));
            ti += 1;
        } else if ti < toks.len() && one(&toks[ti], s[si]) {
            ti += 1;
            si += 1;
        } else if let Some((star, at)) = backtrack {
            ti = star + 1;
            si = at + 1;
            backtrack = Some((star, at + 1));
        } else {
            return false;
        }
    }
    while ti < toks.len() && matches!(toks[ti], Tok::Star) {
        ti += 1;
    }
    ti == toks.len()
}

/// Root `.gitignore`/`.ignore` rules (`read_tools._load_gitignore_patterns`).
pub(super) fn load_ignore_rules(base: &Path) -> Vec<(String, bool)> {
    let mut rules = Vec::new();
    for name in IGNORE_RULE_FILES {
        let Ok(bytes) = fs::read(base.join(name)) else {
            continue;
        };
        for line in String::from_utf8_lossy(&bytes).lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let negated = line.starts_with('!');
            let line = if negated { &line[1..] } else { line };
            rules.push((line.trim_start_matches('/').to_string(), negated));
        }
    }
    rules
}

/// `read_tools._gitignore_match`: whether `rel` ('/'-separated) is ignored.
pub(super) fn ignore_match(rel: &str, is_dir: bool, rules: &[(String, bool)]) -> bool {
    let fold = |s: &str| {
        if cfg!(windows) {
            s.to_lowercase()
        } else {
            s.to_string()
        }
    };
    let mut ignored = false;
    for (pattern, negated) in rules {
        let mut pattern = pattern.as_str();
        if pattern.ends_with('/') {
            if !is_dir {
                continue;
            }
            pattern = pattern.trim_end_matches('/');
        }
        let basename = rel.rsplit('/').next().unwrap_or(rel);
        let matched = if !pattern.contains('/') {
            fnmatch(&fold(basename), &fold(pattern))
        } else {
            fnmatch(&fold(rel), &fold(pattern))
                || fnmatch(&fold(rel), &fold(&format!("**/{pattern}")))
        };
        if matched {
            ignored = !negated;
        }
    }
    ignored
}

pub(super) fn relative_slash(path: &Path, base: &Path) -> String {
    let rel = path.strip_prefix(base).unwrap_or(path);
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if parts.is_empty() {
        ".".into()
    } else {
        parts.join("/")
    }
}

pub(super) fn sorted_entries(dir: &Path) -> std::io::Result<Vec<fs::DirEntry>> {
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(dir)?.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    Ok(entries)
}
