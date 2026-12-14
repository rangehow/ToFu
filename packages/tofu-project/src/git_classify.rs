//! Git invocation parsing, workspace-guard risk classification, worktree lifecycle,
//! integration/apply option evidence, and lease-free Git inspection hardening.
//!
//! Pure-Rust port of the Git analysis & classification sections of
//! `packages/tofu-project/src`.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

use crate::command_heredoc::command_rewrite_text;
use crate::command_targets::{
    command_checkout_mutation, independent_runtime_command, is_destructive_command,
};
use crate::shell_lex::{
    command_segment_discardable_redirect_split, command_segment_dynamic_kinds,
    command_segment_word_shapes, command_segment_words, command_substitution_bodies,
    env_assignment_guard_re, is_readonly_command, mask_quoted_literals, peeled_command,
    shell_source_has_expansion, shell_words, split_pipeline, split_pipeline_spans,
    unwrap_process_wrappers, MAX_WRAPPER_DEPTH,
};
use crate::shlex_compat::{char_to_byte_offset, posix_basename, shlex_join};

pub const HARMLESS_GIT_CONFIG: &[&str] = &[
    "core.fsmonitor=false",
    "log.showSignature=false",
    "format.pretty=medium",
    "gc.auto=0",
    "maintenance.auto=false",
];

pub const GIT_GUARD_GLOBAL_VALUE_OPTS: &[&str] = &[
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--config-env",
];

pub const GIT_GUARD_GLOBAL_BARE_FLAGS: &[&str] = &[
    "-p",
    "-P",
    "--paginate",
    "--no-pager",
    "--bare",
    "--no-replace-objects",
    "--literal-pathspecs",
    "--glob-pathspecs",
    "--noglob-pathspecs",
    "--icase-pathspecs",
    "--no-optional-locks",
    "--version",
    "--help",
];

const GIT_READONLY_SUBCOMMANDS: &[&str] = &[
    "status",
    "log",
    "diff",
    "show",
    "branch",
    "tag",
    "remote",
    "describe",
    "rev-parse",
    "rev-list",
    "ls-files",
    "ls-tree",
    "ls-remote",
    "merge-base",
    "cat-file",
    "for-each-ref",
    "name-rev",
    "check-ignore",
    "version",
    "cherry",
    "blame",
    "shortlog",
    "reflog",
    "config",
    "stash",
    "count-objects",
];

const GIT_OPTIONAL_COMMIT_OPTIONS: &[&str] =
    &["--contains", "--no-contains", "--merged", "--no-merged"];

const GIT_CONFIG_ACTIONS: &[&str] = &[
    "get",
    "list",
    "set",
    "unset",
    "rename-section",
    "remove-section",
    "edit",
];

const GIT_GUARD_SAFE_WRITE: &[&str] = &["add", "commit", "fetch", "push"];

const GIT_GUARD_TREE_DESTROYING: &[&str] = &[
    "checkout",
    "switch",
    "reset",
    "restore",
    "clean",
    "rm",
    "mv",
    "rebase",
    "merge",
    "cherry-pick",
    "revert",
    "am",
    "pull",
];

const GIT_WORKTREE_ADD_FLAGS: &[&str] = &[
    "-q",
    "--quiet",
    "--lock",
    "--track",
    "--no-track",
    "--checkout",
    "--no-checkout",
    "--guess-remote",
    "--no-guess-remote",
];

const GIT_GREP_FLAGS: &[&str] = &[
    "-n",
    "--line-number",
    "-i",
    "--ignore-case",
    "-I",
    "-w",
    "--word-regexp",
    "-v",
    "--invert-match",
    "-c",
    "--count",
    "-l",
    "--files-with-matches",
    "-L",
    "--files-without-match",
    "-o",
    "--only-matching",
    "-h",
    "--no-filename",
    "-z",
    "--null",
    "-E",
    "--extended-regexp",
    "-G",
    "--basic-regexp",
    "-F",
    "--fixed-strings",
    "-P",
    "--perl-regexp",
    "-p",
    "--show-function",
    "--full-name",
    "--column",
    "--heading",
    "--break",
    "--no-color",
    "--all-match",
    "--and",
    "--or",
    "--not",
    "--cached",
    "--untracked",
    "--no-index",
    "--recurse-submodules",
    "--no-exclude-standard",
    "--exclude-standard",
    "-a",
    "--text",
    "--no-textconv",
    "--no-ext-diff",
];

const GIT_GREP_VALUES: &[&str] = &[
    "-e",
    "--regexp",
    "-f",
    "--file",
    "-A",
    "--after-context",
    "-B",
    "--before-context",
    "-C",
    "--context",
    "-m",
    "--max-count",
    "--max-depth",
    "--threads",
];

const EXPANSION_INERT_GIT_VERBS: &[&str] = &[
    "log",
    "show",
    "diff",
    "rev-list",
    "ls-files",
    "ls-tree",
    "grep",
    "blame",
    "shortlog",
    "status",
    "cat-file",
    "rev-parse",
    "merge-base",
    "name-rev",
    "cherry",
    "check-ignore",
    "describe",
    "for-each-ref",
];

fn git_config_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A[A-Za-z][A-Za-z0-9-]*(?:\.[^=\s]+)*\.[A-Za-z][A-Za-z0-9-]*\z")
            .expect("git_config_key_re")
    })
}

fn signature_atom_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"%\(\*?signature(?::|\))").expect("signature_atom_re"))
}

fn simple_parameter_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\$(?:[A-Za-z_][A-Za-z0-9_]*|\{[A-Za-z_][A-Za-z0-9_]*\})")
            .expect("simple_parameter_re")
    })
}

fn git_config_env_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\bGIT_CONFIG_(?:COUNT|KEY_[0-9]+|VALUE_[0-9]+|PARAMETERS)=")
            .expect("git_config_env_re")
    })
}

fn redirect_to_dev_null_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[12]?>+\s*/dev/null\b").expect("redirect_to_dev_null_re"))
}

fn has_file_redirect(s: &str) -> bool {
    let cleaned = redirect_to_dev_null_re().replace_all(s, "");
    let bytes = cleaned.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    while i < n {
        if bytes[i] == b'>' {
            let mut end = i + 1;
            if end < n && bytes[end] == b'>' {
                end += 1;
            }
            if end >= n || bytes[end] != b'&' {
                return true;
            }
            i = end;
            continue;
        }
        i += 1;
    }
    false
}

fn log_num_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A(?:-[0-9]+|-n[0-9]+|-U[0-9]+)\z").expect("log_num_re"))
}

fn branch_short_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A-[arv]+\z").expect("branch_short_re"))
}

fn branch_list_short_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A-[larv]+\z").expect("branch_list_short_re"))
}

fn diff_u_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A-U[0-9]+\z").expect("diff_u_re"))
}

fn fetch_short_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^-[vqamtnk46]*[fpPu]").expect("fetch_short_re"))
}

fn push_short_destr_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^-[vqnu46]*[fd]").expect("push_short_destr_re"))
}

fn push_short_safe_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A(?:-[vqnu46]+|-o.+)\z").expect("push_short_safe_re"))
}

fn push_known_short_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A(?:-[vqnu46fd]+|-o.+)\z").expect("push_known_short_re"))
}

fn branch_known_short_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A-[avrdDfFmMcC]+\z").expect("branch_known_short_re"))
}

fn mainline_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[1-9][0-9]*\z").expect("mainline_re"))
}

pub fn git_command_words(words: &[String]) -> Vec<String> {
    let mut cur = words.to_vec();
    for _ in 0..MAX_WRAPPER_DEPTH {
        while !cur.is_empty() && env_assignment_guard_re().is_match(&cur[0]) {
            cur.remove(0);
        }
        cur = unwrap_process_wrappers(&cur);
        if cur.is_empty() || posix_basename(&cur[0]) != "env" {
            break;
        }
        cur.remove(0);
        if cur.first().map(String::as_str) == Some("--") {
            cur.remove(0);
        }
        while !cur.is_empty() && env_assignment_guard_re().is_match(&cur[0]) {
            cur.remove(0);
        }
        if cur.is_empty() || cur[0].starts_with('-') {
            return Vec::new();
        }
    }
    cur
}

