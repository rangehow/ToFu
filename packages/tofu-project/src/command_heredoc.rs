//! Pure source views of literal runtime stdin and shell-script heredoc detection.
//!
//! Pure-Rust port of `packages/tofu-project/src` plus
//! `_literal_heredoc_body_view` and `command_rewrite_text` from `command_analysis`.

use regex::Regex;
use std::sync::OnceLock;

use crate::command_setup;
use crate::command_structure::{self, RewriteText, ShellItem};
use crate::shell_lex::{
    command_segment_output_targets, env_assignment_guard_re, mask_quoted_literals,
    shell_source_has_expansion, split_pipeline_spans, unwrap_command_parts,
};
use crate::shlex_compat::{posix_basename, shlex_split};

const SHELLS: &[&str] = &["sh", "bash", "dash", "zsh", "ksh"];

fn literal_stdin_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"^(?:0)?<<[ \t]*(?:'(?P<single>[^'\r\n]*)'|"(?P<double>[^"\\$`\r\n]*)")"#)
            .expect("literal_stdin_re")
    })
}

fn static_stdin_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:0)?<<[ \t]*(?P<plain>[A-Za-z_][A-Za-z0-9_]*)").expect("static_stdin_re")
    })
}

fn runtime_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A(?:python(?:[0-9]+(?:\.[0-9]+)*)?|node)\z").expect("runtime_re")
    })
}

fn duration_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[0-9]+(?:\.[0-9]+)?[smhd]?\z").expect("duration_re"))
}

fn nice_adjustment_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A(?:-n?-?[0-9]+|--adjustment=-?[0-9]+)\z").expect("nice_adjustment_re")
    })
}

fn is_plain_parameter(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '@' | '*' | '#' | '?' | '$' | '!' | '-')
}

fn shell_source_operand(words: &[String]) -> Option<(&'static str, usize, Vec<String>)> {
    let unwrapped = unwrap_command_parts(words);
    if unwrapped.is_empty() || !SHELLS.contains(&posix_basename(&unwrapped[0])) {
        return None;
    }
    let mut index = 1usize;
    let mut force_stdin = false;
    let mut command = false;
    while index < unwrapped.len() {
        let word = unwrapped[index].as_str();
        if matches!(word, "--" | "-") {
            index += 1;
            break;
        }
        if matches!(word, "-o" | "+o" | "-O" | "+O" | "--rcfile" | "--init-file") {
            index += 2;
            continue;
        }
        if word.starts_with("--") {
            index += 1;
            continue;
        }
        if word.starts_with('-') || word.starts_with('+') {
            if word.starts_with('-') && word[1..].contains('c') {
                command = true;
            } else if word.starts_with('-') && word[1..].contains('s') {
                force_stdin = true;
            }
            index += 1;
            continue;
        }
        break;
    }
    if command {
        return Some(("command", index, unwrapped));
    }
    if force_stdin
        || index >= unwrapped.len()
        || matches!(unwrapped[index].as_str(), "-" | "/dev/stdin")
    {
        return Some(("stdin", index, unwrapped));
    }
    Some(("script", index, unwrapped))
}

pub fn shell_input_source(words: &[String]) -> Option<(&'static str, Option<String>)> {
    let (kind, index, unwrapped) = shell_source_operand(words)?;
    if kind == "command" {
        return Some((kind, unwrapped.get(index).cloned()));
    }
    Some((kind, None))
}

pub fn shell_command_operand(words: &[String]) -> Option<usize> {
    let (kind, index, unwrapped) = shell_source_operand(words)?;
    if kind != "command" || index >= unwrapped.len() {
        return None;
    }
    Some(index + words.len() - unwrapped.len())
}

fn shell_reads_stdin(words: &[String]) -> bool {
    matches!(shell_input_source(words), Some(("stdin", None)))
}

