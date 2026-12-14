//! Pure-Rust port of `packages/tofu-project/src`:
//! shell cwd-change tracking, literal loop-body cd expansion, Git config helper
//! inspection, standalone/metadata/tree lease effects, and `git_command_scopes`.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use crate::command_heredoc::literal_heredoc_body_view;
use crate::command_setup::{
    literal_loop_values, loop_head_re, ordinary_loop_variable, substitute_loop_reference,
};
use crate::error::{ProjectError, ProjectResult};
use crate::git_classify::{
    classify_git_invocation, git_read_expansion_inert, git_worktree_add_destination,
    git_worktree_lifecycle, lease_free_git_command, lease_free_git_segment, GitWorktreeLifecycle,
    GIT_GUARD_GLOBAL_BARE_FLAGS, GIT_GUARD_GLOBAL_VALUE_OPTS, HARMLESS_GIT_CONFIG,
};
use crate::shell_lex::{
    command_segment_discardable_redirect_split, command_segment_word_shapes, command_segment_words,
    command_substitution_bodies, env_assignment_guard_re, mask_quoted_literals, peeled_command,
    pipeline_span_separator, shell_source_has_expansion, shell_words, split_pipeline,
    split_pipeline_spans, unwrap_process_wrappers, WordShape, MAX_WRAPPER_DEPTH,
};
use crate::shlex_compat::{
    byte_to_char_offset, checkout_binding, checkout_identity, lexists, posix_basename, posix_join,
    posix_normpath, posix_realpath, shlex_join,
};

pub const UNRESOLVED_CWD: &str = "/dev/null/tofu-unresolved-cwd";
pub const AUTOMATIC_GIT_MAINTENANCE_OFF: &str =
    "'gc.auto=0' 'maintenance.auto=false' 'gc.autoDetach=false' 'maintenance.autoDetach=false'";

const LOOP_HEADS: &[&str] = &["for", "while", "until", "select"];
const GIT_TARGET_VARIABLES: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
];

const HOOK_NAMES: &[&str] = &[
    "pre-commit",
    "prepare-commit-msg",
    "commit-msg",
    "post-commit",
    "reference-transaction",
    "post-checkout",
    "post-merge",
    "pre-rebase",
    "applypatch-msg",
    "pre-applypatch",
    "post-applypatch",
    "post-rewrite",
    "post-index-change",
    "pre-auto-gc",
    "post-update",
];

const GIT_DIFF_PLUMBING_OPTIONS: &[&str] = &[
    "-r",
    "-t",
    "--root",
    "--no-commit-id",
    "--name-only",
    "--name-status",
    "--stat",
    "--numstat",
    "--shortstat",
    "--summary",
    "-p",
    "-u",
    "--patch",
    "-s",
    "--no-patch",
    "-z",
    "-M",
    "-C",
    "-B",
    "--find-renames",
    "--find-copies",
    "--no-renames",
    "--always",
    "-m",
    "-c",
    "--cc",
    "--raw",
    "--abbrev",
    "--full-index",
    "--diff-filter",
    "--relative",
    "--cached",
    "--quiet",
    "--exit-code",
    "--merge-base",
    "--ignore-space-change",
    "--ignore-all-space",
    "-w",
    "-b",
    "-q",
    "-0",
    "-1",
    "-2",
    "-3",
    "--no-color",
    "--color",
    "--pretty",
    "--format",
    "--no-ext-diff",
    "--no-textconv",
];

const REV_LIST_OPTIONS: &[&str] = &[
    "--max-parents",
    "--min-parents",
    "--no-merges",
    "--merges",
    "--count",
    "--all",
    "--branches",
    "--tags",
    "--remotes",
    "--reverse",
    "--topo-order",
    "--date-order",
    "--first-parent",
    "--ancestry-path",
    "--objects",
    "--left-right",
    "--left-only",
    "--right-only",
    "--cherry-pick",
    "--cherry-mark",
    "--boundary",
    "--parents",
    "--children",
    "--timestamp",
    "--abbrev-commit",
    "--no-walk",
    "--max-count",
    "-n",
    "--skip",
    "--since",
    "--after",
    "--until",
    "--before",
    "--author",
    "--committer",
    "--grep",
    "-i",
    "-E",
    "-F",
    "-P",
    "--format",
    "--pretty",
    "--oneline",
    "--header",
    "--quiet",
    "--not",
    "--simplify-by-decoration",
];

const SHOW_REF_OPTIONS: &[&str] = &[
    "--head",
    "--heads",
    "--tags",
    "--branches",
    "-d",
    "--dereference",
    "-s",
    "--hash",
    "--abbrev",
    "--verify",
    "-q",
    "--quiet",
    "--exists",
];

const VERIFY_PACK_OPTIONS: &[&str] = &["-v", "--verbose", "-s", "--stat-only"];
const VAR_OPTIONS: &[&str] = &["-l"];
const CHECK_REF_FORMAT_OPTIONS: &[&str] = &[
    "--normalize",
    "--allow-onelevel",
    "--no-allow-onelevel",
    "--refspec-pattern",
    "--branch",
];

const GIT_HELP_LISTINGS: &[&str] = &[
    "-a",
    "--all",
    "-g",
    "--guides",
    "-c",
    "--config",
    "--verbose",
    "--no-verbose",
    "-m",
    "--man",
];
const GIT_INIT_FLAGS: &[&str] = &["-q", "--quiet", "--bare", "--shared"];
const GIT_INIT_VALUES: &[&str] = &["-b", "--initial-branch", "--template", "--object-format"];
const GIT_CLONE_FLAGS: &[&str] = &[
    "-v",
    "--verbose",
    "-q",
    "--quiet",
    "--progress",
    "--no-progress",
    "-n",
    "--no-checkout",
    "--bare",
    "--mirror",
    "-l",
    "--local",
    "--no-local",
    "--no-hardlinks",
    "-s",
    "--shared",
    "--recurse-submodules",
    "--recursive",
    "--dissociate",
    "--single-branch",
    "--no-single-branch",
    "--tags",
    "--no-tags",
    "--shallow-submodules",
    "--no-shallow-submodules",
    "--remote-submodules",
    "--no-remote-submodules",
    "--sparse",
    "--reject-shallow",
    "--no-reject-shallow",
    "-4",
    "--ipv4",
    "-6",
    "--ipv6",
    "--also-filter-submodules",
];
const GIT_CLONE_VALUES: &[&str] = &[
    "-b",
    "--branch",
    "-o",
    "--origin",
    "-j",
    "--jobs",
    "--depth",
    "--shallow-since",
    "--shallow-exclude",
    "--filter",
    "--reference",
    "--reference-if-able",
    "--server-option",
    "--template",
];
const GIT_HELP_VIEWER_KEYS: &str = "viewer|cmd|path|browser|format|htmlpath";
const GIT_STANDALONE_ENVIRONMENT: &[&str] = &[
    "GIT_CONFIG",
    "GIT_TRACE",
    "GIT_EXEC_PATH",
    "GIT_MAN_VIEWER",
    "GIT_OBJECT_DIRECTORY",
];

fn cd_option_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A-[LPe@]+\z").expect("cd_option_re"))
}

fn function_definition_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|[\s;&|(){}])(?:function\s+[^\s;&|()]+|[A-Za-z_][\w.:-]*\s*\(\s*\))")
            .expect("function_def_re")
    })
}

fn static_segment_meta_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\r\n;&|<>(){}*?\[\]#]").expect("static_seg_re"))
}

fn config_continuation_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\\r?\n").expect("cfg_cont"))
}

fn config_section_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"\A\[(?:[^"\\\]\r\n]|"(?:[^"\\\r\n]|\\.)*")+\]\s*"#).expect("cfg_sec")
    })
}

fn config_section_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A\[\s*([A-Za-z0-9-]+)").expect("cfg_sec_name"))
}

