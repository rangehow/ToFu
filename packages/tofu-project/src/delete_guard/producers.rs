use std::collections::BTreeSet;

use crate::command_structure::{parse_shell_structure, ShellItem};
use crate::dangerous_cmd::{literal_command_word, program_views, ProgramViews};
use crate::shell_lex::shell_words;
use crate::shlex_compat::{lexists, posix_basename, posix_dirname, posix_join, posix_normpath};

use super::directory::*;
use super::lattice::*;
use super::state::*;
use super::word_scan::*;

// ── mktemp helper ───────────────────────────────────────────────────────

pub(super) fn mkstemp_value(source: &str) -> Option<String> {
    let trimmed = source.trim();
    let body = if let Some(rest) = trimmed.strip_prefix("mktemp") {
        rest
    } else {
        trimmed.strip_prefix("command mktemp")?
    };
    let words: Vec<String> = shell_words(body, true, true)
        .ok()?
        .into_iter()
        .map(|w| w.text)
        .collect();
    let mut tmpdir: Option<String> = None;
    let mut index = 0usize;
    while index < words.len() {
        let word = words[index].as_str();
        if matches!(
            word,
            "-d" | "-u" | "-t" | "-q" | "--directory" | "--dry-run" | "--quiet" | "--suffix"
        ) {
            index += 1;
            continue;
        }
        if matches!(word, "-p" | "--tmpdir") {
            if index + 1 >= words.len() {
                return None;
            }
            tmpdir = Some(words[index + 1].clone());
            index += 2;
            continue;
        }
        if let Some(val) = word.strip_prefix("--tmpdir=") {
            tmpdir = Some(val.to_owned());
            index += 1;
            continue;
        }
        if word.starts_with('-') {
            return None;
        }
        index += 1;
    }
    if let Some(ref td) = tmpdir {
        if !td.is_empty() && (!td.contains('/') || !td.starts_with('/')) {
            return None;
        }
    }
    let base = match tmpdir.as_deref() {
        Some(td) if !td.is_empty() => td.trim_end_matches('/'),
        _ => "/tmp",
    };
    Some(posix_join(base, ".tofu-delete-guard-mktemp"))
}

// ── Command substitution producers ──────────────────────────────────────

pub(super) fn redirects_output(item: &ShellItem) -> bool {
    for (operator, _) in item.redirects() {
        if let Some(caps) = output_redirect_re().captures(operator) {
            if caps.get(1).is_none_or(|m| m.as_str() == "1") {
                return true;
            }
        }
    }
    false
}

pub(super) fn substitution_values(
    body: &str,
    state: &DeleteGuardState,
    home: &str,
) -> Result<Vec<ValueItem>, ExpandErr> {
    if let Some(mk) = mkstemp_value(body) {
        return Ok(vec![ValueItem::Literal(mk)]);
    }
    let Ok(items) = parse_shell_structure(body) else {
        return Ok(vec![ValueItem::Dynamic]);
    };
    if items.is_empty()
        || !items.iter().all(|item| {
            matches!(item, ShellItem::SimpleCommand { .. })
                && item.heredocs().is_empty()
                && !redirects_output(item)
        })
    {
        return Ok(vec![ValueItem::Dynamic]);
    }
    let ShellItem::SimpleCommand {
        words: first_words, ..
    } = &items[0]
    else {
        return Ok(vec![ValueItem::Dynamic]);
    };
    let first_lit: Vec<String> = first_words
        .iter()
        .map(|w| literal_command_word(w))
        .collect();
    if items.len() == 2 && first_lit.first().map(String::as_str) == Some("cd") {
        if let ShellItem::SimpleCommand {
            words: second_words,
            separator: second_sep,
            ..
        } = &items[1]
        {
            if matches!(second_sep.as_str(), "&&" | ";" | "\n") {
                let second_lit: Vec<String> = second_words
                    .iter()
                    .map(|w| literal_command_word(w))
                    .collect();
                let second_refs: Vec<&str> = second_lit.iter().map(String::as_str).collect();
                if matches!(
                    second_refs.as_slice(),
                    ["pwd"] | ["pwd", "-L"] | ["pwd", "-P"]
                ) {
                    return directory_output(state, first_words, home, second_sep == "&&");
                }
            }
        }
    }
    if items.len() != 1 {
        return Ok(vec![ValueItem::Dynamic]);
    }
    let ProgramViews::Known(views) = program_views(first_words, 0) else {
        return Ok(vec![ValueItem::Dynamic]);
    };
    if views.len() != 1 {
        return Ok(vec![ValueItem::Dynamic]);
    }
    let (literal, raw) = &views[0];
    producer_output(posix_basename(&literal[0]), literal, raw, state, home)
}

pub(super) fn is_producer(head: &str) -> bool {
    matches!(
        head,
        "pwd" | "echo" | "printf" | "dirname" | "basename" | "git"
    )
}

