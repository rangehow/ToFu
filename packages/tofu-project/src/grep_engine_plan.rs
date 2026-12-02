//! Pure-Rust grep record-line parser, safe-exclude injector, and GNU-to-rg
//! fast-path translator (`lib/project_mod/grep_engine.py`).

use regex::Regex;
use std::path::Path;
use std::sync::OnceLock;

const BRE_META: &str = ".[^$*\\";
const ERE_META: &str = ".[^$*\\(){}+?|";

fn text_glob_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:.*/)?[^/]*\.(?:py|pyi|js|jsx|ts|tsx|mjs|cjs|css|scss|sass|less|html|htm|vue|svelte|java|kt|kts|c|cc|cpp|cxx|h|hh|hpp|hxx|rs|go|rb|php|swift|scala|sh|bash|zsh|fish|sql|md|rst|txt|json|jsonl|yaml|yml|toml|ini|cfg|conf|xml|svg)$",
        )
        .expect("text glob regex")
    })
}

fn record_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\d+)[:-]").expect("record line regex"))
}

pub fn parse_record_line(line: &str) -> (Option<String>, Option<usize>) {
    let (path, rest) = match line.split_once('\0') {
        Some((p, r)) => (p, r),
        None => ("", line),
    };
    let Some(caps) = record_line_re().captures(rest) else {
        return (None, None);
    };
    let lineno = caps.get(1).and_then(|m| m.as_str().parse::<usize>().ok());
    match lineno {
        Some(n) => (Some(path.to_owned()), Some(n)),
        None => (None, None),
    }
}

pub fn inject_safe_excludes(
    program: &str,
    argv: &[String],
    exclude_dirs: &[String],
) -> Vec<String> {
    let mut dirs = exclude_dirs.to_vec();
    dirs.sort();
    let mut cmd = Vec::with_capacity(1 + dirs.len() * 2 + argv.len());
    cmd.push(program.to_owned());
    for d in dirs {
        cmd.push("--exclude-dir".to_owned());
        cmd.push(d);
    }
    cmd.extend(argv.iter().cloned());
    cmd
}

type ParsedGetopt = (Vec<(String, String)>, Vec<String>);

