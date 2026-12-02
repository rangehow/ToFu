//! Pure-Rust port of `lib/project_mod/grep_redirect.py`:
//! in-place filesystem grep splice planning (`plan_grep_redirect`).

use serde::{Deserialize, Serialize};
use std::time::Instant;

use crate::command_heredoc::command_rewrite_text;
use crate::grep_translate;
use crate::scan_grep_guard::{
    grep_filesystem_segment, grep_segment_reads_filesystem, redir_bare_re, redir_fused_re,
};
use crate::shell_lex::{env_assignment_guard_re, shell_words, split_pipeline_spans, ShellWord};
use crate::shlex_compat::shlex_quote;

const GREP_BINARIES: &[&str] = &["grep", "egrep", "fgrep"];
const PREFIX_KEYWORDS: &[&str] = &["if", "while", "until", "!", "time"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrepRedirectPlan {
    pub rewritten: Option<String>,
    pub refused_segment: Option<String>,
    pub refusal_reason: Option<String>,
    pub n_redirected: usize,
    pub backend: String,
    pub elapsed: f64,
}

fn argv_end(words: &[ShellWord], start: usize, segment: &str) -> usize {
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

fn expands_at_runtime(raw: &str) -> bool {
    let mut quote: Option<char> = None;
    let mut index = 0usize;
    while index < raw.len() {
        let ch = raw[index..].chars().next().expect("char");
        if quote == Some('\'') {
            if ch == '\'' {
                quote = None;
            }
        } else if ch == '\\' {
            index += 1;
            if index < raw.len() {
                let nxt = raw[index..].chars().next().expect("nxt");
                index += nxt.len_utf8();
            }
            continue;
        } else if matches!(ch, '$' | '`') {
            return true;
        } else if quote == Some('"') {
            if ch == '"' {
                quote = None;
            }
        } else if matches!(ch, '\'' | '"') {
            quote = Some(ch);
        } else if matches!(ch, '*' | '?' | '[' | '{' | '~') {
            return true;
        }
        index += ch.len_utf8();
    }
    false
}

fn gnu_splice_replacement(
    program_text: &str,
    timeout_prefix: Option<&[String]>,
    grep_executable_override: &str,
    ignore_dirs: &[String],
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(tp) = timeout_prefix {
        parts.extend(tp.iter().cloned());
    }
    let base = program_text.rsplit('/').next().unwrap_or(program_text);
    if !grep_executable_override.is_empty() && GREP_BINARIES.contains(&base) {
        parts.push(shlex_quote(grep_executable_override));
    } else {
        parts.push(program_text.to_owned());
    }
    for dirname in ignore_dirs {
        parts.push("--exclude-dir".into());
        parts.push(shlex_quote(dirname));
    }
    parts.join(" ")
}

fn rg_splice_replacement(rg_argv: &[String], timeout_prefix: Option<&[String]>) -> String {
    let mut parts = vec!["RIPGREP_CONFIG_PATH=/dev/null".to_owned()];
    if let Some(tp) = timeout_prefix {
        parts.extend(tp.iter().cloned());
    }
    for arg in rg_argv {
        parts.push(shlex_quote(arg));
    }
    parts.join(" ")
}

#[allow(clippy::too_many_arguments)]
pub fn plan_grep_redirect(
    command: &str,
    cwd: &str,
    timeout_wrap: Option<(&str, &[String], i64)>,
    use_rg: bool,
    rg_bin: Option<&str>,
    grep_executable_override: &str,
    ignore_dirs: &[String],
) -> Option<GrepRedirectPlan> {
    if command.trim().is_empty() {
        return None;
    }
    let Some(rw) = command_rewrite_text(command) else {
        let seg = grep_filesystem_segment(command)?;
        return Some(GrepRedirectPlan {
            rewritten: None,
            refused_segment: Some(seg),
            refusal_reason: Some(
                "its shell structure could not be delimited, so commands cannot be told apart from data".into(),
            ),
            n_redirected: 0,
            backend: String::new(),
            elapsed: 0.0,
        });
    };
    let started = Instant::now();
    let timeout_prefix: Option<Vec<String>> = timeout_wrap.map(|(bin, args, secs)| {
        let mut tp = vec![shlex_quote(bin)];
        tp.extend(args.iter().map(|a| shlex_quote(a)));
        tp.push(secs.to_string());
        tp
    });

    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut found_any = false;
    let mut used_rg = false;

    let view = &rw.view;
    for (seg_start, seg_end) in split_pipeline_spans(view, false) {
        let segment = &view[seg_start..seg_end];
        let words = shell_words(segment, false, false).unwrap_or_default();
        if words.is_empty() {
            continue;
        }
        let mut idx = 0usize;
        while idx < words.len() && !words[idx].squote && !words[idx].dquote {
            let text = words[idx].text.as_str();
            if env_assignment_guard_re().is_match(text) || PREFIX_KEYWORDS.contains(&text) {
                idx += 1;
                continue;
            }
            break;
        }
        if idx >= words.len() {
            continue;
        }
        let mut base = words[idx]
            .text
            .rsplit('/')
            .next()
            .unwrap_or(words[idx].text.as_str());
        if matches!(base, "sudo" | "doas" | "builtin") {
            if words[idx + 1..].iter().any(|w| {
                let b = w.text.rsplit('/').next().unwrap_or(w.text.as_str());
                GREP_BINARIES.contains(&b)
            }) {
                return Some(GrepRedirectPlan {
                    rewritten: None,
                    refused_segment: Some(segment.trim().to_owned()),
                    refusal_reason: Some(format!("{base}-wrapped grep cannot be redirected")),
                    n_redirected: 0,
                    backend: String::new(),
                    elapsed: 0.0,
                });
            }
            continue;
        }
        if matches!(base, "command" | "exec") && idx + 1 < words.len() {
            idx += 1;
            base = words[idx]
                .text
                .rsplit('/')
                .next()
                .unwrap_or(words[idx].text.as_str());
        }
        if !GREP_BINARIES.contains(&base) {
            continue;
        }
        let aend = argv_end(&words, idx, segment);
        let grep_words = &words[idx..aend];
        if grep_words.iter().any(|w| w.text.starts_with("<<")) {
            continue;
        }
        let grep_texts: Vec<String> = grep_words.iter().map(|w| w.text.clone()).collect();
        if !grep_segment_reads_filesystem(&grep_texts) {
            continue;
        }
        found_any = true;
        let program_word = &words[idx];
        let argv_texts: Vec<String> = grep_words[1..].iter().map(|w| w.text.clone()).collect();
        let abs_start_char = view[..seg_start + program_word.start].chars().count();
        let tail_may_carry_operands = aend < words.len();
        let runtime_expand = grep_words
            .iter()
            .any(|w| expands_at_runtime(&segment[w.start..w.end]));

        let rg_argv = if use_rg && !tail_may_carry_operands && !runtime_expand {
            rg_bin.and_then(|rg| {
                grep_translate::translate_grep_to_rg(
                    rg,
                    &program_word.text,
                    &argv_texts,
                    cwd,
                    ignore_dirs,
                    None,
                    64,
                )
            })
        } else {
            None
        };
        let (abs_end_char, replacement) = if let Some(rg_cmd) = rg_argv {
            let last_end = grep_words.last().expect("non-empty").end;
            let end_c = view[..seg_start + last_end].chars().count();
            used_rg = true;
            (
                end_c,
                rg_splice_replacement(&rg_cmd, timeout_prefix.as_deref()),
            )
        } else {
            let end_c = view[..seg_start + program_word.end].chars().count();
            let prog_slice = &segment[program_word.start..program_word.end];
            (
                end_c,
                gnu_splice_replacement(
                    prog_slice,
                    timeout_prefix.as_deref(),
                    grep_executable_override,
                    ignore_dirs,
                ),
            )
        };
        replacements.push((abs_start_char, abs_end_char, replacement));
    }

    if !found_any {
        return None;
    }
    let n_redirected = replacements.len();
    replacements.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut rewritten = command.to_owned();
    for (start_char, end_char, rep) in replacements {
        let sb = crate::shlex_compat::char_to_byte_offset(&rewritten, start_char);
        let eb = crate::shlex_compat::char_to_byte_offset(&rewritten, end_char);
        rewritten.replace_range(sb..eb, &rep);
    }
    Some(GrepRedirectPlan {
        rewritten: Some(rewritten),
        refused_segment: None,
        refusal_reason: None,
        n_redirected,
        backend: if used_rg { "rg".into() } else { "gnu".into() },
        elapsed: started.elapsed().as_secs_f64(),
    })
}