pub fn git_invocation_details(args: &[String]) -> Option<(String, Vec<String>, bool, bool)> {
    let mut unproved = false;
    let mut autostash = false;
    let mut index = 0usize;
    while index < args.len() {
        let token = args[index].as_str();
        index += 1;
        if token.contains('\0') {
            return None;
        }
        if GIT_GUARD_GLOBAL_BARE_FLAGS.contains(&token) {
            unproved |= matches!(token, "--paginate" | "-p");
            continue;
        }
        if token == "--exec-path" {
            return Some((String::new(), Vec::new(), unproved, autostash));
        }
        let (option, value): (&str, &str) = if GIT_GUARD_GLOBAL_VALUE_OPTS.contains(&token) {
            if index >= args.len() {
                return None;
            }
            let v = args[index].as_str();
            index += 1;
            (token, v)
        } else if (token.starts_with("-C") || token.starts_with("-c")) && token.len() > 2 {
            (&token[..2], &token[2..])
        } else if token.starts_with("--") && token.contains('=') {
            let (opt, val) = token.split_once('=').expect("contains =");
            if !GIT_GUARD_GLOBAL_VALUE_OPTS.contains(&opt) && opt != "--exec-path" {
                return None;
            }
            (opt, val)
        } else if token.starts_with('-') || token.is_empty() {
            return None;
        } else {
            return Some((
                token.to_owned(),
                args[index..].to_vec(),
                unproved,
                autostash,
            ));
        };
        if value.contains('\0') {
            return None;
        }
        if matches!(option, "-c" | "--config-env") {
            let (key, has_eq, setting) = match value.split_once('=') {
                Some((k, s)) => (k, true, s),
                None => (value, false, ""),
            };
            if !git_config_key_re().is_match(key) {
                return None;
            }
            if option == "--config-env" && (!has_eq || setting.is_empty()) {
                return None;
            }
            let key_lower = key.to_ascii_lowercase();
            let set_lower = setting.to_ascii_lowercase();
            let harmless = option == "-c"
                && has_eq
                && ((matches!(
                    key_lower.as_str(),
                    "color.ui" | "color.diff" | "color.status" | "color.branch"
                ) && matches!(
                    set_lower.as_str(),
                    "false" | "true" | "never" | "auto" | "always"
                )) || HARMLESS_GIT_CONFIG.contains(&value));
            unproved |= !harmless;
            autostash |= option == "-c"
                && key_lower == "merge.autostash"
                && matches!(set_lower.as_str(), "true" | "yes" | "on" | "1" | "");
        } else if option != "-C" && value.is_empty() {
            return None;
        }
        if option == "--exec-path" {
            unproved = true;
        }
    }
    Some((String::new(), Vec::new(), unproved, autostash))
}

pub fn git_invocation_parts(args: &[String]) -> Option<(String, Vec<String>)> {
    let (sub, rest, _, _) = git_invocation_details(args)?;
    Some((sub, rest))
}

fn classify_checkout_like(sub: &str, args: &[String]) -> &'static str {
    let create_match = if sub == "checkout" {
        args.first().map(String::as_str) == Some("-b")
    } else {
        matches!(args.first().map(String::as_str), Some("-c" | "--create"))
    };
    if args.len() == 2 && create_match && !args[1].starts_with('-') {
        return "safe_write";
    }
    if sub == "switch" && args.len() == 1 {
        if let Some(name) = args[0].strip_prefix("--create=") {
            return if !name.is_empty() {
                "safe_write"
            } else {
                "tree_destroying"
            };
        }
    }
    "tree_destroying"
}