pub(super) fn producer_output(
    head: &str,
    literal: &[String],
    raw: &[String],
    state: &DeleteGuardState,
    home: &str,
) -> Result<Vec<ValueItem>, ExpandErr> {
    match head {
        "pwd" => pwd_output(state),
        "echo" => echo_output(raw, state, home),
        "printf" => printf_output(raw, state, home),
        "dirname" => dirname_output(raw, state, home),
        "basename" => basename_output(literal, raw, state, home),
        "git" => git_output(literal, raw, state, home),
        _ => Ok(vec![ValueItem::Dynamic]),
    }
}

pub(super) fn pwd_output(state: &DeleteGuardState) -> Result<Vec<ValueItem>, ExpandErr> {
    let Some(cwds) = state.cwd_values()? else {
        return Err(ExpandErr::Unenumerable);
    };
    Ok(cwds.into_iter().map(ValueItem::Literal).collect())
}

pub(super) fn echo_output(
    raw: &[String],
    state: &DeleteGuardState,
    home: &str,
) -> Result<Vec<ValueItem>, ExpandErr> {
    let mut operands: Vec<String> = raw[1..].to_vec();
    while let Some(first) = operands.first() {
        let lit = literal_command_word(first);
        if echo_flag_re().is_match(&lit) {
            operands.remove(0);
            if lit[1..].chars().any(|c| c != 'n') {
                return Ok(vec![ValueItem::Dynamic]);
            }
        } else {
            break;
        }
    }
    let output = joined_output(&operands, state, home, " ")?;
    if output.iter().any(|v| text_of(v).contains('\\')) {
        Ok(vec![ValueItem::Dynamic])
    } else {
        Ok(output)
    }
}

pub(super) fn printf_output(
    raw: &[String],
    state: &DeleteGuardState,
    home: &str,
) -> Result<Vec<ValueItem>, ExpandErr> {
    if raw.len() < 2 {
        return Ok(vec![ValueItem::Dynamic]);
    }
    let formats = expand_word(&raw[1], state, home, false, false)?.values();
    if formats.len() != 1 {
        return Ok(vec![ValueItem::Dynamic]);
    }
    let ValueItem::Literal(fmt_str) = &formats[0] else {
        return Ok(vec![ValueItem::Dynamic]);
    };
    let form = fmt_str.strip_suffix("\\n").unwrap_or(fmt_str);
    if form == "%s" {
        let output = joined_output(&raw[2..], state, home, "")?;
        if output.iter().any(|v| text_of(v).contains('\n')) {
            return Ok(vec![ValueItem::Dynamic]);
        }
        return Ok(output);
    }
    if !form.contains('%') && !form.contains('\\') && raw.len() == 2 {
        return Ok(vec![ValueItem::Literal(form.to_owned())]);
    }
    Ok(vec![ValueItem::Dynamic])
}

pub(super) fn makes_no_field(
    raw: &str,
    state: &DeleteGuardState,
    home: &str,
) -> Result<bool, ExpandErr> {
    let alts = expand_word(raw, state, home, true, false)?.fields();
    Ok(alts
        .iter()
        .all(|(fields, uncertain)| fields.is_empty() && uncertain.is_empty()))
}

pub(super) fn dirname_output(
    raw: &[String],
    state: &DeleteGuardState,
    home: &str,
) -> Result<Vec<ValueItem>, ExpandErr> {
    if raw.len() != 2 {
        return Ok(vec![ValueItem::Dynamic]);
    }
    if makes_no_field(&raw[1], state, home)? {
        return Ok(vec![ValueItem::Literal(String::new())]);
    }
    mapped_output(
        &raw[1],
        state,
        home,
        posix_dirname_shell,
        ValueItem::Trusted,
    )
}

pub(super) fn basename_output(
    literal: &[String],
    raw: &[String],
    state: &DeleteGuardState,
    home: &str,
) -> Result<Vec<ValueItem>, ExpandErr> {
    if raw.len() != 2 && raw.len() != 3 {
        return Ok(vec![ValueItem::Dynamic]);
    }
    if raw.len() == 2 && makes_no_field(&raw[1], state, home)? {
        return Ok(vec![ValueItem::Literal(String::new())]);
    }
    let suffix = if raw.len() == 3 {
        literal[2].as_str()
    } else {
        ""
    };
    mapped_output(
        &raw[1],
        state,
        home,
        |p| posix_basename_shell(p, suffix),
        ValueItem::Dynamic,
    )
}

