//! Pure-Rust port of the program-view unwrapper, runner grammar engine,
//! shell-source script extractor, and dangerous-command judge from
//! `packages/tofu-project/src`.

use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use crate::command_heredoc::{shell_command_operand, shell_input_source};
use crate::command_structure::{parse_shell_structure, ShellItem};
use crate::shell_lex::{
    env_assignment_guard_re, env_operand, make_runner_grammar, privilege_wrapper_parse,
    process_wrapper_operand, runner_options, RunnerGrammar, MAX_WRAPPER_DEPTH, PREFIX_KEYWORDS,
    PRIV_WRAPPERS, PROCESS_WRAPPERS,
};
use crate::shlex_compat::{posix_basename, shlex_quote, shlex_split};

pub const DANGEROUS_PATTERNS: &[&str] = &[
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

fn dangerous_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let combined = DANGEROUS_PATTERNS
            .iter()
            .map(|p| format!("(?:{p})"))
            .collect::<Vec<_>>()
            .join("|");
        Regex::new(&combined).expect("dangerous_re")
    })
}

fn windows_program_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\.(?:exe|com)\z").expect("win_suffix"))
}

fn drive_operand_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[A-Za-z]:").expect("drive_operand"))
}

fn recursive_short_option_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A-[A-Za-z]*R[A-Za-z]*\z").expect("recursive_short_option"))
}

fn ansi_c_numeric_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\A(?:x([0-9A-Fa-f]{1,2})|u([0-9A-Fa-f]{1,4})|U([0-9A-Fa-f]{1,8})|([0-7]{1,3})|c(.))",
        )
        .expect("ansi_c_numeric")
    })
}

// ── ANSI-C & literal word dequoting ─────────────────────────────────────

pub fn ansi_c_span(raw: &str, start_byte: usize, out: &mut String) -> Option<usize> {
    let bytes = raw.as_bytes();
    let mut index = start_byte + 2;
    while index < raw.len() {
        let ch = raw[index..].chars().next()?;
        if ch == '\'' {
            return Some(index + 1);
        }
        if ch != '\\' || index + 1 >= raw.len() {
            out.push(ch);
            index += ch.len_utf8();
            continue;
        }
        let escape = raw[index + 1..].chars().next()?;
        let mapped = match escape {
            'a' => Some('\x07'),
            'b' => Some('\x08'),
            'e' | 'E' => Some('\x1b'),
            'f' => Some('\x0c'),
            'n' => Some('\n'),
            'r' => Some('\r'),
            't' => Some('\t'),
            'v' => Some('\x0b'),
            '\\' => Some('\\'),
            '\'' => Some('\''),
            '"' => Some('"'),
            '?' => Some('?'),
            _ => None,
        };
        if let Some(m) = mapped {
            out.push(m);
            index += 1 + escape.len_utf8();
            continue;
        }
        let rest = &raw[index + 1..];
        if let Some(caps) = ansi_c_numeric_re().captures(rest) {
            let full_len = caps.get(0).map_or(0, |m| m.end());
            if let Some(ctrl) = caps.get(5) {
                let c = ctrl.as_str().chars().next()?;
                out.push(char::from_u32((c as u32) & 0x1f)?);
            } else if let Some(octal) = caps.get(4) {
                let code = u32::from_str_radix(octal.as_str(), 8).ok()?;
                out.push(char::from_u32(code & 0xff)?);
            } else {
                let hex_str = caps
                    .get(1)
                    .or_else(|| caps.get(2))
                    .or_else(|| caps.get(3))?
                    .as_str();
                let code = u32::from_str_radix(hex_str, 16).ok()?;
                if code > 0x10_FFFF {
                    return None;
                }
                // Python `chr(code)` allows surrogates; Rust `char` does not,
                // treat surrogate as unenumerable (None).
                let decoded = char::from_u32(code)?;
                out.push(decoded);
            }
            index += 1 + full_len;
            continue;
        }
        let _ = bytes;
        out.push('\\');
        out.push(escape);
        index += 1 + escape.len_utf8();
    }
    None
}

pub fn ansi_c_word(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut index = 0usize;
    while index < raw.len() {
        let rest = &raw[index..];
        if rest.starts_with("$'") {
            index = ansi_c_span(raw, index, &mut out)?;
            continue;
        }
        let ch = rest.chars().next()?;
        if ch == '\'' {
            let rel = raw[index + 1..].find('\'')?;
            out.push_str(&raw[index + 1..index + 1 + rel]);
            index = index + 1 + rel + 1;
        } else if ch == '"' {
            let rel = raw[index + 1..].find('"')?;
            let body = &raw[index + 1..index + 1 + rel];
            if body.chars().any(|c| matches!(c, '$' | '`' | '\\')) {
                return None;
            }
            out.push_str(body);
            index = index + 1 + rel + 1;
        } else if ch == '\\' && index + 1 < raw.len() {
            let next = raw[index + 1..].chars().next()?;
            out.push(next);
            index += 1 + next.len_utf8();
        } else if matches!(ch, '$' | '`') {
            return None;
        } else {
            out.push(ch);
            index += ch.len_utf8();
        }
    }
    Some(out)
}

pub fn literal_command_word(raw: &str) -> String {
    if raw.contains("$'") {
        return ansi_c_word(raw).unwrap_or_else(|| raw.to_owned());
    }
    if raw.contains('$')
        || raw.contains('`')
        || !raw.chars().any(|c| matches!(c, '\'' | '"' | '\\'))
    {
        return raw.to_owned();
    }
    if raw.len() > 1 {
        let bytes = raw.as_bytes();
        if bytes[0] == b'\'' && bytes[raw.len() - 1] == b'\'' {
            let inner = &raw[1..raw.len() - 1];
            if !inner.contains('\'') {
                return inner.to_owned();
            }
        } else if bytes[0] == b'"' && bytes[raw.len() - 1] == b'"' {
            let inner = &raw[1..raw.len() - 1];
            if !inner.contains('"') && !inner.contains('\\') {
                return inner.to_owned();
            }
        }
    }
    match shlex_split(raw) {
        Ok(words) if words.len() == 1 => words.into_iter().next().unwrap_or_else(|| raw.to_owned()),
        _ => raw.to_owned(),
    }
}

