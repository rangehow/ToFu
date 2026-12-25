use serde_json::Value;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::command_parser::*;
use super::roots::{is_within, normpath, realpath, resolve};
use super::semantics::{py_repr, py_repr_value};

// ── project_run_command ─────────────────────────────────────────────

/// `_exec.command_timeout`: None is completion-owned; explicit finite
/// nonnegative seconds are exact.
pub(super) fn command_timeout(value: Option<&Value>) -> Result<Option<f64>, String> {
    const REFUSAL: &str = "Command timeout must be nonnegative and finite or None";
    let timeout = match value {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(_) => None,
    };
    match timeout {
        Some(t) if t.is_finite() && t >= 0.0 => Ok(Some(t)),
        _ => Err(REFUSAL.into()),
    }
}

pub(super) struct RunSpec {
    pub(super) command: String,
    pub(super) cwd: PathBuf,
    pub(super) timeout: Option<f64>,
}

/// `_project._validate_project_run`: root, workdir containment, the
/// dangerous-command and delete guards, timeout parsing.
pub(super) fn validate_project_run(params: &Value) -> Result<RunSpec, String> {
    let (root, target) = resolve(params, params.get("workdir"))?;
    if !target.is_dir() {
        return Err(format!(
            "workdir is not a directory: {}",
            py_repr_value(params.get("workdir"))
        ));
    }
    let Some(command) = params
        .get("command")
        .and_then(Value::as_str)
        .filter(|c| !c.trim().is_empty())
    else {
        return Err("command must be a non-empty string".into());
    };
    verify_project_command(command, &target, &root)?;
    let timeout = command_timeout(params.get("timeout"))?;
    Ok(RunSpec {
        command: command.to_string(),
        cwd: target,
        timeout,
    })
}

pub(crate) fn verify_project_command(command: &str, cwd: &Path, root: &Path) -> Result<(), String> {
    check(command, cwd, root, &crate::config::home_dir())
}

/// Validate and start a streamed `project_run_command`. `Err` is a refusal
/// before anything started. The post-command project index invalidation of
/// the Python node only drops a Python-process cache (`tree_index`); this
/// node keeps no index, so there is nothing to invalidate.
pub fn start_project_run(
    _cmd_id: &str,
    params: &Value,
    on_chunk: super::super::ChunkSink,
    on_exit: super::super::ExitSink,
    cancel: crate::util::Stop,
) -> Result<(), String> {
    let spec = validate_project_run(params)?;
    super::super::exec::start_streamed_command(
        &spec.command,
        &spec.cwd,
        spec.timeout,
        None,
        on_chunk,
        on_exit,
        cancel,
    )
}

/// `packages/tofu-project/src/config.DANGEROUS_PATTERNS`, applied to text whose
/// structure is unknown.
pub(super) const DANGEROUS_PATTERNS: &[&str] = &[
    r"\bmkfs\b",
    r"\bdd\s+.*of=/",
    r">\s*/dev/sd",
    r":\(\)\s*\{\s*:\s*\|\s*:\s*&\s*\}\s*;\s*:",
    r"\bshutdown\b",
    r"\breboot\b",
    r"\binit\s+0\b",
    r"\bchmod\s+-[a-zA-Z]*R[a-zA-Z]*\s+(?:\S+\s+)?/[*.]?(?:\s|$)",
    r"\bformat\s+[a-zA-Z]:",
    r"\brd\s+/s\s+/q\b",
    r"\bdel\s+/s\s+/q\b",
    r"\bdiskpart\b",
];
pub(super) const FORK_BOMB: &str = r":\(\)\s*\{\s*:\s*\|\s*:\s*&\s*\}\s*;\s*:";
pub(super) const MIN_DELETE_DEPTH: usize = 2;
pub(super) const SHELLS: &[&str] = &["sh", "bash", "dash", "zsh", "ksh", "ash"];
pub(super) const DELETE_PROGRAMS: &[&str] = &["rm", "rmdir", "unlink"];