fn config_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A([A-Za-z][A-Za-z0-9-]*)\s*(?:=|[#;]|\z)").expect("cfg_key"))
}

fn signature_atom_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"%\(\*?signature(?::|\))").expect("sig_atom"))
}

fn numeric_short_opt_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A(?:-[0-9]+|-U[0-9]+)\z").expect("num_opt"))
}

fn is_executable_file(path: &str) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

fn is_searchable_dir(path: &str) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn is_symlink_path(path: &str) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

fn literal_path(base: &str, path: &str) -> String {
    posix_realpath(&posix_join(base, path))
}

fn safe_loop_body(substituted: &str) -> bool {
    if lease_free_git_command(substituted).is_none() {
        return false;
    }
    for segment in split_pipeline(substituted) {
        let Ok(words) = command_segment_words(&segment) else {
            return false;
        };
        let Some(head) = words.first().map(String::as_str) else {
            return false;
        };
        if !matches!(head, "git" | "head" | "tail" | "wc" | "cat" | "cut" | "tr") {
            return false;
        }
    }
    true
}

// ── Public data structures ──────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CwdChange {
    pub target: Option<String>,
    pub certain: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitCommandScope {
    pub start: usize,
    pub end: usize,
    pub classification: Option<String>,
    pub paths: Vec<String>,
    pub future_paths: Vec<String>,
    pub creates_checkout: bool,
    pub execution_cwds: Vec<String>,
    pub subcommand: String,
    pub presence_paths: Option<Vec<String>>,
    pub directory_steps: Vec<String>,
    pub target_unresolved: bool,
}

// ── CWD change & loop analysis ──────────────────────────────────────────

pub fn shell_cwd_change(segment_in: &str) -> Option<CwdChange> {
    let seg_owned;
    let segment = match command_segment_discardable_redirect_split(segment_in) {
        Some((body, _)) => {
            seg_owned = body;
            seg_owned.as_str()
        }
        None => segment_in,
    };
    let mut words: Vec<(String, bool)> = match (
        shell_words(segment, true, true),
        command_segment_word_shapes(segment),
    ) {
        (Ok(toks), Ok(shapes)) => toks
            .into_iter()
            .zip(shapes)
            .map(|(t, s)| (t.text, s.computed))
            .collect(),
        _ => segment
            .split_whitespace()
            .map(|w| (w.to_owned(), true))
            .collect(),
    };
    while words
        .first()
        .is_some_and(|(w, _)| env_assignment_guard_re().is_match(w))
    {
        words.remove(0);
    }
    let mut certain = true;
    if words.first().is_some_and(|(w, c)| w == "command" && !*c) {
        words.remove(0);
        if words.first().is_some_and(|(w, c)| w == "-p" && !*c) {
            words.remove(0);
        }
    } else if words.first().is_some_and(|(w, c)| w == "builtin" && !*c) {
        words.remove(0);
        certain = false;
    }
    if words
        .first()
        .is_none_or(|(w, _)| !matches!(w.as_str(), "cd" | "pushd" | "popd"))
    {
        return None;
    }
    let unresolved = CwdChange {
        target: None,
        certain: false,
    };
    let (program, prog_computed) = words.remove(0);
    if prog_computed
        || program == "popd"
        || words
            .iter()
            .any(|(t, _)| t.starts_with('<') || t.starts_with('>'))
    {
        return Some(unresolved);
    }
    if program == "pushd" {
        certain = false;
    } else {
        while words
            .first()
            .is_some_and(|(w, c)| !*c && cd_option_re().is_match(w))
        {
            let opt = words.remove(0).0;
            certain = certain && opt[1..].chars().all(|ch| matches!(ch, 'L' | 'P'));
        }
        if words.first().is_some_and(|(w, c)| w == "--" && !*c) {
            words.remove(0);
        }
    }
    if words.len() != 1 {
        return Some(unresolved);
    }
    let (target, computed) = words.remove(0);
    if computed
        || target.is_empty()
        || target.starts_with('-')
        || target.starts_with('+')
        || target.starts_with('~')
    {
        return Some(unresolved);
    }
    Some(CwdChange {
        target: Some(target),
        certain,
    })
}

pub fn leading_cd_directory(command: &str, base: &str) -> String {
    let mut cwd = base.to_owned();
    let spans = split_pipeline_spans(command, false);
    for (index, &(start, end)) in spans.iter().enumerate() {
        let peeled = peeled_command(command[start..end].trim());
        let Some(change) = shell_cwd_change(&peeled) else {
            break;
        };
        let Some(target) = change.target else {
            break;
        };
        if index + 1 < spans.len() {
            let (op, closes, opens) = pipeline_span_separator(&command[end..spans[index + 1].0]);
            if !matches!(op.as_str(), "&&" | ";") || closes || opens {
                break;
            }
        }
        cwd = posix_normpath(&posix_join(&cwd, &target));
    }
    cwd
}

pub fn cwd_change_targets(
    cwds: &BTreeSet<String>,
    change: &CwdChange,
    cdpath: &str,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Some(ref target) = change.target else {
        out.insert(UNRESOLVED_CWD.to_owned());
        return out;
    };
    if !cdpath.is_empty()
        && !(target.starts_with('/') || target.starts_with("./") || target.starts_with("../"))
    {
        out.insert(UNRESOLVED_CWD.to_owned());
        return out;
    }
    for cwd in cwds {
        if cwd == UNRESOLVED_CWD && !target.starts_with('/') {
            out.insert(UNRESOLVED_CWD.to_owned());
        } else {
            out.insert(posix_realpath(&posix_join(cwd, target)));
        }
    }
    out
}

fn literal_loop_frame(segment: &str) -> Option<(String, Vec<String>)> {
    let trimmed = segment.trim().trim_start_matches('(').trim();
    let caps = loop_head_re().captures(trimmed)?;
    let var = caps.get(1)?.as_str();
    if !ordinary_loop_variable(var) {
        return None;
    }
    let raw_vals = caps.get(2).map_or("", |m| m.as_str());
    let values = literal_loop_values(raw_vals)?;
    if values.is_empty() {
        None
    } else {
        Some((var.to_owned(), values))
    }
}

pub fn literal_loop_body_openers(
    source: &str,
    spans: &[(usize, usize)],
) -> BTreeMap<usize, ((String, Vec<String>), String)> {
    let mut openers = BTreeMap::new();
    let mut pending: Option<(String, Vec<String>)> = None;
    let mut after_do = false;
    for (index, &(start, end)) in spans.iter().enumerate() {
        let segment = source[start..end].trim();
        let frame = pending.take();
        let opened = after_do;
        after_do = false;
        if let Some(f) = frame {
            if opened {
                openers.insert(index, (f, segment.to_owned()));
            } else if segment == "do" {
                pending = Some(f);
                after_do = true;
            } else if let Some(rest) = segment.strip_prefix("do") {
                if rest.chars().next().is_some_and(char::is_whitespace) {
                    openers.insert(index, (f, rest.trim().to_owned()));
                }
            }
        }
        if let Some(header) = literal_loop_frame(segment) {
            pending = Some(header);
        }
    }
    openers
}

pub fn loop_body_cd_targets(
    opener: Option<&((String, Vec<String>), String)>,
) -> Option<BTreeSet<String>> {
    let ((variable, values), command) = opener?;
    let mut targets = BTreeSet::new();
    for value in values {
        let resolved = substitute_loop_reference(command, variable, value, &safe_loop_body)?;
        let change = shell_cwd_change(&resolved)?;
        let target = change.target?;
        if !target.starts_with('/') {
            return None;
        }
        targets.insert(posix_realpath(&target));
    }
    Some(targets)
}