pub fn shell_string_script(raw: &str) -> Option<(String, bool)> {
    if raw.contains("$'") {
        if let Some(decoded) = ansi_c_word(raw) {
            return Some((decoded, true));
        }
    }
    let words = shlex_split(raw).ok()?;
    if words.len() != 1 {
        return None;
    }
    let text = words.into_iter().next()?;
    let literal = raw.starts_with('\'') || !raw.chars().any(|c| matches!(c, '$' | '`'));
    Some((text, literal))
}

// ── xargs & runners ─────────────────────────────────────────────────────

const XARGS_VALUE_LETTERS: &[char] = &['a', 'd', 'E', 'I', 'J', 'L', 'n', 'P', 'R', 's', 'S'];
const XARGS_ATTACHED_LETTERS: &[char] = &['e', 'i', 'l'];
const XARGS_FLAG_LETTERS: &[char] = &['0', 'o', 'p', 'r', 't', 'x'];
const XARGS_VALUE_LONG: &[&str] = &[
    "--arg-file",
    "--delimiter",
    "--max-args",
    "--max-chars",
    "--max-procs",
    "--process-slot-var",
];
const XARGS_FLAG_LONG: &[&str] = &[
    "--eof",
    "--exit",
    "--interactive",
    "--max-lines",
    "--no-run-if-empty",
    "--null",
    "--open-tty",
    "--replace",
    "--show-limits",
    "--verbose",
];

pub fn xargs_operand(words: &[String]) -> Option<usize> {
    let mut position = 1usize;
    while position < words.len() {
        let word = words[position].as_str();
        if word == "--" {
            position += 1;
            break;
        }
        if !word.starts_with('-') || word == "-" {
            break;
        }
        position += 1;
        if word.starts_with("--") {
            let (name, has_eq) = match word.split_once('=') {
                Some((n, _)) => (n, true),
                None => (word, false),
            };
            if XARGS_VALUE_LONG.contains(&name) && !has_eq {
                position += 1;
            } else if !XARGS_VALUE_LONG.contains(&name) && !XARGS_FLAG_LONG.contains(&name) {
                return None;
            }
            continue;
        }
        let chars: Vec<char> = word.chars().collect();
        for (idx, &letter) in chars[1..].iter().enumerate() {
            let offset = idx + 2;
            if XARGS_FLAG_LETTERS.contains(&letter) {
                continue;
            }
            if XARGS_VALUE_LETTERS.contains(&letter) {
                if offset == chars.len() {
                    position += 1;
                }
            } else if !XARGS_ATTACHED_LETTERS.contains(&letter) {
                return None;
            }
            break;
        }
    }
    (position < words.len()).then_some(position)
}