pub(super) fn regex(cell: &'static OnceLock<regex::Regex>, pattern: &str) -> &'static regex::Regex {
    cell.get_or_init(|| regex::Regex::new(pattern).expect("static regex"))
}

pub(super) fn raw_dangerous(text: &str) -> bool {
    static ALL: OnceLock<regex::Regex> = OnceLock::new();
    regex(&ALL, &DANGEROUS_PATTERNS.join("|")).is_match(text)
}

pub(super) fn could_run_delete(text: &str) -> bool {
    static DELETE: OnceLock<regex::Regex> = OnceLock::new();
    regex(&DELETE, r"\b(rm|rmdir|unlink)\b").is_match(text)
}

// ── Judge ──

#[derive(Clone)]
pub(super) enum Binding {
    Value(String),
    Unproven(BTreeSet<String>),
    Opaque,
}

#[derive(Clone)]
pub(super) struct State {
    pub(super) cwd: Option<PathBuf>,
    pub(super) vars: HashMap<String, Binding>,
    pub(super) home: PathBuf,
}

/// One delete operand: candidates None when it cannot be resolved.
pub(super) struct Target {
    pub(super) operand: String,
    pub(super) paths: Option<Vec<PathBuf>>,
    pub(super) unproven: BTreeSet<String>,
}

#[derive(Default)]
pub(super) struct Verdicts {
    pub(super) dangerous: bool,
    pub(super) targets: Vec<Target>,
}

/// Fields of one expanded word (`None`: opaque) plus unproven names.
pub(super) fn expand(word: &Word, state: &State) -> Option<(Vec<String>, BTreeSet<String>)> {
    let mut unproven = BTreeSet::new();
    let mut fields: Vec<String> = vec![String::new()];
    for (index, seg) in word.segs.iter().enumerate() {
        match seg {
            Seg::Lit(text, quoted) => {
                let mut text = text.clone();
                if index == 0 && !quoted && (text == "~" || text.starts_with("~/")) {
                    text = format!("{}{}", state.home.display(), &text[1..]);
                } else if index == 0 && !quoted && text.starts_with('~') {
                    return None;
                }
                let options = if *quoted {
                    vec![text]
                } else {
                    brace_expand(&text)
                };
                fields = fields
                    .iter()
                    .flat_map(|head| options.iter().map(move |tail| format!("{head}{tail}")))
                    .collect();
            }
            Seg::Var(name) => {
                let value = match state.vars.get(name) {
                    Some(Binding::Value(value)) => value.clone(),
                    Some(Binding::Unproven(names)) => {
                        unproven.extend(names.iter().cloned());
                        String::new()
                    }
                    Some(Binding::Opaque) => return None,
                    None if is_name(name) => match std::env::var(name) {
                        Ok(value) => value,
                        Err(_) => {
                            unproven.insert(name.clone());
                            String::new()
                        }
                    },
                    None => {
                        unproven.insert(name.clone());
                        String::new()
                    }
                };
                for field in &mut fields {
                    field.push_str(&value);
                }
            }
            Seg::Opaque => return None,
        }
    }
    Some((fields, unproven))
}

/// Bash brace expansion of unquoted literal text (`a{b,c}` → `ab`, `ac`).
pub(super) fn brace_expand(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let Some(open) = chars.iter().position(|&c| c == '{') else {
        return vec![text.to_string()];
    };
    let mut depth = 0;
    let mut commas = Vec::new();
    let mut close = None;
    for (i, &c) in chars.iter().enumerate().skip(open) {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(i);
                    break;
                }
            }
            ',' if depth == 1 => commas.push(i),
            _ => {}
        }
    }
    let Some(close) = close.filter(|_| !commas.is_empty()) else {
        return vec![text.to_string()];
    };
    let prefix: String = chars[..open].iter().collect();
    let suffix: String = chars[close + 1..].iter().collect();
    let mut bounds = vec![open];
    bounds.extend(commas);
    bounds.push(close);
    let mut out = Vec::new();
    for pair in bounds.windows(2) {
        let alternative: String = chars[pair[0] + 1..pair[1]].iter().collect();
        for expanded in brace_expand(&format!("{prefix}{alternative}{suffix}")) {
            out.push(expanded);
        }
    }
    out
}

