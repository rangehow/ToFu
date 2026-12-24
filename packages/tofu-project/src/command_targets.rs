//! Sed/perl/sd/awk/ruff/find/sort/cp/mv/truncate/touch/tee/mkdir target extraction,
//! write-target filtering, checkout-mutation signal, and readonly/approval verdicts.
//!
//! Pure-Rust port of the write-target & readonly-verdict logic in
//! `packages/tofu-project/src`.

use regex::Regex;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use crate::git_classify::{classify_git_invocation, git_command_words};
use crate::shell_lex::{
    command_segment_executes_substitution, command_segment_output_targets,
    command_segment_word_shapes, command_segment_words, dedupe_order, env_assignment_guard_re,
    has_unquoted_shell_metachars, is_readonly_command, mask_quoted_literals,
    shell_expansion_prefix, shell_source_has_expansion, shell_words, split_pipeline,
    unwrap_command_parts, unwrap_process_wrappers, CommandTargets, WordShape,
};
use crate::shlex_compat::{
    fnmatchcase, posix_basename, posix_dirname, posix_normpath, shlex_join, shlex_split,
};

const SED_SAFE_SUBSTITUTION_FLAGS: &str = "gpiImM0123456789";
const SED_NON_FILE_OUTPUTS: &[&str] = &["/dev/stdout", "/dev/stderr", "/dev/null"];
const SED_INERT_LONG_OPTIONS: &[&str] = &[
    "--quiet",
    "--silent",
    "--regexp-extended",
    "--separate",
    "--unbuffered",
    "--null-data",
    "--zero-terminated",
    "--posix",
    "--debug",
    "--sandbox",
    "--binary",
];
const PERL_FLAG_SWITCHES: &str = "acfnpsStTuUwWX";
const AWK_VALUE_OPTS: &str = "FvfieElW";
const AWK_PROGRAM_OPTS: &str = "feE";
const PYTEST_PROGRAMS: &[&str] = &["pytest", "py.test"];
const PYTEST_DISABLED_CACHE: &str = "no:cacheprovider";
const PYTEST_OUTPUT_OPTIONS: &[&str] = &[
    "--basetemp",
    "--benchmark-autosave",
    "--benchmark-json",
    "--benchmark-save",
    "--cache-clear",
    "--cov",
    "--cov-config",
    "--cov-report",
    "--html",
    "--junit-xml",
    "--junitxml",
    "--log-file",
    "--report-log",
    "--result-log",
    "--snapshot-update",
    "--stepwise",
    "--update-snapshots",
];

fn sed_inplace_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\bsed\b.*\s-i").expect("sed_inplace_re"))
}

fn awk_inplace_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\b\w*awk\b.*?\s(?:-i|--include)[\s=]*\S*inplace").expect("awk_inplace_re")
    })
}

fn python_minor_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\Apython3\.[0-9]+\z").expect("python_minor_re"))
}

fn python_program_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\Apython(?:\d+(?:\.\d+)*)?(?:\.exe)?\z").expect("python_program_re")
    })
}

fn redirect_to_dev_null_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[12]?>+\s*/dev/null\b").expect("redirect_to_dev_null_re"))
}

fn leading_env_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\w+)=(\S*)\s+").expect("leading_env_re"))
}

fn awk_var_assign_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\w+=").expect("awk_var_assign_re"))
}

fn find_opt_o_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A-O[0-3]\z").expect("find_opt_o_re"))
}

fn find_newer_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A-newer[a-zA-Z]{2}\z").expect("find_newer_re"))
}