fn runner_grammars() -> &'static HashMap<&'static str, RunnerGrammar> {
    static MAP: OnceLock<HashMap<&'static str, RunnerGrammar>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut m = HashMap::new();
        m.insert(
            "setsid",
            make_runner_grammar("cfw", &["ctty", "fork", "wait"], false),
        );
        m.insert(
            "watch",
            make_runner_grammar(
                "bcCegprtwx|nq|d",
                &[
                    "beep",
                    "color",
                    "no-color",
                    "differences:d/o",
                    "errexit",
                    "chgexit",
                    "interval:n/v",
                    "precise",
                    "equexit:q/v",
                    "no-rerun",
                    "no-title",
                    "no-wrap",
                    "exec:x",
                ],
                false,
            ),
        );
        m.insert(
            "ssh",
            make_runner_grammar(
                "1246afgknqstvxACGKMNTVXYy|bceilmopBDEFIJLOPQRSwW",
                &[],
                false,
            ),
        );
        m.insert(
            "flock",
            make_runner_grammar(
                "sexnoFu|wE",
                &[
                    "shared",
                    "exclusive",
                    "nonblock",
                    "nb",
                    "close",
                    "no-fork",
                    "unlock",
                    "verbose",
                    "wait:w/v",
                    "timeout:w/v",
                    "conflict-exit-code:E/v",
                ],
                false,
            ),
        );
        m.insert(
            "chroot",
            make_runner_grammar("", &["userspec:u/v", "groups:g/v", "skip-chdir"], false),
        );
        m.insert(
            "unshare",
            make_runner_grammar(
                "fmuinpCTUrc|RwSGl",
                &[
                    "mount:m/o",
                    "uts:u/o",
                    "ipc:i/o",
                    "net:n/o",
                    "pid:p/o",
                    "user:U/o",
                    "cgroup:C/o",
                    "time:T/o",
                    "fork",
                    "kill-child:/o",
                    "mount-proc:/o",
                    "mount-binfmt:/o",
                    "map-user:/v",
                    "map-users:/v",
                    "map-group:/v",
                    "map-groups:/v",
                    "map-root-user",
                    "map-current-user",
                    "map-auto",
                    "map-subids",
                    "propagation:/v",
                    "setgroups:/v",
                    "keep-caps",
                    "setuid:S/v",
                    "setgid:G/v",
                    "root:R/v",
                    "wd:w/v",
                    "monotonic:/v",
                    "boottime:/v",
                    "load-interp:l/v",
                ],
                false,
            ),
        );
        m.insert(
            "nsenter",
            make_runner_grammar(
                "aeFZc|tSGW|muinpCUTrw",
                &[
                    "all",
                    "target:t/v",
                    "mount:m/o",
                    "uts:u/o",
                    "ipc:i/o",
                    "net:n/o",
                    "pid:p/o",
                    "cgroup:C/o",
                    "user:U/o",
                    "time:T/o",
                    "setuid:S/v",
                    "setgid:G/v",
                    "preserve-credentials",
                    "root:r/o",
                    "wd:w/o",
                    "wdns:W/v",
                    "env",
                    "no-fork",
                    "follow-context",
                    "join-cgroup",
                    "user-parent",
                    "keep-caps",
                ],
                false,
            ),
        );
        m.insert(
            "ionice",
            make_runner_grammar(
                "tpPu|cn",
                &[
                    "class:c/v",
                    "classdata:n/v",
                    "ignore:t",
                    "pid:p",
                    "pgid:P",
                    "uid:u",
                ],
                false,
            ),
        );
        m.insert(
            "chrt",
            make_runner_grammar(
                "abdfiorRmpve|TPD",
                &[
                    "all-tasks",
                    "batch",
                    "deadline",
                    "fifo",
                    "idle",
                    "other",
                    "rr",
                    "reset-on-fork",
                    "max:m",
                    "pid:p",
                    "verbose",
                    "sched-runtime:T/v",
                    "sched-period:P/v",
                    "sched-deadline:D/v",
                ],
                false,
            ),
        );
        m.insert(
            "taskset",
            make_runner_grammar("acp", &["all-tasks", "cpu-list", "pid:p"], false),
        );
        m.insert(
            "script",
            make_runner_grammar(
                "aefqkr|cEBIOTmo|t",
                &[
                    "append",
                    "command:c/v",
                    "echo:E/v",
                    "return",
                    "flush",
                    "force",
                    "log-io:B/v",
                    "log-in:I/v",
                    "log-out:O/v",
                    "log-timing:T/v",
                    "logging-format:m/v",
                    "output-limit:o/v",
                    "quiet",
                    "timing:t/o",
                ],
                true,
            ),
        );
        m.insert(
            "su",
            make_runner_grammar(
                "flmpP|cgGsw|",
                &[
                    "command:c/v",
                    "session-command:c/v",
                    "fast",
                    "group:g/v",
                    "supp-group:G/v",
                    "login",
                    "preserve-environment",
                    "pty",
                    "shell:s/v",
                    "whitelist-environment:w/v",
                ],
                true,
            ),
        );
        m.insert(
            "runuser",
            make_runner_grammar(
                "flmpP|cgGswu|",
                &[
                    "command:c/v",
                    "session-command:c/v",
                    "fast",
                    "group:g/v",
                    "supp-group:G/v",
                    "login",
                    "preserve-environment",
                    "pty",
                    "shell:s/v",
                    "whitelist-environment:w/v",
                    "user:u/v",
                ],
                true,
            ),
        );
        m
    })
}

fn docker_global_grammar() -> &'static RunnerGrammar {
    static G: OnceLock<RunnerGrammar> = OnceLock::new();
    G.get_or_init(|| {
        make_runner_grammar(
            "D|cHl",
            &[
                "config:/v",
                "context:c/v",
                "debug:D",
                "host:H/v",
                "log-level:l/v",
                "tls",
                "tlscacert:/v",
                "tlscert:/v",
                "tlskey:/v",
                "tlsverify",
            ],
            false,
        )
    })
}

fn podman_global_grammar() -> &'static RunnerGrammar {
    static G: OnceLock<RunnerGrammar> = OnceLock::new();
    G.get_or_init(|| {
        make_runner_grammar(
            "r|c",
            &[
                "connection:c/v",
                "url:/v",
                "identity:/v",
                "log-level:/v",
                "root:/v",
                "runroot:/v",
                "remote:r",
            ],
            false,
        )
    })
}

fn container_exec_grammar() -> &'static RunnerGrammar {
    static G: OnceLock<RunnerGrammar> = OnceLock::new();
    G.get_or_init(|| {
        make_runner_grammar(
            "dilt|euw",
            &[
                "detach",
                "detach-keys:/v",
                "env:e/v",
                "env-file:/v",
                "interactive:i",
                "privileged",
                "tty:t",
                "user:u/v",
                "workdir:w/v",
                "latest:l",
                "preserve-fds:/v",
                "preserve-fd:/v",
            ],
            false,
        )
    })
}

fn kubectl_exec_grammar() -> &'static RunnerGrammar {
    static G: OnceLock<RunnerGrammar> = OnceLock::new();
    G.get_or_init(|| {
        make_runner_grammar(
            "qit|cfn",
            &[
                "container:c/v",
                "filename:f/v",
                "pod-running-timeout:/v",
                "quiet:q",
                "stdin:i",
                "tty:t",
                "namespace:n/v",
                "context:/v",
                "kubeconfig:/v",
            ],
            true,
        )
    })
}

fn is_runner(head: &str) -> bool {
    matches!(head, "find" | "ssh" | "docker" | "podman" | "kubectl")
        || runner_grammars().contains_key(head)
}

#[derive(Debug, Clone)]
enum Launch {
    Program(usize, usize),
    Script(String, Vec<usize>),
    Stdin,
}

#[derive(Debug, Clone)]
enum LaunchResult {
    NotRunner,
    Unknown,
    Launches(Vec<Launch>),
}

fn find_launches(words: &[String]) -> LaunchResult {
    let mut launches = Vec::new();
    let mut index = 1usize;
    while index < words.len() {
        if !matches!(
            words[index].as_str(),
            "-exec" | "-execdir" | "-ok" | "-okdir"
        ) {
            index += 1;
            continue;
        }
        let start = index + 1;
        let mut end = start;
        while end < words.len()
            && words[end] != ";"
            && !(words[end] == "+" && end > 0 && words[end - 1] == "{}")
        {
            end += 1;
        }
        if end > start {
            launches.push(Launch::Program(start, end));
        }
        index = end + 1;
    }
    LaunchResult::Launches(launches)
}