pub fn repeated_cwd_changes(
    source: &str,
    spans: &[(usize, usize)],
) -> BTreeMap<usize, BTreeSet<String>> {
    let region_start = if function_definition_re().is_match(&mask_quoted_literals(source)) {
        Some(0usize)
    } else {
        None
    };
    let mut added: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
    let mut depth = 0usize;
    let mut loop_start: Option<usize> = None;
    let openers = literal_loop_body_openers(source, spans);
    for (index, &(start, end)) in spans.iter().enumerate() {
        let segment = source[start..end].trim();
        let head = segment.split_whitespace().next().unwrap_or("");
        if LOOP_HEADS.contains(&head) {
            if depth == 0 {
                loop_start = Some(index);
            }
            depth += 1;
        }
        let region = region_start.or(if depth > 0 { loop_start } else { None });
        if let Some(reg) = region {
            if let Some(change) = shell_cwd_change(&peeled_command(segment)) {
                if let Some(bound) = loop_body_cd_targets(openers.get(&index)) {
                    added.entry(reg).or_default().extend(bound);
                } else {
                    let entry = match change.target {
                        Some(ref t) if t.starts_with('/') => posix_realpath(t),
                        _ => UNRESOLVED_CWD.to_owned(),
                    };
                    added.entry(reg).or_default().insert(entry);
                }
            }
        }
        if head == "done" && depth > 0 {
            depth -= 1;
        }
    }
    added
}

pub fn leading_cd_enters(command: &str, start_byte: usize, path: &str, targets: &[String]) -> bool {
    if !command[..start_byte.min(command.len())].trim().is_empty()
        || path.split('/').any(|p| p == "..")
    {
        return false;
    }
    targets.iter().all(|t| is_searchable_dir(t))
}

// ── Git config, helper, metadata & standalone effects ───────────────────

fn computed_word(shapes: &[WordShape], position: usize) -> bool {
    position >= shapes.len() || shapes[position].computed
}

fn static_segment(source: &str) -> bool {
    !(shell_source_has_expansion(source, true)
        || static_segment_meta_re().is_match(&mask_quoted_literals(source)))
}

fn expansion_may_select_target(source: &str) -> bool {
    if !shell_source_has_expansion(source, true) || git_read_expansion_inert(source) {
        return false;
    }
    if shell_source_has_expansion(source, false) {
        return true;
    }
    let Ok(tokens) = shell_words(source, true, true) else {
        return true;
    };
    let sep = tokens.iter().find(|t| &source[t.start..t.end] == "--");
    match sep {
        None => true,
        Some(t) => shell_source_has_expansion(&source[..t.end], true),
    }
}

struct GitTargetInfo {
    paths: BTreeSet<String>,
    destination: Option<String>,
    ambiguous: bool,
    execution_cwd: String,
    subcommand: String,
    subcommand_index: usize,
    directory_steps: Vec<String>,
}

fn git_targets(
    words: &[String],
    cwd_in: &str,
    environment: &HashMap<String, String>,
) -> ProjectResult<GitTargetInfo> {
    let mut index = 1usize;
    let mut cwd = cwd_in.to_owned();
    let mut work_tree = environment.get("GIT_WORK_TREE").cloned();
    let mut metadata: HashMap<String, String> = HashMap::new();
    for key in ["GIT_DIR", "GIT_INDEX_FILE"] {
        if let Some(v) = environment.get(key) {
            if !v.is_empty() {
                metadata.insert(key.to_owned(), v.clone());
            }
        }
    }
    let mut ambiguous = false;
    let mut directory_steps = Vec::new();
    while index < words.len() {
        let option = words[index].as_str();
        if GIT_GUARD_GLOBAL_VALUE_OPTS.contains(&option) {
            if index + 1 == words.len() {
                return Err(ProjectError::value("Incomplete Git global option"));
            }
            let value = &words[index + 1];
            match option {
                "-C" => {
                    directory_steps.push(value.clone());
                    cwd = literal_path(&cwd, value);
                }
                "--work-tree" => work_tree = Some(value.clone()),
                "--git-dir" => {
                    metadata.insert("GIT_DIR".into(), value.clone());
                }
                "--exec-path" | "--namespace" | "--config-env" => ambiguous = true,
                _ => {}
            }
            index += 2;
        } else if let Some(rest) = option.strip_prefix("-C") {
            if !rest.is_empty() {
                directory_steps.push(rest.to_owned());
                cwd = literal_path(&cwd, rest);
                index += 1;
            } else {
                break;
            }
        } else if option.starts_with("-c") && option.len() > 2 {
            index += 1;
        } else if GIT_GUARD_GLOBAL_BARE_FLAGS.contains(&option) {
            if matches!(option, "--paginate" | "-p") {
                ambiguous = true;
            }
            index += 1;
        } else if let Some(val) = option.strip_prefix("--work-tree=") {
            work_tree = Some(val.to_owned());
            index += 1;
        } else if let Some(val) = option.strip_prefix("--git-dir=") {
            metadata.insert("GIT_DIR".into(), val.to_owned());
            index += 1;
        } else if option.starts_with("--") && option.contains('=') {
            ambiguous = true;
            index += 1;
        } else {
            break;
        }
    }
    let wt_str = work_tree
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(".");
    let mut paths = BTreeSet::new();
    paths.insert(literal_path(&cwd, wt_str));
    for v in metadata.values() {
        paths.insert(literal_path(&cwd, v));
    }
    if let Some(common_dir) = environment.get("GIT_COMMON_DIR").filter(|s| !s.is_empty()) {
        paths.insert(literal_path(&cwd, common_dir));
        ambiguous = true;
    }
    let has_wt = work_tree.as_deref().is_some_and(|s| !s.is_empty());
    let mut destination = if words.get(index).map(String::as_str) == Some("worktree") {
        git_worktree_add_destination(&words[index + 1..])
    } else {
        None
    };
    if has_wt || !metadata.is_empty() || ambiguous {
        destination = None;
    }
    if has_wt || !metadata.is_empty() {
        ambiguous = true;
    }
    let resolved_dest = destination.map(|d| literal_path(&cwd, &d));
    let subcommand = words.get(index).cloned().unwrap_or_default();
    Ok(GitTargetInfo {
        paths,
        destination: resolved_dest,
        ambiguous,
        execution_cwd: cwd,
        subcommand,
        subcommand_index: index,
        directory_steps,
    })
}

fn git_configs(words: &[String], position: usize) -> HashSet<String> {
    let mut configs = HashSet::new();
    let mut index = 1usize;
    while index < position {
        let value = words[index].as_str();
        if value == "-c" && index + 1 < position {
            configs.insert(words[index + 1].clone());
            index += 2;
        } else if value.starts_with("-c") && value.len() > 2 {
            configs.insert(value[2..].to_owned());
            index += 1;
        } else if GIT_GUARD_GLOBAL_VALUE_OPTS.contains(&value) {
            index += 2;
        } else {
            index += 1;
        }
    }
    configs
}

fn git_inline_include(configs: &HashSet<String>) -> bool {
    configs.iter().any(|v| {
        let lower = v.to_lowercase();
        lower.starts_with("include.path=") || lower.starts_with("includeif.")
    })
}