fn commit_rewrites_history(args: &[String]) -> bool {
    const VALUE_OPTIONS: &[&str] = &[
        "-m",
        "--message",
        "-F",
        "--file",
        "-C",
        "--reuse-message",
        "-c",
        "--reedit-message",
        "--author",
        "--date",
        "--cleanup",
        "--fixup",
        "--squash",
        "--pathspec-from-file",
        "--trailer",
    ];
    let mut index = 0usize;
    while index < args.len() {
        let token = args[index].as_str();
        index += 1;
        if token == "--" {
            break;
        }
        if VALUE_OPTIONS.contains(&token) {
            index += 1;
            continue;
        }
        let option = token.split('=').next().unwrap_or(token);
        if option.starts_with("--") && option.len() > 2 && "--amend".starts_with(option) {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitApplyEvidence {
    pub risky_options: Vec<String>,
    pub unknown_options: Vec<String>,
    pub report_only: bool,
}

pub fn git_apply_option_evidence(args: &[String]) -> GitApplyEvidence {
    const REPORT_FLAGS: &[&str] = &["--check", "--stat", "--numstat", "--summary"];
    const ORDINARY_FLAGS: &[&str] = &[
        "--apply",
        "--index",
        "--cached",
        "--intent-to-add",
        "-N",
        "--reverse",
        "-R",
        "--no-add",
        "--binary",
        "--unidiff-zero",
        "--recount",
        "--inaccurate-eof",
        "--ignore-space-change",
        "--ignore-whitespace",
        "--allow-empty",
        "--verbose",
        "-v",
        "--quiet",
        "-q",
        "-z",
    ];
    const RISKY_FLAGS: &[&str] = &[
        "--3way",
        "-3",
        "--reject",
        "--unsafe-paths",
        "--allow-overlap",
    ];
    const VALUE_FLAGS: &[&str] = &[
        "--exclude",
        "--include",
        "--directory",
        "--whitespace",
        "-p",
        "-C",
    ];
    const WHITESPACE_VALS: &[&str] = &["nowarn", "warn", "fix", "error", "error-all"];

    let mut report = false;
    let mut apply = false;
    let mut risky = Vec::new();
    let mut unknown = Vec::new();
    let mut index = 0usize;
    while index < args.len() {
        let token = args[index].as_str();
        index += 1;
        if token == "--" {
            break;
        }
        if REPORT_FLAGS.contains(&token) {
            report = true;
        } else if ORDINARY_FLAGS.contains(&token) {
            if token == "--apply" {
                apply = true;
            }
        } else if RISKY_FLAGS.contains(&token) {
            risky.push(token.to_owned());
        } else if VALUE_FLAGS.contains(&token) {
            if index >= args.len() {
                unknown.push(token.to_owned());
                continue;
            }
            let value = args[index].as_str();
            index += 1;
            if (matches!(token, "-p" | "-C")
                && (value.is_empty() || !value.chars().all(|c| c.is_ascii_digit())))
                || (token == "--whitespace" && !WHITESPACE_VALS.contains(&value))
            {
                unknown.push(token.to_owned());
            }
        } else if let Some((flag, value)) = token.split_once('=') {
            if flag.starts_with("--") && VALUE_FLAGS.contains(&flag) {
                if flag == "--whitespace" && !WHITESPACE_VALS.contains(&value) {
                    unknown.push(flag.to_owned());
                }
            } else if token.starts_with('-') && token != "-" {
                unknown.push(flag.to_owned());
            }
        } else if (token.starts_with("-p") || token.starts_with("-C"))
            && token.len() > 2
            && token[2..].chars().all(|c| c.is_ascii_digit())
        {
            continue;
        } else if token.starts_with('-') && token != "-" {
            unknown.push(token.split('=').next().unwrap_or(token).to_owned());
        }
    }
    GitApplyEvidence {
        risky_options: risky,
        unknown_options: unknown,
        report_only: report && !apply,
    }
}

fn classify_git_apply(args: &[String], require_known_options: bool) -> Option<&'static str> {
    let evidence = git_apply_option_evidence(args);
    if require_known_options && !evidence.unknown_options.is_empty() {
        return None;
    }
    if !evidence.risky_options.is_empty() {
        return Some("tree_destroying");
    }
    if !evidence.unknown_options.is_empty() {
        return None;
    }
    Some(if evidence.report_only {
        "readonly"
    } else {
        "safe_write"
    })
}

pub fn git_worktree_add_destination(args: &[String]) -> Option<String> {
    if args.first().map(String::as_str) != Some("add") {
        return None;
    }
    let rest = &args[1..];
    let mut branch_forms = 0usize;
    let mut index = 0usize;
    let mut positionals: Vec<&str> = Vec::new();
    while index < rest.len() {
        let word = rest[index].as_str();
        if GIT_WORKTREE_ADD_FLAGS.contains(&word) {
            index += 1;
        } else if word == "-b" {
            let next = rest.get(index + 1)?;
            if next.is_empty() || next.starts_with('-') {
                return None;
            }
            branch_forms += 1;
            index += 2;
        } else if word == "--detach" {
            branch_forms += 1;
            index += 1;
        } else if word.is_empty() || word.starts_with('-') {
            return None;
        } else {
            positionals.push(word);
            index += 1;
        }
    }
    if branch_forms != 1 || !matches!(positionals.len(), 1 | 2) {
        return None;
    }
    Some(positionals[0].to_owned())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitWorktreeLifecycle {
    pub operation: String,
    pub paths: Vec<String>,
    pub forced: bool,
}

pub fn git_worktree_lifecycle(args: &[String]) -> Option<GitWorktreeLifecycle> {
    let op = args.first().map(String::as_str)?;
    if !matches!(op, "remove" | "move") {
        return None;
    }
    let mut operands = Vec::new();
    let mut options_done = false;
    let mut forced = false;
    for value in &args[1..] {
        if value == "--" && !options_done {
            options_done = true;
        } else if !options_done && value.starts_with('-') {
            if !matches!(value.as_str(), "-f" | "--force") {
                return None;
            }
            forced = true;
        } else {
            operands.push(value.clone());
        }
    }
    let required = if op == "remove" { 1 } else { 2 };
    if operands.len() != required {
        return None;
    }
    if operands.iter().any(|v| v.is_empty() || v.starts_with('~')) {
        return None;
    }
    Some(GitWorktreeLifecycle {
        operation: op.to_owned(),
        paths: operands,
        forced,
    })
}

fn git_worktree_lifecycle_targets(args: &[String]) -> Option<Vec<String>> {
    let lifecycle = git_worktree_lifecycle(args)?;
    if lifecycle.paths.iter().all(|p| Path::new(p).is_absolute()) {
        Some(lifecycle.paths)
    } else {
        None
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitIntegrationEvidence {
    pub risky_options: Vec<String>,
    pub unknown_options: Vec<String>,
    pub external_options: Vec<String>,
}

pub fn git_integration_option_evidence(
    subcommand: &str,
    args: &[String],
) -> GitIntegrationEvidence {
    if !matches!(subcommand, "merge" | "cherry-pick" | "revert") {
        return GitIntegrationEvidence {
            risky_options: Vec::new(),
            unknown_options: vec!["unsupported integration verb".into()],
            external_options: Vec::new(),
        };
    }
    let mut flags: HashSet<&str> = [
        "--no-commit",
        "--commit",
        "-n",
        "--no-edit",
        "--edit",
        "-e",
        "--signoff",
        "--no-signoff",
        "--continue",
        "--no-gpg-sign",
        "--rerere-autoupdate",
        "--no-rerere-autoupdate",
    ]
    .into_iter()
    .collect();
    let mut values: std::collections::HashMap<&str, &str> = [
        ("--cleanup", "cleanup"),
        ("--strategy", "strategy"),
        ("--strategy-option", "strategy"),
        ("-X", "strategy"),
    ]
    .into_iter()
    .collect();
    let risky_flags: HashSet<&str> = ["--abort", "--quit", "--skip", "--autostash"]
        .into_iter()
        .collect();
    if subcommand == "merge" {
        flags.extend([
            "--ff",
            "--no-ff",
            "--ff-only",
            "--squash",
            "--no-squash",
            "--quiet",
            "-q",
            "--verbose",
            "-v",
            "--stat",
            "--no-stat",
            "--summary",
            "--no-summary",
            "--compact-summary",
            "--no-compact-summary",
            "--no-autostash",
            "--log",
            "--no-log",
            "--progress",
            "--no-progress",
            "--allow-unrelated-histories",
            "--overwrite-ignore",
            "--no-overwrite-ignore",
            "--verify",
            "--no-verify",
        ]);
        values.insert("-m", "message");
        values.insert("--message", "message");
        values.insert("-F", "file");
        values.insert("--file", "file");
        values.insert("--into-name", "name");
        values.insert("-s", "strategy");
    } else {
        flags.insert("-s");
        values.insert("-m", "mainline");
        values.insert("--mainline", "mainline");
        if subcommand == "cherry-pick" {
            flags.extend([
                "-x",
                "--ff",
                "--no-ff",
                "--allow-empty",
                "--no-allow-empty",
                "--allow-empty-message",
                "--no-allow-empty-message",
                "--keep-redundant-commits",
                "--no-keep-redundant-commits",
            ]);
            values.insert("--empty", "empty");
        } else {
            flags.extend(["--reference", "--no-reference"]);
        }
    }

    let mut risky = Vec::new();
    let mut unknown = Vec::new();
    let mut external = Vec::new();
    if args.is_empty() {
        unknown.push("missing integration arguments".into());
    }
    let mut index = 0usize;
    while index < args.len() {
        let token = args[index].as_str();
        index += 1;
        if token == "--" {
            break;
        }
        if flags.contains(token) || !token.starts_with('-') {
            continue;
        }
        if risky_flags.contains(token) {
            risky.push(token.to_owned());
            continue;
        }
        if matches!(
            token,
            "-S" | "--gpg-sign" | "--verify-signatures" | "--no-verify-signatures"
        ) || token.starts_with("-S")
            || token.starts_with("--gpg-sign=")
        {
            let ext = if token.starts_with("--") {
                token.split('=').next().unwrap_or(token)
            } else {
                "-S"
            };
            external.push(ext.to_owned());
            continue;
        }
        let mut option = token;
        let mut value: Option<&str> = None;
        if values.contains_key(token) {
            if index < args.len() {
                value = Some(args[index].as_str());
                index += 1;
            }
        } else if token.starts_with("--") && token.contains('=') {
            let (opt, val) = token.split_once('=').expect("=");
            option = opt;
            value = Some(val);
            if option == "--log" && subcommand == "merge" {
                if val.is_empty() || !val.chars().all(|c| c.is_ascii_digit()) {
                    unknown.push(option.to_owned());
                }
                continue;
            }
        } else if token.len() > 2 && token.is_char_boundary(2) && values.contains_key(&token[..2]) {
            option = &token[..2];
            value = Some(&token[2..]);
        }
        let kind = values.get(option).copied();
        let mut valid = kind.is_some() && value.is_some();
        if let (Some(k), Some(v)) = (kind, value) {
            match k {
                "mainline" => valid = mainline_re().is_match(v),
                "cleanup" => {
                    valid = matches!(
                        v,
                        "strip" | "whitespace" | "verbatim" | "scissors" | "default"
                    );
                }
                "empty" => valid = matches!(v, "drop" | "keep" | "stop"),
                "strategy" | "file" | "name" => valid = !v.is_empty() && !v.starts_with('-'),
                _ => {}
            }
        }
        if !valid {
            unknown.push(option.to_owned());
        } else if kind == Some("strategy") {
            risky.push(option.to_owned());
        }
    }
    GitIntegrationEvidence {
        risky_options: risky,
        unknown_options: unknown,
        external_options: external,
    }
}

fn classify_git_integration(
    subcommand: &str,
    args: &[String],
    require_known_options: bool,
) -> Option<&'static str> {
    let evidence = git_integration_option_evidence(subcommand, args);
    let unproved = !evidence.unknown_options.is_empty() || !evidence.external_options.is_empty();
    if require_known_options && unproved {
        return None;
    }
    if !evidence.risky_options.is_empty() {
        return Some("tree_destroying");
    }
    if unproved {
        None
    } else {
        Some("safe_write")
    }
}

pub fn classify_git_clean(args: &[String]) -> Option<&'static str> {
    let mut preview = false;
    let mut unknown = false;
    let mut index = 0usize;
    while index < args.len() {
        let token = args[index].as_str();
        index += 1;
        if token == "--" {
            break;
        }
        if matches!(token, "--dry-run" | "--no-dry-run") {
            preview = token == "--dry-run";
        } else if matches!(token, "--force" | "--no-force" | "--quiet" | "--no-quiet") {
            continue;
        } else if matches!(token, "--interactive" | "--no-interactive") {
            unknown = true;
        } else if matches!(token, "-e" | "--exclude") {
            if index >= args.len() {
                unknown = true;
            } else {
                index += 1;
            }
        } else if token.starts_with("--exclude=") {
            continue;
        } else if token.starts_with("--") {
            unknown = true;
        } else if token.starts_with('-') && token != "-" {
            let chars: Vec<char> = token.chars().collect();
            for offset in 1..chars.len() {
                let flag = chars[offset];
                if flag == 'e' {
                    if offset == chars.len() - 1 {
                        if index >= args.len() {
                            unknown = true;
                        } else {
                            index += 1;
                        }
                    }
                    break;
                }
                if flag == 'n' {
                    preview = true;
                } else if !matches!(flag, 'd' | 'f' | 'q' | 'x' | 'X') {
                    unknown = true;
                }
            }
        }
    }
    if unknown {
        return None;
    }
    Some(if preview {
        "readonly"
    } else {
        "tree_destroying"
    })
}

fn git_grep_short_argv(letters: &str) -> bool {
    const SHORT_FLAGS: &str = "niIwvclLohzEGFPrWa";
    const SHORT_VALUES: &str = "efABCm";
    for ch in letters.chars() {
        if SHORT_FLAGS.contains(ch) {
            continue;
        }
        if SHORT_VALUES.contains(ch) {
            return true;
        }
        return false;
    }
    !letters.is_empty()
}

pub fn classify_git_grep(rest: &[String]) -> Option<&'static str> {
    const REFUSED: &[&str] = &["-O", "--open-files-in-pager", "--ext-diff", "--textconv"];
    if rest
        .iter()
        .any(|tok| REFUSED.iter().any(|p| tok.starts_with(p)))
    {
        return None;
    }
    let mut index = 0usize;
    while index < rest.len() {
        let token = rest[index].as_str();
        index += 1;
        if token == "--" {
            break;
        }
        if GIT_GREP_VALUES.contains(&token) {
            if index == rest.len() {
                return None;
            }
            index += 1;
            continue;
        }
        if let Some((opt, _)) = token.split_once('=') {
            if GIT_GREP_VALUES.contains(&opt) {
                continue;
            }
        }
        if token.starts_with("--color=") || token.starts_with("--threads=") {
            continue;
        }
        if GIT_GREP_FLAGS.contains(&token) || !token.starts_with('-') {
            continue;
        }
        if !token.starts_with("--") && git_grep_short_argv(&token[1..]) {
            continue;
        }
        return None;
    }
    Some("readonly")
}

fn git_symbolic_ref_reads(rest: &[String]) -> bool {
    let operands: Vec<&String> = rest
        .iter()
        .filter(|t| !matches!(t.as_str(), "-q" | "--quiet" | "--short"))
        .collect();
    operands.len() == 1 && !operands[0].starts_with('-')
}

pub fn git_hash_object_runs_filters(rest: &[String]) -> Option<bool> {
    let mut files: Vec<&str> = Vec::new();
    let mut stdin = false;
    let mut stdin_paths = false;
    let mut no_filters = false;
    let mut path: Option<&str> = None;
    let mut index = 0usize;
    while index < rest.len() {
        let token = rest[index].as_str();
        index += 1;
        if token == "--" {
            files.extend(rest[index..].iter().map(String::as_str));
            break;
        }
        if matches!(token, "-t" | "--path") {
            if index == rest.len() {
                return None;
            }
            if token == "--path" {
                path = Some(rest[index].as_str());
            }
            index += 1;
        } else if let Some(val) = token.strip_prefix("--path=") {
            path = Some(val);
        } else if token == "--stdin" {
            stdin = true;
        } else if token == "--stdin-paths" {
            stdin_paths = true;
        } else if token == "--no-filters" {
            no_filters = true;
        } else if token.starts_with('-') {
            return None;
        } else {
            files.push(token);
        }
    }
    Some(!no_filters && (!files.is_empty() || stdin_paths || (stdin && path.is_some())))
}

fn classify_git_native_invocation(
    sub: &str,
    rest_in: &[String],
    require_known_options: bool,
) -> Option<&'static str> {
    if sub.is_empty() {
        return Some("readonly");
    }
    if sub == "worktree" {
        let rs: Vec<&str> = rest_in.iter().map(String::as_str).collect();
        if matches!(
            rs.as_slice(),
            ["list"] | ["list", "--porcelain"] | ["list", "--porcelain", "-z"]
        ) {
            return Some("readonly");
        }
        if git_worktree_add_destination(rest_in).is_some() {
            return Some("safe_write");
        }
        if git_worktree_lifecycle_targets(rest_in).is_some() {
            return Some("tree_destroying");
        }
        return None;
    }
    if matches!(sub, "merge" | "cherry-pick" | "revert") {
        return classify_git_integration(sub, rest_in, require_known_options);
    }
    if sub == "clean" {
        return classify_git_clean(rest_in);
    }
    if sub == "apply" {
        return classify_git_apply(rest_in, require_known_options);
    }
    if sub == "grep" {
        return classify_git_grep(rest_in);
    }
    if sub == "hash-object" {
        return git_hash_object_runs_filters(rest_in).map(|_| "readonly");
    }
    if sub == "stash" {
        if rest_in.iter().any(|t| {
            t.starts_with("--output") || t.starts_with("--ext-diff") || t.starts_with("--textconv")
        }) {
            return None;
        }
        if !matches!(rest_in.first().map(String::as_str), Some("list" | "show")) {
            return Some("tree_destroying");
        }
        const FLAGS: &[&str] = &[
            "-p",
            "--patch",
            "--stat",
            "--numstat",
            "--name-only",
            "--name-status",
            "--oneline",
            "--no-patch",
            "-s",
            "--raw",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--all",
            "--include-untracked",
            "--only-untracked",
            "-u",
        ];
        const VALUES: &[&str] = &[
            "--format",
            "--pretty",
            "--date",
            "--max-count",
            "-n",
            "--grep",
            "--author",
            "--since",
            "--until",
        ];
        let mut index = 1usize;
        while index < rest_in.len() {
            let token = rest_in[index].as_str();
            index += 1;
            if token == "--" {
                break;
            }
            let (opt, value) = if VALUES.contains(&token) {
                if index == rest_in.len() {
                    return None;
                }
                let v = rest_in[index].as_str();
                index += 1;
                (token, v)
            } else if let Some((o, v)) = token.split_once('=') {
                if VALUES.contains(&o) {
                    (o, v)
                } else {
                    return None;
                }
            } else if !token.starts_with('-')
                || FLAGS.contains(&token)
                || log_num_re().is_match(token)
            {
                continue;
            } else {
                return None;
            };
            if matches!(opt, "--format" | "--pretty") && value.contains("%G") {
                return None;
            }
        }
        return Some("readonly");
    }

    let mut rest: Vec<String> = rest_in.to_vec();
    if matches!(sub, "branch" | "tag" | "push") {
        let values: &[&str] = if sub == "push" {
            &["--push-option", "-o"]
        } else {
            &[
                "--format",
                "--sort",
                "--contains",
                "--no-contains",
                "--merged",
                "--no-merged",
                "--points-at",
            ]
        };
        let mut filtered: Vec<String> = Vec::new();
        let mut index = 0usize;
        while index < rest.len() {
            let token = rest[index].as_str();
            index += 1;
            if token == "--" {
                filtered.extend_from_slice(&rest[index..]);
                break;
            }
            if values.contains(&token) {
                if index == rest.len() {
                    if sub != "push" && GIT_OPTIONAL_COMMIT_OPTIONS.contains(&token) {
                        filtered.push(format!("{token}=value"));
                        continue;
                    }
                    return None;
                }
                index += 1;
                if sub != "push" {
                    filtered.push(format!("{token}=value"));
                }
            } else if let Some((opt, _)) = token.split_once('=') {
                if opt.starts_with("--") && values.contains(&opt) {
                    if sub != "push" {
                        filtered.push(format!("{opt}=value"));
                    }
                } else {
                    filtered.push(token.to_owned());
                }
            } else {
                filtered.push(token.to_owned());
            }
        }
        rest = filtered;
        if require_known_options {
            let known_flags: &[&str] = if sub == "push" {
                &[
                    "--verbose",
                    "--quiet",
                    "--dry-run",
                    "--set-upstream",
                    "--all",
                    "--tags",
                    "--atomic",
                    "--follow-tags",
                    "--porcelain",
                    "--no-verify",
                    "--verify",
                    "--ipv4",
                    "--ipv6",
                    "--force",
                    "--force-with-lease",
                    "--delete",
                    "--mirror",
                ]
            } else {
                &[
                    "-d",
                    "-D",
                    "--delete",
                    "-m",
                    "-M",
                    "--move",
                    "-c",
                    "-C",
                    "--copy",
                    "-f",
                    "--force",
                    "--edit-description",
                    "--set-upstream-to",
                    "--unset-upstream",
                    "--list",
                    "-l",
                    "-a",
                    "--all",
                    "-r",
                    "--remotes",
                    "-v",
                    "-vv",
                    "--verbose",
                    "--show-current",
                ]
            };
            for token in &rest {
                if token.starts_with('-')
                    && !known_flags.contains(&token.as_str())
                    && !values.contains(&token.split('=').next().unwrap_or(token.as_str()))
                    && !(sub == "push" && push_known_short_re().is_match(token))
                    && !(sub != "push" && branch_known_short_re().is_match(token))
                {
                    return None;
                }
            }
        }
    }

    if sub == "branch" {
        if let Some(delete_flag) = rest
            .iter()
            .find(|t| matches!(t.as_str(), "-d" | "--delete"))
        {
            let count = rest.iter().filter(|&t| t == delete_flag).count();
            let has_other = rest
                .iter()
                .any(|t| matches!(t.as_str(), "-d" | "--delete") && t != delete_flag);
            if count == 1 && !has_other {
                let others: Vec<&String> = rest.iter().filter(|&t| t != delete_flag).collect();
                if !others.is_empty() && others.iter().all(|t| !t.starts_with('-')) {
                    return Some("safe_write");
                }
            }
        }
    }

    if matches!(sub, "branch" | "tag") {
        const DESTR_FLAGS: &[&str] = &[
            "-d",
            "-D",
            "--delete",
            "-m",
            "-M",
            "--move",
            "-c",
            "-C",
            "--copy",
            "-f",
            "--force",
            "--edit-description",
            "--set-upstream-to",
            "--unset-upstream",
        ];
        let force_short = if sub == "branch" { "MmdDf" } else { "MmdDcCf" };
        if rest.iter().any(|tok| {
            let head = tok.split('=').next().unwrap_or(tok.as_str());
            DESTR_FLAGS.contains(&head)
                || (tok.starts_with('-')
                    && !tok.starts_with("--")
                    && tok[1..].chars().any(|c| force_short.contains(c)))
        }) {
            return Some("tree_destroying");
        }
        if rest.is_empty()
            || rest.iter().all(|tok| {
                matches!(
                    tok.as_str(),
                    "-a" | "--all"
                        | "-r"
                        | "--remotes"
                        | "-v"
                        | "-vv"
                        | "--verbose"
                        | "--show-current"
                ) || branch_short_re().is_match(tok)
            })
        {
            return Some("readonly");
        }
        const LIST_KEYS: &[&str] = &[
            "--list",
            "-l",
            "--contains",
            "--no-contains",
            "--merged",
            "--no-merged",
            "--points-at",
            "--format",
            "--sort",
        ];
        if rest
            .iter()
            .any(|tok| LIST_KEYS.contains(&tok.split('=').next().unwrap_or(tok.as_str())))
        {
            const ALLOWED: &[&str] = &[
                "--list",
                "--format",
                "--sort",
                "--contains",
                "--no-contains",
                "--merged",
                "--no-merged",
                "--points-at",
            ];
            let all_ok = rest.iter().all(|tok| {
                !tok.starts_with('-')
                    || branch_list_short_re().is_match(tok)
                    || matches!(tok.as_str(), "--all" | "--remotes" | "--verbose")
                    || ALLOWED.iter().any(|&f| {
                        tok == f
                            || (tok.starts_with(f) && tok.as_bytes().get(f.len()) == Some(&b'='))
                    })
            });
            if all_ok {
                return Some("readonly");
            }
        }
        return if rest.iter().all(|t| !t.starts_with('-')) {
            Some("safe_write")
        } else {
            None
        };
    }

    if sub == "config" {
        const READS: &[&str] = &[
            "--get",
            "--get-all",
            "--get-regexp",
            "--get-urlmatch",
            "--list",
            "-l",
            "--show-origin",
            "--show-scope",
            "--local",
            "--global",
            "--system",
            "--includes",
            "--null",
            "-z",
        ];
        if matches!(rest.first().map(String::as_str), Some("get" | "list")) {
            return if rest.iter().any(|t| t.starts_with("--output")) {
                None
            } else {
                Some("readonly")
            };
        }
        if rest.iter().any(|t| {
            matches!(
                t.as_str(),
                "--get" | "--get-all" | "--get-regexp" | "--get-urlmatch" | "--list" | "-l"
            )
        }) {
            return if rest
                .iter()
                .all(|t| !t.starts_with('-') || READS.contains(&t.as_str()))
            {
                Some("readonly")
            } else {
                None
            };
        }
        let operands: Vec<&String> = rest.iter().filter(|t| !t.starts_with('-')).collect();
        if operands.len() == 1
            && !GIT_CONFIG_ACTIONS.contains(&operands[0].as_str())
            && rest
                .iter()
                .filter(|t| t.starts_with('-'))
                .all(|t| READS.contains(&t.as_str()))
        {
            return Some("readonly");
        }
        return None;
    }

    if sub == "remote" {
        return if rest.is_empty() || (rest.len() == 1 && rest[0] == "-v") {
            Some("readonly")
        } else {
            None
        };
    }

    if sub == "reflog" {
        return if matches!(
            rest.first().map(String::as_str),
            Some("expire" | "delete" | "drop")
        ) {
            Some("tree_destroying")
        } else {
            Some("readonly")
        };
    }

    if matches!(sub, "update-ref" | "symbolic-ref" | "replace") {
        if sub == "symbolic-ref" && git_symbolic_ref_reads(&rest) {
            return Some("readonly");
        }
        return Some("tree_destroying");
    }

    if sub == "commit" && commit_rewrites_history(&rest) {
        return Some("tree_destroying");
    }

    if sub == "fetch"
        && rest.iter().any(|tok| {
            tok.starts_with("--force")
                || tok.starts_with("--prune")
                || tok.starts_with("--update-head-ok")
                || tok.starts_with('+')
                || fetch_short_re().is_match(tok)
        })
    {
        return Some("tree_destroying");
    }

    if sub == "push"
        && rest.iter().any(|tok| {
            tok.starts_with("--force")
                || tok.starts_with("--delete")
                || tok.starts_with("--mirror")
                || tok.starts_with('+')
                || tok.starts_with(':')
                || push_short_destr_re().is_match(tok)
        })
    {
        return Some("tree_destroying");
    }

    if sub == "push" {
        const FLAGS: &[&str] = &[
            "--verbose",
            "--quiet",
            "--dry-run",
            "--set-upstream",
            "--all",
            "--tags",
            "--atomic",
            "--follow-tags",
            "--porcelain",
            "--no-verify",
            "--verify",
            "--ipv4",
            "--ipv6",
        ];
        if rest.iter().any(|tok| {
            tok.starts_with('-')
                && !FLAGS.contains(&tok.as_str())
                && !push_short_safe_re().is_match(tok)
        }) {
            return None;
        }
    }

    if GIT_READONLY_SUBCOMMANDS.contains(&sub) {
        if rest.iter().any(|t| {
            t.starts_with("--output") || t.starts_with("--ext-diff") || t.starts_with("--textconv")
        }) {
            return None;
        }
        return Some("readonly");
    }
    if matches!(sub, "checkout" | "switch") {
        return Some(classify_checkout_like(sub, &rest));
    }
    if GIT_GUARD_SAFE_WRITE.contains(&sub) {
        return Some("safe_write");
    }
    if GIT_GUARD_TREE_DESTROYING.contains(&sub) {
        return Some("tree_destroying");
    }
    None
}

pub fn classify_git_invocation(
    args: &[String],
    require_known_options: bool,
) -> Option<&'static str> {
    let (sub, rest, unproved, autostash) = git_invocation_details(args)?;
    let native = classify_git_native_invocation(&sub, &rest, require_known_options);
    if autostash && sub == "merge" && !require_known_options {
        return Some("tree_destroying");
    }
    if unproved {
        return if native == Some("tree_destroying") && !require_known_options {
            Some("tree_destroying")
        } else {
            None
        };
    }
    native
}