/// Subset of `getopt.gnu_getopt` matching the exact option table in `grep_engine._raw_grep_rg_argv`.
fn gnu_getopt_parse(argv: &[String]) -> Option<ParsedGetopt> {
    const SHORT_NOARG: &str = "EFGivwnxHhclLoqrsRIayUu";
    const SHORT_ARG: &str = "efmABCdD";
    const LONG_NOARG: &[&str] = &[
        "extended-regexp",
        "basic-regexp",
        "fixed-strings",
        "ignore-case",
        "invert-match",
        "word-regexp",
        "line-regexp",
        "line-number",
        "with-filename",
        "no-filename",
        "count",
        "files-with-matches",
        "files-without-match",
        "only-matching",
        "quiet",
        "silent",
        "recursive",
        "dereference-recursive",
        "no-messages",
        "text",
        "line-buffered",
        "unix-byte-offsets",
    ];
    const LONG_ARG: &[&str] = &[
        "regexp",
        "file",
        "max-count",
        "after-context",
        "before-context",
        "context",
        "include",
        "exclude",
        "exclude-dir",
        "directories",
        "binary-files",
        "color",
        "colour",
    ];

    let mut opts = Vec::new();
    let mut positionals = Vec::new();
    let mut i = 0usize;
    let n = argv.len();
    while i < n {
        let arg = &argv[i];
        if arg == "--" {
            positionals.extend(argv[i + 1..].iter().cloned());
            break;
        }
        if let Some(rest) = arg.strip_prefix("--") {
            let (name, inline_val) = match rest.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (rest, None),
            };
            // Match exact or unique prefix (same as Python getopt).
            let mut matched: Option<(&str, bool)> = None;
            let mut matches_count = 0usize;
            for &opt in LONG_NOARG {
                if opt == name {
                    matched = Some((opt, false));
                    matches_count = 1;
                    break;
                }
                if opt.starts_with(name) && !name.is_empty() {
                    matched = Some((opt, false));
                    matches_count += 1;
                }
            }
            if matches_count != 1 || matched.map(|m| m.0) != Some(name) {
                for &opt in LONG_ARG {
                    if opt == name {
                        matched = Some((opt, true));
                        matches_count = 1;
                        break;
                    }
                    if opt.starts_with(name) && !name.is_empty() {
                        matched = Some((opt, true));
                        matches_count += 1;
                    }
                }
            }
            if matches_count != 1 {
                return None;
            }
            let (canon, takes_arg) = matched?;
            if takes_arg {
                let val = if let Some(v) = inline_val {
                    v.to_owned()
                } else {
                    i += 1;
                    if i >= n {
                        return None;
                    }
                    argv[i].clone()
                };
                opts.push((format!("--{canon}"), val));
            } else {
                if inline_val.is_some() {
                    return None;
                }
                opts.push((format!("--{canon}"), String::new()));
            }
            i += 1;
            continue;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            let chars: Vec<char> = arg[1..].chars().collect();
            let mut j = 0usize;
            while j < chars.len() {
                let ch = chars[j];
                if SHORT_NOARG.contains(ch) {
                    opts.push((format!("-{ch}"), String::new()));
                    j += 1;
                } else if SHORT_ARG.contains(ch) {
                    let val = if j + 1 < chars.len() {
                        chars[j + 1..].iter().collect::<String>()
                    } else {
                        i += 1;
                        if i >= n {
                            return None;
                        }
                        argv[i].clone()
                    };
                    opts.push((format!("-{ch}"), val));
                    break;
                } else {
                    return None;
                }
            }
            i += 1;
            continue;
        }
        positionals.push(arg.clone());
        i += 1;
    }
    Some((opts, positionals))
}