fn has_file_redirect_raw(cmd: &str) -> bool {
    let cleaned = redirect_to_dev_null_re().replace_all(cmd, "");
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

pub fn independent_runtime_command(command: &str) -> bool {
    if command.contains('$') || command.contains('`') {
        return false;
    }
    if mask_quoted_literals(command)
        .chars()
        .any(|c| matches!(c, '\r' | '\n' | '#' | '<' | '>' | '(' | ')' | '{' | '}'))
    {
        return false;
    }
    const INDEPENDENT: &[&str] = &[
        "pytest", "py.test", "python", "python3", "npm", "npx", "pnpm", "yarn", "make", "cmake",
        "ninja", "cargo", "rustc", "node", "sleep", "echo", "printf", "true", "false", "pwd",
    ];
    let segments = split_pipeline(command);
    if segments.is_empty() {
        return false;
    }
    for segment in &segments {
        let Ok(mut words) = shlex_split(segment) else {
            return false;
        };
        while !words.is_empty() && env_assignment_guard_re().is_match(&words[0]) {
            words.remove(0);
        }
        if words.is_empty() {
            return false;
        }
        let exe = posix_basename(&words[0]);
        if !INDEPENDENT.contains(&exe) && !python_minor_re().is_match(exe) {
            return false;
        }
    }
    true
}

// ── GNU sed script parser ───────────────────────────────────────────────

fn sed_bracket_end(chars: &[char], mut index: usize) -> Option<usize> {
    let end = chars.len();
    if index < end && chars[index] == '^' {
        index += 1;
    }
    if index < end && chars[index] == ']' {
        index += 1;
    }
    let mut state = 0u8;
    let mut opener: Option<char> = None;
    while index < end {
        let ch = chars[index];
        index += 1;
        if matches!(ch, '.' | ':' | '=') {
            if state == 1 {
                state = 2;
                opener = Some(ch);
                continue;
            }
            if state == 2 && opener == Some(ch) {
                state = 3;
                continue;
            }
        } else if ch == '[' {
            if state == 0 {
                state = 1;
            }
            continue;
        } else if ch == ']' {
            if state < 2 {
                return Some(index);
            }
            if state == 3 {
                state = 0;
            }
        }
        state &= !1;
    }
    None
}

fn sed_field_end(chars: &[char], mut index: usize, delimiter: char, regex: bool) -> Option<usize> {
    let end = chars.len();
    while index < end {
        let ch = chars[index];
        index += 1;
        if ch == delimiter {
            return Some(index);
        }
        if ch == '\\' {
            index += 1;
        } else if ch == '[' && regex {
            index = sed_bracket_end(chars, index)?;
        }
    }
    None
}

fn sed_address_end(chars: &[char], mut index: usize) -> Option<usize> {
    let end = chars.len();
    if index < end && chars[index] == '$' {
        return Some(index + 1);
    }
    if index < end && chars[index] == '/' {
        let mut next = sed_field_end(chars, index + 1, '/', true)?;
        while next < end && matches!(chars[next], 'I' | 'M') {
            next += 1;
        }
        return Some(next);
    }
    while index < end && chars[index].is_ascii_digit() {
        index += 1;
    }
    Some(index)
}

fn sed_script_commands(program: &str) -> Option<Vec<(char, Option<String>)>> {
    let chars: Vec<char> = program.chars().collect();
    if chars.is_empty()
        || chars.len() > 4096
        || chars
            .iter()
            .any(|&c| matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\0'))
    {
        return None;
    }
    let end = chars.len();
    let mut index = 0usize;
    let mut commands = Vec::new();
    let blanks = |mut pos: usize| {
        while pos < end && matches!(chars[pos], ' ' | '\t') {
            pos += 1;
        }
        pos
    };

    loop {
        while index < end && matches!(chars[index], ';' | ' ' | '\t') {
            index += 1;
        }
        if index == end {
            return if commands.is_empty() {
                None
            } else {
                Some(commands)
            };
        }
        let after = sed_address_end(&chars, index)?;
        if after > index {
            index = blanks(after);
            if index < end && chars[index] == ',' {
                let start = blanks(index + 1);
                let after2 = sed_address_end(&chars, start)?;
                if after2 == start {
                    return None;
                }
                index = blanks(after2);
            }
        }
        if index < end && chars[index] == '!' {
            index = blanks(index + 1);
        }
        if index == end {
            return None;
        }
        let command = chars[index];
        let mut output: Option<String> = None;
        index += 1;
        if command == 's' {
            let delimiter = *chars.get(index)?;
            if !('!'..='~').contains(&delimiter) || delimiter.is_alphanumeric() || delimiter == '\\'
            {
                return None;
            }
            index = sed_field_end(&chars, index + 1, delimiter, true)?;
            index = sed_field_end(&chars, index, delimiter, false)?;
            loop {
                index = blanks(index);
                if index == end || chars[index] == ';' {
                    break;
                }
                if chars[index] == 'w' {
                    let s = blanks(index + 1);
                    output = Some(chars[s..].iter().collect());
                    index = end;
                    break;
                }
                if !SED_SAFE_SUBSTITUTION_FLAGS.contains(chars[index]) {
                    return None;
                }
                index += 1;
            }
        } else if matches!(command, 'w' | 'W') {
            let s = blanks(index);
            output = Some(chars[s..].iter().collect());
            index = end;
        } else if matches!(command, 'p' | 'd' | 'q') {
            index = blanks(index);
            if command == 'q' {
                while index < end && chars[index].is_ascii_digit() {
                    index += 1;
                }
                index = blanks(index);
            }
            if index < end && chars[index] != ';' {
                return None;
            }
        } else {
            return None;
        }
        if output.as_deref() == Some("") {
            return None;
        }
        commands.push((command, output));
    }
}

fn literal_sed_script(program: &str) -> bool {
    sed_script_commands(program).is_some_and(|cmds| cmds.iter().all(|(_, out)| out.is_none()))
}

struct SedInvocation {
    programs: Vec<String>,
    program_words: Vec<usize>,
    script_files: Vec<String>,
    operands: Vec<String>,
    inplace: bool,
    backup: bool,
    follows_links: bool,
    scanned: usize,
}

fn sed_invocation(arguments: &[String]) -> Option<SedInvocation> {
    if matches!(
        arguments.first().map(String::as_str),
        Some("--help" | "--version")
    ) {
        return Some(SedInvocation {
            programs: Vec::new(),
            program_words: Vec::new(),
            script_files: Vec::new(),
            operands: Vec::new(),
            inplace: false,
            backup: false,
            follows_links: false,
            scanned: 0,
        });
    }
    let mut programs = Vec::new();
    let mut program_words = Vec::new();
    let mut script_files = Vec::new();
    let mut inplace = false;
    let mut backup = false;
    let mut follows_links = false;
    let mut terminated = false;
    let mut index = 0usize;
    while index < arguments.len() {
        let arg = arguments[index].as_str();
        if arg == "-" || !arg.starts_with('-') {
            break;
        }
        index += 1;
        if arg == "--" {
            terminated = true;
            break;
        }
        if SED_INERT_LONG_OPTIONS.contains(&arg) {
            continue;
        }
        if arg == "--follow-symlinks" {
            follows_links = true;
            continue;
        }
        let (name, has_eq, val) = match arg.split_once('=') {
            Some((n, v)) => (n, true, v),
            None => (arg, false, ""),
        };
        if name == "--in-place" {
            inplace = true;
            backup = backup || !val.is_empty();
            continue;
        }
        if matches!(name, "--expression" | "--file" | "--line-length") {
            let mut word = index - 1;
            let value = if has_eq {
                val
            } else {
                if index == arguments.len() {
                    return None;
                }
                word = index;
                let v = arguments[index].as_str();
                index += 1;
                v
            };
            if name == "--expression" {
                programs.push(value.to_owned());
                program_words.push(word);
            } else if name == "--file" {
                script_files.push(value.to_owned());
            }
            continue;
        }
        if arg.starts_with("--") {
            return None;
        }
        let chars: Vec<char> = arg.chars().collect();
        let mut position = 1usize;
        while position < chars.len() {
            let flag = chars[position];
            position += 1;
            if matches!(flag, 'e' | 'f' | 'l') {
                let mut value: String = chars[position..].iter().collect();
                let mut word = index - 1;
                if value.is_empty() {
                    if index == arguments.len() {
                        return None;
                    }
                    value = arguments[index].clone();
                    word = index;
                    index += 1;
                }
                if flag == 'e' {
                    programs.push(value);
                    program_words.push(word);
                } else if flag == 'f' {
                    script_files.push(value);
                }
                break;
            }
            if flag == 'i' {
                inplace = true;
                backup = backup || position < chars.len();
                break;
            }
            if !"nrsuzEb".contains(flag) {
                return None;
            }
        }
    }
    let mut scanned = if terminated {
        index - 1
    } else {
        arguments.len()
    };
    let mut operands = arguments[index..].to_vec();
    if !terminated {
        let end = operands
            .iter()
            .skip(1)
            .position(|w| w == "--")
            .map_or(operands.len(), |p| p + 1);
        if operands[1..end]
            .iter()
            .any(|w| w.starts_with('-') && w != "-")
        {
            return None;
        }
        scanned = index + end;
    }
    if programs.is_empty() && script_files.is_empty() {
        if operands.is_empty() {
            return None;
        }
        programs.push(operands.remove(0));
        program_words.push(index);
    }
    Some(SedInvocation {
        programs,
        program_words,
        script_files,
        operands,
        inplace,
        backup,
        follows_links,
        scanned,
    })
}

pub fn literal_sed_effects(
    arguments: &[String],
    shapes: &[WordShape],
) -> Option<(bool, Vec<String>)> {
    let inv = sed_invocation(arguments)?;
    if !inv.script_files.is_empty()
        || inv.backup
        || inv.follows_links
        || (inv.inplace && inv.operands.is_empty())
        || inv
            .program_words
            .iter()
            .any(|&w| shapes.get(w).is_some_and(|s| s.computed))
        || shapes.iter().take(inv.scanned).any(|s| s.hidden)
        || !inv.programs.iter().all(|p| literal_sed_script(p))
    {
        return None;
    }
    Some((inv.inplace, inv.operands))
}

fn sed_written_paths(inv: &SedInvocation) -> Vec<String> {
    let mut paths = if inv.inplace {
        inv.operands.clone()
    } else {
        Vec::new()
    };
    for program in &inv.programs {
        if let Some(cmds) = sed_script_commands(program) {
            for (_, out) in cmds {
                if let Some(file) = out {
                    if !SED_NON_FILE_OUTPUTS.contains(&file.as_str()) {
                        paths.push(file);
                    }
                }
            }
        }
    }
    paths
}

fn perl_one_liner(args: &[String]) -> Option<(bool, Vec<String>, Vec<String>)> {
    let mut inplace = false;
    let mut code = Vec::new();
    let mut index = 0usize;
    while index < args.len() && args[index].starts_with('-') && args[index] != "-" {
        let arg = args[index].as_str();
        index += 1;
        if arg == "--" {
            break;
        }
        let chars: Vec<char> = arg.chars().collect();
        let mut position = 1usize;
        while position < chars.len() {
            let sw = chars[position];
            position += 1;
            if matches!(sw, 'e' | 'E') {
                if position < chars.len() {
                    code.push(chars[position..].iter().collect());
                } else if index < args.len() {
                    code.push(args[index].clone());
                    index += 1;
                } else {
                    return None;
                }
                break;
            }
            if matches!(sw, 'M' | 'm' | 'F' | 'i')
                || (sw == '0' && chars.get(position) == Some(&'x') && position + 1 < chars.len())
            {
                if (matches!(sw, 'M' | 'm' | 'F') && position == chars.len())
                    || (matches!(sw, 'F' | 'i')
                        && chars[position..].iter().any(|c| c.is_whitespace()))
                {
                    return None;
                }
                if sw == 'i' {
                    inplace = true;
                }
                break;
            }
            if sw == 'I' {
                if position == chars.len() {
                    if index == args.len() {
                        return None;
                    }
                    index += 1;
                }
                break;
            }
            if matches!(sw, 'l' | '0') {
                while position < chars.len() && ('0'..='7').contains(&chars[position]) {
                    position += 1;
                }
            } else if !PERL_FLAG_SWITCHES.contains(sw) {
                return None;
            }
        }
    }
    let mut operands = args[index..].to_vec();
    if code.is_empty() {
        if operands.is_empty() {
            return None;
        }
        operands.remove(0);
    }
    Some((inplace, operands, code))
}

fn sd_invocation(args: &[String]) -> Option<(Vec<String>, Vec<String>, bool)> {
    let mut positionals = Vec::new();
    let mut writes = true;
    let mut options = true;
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        index += 1;
        if options && arg == "--" {
            options = false;
        } else if options && arg.starts_with("--") {
            let (option, has_eq) = match arg.split_once('=') {
                Some((o, _)) => (o, true),
                None => (arg, false),
            };
            if matches!(option, "--max-replacements" | "--flags") {
                if !has_eq {
                    if index >= args.len() {
                        return None;
                    }
                    index += 1;
                }
            } else if matches!(option, "--preview" | "--help" | "--version") && !has_eq {
                writes = false;
            } else if option != "--fixed-strings" || has_eq {
                return None;
            }
        } else if options && arg.starts_with('-') && arg != "-" {
            let chars: Vec<char> = arg.chars().collect();
            let mut position = 1usize;
            while position < chars.len() {
                let flag = chars[position];
                position += 1;
                if matches!(flag, 'n' | 'f') {
                    if position == chars.len() {
                        if index >= args.len() {
                            return None;
                        }
                        index += 1;
                    }
                    break;
                }
                if matches!(flag, 'p' | 'h' | 'V') {
                    writes = false;
                } else if flag != 'F' {
                    return None;
                }
            }
        } else {
            positionals.push(arg.to_owned());
        }
    }
    if positionals.len() < 2 {
        writes = false;
    }
    let prog = positionals.iter().take(2).cloned().collect();
    let files = positionals.into_iter().skip(2).collect();
    Some((prog, files, writes))
}

fn awk_inplace_operands(args: &[String]) -> Option<Vec<String>> {
    let mut inplace = false;
    let mut program_via_option = false;
    let mut operands = Vec::new();
    let mut i = 0usize;
    let n = args.len();
    while i < n {
        let word = args[i].as_str();
        if word == "--" {
            operands.extend_from_slice(&args[i + 1..]);
            break;
        }
        if let Some(long_body) = word.strip_prefix("--") {
            let (name, has_eq, mut val) = match long_body.split_once('=') {
                Some((nm, v)) => (nm, true, v),
                None => (long_body, false, ""),
            };
            if matches!(
                name,
                "include" | "load" | "assign" | "field-separator" | "file" | "exec" | "source"
            ) {
                if !has_eq {
                    i += 1;
                    val = args.get(i).map(String::as_str).unwrap_or("");
                }
                if name == "include" && posix_basename(val).contains("inplace") {
                    inplace = true;
                }
                if matches!(name, "file" | "exec" | "source") {
                    program_via_option = true;
                }
            }
            i += 1;
            continue;
        }
        if word.starts_with('-') && word != "-" {
            let mut chars = word[1..].chars();
            if let Some(letter) = chars.next() {
                let rest: &str = chars.as_str();
                if AWK_VALUE_OPTS.contains(letter) {
                    let val = if !rest.is_empty() {
                        rest
                    } else {
                        i += 1;
                        args.get(i).map(String::as_str).unwrap_or("")
                    };
                    if letter == 'i' && posix_basename(val).contains("inplace") {
                        inplace = true;
                    }
                    if AWK_PROGRAM_OPTS.contains(letter) {
                        program_via_option = true;
                    }
                }
            }
            i += 1;
            continue;
        }
        operands.push(word.to_owned());
        i += 1;
    }
    if !inplace {
        return None;
    }
    if !operands.is_empty() && !program_via_option {
        operands.remove(0);
    }
    Some(
        operands
            .into_iter()
            .filter(|w| !awk_var_assign_re().is_match(w))
            .collect(),
    )
}

fn static_writer_operands(args: &[String], flags: &HashSet<&str>) -> Option<Vec<String>> {
    let mut operands = Vec::new();
    let mut options = true;
    for word in args {
        if options && word == "--" {
            if !operands.is_empty() {
                return None;
            }
            options = false;
        } else if options && word.starts_with('-') {
            if !operands.is_empty() || !flags.contains(word.as_str()) {
                return None;
            }
        } else {
            operands.push(word.clone());
        }
    }
    Some(operands)
}

fn single_writer_option(
    args: &[String],
    short: &str,
    long: &str,
    flags: &HashSet<&str>,
) -> Option<(String, Vec<String>)> {
    let mut value: Option<String> = None;
    let mut operands = Vec::new();
    let mut index = 0usize;
    let long_eq = format!("{long}=");
    while index < args.len() {
        let word = args[index].as_str();
        if !operands.is_empty() && word.starts_with('-') {
            return None;
        }
        if word == "--" {
            operands.extend_from_slice(&args[index + 1..]);
            break;
        }
        if word == short || word == long {
            index += 1;
            if value.is_some() || index >= args.len() {
                return None;
            }
            value = Some(args[index].clone());
        } else if let Some(v) = word.strip_prefix(&long_eq) {
            if value.is_some() {
                return None;
            }
            value = Some(v.to_owned());
        } else if word.starts_with(short) && word.len() > short.len() {
            if value.is_some() {
                return None;
            }
            value = Some(word[short.len()..].to_owned());
        } else if word.starts_with('-') {
            if !flags.contains(word) {
                return None;
            }
        } else {
            operands.push(word.to_owned());
        }
        index += 1;
    }
    value.map(|v| (v, operands))
}

fn find_parts(args: &[String]) -> Option<(Vec<String>, Vec<String>, bool)> {
    let mut index = 0usize;
    let mut follows_links = false;
    while index < args.len() {
        let arg = args[index].as_str();
        if matches!(arg, "-H" | "-L" | "-P") {
            follows_links = arg == "-L";
            index += 1;
        } else if find_opt_o_re().is_match(arg) {
            index += 1;
        } else if arg == "-D" && index + 1 < args.len() {
            index += 2;
        } else if arg == "--" {
            index += 1;
            break;
        } else {
            break;
        }
    }
    let mut roots = Vec::new();
    while index < args.len()
        && !args[index].starts_with('-')
        && !matches!(args[index].as_str(), "!" | "(")
    {
        roots.push(args[index].clone());
        index += 1;
    }
    if roots.is_empty() && index < args.len() && args[index].starts_with("-O") {
        return None;
    }
    if roots.is_empty() {
        roots.push(".".into());
    }
    Some((roots, args[index..].to_vec(), follows_links))
}

fn find_write_rows(expression: &[String]) -> (Vec<(usize, usize)>, bool) {
    const VALUES: &[&str] = &[
        "-name",
        "-iname",
        "-path",
        "-ipath",
        "-wholename",
        "-iwholename",
        "-lname",
        "-ilname",
        "-regex",
        "-iregex",
        "-type",
        "-xtype",
        "-user",
        "-uid",
        "-group",
        "-gid",
        "-perm",
        "-size",
        "-links",
        "-inum",
        "-samefile",
        "-newer",
        "-anewer",
        "-cnewer",
        "-atime",
        "-mtime",
        "-ctime",
        "-amin",
        "-mmin",
        "-cmin",
        "-maxdepth",
        "-mindepth",
        "-regextype",
        "-fstype",
        "-printf",
        "-used",
        "-context",
    ];
    let mut rows = Vec::new();
    let mut index = 0usize;
    let mut follows_links = false;
    while index < expression.len() {
        let arg = expression[index].as_str();
        if arg == "-follow" {
            follows_links = true;
            index += 1;
        } else if matches!(arg, "-exec" | "-execdir" | "-ok" | "-okdir") {
            let mut end = index + 1;
            while end < expression.len() && !matches!(expression[end].as_str(), ";" | "+") {
                end += 1;
            }
            rows.push((index, end));
            index = end + 1;
        } else if matches!(arg, "-fprint" | "-fprint0" | "-fls" | "-fprintf") {
            let span = if arg == "-fprintf" { 3 } else { 2 };
            rows.push((index, expression.len().min(index + span)));
            index += span;
        } else if arg == "-delete" {
            rows.push((index, index + 1));
            index += 1;
        } else {
            index += if VALUES.contains(&arg) || find_newer_re().is_match(arg) {
                2
            } else {
                1
            };
        }
    }
    (rows, follows_links)
}

pub fn command_segment_formatter_writes(source: &str) -> Option<(bool, Vec<String>, bool, bool)> {
    let mut words = command_segment_words(source).ok()?;
    while !words.is_empty() && env_assignment_guard_re().is_match(&words[0]) {
        words.remove(0);
    }
    let unwrapped = unwrap_command_parts(&words);
    if unwrapped.is_empty() || posix_basename(&unwrapped[0]) != "ruff" {
        return None;
    }
    if unwrapped.len() < 2 || !matches!(unwrapped[1].as_str(), "format" | "check") {
        return Some((true, Vec::new(), false, false));
    }
    let verb = unwrapped[1].as_str();
    let args = &unwrapped[2..];
    let mut flags: HashSet<&str> = [
        "--no-cache",
        "--isolated",
        "--force-exclude",
        "-q",
        "--quiet",
        "-v",
        "--verbose",
        "--respect-gitignore",
        "--no-respect-gitignore",
    ]
    .into_iter()
    .collect();
    if verb == "format" {
        flags.extend(["--check", "--diff"]);
    } else {
        flags.extend([
            "--fix",
            "--no-fix",
            "--fix-only",
            "--unsafe-fixes",
            "--no-unsafe-fixes",
            "--diff",
        ]);
    }
    let targets = static_writer_operands(args, &flags);
    let complete = words == unwrapped
        && targets.is_some()
        && !shell_source_has_expansion(source, true)
        && !has_unquoted_shell_metachars(source);
    if !complete {
        return Some((true, Vec::new(), false, false));
    }
    let targets = targets.expect("checked");
    let options = match args.iter().position(|a| a == "--") {
        Some(pos) => &args[..pos],
        None => args,
    };
    let (writes, owned) = if verb == "format" {
        let w = !options
            .iter()
            .any(|a| matches!(a.as_str(), "--check" | "--diff"));
        (w, w)
    } else {
        let w = !options
            .iter()
            .any(|a| matches!(a.as_str(), "--no-fix" | "--diff"));
        let o = w
            && options
                .iter()
                .any(|a| matches!(a.as_str(), "--fix" | "--fix-only"));
        (w, o)
    };
    let has_targets = !targets.is_empty();
    Some((writes, targets, has_targets, owned))
}

pub fn command_segment_targets(source: &str) -> CommandTargets {
    let outputs = command_segment_output_targets(source);
    let mut words = outputs.words.clone();
    let redirects = outputs.targets.clone();
    while !words.is_empty() && env_assignment_guard_re().is_match(&words[0]) {
        words.remove(0);
    }
    let words = unwrap_command_parts(&words);
    if words.is_empty() {
        return CommandTargets {
            words: Vec::new(),
            targets: redirects,
            complete: true,
            program_text: Vec::new(),
            word_indices: Vec::new(),
        };
    }
    let base = posix_basename(&words[0]);
    let args = &words[1..];
    let mut targets = redirects;
    let complete = outputs.complete && !shell_source_has_expansion(source, true);

    let uncertain = |words: &[String], targets: &[String], args: &[String]| {
        let mut combined: Vec<String> = targets.to_vec();
        for arg in args {
            if !arg.starts_with('-') {
                combined.push(arg.clone());
            } else if arg.starts_with("--") {
                if let Some((_, v)) = arg.split_once('=') {
                    combined.push(v.to_owned());
                }
            }
        }
        CommandTargets {
            words: words.to_vec(),
            targets: dedupe_order(combined),
            complete: false,
            program_text: Vec::new(),
            word_indices: Vec::new(),
        }
    };

    if matches!(base, "touch" | "tee" | "mkdir") {
        let flags: HashSet<&str> = match base {
            "touch" => ["-a", "-c", "-m", "--no-create"].into_iter().collect(),
            "tee" => ["-a", "-i", "--append", "--ignore-interrupts"]
                .into_iter()
                .collect(),
            _ => ["-p", "--parents", "-v", "--verbose"].into_iter().collect(),
        };
        let Some(operands) = static_writer_operands(args, &flags) else {
            return uncertain(&words, &targets, args);
        };
        targets.extend(operands);
        return CommandTargets {
            words,
            targets,
            complete,
            program_text: Vec::new(),
            word_indices: Vec::new(),
        };
    }

    if base == "truncate" {
        let flags: HashSet<&str> = ["-c", "--no-create"].into_iter().collect();
        let Some((_, operands)) = single_writer_option(args, "-s", "--size", &flags) else {
            return uncertain(&words, &targets, args);
        };
        targets.extend(operands);
        return CommandTargets {
            words,
            targets,
            complete,
            program_text: Vec::new(),
            word_indices: Vec::new(),
        };
    }

    if base == "sort" {
        const SHORT_VALUES: &str = "okStT";
        const SHORT_FLAGS: &str = "bdfgiMhnRrsuVzcmC";
        const LONG_VALUES: &[&str] = &[
            "--output",
            "--key",
            "--field-separator",
            "--buffer-size",
            "--temporary-directory",
            "--batch-size",
            "--parallel",
            "--compress-program",
            "--random-source",
            "--files0-from",
            "--sort",
        ];
        const LONG_FLAGS: &[&str] = &[
            "--reverse",
            "--numeric-sort",
            "--general-numeric-sort",
            "--human-numeric-sort",
            "--month-sort",
            "--version-sort",
            "--random-sort",
            "--ignore-leading-blanks",
            "--dictionary-order",
            "--ignore-case",
            "--ignore-nonprinting",
            "--stable",
            "--unique",
            "--zero-terminated",
            "--merge",
            "--check",
            "--help",
            "--version",
            "--debug",
        ];
        let mut index = 0usize;
        while index < args.len() {
            let arg = args[index].as_str();
            index += 1;
            if arg == "--" {
                break;
            }
            if arg.starts_with("--") {
                let (option, has_eq, val) = match arg.split_once('=') {
                    Some((o, v)) => (o, true, v),
                    None => (arg, false, ""),
                };
                if LONG_VALUES.contains(&option) {
                    let value = if has_eq {
                        val
                    } else {
                        if index >= args.len() {
                            return uncertain(&words, &targets, args);
                        }
                        let v = args[index].as_str();
                        index += 1;
                        v
                    };
                    if matches!(option, "--output" | "--temporary-directory") {
                        targets.push(value.to_owned());
                    }
                    if matches!(
                        option,
                        "--compress-program" | "--random-source" | "--files0-from"
                    ) {
                        return uncertain(&words, &targets, args);
                    }
                } else if !LONG_FLAGS.contains(&option) || has_eq {
                    return uncertain(&words, &targets, args);
                }
            } else if arg.starts_with('-') && arg != "-" {
                let chars: Vec<char> = arg.chars().collect();
                let mut position = 1usize;
                while position < chars.len() {
                    let flag = chars[position];
                    position += 1;
                    if SHORT_VALUES.contains(flag) {
                        let mut value: String = chars[position..].iter().collect();
                        if value.is_empty() {
                            if index >= args.len() {
                                return uncertain(&words, &targets, args);
                            }
                            value = args[index].clone();
                            index += 1;
                        }
                        if matches!(flag, 'o' | 'T') {
                            targets.push(value);
                        }
                        break;
                    }
                    if !SHORT_FLAGS.contains(flag) {
                        return uncertain(&words, &targets, args);
                    }
                }
            }
        }
        return CommandTargets {
            words,
            targets,
            complete,
            program_text: Vec::new(),
            word_indices: Vec::new(),
        };
    }

    if matches!(base, "cp" | "mv") {
        let mut operands: Vec<String> = Vec::new();
        let mut destination: Option<String> = None;
        let mut index = 0usize;
        let mut options = true;
        let short_flags = if base == "cp" {
            "abdfHilLnprRsTuvxP"
        } else {
            "bfinTuv"
        };
        let mut long_flags: HashSet<&str> = [
            "--force",
            "--interactive",
            "--no-clobber",
            "--verbose",
            "--no-target-directory",
            "--backup",
            "--update",
            "--help",
            "--version",
        ]
        .into_iter()
        .collect();
        if base == "cp" {
            long_flags.extend([
                "--archive",
                "--recursive",
                "--dereference",
                "--no-dereference",
                "--preserve",
                "--parents",
                "--link",
                "--symbolic-link",
                "--one-file-system",
                "--remove-destination",
                "--copy-contents",
            ]);
        }
        while index < args.len() {
            let arg = args[index].as_str();
            index += 1;
            if options && arg == "--" {
                options = false;
            } else if options && arg.starts_with("--") {
                let (option, has_eq, val) = match arg.split_once('=') {
                    Some((o, v)) => (o, true, v),
                    None => (arg, false, ""),
                };
                if matches!(option, "--target-directory" | "--suffix") {
                    let value = if has_eq {
                        val
                    } else {
                        if index >= args.len() {
                            return uncertain(&words, &targets, args);
                        }
                        let v = args[index].as_str();
                        index += 1;
                        v
                    };
                    if option == "--target-directory" {
                        destination = Some(value.to_owned());
                    }
                } else if !long_flags.contains(option)
                    && !matches!(option, "--reflink" | "--sparse" | "--no-preserve")
                {
                    return uncertain(&words, &targets, args);
                }
            } else if options && arg.starts_with('-') && arg != "-" {
                let chars: Vec<char> = arg.chars().collect();
                let mut position = 1usize;
                while position < chars.len() {
                    let flag = chars[position];
                    position += 1;
                    if matches!(flag, 't' | 'S') {
                        let mut value: String = chars[position..].iter().collect();
                        if value.is_empty() {
                            if index >= args.len() {
                                return uncertain(&words, &targets, args);
                            }
                            value = args[index].clone();
                            index += 1;
                        }
                        if flag == 't' {
                            destination = Some(value);
                        }
                        break;
                    }
                    if !short_flags.contains(flag) {
                        return uncertain(&words, &targets, args);
                    }
                }
            } else {
                operands.push(arg.to_owned());
            }
        }
        let dest = match destination {
            Some(d) => d,
            None => {
                if operands.len() < 2 {
                    return uncertain(&words, &targets, args);
                }
                operands.pop().expect("len >= 2")
            }
        };
        targets.push(dest);
        if base == "mv" {
            targets.extend(operands);
        }
        return CommandTargets {
            words,
            targets,
            complete,
            program_text: Vec::new(),
            word_indices: Vec::new(),
        };
    }

    if base == "sed" {
        let Some(inv) = sed_invocation(args) else {
            return uncertain(&words, &targets, args);
        };
        targets.extend(sed_written_paths(&inv));
        let all_shapes = command_segment_word_shapes(source).unwrap_or_default();
        let aligned: Vec<WordShape> = outputs
            .word_indices
            .iter()
            .filter_map(|&idx| all_shapes.get(idx).copied())
            .collect();
        let skip = outputs.words.len().saturating_sub(args.len());
        let arg_shapes = if skip <= aligned.len() {
            &aligned[skip..]
        } else {
            &[]
        };
        let proven = literal_sed_effects(args, arg_shapes).is_some();
        if !proven {
            targets.extend(inv.operands.iter().cloned());
            targets.extend(inv.script_files.iter().cloned());
        }
        return CommandTargets {
            words,
            targets: dedupe_order(targets),
            complete: complete && proven,
            program_text: inv.programs,
            word_indices: Vec::new(),
        };
    }

    if base == "perl" {
        if let Some((inplace, operands, code)) = perl_one_liner(args) {
            if inplace {
                targets.extend(operands);
            }
            return CommandTargets {
                words,
                targets,
                complete: false,
                program_text: code,
                word_indices: Vec::new(),
            };
        }
    }

    if base == "sd" {
        let Some((program, files, writes)) = sd_invocation(args) else {
            return uncertain(&words, &targets, args);
        };
        if writes {
            targets.extend(files);
        }
        return CommandTargets {
            words,
            targets,
            complete,
            program_text: program,
            word_indices: Vec::new(),
        };
    }

    if base.ends_with("awk") {
        if let Some(files) = awk_inplace_operands(args) {
            targets.extend(files);
        }
        return CommandTargets {
            words,
            targets,
            complete,
            program_text: Vec::new(),
            word_indices: Vec::new(),
        };
    }

    if base == "env" && !args.is_empty() {
        return CommandTargets {
            words,
            targets,
            complete: false,
            program_text: Vec::new(),
            word_indices: Vec::new(),
        };
    }

    if base == "find" {
        let Some((roots, expression, _)) = find_parts(args) else {
            return uncertain(&words, &targets, args);
        };
        let (rows, _) = find_write_rows(&expression);
        if !rows.is_empty() {
            targets.extend(roots);
            let mut program_text = Vec::new();
            for (idx, end) in rows {
                let arg = expression[idx].as_str();
                if matches!(arg, "-fprint" | "-fprint0" | "-fprintf" | "-fls")
                    && idx + 1 < expression.len()
                {
                    targets.push(expression[idx + 1].clone());
                }
                if matches!(arg, "-exec" | "-execdir" | "-ok" | "-okdir") {
                    let sub_cmd = shlex_join(&expression[idx + 1..end]);
                    let nested = command_segment_targets(&sub_cmd);
                    targets.extend(nested.targets.iter().filter(|p| !p.contains("{}")).cloned());
                    program_text.extend(nested.program_text.iter().cloned());
                    if !nested.complete && idx + 2 <= end {
                        for p in &expression[idx + 2..end] {
                            if !p.starts_with('-')
                                && !p.contains("{}")
                                && !nested.program_text.contains(p)
                            {
                                targets.push(p.clone());
                            }
                        }
                    }
                }
            }
            return CommandTargets {
                words,
                targets: dedupe_order(targets),
                complete,
                program_text,
                word_indices: Vec::new(),
            };
        }
        return CommandTargets {
            words,
            targets,
            complete,
            program_text: Vec::new(),
            word_indices: Vec::new(),
        };
    }

    match base {
        "rm" | "rmdir" | "unlink" | "touch" | "chmod" | "chown" | "chgrp" | "patch" | "gunzip" => {
            targets.extend(args.iter().filter(|a| !a.starts_with('-')).cloned());
        }
        "cp" | "mv" | "install" => {
            if let Some(last) = args.iter().rev().find(|a| !a.starts_with('-')) {
                targets.push(last.clone());
            }
        }
        "tar" | "unzip" => {
            return CommandTargets {
                words,
                targets,
                complete: false,
                program_text: Vec::new(),
                word_indices: Vec::new(),
            };
        }
        _ => {
            if !is_readonly_command(base) {
                return CommandTargets {
                    words,
                    targets,
                    complete: false,
                    program_text: Vec::new(),
                    word_indices: Vec::new(),
                };
            }
        }
    }

    CommandTargets {
        words,
        targets,
        complete,
        program_text: Vec::new(),
        word_indices: Vec::new(),
    }
}

pub fn command_segment_literal_targets(source: &str, shell_outputs_only: bool) -> Vec<String> {
    let parsed = command_segment_targets(source);
    let Ok(words) = shell_words(source, true, true) else {
        return Vec::new();
    };
    let redirected: HashSet<usize> = words
        .iter()
        .enumerate()
        .filter_map(|(index, word)| {
            (matches!(word.text.as_str(), ">" | ">>" | "<>")
                && &source[word.start..word.end] == word.text.as_str())
            .then_some(index + 1)
        })
        .collect();
    let embedding: HashSet<&str> = parsed.program_text.iter().map(String::as_str).collect();
    let mut result: BTreeSet<String> = BTreeSet::new();
    let mut operand_paths: BTreeSet<String> = BTreeSet::new();
    for target in &parsed.targets {
        let origins: Vec<usize> = words
            .iter()
            .enumerate()
            .filter_map(|(idx, w)| {
                let matches_word = w.text == *target
                    || ((w.text.starts_with('-') || embedding.contains(w.text.as_str()))
                        && w.text.ends_with(target.as_str()));
                matches_word.then_some(idx)
            })
            .collect();
        let mut produced: BTreeSet<String> = BTreeSet::new();
        if origins.is_empty() {
            if target == "." {
                produced.insert(target.clone());
            }
        } else if origins.iter().any(|&idx| {
            !shell_source_has_expansion(&source[words[idx].start..words[idx].end], true)
        }) {
            produced.insert(target.clone());
        } else {
            for &idx in &origins {
                let w = &words[idx];
                let (prefix, expanded) =
                    shell_expansion_prefix(&source[w.start..w.end], true, false);
                if expanded {
                    let drop_chars = w
                        .text
                        .chars()
                        .count()
                        .saturating_sub(target.chars().count());
                    let target_prefix: String = prefix.chars().skip(drop_chars).collect();
                    let parent = posix_dirname(&target_prefix);
                    if !parent.is_empty() {
                        produced.insert(parent);
                    }
                }
            }
        }
        result.extend(produced.iter().cloned());
        if origins.is_empty() || !origins.iter().all(|idx| redirected.contains(idx)) {
            operand_paths.extend(produced);
        }
    }
    if shell_outputs_only {
        result.difference(&operand_paths).cloned().collect()
    } else {
        result.into_iter().collect()
    }
}

pub fn extract_write_targets(command: &str, _cwd: &str) -> Option<BTreeSet<String>> {
    if command.trim().is_empty() {
        return Some(BTreeSet::new());
    }
    let mut targets = BTreeSet::new();
    for segment in split_pipeline(command) {
        let parsed = command_segment_targets(&segment);
        if !parsed.words.is_empty() && posix_basename(&parsed.words[0]) == "git" {
            if classify_git_invocation(&parsed.words[1..], false) != Some("readonly")
                || shell_source_has_expansion(&segment, true)
            {
                return None;
            }
        } else if !parsed.complete {
            return None;
        }
        targets.extend(parsed.targets);
    }
    Some(targets)
}

pub fn filter_changes_by_targets(
    changes: &[Value],
    write_targets: Option<&[String]>,
) -> Vec<Value> {
    let Some(write_targets) = write_targets else {
        return changes.to_vec();
    };
    if write_targets.is_empty() {
        return Vec::new();
    }
    let mut normalized: HashSet<String> = HashSet::new();
    let mut dir_prefixes: Vec<String> = Vec::new();
    for raw_t in write_targets {
        let t = raw_t.trim_matches(['"', '\'']);
        if Path::new(t).is_absolute() {
            normalized.insert(t.to_owned());
        } else {
            normalized.insert(posix_normpath(t));
        }
        if t.ends_with('/') {
            dir_prefixes.push(format!("{}/", posix_normpath(t)));
        }
        dir_prefixes.push(format!("{}/", posix_normpath(t)));
    }
    let mut filtered = Vec::new();
    for ch in changes {
        let rel = ch.get("rel_path").and_then(Value::as_str).unwrap_or("");
        let norm_rel = posix_normpath(rel);
        if normalized.contains(&norm_rel)
            || dir_prefixes.iter().any(|dp| norm_rel.starts_with(dp))
            || write_targets
                .iter()
                .any(|t| t.contains('*') && fnmatchcase(&norm_rel, t))
        {
            filtered.push(ch.clone());
        }
    }
    filtered
}

pub fn command_checkout_mutation(command: &str, cwd: &str) -> bool {
    if command.trim().is_empty() {
        return false;
    }
    if extract_write_targets(command, cwd).is_some_and(|t| !t.is_empty()) {
        return true;
    }
    if sed_inplace_re().is_match(command) || awk_inplace_re().is_match(command) {
        return true;
    }
    for raw_seg in split_pipeline(command) {
        let segment = raw_seg.trim();
        if segment.is_empty() {
            continue;
        }
        let words_sw = shell_words(segment, false, false).unwrap_or_default();
        let all_words: Vec<String> = words_sw.into_iter().map(|w| w.text).collect();
        let mut idx = 0usize;
        while idx < all_words.len() && env_assignment_guard_re().is_match(&all_words[idx]) {
            idx += 1;
        }
        let mut words = git_command_words(&all_words[idx..]);
        if words.is_empty() {
            words = unwrap_process_wrappers(&all_words[idx..]);
        }
        if words.is_empty() {
            continue;
        }
        let base = posix_basename(&words[0]);
        if base == "git" {
            if matches!(
                classify_git_invocation(&words[1..], false),
                Some("safe_write" | "tree_destroying")
            ) {
                return true;
            }
            continue;
        }
        if let Some((writes, _, _, _)) = command_segment_formatter_writes(segment) {
            if writes {
                return true;
            }
            continue;
        }
        if base == "sort" {
            let parsed = command_segment_targets(segment);
            if !parsed.targets.is_empty() || !parsed.complete {
                return true;
            }
        }
        if is_readonly_command(base) {
            continue;
        }
    }
    false
}

fn pytest_arguments(parts: &[String]) -> Option<&[String]> {
    if parts.is_empty() {
        return None;
    }
    let base = posix_basename(&parts[0]);
    if PYTEST_PROGRAMS.contains(&base) {
        return Some(&parts[1..]);
    }
    if !python_program_re().is_match(base) {
        return None;
    }
    let mut index = 1usize;
    while index < parts.len() {
        let arg = parts[index].as_str();
        if matches!(arg, "-u" | "-s" | "-q" | "-B") {
            index += 1;
            continue;
        }
        if arg == "-m" && index + 1 < parts.len() && parts[index + 1] == "pytest" {
            return Some(&parts[index + 2..]);
        }
        return None;
    }
    None
}

fn pytest_arguments_disable_outputs(arguments: &[String]) -> bool {
    let mut cache_disabled = false;
    let mut index = 0usize;
    while index < arguments.len() {
        let arg = arguments[index].as_str();
        if arg == "-p" {
            if index + 1 >= arguments.len() {
                return false;
            }
            let plugin = arguments[index + 1].as_str();
            if !plugin.starts_with("no:") {
                return false;
            }
            cache_disabled |= plugin == PYTEST_DISABLED_CACHE;
            index += 2;
            continue;
        }
        if let Some(plugin) = arg.strip_prefix("-p") {
            if !plugin.starts_with("no:") {
                return false;
            }
            cache_disabled |= plugin == PYTEST_DISABLED_CACHE;
            index += 1;
            continue;
        }
        if arg == "-o" || (arg.starts_with("-o") && arg.len() > 2) {
            return false;
        }
        if PYTEST_OUTPUT_OPTIONS.iter().any(|&opt| {
            arg == opt || (arg.starts_with(opt) && arg.as_bytes().get(opt.len()) == Some(&b'='))
        }) {
            return false;
        }
        index += 1;
    }
    cache_disabled
}

fn pytest_has_no_bytecode(env_values: &HashMap<String, String>) -> bool {
    env_values.get("PYTHONDONTWRITEBYTECODE").is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

pub fn command_effect_verdict(command: &str, allow_read_only_test_run: bool) -> &'static str {
    if command.trim().is_empty() {
        return "read-only";
    }
    let cmd = command.trim();
    if allow_read_only_test_run {
        if command_segment_executes_substitution(cmd) {
            return "writes";
        }
    } else if shell_source_has_expansion(cmd, false) {
        return "writes";
    }
    if has_file_redirect_raw(cmd) {
        return "writes";
    }
    if sed_inplace_re().is_match(cmd) || awk_inplace_re().is_match(cmd) {
        return "writes";
    }

    let mut verdict = "read-only";
    for raw_seg in split_pipeline(cmd) {
        let mut seg = raw_seg;
        if seg.is_empty() {
            continue;
        }
        let mut env_values: HashMap<String, String> = HashMap::new();
        while let Some(caps) = leading_env_re().captures(&seg) {
            let k = caps.get(1).expect("k").as_str().to_owned();
            let v = caps.get(2).expect("v").as_str().to_owned();
            let end = caps.get(0).expect("full").end();
            env_values.insert(k, v);
            seg = seg[end..].to_owned();
        }
        let Ok(parts) = command_segment_words(&seg) else {
            return "writes";
        };
        if parts.is_empty() {
            continue;
        }
        let base = posix_basename(&parts[0]);
        if base == "env" && parts.len() > 1 {
            return "writes";
        }
        if base == "git" {
            let words: Vec<String> = shell_words(&seg, false, false)
                .unwrap_or_default()
                .into_iter()
                .map(|w| w.text)
                .collect();
            if classify_git_invocation(&words[1..], false) == Some("readonly")
                && !seg.contains('$')
                && !seg.contains('`')
            {
                continue;
            }
            return "writes";
        }
        if base == "sd" {
            let parsed = command_segment_targets(&seg);
            if !parsed.targets.is_empty() || !parsed.complete {
                return "writes";
            }
            continue;
        }
        if matches!(base, "cd" | "pushd" | "popd") {
            continue;
        }
        if is_readonly_command(base) {
            continue;
        }
        if let Some(pytest_args) = pytest_arguments(&parts) {
            if !allow_read_only_test_run {
                return "writes";
            }
            if !pytest_arguments_disable_outputs(pytest_args) {
                verdict = "pytest-unsafe";
            } else if env_values.contains_key("PYTHONDONTWRITEBYTECODE") {
                if !pytest_has_no_bytecode(&env_values) {
                    verdict = "pytest-unsafe";
                }
            } else if verdict == "read-only" {
                verdict = "pytest";
            }
            continue;
        }
        return "writes";
    }
    verdict
}

pub fn readonly_command_verdict(command: &str) -> &'static str {
    command_effect_verdict(command, true)
}