// ── Lease-free Git inspection grammar ───────────────────────────────────

pub fn lease_free_git_segment(command: &str) -> Option<String> {
    if command.is_empty() || shell_source_has_expansion(command, true) {
        return None;
    }
    let masked = mask_quoted_literals(command);
    if masked.chars().any(|c| {
        matches!(
            c,
            '\r' | '\n'
                | '#'
                | ';'
                | '&'
                | '|'
                | '<'
                | '>'
                | '('
                | ')'
                | '{'
                | '}'
                | '*'
                | '?'
                | '['
                | ']'
                | '\\'
        )
    }) {
        return None;
    }
    let words = command_segment_words(command).ok()?;
    if words.is_empty() || !matches!(words[0].as_str(), "git" | "/usr/bin/git" | "/bin/git") {
        return None;
    }
    let mut directory_args: Vec<String> = Vec::new();
    let mut index = 1usize;
    while index < words.len() {
        let word = words[index].as_str();
        if matches!(word, "--no-pager" | "--no-optional-locks") {
            index += 1;
        } else if word == "-c"
            && index + 1 < words.len()
            && HARMLESS_GIT_CONFIG.contains(&words[index + 1].as_str())
        {
            index += 2;
        } else if word == "-C" && index + 1 < words.len() {
            directory_args.push(words[index].clone());
            directory_args.push(words[index + 1].clone());
            index += 2;
        } else {
            break;
        }
    }
    if index >= words.len() {
        return None;
    }
    let verb = words[index].as_str();
    let original_args = words[index + 1..].to_vec();
    if classify_git_invocation(&words[1..], true) != Some("readonly") {
        return None;
    }
    if matches!(verb, "--version" | "version") {
        if !(original_args.is_empty()
            || (original_args.len() == 1 && original_args[0] == "--build-options"))
        {
            return None;
        }
        let mut out = vec![
            words[0].clone(),
            "--no-pager".into(),
            "--no-optional-locks".into(),
        ];
        out.extend(directory_args);
        out.push(verb.to_owned());
        out.extend(original_args);
        return Some(shlex_join(&out));
    }
    if verb == "clean" {
        if classify_git_clean(&original_args) != Some("readonly") {
            return None;
        }
        let mut out = vec![
            words[0].clone(),
            "--no-pager".into(),
            "--no-optional-locks".into(),
            "-c".into(),
            "core.fsmonitor=false".into(),
            "-c".into(),
            "log.showSignature=false".into(),
            "-c".into(),
            "format.pretty=medium".into(),
        ];
        out.extend(directory_args);
        out.push(verb.to_owned());
        out.extend(original_args);
        return Some(shlex_join(&out));
    }
    if verb == "grep" {
        if classify_git_grep(&original_args) != Some("readonly") {
            return None;
        }
        let mut out = vec![
            words[0].clone(),
            "--no-pager".into(),
            "--no-optional-locks".into(),
        ];
        out.extend(directory_args);
        out.push(verb.to_owned());
        out.extend(original_args);
        return Some(shlex_join(&out));
    }
    if verb == "hash-object" {
        if git_hash_object_runs_filters(&original_args) != Some(false) {
            return None;
        }
        let mut out = vec![
            words[0].clone(),
            "--no-pager".into(),
            "--no-optional-locks".into(),
        ];
        out.extend(directory_args);
        out.push(verb.to_owned());
        out.extend(original_args);
        return Some(shlex_join(&out));
    }

    let (verb_flags, verb_values) = lease_free_verb_tables(verb)?;
    if verb == "worktree" && original_args.first().map(String::as_str) != Some("list") {
        return None;
    }
    let args: &[String] =
        if verb == "reflog" && original_args.first().map(String::as_str) == Some("show") {
            &original_args[1..]
        } else if verb == "stash" {
            if !matches!(
                original_args.first().map(String::as_str),
                Some("list" | "show")
            ) {
                return None;
            }
            &original_args[1..]
        } else {
            &original_args
        };

    let mut idx = 0usize;
    while idx < args.len() {
        let word = args[idx].as_str();
        if word == "--" {
            break;
        }
        let option = word.split('=').next().unwrap_or(word);
        if verb_flags.contains(word) || !word.starts_with('-') {
            idx += 1;
        } else if verb_values.contains(option) {
            let value = if let Some((_, v)) = word.split_once('=') {
                idx += 1;
                v
            } else if idx + 1 < args.len() {
                let v = args[idx + 1].as_str();
                idx += 2;
                v
            } else if verb == "branch" && GIT_OPTIONAL_COMMIT_OPTIONS.contains(&option) {
                idx += 1;
                continue;
            } else {
                return None;
            };
            if matches!(option, "--format" | "--pretty" | "--group")
                && (value.contains("%G") || signature_atom_re().is_match(value))
            {
                return None;
            }
        } else if (matches!(verb, "log" | "show" | "rev-list" | "reflog" | "stash")
            && log_num_re().is_match(word))
            || (verb == "branch" && branch_short_re().is_match(word))
            || (verb == "diff" && diff_u_re().is_match(word))
            || (verb == "log"
                && (word.starts_with("-S") || word.starts_with("-G"))
                && word.len() > 2)
        {
            idx += 1;
        } else {
            return None;
        }
    }

    let mut hardening: Vec<String> =
        if matches!(verb, "log" | "show" | "diff" | "reflog" | "stash" | "blame") {
            ["--no-ext-diff", "--no-textconv"]
                .into_iter()
                .filter(|f| !original_args.iter().any(|a| a == f))
                .map(str::to_owned)
                .collect()
        } else {
            Vec::new()
        };
    if verb == "blame" {
        hardening.retain(|f| f != "--no-ext-diff");
    }
    let mut hardened_args: Vec<String> = Vec::new();
    if verb == "stash"
        || (verb == "reflog" && original_args.first().map(String::as_str) == Some("show"))
    {
        if !original_args.is_empty() {
            hardened_args.push(original_args[0].clone());
            hardened_args.extend(hardening);
            hardened_args.extend_from_slice(&original_args[1..]);
        }
    } else {
        hardened_args.extend(hardening);
        hardened_args.extend(original_args);
    }

    let mut out = vec![
        words[0].clone(),
        "--no-pager".into(),
        "--no-optional-locks".into(),
    ];
    if verb != "config" {
        out.extend([
            "-c".into(),
            "core.fsmonitor=false".into(),
            "-c".into(),
            "log.showSignature=false".into(),
            "-c".into(),
            "format.pretty=medium".into(),
        ]);
    }
    out.extend(directory_args);
    out.push(verb.to_owned());
    out.extend(hardened_args);
    Some(shlex_join(&out))
}