fn git_config_has_helpers(filename: &str, helper_keys: &str, helper_sections: &[&str]) -> bool {
    let text = match fs::read(filename) {
        Ok(bytes) => {
            if bytes.len() > 65536 {
                return true;
            }
            match String::from_utf8(bytes) {
                Ok(s) => s,
                Err(_) => return true,
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    if text.chars().count() > 65536 || config_continuation_re().is_match(&text) {
        return true;
    }
    let keys: HashSet<&str> = helper_keys.split('|').collect();
    for raw_line in text.lines() {
        let mut line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            let Some(sec_m) = config_section_re().find(line) else {
                return true;
            };
            if let Some(caps) = config_section_name_re().captures(line) {
                let name = caps.get(1).expect("name").as_str().to_lowercase();
                if helper_sections.contains(&name.as_str()) {
                    return true;
                }
            }
            line = &line[sec_m.end()..];
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
        }
        let Some(key_caps) = config_key_re().captures(line) else {
            return true;
        };
        let key_name = key_caps.get(1).expect("k").as_str().to_lowercase();
        if keys.contains(key_name.as_str()) {
            return true;
        }
    }
    false
}

fn git_config_injected(environment: &HashMap<String, String>) -> bool {
    let injected: HashSet<&str> = [
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG",
        "GIT_CONFIG_SYSTEM",
        "GIT_CONFIG_GLOBAL",
    ]
    .into_iter()
    .filter(|&k| environment.get(k).is_some_and(|v| !v.is_empty()))
    .collect();
    if injected.is_empty() {
        return false;
    }
    !(injected.len() == 1
        && injected.contains("GIT_CONFIG_PARAMETERS")
        && environment.get("GIT_CONFIG_PARAMETERS").map(|s| s.trim())
            == Some(AUTOMATIC_GIT_MAINTENANCE_OFF))
}

fn git_executable_helpers(
    paths: &BTreeSet<String>,
    configs: &HashSet<String>,
    environment: &HashMap<String, String>,
    subcommand: &str,
    read: bool,
) -> ProjectResult<bool> {
    if git_inline_include(configs) || git_config_injected(environment) {
        return Ok(true);
    }
    if read
        && environment.iter().any(|(k, v)| {
            !v.is_empty()
                && (k.starts_with("GIT_TRACE")
                    || matches!(
                        k.as_str(),
                        "GIT_PAGER" | "PAGER" | "GIT_EXTERNAL_DIFF" | "GIT_EXEC_PATH"
                    ))
        })
    {
        return Ok(true);
    }
    if configs.iter().any(|v| {
        let lower = v.to_lowercase();
        (lower.starts_with("filter.")
            || lower.starts_with("gpg.")
            || lower.starts_with("core.fsmonitor=")
            || lower.starts_with("core.pager=")
            || lower.starts_with("core.hookspath="))
            && !matches!(
                v.as_str(),
                "core.fsmonitor=false" | "core.hooksPath=/dev/null"
            )
    }) {
        return Ok(true);
    }
    let hooks_disabled = configs.contains("core.hooksPath=/dev/null");
    let mut configuration: BTreeSet<String> = BTreeSet::from(["/etc/gitconfig".to_owned()]);
    let home = environment
        .get("HOME")
        .filter(|s| !s.is_empty())
        .map(String::as_str);
    if let Some(h) = home {
        configuration.insert(posix_join(h, ".gitconfig"));
        let xdg = environment
            .get("XDG_CONFIG_HOME")
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| posix_join(h, ".config"));
        configuration.insert(posix_join(&posix_join(&xdg, "git"), "config"));
    }
    let mut worktree_configuration: BTreeSet<String> = BTreeSet::new();
    for path in paths {
        if let Some((_root, common, git_dir)) =
            checkout_binding(path, home).map_err(ProjectError::workspace_busy)?
        {
            configuration.insert(posix_join(&common, "config"));
            worktree_configuration.insert(posix_join(&git_dir, "config.worktree"));
            if !hooks_disabled {
                let hooks_dir = posix_join(&common, "hooks");
                if HOOK_NAMES
                    .iter()
                    .any(|hname| is_executable_file(&posix_join(&hooks_dir, hname)))
                {
                    return Ok(true);
                }
            }
        }
    }
    let mut helper_keys =
        "hookspath|fsmonitor|gpgsign|program|command|clean|smudge|process|path".to_owned();
    if subcommand == "pull" {
        helper_keys.push_str("|helper");
    }
    let sections: &[&str] = if read {
        helper_keys.push_str("|pager|textconv|external|showsignature");
        &["pager"]
    } else {
        &[]
    };
    let wt_keys = format!("{helper_keys}|worktree|bare");
    Ok(configuration
        .iter()
        .any(|f| git_config_has_helpers(f, &helper_keys, sections))
        || worktree_configuration
            .iter()
            .any(|f| git_config_has_helpers(f, &wt_keys, sections)))
}

fn git_tree_claims(
    paths: &BTreeSet<String>,
    home: Option<&str>,
) -> ProjectResult<BTreeSet<(String, String)>> {
    let mut claims = BTreeSet::new();
    for path in paths {
        let binding = checkout_identity(path, home).map_err(ProjectError::workspace_busy)?;
        let root = binding
            .as_ref()
            .map(|(r, _)| r.clone())
            .unwrap_or_else(|| path.clone());
        let administrative = binding.as_ref().is_some_and(|(_, common)| {
            let prefix = format!("{}/", common.trim_end_matches('/'));
            path == common || path.starts_with(&prefix)
        });
        let target = if binding.is_some() && Path::new(path).is_dir() && !administrative {
            root.clone()
        } else {
            path.clone()
        };
        claims.insert(("tree".into(), target));
        if binding.is_some() {
            claims.insert(("metadata".into(), root));
        }
    }
    Ok(claims)
}

pub fn git_metadata_mutation_mode(subcommand: &str, args: &[String]) -> Option<&'static str> {
    if subcommand == "reset"
        && matches!(args.len(), 1 | 2)
        && args[0] == "--soft"
        && args[1..].iter().all(|v| !v.starts_with('-'))
    {
        return Some("soft_reset");
    }
    if subcommand != "restore" {
        return None;
    }
    let mut staged = false;
    let mut index = 0usize;
    while index < args.len() {
        let value = args[index].as_str();
        index += 1;
        if value == "--" {
            return if staged && index < args.len() {
                Some("staged_restore")
            } else {
                None
            };
        }
        if matches!(value, "--staged" | "-S") {
            staged = true;
        } else if matches!(value, "-q" | "--quiet" | "--no-progress") {
            continue;
        } else if matches!(value, "--source" | "-s") {
            if index >= args.len() || args[index].is_empty() || args[index].starts_with('-') {
                return None;
            }
            index += 1;
        } else if value.starts_with("--source=") || (value.starts_with("-s") && value.len() > 2) {
            let source = if let Some(v) = value.strip_prefix("--source=") {
                v
            } else {
                &value[2..]
            };
            if source.is_empty() || source.starts_with('-') {
                return None;
            }
        } else {
            return None;
        }
    }
    None
}

fn worktree_lifecycle_paths(lifecycle: &GitWorktreeLifecycle, cwd: &str) -> Vec<String> {
    let source = literal_path(cwd, &lifecycle.paths[0]);
    if lifecycle.operation == "remove" {
        return vec![source];
    }
    let mut dest = literal_path(cwd, &lifecycle.paths[1]);
    if Path::new(&dest).is_dir() {
        dest = literal_path(&dest, posix_basename(&source));
    }
    vec![source, dest]
}

fn git_plumbing_read(subcommand: &str, args: &[String], configs: &HashSet<String>) -> bool {
    let options: &[&str] = match subcommand {
        "rev-list" => REV_LIST_OPTIONS,
        "show-ref" => SHOW_REF_OPTIONS,
        "diff-tree" | "diff-index" | "diff-files" => GIT_DIFF_PLUMBING_OPTIONS,
        "verify-pack" => VERIFY_PACK_OPTIONS,
        "var" => VAR_OPTIONS,
        "check-ref-format" => CHECK_REF_FORMAT_OPTIONS,
        _ => return false,
    };
    if !configs
        .iter()
        .all(|c| HARMLESS_GIT_CONFIG.contains(&c.as_str()))
    {
        return false;
    }
    for value in args {
        if value == "--" {
            break;
        }
        if value.contains("%G") || signature_atom_re().is_match(value) {
            return false;
        }
        if value.starts_with('-') {
            let opt_name = value.split_once('=').map_or(value.as_str(), |(o, _)| o);
            if !options.contains(&opt_name) && !numeric_short_opt_re().is_match(value) {
                return false;
            }
        }
    }
    true
}