fn without_descriptor_duplications(source: &str) -> String {
    // Match `(?<![\w<>])[0-9]*[<>]&[0-9]+(?=\s|$)` on masked shape and replace with spaces.
    let shape = mask_quoted_literals(source);
    let shape_chars: Vec<char> = shape.chars().collect();
    let mut out_chars: Vec<char> = source.chars().collect();
    let n = shape_chars.len();
    let mut i = 0;
    while i < n {
        let prev_ok = i == 0
            || (!shape_chars[i - 1].is_alphanumeric()
                && shape_chars[i - 1] != '_'
                && !matches!(shape_chars[i - 1], '<' | '>'));
        if prev_ok {
            let mut j = i;
            while j < n && shape_chars[j].is_ascii_digit() {
                j += 1;
            }
            if j + 2 < n
                && matches!(shape_chars[j], '<' | '>')
                && shape_chars[j + 1] == '&'
                && shape_chars[j + 2].is_ascii_digit()
            {
                let mut k = j + 2;
                while k < n && shape_chars[k].is_ascii_digit() {
                    k += 1;
                }
                if k == n || shape_chars[k].is_whitespace() {
                    for slot in &mut out_chars[i..k] {
                        *slot = ' ';
                    }
                    i = k;
                    continue;
                }
            }
        }
        i += 1;
    }
    out_chars.into_iter().collect()
}

fn header_input_operators(header: &str) -> Option<Vec<usize>> {
    let mut single = false;
    let mut double = false;
    let mut offsets = Vec::new();
    let mut index = 0usize;
    let n = header.len();
    while index < n {
        let ch = header[index..].chars().next().expect("char");
        let ch_len = ch.len_utf8();
        if ch == '\\' && !single {
            let next = header.get(index + 1..).and_then(|s| s.chars().next());
            if next.is_none() || next == Some('\n') {
                return None;
            }
            index += 1 + next.expect("char").len_utf8();
            continue;
        }
        if ch == '\'' && !double {
            single = !single;
        } else if ch == '"' && !single {
            double = !double;
        } else if !single
            && ch == '$'
            && header
                .get(index + 1..)
                .and_then(|s| s.chars().next())
                .is_some_and(is_plain_parameter)
        {
            // plain parameter expands to words only
        } else if !single && matches!(ch, '$' | '`') {
            return None;
        } else if !single && !double {
            if matches!(ch, '(' | ')' | '[' | '{' | '}' | '#' | '\r') {
                return None;
            }
            if ch == '<' {
                offsets.push(index);
            }
        }
        index += ch_len;
    }
    if single || double {
        None
    } else {
        Some(offsets)
    }
}

fn stdin_program_words(mut words: Vec<String>) -> Vec<String> {
    for _ in 0..4 {
        if words.is_empty() {
            return words;
        }
        let name = posix_basename(&words[0]).to_owned();
        let mut index = 1usize;
        match name.as_str() {
            "timeout" => {
                while index < words.len() && words[index].starts_with('-') {
                    let opt = words[index].as_str();
                    if matches!(opt, "-s" | "--signal" | "-k" | "--kill-after") {
                        index += 2;
                    } else if matches!(
                        opt,
                        "--preserve-status" | "--foreground" | "-v" | "--verbose"
                    ) || opt.starts_with("--signal=")
                        || opt.starts_with("--kill-after=")
                        || opt.starts_with("-s")
                        || opt.starts_with("-k")
                    {
                        index += 1;
                    } else {
                        return words;
                    }
                }
                if index >= words.len() || !duration_re().is_match(&words[index]) {
                    return words;
                }
                index += 1;
            }
            "nice" => {
                if index < words.len() && matches!(words[index].as_str(), "-n" | "--adjustment") {
                    index += 2;
                } else if index < words.len() && nice_adjustment_re().is_match(&words[index]) {
                    index += 1;
                }
            }
            "stdbuf" => {
                while index < words.len() && words[index].starts_with('-') {
                    if matches!(
                        words[index].as_str(),
                        "-i" | "-o" | "-e" | "--input" | "--output" | "--error"
                    ) {
                        index += 2;
                    } else {
                        index += 1;
                    }
                }
            }
            "env" => {
                while index < words.len()
                    && (words[index].starts_with('-')
                        || env_assignment_guard_re().is_match(&words[index]))
                {
                    if matches!(words[index].as_str(), "-S" | "--split-string") {
                        return words;
                    }
                    if matches!(words[index].as_str(), "-u" | "--unset" | "-C" | "--chdir") {
                        index += 2;
                    } else {
                        index += 1;
                    }
                }
            }
            "time" => {
                while index < words.len() && words[index] == "-p" {
                    index += 1;
                }
                if index < words.len() && words[index].starts_with('-') {
                    return words;
                }
            }
            "nohup" => {}
            _ => return words,
        }
        if index >= words.len() {
            return Vec::new();
        }
        words = words[index..].to_vec();
    }
    words
}