fn lease_free_verb_tables(verb: &str) -> Option<(HashSet<&'static str>, HashSet<&'static str>)> {
    const DIFF_FLAGS: &[&str] = &[
        "--stat",
        "--numstat",
        "--shortstat",
        "--name-only",
        "--name-status",
        "--check",
        "--raw",
        "--summary",
        "--patch",
        "-p",
        "--no-patch",
        "-s",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--color=never",
        "--color=auto",
        "--color=always",
        "--exit-code",
        "--quiet",
        "--cached",
        "--staged",
        "--no-index",
        "--ignore-space-change",
        "--ignore-all-space",
        "--ignore-space-at-eol",
        "--binary",
        "--full-index",
    ];
    const LOG_EXTRA: &[&str] = &[
        "--oneline",
        "--graph",
        "--all",
        "--decorate",
        "--decorate=short",
        "--decorate=full",
        "--decorate=auto",
        "--decorate=no",
        "--no-decorate",
        "--no-show-signature",
        "--reverse",
        "--date-order",
        "--topo-order",
        "--first-parent",
        "--no-merges",
        "--merges",
        "-i",
        "--regexp-ignore-case",
        "--all-match",
        "--invert-grep",
        "--basic-regexp",
        "--extended-regexp",
        "--fixed-strings",
        "--perl-regexp",
        "-E",
        "-F",
        "-P",
    ];
    const LOG_VALUES: &[&str] = &[
        "-n",
        "--max-count",
        "--format",
        "--pretty",
        "--date",
        "--since",
        "--until",
        "--author",
        "--grep",
    ];

    let mut flags: HashSet<&'static str> = HashSet::new();
    let mut values: HashSet<&'static str> = HashSet::new();
    match verb {
        "status" => {
            flags.extend([
                "-s",
                "--short",
                "-b",
                "--branch",
                "-z",
                "--null",
                "--porcelain",
                "--porcelain=1",
                "--porcelain=2",
                "--porcelain=v1",
                "--porcelain=v2",
                "--long",
                "--show-stash",
                "--ahead-behind",
                "--no-ahead-behind",
                "-u",
                "-uno",
                "-unormal",
                "-uall",
                "--untracked-files=no",
                "--untracked-files=normal",
                "--untracked-files=all",
            ]);
        }
        "branch" => {
            flags.extend([
                "--show-current",
                "--list",
                "-l",
                "-a",
                "--all",
                "-r",
                "--remotes",
                "-v",
                "-vv",
                "--verbose",
            ]);
            values.extend([
                "--format",
                "--sort",
                "--contains",
                "--no-contains",
                "--merged",
                "--no-merged",
                "--points-at",
            ]);
        }
        "tag" => {
            flags.extend(["--list", "-l", "-n"]);
            values.extend([
                "--format",
                "--sort",
                "--contains",
                "--merged",
                "--no-merged",
                "--points-at",
            ]);
        }
        "worktree" => {
            flags.extend(["list", "--porcelain", "-z"]);
        }
        "check-ignore" => {
            flags.extend([
                "-q",
                "--quiet",
                "-v",
                "--verbose",
                "-n",
                "--non-matching",
                "-z",
                "--stdin",
                "--no-index",
            ]);
        }
        "remote" => {
            flags.extend(["-v", "--verbose"]);
        }
        "rev-parse" => {
            flags.extend([
                "--show-toplevel",
                "--git-dir",
                "--git-common-dir",
                "--show-prefix",
                "--is-inside-work-tree",
                "--is-bare-repository",
                "--verify",
                "--short",
                "--abbrev-ref",
                "--symbolic",
                "--symbolic-full-name",
                "--git-path",
            ]);
        }
        "ls-files" => {
            flags.extend([
                "-z",
                "-s",
                "--stage",
                "-c",
                "--cached",
                "-d",
                "--deleted",
                "-m",
                "--modified",
                "-o",
                "--others",
                "-i",
                "--ignored",
                "--exclude-standard",
                "--eol",
                "--full-name",
                "--error-unmatch",
            ]);
            values.extend(["--exclude", "--exclude-from"]);
        }
        "ls-tree" => {
            flags.extend([
                "-r",
                "-t",
                "-d",
                "-l",
                "-z",
                "--long",
                "--name-only",
                "--name-status",
                "--full-name",
                "--full-tree",
            ]);
        }
        "merge-base" => {
            flags.extend([
                "-a",
                "--all",
                "--is-ancestor",
                "--octopus",
                "--independent",
                "--fork-point",
            ]);
        }
        "symbolic-ref" => {
            flags.extend(["-q", "--quiet", "--short"]);
        }
        "cherry" => {
            flags.extend(["-v", "--verbose", "--abbrev"]);
            values.insert("--abbrev");
        }
        "cat-file" => {
            flags.extend([
                "-p",
                "-t",
                "-s",
                "-e",
                "--batch",
                "--batch-check",
                "--batch-all-objects",
                "--unordered",
            ]);
        }
        "for-each-ref" => {
            values.extend([
                "--format",
                "--sort",
                "--count",
                "--points-at",
                "--contains",
                "--merged",
            ]);
        }
        "config" => {
            flags.extend([
                "--get",
                "--get-all",
                "--get-regexp",
                "--get-urlmatch",
                "--list",
                "-l",
                "--show-origin",
                "--show-scope",
                "--local",
                "--global",
                "--system",
                "--includes",
                "--null",
                "-z",
                "get",
                "list",
            ]);
        }
        "describe" => {
            flags.extend([
                "--always", "--tags", "--all", "--long", "--dirty", "--broken",
            ]);
            values.extend(["--abbrev", "--match", "--exclude", "--dirty", "--broken"]);
        }
        "name-rev" => {
            flags.extend([
                "--name-only",
                "--tags",
                "--all",
                "--no-undefined",
                "--always",
            ]);
        }
        "blame" => {
            flags.extend([
                "--no-textconv",
                "-n",
                "-s",
                "-p",
                "--porcelain",
                "--line-porcelain",
            ]);
            values.extend(["-L", "--contents"]);
        }
        "shortlog" => {
            flags.extend([
                "-n",
                "-s",
                "-e",
                "--numbered",
                "--summary",
                "--email",
                "--all",
            ]);
            values.extend(["--format", "--group"]);
        }
        "count-objects" => {
            flags.extend(["-v", "--verbose", "-H", "--human-readable", "-vH", "-Hv"]);
        }
        "grep" => {
            flags.extend(GIT_GREP_FLAGS.iter().copied());
        }
        "diff" => {
            flags.extend(DIFF_FLAGS.iter().copied());
            values.extend(["--diff-filter", "--relative"]);
        }
        "log" => {
            flags.extend(DIFF_FLAGS.iter().copied());
            flags.extend(LOG_EXTRA.iter().copied());
            flags.extend(["--pickaxe-regex", "--pickaxe-all"]);
            values.extend(LOG_VALUES.iter().copied());
            values.extend(["-S", "-G"]);
        }
        "show" => {
            flags.extend(DIFF_FLAGS.iter().copied());
            flags.extend(LOG_EXTRA.iter().copied());
            values.extend(["--format", "--pretty", "--date"]);
        }
        "rev-list" => {
            flags.extend(DIFF_FLAGS.iter().copied());
            flags.extend(LOG_EXTRA.iter().copied());
            flags.extend(["--count", "--left-right", "--boundary", "--objects"]);
            values.extend(LOG_VALUES.iter().copied());
        }
        "reflog" | "stash" => {
            flags.extend(DIFF_FLAGS.iter().copied());
            flags.extend(LOG_EXTRA.iter().copied());
            values.extend(LOG_VALUES.iter().copied());
        }
        _ => return None,
    }
    Some((flags, values))
}