pub(super) fn git_output(
    literal: &[String],
    raw: &[String],
    state: &DeleteGuardState,
    home: &str,
) -> Result<Vec<ValueItem>, ExpandErr> {
    let mut operands: &[String] = &literal[1..];
    let mut bases: Option<Vec<String>> = None;
    if operands.first().map(String::as_str) == Some("-C") && operands.len() > 1 {
        let (dests, stays) = cd_destinations(state, &raw[2..3], home)?;
        if stays {
            return Ok(vec![ValueItem::Dynamic]);
        }
        bases = Some(dests);
        operands = &operands[2..];
    }
    let op_refs: Vec<&str> = operands.iter().map(String::as_str).collect();
    if op_refs.as_slice() != ["rev-parse", "--show-toplevel"] {
        return Ok(vec![ValueItem::Dynamic]);
    }
    let Some(ref env) = state.environment else {
        return Err(ExpandErr::Deferred);
    };
    if ["GIT_DIR", "GIT_WORK_TREE"].iter().any(|&name| {
        state.bindings.contains_key(name) || env.get(name).is_some_and(|v| !v.is_empty())
    }) {
        return Ok(vec![ValueItem::Dynamic]);
    }
    let resolved_bases = match bases {
        Some(b) => b,
        None => match state.cwd_values()? {
            Some(c) => c,
            None => return Err(ExpandErr::Unenumerable),
        },
    };
    Ok(dedupe_values(
        resolved_bases
            .iter()
            .map(|b| ValueItem::Literal(git_toplevel(b))),
    ))
}

pub(super) fn joined_output(
    raws: &[String],
    state: &DeleteGuardState,
    home: &str,
    separator: &str,
) -> Result<Vec<ValueItem>, ExpandErr> {
    let mut outputs: Vec<(Vec<String>, BTreeSet<String>, bool)> =
        vec![(Vec::new(), BTreeSet::new(), false)];
    for raw in raws {
        let alts = expand_word(raw, state, home, true, false)?.fields();
        if alts.iter().any(|(fields, _)| fields.iter().any(|f| f.glob)) {
            return Ok(vec![ValueItem::Dynamic]);
        }
        let mut next = Vec::new();
        for (texts, names, trusted) in &outputs {
            for (fields, uncertain) in &alts {
                let mut t = texts.clone();
                t.extend(fields.iter().map(|f| f.text.clone()));
                let mut n = names.clone();
                n.extend(uncertain.iter().cloned());
                for f in fields {
                    n.extend(f.names.iter().cloned());
                }
                let tr = *trusted || fields.iter().any(|f| f.trusted);
                next.push((t, n, tr));
                if next.len() > DELETE_BINDING_CAP {
                    return Err(ExpandErr::Overflowed);
                }
            }
        }
        outputs = next;
    }
    Ok(dedupe_values(outputs.into_iter().map(
        |(texts, names, trusted)| field_value(&texts.join(separator), &names, false, trusted),
    )))
}

pub(super) fn mapped_output<F>(
    raw: &str,
    state: &DeleteGuardState,
    home: &str,
    func: F,
    of_unknown: ValueItem,
) -> Result<Vec<ValueItem>, ExpandErr>
where
    F: Fn(&str) -> String,
{
    let mut out = Vec::new();
    for value in expand_word(raw, state, home, false, false)?.values() {
        if matches!(value, ValueItem::Dynamic | ValueItem::Trusted) {
            out.push(of_unknown.clone());
            continue;
        }
        let Some((text, names, glob)) = split_value(&value) else {
            out.push(of_unknown.clone());
            continue;
        };
        if glob {
            out.push(of_unknown.clone());
        } else {
            out.push(field_value(&func(&text), &names, false, false));
        }
    }
    Ok(dedupe_values(out))
}

pub(super) fn posix_dirname_shell(path: &str) -> String {
    let stripped = path.trim_end_matches('/');
    if stripped.is_empty() {
        return if !path.is_empty() {
            "/".into()
        } else {
            ".".into()
        };
    }
    let Some((left, _)) = stripped.rsplit_once('/') else {
        return ".".into();
    };
    let left_trimmed = left.trim_end_matches('/');
    if left_trimmed.is_empty() {
        "/".into()
    } else {
        left_trimmed.to_owned()
    }
}

pub(super) fn posix_basename_shell(path: &str, suffix: &str) -> String {
    let stripped = path.trim_end_matches('/');
    if stripped.is_empty() {
        return if !path.is_empty() {
            "/".into()
        } else {
            String::new()
        };
    }
    let base = stripped.rsplit('/').next().unwrap_or(stripped);
    if !suffix.is_empty() && base != suffix {
        if let Some(trimmed) = base.strip_suffix(suffix) {
            return trimmed.to_owned();
        }
    }
    base.to_owned()
}

pub(super) fn git_toplevel(directory: &str) -> String {
    let mut current = posix_normpath(directory);
    loop {
        if lexists(&posix_join(&current, ".git")) {
            return current;
        }
        let parent = posix_dirname(&current);
        if parent == current {
            return String::new();
        }
        current = parent;
    }
}