fn followed_by_heredoc_boundary(s: &str, byte_end: usize) -> bool {
    match s.get(byte_end..).and_then(|r| r.chars().next()) {
        None => true,
        Some(ch) => matches!(ch, ' ' | '\t' | ';' | '|' | '&' | '\n'),
    }
}

fn runtime_header_view(
    header: &str,
    operators: &[usize],
    descriptor_view: &str,
    intent: bool,
) -> Option<(String, String, bool, bool)> {
    if operators.len() != 2 || operators[1] != operators[0] + 1 {
        return None;
    }
    let mut start = operators[0];
    if start > 0 && header.as_bytes()[start - 1] == b'0' {
        start -= 1;
    }
    if start > 0 {
        let prev = header[..start].chars().next_back()?;
        if !prev.is_whitespace() {
            return None;
        }
    }
    let tail_at_start = &header[start..];
    let (marker_end_rel, delimiter, expanded) =
        if let Some(caps) = literal_stdin_re().captures(tail_at_start) {
            let m = caps.get(0)?;
            if !followed_by_heredoc_boundary(tail_at_start, m.end()) {
                return None;
            }
            let delim = caps
                .name("single")
                .or_else(|| caps.name("double"))?
                .as_str()
                .to_owned();
            (m.end(), delim, false)
        } else if intent {
            let caps = static_stdin_re().captures(tail_at_start)?;
            let m = caps.get(0)?;
            if !followed_by_heredoc_boundary(tail_at_start, m.end()) {
                return None;
            }
            let delim = caps.name("plain")?.as_str().to_owned();
            (m.end(), delim, true)
        } else {
            return None;
        };
    if delimiter.is_empty() {
        return None;
    }
    let marker_end = start + marker_end_rel;
    let marker_char_len = header[start..marker_end].chars().count();
    let view = format!(
        "{}{}{}",
        &descriptor_view[..start],
        " ".repeat(marker_char_len),
        &descriptor_view[marker_end..]
    );
    let span = split_pipeline_spans(descriptor_view, false)
        .into_iter()
        .find(|&(begin, end)| begin <= start && start < end)?;
    let seg_slice = &view[span.0..span.1];
    let mut words = if intent {
        command_segment_output_targets(seg_slice).words
    } else {
        shlex_split(seg_slice).ok()?
    };
    while !words.is_empty() && env_assignment_guard_re().is_match(&words[0]) {
        words.remove(0);
    }
    let words = stdin_program_words(words);
    if words.is_empty() {
        return None;
    }
    let mut shell_body = intent && shell_reads_stdin(&words);
    let head = posix_basename(&words[0]);
    if !(shell_body || runtime_re().is_match(head) || matches!(head, "cat" | "git")) {
        return None;
    }
    if intent && head == "cat" {
        let tail = view[span.1..].trim_start();
        if tail.starts_with('|') && !tail.starts_with("||") {
            let after_pipe = &tail[1..];
            if let Some((ns, ne)) = split_pipeline_spans(after_pipe, false).into_iter().next() {
                let downstream = &after_pipe[ns..ne];
                shell_body = shell_reads_stdin(&command_segment_output_targets(downstream).words);
            }
        }
    }
    Some((view, delimiter, expanded, shell_body))
}