pub fn git_read_expansion_inert(source: &str) -> bool {
    let masked = mask_quoted_literals(source);
    if masked.chars().any(|c| matches!(c, '<' | '>' | '`')) || source.contains("$(") {
        return false;
    }
    let Ok(tokens) = shell_words(source, true, true) else {
        return false;
    };
    let Ok(shapes) = command_segment_word_shapes(source) else {
        return false;
    };
    let texts: Vec<String> = tokens.into_iter().map(|t| t.text).collect();
    let mut index = 1usize;
    while index < texts.len()
        && matches!(
            texts[index].as_str(),
            "--no-pager" | "--no-optional-locks" | "-c" | "-C"
        )
    {
        index += if matches!(texts[index].as_str(), "-c" | "-C") {
            2
        } else {
            1
        };
    }
    if texts.is_empty()
        || posix_basename(&texts[0]) != "git"
        || index >= texts.len()
        || !EXPANSION_INERT_GIT_VERBS.contains(&texts[index].as_str())
        || shapes[..=index].iter().any(|s| s.computed)
    {
        return false;
    }
    let expanded: Vec<usize> = shapes
        .iter()
        .enumerate()
        .filter_map(|(pos, s)| s.computed.then_some(pos))
        .collect();
    if expanded.is_empty() || expanded.iter().any(|&pos| shapes[pos].hidden) {
        return false;
    }
    for probe in ["x", "%G?"] {
        let mut words = texts.clone();
        for &pos in &expanded {
            words[pos] = simple_parameter_re()
                .replace_all(&texts[pos], probe)
                .into_owned();
            if words[pos].contains('$') {
                return false;
            }
        }
        if lease_free_git_segment(&shlex_join(&words)).is_none() {
            return false;
        }
    }
    true
}