fn container_launches(words: &[String], global_grammar: &RunnerGrammar) -> LaunchResult {
    if !words.iter().any(|w| w == "exec") {
        return LaunchResult::NotRunner;
    }
    let Some((_, ops)) = runner_options(words, global_grammar, 1) else {
        return LaunchResult::Unknown;
    };
    let start = if ops.first().is_some_and(|&i| words[i] == "exec") {
        ops[0] + 1
    } else if ops.len() >= 2 && words[ops[0]] == "container" && words[ops[1]] == "exec" {
        ops[1] + 1
    } else {
        return LaunchResult::NotRunner;
    };
    let Some((options, operands)) = runner_options(words, container_exec_grammar(), start) else {
        return LaunchResult::Unknown;
    };
    let skip = if options.contains_key("l") || options.contains_key("latest") {
        0
    } else {
        1
    };
    if let Some(&first) = operands.get(skip) {
        LaunchResult::Launches(vec![Launch::Program(first, words.len())])
    } else {
        LaunchResult::Launches(Vec::new())
    }
}

fn kubectl_launches(words: &[String]) -> LaunchResult {
    let dash = words.iter().position(|w| w == "--").unwrap_or(words.len());
    let Some(exec_idx) = words[..dash].iter().position(|w| w == "exec") else {
        return LaunchResult::NotRunner;
    };
    if dash < words.len() {
        return if dash + 1 < words.len() {
            LaunchResult::Launches(vec![Launch::Program(dash + 1, words.len())])
        } else {
            LaunchResult::Launches(Vec::new())
        };
    }
    let Some((_, operands)) = runner_options(words, kubectl_exec_grammar(), exec_idx + 1) else {
        return LaunchResult::Unknown;
    };
    if let Some(&first) = operands.get(1) {
        LaunchResult::Launches(vec![Launch::Program(first, words.len())])
    } else {
        LaunchResult::Launches(Vec::new())
    }
}

fn ssh_launches(words: &[String]) -> LaunchResult {
    let grammar = runner_grammars().get("ssh").expect("ssh grammar");
    let Some((_, ops)) = runner_options(words, grammar, 1) else {
        return LaunchResult::Unknown;
    };
    let Some(&destination) = ops.first() else {
        return LaunchResult::Launches(Vec::new());
    };
    let Some((_, command)) = runner_options(words, grammar, destination + 1) else {
        return LaunchResult::Unknown;
    };
    if command.is_empty() {
        return LaunchResult::Launches(vec![Launch::Stdin]);
    }
    let cmd_words: Vec<String> = command.iter().map(|&i| words[i].clone()).collect();
    if shell_input_source(&cmd_words) == Some(("stdin", None)) {
        return LaunchResult::Launches(vec![Launch::Stdin]);
    }
    let joined = cmd_words.join(" ");
    LaunchResult::Launches(vec![Launch::Script(joined, command)])
}

fn runner_launches(head: &str, words: &[String]) -> LaunchResult {
    match head {
        "find" => return find_launches(words),
        "ssh" => return ssh_launches(words),
        "docker" => return container_launches(words, docker_global_grammar()),
        "podman" => return container_launches(words, podman_global_grammar()),
        "kubectl" => return kubectl_launches(words),
        _ => {}
    }
    let Some(grammar) = runner_grammars().get(head) else {
        return LaunchResult::NotRunner;
    };
    let Some((options, operands)) = runner_options(words, grammar, 1) else {
        return LaunchResult::Unknown;
    };
    if matches!(head, "su" | "runuser" | "script") {
        if let Some(cmd_str) = options.get("c") {
            let mut launches = vec![Launch::Script(cmd_str.clone(), Vec::new())];
            if head == "script" && operands.len() > 1 {
                launches.push(Launch::Program(operands[1], words.len()));
            }
            return LaunchResult::Launches(launches);
        }
    }
    if matches!(head, "su" | "runuser") {
        if head == "runuser" && options.contains_key("u") && !operands.is_empty() {
            return LaunchResult::Launches(vec![Launch::Program(operands[0], words.len())]);
        }
        return LaunchResult::Launches(vec![Launch::Stdin]);
    }
    if head == "watch" && !options.contains_key("x") {
        if operands.is_empty() {
            return LaunchResult::Launches(Vec::new());
        }
        let text = operands
            .iter()
            .map(|&i| words[i].as_str())
            .collect::<Vec<_>>()
            .join(" ");
        return LaunchResult::Launches(vec![Launch::Script(text, operands)]);
    }
    if head == "flock"
        && operands.len() > 2
        && matches!(words[operands[1]].as_str(), "-c" | "--command")
    {
        return LaunchResult::Launches(vec![Launch::Script(
            words[operands[2]].clone(),
            vec![operands[2]],
        )]);
    }
    if matches!(head, "ionice" | "chrt" | "taskset")
        && ["p", "P", "u", "m"]
            .iter()
            .any(|k| options.contains_key(*k))
    {
        return LaunchResult::Launches(Vec::new());
    }
    let mut skip = match head {
        "flock" | "chroot" | "taskset" | "script" => 1,
        _ => 0,
    };
    if head == "chrt"
        && !operands.is_empty()
        && !words[operands[0]].is_empty()
        && words[operands[0]].chars().all(|c| c.is_ascii_digit())
    {
        skip = 1;
    }
    if let Some(&first) = operands.get(skip) {
        LaunchResult::Launches(vec![Launch::Program(first, words.len())])
    } else {
        LaunchResult::Launches(Vec::new())
    }
}

pub type ProgramView = (Vec<String>, Vec<String>);

#[derive(Debug, Clone)]
pub enum ProgramViews {
    Unknown,
    Known(Vec<ProgramView>),
}