fn literal_stdin_view(source: &str, intent: bool) -> (String, Vec<(String, bool)>) {
    let mut children: Vec<(String, bool)> = Vec::new();
    if source.is_empty() || !source.contains("<<") {
        return (source.to_owned(), children);
    }
    let mut output = String::with_capacity(source.len());
    let mut start = 0usize;

    let unresolved = |output: &str, start: usize, children: Vec<(String, bool)>| {
        if intent {
            (format!("{output}{}", &source[start..]), children)
        } else {
            (source.to_owned(), Vec::new())
        }
    };

    while start < source.len() {
        let newline = source[start..].find('\n').map(|rel| start + rel);
        let end = newline.map_or(source.len(), |nl| nl + 1);
        let header = &source[start..end];
        if !header.contains("<<") {
            if header.contains('`') {
                return unresolved(&output, start, children);
            }
            let Ok(spans) = command_setup::scan(header, false) else {
                return unresolved(&output, start, children);
            };
            let rebuilt: String = spans
                .iter()
                .map(|(raw, sep)| format!("{raw}{sep}"))
                .collect();
            if rebuilt != header {
                return unresolved(&output, start, children);
            }
            output.push_str(header);
            start = end;
            continue;
        }
        let descriptor_view = without_descriptor_duplications(header);
        let Some(operators) = header_input_operators(&descriptor_view) else {
            return unresolved(&output, start, children);
        };
        if operators.is_empty() {
            output.push_str(header);
            start = end;
            continue;
        }
        let Some((view, marker, expanded, shell_body)) =
            runtime_header_view(header, &operators, &descriptor_view, intent)
        else {
            return unresolved(&output, start, children);
        };
        if newline.is_none() {
            return unresolved(&output, start, children);
        }
        let mut body_end = end;
        let mut closed = false;
        while body_end < source.len() {
            let closing_nl = source[body_end..].find('\n').map(|rel| body_end + rel);
            let closing_end = closing_nl.map_or(source.len(), |nl| nl + 1);
            let line = &source[body_end..closing_end];
            if line.trim_end_matches('\n') == marker {
                if intent && (expanded || shell_body) {
                    let body = source[end..body_end].to_owned();
                    if expanded {
                        children.push((body.clone(), true));
                    }
                    if shell_body {
                        children.push((body, false));
                    }
                }
                output.push_str(&view);
                let blank_chars = source[end..closing_end].chars().count();
                for _ in 0..blank_chars {
                    output.push(' ');
                }
                start = closing_end;
                closed = true;
                break;
            }
            body_end = closing_end;
        }
        if !closed {
            return unresolved(&output, start, children);
        }
    }
    (output, children)
}

pub fn command_admission_view(source: &str) -> String {
    literal_stdin_view(source, false).0
}

pub fn command_stdin_intent_view(source: &str) -> (String, Vec<(String, bool)>) {
    literal_stdin_view(source, true)
}

fn literal_words(raw_words: &[String]) -> Option<Vec<String>> {
    let mut words = Vec::with_capacity(raw_words.len());
    for raw in raw_words {
        if shell_source_has_expansion(raw, true) {
            return None;
        }
        let split = shlex_split(raw).ok()?;
        if split.len() != 1 {
            return None;
        }
        words.push(split.into_iter().next().expect("one"));
    }
    Some(words)
}

fn local_shell_reads_stdin(words_raw: &[String]) -> bool {
    let Some(mut words) = literal_words(words_raw) else {
        return false;
    };
    while !words.is_empty() && env_assignment_guard_re().is_match(&words[0]) {
        words.remove(0);
    }
    shell_reads_stdin(&stdin_program_words(words))
}

fn reads_other_input(redirects: &[(String, String)]) -> bool {
    redirects.iter().any(|(op, _)| op.contains('<'))
}

/// Returns indices of heredocs on `items[index]` whose body a local shell reads as its script.
pub fn shell_script_heredoc_indices(items: &[ShellItem], index: usize) -> Vec<usize> {
    let ShellItem::SimpleCommand {
        words,
        redirects,
        heredocs,
        ..
    } = &items[index]
    else {
        return Vec::new();
    };
    if heredocs.len() != 1 || reads_other_input(redirects) {
        return Vec::new();
    }
    if local_shell_reads_stdin(words) {
        return vec![0];
    }
    let is_cat = matches!(
        literal_words(words).as_deref(),
        Some([a]) if a == "cat"
    ) || matches!(
        literal_words(words).as_deref(),
        Some([a, b]) if a == "cat" && b == "-"
    );
    if is_cat && redirects.is_empty() && index + 1 < items.len() {
        if let ShellItem::SimpleCommand {
            words: r_words,
            redirects: r_redirects,
            separator: r_sep,
            heredocs: r_heredocs,
            ..
        } = &items[index + 1]
        {
            if r_sep == "|"
                && r_heredocs.is_empty()
                && !reads_other_input(r_redirects)
                && local_shell_reads_stdin(r_words)
            {
                return vec![0];
            }
        }
    }
    Vec::new()
}