fn git_lease_effects(
    words: &[String],
    cwd: &str,
    subcommand: &str,
    position: usize,
    paths: &BTreeSet<String>,
    ambiguous: bool,
    environment: &HashMap<String, String>,
) -> ProjectResult<BTreeSet<(String, String)>> {
    let args = &words[position + 1..];
    let configs = git_configs(words, position);
    let unresolved_include = git_inline_include(&configs);
    let home = environment
        .get("HOME")
        .filter(|s| !s.is_empty())
        .map(String::as_str);

    if subcommand == "worktree"
        && matches!(args.first().map(String::as_str), Some("remove" | "move"))
    {
        let Some(lifecycle) = git_worktree_lifecycle(args) else {
            return Err(ProjectError::value(
                "Unresolved Git worktree lifecycle operands",
            ));
        };
        let targets = worktree_lifecycle_paths(&lifecycle, cwd);
        let source = &targets[0];
        if !lifecycle.paths[0].starts_with('/') {
            let owner = checkout_identity(source, home).map_err(ProjectError::workspace_busy)?;
            let invocation = checkout_identity(cwd, home).map_err(ProjectError::workspace_busy)?;
            let valid = !ambiguous
                && owner
                    .as_ref()
                    .zip(invocation.as_ref())
                    .is_some_and(|((oroot, ocom), (_, icom))| oroot == source && ocom == icom);
            if !valid {
                return Err(ProjectError::value(
                    "Unresolved Git worktree lifecycle source; use an explicit absolute path",
                ));
            }
        }
        let mut helper_paths = paths.clone();
        helper_paths.insert(source.clone());
        let helper_effect = ambiguous
            || git_executable_helpers(&helper_paths, &configs, environment, subcommand, false)?;
        let mut claims = if helper_effect {
            git_tree_claims(paths, home)?
        } else {
            paths
                .iter()
                .map(|p| ("metadata".to_owned(), p.clone()))
                .collect()
        };
        for target in targets {
            claims.insert(("tree".into(), target));
        }
        return Ok(claims);
    }

    if ambiguous || unresolved_include {
        return git_tree_claims(paths, home);
    }

    if lease_free_git_segment(&shlex_join(words)).is_some()
        && !git_executable_helpers(paths, &configs, environment, subcommand, true)?
    {
        return Ok(BTreeSet::new());
    }
    if git_plumbing_read(subcommand, args, &configs)
        && !git_executable_helpers(paths, &configs, environment, subcommand, true)?
    {
        return Ok(BTreeSet::new());
    }
    if git_metadata_mutation_mode(subcommand, args).is_some()
        && !git_executable_helpers(paths, &configs, environment, subcommand, false)?
    {
        return Ok(paths
            .iter()
            .map(|p| ("metadata".to_owned(), p.clone()))
            .collect());
    }

    let mut metadata_only = matches!(
        subcommand,
        "branch"
            | "tag"
            | "update-ref"
            | "symbolic-ref"
            | "pack-refs"
            | "write-tree"
            | "add"
            | "update-index"
    );
    if subcommand == "tag" && configs.contains("core.hooksPath=/dev/null") {
        metadata_only = configs.contains("tag.gpgSign=false");
    }
    if configs.iter().any(|v| {
        let lower = v.to_lowercase();
        (lower.starts_with("core.hookspath=")
            || lower.starts_with("tag.gpgsign=")
            || lower.starts_with("gpg.program="))
            && v != "core.hooksPath=/dev/null"
    }) {
        metadata_only = false;
    }
    if subcommand == "tag"
        && args.iter().any(|v| {
            matches!(v.as_str(), "-s" | "-u" | "--sign" | "--local-user")
                || v.starts_with("--local-user=")
                || v.starts_with("-u")
        })
    {
        metadata_only = false;
    }
    if metadata_only && !configs.contains("core.hooksPath=/dev/null") {
        for path in paths {
            if let Some((_, common)) =
                checkout_identity(path, home).map_err(ProjectError::workspace_busy)?
            {
                let hook = posix_join(&posix_join(&common, "hooks"), "reference-transaction");
                if is_executable_file(&hook) {
                    metadata_only = false;
                }
                let config = posix_join(&common, "config");
                if git_config_has_helpers(&config, "hookspath|gpgsign|include|path", &[]) {
                    metadata_only = false;
                }
                if let Some((_, _, git_dir)) =
                    checkout_binding(path, home).map_err(ProjectError::workspace_busy)?
                {
                    let wt_cfg = posix_join(&git_dir, "config.worktree");
                    if git_config_has_helpers(&wt_cfg, "hookspath|gpgsign|include|path", &[]) {
                        metadata_only = false;
                        break;
                    }
                }
            }
        }
    }
    if subcommand == "commit" {
        let helpers_disabled = configs.contains("core.hooksPath=/dev/null")
            && configs.contains("commit.gpgSign=false")
            && configs.contains("core.fsmonitor=false");
        let no_helpers = helpers_disabled
            || !git_executable_helpers(paths, &configs, environment, subcommand, false)?;
        let safe_args = !args.iter().any(|a| a == "--")
            && !args.iter().any(|v| {
                matches!(
                    v.as_str(),
                    "-S" | "--gpg-sign"
                        | "-a"
                        | "--all"
                        | "-i"
                        | "--include"
                        | "-o"
                        | "--only"
                        | "-p"
                        | "--patch"
                        | "--interactive"
                ) || v.starts_with("-S")
                    || v.starts_with("--gpg-sign=")
            });
        metadata_only = no_helpers && safe_args;
    }
    if subcommand == "commit" && metadata_only {
        let mut idx = 0usize;
        while idx < args.len() {
            let value = args[idx].as_str();
            if matches!(
                value,
                "-m" | "--message" | "-F" | "--file" | "--author" | "--date"
            ) && idx + 1 < args.len()
            {
                idx += 2;
            } else if matches!(
                value,
                "--amend"
                    | "--no-edit"
                    | "--allow-empty"
                    | "--allow-empty-message"
                    | "--no-verify"
                    | "-q"
                    | "--quiet"
                    | "--no-gpg-sign"
            ) || value.starts_with("--message=")
                || value.starts_with("--file=")
                || value.starts_with("--author=")
                || value.starts_with("--date=")
            {
                idx += 1;
            } else {
                metadata_only = false;
                break;
            }
        }
        if configs.iter().any(|v| {
            let lower = v.to_lowercase();
            (lower.starts_with("core.hookspath=") && v != "core.hooksPath=/dev/null")
                || (lower.starts_with("core.fsmonitor=") && v != "core.fsmonitor=false")
                || (lower.starts_with("commit.gpgsign=") && v != "commit.gpgSign=false")
        }) {
            metadata_only = false;
        }
    }
    if metadata_only && !configs.contains("core.hooksPath=/dev/null") {
        if git_config_injected(environment) {
            metadata_only = false;
        }
        let mut config_paths = vec!["/etc/gitconfig".to_owned()];
        if let Some(h) = home {
            config_paths.push(posix_join(h, ".gitconfig"));
            let xdg = environment
                .get("XDG_CONFIG_HOME")
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| posix_join(h, ".config"));
            config_paths.push(posix_join(&posix_join(&xdg, "git"), "config"));
        }
        for cfg in &config_paths {
            if git_config_has_helpers(cfg, "hookspath|gpgsign|path", &[]) {
                metadata_only = false;
            }
        }
    }
    if metadata_only
        && matches!(subcommand, "add" | "update-index" | "write-tree")
        && git_executable_helpers(paths, &configs, environment, subcommand, false)?
    {
        metadata_only = false;
    }
    if metadata_only {
        return Ok(paths
            .iter()
            .map(|p| ("metadata".to_owned(), p.clone()))
            .collect());
    }
    let known_checkout = matches!(
        subcommand,
        "add"
            | "commit"
            | "checkout"
            | "switch"
            | "reset"
            | "restore"
            | "merge"
            | "rebase"
            | "cherry-pick"
            | "revert"
            | "am"
            | "apply"
            | "read-tree"
            | "checkout-index"
            | "clean"
            | "stash"
            | "pull"
            | "bisect"
            | "branch"
            | "tag"
            | "update-ref"
            | "symbolic-ref"
            | "pack-refs"
            | "write-tree"
    );
    if known_checkout && !git_executable_helpers(paths, &configs, environment, subcommand, false)? {
        Ok(paths
            .iter()
            .map(|p| ("root".to_owned(), p.clone()))
            .collect())
    } else {
        git_tree_claims(paths, home)
    }
}