pub fn run_command_requires_approval(command: &str) -> bool {
    readonly_command_verdict(command) == "writes"
}

pub fn is_destructive_command(command: &str) -> bool {
    if command.trim().is_empty() {
        return false;
    }
    command_effect_verdict(command, false) != "read-only"
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extract_write_targets_and_segment_targets_cover_redirects_tools_and_git() {
        assert_eq!(extract_write_targets("   ", "."), Some(BTreeSet::new()));

        let redir = extract_write_targets("echo hi > out.txt && cat a >> log.txt", ".").unwrap();
        assert!(redir.contains("out.txt"), "{redir:?}");
        assert!(redir.contains("log.txt"), "{redir:?}");

        let cp_mv = extract_write_targets("cp src.rs dst.rs && mv old.rs new.rs", ".").unwrap();
        assert!(cp_mv.contains("dst.rs"), "{cp_mv:?}");
        assert!(cp_mv.contains("new.rs"), "{cp_mv:?}");
        assert!(cp_mv.contains("old.rs"), "{cp_mv:?}");

        let touch_rm = extract_write_targets("touch a.txt && rm b.txt", ".").unwrap();
        assert!(touch_rm.contains("a.txt"), "{touch_rm:?}");
        assert!(touch_rm.contains("b.txt"), "{touch_rm:?}");

        // Read-only git command yields empty write targets, mutating git returns None (opaque)
        assert_eq!(
            extract_write_targets("git status --porcelain", "."),
            Some(BTreeSet::new())
        );
        assert_eq!(extract_write_targets("git reset --hard HEAD", "."), None);
        assert_eq!(extract_write_targets("git status $FLAG", "."), None);

        // Sed in-place and formatter writes
        let sed_in = command_segment_targets("sed -i 's/a/b/' file.rs");
        assert!(sed_in.complete);
        assert!(sed_in.targets.iter().any(|t| t == "file.rs"), "{sed_in:?}");

        let sed_ro = command_segment_targets("sed 's/a/b/' file.rs");
        assert!(sed_ro.complete);
        assert!(sed_ro.targets.is_empty(), "{sed_ro:?}");

        // Shell outputs only excludes command operands
        let only_out = command_segment_literal_targets("cp src.rs dst.rs > report.txt", true);
        assert_eq!(only_out, vec!["report.txt"]);
        let all_t = command_segment_literal_targets("cp src.rs dst.rs > report.txt", false);
        assert!(all_t.contains(&"dst.rs".to_owned()), "{all_t:?}");
        assert!(all_t.contains(&"report.txt".to_owned()), "{all_t:?}");
    }

    #[test]
    fn filter_changes_by_targets_matches_exact_dir_prefix_and_glob() {
        let changes = vec![
            json!({"rel_path": "src/a.rs"}),
            json!({"rel_path": "src/sub/b.rs"}),
            json!({"rel_path": "docs/readme.md"}),
            json!({"rel_path": "tests/c.rs"}),
        ];
        // None means unfiltered (opaque write set)
        assert_eq!(filter_changes_by_targets(&changes, None).len(), 4);
        // Empty slice means no targets matched
        assert!(filter_changes_by_targets(&changes, Some(&[])).is_empty());

        let targets = vec!["src/".to_owned(), "tests/*.rs".to_owned()];
        let kept = filter_changes_by_targets(&changes, Some(&targets));
        let paths: Vec<&str> = kept
            .iter()
            .filter_map(|v| v.get("rel_path").and_then(Value::as_str))
            .collect();
        assert_eq!(paths, vec!["src/a.rs", "src/sub/b.rs", "tests/c.rs"]);
    }

    #[test]
    fn command_effect_verdict_checkout_mutation_and_approval_boundaries() {
        // Pure read-only commands
        for cmd in [
            "",
            "ls -la",
            "cat README.md | head -n 10",
            "git status --porcelain | wc -l",
            "cd packages && pwd",
            "rg -n foo src/",
        ] {
            assert_eq!(command_effect_verdict(cmd, false), "read-only", "{cmd:?}");
            assert_eq!(readonly_command_verdict(cmd), "read-only", "{cmd:?}");
            assert!(!run_command_requires_approval(cmd), "{cmd:?}");
            assert!(!is_destructive_command(cmd), "{cmd:?}");
            assert!(!command_checkout_mutation(cmd, "."), "{cmd:?}");
        }

        // Write / mutating commands
        for cmd in [
            "echo hi > out.txt",
            "sed -i 's/a/b/' src/lib.rs",
            "git commit -m test",
            "git reset --hard HEAD",
            "env FOO=1 ls",
            "cargo build",
            "echo $(date)",
        ] {
            assert_eq!(command_effect_verdict(cmd, false), "writes", "{cmd:?}");
            assert!(is_destructive_command(cmd), "{cmd:?}");
        }
        assert!(run_command_requires_approval("echo hi > out.txt"));
        assert!(command_checkout_mutation("echo hi > out.txt", "."));
        assert!(command_checkout_mutation("sed -i 's/a/b/' a.txt", "."));
        assert!(command_checkout_mutation("git add a.txt", "."));

        // Pytest read-only test-run gate
        assert_eq!(
            command_effect_verdict("pytest -p no:cacheprovider tests/", true),
            "pytest"
        );
        assert_eq!(
            command_effect_verdict("pytest -p no:cacheprovider -o cache_dir=/tmp/c", true),
            "pytest-unsafe"
        );
        assert_eq!(
            command_effect_verdict("pytest tests/", true),
            "pytest-unsafe"
        );
        assert_eq!(
            command_effect_verdict("PYTHONDONTWRITEBYTECODE=0 pytest -p no:cacheprovider", true),
            "pytest-unsafe"
        );
        assert_eq!(
            command_effect_verdict("PYTHONDONTWRITEBYTECODE=1 pytest -p no:cacheprovider", true),
            "read-only"
        );
        assert_eq!(
            command_effect_verdict("pytest -p no:cacheprovider", false),
            "writes"
        );
    }

    #[test]
    fn formatter_writes_and_independent_runtime_command_classified_accurately() {
        let fmt_check = command_segment_formatter_writes("ruff format --check src/app.py");
        assert_eq!(
            fmt_check,
            Some((false, vec!["src/app.py".to_owned()], true, false))
        );
        let fmt_write = command_segment_formatter_writes("ruff format src/app.py");
        assert_eq!(
            fmt_write,
            Some((true, vec!["src/app.py".to_owned()], true, true))
        );
        let check_fix = command_segment_formatter_writes("ruff check --fix src/app.py");
        assert_eq!(
            check_fix,
            Some((true, vec!["src/app.py".to_owned()], true, true))
        );
        assert_eq!(command_segment_formatter_writes("rustfmt src/lib.rs"), None);
        assert!(independent_runtime_command("cargo test --lib"));
        assert!(independent_runtime_command(
            "FOO=1 python3.12 -c 'print(1)'"
        ));
        assert!(!independent_runtime_command("git --version"));
        assert!(!independent_runtime_command("rm -rf build"));
        assert!(!independent_runtime_command("echo $(date)"));
    }
}