pub fn lease_free_git_command(command: &str) -> Option<String> {
    if command.is_empty() || shell_source_has_expansion(command, true) {
        return None;
    }
    let masked = mask_quoted_literals(command);
    if masked.chars().any(|c| {
        matches!(
            c,
            '\r' | '\n'
                | '#'
                | '<'
                | '>'
                | '('
                | ')'
                | '{'
                | '}'
                | '*'
                | '?'
                | '['
                | ']'
                | '~'
                | '\\'
        )
    }) {
        return None;
    }
    let spans = split_pipeline_spans(command, false);
    if spans.is_empty()
        || !command[..spans[0].0].trim().is_empty()
        || !command[spans[spans.len() - 1].1..].trim().is_empty()
    {
        return None;
    }
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut saw_git = false;
    for (index, &(start, end)) in spans.iter().enumerate() {
        if index > 0 {
            let sep = command[spans[index - 1].1..start].trim();
            if !matches!(sep, ";" | "&&" | "||" | "|") {
                return None;
            }
        }
        let segment = command[start..end].trim();
        let words = command_segment_words(segment).ok()?;
        if words.is_empty() {
            return None;
        }
        if posix_basename(&words[0]) == "git" {
            let hardened = lease_free_git_segment(segment)?;
            replacements.push((start, end, hardened));
            saw_git = true;
        } else if !(independent_runtime_command(segment)
            || (matches!(
                words[0].as_str(),
                "head" | "tail" | "wc" | "cat" | "cut" | "tr"
            ) && !command_checkout_mutation(segment, "")))
        {
            return None;
        }
    }
    if !saw_git {
        return None;
    }
    let mut out = command.to_owned();
    for (start, end, hardened) in replacements.into_iter().rev() {
        out = format!("{} {hardened} {}", &out[..start], &out[end..]);
    }
    Some(out.trim().to_owned())
}

pub fn git_guard_classify(command: &str, require_known_segments: bool) -> Option<&'static str> {
    if command.is_empty() || !command.contains("git") {
        return None;
    }
    let mut saw_git = false;
    let mut saw_safe_write = false;
    let mut saw_tree_destroying = false;
    let mut saw_unknown = false;
    for raw_seg in split_pipeline(command) {
        let seg = peeled_command(raw_seg.trim());
        if seg.is_empty() {
            continue;
        }
        let words_sw = shell_words(&seg, false, false).unwrap_or_default();
        let mut words: Vec<String> = words_sw.into_iter().map(|w| w.text).collect();
        let mut i = 0;
        while i < words.len() && env_assignment_guard_re().is_match(&words[i]) {
            i += 1;
        }
        words = git_command_words(&words[i..]);
        if git_config_env_re().is_match(&seg) {
            saw_unknown = true;
        }
        if words.is_empty() {
            saw_unknown = true;
            continue;
        }
        if shell_source_has_expansion(&seg, false) {
            saw_unknown = true;
        }
        let base = posix_basename(&words[0]);
        if base != "git" {
            if is_readonly_command(base) && !is_destructive_command(&seg) {
                continue;
            }
            saw_unknown = true;
            continue;
        }
        saw_git = true;
        let cls = classify_git_invocation(&words[1..], require_known_segments);
        if cls == Some("readonly") && has_file_redirect(&mask_quoted_literals(&seg)) {
            saw_unknown = true;
        }
        match cls {
            Some("tree_destroying") => saw_tree_destroying = true,
            None => saw_unknown = true,
            Some("safe_write") => saw_safe_write = true,
            _ => {}
        }
    }
    if require_known_segments && saw_unknown {
        return None;
    }
    if saw_tree_destroying {
        return Some("tree_destroying");
    }
    if !saw_git || saw_unknown {
        return None;
    }
    Some(if saw_safe_write {
        "safe_write"
    } else {
        "readonly"
    })
}

pub fn command_requires_workspace_runtime(command: &str) -> bool {
    !(git_guard_classify(command, true) == Some("readonly")
        && lease_free_git_command(command).is_some())
}

fn harden_substitution_bodies(command: &str, view: &str) -> String {
    if command_segment_dynamic_kinds(command).contains("heredoc") {
        return command.to_owned();
    }
    let Some(bodies) = command_substitution_bodies(command, false) else {
        return command.to_owned();
    };
    let view_chars: Vec<char> = view.chars().collect();
    let cmd_chars: Vec<char> = command.chars().collect();
    let mut out = command.to_owned();
    for (start, end, body) in bodies.into_iter().rev() {
        let char_pos = command[..start].chars().count();
        if view_chars.get(char_pos) != cmd_chars.get(char_pos) {
            continue;
        }
        let raw = &command[start..end];
        if raw.starts_with('`') {
            if !raw.contains('\\') {
                let hardened = harden_git_inspections(&body);
                out = format!("{}`{hardened}`{}", &out[..start], &out[end..]);
            }
        } else {
            let hardened = harden_git_inspections(&body);
            out = format!("{}$({hardened}){}", &out[..start], &out[end..]);
        }
    }
    out
}