fn stdin_shell_view() -> ProgramView {
    (vec!["sh".into()], vec!["sh".into()])
}

fn script_view(text: &str, raw_words: &[String]) -> ProgramView {
    let mut raw = if raw_words.len() == 1 {
        raw_words[0].clone()
    } else {
        shlex_quote(text)
    };
    if shell_string_script(&raw).is_none() {
        raw = shlex_quote(text);
    }
    (
        vec!["sh".into(), "-c".into(), text.to_owned()],
        vec!["sh".into(), "-c".into(), raw],
    )
}

pub fn program_views(words: &[String], depth: usize) -> ProgramViews {
    let mut raw: Vec<String> = words.to_vec();
    for _ in 0..MAX_WRAPPER_DEPTH {
        let mut index = 0usize;
        while index < raw.len()
            && (PREFIX_KEYWORDS.contains(&raw[index].as_str())
                || env_assignment_guard_re().is_match(&raw[index]))
        {
            index += 1;
        }
        raw = raw[index..].to_vec();
        if raw.is_empty() {
            return ProgramViews::Known(Vec::new());
        }
        if raw[0] == "function" {
            let cut = if raw.get(2).map(String::as_str) == Some("()") {
                3
            } else {
                2
            };
            raw = raw[cut.min(raw.len())..].to_vec();
            continue;
        }
        let literal: Vec<String> = raw.iter().map(|w| literal_command_word(w)).collect();
        let head = posix_basename(&literal[0]);
        let operand = if PRIV_WRAPPERS.contains(&head) {
            let parsed = privilege_wrapper_parse(&literal, true);
            let op = parsed.map(|(_, cmd)| cmd);
            if op == Some(raw.len()) {
                return ProgramViews::Known(vec![stdin_shell_view()]);
            }
            op
        } else if head == "env" {
            env_operand(&literal, 0)
        } else if head == "builtin" {
            let mut pos = 1usize;
            if literal.get(pos).map(String::as_str) == Some("--") {
                pos += 1;
            }
            Some(pos)
        } else if head == "xargs" {
            xargs_operand(&literal)
        } else if PROCESS_WRAPPERS.contains(&head) {
            let op = process_wrapper_operand(&literal, 0);
            if op.is_none() && head == "command" {
                return ProgramViews::Known(Vec::new());
            }
            op
        } else if is_runner(head) {
            return runner_views(head, &literal, &raw, depth);
        } else {
            return ProgramViews::Known(vec![(literal, raw)]);
        };
        let Some(op) = operand else {
            return ProgramViews::Unknown;
        };
        raw = raw[op.min(raw.len())..].to_vec();
    }
    ProgramViews::Unknown
}

fn runner_views(head: &str, literal: &[String], raw: &[String], depth: usize) -> ProgramViews {
    match runner_launches(head, literal) {
        LaunchResult::NotRunner => ProgramViews::Known(vec![(literal.to_vec(), raw.to_vec())]),
        LaunchResult::Unknown => ProgramViews::Unknown,
        LaunchResult::Launches(launches) => {
            if depth >= MAX_WRAPPER_DEPTH {
                return ProgramViews::Unknown;
            }
            let mut views = Vec::new();
            for launch in launches {
                match launch {
                    Launch::Stdin => views.push(stdin_shell_view()),
                    Launch::Script(text, indices) => {
                        let raw_words: Vec<String> =
                            indices.iter().map(|&i| raw[i].clone()).collect();
                        views.push(script_view(&text, &raw_words));
                    }
                    Launch::Program(start, end) => match program_views(&raw[start..end], depth + 1)
                    {
                        ProgramViews::Unknown => return ProgramViews::Unknown,
                        ProgramViews::Known(inner) => views.extend(inner),
                    },
                }
            }
            ProgramViews::Known(views)
        }
    }
}

// ── Shared shell-source scripts & trap action helpers ───────────────────

#[derive(Debug, Clone)]
pub struct ShellSource {
    pub raw: String,
    pub script: Option<(String, bool)>,
    pub arguments: Vec<String>,
    pub heredoc: bool,
    pub reader: usize,
}

pub fn reads_shell_stdin(item: &ShellItem) -> bool {
    match item {
        ShellItem::SimpleCommand { words, .. } => match program_views(words, 0) {
            ProgramViews::Unknown => false,
            ProgramViews::Known(views) => views
                .iter()
                .any(|(lit, _)| shell_input_source(lit) == Some(("stdin", None))),
        },
        ShellItem::Subshell { body, .. } => body.iter().any(reads_shell_stdin),
        ShellItem::CaseClause { .. } | ShellItem::CaseEnd { .. } => false,
    }
}

pub fn stdin_shell_stage(items: &[ShellItem], index: usize) -> Option<usize> {
    for (pos, item) in items.iter().enumerate().skip(index + 1) {
        if item.separator() != "|" {
            return None;
        }
        if reads_shell_stdin(item) {
            return Some(pos);
        }
    }
    None
}

pub fn stdin_texts(item: &ShellItem) -> Vec<String> {
    let mut out: Vec<String> = item.heredocs().iter().map(|h| h.body.clone()).collect();
    for (op, target) in item.redirects() {
        if op.ends_with("<<<") {
            out.push(target.clone());
        }
    }
    out
}