pub(super) fn single_literal(word: &Word, state: &State) -> Option<String> {
    match expand(word, state) {
        Some((fields, unproven)) if unproven.is_empty() && fields.len() == 1 => {
            fields.into_iter().next()
        }
        _ => None,
    }
}

pub(super) fn basename(program: &str) -> &str {
    program.rsplit(['/', '\\']).next().unwrap_or(program)
}

pub(super) fn is_assignment(word: &Word) -> Option<(String, Word)> {
    let Some(Seg::Lit(first, false)) = word.segs.first() else {
        return None;
    };
    let (name, rest) = first.split_once('=')?;
    if !is_name(name) {
        return None;
    }
    let mut value = Word {
        segs: word.segs[1..].to_vec(),
        raw: String::new(),
    };
    if !rest.is_empty() {
        value.segs.insert(0, Seg::Lit(rest.to_string(), false));
    }
    Some((name.to_string(), value))
}

pub(super) fn bind(state: &mut State, name: String, value: &Word) {
    let binding = match expand(value, state) {
        None => Binding::Opaque,
        Some((_, unproven)) if !unproven.is_empty() => Binding::Unproven(unproven),
        Some((fields, _)) => Binding::Value(fields.join(" ")),
    };
    state.vars.insert(name, binding);
}

pub(super) const KEYWORDS: &[&str] = &[
    "!", "{", "}", "then", "else", "elif", "do", "if", "while", "until", "done", "fi", "esac", "in",
];

pub(super) fn judge_script(commands: &[Command], state: &mut State, verdicts: &mut Verdicts) {
    for command in commands {
        for script in &command.nested {
            let mut scoped = state.clone();
            judge_script(script, &mut scoped, verdicts);
        }
        if command.subshell {
            continue;
        }
        for (op, target) in &command.redirects {
            if op.contains('>') && target.literal().is_some_and(|t| t.starts_with("/dev/sd")) {
                verdicts.dangerous = true;
            }
        }
        judge_command(command, state, verdicts);
    }
}

pub(super) fn judge_text(text: &str, state: &mut State, verdicts: &mut Verdicts) {
    match parse(text) {
        Ok(script) => judge_script(&script, state, verdicts),
        Err(Unknown) => {
            if raw_dangerous(text) {
                verdicts.dangerous = true;
            }
            if could_run_delete(text) {
                verdicts.targets.push(Target {
                    operand: excerpt(text),
                    paths: None,
                    unproven: BTreeSet::new(),
                });
            }
        }
    }
}

pub(super) fn excerpt(text: &str) -> String {
    text.chars().take(40).collect()
}

pub(super) fn opaque(operand: &str, verdicts: &mut Verdicts) {
    verdicts.targets.push(Target {
        operand: operand.to_string(),
        paths: None,
        unproven: BTreeSet::new(),
    });
}

pub(super) fn judge_command(command: &Command, state: &mut State, verdicts: &mut Verdicts) {
    let mut words: &[Word] = &command.words;
    while let Some(first) = words.first().and_then(Word::unquoted_literal) {
        if KEYWORDS.contains(&first) {
            words = &words[1..];
        } else {
            break;
        }
    }
    if let Some(first) = words.first().and_then(Word::unquoted_literal) {
        if matches!(first, "for" | "select") {
            if let Some(name) = words.get(1).and_then(Word::unquoted_literal) {
                state.vars.insert(
                    name.to_string(),
                    Binding::Unproven(BTreeSet::from([name.to_string()])),
                );
            }
            return;
        }
        if first == "function" {
            return;
        }
    }
    let assignments = words
        .iter()
        .take_while(|w| is_assignment(w).is_some())
        .count();
    if assignments == words.len() {
        for word in words {
            if let Some((name, value)) = is_assignment(word) {
                bind(state, name, &value);
            }
        }
        return;
    }
    judge_program(&words[assignments..], command, state, verdicts);
}