fn git_operands(
    args: &[String],
    flags: &[&str],
    values: &[&str],
    optional_values: &[&str],
    attached: &[&str],
) -> Option<(Vec<String>, HashSet<String>)> {
    let mut operands = Vec::new();
    let mut seen = HashSet::new();
    let mut index = 0usize;
    while index < args.len() {
        let token = args[index].as_str();
        index += 1;
        if token == "--" {
            operands.extend(args[index..].iter().cloned());
            return Some((operands, seen));
        }
        if flags.contains(&token) {
            seen.insert(token.to_owned());
        } else if values.contains(&token) {
            if index >= args.len() {
                return None;
            }
            index += 1;
        } else if token.starts_with("--") && token.contains('=') {
            let opt = token.split_once('=').map_or(token, |(o, _)| o);
            if values.contains(&opt) || optional_values.contains(&opt) {
                continue;
            }
            return None;
        } else if attached
            .iter()
            .any(|s| token.starts_with(s) && token.len() > s.len())
        {
            continue;
        } else if token.starts_with('-') {
            return None;
        } else {
            operands.push(token.to_owned());
        }
    }
    Some((operands, seen))
}

fn git_help_viewer_configured(
    cwd: &str,
    environment: &HashMap<String, String>,
) -> ProjectResult<bool> {
    let mut sources = BTreeSet::from(["/etc/gitconfig".to_owned()]);
    let home = environment
        .get("HOME")
        .filter(|s| !s.is_empty())
        .map(String::as_str);
    if let Some(h) = home {
        sources.insert(posix_join(h, ".gitconfig"));
        let xdg = environment
            .get("XDG_CONFIG_HOME")
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| posix_join(h, ".config"));
        sources.insert(posix_join(&posix_join(&xdg, "git"), "config"));
    }
    if let Some((_, common, git_dir)) =
        checkout_binding(cwd, home).map_err(ProjectError::workspace_busy)?
    {
        sources.insert(posix_join(&common, "config"));
        sources.insert(posix_join(&git_dir, "config.worktree"));
    }
    Ok(sources
        .iter()
        .any(|s| git_config_has_helpers(s, GIT_HELP_VIEWER_KEYS, &[])))
}

fn administrative_owner(path: &str, home: Option<&str>) -> ProjectResult<Option<String>> {
    let Some((root, common)) =
        checkout_identity(path, home).map_err(ProjectError::workspace_busy)?
    else {
        return Ok(None);
    };
    let prefix = format!("{}/", common.trim_end_matches('/'));
    if path == common || path.starts_with(&prefix) {
        Ok(Some(root))
    } else {
        Ok(None)
    }
}

fn git_standalone_effects(
    words: &[String],
    cwd: &str,
    subcommand: &str,
    position: usize,
    environment: &HashMap<String, String>,
) -> ProjectResult<Option<BTreeSet<(String, String)>>> {
    if !matches!(subcommand, "help" | "init" | "clone") || !git_configs(words, position).is_empty()
    {
        return Ok(None);
    }
    if environment
        .iter()
        .any(|(k, v)| !v.is_empty() && GIT_STANDALONE_ENVIRONMENT.iter().any(|p| k.starts_with(p)))
    {
        return Ok(None);
    }
    let home = environment
        .get("HOME")
        .filter(|s| !s.is_empty())
        .map(String::as_str);
    let args = &words[position + 1..];
    if subcommand == "help" {
        let Some((operands, _)) = git_operands(args, GIT_HELP_LISTINGS, &[], &[], &[]) else {
            return Ok(None);
        };
        if operands.len() > 1 {
            return Ok(None);
        }
        if !operands.is_empty() && git_help_viewer_configured(cwd, environment)? {
            return Ok(None);
        }
        return Ok(Some(BTreeSet::new()));
    }
    if subcommand == "init" {
        let Some((operands, seen)) = git_operands(
            args,
            GIT_INIT_FLAGS,
            GIT_INIT_VALUES,
            &["--shared"],
            &["-b"],
        ) else {
            return Ok(None);
        };
        if operands.len() > 1 {
            return Ok(None);
        }
        let target = literal_path(cwd, operands.first().map_or(".", String::as_str));
        let bare = seen.contains("--bare");
        let administration = if bare {
            target
        } else {
            posix_join(&target, ".git")
        };
        if is_symlink_path(&administration)
            || (lexists(&administration) && !Path::new(&administration).is_dir())
        {
            return Ok(None);
        }
        let mut out = BTreeSet::from([("tree".into(), administration.clone())]);
        if let Some(owner) = administrative_owner(&administration, home)? {
            out.insert(("metadata".into(), owner));
        }
        return Ok(Some(out));
    }
    // clone
    let Some((operands, _)) = git_operands(
        args,
        GIT_CLONE_FLAGS,
        GIT_CLONE_VALUES,
        &["--recurse-submodules", "--recursive"],
        &["-b", "-o", "-j"],
    ) else {
        return Ok(None);
    };
    if !(1..=2).contains(&operands.len()) {
        return Ok(None);
    }
    let destination = if operands.len() == 2 {
        literal_path(cwd, &operands[1])
    } else {
        posix_realpath(cwd)
    };
    let mut out = BTreeSet::from([("tree".into(), destination.clone())]);
    if let Some(owner) = administrative_owner(&destination, home)? {
        out.insert(("metadata".into(), owner));
    }
    Ok(Some(out))
}

// ── Main entry point: git_command_scopes ────────────────────────────────