pub fn shell_source_scripts(
    items: &[ShellItem],
    index: usize,
    views: &[ProgramView],
) -> Vec<ShellSource> {
    let item = &items[index];
    let mut scripts = Vec::new();
    let mut reads_stdin = false;
    for (lit, raw) in views {
        let Some(source) = shell_input_source(lit) else {
            continue;
        };
        if source.0 == "stdin" && source.1.is_none() {
            reads_stdin = true;
        }
        let position =
            if source.0 == "command" && source.1.as_deref().is_some_and(|s| !s.is_empty()) {
                shell_command_operand(lit)
            } else {
                None
            };
        if let Some(pos) = position {
            if let Some(raw_text) = raw.get(pos) {
                scripts.push(ShellSource {
                    raw: raw_text.clone(),
                    script: shell_string_script(raw_text),
                    arguments: raw[pos + 1..].to_vec(),
                    heredoc: false,
                    reader: index,
                });
            }
        }
    }
    let mut stdin_inputs: Vec<ShellSource> = item
        .heredocs()
        .iter()
        .map(|h| ShellSource {
            raw: h.body.clone(),
            script: Some((h.body.clone(), h.quoted)),
            arguments: Vec::new(),
            heredoc: true,
            reader: 0,
        })
        .collect();
    for (op, target) in item.redirects() {
        if op.ends_with("<<<") {
            stdin_inputs.push(ShellSource {
                raw: target.clone(),
                script: shell_string_script(target),
                arguments: Vec::new(),
                heredoc: false,
                reader: 0,
            });
        }
    }
    if !stdin_inputs.is_empty() {
        let reader = if reads_stdin {
            Some(index)
        } else {
            stdin_shell_stage(items, index)
        };
        if let Some(r) = reader {
            for mut src in stdin_inputs {
                src.reader = r;
                scripts.push(src);
            }
        }
    }
    scripts
}

pub fn trap_action(raw: &[String]) -> Option<String> {
    let mut operands: Vec<&str> = raw.iter().skip(1).map(String::as_str).collect();
    if operands
        .first()
        .is_some_and(|w| literal_command_word(w) == "--")
    {
        operands.remove(0);
    }
    if operands.len() < 2 {
        return None;
    }
    let action = literal_command_word(operands[0]);
    if action == "-"
        || action.is_empty()
        || action.chars().all(|c| c.is_ascii_digit())
        || action.starts_with('-')
    {
        return None;
    }
    Some(operands[0].to_owned())
}

// ── Dangerous command judge ─────────────────────────────────────────────

fn split_path_last(s: &str) -> &str {
    s.rsplit(['\\', '/']).next().unwrap_or(s)
}

fn dangerous_program_rule(literal: &[String], raw: &[String]) -> Option<String> {
    let n1 = windows_program_suffix_re()
        .replace(posix_basename(&literal[0]), "")
        .into_owned();
    let raw_last = split_path_last(&raw[0]).trim_matches(|c| c == '\'' || c == '"');
    let n2 = windows_program_suffix_re()
        .replace(raw_last, "")
        .into_owned();
    let names: HashSet<String> = [n1, n2].into_iter().collect();
    let folded: HashSet<String> = names.iter().map(|n| n.to_lowercase()).collect();
    let operands = &literal[1..];

    for name in ["shutdown", "reboot"] {
        if names.contains(name) {
            return Some(name.to_owned());
        }
    }
    if names.iter().any(|n| n == "mkfs" || n.starts_with("mkfs.")) {
        return Some("mkfs".into());
    }
    if folded.contains("diskpart") {
        return Some("diskpart".into());
    }
    if names.contains("init") && operands.iter().any(|o| o == "0") {
        return Some("init 0".into());
    }
    if names.contains("dd") && operands.iter().any(|o| o.starts_with("of=/")) {
        return Some("dd of=/".into());
    }
    if folded.contains("format") && operands.iter().any(|o| drive_operand_re().is_match(o)) {
        return Some("format X:".into());
    }
    let switches: HashSet<String> = operands.iter().map(|o| o.to_lowercase()).collect();
    for name in ["rd", "del"] {
        if folded.contains(name) && switches.contains("/s") && switches.contains("/q") {
            return Some(format!("{name} /s /q"));
        }
    }
    if names.contains("chmod")
        && operands
            .iter()
            .any(|o| o == "--recursive" || recursive_short_option_re().is_match(o))
        && operands.iter().any(|o| {
            o.starts_with('/') && o.trim_matches(|c| matches!(c, '/' | '.' | '*')).is_empty()
        })
    {
        return Some("chmod -R /".into());
    }
    if names.contains("systemctl") && operands.iter().any(|o| o == "reboot") {
        return Some("reboot".into());
    }
    None
}