/// Judge `words` (program first) after unwrapping wrapper programs.
pub(super) fn judge_program(
    words: &[Word],
    command: &Command,
    state: &mut State,
    verdicts: &mut Verdicts,
) {
    let Some(first_word) = words.first() else {
        return;
    };
    let Some(program) = single_literal(first_word, state) else {
        // Fail closed on dynamic / non-literal program words (e.g. `$(echo rm) -rf /`).
        opaque(
            &words
                .iter()
                .map(|w| w.raw.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            verdicts,
        );
        return;
    };
    let name = basename(&program).to_string();
    let args = &words[1..];
    let literal_args: Vec<Option<String>> = args.iter().map(|w| single_literal(w, state)).collect();
    let arg = |i: usize| literal_args.get(i).cloned().flatten().unwrap_or_default();
    let skip_options = |takes_value: &[&str]| -> usize {
        let mut i = 0;
        while i < args.len() {
            let a = arg(i);
            if a == "--" {
                return i + 1;
            }
            if !a.starts_with('-') || a == "-" {
                break;
            }
            i += if takes_value.contains(&a.as_str()) {
                2
            } else {
                1
            };
        }
        i
    };
    match name.as_str() {
        "sudo" | "doas" => {
            let i = skip_options(&["-u", "-g", "-C", "-D", "-h", "-p", "-r", "-t", "-U", "-T"]);
            judge_program(&args[i.min(args.len())..], command, state, verdicts);
        }
        "env" => {
            let mut i = 0;
            while i < args.len() {
                let a = arg(i);
                if a == "-C" || a.starts_with("--chdir") {
                    state.cwd = None;
                }
                if a == "-u" || a == "-C" || a == "-S" {
                    i += 2;
                } else if a.starts_with('-') || is_assignment(&args[i]).is_some() {
                    i += 1;
                } else {
                    break;
                }
            }
            judge_program(&args[i.min(args.len())..], command, state, verdicts);
        }
        "command" | "builtin" | "exec" | "nohup" | "time" | "busybox" | "chrt" | "setsid" => {
            let i = skip_options(&[]);
            judge_program(&args[i.min(args.len())..], command, state, verdicts);
        }
        "nice" | "ionice" | "stdbuf" => {
            let i = skip_options(&["-n", "-c", "-p", "-i", "-o", "-e"]);
            judge_program(&args[i.min(args.len())..], command, state, verdicts);
        }
        "timeout" => {
            let i = skip_options(&["-s", "-k", "--signal", "--kill-after"]);
            let i = (i + 1).min(args.len());
            judge_program(&args[i..], command, state, verdicts);
        }
        "xargs" | "parallel" => {
            let i = skip_options(&[
                "-a",
                "-d",
                "-E",
                "-e",
                "-I",
                "-J",
                "-L",
                "-l",
                "-n",
                "-P",
                "-s",
                "--arg-file",
                "--delimiter",
                "--eof",
                "--max-args",
                "--max-lines",
                "--max-procs",
                "--max-chars",
                "--replace",
            ]);
            let child = &args[i.min(args.len())..];
            let child_first = child.first().and_then(|w| single_literal(w, state));
            let opaque_child = match child_first.as_deref().map(basename) {
                Some(base) => DELETE_PROGRAMS.contains(&base) || SHELLS.contains(&base),
                None => !child.is_empty(),
            };
            let any_delete_arg = literal_args
                .iter()
                .flatten()
                .any(|a| DELETE_PROGRAMS.contains(&basename(a)));
            if opaque_child || any_delete_arg {
                opaque(
                    &words
                        .iter()
                        .map(|w| w.raw.as_str())
                        .collect::<Vec<_>>()
                        .join(" "),
                    verdicts,
                );
            }
            if !child.is_empty() {
                judge_program(child, command, state, verdicts);
            }
        }
        "find" => {
            let has_delete_flag = literal_args.iter().any(|a| a.as_deref() == Some("-delete"));
            let runs_delete_or_shell = literal_args.windows(2).any(|pair| {
                matches!(
                    pair[0].as_deref(),
                    Some("-exec" | "-execdir" | "-ok" | "-okdir")
                ) && match pair[1].as_deref() {
                    Some(p) => {
                        let base = basename(p);
                        DELETE_PROGRAMS.contains(&base) || SHELLS.contains(&base)
                    }
                    None => true,
                }
            });
            if has_delete_flag || runs_delete_or_shell {
                opaque(
                    &words
                        .iter()
                        .map(|w| w.raw.as_str())
                        .collect::<Vec<_>>()
                        .join(" "),
                    verdicts,
                );
            }
        }
        "eval" => {
            let text = args
                .iter()
                .map(|w| single_literal(w, state).unwrap_or_else(|| w.raw.clone()))
                .collect::<Vec<_>>()
                .join(" ");
            judge_text(&text, state, verdicts);
        }
        shell if SHELLS.contains(&shell) => {
            // Scan shell options before `--` looking for `-c` (including combined
            // flags like `-ec`), then skip any further flags and a single `--`
            // separator to locate the actual script operand.
            let mut c_index = None;
            for (idx, item) in literal_args.iter().enumerate() {
                match item.as_deref() {
                    Some("--") => break,
                    Some(a) if a.starts_with('-') && !a.starts_with("--") && a.contains('c') => {
                        c_index = Some(idx);
                        break;
                    }
                    _ => {}
                }
            }
            match c_index {
                Some(i) => {
                    let mut script_idx = i + 1;
                    while script_idx < args.len() {
                        match literal_args[script_idx].as_deref() {
                            Some("--") => {
                                script_idx += 1;
                                break;
                            }
                            Some(a) if a.starts_with('-') && a != "-" => {
                                script_idx += 1;
                            }
                            _ => break,
                        }
                    }
                    if let Some(script) = args.get(script_idx) {
                        match single_literal(script, state) {
                            Some(text) => judge_text(&text, &mut state.clone(), verdicts),
                            None => opaque(&script.raw, verdicts),
                        }
                    }
                }
                None => {
                    for body in &command.heredocs {
                        judge_text(body, &mut state.clone(), verdicts);
                    }
                }
            }
        }
        "cd" | "pushd" => {
            let i = skip_options(&[]);
            match args.get(i) {
                None => state.cwd = Some(state.home.clone()),
                Some(word) => match single_literal(word, state) {
                    Some(dir) if dir != "-" => {
                        let path = PathBuf::from(&dir);
                        state.cwd = if path.is_absolute() {
                            Some(normpath(&path))
                        } else {
                            state.cwd.as_ref().map(|c| normpath(&c.join(&path)))
                        };
                    }
                    _ => state.cwd = None,
                },
            }
        }
        "popd" => state.cwd = None,
        "export" | "local" | "declare" | "typeset" | "readonly" => {
            for word in args {
                if let Some((name, value)) = is_assignment(word) {
                    bind(state, name, &value);
                }
            }
        }
        "unset" => {
            for name in literal_args.iter().flatten().filter(|a| is_name(a)) {
                state
                    .vars
                    .insert(name.clone(), Binding::Value(String::new()));
            }
        }
        "read" | "mapfile" | "readarray" | "getopts" => {
            for name in literal_args.iter().flatten().filter(|a| is_name(a)) {
                state.vars.insert(
                    name.clone(),
                    Binding::Unproven(BTreeSet::from([name.clone()])),
                );
            }
        }
        delete if DELETE_PROGRAMS.contains(&delete) => {
            let mut options_done = false;
            for (i, word) in args.iter().enumerate() {
                let literal = literal_args[i].as_deref();
                if !options_done && literal == Some("--") {
                    options_done = true;
                    continue;
                }
                if !options_done && literal.is_some_and(|a| a.starts_with('-') && a.len() > 1) {
                    continue;
                }
                verdicts.targets.push(resolve_operand(word, state));
            }
        }
        _ => {
            if dangerous_program(&name, &literal_args) {
                verdicts.dangerous = true;
            }
        }
    }
}

/// The program-level rules of `command_analysis.dangerous_command_rule`.
pub(super) fn dangerous_program(name: &str, args: &[Option<String>]) -> bool {
    let arg = |i: usize| args.get(i).cloned().flatten().unwrap_or_default();
    match name {
        "shutdown" | "reboot" | "diskpart" | "mkfs" => true,
        n if n.starts_with("mkfs.") => true,
        "systemctl" => args.iter().flatten().any(|a| a == "reboot"),
        "init" => arg(0) == "0",
        "dd" => args.iter().flatten().any(|a| a.starts_with("of=/")),
        "format" => {
            let a = arg(0);
            a.len() >= 2 && a.as_bytes()[0].is_ascii_alphabetic() && a.as_bytes()[1] == b':'
        }
        "rd" | "del" => arg(0) == "/s" && arg(1) == "/q",
        "chmod" => {
            let recursive = args
                .iter()
                .flatten()
                .position(|a| a.starts_with('-') && !a.starts_with("--") && a.contains('R'));
            recursive.is_some_and(|r| {
                args.iter()
                    .flatten()
                    .skip(r + 1)
                    .any(|a| matches!(a.as_str(), "/" | "/*" | "/."))
            })
        }
        _ => false,
    }
}

pub(super) fn resolve_operand(word: &Word, state: &State) -> Target {
    let operand = word.raw.clone();
    let Some((fields, unproven)) = expand(word, state) else {
        return Target {
            operand,
            paths: None,
            unproven: BTreeSet::new(),
        };
    };
    let mut paths = Vec::new();
    for field in fields.into_iter().filter(|f| !f.is_empty()) {
        let path = PathBuf::from(&field);
        if path.is_absolute() {
            paths.push(normpath(&path));
        } else if let Some(cwd) = &state.cwd {
            paths.push(normpath(&cwd.join(path)));
        } else {
            return Target {
                operand,
                paths: None,
                unproven: BTreeSet::new(),
            };
        }
    }
    Target {
        operand,
        paths: Some(paths),
        unproven,
    }
}

pub(super) fn depth(path: &Path) -> usize {
    path.components()
        .filter(|c| matches!(c, std::path::Component::Normal(_)))
        .count()
}

/// The Git metadata of the checkout holding `cwd`, if any.
pub(super) fn git_metadata(cwd: &Path) -> Option<PathBuf> {
    cwd.ancestors()
        .map(|dir| dir.join(".git"))
        .find(|marker| marker.exists())
}

/// `_is_catastrophic_delete`: the depth rule and the anchor rule (home,
/// the command's cwd, the checkout's Git metadata, or an ancestor).
pub(super) fn catastrophic(path: &Path, cwd: &Path, home: &Path, git: Option<&Path>) -> bool {
    let real = realpath(path);
    [path, real.as_path()].iter().any(|p| {
        depth(p) < MIN_DELETE_DEPTH
            || home.starts_with(p)
            || cwd.starts_with(p)
            || git.is_some_and(|g| g.starts_with(p))
    })
}

/// Refuse a command the Python node's project run refuses.
pub(super) fn check(command: &str, cwd: &Path, root: &Path, home: &Path) -> Result<(), String> {
    static FORK: OnceLock<regex::Regex> = OnceLock::new();
    let mut state = State {
        cwd: Some(cwd.to_path_buf()),
        vars: HashMap::new(),
        home: home.to_path_buf(),
    };
    let mut verdicts = Verdicts::default();
    judge_text(command, &mut state, &mut verdicts);
    if verdicts.dangerous || regex(&FORK, FORK_BOMB).is_match(command) {
        return Err("command blocked by dangerous-pattern guard".into());
    }
    let git = git_metadata(cwd);
    for target in &verdicts.targets {
        if !target.unproven.is_empty() {
            continue;
        }
        for path in target.paths.iter().flatten() {
            if catastrophic(path, cwd, home, git.as_deref()) {
                return Err(format!(
                    "command blocked: catastrophic delete target {}",
                    py_repr(&target.operand)
                ));
            }
        }
    }
    for target in &verdicts.targets {
        let Some(paths) = &target.paths else {
            return Err(format!(
                "command blocked: unresolvable delete target {}",
                py_repr(&target.operand)
            ));
        };
        if !target.unproven.is_empty() {
            let names: Vec<String> = target.unproven.iter().map(|n| format!("${n}")).collect();
            return Err(format!(
                "command blocked: delete target {} depends on {}, whose value cannot be proven inside the share root",
                py_repr(&target.operand),
                names.join(", ")
            ));
        }
        if paths.iter().any(|p| !is_within(root, &realpath(p))) {
            return Err(format!(
                "command blocked: delete target outside share root: {}",
                py_repr(&target.operand)
            ));
        }
    }
    Ok(())
}
