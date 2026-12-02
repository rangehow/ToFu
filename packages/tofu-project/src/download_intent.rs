//! Pure-Rust port of `lib/project_mod/download_intent.py`:
//! cookie-authenticated shell file-download intent recognizer.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::OnceLock;

use crate::command_heredoc::{command_stdin_intent_view, shell_input_source};
use crate::command_setup::{drop_continuations, substitution_end};
use crate::shell_lex::{
    command_segment_output_targets, command_segment_wrapper_view, env_assignment_guard_re,
    shell_words, split_pipeline_spans, unwrap_command_parts,
};
use crate::shlex_compat::{posix_basename, shlex_split};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthenticatedDownloadIntent {
    pub downloader: String,
    pub url: String,
    pub requested_output: String,
    pub block_reason: String,
}

fn is_not_a_file(s: &str) -> bool {
    matches!(s, "" | "-" | "/dev/null")
}

fn malformed_cookie_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?:^|\s)(?:-b(?:\s|[^A-Za-z]|$)|--cookie(?:=|\s)|--load-cookies(?:=|\s))|(?i:cookie\s*:)",
        )
        .expect("malformed_cookie_re")
    })
}

fn malformed_output_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?:^|\s)(?:-o(?:\s|[^A-Za-z]|$)|-O(?:\s|$)|--output(?:=|\s)|--remote-name(?:\s|$))|>",
        )
        .expect("malformed_output_re")
    })
}

