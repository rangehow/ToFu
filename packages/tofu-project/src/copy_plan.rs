//! Pure-Rust `cp` argv parsing and shell-segment splice planning
//! (`lib/project_mod/copy_engine.py`).

use regex::Regex;
use serde::Serialize;
use std::sync::OnceLock;

use crate::command_heredoc;
use crate::shell_lex::{self, ShellWord};
use crate::shlex_compat;

const FLAG_SHORTS_NOARG: &str = "rRapfvdPunx";
const CP_BINARIES: &[&str] = &["cp", "/bin/cp", "/usr/bin/cp"];

fn redir_fused_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:\d*(?:>>?|<<-?|<>|>&|<&)|&>>?)").expect("redir fused regex"))
}

fn redir_bare_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:\d*(?:>>?|<<-?|<>|>&|<&)|&>>?)$").expect("redir bare regex"))
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CopySource {
    pub display: String,
    pub follow_root: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CopyPlan {
    pub sources: Vec<CopySource>,
    pub dest: String,
    pub recursive: bool,
    pub preserve: bool,
    pub preserve_links: bool,
    pub no_dereference: bool,
    pub force: bool,
    pub verbose: bool,
    pub update: bool,
    pub no_clobber: bool,
    pub one_file_system: bool,
}

pub fn parse_cp_argv(argv: &[String]) -> Option<CopyPlan> {
    let mut recursive = false;
    let mut preserve = false;
    let mut preserve_links = false;
    let mut no_deref = false;
    let mut force = false;
    let mut verbose = false;
    let mut update = false;
    let mut no_clobber = false;
    let mut one_file_system = false;
    let mut strip_slashes = false;
    let mut operands: Vec<String> = Vec::new();
    let mut options_done = false;

    for tok in argv {
        if !options_done && tok == "--" {
            options_done = true;
            continue;
        }
        if !options_done && tok.starts_with("--") {
            let (name, value_opt) = match tok.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (tok.as_str(), None),
            };
            match name {
                "--recursive" => recursive = true,
                "--archive" => {
                    recursive = true;
                    preserve = true;
                    preserve_links = true;
                    no_deref = true;
                }
                "--preserve" => {
                    preserve = true;
                    if let Some(val) = value_opt {
                        let accepted = [
                            "mode",
                            "ownership",
                            "timestamps",
                            "links",
                            "context",
                            "xattr",
                            "all",
                        ];
                        for v in val.split(',') {
                            if !accepted.contains(&v) {
                                return None;
                            }
                            if v == "links" || v == "all" {
                                preserve_links = true;
                            }
                        }
                    }
                }
                "--no-preserve" => {
                    if let Some(val) = value_opt {
                        if val == "links" {
                            preserve_links = false;
                        } else {
                            return None;
                        }
                    }
                }
                "--force" => force = true,
                "--verbose" => verbose = true,
                "--no-dereference" => no_deref = true,
                "--update" => update = true,
                "--no-clobber" => no_clobber = true,
                "--one-file-system" => one_file_system = true,
                "--strip-trailing-slashes" => strip_slashes = true,
                _ => return None,
            }
            continue;
        }
        if !options_done && tok.starts_with('-') && tok != "-" {
            let cluster = &tok[1..];
            if cluster.is_empty() {
                operands.push(tok.clone());
                continue;
            }
            if cluster.chars().any(|ch| !FLAG_SHORTS_NOARG.contains(ch)) {
                return None;
            }
            for ch in cluster.chars() {
                match ch {
                    'r' | 'R' => recursive = true,
                    'a' => {
                        recursive = true;
                        preserve = true;
                        preserve_links = true;
                        no_deref = true;
                    }
                    'p' => preserve = true,
                    'f' => force = true,
                    'v' => verbose = true,
                    'd' => {
                        no_deref = true;
                        preserve_links = true;
                    }
                    'P' => no_deref = true,
                    'u' => update = true,
                    'n' => no_clobber = true,
                    'x' => one_file_system = true,
                    _ => {}
                }
            }
            continue;
        }
        operands.push(tok.clone());
    }

    if operands.len() < 2 {
        return None;
    }
    let dest = operands.pop()?;
    let mut sources = Vec::with_capacity(operands.len());
    for operand in operands {
        let trimmed = operand.trim_end_matches('/');
        let stripped = if trimmed.is_empty() { "/" } else { trimmed };
        let had_slash = operand.len() > 1 && operand.ends_with('/') && !strip_slashes;
        let display = if strip_slashes {
            stripped.to_owned()
        } else {
            operand
        };
        sources.push(CopySource {
            display,
            follow_root: had_slash,
        });
    }
    Some(CopyPlan {
        sources,
        dest,
        recursive,
        preserve,
        preserve_links,
        no_dereference: no_deref,
        force,
        verbose,
        update,
        no_clobber,
        one_file_system,
    })
}

fn argv_end_words(words: &[ShellWord], start: usize, segment: &str) -> usize {
    for (idx, word) in words.iter().enumerate().skip(start) {
        let raw = &segment[word.start..word.end];
        if !word.squote
            && !word.dquote
            && (redir_fused_re().is_match(raw) || redir_bare_re().is_match(raw))
        {
            return idx;
        }
    }
    words.len()
}

pub fn plan_cp_splice(
    command: &str,
    python_exe: &str,
    helper_path: &str,
    workers: usize,
) -> Option<String> {
    if command.trim().is_empty() {
        return None;
    }
    let text = command_heredoc::command_rewrite_text(command)?;
    let view = &text.view;
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    for (seg_start, seg_end) in shell_lex::split_pipeline_spans(view, false) {
        let segment = &view[seg_start..seg_end];
        let Ok(words) = shell_lex::shell_words(segment, false, false) else {
            continue;
        };
        if words.is_empty() || !CP_BINARIES.contains(&words[0].text.as_str()) {
            continue;
        }
        if argv_end_words(&words, 0, segment) != words.len() {
            continue;
        }
        if shell_lex::shell_source_has_expansion(segment, true) {
            continue;
        }
        let argv: Vec<String> = words[1..].iter().map(|w| w.text.clone()).collect();
        if parse_cp_argv(&argv).is_none() {
            continue;
        }
        let mut parts = vec![
            shlex_compat::shlex_quote(python_exe),
            shlex_compat::shlex_quote(helper_path),
            "--workers".to_owned(),
            workers.to_string(),
            "--".to_owned(),
        ];
        for w in &words[1..] {
            parts.push(shlex_compat::shlex_quote(&w.text));
        }
        replacements.push((
            seg_start + words[0].start,
            seg_start + words.last()?.end,
            parts.join(" "),
        ));
    }
    if replacements.is_empty() {
        return None;
    }
    replacements.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut rewritten = command.to_owned();
    for (start, end, replacement) in replacements {
        rewritten.replace_range(start..end, &replacement);
    }
    Some(rewritten)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cp_and_splice() {
        let plan = parse_cp_argv(&["-a".into(), "src/".into(), "dst".into()]).unwrap();
        assert!(plan.recursive && plan.preserve && plan.preserve_links && plan.no_dereference);
        assert!(plan.sources[0].follow_root);
        assert_eq!(plan.dest, "dst");

        assert!(parse_cp_argv(&["-i".into(), "a".into(), "b".into()]).is_none());
        let spliced = plan_cp_splice("cp -r a b && echo ok", "/usr/bin/python3", "/h.py", 8);
        assert!(spliced.unwrap().contains("/h.py --workers 8 -- -r a b"));
    }
}