pub fn raw_grep_rg_argv(
    program: &str,
    argv: &[String],
    cwd: &str,
    safe_excludes: &[String],
) -> Vec<String> {
    let base = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(program);
    if base != "grep" && base != "fgrep" {
        return Vec::new();
    }
    let Some((options, positionals)) = gnu_getopt_parse(argv) else {
        return Vec::new();
    };
    let mut mode = if base == "fgrep" { "fixed" } else { "bre" };
    let mut patterns: Vec<String> = Vec::new();
    let mut includes: Vec<String> = Vec::new();
    let mut excludes: Vec<String> = Vec::new();
    let mut exclude_dirs: Vec<String> = safe_excludes.to_vec();
    let mut recursive = false;
    let mut follow = false;
    let mut rg_flags: Vec<String> = Vec::new();

    for (opt, value) in options {
        match opt.as_str() {
            "-E" | "--extended-regexp" => mode = "ere",
            "-G" | "--basic-regexp" => mode = "bre",
            "-F" | "--fixed-strings" => mode = "fixed",
            "-e" | "--regexp" => patterns.push(value),
            "-f" | "--file" | "-c" | "--count" | "-D" => return Vec::new(),
            "-r" | "--recursive" => recursive = true,
            "-R" | "--dereference-recursive" => {
                recursive = true;
                follow = true;
            }
            "-i" | "-y" | "--ignore-case" => rg_flags.push("-i".to_owned()),
            "-v" | "--invert-match" => rg_flags.push("-v".to_owned()),
            "-w" | "--word-regexp" => rg_flags.push("-w".to_owned()),
            "-x" | "--line-regexp" => rg_flags.push("-x".to_owned()),
            "-n" | "--line-number" => rg_flags.push("-n".to_owned()),
            "-H" | "--with-filename" => rg_flags.push("--with-filename".to_owned()),
            "-h" | "--no-filename" => rg_flags.push("--no-filename".to_owned()),
            "-l" | "--files-with-matches" => rg_flags.push("--files-with-matches".to_owned()),
            "-L" | "--files-without-match" => rg_flags.push("--files-without-match".to_owned()),
            "-o" | "--only-matching" => rg_flags.push("--only-matching".to_owned()),
            "-q" | "--quiet" | "--silent" => rg_flags.push("--quiet".to_owned()),
            "-s" | "--no-messages" => rg_flags.push("--no-messages".to_owned()),
            "-a" | "--text" => rg_flags.push("--text".to_owned()),
            "-I" | "-U" | "-u" | "--unix-byte-offsets" | "--line-buffered" => {}
            "-m" | "--max-count" => {
                rg_flags.push("--max-count".to_owned());
                rg_flags.push(value);
            }
            "-A" | "--after-context" => {
                rg_flags.push("--after-context".to_owned());
                rg_flags.push(value);
            }
            "-B" | "--before-context" => {
                rg_flags.push("--before-context".to_owned());
                rg_flags.push(value);
            }
            "-C" | "--context" => {
                rg_flags.push("--context".to_owned());
                rg_flags.push(value);
            }
            "--include" => includes.push(value),
            "--exclude" => excludes.push(value),
            "--exclude-dir" => exclude_dirs.push(value),
            "-d" | "--directories" => {
                if value != "recurse" {
                    return Vec::new();
                }
                recursive = true;
            }
            "--binary-files" => {
                if value == "text" {
                    rg_flags.push("--text".to_owned());
                } else if value != "without-match" {
                    return Vec::new();
                }
            }
            "--color" | "--colour" => {
                if value != "auto" && value != "never" {
                    return Vec::new();
                }
            }
            _ => return Vec::new(),
        }
    }

    let operands = if !patterns.is_empty() {
        positionals
    } else if !positionals.is_empty() {
        patterns.push(positionals[0].clone());
        positionals[1..].to_vec()
    } else {
        return Vec::new();
    };

    if !recursive || patterns.is_empty() || includes.is_empty() {
        return Vec::new();
    }
    if !includes.iter().all(|g| text_glob_re().is_match(g)) {
        return Vec::new();
    }
    let meta = if mode == "bre" { BRE_META } else { ERE_META };
    if mode != "fixed" && patterns.iter().any(|p| p.chars().any(|c| meta.contains(c))) {
        return Vec::new();
    }
    for operand in &operands {
        let resolved = if Path::new(operand).is_absolute() {
            Path::new(operand).to_path_buf()
        } else {
            Path::new(cwd).join(operand)
        };
        if !resolved.is_dir() {
            return Vec::new();
        }
    }

    let mut command = vec![
        "rg".to_owned(),
        "--no-heading".to_owned(),
        "--color=never".to_owned(),
        "--hidden".to_owned(),
    ];
    command.extend(rg_flags);
    if follow {
        command.push("--follow".to_owned());
    }
    command.push("--fixed-strings".to_owned());
    for glob in includes {
        command.push("--glob".to_owned());
        command.push(glob);
    }
    for glob in excludes {
        command.push("--glob".to_owned());
        command.push(format!("!{glob}"));
    }
    for dirname in exclude_dirs {
        command.push("--glob".to_owned());
        command.push(format!("!{dirname}/"));
    }
    for pattern in patterns {
        command.push("--regexp".to_owned());
        command.push(pattern);
    }
    command.push("--".to_owned());
    command.extend(operands);
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_line_and_excludes() {
        assert_eq!(
            parse_record_line("a/b.py\x0042:hello"),
            (Some("a/b.py".into()), Some(42))
        );
        assert_eq!(parse_record_line("17-ctx"), (Some(String::new()), Some(17)));
        assert_eq!(parse_record_line("nope"), (None, None));
        let cmd = inject_safe_excludes("grep", &["-rn".into()], &[".git".into(), "dist".into()]);
        assert_eq!(
            cmd,
            vec![
                "grep",
                "--exclude-dir",
                ".git",
                "--exclude-dir",
                "dist",
                "-rn"
            ]
        );
    }
}