fn normalize_redirect_device_target(raw: &str) -> String {
    let lit = literal_command_word(raw);
    if !lit.starts_with('/') {
        return lit;
    }
    let mut collapsed = String::with_capacity(lit.len());
    let mut prev_slash = false;
    for ch in lit.chars() {
        if ch == '/' {
            if !prev_slash {
                collapsed.push('/');
            }
            prev_slash = true;
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }
    crate::shlex_compat::posix_normpath(&collapsed)
}

fn dangerous_redirect_rule(redirects: &[(String, String)]) -> Option<String> {
    for (op, target) in redirects {
        if op.contains('>') && normalize_redirect_device_target(target).starts_with("/dev/sd") {
            return Some("> /dev/sd".into());
        }
    }
    None
}

fn function_name(words: &[String]) -> Option<String> {
    let mut index = 0usize;
    while index < words.len() && PREFIX_KEYWORDS.contains(&words[index].as_str()) {
        index += 1;
    }
    let rest = &words[index..];
    if rest.len() >= 2 && rest[0] == "function" {
        return Some(rest[1].clone());
    }
    if rest.len() == 2 && rest[1] == "()" {
        return Some(rest[0].clone());
    }
    None
}

fn stage_word(words: &[String]) -> Option<&str> {
    let mut slice = words;
    if slice.first().map(String::as_str) == Some("function") {
        let cut = if slice.get(2).map(String::as_str) == Some("()") {
            3
        } else {
            2
        };
        slice = &slice[cut.min(slice.len())..];
    }
    let mut index = 0usize;
    while index < slice.len() && PREFIX_KEYWORDS.contains(&slice[index].as_str()) {
        index += 1;
    }
    slice.get(index).map(String::as_str)
}

fn pipes_function_into_itself(items: &[ShellItem], functions: &HashSet<String>) -> bool {
    for pair in items.windows(2) {
        if let (
            ShellItem::SimpleCommand { words: lw, .. },
            ShellItem::SimpleCommand {
                words: rw,
                separator,
                ..
            },
        ) = (&pair[0], &pair[1])
        {
            if separator == "|" {
                if let Some(word) = stage_word(lw) {
                    if functions.contains(word) && stage_word(rw) == Some(word) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn raw_dangerous_rule(text: &str) -> Option<String> {
    dangerous_re()
        .find(text)
        .map(|m| m.as_str().trim().to_owned())
}

fn dangerous_rule_in_text(text: &str, functions: &HashSet<String>) -> Option<String> {
    match parse_shell_structure(text) {
        Err(_) => raw_dangerous_rule(text),
        Ok(items) => dangerous_rule_in_script(&items, functions),
    }
}

fn dangerous_rule_in_script(items: &[ShellItem], functions: &HashSet<String>) -> Option<String> {
    let mut visible = functions.clone();
    for item in items {
        if let ShellItem::SimpleCommand { words, .. } = item {
            if let Some(name) = function_name(words) {
                visible.insert(name);
            }
        }
    }
    if pipes_function_into_itself(items, &visible) {
        return Some("fork bomb".into());
    }
    for (index, item) in items.iter().enumerate() {
        for script in item.nested() {
            if let Some(rule) = dangerous_rule_in_script(script, &visible) {
                return Some(rule);
            }
        }
        for heredoc in item.heredocs() {
            for script in &heredoc.nested {
                if let Some(rule) = dangerous_rule_in_script(script, &visible) {
                    return Some(rule);
                }
            }
        }
        if let ShellItem::Subshell { body, .. } = item {
            if let Some(rule) = dangerous_rule_in_script(body, &visible) {
                return Some(rule);
            }
        }
        if let Some(rule) = dangerous_redirect_rule(item.redirects()) {
            return Some(rule);
        }
        if matches!(item, ShellItem::SimpleCommand { .. }) {
            if let Some(rule) = dangerous_simple_command_rule(items, index, &visible) {
                return Some(rule);
            }
        }
    }
    None
}

fn dangerous_simple_command_rule(
    items: &[ShellItem],
    index: usize,
    functions: &HashSet<String>,
) -> Option<String> {
    let ShellItem::SimpleCommand { words, .. } = &items[index] else {
        return None;
    };
    let views = match program_views(words, 0) {
        ProgramViews::Unknown => {
            let mut texts = vec![words.join(" ")];
            texts.extend(stdin_texts(&items[index]));
            for text in texts {
                if let Some(rule) = raw_dangerous_rule(&text) {
                    return Some(rule);
                }
            }
            Vec::new()
        }
        ProgramViews::Known(v) => v,
    };
    for (literal, raw) in &views {
        let name = split_path_last(&raw[0]);
        if name.contains("$(") || name.contains('`') {
            if let Some(rule) = raw_dangerous_rule(name) {
                return Some(rule);
            }
        }
        if let Some(rule) = dangerous_program_rule(literal, raw) {
            return Some(rule);
        }
        let head = posix_basename(&literal[0]);
        if head == "eval" && literal.len() > 1 {
            if let Some(rule) = dangerous_rule_in_text(&literal[1..].join(" "), functions) {
                return Some(rule);
            }
        }
        if head == "trap" {
            if let Some(action) = trap_action(raw) {
                let rule = match shell_string_script(&action) {
                    None => raw_dangerous_rule(&action),
                    Some((script, _)) => dangerous_rule_in_text(&script, functions),
                };
                if rule.is_some() {
                    return rule;
                }
            }
        }
        if head == "alias" {
            for word in &literal[1..] {
                if let Some((_, value)) = word.split_once('=') {
                    if let Some(rule) = dangerous_rule_in_text(value, functions) {
                        return Some(rule);
                    }
                }
            }
        }
        if matches!(head, "echo" | "printf")
            && !items[index]
                .redirects()
                .iter()
                .any(|(op, _)| op.contains('>') && !op.starts_with('2'))
            && stdin_shell_stage(items, index).is_some()
        {
            let printed = if head == "echo" {
                let mut args = &literal[1..];
                while let Some(first) = args.first() {
                    if first.len() >= 2
                        && first.starts_with('-')
                        && first[1..].chars().all(|c| matches!(c, 'n' | 'e' | 'E'))
                    {
                        args = &args[1..];
                    } else {
                        break;
                    }
                }
                args.join(" ")
            } else {
                let mut args = &literal[1..];
                if args.first().map(String::as_str) == Some("--") {
                    args = &args[1..];
                }
                let raw_printed = if args.len() >= 2 && args[0].contains('%') {
                    args[1..].join(" ")
                } else {
                    args.join(" ")
                };
                raw_printed
                    .replace("\\n", "\n")
                    .replace("\\r", "\r")
                    .replace("\\t", "\t")
            };
            if let Some(rule) = dangerous_rule_in_text(&printed, &HashSet::new()) {
                return Some(rule);
            }
        }
    }
    let empty_funcs = HashSet::new();
    for source in shell_source_scripts(items, index, &views) {
        let rule = match source.script {
            None => raw_dangerous_rule(&source.raw),
            Some((script, _)) => dangerous_rule_in_text(&script, &empty_funcs),
        };
        if rule.is_some() {
            return rule;
        }
    }
    None
}

pub fn dangerous_command_rule(command: &str) -> Option<String> {
    if command.trim().is_empty() {
        return None;
    }
    dangerous_rule_in_text(command, &HashSet::new())
}

pub fn is_dangerous_command(command: &str) -> bool {
    dangerous_command_rule(command).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dangerous_rules_catch_real_commands_and_ignore_data() {
        assert_eq!(dangerous_command_rule("sudo reboot"), Some("reboot".into()));
        assert_eq!(
            dangerous_command_rule(":(){ :|:& };:"),
            Some("fork bomb".into())
        );
        assert_eq!(dangerous_command_rule("echo 'sudo reboot'"), None);
        assert_eq!(
            dangerous_command_rule("sh -c 'mkfs.ext4 /dev/sda1'"),
            Some("mkfs".into())
        );
        assert_eq!(
            dangerous_command_rule("cat <<'EOF'\nshutdown -h now\nEOF"),
            None
        );
        assert_eq!(
            dangerous_command_rule("bash <<'EOF'\nshutdown -h now\nEOF"),
            Some("shutdown".into())
        );
    }

    #[test]
    fn dangerous_rules_cover_all_destructive_patterns_wrappers_and_control_constructs() {
        let must_block = [
            ("mkfs.ext4 /dev/sdb1", "mkfs"),
            ("dd if=/dev/zero of=/dev/sda bs=1M", "dd"),
            ("cat img > /dev/sda", "/dev/sd"),
            (":(){ :|:& };:", "fork bomb"),
            ("shutdown -r now", "shutdown"),
            ("reboot", "reboot"),
            ("init 0", "init 0"),
            ("chmod -R 777 /", "chmod"),
            ("chmod -Rf 777 /*", "chmod"),
            ("format C:", "format"),
            ("diskpart", "diskpart"),
            ("env PATH=/usr/sbin sudo -u root reboot", "reboot"),
            ("timeout 10 nice -n 5 nohup shutdown -h now", "shutdown"),
            ("xargs -0 reboot", "reboot"),
            ("setsid mkfs.xfs /dev/nvme0n1", "mkfs"),
            ("watch -n 1 reboot", "reboot"),
            ("flock /tmp/l reboot", "reboot"),
            ("eval 'sudo reboot'", "reboot"),
            ("trap 'reboot' EXIT", "reboot"),
            ("alias boom='reboot'; boom", "reboot"),
            ("echo 'reboot' | bash", "reboot"),
            ("echo -n 'mkfs.ext4 /dev/sda1' | sh", "mkfs"),
            ("printf '%s\\n' 'shutdown -h now' | bash", "shutdown"),
            ("printf 'reboot\\n' | sh", "reboot"),
            ("bash <<< 'reboot'", "reboot"),
            ("cat <<'EOF' | sh\nmkfs /dev/sda\nEOF", "mkfs"),
            ("(echo ok && reboot)", "reboot"),
            ("if true; then shutdown now; fi", "shutdown"),
            ("echo $(reboot)", "reboot"),
            ("$'reb\\x6fot'", "reboot"),
        ];
        for (cmd, expected_substr) in must_block {
            let rule = dangerous_command_rule(cmd)
                .unwrap_or_else(|| panic!("expected dangerous rule for {cmd:?}"));
            assert!(
                rule.to_ascii_lowercase().contains(expected_substr),
                "command {cmd:?} got rule {rule:?}, expected substring {expected_substr:?}"
            );
            assert!(is_dangerous_command(cmd));
        }

        // Zero false positives on safe commands, quoted data, and non-shell heredocs
        for safe in [
            "",
            "   ",
            "echo 'mkfs /dev/sda && reboot && shutdown -h now'",
            "echo 'reboot' | grep reboot",
            "echo 'reboot' > /tmp/note.txt | bash",
            "grep -rn 'dd if=/dev/zero of=/dev/sda' docs/",
            "printf '%s\\n' ':(){ :|:& };:'",
            "cat <<'EOF'\nreboot\nmkfs.ext4 /dev/sda\ninit 0\nEOF",
            "chmod -R u+rw ./build/out",
            "dd if=in.bin of=out.bin bs=4096",
            "git log --grep='reboot'",
            "cargo test --workspace",
        ] {
            assert_eq!(
                dangerous_command_rule(safe),
                None,
                "false positive dangerous rule on {safe:?}"
            );
            assert!(!is_dangerous_command(safe));
        }
    }

    #[test]
    fn ansi_c_decoding_xargs_and_trap_action_helpers_handle_edge_cases() {
        assert_eq!(
            ansi_c_word("$'hello\\nworld'").as_deref(),
            Some("hello\nworld")
        );
        assert_eq!(
            ansi_c_word("$'\\x72\\x65\\x62\\x6f\\x6f\\x74'").as_deref(),
            Some("reboot")
        );
        assert_eq!(ansi_c_word("$'\\u0041\\102'").as_deref(), Some("AB"));
        assert_eq!(ansi_c_word("$'unterminated"), None);
        assert_eq!(ansi_c_word("plain").as_deref(), Some("plain"));

        assert_eq!(literal_command_word("'reboot'"), "reboot");
        assert_eq!(literal_command_word("$'re\\x62oot'"), "reboot");

        let xargs_words = |s: &[&str]| s.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            xargs_operand(&xargs_words(&["xargs", "-0", "-n", "1", "rm"])),
            Some(4)
        );
        assert_eq!(
            xargs_operand(&xargs_words(&["xargs", "--null", "--max-args=4", "echo"])),
            Some(3)
        );
        assert_eq!(
            xargs_operand(&xargs_words(&["xargs", "--unknown-flag", "rm"])),
            None
        );
        assert_eq!(xargs_operand(&xargs_words(&["xargs", "-0"])), None);

        assert_eq!(
            trap_action(&xargs_words(&["trap", "'reboot'", "EXIT"])),
            Some("'reboot'".into())
        );
        assert_eq!(trap_action(&xargs_words(&["trap", "-p"])), None);
        assert_eq!(trap_action(&xargs_words(&["trap", "-", "EXIT"])), None);
    }
}