pub fn git_command_scopes(
    raw_command: &str,
    base: &str,
    environment: &HashMap<String, String>,
    strict: bool,
    certain_leading_cd: bool,
) -> ProjectResult<Vec<GitCommandScope>> {
    let mut scopes = Vec::new();
    let mut cwds: BTreeSet<String> = BTreeSet::from([posix_realpath(base)]);
    let mut fallback_cwds: BTreeSet<String> = BTreeSet::new();
    let mut future_checkouts: BTreeSet<String> = BTreeSet::new();
    let mut bound_environment = environment.clone();
    let home = environment
        .get("HOME")
        .filter(|s| !s.is_empty())
        .map(String::as_str);

    let command = literal_heredoc_body_view(raw_command);
    let spans = split_pipeline_spans(&command, false);
    let repeated = repeated_cwd_changes(&command, &spans);
    let mut reachable: BTreeSet<String> = BTreeSet::new();
    let openers = literal_loop_body_openers(&command, &spans);

    let substitutions: Vec<(usize, usize)> = command_substitution_bodies(&command, false)
        .unwrap_or_default()
        .into_iter()
        .filter(|(opening, _, _)| command[*opening..].starts_with("$("))
        .map(|(opening, closing, _)| (opening, closing))
        .collect();
    let mut substitution: Option<(usize, BTreeSet<String>, BTreeSet<String>)> = None;

    for (index, &(start, end)) in spans.iter().enumerate() {
        let raw_seg = command[start..end].trim();
        let seg_owned;
        let seg_no_redir = match command_segment_discardable_redirect_split(raw_seg) {
            Some((body, _)) => {
                seg_owned = body;
                seg_owned.as_str()
            }
            None => raw_seg,
        };
        let (mut prev_sep, prev_closes, opens) = if index > 0 {
            pipeline_span_separator(&command[spans[index - 1].1..start])
        } else {
            (String::new(), false, false)
        };
        if opens {
            prev_sep.clear();
        }
        let next_sep = if index + 1 < spans.len() {
            pipeline_span_separator(&command[end..spans[index + 1].0]).0
        } else {
            String::new()
        };
        if prev_sep != "&&" || prev_closes {
            future_checkouts.clear();
        }
        let mut resumed = false;
        if let Some((body_end, _, _)) = &substitution {
            if start >= *body_end {
                let (be, parent_cwds, parent_fb) = substitution.take().expect("sub");
                cwds = parent_cwds;
                fallback_cwds = parent_fb;
                resumed = !command[be..start].contains(')');
            }
        }
        if substitution.is_none() {
            if let Some(&(_, body_end)) = substitutions
                .iter()
                .find(|&&(opening, closing)| opening < start && start < closing)
            {
                substitution = Some((body_end, cwds.clone(), fallback_cwds.clone()));
            }
        }
        if (prev_closes && !resumed) || matches!(prev_sep.as_str(), ";" | "||") {
            cwds.extend(fallback_cwds.iter().cloned());
        }
        if let Some(rep) = repeated.get(&index) {
            reachable.extend(rep.iter().cloned());
        }
        cwds.extend(reachable.iter().cloned());
        if strict && cwds.contains(UNRESOLVED_CWD) {
            return Err(ProjectError::value("Cwd requires unresolved shell control"));
        }
        let source = peeled_command(seg_no_redir);
        if source.is_empty() {
            continue;
        }
        let (bare_words, shapes) = match (
            command_segment_words(&source),
            command_segment_word_shapes(&source),
        ) {
            (Ok(bw), Ok(sh)) => (bw, sh),
            _ => {
                if strict {
                    return Err(ProjectError::value("Unterminated shell argument"));
                }
                (Vec::new(), Vec::new())
            }
        };
        let mut words = bare_words.clone();
        let mut segment_environment = bound_environment.clone();
        while words
            .first()
            .is_some_and(|w| env_assignment_guard_re().is_match(w))
        {
            let tok = words.remove(0);
            if let Some((k, v)) = tok.split_once('=') {
                segment_environment.insert(k.to_owned(), v.to_owned());
            }
        }
        let mut chdirs: Vec<(String, bool)> = Vec::new();
        for _ in 0..MAX_WRAPPER_DEPTH {
            words = unwrap_process_wrappers(&words);
            if words.first().map(String::as_str) != Some("env") {
                break;
            }
            words.remove(0);
            let mut chdir: Option<(String, bool)> = None;
            while !words.is_empty() {
                let word = words[0].clone();
                let position = bare_words.len() - words.len();
                if env_assignment_guard_re().is_match(&word) {
                    words.remove(0);
                    if let Some((k, v)) = word.split_once('=') {
                        segment_environment.insert(k.to_owned(), v.to_owned());
                    }
                    continue;
                }
                if matches!(
                    word.as_str(),
                    "-i" | "--ignore-environment" | "-0" | "--null"
                ) {
                    words.remove(0);
                    continue;
                }
                if matches!(word.as_str(), "-u" | "--unset" | "-C" | "--chdir") {
                    if words.len() < 2 {
                        break;
                    }
                    if matches!(word.as_str(), "-C" | "--chdir") {
                        chdir = Some((words[1].clone(), computed_word(&shapes, position + 1)));
                    }
                    words.drain(..2);
                    continue;
                }
                if word.starts_with("--unset=") || word.starts_with("--chdir=") {
                    if let Some(val) = word.strip_prefix("--chdir=") {
                        chdir = Some((val.to_owned(), computed_word(&shapes, position)));
                    }
                    words.remove(0);
                    continue;
                }
                if (word.starts_with("-C") || word.starts_with("-u")) && word.len() > 2 {
                    if let Some(val) = word.strip_prefix("-C") {
                        chdir = Some((val.to_owned(), computed_word(&shapes, position)));
                    }
                    words.remove(0);
                    continue;
                }
                break;
            }
            if let Some(cd) = chdir {
                chdirs.push(cd);
            }
        }
        if words.is_empty() {
            for (k, v) in &segment_environment {
                bound_environment.insert(k.clone(), v.clone());
            }
        }
        if words.first().map(String::as_str) == Some("export") && static_segment(&source) {
            for word in &words[1..] {
                if env_assignment_guard_re().is_match(word) {
                    if let Some((k, v)) = word.split_once('=') {
                        bound_environment.insert(k.to_owned(), v.to_owned());
                    }
                }
            }
        }
        if let Some(change) = shell_cwd_change(&source) {
            let cdpath = segment_environment.get("CDPATH").map_or("", String::as_str);
            let targets = loop_body_cd_targets(openers.get(&index))
                .unwrap_or_else(|| cwd_change_targets(&cwds, &change, cdpath));
            if targets.contains(UNRESOLVED_CWD) {
                if strict {
                    return Err(ProjectError::value("Cwd requires unresolved shell control"));
                }
                future_checkouts.clear();
            }
            let targets_vec: Vec<String> = targets.iter().cloned().collect();
            if certain_leading_cd
                && change.certain
                && next_sep != "|"
                && !targets.contains(UNRESOLVED_CWD)
                && change
                    .target
                    .as_deref()
                    .is_some_and(|t| leading_cd_enters(&command, start, t, &targets_vec))
            {
                cwds = targets;
                continue;
            }
            fallback_cwds.extend(cwds.iter().cloned());
            if prev_sep == "|" || next_sep == "|" {
                // cd executes in a pipeline subshell
            } else if next_sep == "&&" && matches!(prev_sep.as_str(), "" | ";" | "&&") {
                cwds = targets;
            } else {
                cwds.extend(targets);
            }
        } else if words.first().is_some_and(|w| posix_basename(w) == "git") {
            let mut segment_cwds = cwds.clone();
            for (directory, computed) in &chdirs {
                let mut next_cwds = BTreeSet::new();
                for cwd in &segment_cwds {
                    if *computed || (cwd == UNRESOLVED_CWD && !directory.starts_with('/')) {
                        next_cwds.insert(UNRESOLVED_CWD.to_owned());
                    } else {
                        next_cwds.insert(literal_path(cwd, directory));
                    }
                }
                segment_cwds = next_cwds;
            }
            if strict && segment_cwds.contains(UNRESOLVED_CWD) {
                return Err(ProjectError::value("Cwd requires unresolved shell control"));
            }
            let mut paths: BTreeSet<String> = BTreeSet::new();
            let mut future_paths: BTreeSet<String> = BTreeSet::new();
            let mut creates_checkout = false;
            let mut execution_cwds: BTreeSet<String> = BTreeSet::new();
            let mut presence_paths: BTreeSet<String> = BTreeSet::new();
            let mut lifecycle_presence = false;
            let mut options_end = words.len().saturating_sub(1);
            let mut last_subcommand = String::new();
            let mut last_directory_steps: Vec<String> = Vec::new();

            for cwd in &segment_cwds {
                let mut literal_opt: Option<GitTargetInfo> = None;
                let parsed_res: ProjectResult<GitTargetInfo> = (|| {
                    let info = git_targets(&words, cwd, &segment_environment)?;
                    let sub_idx = info.subcommand_index;
                    let sub = info.subcommand.clone();
                    options_end = sub_idx.min(words.len().saturating_sub(1));
                    literal_opt = Some(GitTargetInfo {
                        paths: info.paths.clone(),
                        destination: info.destination.clone(),
                        ambiguous: info.ambiguous,
                        execution_cwd: info.execution_cwd.clone(),
                        subcommand: info.subcommand.clone(),
                        subcommand_index: info.subcommand_index,
                        directory_steps: info.directory_steps.clone(),
                    });
                    if shell_source_has_expansion(&source, true) {
                        if sub == "worktree"
                            && matches!(
                                words.get(sub_idx + 1).map(String::as_str),
                                Some("remove" | "move")
                            )
                        {
                            return Err(ProjectError::value(
                                "Git worktree lifecycle requires literal operands",
                            ));
                        }
                        if strict || expansion_may_select_target(&source) {
                            return Err(ProjectError::value(
                                "Git target requires unresolved shell expansion",
                            ));
                        }
                    }
                    Ok(info)
                })();

                let (
                    mut resolved,
                    destination,
                    ambiguous,
                    execution_cwd,
                    subcommand,
                    subcommand_index,
                    directory_steps,
                ) = match parsed_res {
                    Ok(info) => {
                        options_end = info.subcommand_index.min(words.len().saturating_sub(1));
                        (
                            info.paths,
                            info.destination,
                            info.ambiguous,
                            info.execution_cwd,
                            info.subcommand,
                            info.subcommand_index,
                            info.directory_steps,
                        )
                    }
                    Err(err) => {
                        if strict {
                            return Err(err);
                        }
                        let mut r = BTreeSet::from([cwd.clone()]);
                        if let Some(lit) = literal_opt {
                            r.extend(lit.paths);
                        }
                        (
                            r,
                            None,
                            true,
                            cwd.clone(),
                            String::new(),
                            words.len(),
                            Vec::new(),
                        )
                    }
                };
                last_subcommand = subcommand.clone();
                last_directory_steps = directory_steps;
                execution_cwds.insert(execution_cwd.clone());
                if ambiguous {
                    resolved.insert(cwd.clone());
                }
                if let Some(ref dest) = destination {
                    if static_segment(&source) && !lexists(dest) {
                        creates_checkout = true;
                        if next_sep == "&&" {
                            future_checkouts.insert(dest.clone());
                        }
                        paths.extend(resolved);
                        paths.insert(dest.clone());
                        continue;
                    }
                }
                for p in &resolved {
                    if future_checkouts.contains(p) {
                        future_paths.insert(p.clone());
                    }
                }
                paths.extend(resolved.iter().cloned());
                if !strict {
                    continue;
                }
                let standalone = if ambiguous || shell_source_has_expansion(&source, true) {
                    None
                } else {
                    git_standalone_effects(
                        &words,
                        &execution_cwd,
                        &subcommand,
                        subcommand_index,
                        &segment_environment,
                    )?
                };
                let effects = match standalone {
                    Some(eff) => eff,
                    None => git_lease_effects(
                        &words,
                        &execution_cwd,
                        &subcommand,
                        subcommand_index,
                        &resolved,
                        ambiguous,
                        &segment_environment,
                    )?,
                };
                for (kind, path) in &effects {
                    if kind == "tree" {
                        paths.insert(path.clone());
                    }
                }
                let lifecycle = if subcommand == "worktree" && subcommand_index < words.len() {
                    git_worktree_lifecycle(&words[subcommand_index + 1..])
                } else {
                    None
                };
                if let Some(lc) = lifecycle {
                    lifecycle_presence = true;
                    let targets = worktree_lifecycle_paths(&lc, &execution_cwd);
                    for (kind, path) in &effects {
                        if kind != "tree" {
                            continue;
                        }
                        let id = if targets.contains(path) {
                            None
                        } else {
                            checkout_identity(path, home).map_err(ProjectError::workspace_busy)?
                        };
                        presence_paths.insert(id.map_or_else(|| path.clone(), |(r, _)| r));
                    }
                }
            }
            let offset = bare_words.len().saturating_sub(words.len());
            let target_unresolved = segment_cwds.contains(UNRESOLVED_CWD)
                || (offset..=offset + options_end).any(|pos| computed_word(&shapes, pos))
                || GIT_TARGET_VARIABLES.iter().any(|&name| {
                    segment_environment
                        .get(name)
                        .is_some_and(|v| shell_source_has_expansion(v, true))
                });
            let classification = classify_git_invocation(&words[1..], false).map(str::to_owned);
            scopes.push(GitCommandScope {
                start: byte_to_char_offset(&command, start),
                end: byte_to_char_offset(&command, end),
                classification,
                paths: paths.into_iter().collect(),
                future_paths: future_paths.into_iter().collect(),
                creates_checkout,
                execution_cwds: execution_cwds.into_iter().collect(),
                subcommand: last_subcommand,
                presence_paths: if lifecycle_presence {
                    Some(presence_paths.into_iter().collect())
                } else {
                    None
                },
                directory_steps: last_directory_steps,
                target_unresolved,
            });
        } else if !words.is_empty() {
            future_checkouts.clear();
        }
    }
    Ok(scopes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cwd_change_and_metadata_mode_work() {
        assert_eq!(
            shell_cwd_change("cd /tmp/work"),
            Some(CwdChange {
                target: Some("/tmp/work".into()),
                certain: true
            })
        );
        assert_eq!(
            git_metadata_mutation_mode("reset", &["--soft".into(), "HEAD~1".into()]),
            Some("soft_reset")
        );
        assert_eq!(
            git_metadata_mutation_mode("restore", &["--staged".into(), "--".into(), "a.py".into()]),
            Some("staged_restore")
        );
    }

    #[test]
    fn cwd_changes_metadata_modes_and_git_command_scopes_track_checkouts_accurately() {
        assert_eq!(
            shell_cwd_change("cd /tmp/work && echo hi"),
            Some(CwdChange {
                target: None,
                certain: false,
            })
        );
        assert_eq!(shell_cwd_change("echo hi"), None);
        assert_eq!(
            leading_cd_directory("cd sub/dir && git status", "/repo"),
            "/repo/sub/dir"
        );
        assert_eq!(leading_cd_directory("git status", "/repo"), "/repo");

        // git_metadata_mutation_mode refuses non-soft resets and restores without --
        assert_eq!(
            git_metadata_mutation_mode("reset", &["--hard".into()]),
            None
        );
        assert_eq!(
            git_metadata_mutation_mode("restore", &["--staged".into(), "a.py".into()]),
            None
        );
        assert_eq!(
            git_metadata_mutation_mode(
                "restore",
                &[
                    "-S".into(),
                    "--source=HEAD".into(),
                    "--".into(),
                    "a.py".into()
                ]
            ),
            Some("staged_restore")
        );

        let dir = crate::tempdir_guard::TempDirGuard::new("git-scope-").unwrap();
        let base = dir.path().canonicalize().unwrap();
        let sub = base.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let base_s = base.to_string_lossy().into_owned();
        let sub_s = sub.to_string_lossy().into_owned();
        let env: HashMap<String, String> = HashMap::new();

        // Chained cd updates execution_cwds and paths for subsequent git commands
        let scopes = git_command_scopes(
            "cd sub && git status && git -C .. reset --hard HEAD",
            &base_s,
            &env,
            false,
            true,
        )
        .unwrap();
        assert_eq!(scopes.len(), 2);
        assert_eq!(scopes[0].subcommand, "status");
        assert_eq!(scopes[0].classification.as_deref(), Some("readonly"));
        assert_eq!(scopes[0].execution_cwds, vec![sub_s.clone()]);
        assert_eq!(scopes[1].subcommand, "reset");
        assert_eq!(scopes[1].classification.as_deref(), Some("tree_destroying"));
        assert!(
            scopes[1].paths.iter().any(|p| p == &base_s),
            "{:?}",
            scopes[1].paths
        );

        // Quoted heredoc containing `git reset --hard` must not produce a scope
        let heredoc_scopes = git_command_scopes(
            "cat <<'EOF'\ngit reset --hard HEAD\nEOF",
            &base_s,
            &env,
            false,
            true,
        )
        .unwrap();
        assert!(heredoc_scopes.is_empty(), "{heredoc_scopes:?}");

        // Dynamic target variable marks target_unresolved = true
        let dynamic_scopes = git_command_scopes(
            "git -C \"$TARGET_REPO\" reset --hard HEAD",
            &base_s,
            &env,
            false,
            true,
        )
        .unwrap();
        assert_eq!(dynamic_scopes.len(), 1);
        assert!(dynamic_scopes[0].target_unresolved);
    }
}