fn has_shell_control_syntax(source: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut index = 0usize;
    let bytes = source.as_bytes();
    while index < source.len() {
        let ch = source[index..].chars().next().expect("char");
        if ch == '\\' && !in_single && index + 1 < source.len() {
            let nxt = source[index + 1..].chars().next().expect("next");
            index += 1 + nxt.len_utf8();
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '"' && !in_single {
            in_double = !in_double;
        } else if matches!(ch, '\n' | '\r')
            || (!in_single && matches!(ch, '$' | '`'))
            || (!in_single
                && !in_double
                && matches!(ch, ';' | '&' | '|' | '<' | '>' | '(' | ')' | '{' | '}'))
        {
            return true;
        } else if !in_single && !in_double && ch == '#' {
            let at_boundary = index == 0
                || source[..index]
                    .chars()
                    .next_back()
                    .is_some_and(|p| p.is_whitespace() || matches!(p, ';' | '&' | '|' | '(' | ')'));
            if at_boundary {
                return true;
            }
        }
        let _ = bytes;
        index += ch.len_utf8();
    }
    in_single || in_double
}

fn next_tok(tokens: &[String], index: usize) -> (&str, usize) {
    if index + 1 >= tokens.len() {
        ("", index)
    } else {
        (tokens[index + 1].as_str(), index + 1)
    }
}

struct TransferArgs {
    downloader: &'static str,
    cookie_data: bool,
    cookie_files: Vec<String>,
    cookie_jars: Vec<String>,
    requested_output: String,
    urls: Vec<String>,
    non_get: bool,
}

impl TransferArgs {
    fn replays_cookies(&self, session_jars: &HashSet<String>) -> bool {
        self.cookie_data
            || self
                .cookie_files
                .iter()
                .any(|path| !session_jars.contains(path))
    }
}

fn curl_args(tokens: &[String], shell_output_redirect: bool) -> TransferArgs {
    let mut cookie_values: Vec<String> = Vec::new();
    let mut cookie_jars: Vec<String> = Vec::new();
    let mut cookie_header = false;
    let mut requested_output = String::new();
    let mut urls: Vec<String> = Vec::new();
    let mut non_get = false;
    let mut index = 1usize;
    while index < tokens.len() {
        let token = tokens[index].as_str();
        let lower = token.to_lowercase();
        if token == "-b" || lower == "--cookie" {
            let (val, ni) = next_tok(tokens, index);
            index = ni;
            cookie_values.push(val.to_owned());
        } else if lower.starts_with("--cookie=") {
            cookie_values.push(token.split_once('=').map_or("", |(_, v)| v).to_owned());
        } else if let Some(rest) = token.strip_prefix("-b") {
            if !rest.is_empty() {
                cookie_values.push(rest.to_owned());
            }
        } else if token == "-c" || lower == "--cookie-jar" {
            let (val, ni) = next_tok(tokens, index);
            index = ni;
            cookie_jars.push(val.to_owned());
        } else if lower.starts_with("--cookie-jar=") {
            cookie_jars.push(token.split_once('=').map_or("", |(_, v)| v).to_owned());
        } else if let Some(rest) = token.strip_prefix("-c") {
            if !rest.is_empty() {
                cookie_jars.push(rest.to_owned());
            }
        } else if token == "-H" || lower == "--header" {
            let (val, ni) = next_tok(tokens, index);
            index = ni;
            cookie_header = cookie_header || val.trim_start().to_lowercase().starts_with("cookie:");
        } else if lower.starts_with("--header=") {
            let val = lower.split_once('=').map_or("", |(_, v)| v);
            cookie_header = cookie_header || val.trim_start().starts_with("cookie:");
        } else if let Some(rest) = token.strip_prefix("-H") {
            if !rest.is_empty() {
                cookie_header =
                    cookie_header || rest.trim_start().to_lowercase().starts_with("cookie:");
            }
        } else if token == "-o" || lower == "--output" {
            let (val, ni) = next_tok(tokens, index);
            index = ni;
            if !is_not_a_file(val) {
                requested_output = val.to_owned();
            }
        } else if lower.starts_with("--output=") {
            let val = token.split_once('=').map_or("", |(_, v)| v);
            if !is_not_a_file(val) {
                requested_output = val.to_owned();
            }
        } else if let Some(rest) = token.strip_prefix("-o") {
            if !rest.is_empty() && !is_not_a_file(rest) {
                requested_output = rest.to_owned();
            }
        } else if matches!(token, "-O" | "-J")
            || matches!(lower.as_str(), "--remote-name" | "--remote-header-name")
        {
            if requested_output.is_empty() {
                requested_output = "[remote filename]".into();
            }
        } else if matches!(token, "-d" | "-F" | "-T")
            || matches!(
                lower.as_str(),
                "--data"
                    | "--data-ascii"
                    | "--data-binary"
                    | "--data-raw"
                    | "--form"
                    | "--upload-file"
            )
            || lower.starts_with("--data=")
            || lower.starts_with("--data-ascii=")
            || lower.starts_with("--data-binary=")
            || lower.starts_with("--data-raw=")
            || lower.starts_with("--form=")
            || lower.starts_with("--upload-file=")
        {
            non_get = true;
        } else if token == "-X" || lower == "--request" {
            let (method, ni) = next_tok(tokens, index);
            index = ni;
            let upper = method.to_uppercase();
            non_get = !matches!(upper.as_str(), "" | "GET" | "HEAD");
        } else if lower.starts_with("--request=") {
            let method = lower.split_once('=').map_or("", |(_, v)| v).to_uppercase();
            non_get = !matches!(method.as_str(), "GET" | "HEAD");
        } else if lower.starts_with("http://") || lower.starts_with("https://") {
            urls.push(token.to_owned());
        }
        index += 1;
    }
    if shell_output_redirect && requested_output.is_empty() {
        requested_output = "[shell redirection]".into();
    }
    let cookie_data = cookie_header || cookie_values.iter().any(|v| v.contains('='));
    let cookie_files = cookie_values
        .into_iter()
        .filter(|v| !v.is_empty() && !v.contains('='))
        .collect();
    TransferArgs {
        downloader: "curl",
        cookie_data,
        cookie_files,
        cookie_jars,
        requested_output,
        urls,
        non_get,
    }
}

fn wget_args(tokens: &[String]) -> TransferArgs {
    let mut cookie_files: Vec<String> = Vec::new();
    let mut cookie_jars: Vec<String> = Vec::new();
    let mut cookie_header = false;
    let mut requested_output = "[remote filename]".to_owned();
    let mut urls: Vec<String> = Vec::new();
    let mut non_get = false;
    let mut index = 1usize;
    while index < tokens.len() {
        let token = tokens[index].as_str();
        let lower = token.to_lowercase();
        if lower == "--load-cookies" {
            let (val, ni) = next_tok(tokens, index);
            index = ni;
            cookie_files.push(val.to_owned());
        } else if lower.starts_with("--load-cookies=") {
            cookie_files.push(token.split_once('=').map_or("", |(_, v)| v).to_owned());
        } else if lower == "--save-cookies" {
            let (val, ni) = next_tok(tokens, index);
            index = ni;
            cookie_jars.push(val.to_owned());
        } else if lower.starts_with("--save-cookies=") {
            cookie_jars.push(token.split_once('=').map_or("", |(_, v)| v).to_owned());
        } else if lower == "--header" {
            let (val, ni) = next_tok(tokens, index);
            index = ni;
            cookie_header = cookie_header || val.trim_start().to_lowercase().starts_with("cookie:");
        } else if lower.starts_with("--header=") {
            let val = lower.split_once('=').map_or("", |(_, v)| v);
            cookie_header = cookie_header || val.trim_start().starts_with("cookie:");
        } else if token == "-O" || lower == "--output-document" {
            let (val, ni) = next_tok(tokens, index);
            index = ni;
            requested_output = if is_not_a_file(val) {
                String::new()
            } else {
                val.to_owned()
            };
        } else if lower.starts_with("--output-document=") {
            let val = token.split_once('=').map_or("", |(_, v)| v);
            requested_output = if is_not_a_file(val) {
                String::new()
            } else {
                val.to_owned()
            };
        } else if lower == "--post-data" || lower.starts_with("--post-data=") {
            non_get = true;
        } else if lower.starts_with("http://") || lower.starts_with("https://") {
            urls.push(token.to_owned());
        }
        index += 1;
    }
    let cookie_files = cookie_files.into_iter().filter(|p| !p.is_empty()).collect();
    TransferArgs {
        downloader: "wget",
        cookie_data: cookie_header,
        cookie_files,
        cookie_jars,
        requested_output,
        urls,
        non_get,
    }
}

fn download_intent(
    args: &TransferArgs,
    dynamic: bool,
    session_jars: &HashSet<String>,
) -> Option<AuthenticatedDownloadIntent> {
    if args.non_get || args.requested_output.is_empty() || !args.replays_cookies(session_jars) {
        return None;
    }
    if dynamic {
        return Some(AuthenticatedDownloadIntent {
            downloader: args.downloader.to_owned(),
            url: String::new(),
            requested_output: args.requested_output.clone(),
            block_reason: "cookie-authenticated file download uses shell expansion, redirection, a pipeline, or multiple commands".into(),
        });
    }
    if args.urls.len() != 1 {
        return Some(AuthenticatedDownloadIntent {
            downloader: args.downloader.to_owned(),
            url: String::new(),
            requested_output: args.requested_output.clone(),
            block_reason: "cookie-authenticated file download must contain exactly one URL".into(),
        });
    }
    Some(AuthenticatedDownloadIntent {
        downloader: args.downloader.to_owned(),
        url: args.urls[0].clone(),
        requested_output: args.requested_output.clone(),
        block_reason: String::new(),
    })
}

fn malformed_download_intent(
    source: &str,
    downloader: &str,
) -> Option<AuthenticatedDownloadIntent> {
    let has_cookie = malformed_cookie_re().is_match(source);
    let wants_file = downloader == "wget" || malformed_output_re().is_match(source);
    if !has_cookie || !wants_file {
        return None;
    }
    Some(AuthenticatedDownloadIntent {
        downloader: downloader.to_owned(),
        url: String::new(),
        requested_output: "[ambiguous shell destination]".into(),
        block_reason: "cookie-authenticated file download has malformed quoting".into(),
    })
}

#[allow(clippy::type_complexity)]
fn execution_source_view(
    raw_source: &str,
    heredoc_expansion: bool,
) -> (String, Vec<(String, bool)>, Vec<(usize, usize)>) {
    let (source, mut children) = if heredoc_expansion {
        (raw_source.to_owned(), Vec::new())
    } else {
        let (v, c) = command_stdin_intent_view(raw_source);
        (drop_continuations(&v), c)
    };
    let mut view_out = String::with_capacity(source.len());
    let mut placeholders: Vec<(usize, usize)> = Vec::new();
    let mut quote: Option<char> = None;
    let mut index = 0usize;
    let bytes = source.as_bytes();
    while index < source.len() {
        let ch = source[index..].chars().next().expect("char");
        if ch == '\\' && quote != Some('\'') && index + 1 < source.len() {
            let nxt = source[index + 1..].chars().next().expect("nxt");
            if (!heredoc_expansion && quote != Some('"'))
                || matches!(nxt, '$' | '`' | '"' | '\\' | '\n')
            {
                let end = index + 1 + nxt.len_utf8();
                view_out.push_str(&source[index..end]);
                index = end;
                continue;
            }
        }
        if !heredoc_expansion && matches!(ch, '\'' | '"') && (quote.is_none() || quote == Some(ch))
        {
            quote = if quote.is_some() { None } else { Some(ch) };
            view_out.push(ch);
            index += 1;
            continue;
        }
        if quote != Some('\'') && source[index..].starts_with("$(") {
            let Ok(end) = substitution_end(&source, index) else {
                view_out.push_str(&source[index..]);
                break;
            };
            children.push((source[index + 2..end - 1].to_owned(), false));
            let ph_start = view_out.len();
            let count = source[index..end].chars().count();
            for _ in 0..count {
                view_out.push('x');
            }
            placeholders.push((ph_start, view_out.len()));
            index = end;
            continue;
        }
        if quote != Some('\'') && ch == '`' {
            let mut end = index + 1;
            while end < source.len() {
                let ec = source[end..].chars().next().expect("ec");
                if ec == '`' {
                    break;
                }
                if ec == '\\' && end + 1 < source.len() {
                    let nxt = source[end + 1..].chars().next().expect("nxt");
                    end += 1 + nxt.len_utf8();
                } else {
                    end += ec.len_utf8();
                }
            }
            if end >= source.len() {
                view_out.push_str(&source[index..]);
                break;
            }
            children.push((source[index + 1..end].to_owned(), false));
            let ph_start = view_out.len();
            let count = source[index..end + 1].chars().count();
            for _ in 0..count {
                view_out.push('x');
            }
            placeholders.push((ph_start, view_out.len()));
            index = end + 1;
            continue;
        }
        if !heredoc_expansion && quote.is_none() && ch == '#' {
            let at_boundary = index == 0
                || source[..index]
                    .chars()
                    .next_back()
                    .is_some_and(|p| p.is_whitespace() || matches!(p, ';' | '&' | '|' | '(' | ')'));
            if at_boundary {
                let end = match source[index..].find('\n') {
                    Some(rel) => index + rel,
                    None => source.len(),
                };
                let count = source[index..end].chars().count();
                for _ in 0..count {
                    view_out.push(' ');
                }
                index = end;
                continue;
            }
        }
        if !heredoc_expansion && quote.is_none() && ch == '&' {
            if source[index..].starts_with("&&") {
                view_out.push_str("&&");
                index += 2;
                continue;
            }
            let prev_redir = index > 0 && matches!(bytes[index - 1], b'<' | b'>');
            let next_redir = index + 1 < bytes.len() && bytes[index + 1] == b'>';
            if !prev_redir && !next_redir {
                view_out.push(';');
                index += 1;
                continue;
            }
        }
        view_out.push(ch);
        index += ch.len_utf8();
    }
    let final_view = if heredoc_expansion {
        String::new()
    } else {
        view_out
    };
    (final_view, children, placeholders)
}

fn invocation_source(initial: &str) -> String {
    const KEYWORDS: &[&str] = &[
        "do", "then", "else", "elif", "if", "while", "until", "!", "{",
    ];
    let mut source = initial.to_owned();
    while !source.is_empty() {
        let words = shell_words(&source, false, true).unwrap_or_default();
        let mut index = 0usize;
        while index < words.len() {
            let word = &words[index];
            let raw = &source[word.start..word.end];
            if !raw.is_empty()
                && raw.chars().all(|c| c.is_ascii_digit())
                && index + 1 < words.len()
                && word.end == words[index + 1].start
                && matches!(words[index + 1].text.as_str(), ">" | ">>" | "<" | "<>")
            {
                index += 1;
                continue;
            }
            if raw == word.text && matches!(raw, ">" | ">>" | "<" | "<<" | "<<<" | "<>") {
                index += 2;
            } else if env_assignment_guard_re().is_match(raw) || KEYWORDS.contains(&raw) {
                index += 1;
            } else {
                break;
            }
        }
        if index >= words.len() {
            return String::new();
        }
        source = source[words[index].start..].to_owned();
        let view = command_segment_wrapper_view(&source);
        if view != source {
            source = view;
            continue;
        }
        let words = shell_words(&source, false, true).unwrap_or_default();
        if words.is_empty() {
            return String::new();
        }
        let parts: Vec<String> = words.iter().map(|w| w.text.clone()).collect();
        let child = unwrap_command_parts(&parts);
        if child != parts && !child.is_empty() {
            let cut_idx = parts.len() - child.len();
            source = source[words[cut_idx].start..].to_owned();
            continue;
        }
        let head = posix_basename(&parts[0]).to_lowercase();
        if head == "timeout" {
            let mut ti = 1usize;
            while ti < parts.len() && parts[ti].starts_with('-') {
                let opt = parts[ti].as_str();
                ti += if matches!(opt, "-s" | "--signal" | "-k" | "--kill-after") {
                    2
                } else {
                    1
                };
                if opt == "--" {
                    break;
                }
            }
            ti += 1;
            if ti < words.len() {
                source = source[words[ti].start..].to_owned();
                continue;
            }
        }
        return source;
    }
    String::new()
}

fn wrapped_download_intent(initial: &str) -> Option<AuthenticatedDownloadIntent> {
    let mut pending: Vec<(String, bool)> = vec![(initial.to_owned(), false)];
    let empty_jars: HashSet<String> = HashSet::new();
    while let Some((src, expansion_only)) = pending.pop() {
        let (view, children, placeholders) = execution_source_view(&src, expansion_only);
        pending.extend(children);
        let mut session_jars: HashSet<String> = HashSet::new();
        for (start, end) in split_pipeline_spans(&view, false) {
            let segment = view[start..end].trim();
            let core = invocation_source(segment);
            if core.is_empty() {
                continue;
            }
            if shell_words(&core, true, true).is_err() {
                let words = shell_words(&core, false, true).unwrap_or_default();
                let head = words
                    .first()
                    .map(|w| posix_basename(&w.text).to_lowercase())
                    .unwrap_or_default();
                if matches!(head.as_str(), "curl" | "wget") {
                    if let Some(intent) = malformed_download_intent(&core, &head) {
                        return Some(intent);
                    }
                }
                continue;
            }
            let words = command_segment_output_targets(&core).words;
            if words.is_empty() {
                continue;
            }
            let head = posix_basename(&words[0]).to_lowercase();
            let args = match head.as_str() {
                "curl" => Some(curl_args(
                    &words,
                    !command_segment_output_targets(segment).targets.is_empty(),
                )),
                "wget" => Some(wget_args(&words)),
                "sh" | "bash" | "dash" | "zsh" | "ksh" => {
                    if let Some((kind, Some(cmd))) = shell_input_source(&words) {
                        if kind == "command" && !cmd.is_empty() {
                            pending.push((cmd, false));
                        }
                    }
                    None
                }
                "eval" if words.len() > 1 => {
                    pending.push((words[1..].join(" "), false));
                    None
                }
                _ => None,
            };
            let Some(args) = args else {
                continue;
            };
            let literal = !placeholders
                .iter()
                .any(|&(low, high)| low < end && start < high);
            let jars_ref = if literal { &session_jars } else { &empty_jars };
            if let Some(intent) = download_intent(&args, true, jars_ref) {
                return Some(intent);
            }
            if !literal && !args.cookie_jars.is_empty() {
                session_jars.clear();
            } else if args.replays_cookies(&session_jars) {
                for jar in &args.cookie_jars {
                    session_jars.remove(jar);
                }
            } else {
                for jar in &args.cookie_jars {
                    if !is_not_a_file(jar) {
                        session_jars.insert(jar.clone());
                    }
                }
            }
        }
    }
    None
}

pub fn parse_authenticated_download_command(command: &str) -> Option<AuthenticatedDownloadIntent> {
    let source = command.trim();
    if source.is_empty() {
        return None;
    }
    if !has_shell_control_syntax(source) {
        let tokens = shlex_split(source).unwrap_or_default();
        let executable = tokens
            .first()
            .map(|t| posix_basename(t).to_lowercase())
            .unwrap_or_default();
        let empty = HashSet::new();
        if executable == "curl" {
            return download_intent(&curl_args(&tokens, false), false, &empty);
        }
        if executable == "wget" {
            return download_intent(&wget_args(&tokens), false, &empty);
        }
    }
    wrapped_download_intent(source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_cookie_download_and_ignores_own_session_jar() {
        let intent = parse_authenticated_download_command(
            "curl -b cookies.txt -o report.pdf https://example.com/report.pdf",
        )
        .unwrap();
        assert_eq!(intent.downloader, "curl");
        assert_eq!(intent.url, "https://example.com/report.pdf");
        assert_eq!(intent.requested_output, "report.pdf");
        assert!(intent.block_reason.is_empty());

        assert!(parse_authenticated_download_command(
            "curl -c jar.txt https://example.com/login && curl -b jar.txt -o out.bin https://example.com/file"
        )
        .is_none());
    }
}