pub fn harden_git_inspections(command: &str) -> String {
    let Some(text) = command_rewrite_text(command) else {
        return command.to_owned();
    };
    let updated = harden_substitution_bodies(command, &text.view);
    let Some(text2) = command_rewrite_text(&updated) else {
        return updated;
    };
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    for (c_start, c_end) in text2.ranges {
        let b_start = char_to_byte_offset(&updated, c_start);
        let b_end = char_to_byte_offset(&updated, c_end);
        let segment = updated[b_start..b_end].trim();
        let mut hardened = lease_free_git_segment(segment);
        if hardened.is_none() {
            if let Some((core, suffix)) = command_segment_discardable_redirect_split(segment) {
                if let Some(core_hardened) = lease_free_git_segment(&core) {
                    hardened = Some(format!("{core_hardened} {suffix}"));
                }
            }
        }
        if let Some(h) = hardened {
            if h != segment {
                replacements.push((b_start, b_end, h));
            }
        }
    }
    let mut out = updated;
    for (start, end, hardened) in replacements.into_iter().rev() {
        let left_pad = if start > 0 { " " } else { "" };
        let right_pad = if end < out.len() { " " } else { "" };
        out = format!(
            "{}{left_pad}{hardened}{right_pad}{}",
            &out[..start],
            &out[end..]
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn classify_git_invocation_distinguishes_readonly_safe_write_tree_destroying_and_unknown() {
        // Read-only invocations
        for args in [
            vec_s(&["status", "--porcelain"]),
            vec_s(&["log", "-n", "5", "--oneline"]),
            vec_s(&["diff", "--cached"]),
            vec_s(&["show", "HEAD:Cargo.toml"]),
            vec_s(&["branch", "--list"]),
            vec_s(&["tag", "-l"]),
            vec_s(&["rev-parse", "HEAD"]),
            vec_s(&["ls-files", "-z"]),
            vec_s(&["config", "--get", "user.name"]),
            vec_s(&["stash", "list"]),
            vec_s(&["worktree", "list"]),
            vec_s(&["clean", "-n"]),
            vec_s(&["clean", "--dry-run", "-d"]),
            vec_s(&["-C", "/repo", "--no-pager", "status"]),
        ] {
            assert_eq!(
                classify_git_invocation(&args, false),
                Some("readonly"),
                "expected readonly for {args:?}"
            );
        }

        // Safe-write invocations
        for args in [
            vec_s(&["add", "src/lib.rs"]),
            vec_s(&["commit", "-m", "msg"]),
            vec_s(&["fetch", "origin"]),
            vec_s(&["push", "origin", "feat"]),
            vec_s(&["branch", "new-branch"]),
            vec_s(&["worktree", "add", "-b", "feat", "/tmp/wt"]),
        ] {
            assert_eq!(
                classify_git_invocation(&args, false),
                Some("safe_write"),
                "expected safe_write for {args:?}"
            );
        }

        // Tree-destroying invocations
        for args in [
            vec_s(&["checkout", "--", "src/lib.rs"]),
            vec_s(&["switch", "main"]),
            vec_s(&["reset", "--hard", "HEAD"]),
            vec_s(&["reset", "--soft", "HEAD~1"]),
            vec_s(&["restore", "src/lib.rs"]),
            vec_s(&["restore", "--staged", "src/lib.rs"]),
            vec_s(&["clean", "-fd"]),
            vec_s(&["clean", "-fdx"]),
            vec_s(&["stash", "push"]),
            vec_s(&["stash", "pop"]),
            vec_s(&["branch", "-D", "old"]),
            vec_s(&["push", "--force", "origin", "main"]),
            vec_s(&["commit", "--amend", "--no-edit"]),
            vec_s(&["rebase", "main"]),
            vec_s(&["merge", "--abort"]),
            vec_s(&["worktree", "remove", "/tmp/wt"]),
            vec_s(&["worktree", "remove", "--force", "/tmp/wt"]),
        ] {
            assert_eq!(
                classify_git_invocation(&args, false),
                Some("tree_destroying"),
                "expected tree_destroying for {args:?}"
            );
        }

        // Dangerous global -c overrides or unknown subcommands yield None (fail closed)
        assert_eq!(
            classify_git_invocation(&vec_s(&["-c", "core.fsmonitor=evil", "status"]), true),
            None
        );
        assert_eq!(
            classify_git_invocation(&vec_s(&["unknown-subcmd"]), true),
            None
        );
    }

    #[test]
    fn worktree_apply_integration_clean_and_grep_helpers_report_exact_evidence() {
        assert_eq!(
            git_worktree_add_destination(&vec_s(&["add", "-b", "feat", "/tmp/wt", "HEAD"])),
            Some("/tmp/wt".into())
        );
        assert_eq!(
            git_worktree_add_destination(&vec_s(&["add", "--detach", "/tmp/wt"])),
            Some("/tmp/wt".into())
        );
        assert_eq!(
            git_worktree_add_destination(&vec_s(&["add", "/tmp/wt"])),
            None
        );

        let rm_lc = git_worktree_lifecycle(&vec_s(&["remove", "--force", "/tmp/wt"])).unwrap();
        assert_eq!(
            rm_lc,
            GitWorktreeLifecycle {
                operation: "remove".into(),
                paths: vec!["/tmp/wt".into()],
                forced: true,
            }
        );
        let mv_lc = git_worktree_lifecycle(&vec_s(&["move", "/tmp/a", "/tmp/b"])).unwrap();
        assert!(!mv_lc.forced);
        assert_eq!(mv_lc.paths, vec!["/tmp/a", "/tmp/b"]);
        assert_eq!(git_worktree_lifecycle(&vec_s(&["remove", "~/wt"])), None);
        assert_eq!(git_worktree_lifecycle(&vec_s(&["list"])), None);

        let apply_ev = git_apply_option_evidence(&vec_s(&["--reject", "--3way", "patch.diff"]));
        assert!(apply_ev
            .risky_options
            .iter()
            .any(|o| o.contains("--reject")));
        assert!(apply_ev.unknown_options.is_empty());

        let merge_ev = git_integration_option_evidence(
            "merge",
            &vec_s(&["--abort", "--strategy-option=theirs", "--weird-opt"]),
        );
        assert!(merge_ev.risky_options.iter().any(|o| o == "--abort"));
        assert!(merge_ev.unknown_options.iter().any(|o| o == "--weird-opt"));

        let unsupported = git_integration_option_evidence("status", &[]);
        assert_eq!(
            unsupported.unknown_options,
            vec!["unsupported integration verb"]
        );

        assert_eq!(classify_git_clean(&vec_s(&["-n", "-d"])), Some("readonly"));
        assert_eq!(
            classify_git_clean(&vec_s(&["-fd"])),
            Some("tree_destroying")
        );
        assert_eq!(
            classify_git_grep(&vec_s(&["-n", "needle", "src/"])),
            Some("readonly")
        );
        assert_eq!(classify_git_grep(&vec_s(&["-O", "vi", "needle"])), None);
        assert_eq!(
            git_hash_object_runs_filters(&vec_s(&["--no-filters", "a"])),
            Some(false)
        );
        assert_eq!(git_hash_object_runs_filters(&vec_s(&["a"])), Some(true));
    }

    #[test]
    fn git_guard_classify_lease_free_and_harden_git_inspections_compose_pipelines() {
        assert_eq!(
            git_guard_classify("git status | head -n 20", true),
            Some("readonly")
        );
        assert_eq!(
            git_guard_classify("git add a.rs && git commit -m ok", true),
            Some("safe_write")
        );
        assert_eq!(
            git_guard_classify("git status && git reset --hard HEAD", true),
            Some("tree_destroying")
        );
        // Redirecting a readonly git command to a file makes it unknown when require_known_segments=true
        assert_eq!(git_guard_classify("git status > out.txt", true), None);
        // GIT_* env overrides fail closed
        assert_eq!(
            git_guard_classify("GIT_CONFIG_PARAMETERS=x git status", true),
            None
        );
        // Dynamic expansion fails closed
        assert_eq!(git_guard_classify("git status $ARGS", true), None);
        // Non-git command returns None
        assert_eq!(git_guard_classify("cargo test", false), None);

        // Lease-free hardening adds --no-optional-locks for read-only inspections
        assert!(!command_requires_workspace_runtime(
            "git status --porcelain"
        ));
        assert!(command_requires_workspace_runtime("git reset --hard HEAD"));
        let hardened = harden_git_inspections("git status --porcelain");
        assert!(
            hardened.contains("--no-optional-locks"),
            "expected --no-optional-locks in {hardened:?}"
        );
        // Heredoc data body is not rewritten
        let heredoc_cmd = "cat <<'EOF'\ngit status\nEOF";
        assert_eq!(harden_git_inspections(heredoc_cmd), heredoc_cmd);
    }
}