pub(super) fn directory_output(
    state: &DeleteGuardState,
    words: &[String],
    home: &str,
    after_success: bool,
) -> Result<Vec<ValueItem>, ExpandErr> {
    let literal: Vec<String> = words.iter().map(|w| literal_command_word(w)).collect();
    let operands = directory_operands(&literal, words);
    let (destinations, stays) = match cd_destinations(state, &operands, home) {
        Ok(res) => res,
        Err(ExpandErr::Unenumerable) => return Ok(vec![ValueItem::Dynamic]),
        Err(e) => return Err(e),
    };
    let mut printed: Vec<ValueItem> = destinations.into_iter().map(ValueItem::Literal).collect();
    if stays || !after_success {
        let Some(cwds) = state.cwd_values()? else {
            return Err(ExpandErr::Unenumerable);
        };
        printed.extend(cwds.into_iter().map(ValueItem::Literal));
    }
    if after_success {
        printed.push(ValueItem::Literal(String::new()));
    }
    Ok(dedupe_values(printed))
}

pub(super) fn script_texts(
    raws: &[String],
    state: &DeleteGuardState,
    home: &str,
    heredoc: bool,
) -> Result<Option<Vec<String>>, ExpandErr> {
    let mut expansion = WordExpansion::new(false);
    for (pos, raw) in raws.iter().enumerate() {
        if pos > 0 {
            expansion.literal(" ", true);
        }
        let vals = match expand_word(raw, state, home, false, heredoc) {
            Ok(w) => w.values(),
            Err(ExpandErr::Deferred) => return Err(ExpandErr::Deferred),
            Err(ExpandErr::Unenumerable | ExpandErr::Overflowed) => return Ok(None),
        };
        match expansion.splice(&vals, None, true, state) {
            Ok(()) => {}
            Err(ExpandErr::Deferred) => return Err(ExpandErr::Deferred),
            Err(ExpandErr::Unenumerable | ExpandErr::Overflowed) => return Ok(None),
        }
    }
    Ok(Some(dedupe_strings(expansion.values().iter().map(text_of))))
}

pub(super) fn resolve_delete_value(raw: &str, state: &DeleteGuardState, home: &str) -> BindingVal {
    match expand_word(raw, state, home, false, false) {
        Ok(w) => value_set(w.values()),
        Err(ExpandErr::Deferred) => BindingVal::Deferred,
        Err(ExpandErr::Overflowed) => BindingVal::Overflow,
        Err(ExpandErr::Unenumerable) => BindingVal::Dynamic,
    }
}

pub(super) fn loop_variable(
    header: &[String],
    state: &DeleteGuardState,
    home: &str,
) -> (Option<String>, BindingVal, bool) {
    let words = &header[1..];
    if words.is_empty() || words[0].starts_with("((") {
        return (None, BindingVal::Dynamic, false);
    }
    let mut values: Vec<ValueItem> = Vec::new();
    let mut runs = false;
    if words.get(1).map(String::as_str) != Some("in") {
        let (prefix, tail) = &state.positional;
        for val in prefix {
            match value_tuple(val) {
                Ok(v) => values.extend(v),
                Err(ExpandErr::Deferred) => {
                    return (Some(words[0].clone()), BindingVal::Deferred, false);
                }
                Err(_) => values.push(ValueItem::Dynamic),
            }
        }
        if !tail.is_empty_tuple() {
            match value_tuple(tail) {
                Ok(v) => values.extend(v),
                Err(ExpandErr::Deferred) => {
                    return (Some(words[0].clone()), BindingVal::Deferred, false);
                }
                Err(_) => values.push(ValueItem::Dynamic),
            }
        }
        runs = !prefix.is_empty();
    } else {
        for raw in &words[2..] {
            let alts = match expand_word(raw, state, home, true, false) {
                Ok(w) => w.fields(),
                Err(ExpandErr::Deferred) => {
                    return (Some(words[0].clone()), BindingVal::Deferred, false);
                }
                Err(ExpandErr::Unenumerable | ExpandErr::Overflowed) => {
                    values.push(ValueItem::Dynamic);
                    continue;
                }
            };
            for (fields, uncertain) in &alts {
                for f in fields {
                    values.push(field_value(&f.text, &f.names, f.glob, f.trusted));
                }
                if !uncertain.is_empty() {
                    values.push(ValueItem::Dynamic);
                }
            }
            if alts
                .iter()
                .all(|(fields, uncertain)| !fields.is_empty() && uncertain.is_empty())
            {
                runs = true;
            }
        }
    }
    let deduped = dedupe_values(values);
    let bval = if deduped.len() == 1 && deduped[0] == ValueItem::Dynamic {
        BindingVal::Dynamic
    } else {
        BindingVal::Values(deduped)
    };
    (Some(words[0].clone()), bval, runs && header[0] == "for")
}