pub fn literal_heredoc_body_view(command: &str) -> String {
    let view = command_admission_view(command);
    if view == command || view.chars().count() != command.chars().count() {
        return command.to_owned();
    }
    let (intent_view, executable_bodies) = command_stdin_intent_view(command);
    if !executable_bodies.is_empty() || intent_view != view {
        return command.to_owned();
    }
    let cmd_chars: Vec<char> = command.chars().collect();
    let view_chars: Vec<char> = view.chars().collect();
    let mut out = String::with_capacity(command.len());
    let mut start = 0usize;
    while start < cmd_chars.len() {
        let newline = cmd_chars[start..]
            .iter()
            .position(|&c| c == '\n')
            .map(|rel| start + rel);
        let end = newline.map_or(cmd_chars.len(), |nl| nl + 1);
        let hidden = match newline {
            Some(nl) => view_chars[nl] != '\n',
            None => view_chars[start..end] != cmd_chars[start..end],
        };
        if hidden {
            for _ in start..end {
                out.push(' ');
            }
        } else {
            out.extend(&cmd_chars[start..end]);
        }
        start = end;
    }
    out
}

pub fn command_rewrite_text(command: &str) -> Option<RewriteText> {
    let f = |items: &[ShellItem], index: usize| shell_script_heredoc_indices(items, index);
    command_structure::shell_rewrite_text(command, Some(&f)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command_structure::parse_shell_structure;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn shell_input_source_and_command_operand_classify_shell_modes() {
        assert_eq!(
            shell_input_source(&vec_s(&["bash", "-c", "echo hi"])),
            Some(("command", Some("echo hi".into())))
        );
        assert_eq!(
            shell_command_operand(&vec_s(&["sudo", "sh", "-eu", "-c", "ls"])),
            Some(4)
        );
        assert_eq!(
            shell_command_operand(&vec_s(&["env", "A=1", "sh", "-eu", "-c", "ls"])),
            None
        );
        assert_eq!(
            shell_input_source(&vec_s(&["sh", "-s", "--", "arg1"])),
            Some(("stdin", None))
        );
        assert_eq!(shell_input_source(&vec_s(&["bash"])), Some(("stdin", None)));
        assert_eq!(
            shell_input_source(&vec_s(&["bash", "script.sh"])),
            Some(("script", None))
        );
        assert_eq!(shell_input_source(&vec_s(&["python3", "-c", "1"])), None);
        assert_eq!(shell_command_operand(&vec_s(&["bash", "script.sh"])), None);
    }

    #[test]
    fn heredoc_views_distinguish_data_heredocs_from_executable_shell_heredocs() {
        // Non-shell quoted heredoc (python/cat) is masked in admission & literal_heredoc_body_view
        let py_heredoc = "python3 - <<'EOF'\nprint('rm -rf /')\nEOF\n";
        let admission = command_admission_view(py_heredoc);
        assert_eq!(admission.chars().count(), py_heredoc.chars().count());
        assert!(
            !admission.contains("rm -rf /"),
            "data body leaked: {admission:?}"
        );
        let body_view = literal_heredoc_body_view(py_heredoc);
        assert!(!body_view.contains("rm -rf /"), "{body_view:?}");

        // Shell executing heredoc via bash or cat | sh preserves body as executable child
        let bash_heredoc = "bash <<'EOF'\ngit status\nEOF\n";
        let (_intent_view, children) = command_stdin_intent_view(bash_heredoc);
        assert_eq!(children, vec![("git status\n".to_owned(), false)]);
        let items = parse_shell_structure(bash_heredoc).unwrap();
        assert_eq!(shell_script_heredoc_indices(&items, 0), vec![0]);

        let cat_pipe_sh = "cat <<'EOF' | sh\ngit status\nEOF\n";
        let pipe_items = parse_shell_structure(cat_pipe_sh).unwrap();
        assert_eq!(shell_script_heredoc_indices(&pipe_items, 0), vec![0]);

        // Plain cat data heredoc is NOT selected as shell script
        let cat_data = "cat <<'EOF' > out.txt\nrm -rf /\nEOF\n";
        let cat_items = parse_shell_structure(cat_data).unwrap();
        assert!(shell_script_heredoc_indices(&cat_items, 0).is_empty());

        // command_rewrite_text hides data heredoc body but exposes bash script heredoc
        let rw_data = command_rewrite_text(cat_data).unwrap();
        assert!(!rw_data.view.contains("rm -rf /"));
        let rw_bash = command_rewrite_text(bash_heredoc).unwrap();
        assert!(rw_bash.view.contains("git status"));

        // Unclosed heredoc returns unchanged source without panicking
        let unclosed = "python3 - <<'EOF'\nprint(1)\n";
        assert_eq!(command_admission_view(unclosed), unclosed);
    }
}
