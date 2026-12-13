use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use crate::command_structure::ShellItem;
use crate::dangerous_cmd::{
    literal_command_word, shell_source_scripts, stdin_shell_stage, stdin_texts, ProgramView,
    ProgramViews,
};
use crate::shell_lex::shell_source_has_expansion;
use crate::shlex_compat::{posix_basename, posix_glob};

use super::builtins::*;
use super::control_flow::*;
use super::judge::could_run_delete;
use super::lattice::*;
use super::producers::*;
use super::state::*;
use super::word_scan::*;

pub(super) fn command_run_events(
    items: &[ShellItem],
    index: usize,
    words: &[String],
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let aliased = alias_expansions(words, state);
    if let Some(ref exps) = aliased {
        if exps.is_empty() {
            unaliased_run_events(items, index, words, state, ctx, events);
            return;
        }
    }
    let exp_list = match aliased {
        None => {
            let mut lines = vec![words.join(" ")];
            for vals in state.aliases.values() {
                lines.extend(vals.iter().cloned());
            }
            let text = lines.join("\n");
            if could_run_delete(&text) {
                if let Some(ev) = events.as_deref_mut() {
                    ev.push(DeleteEvent::Opaque(text, 0));
                }
            }
            Vec::new()
        }
        Some(v) => v,
    };
    let mut outcomes = Vec::new();
    for (text, names) in exp_list {
        let mut path = state.branch();
        path.alias_active.extend(names);
        alias_text_events(items, index, &text, &mut path, ctx, events.as_deref_mut());
        path.alias_active = state.alias_active.clone();
        outcomes.push(path);
    }
    let mut plain = state.branch();
    unaliased_run_events(items, index, words, &mut plain, ctx, events);
    outcomes.push(plain);
    state.assign(joined_states(outcomes));
}

pub(super) fn alias_text_events(
    items: &[ShellItem],
    index: usize,
    text: &str,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    if let Ok(parsed_id) = ctx.parse_script(text) {
        let parsed = ctx.scripts[parsed_id].clone();
        if parsed.len() == 1 {
            if let ShellItem::SimpleCommand {
                words: pwords,
                redirects,
                heredocs,
                nested,
                ..
            } = &parsed[0]
            {
                if redirects.is_empty() && heredocs.is_empty() && nested.is_empty() {
                    let mut alt_items = items.to_vec();
                    if let ShellItem::SimpleCommand { words, .. } = &mut alt_items[index] {
                        *words = pwords.clone();
                    }
                    command_run_events(&alt_items, index, pwords, state, ctx, events);
                    return;
                }
            }
        }
    }
    delete_text_events(text, state, ctx, events.as_deref_mut());
    for body in stdin_texts(&items[index]) {
        if could_run_delete(&body) {
            if let Some(ev) = events.as_deref_mut() {
                ev.push(DeleteEvent::Opaque(body, 0));
            }
        }
    }
}

pub(super) fn alias_expansions(
    words: &[String],
    state: &DeleteGuardState,
) -> Option<Vec<(String, BTreeSet<String>)>> {
    if state.aliases.is_empty() {
        return Some(Vec::new());
    }
    let mut count = 0usize;
    while count < words.len() && assignment_word_re().is_match(&words[count]) {
        count += 1;
    }
    let mut pending: Vec<(Vec<String>, usize, BTreeSet<String>)> =
        vec![(words[..count].to_vec(), count, BTreeSet::new())];
    let mut expansions: Vec<(String, BTreeSet<String>)> = Vec::new();
    while let Some((head, pos, used)) = pending.pop() {
        let word = words.get(pos).map(String::as_str);
        let values: Vec<String> = match word {
            Some(w) if !used.contains(w) && !state.alias_active.contains(w) => {
                state.aliases.get(w).cloned().unwrap_or_default()
            }
            _ => Vec::new(),
        };
        if !used.is_empty() {
            let mut full = head.clone();
            full.extend(words[pos..].iter().cloned());
            expansions.push((full.join(" "), used.clone()));
        }
        if let Some(w) = word {
            for val in values {
                let mut next_used = used.clone();
                next_used.insert(w.to_owned());
                if val.ends_with(' ') || val.ends_with('\t') {
                    let mut next_head = head.clone();
                    next_head.push(val);
                    pending.push((next_head, pos + 1, next_used));
                } else {
                    let mut full = head.clone();
                    full.push(val);
                    full.extend(words[pos + 1..].iter().cloned());
                    expansions.push((full.join(" "), next_used));
                }
            }
        }
        if expansions.len() + pending.len() > DELETE_BINDING_CAP {
            return None;
        }
    }
    Some(expansions)
}

pub(super) fn unaliased_run_events(
    items: &[ShellItem],
    index: usize,
    words: &[String],
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let prev_elsewhere = state.elsewhere;
    if !prev_elsewhere
        && words
            .iter()
            .any(|w| FOREIGN_FILESYSTEM_RUNNERS.contains(&w.as_str()))
    {
        state.elsewhere = true;
    }
    if let Some(position) = expanding_program_word(words, ctx) {
        expanded_command_events(items, index, words, position, state, ctx, events);
    } else {
        shell_input_events(items, index, words, state, ctx, events.as_deref_mut());
        simple_command_events(words, state, ctx, events);
    }
    state.elsewhere = prev_elsewhere;
}

pub(super) fn program_word_expands(raw: &str) -> bool {
    if shell_source_has_expansion(raw, false) {
        return true;
    }
    if raw.contains('{') {
        match brace_variants(raw) {
            Ok(Some(_)) | Err(ExpandErr::Overflowed) => return true,
            _ => {}
        }
    }
    false
}

pub(super) fn expanding_program_word(words: &[String], ctx: &mut EvalContext) -> Option<usize> {
    if !words
        .iter()
        .any(|w| w.contains('$') || w.contains('`') || w.contains('{'))
    {
        return None;
    }
    let ProgramViews::Known(views) = ctx.views(words) else {
        return None;
    };
    for (_lit, raw) in &views {
        if raw.is_empty() || !program_word_expands(&raw[0]) {
            continue;
        }
        if raw.len() <= words.len() {
            for start in (0..=words.len() - raw.len()).rev() {
                if &words[start..start + raw.len()] == raw.as_slice() {
                    return Some(start);
                }
            }
        }
    }
    None
}

pub(super) fn expanded_command_events(
    items: &[ShellItem],
    index: usize,
    words: &[String],
    position: usize,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let home = state.home.clone();
    default_assignments(&words[..=position], state, &home);
    let alternatives = match expand_word(&words[position], state, &home, true, false) {
        Ok(w) => Some(w.fields()),
        Err(ExpandErr::Deferred) => return,
        Err(ExpandErr::Unenumerable | ExpandErr::Overflowed) => None,
    };
    let mut unknown = alternatives.is_none();
    let mut choices: Vec<Vec<String>> = Vec::new();
    if let Some(alts) = alternatives {
        for (fields, uncertain) in alts {
            let (made, may_be_unknown) = program_word_choices(&fields, &uncertain);
            choices.extend(made);
            unknown = unknown || may_be_unknown;
        }
    }
    if unknown {
        let text = words.join(" ");
        if could_run_delete(&text) {
            if let Some(ev) = events.as_deref_mut() {
                ev.push(DeleteEvent::Opaque(text, 0));
            }
        }
    }
    let mut seen_choices = HashSet::new();
    let deduped_choices: Vec<Vec<String>> = choices
        .into_iter()
        .filter(|c| seen_choices.insert(c.clone()))
        .collect();
    if deduped_choices.len() == 1 && !unknown {
        program_choice_events(
            items,
            index,
            words,
            position,
            &deduped_choices[0],
            state,
            ctx,
            events,
        );
        return;
    }
    let mut outcomes = Vec::new();
    if unknown {
        outcomes.push(state.branch());
    }
    for choice in deduped_choices {
        let mut path = state.branch();
        program_choice_events(
            items,
            index,
            words,
            position,
            &choice,
            &mut path,
            ctx,
            events.as_deref_mut(),
        );
        outcomes.push(path);
    }
    if !outcomes.is_empty() {
        state.assign(joined_states(outcomes));
    }
}

pub(super) fn program_choice_events(
    items: &[ShellItem],
    index: usize,
    words: &[String],
    position: usize,
    choice: &[String],
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    events: Option<&mut Vec<DeleteEvent>>,
) {
    let mut expanded = Vec::with_capacity(words.len() - 1 + choice.len());
    expanded.extend(words[..position].iter().cloned());
    expanded.extend(choice.iter().cloned());
    expanded.extend(words[position + 1..].iter().cloned());
    let mut alt_items = items.to_vec();
    if let ShellItem::SimpleCommand { words: w, .. } = &mut alt_items[index] {
        *w = expanded.clone();
    }
    unaliased_run_events(&alt_items, index, &expanded, state, ctx, events);
}

pub(super) fn program_word_choices(
    fields: &[Field],
    uncertain: &BTreeSet<String>,
) -> (Vec<Vec<String>>, bool) {
    let rest: Vec<String> = fields
        .iter()
        .skip(1)
        .filter(|f| !f.trusted)
        .map(requote_field)
        .collect();
    let has_uncertain = !uncertain.is_empty();
    if fields.is_empty() {
        return (
            if has_uncertain {
                Vec::new()
            } else {
                vec![rest]
            },
            has_uncertain,
        );
    }
    let program = &fields[0];
    if program.trusted || !program.names.is_empty() {
        return (Vec::new(), true);
    }
    if program.glob && has_glob(posix_basename(&program.text)) {
        let mut matches = posix_glob(&program.text);
        matches.sort();
        if matches.is_empty() {
            return (Vec::new(), false);
        }
        let mut choice: Vec<String> = matches.iter().map(|m| shell_quoted(m)).collect();
        choice.extend(rest);
        return (vec![choice], false);
    }
    let mut choice = vec![shell_quoted(&program.text)];
    choice.extend(rest);
    (vec![choice], has_uncertain)
}

pub(super) fn shell_quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

pub(super) fn requote_field(field: &Field) -> String {
    if !field.glob {
        return shell_quoted(&field.text);
    }
    let mut out = String::new();
    let mut buf = String::new();
    for ch in field.text.chars() {
        if matches!(ch, '*' | '?' | '[' | ']') {
            if !buf.is_empty() {
                out.push_str(&shell_quoted(&buf));
                buf.clear();
            }
            out.push(ch);
        } else {
            buf.push(ch);
        }
    }
    if !buf.is_empty() {
        out.push_str(&shell_quoted(&buf));
    }
    out
}

// ── Shell inputs, printed scripts, command environment ──────────────────

pub(super) fn shell_input_events(
    items: &[ShellItem],
    index: usize,
    words: &[String],
    state: &DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let ProgramViews::Known(views) = ctx.views(words) else {
        for text in stdin_texts(&items[index]) {
            if could_run_delete(&text) {
                if let Some(ev) = events.as_deref_mut() {
                    ev.push(DeleteEvent::Opaque(text, 0));
                }
            }
        }
        return;
    };
    let home = &state.home;
    for source in shell_source_scripts(items, index, &views) {
        let Some((text, is_literal)) = source.script else {
            if could_run_delete(&source.raw) {
                if let Some(ev) = events.as_deref_mut() {
                    ev.push(DeleteEvent::Opaque(source.raw, 0));
                }
            }
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        let texts = if !is_literal {
            match script_texts(
                std::slice::from_ref(&source.raw),
                state,
                home,
                source.heredoc,
            ) {
                Ok(t) => t,
                Err(ExpandErr::Deferred) => None,
                Err(_) => None,
            }
        } else {
            None
        };
        let positional = if source.arguments.len() > 1 {
            positional_from(&source.arguments[1..], state, home)
        } else {
            (Vec::new(), BindingVal::Values(Vec::new()))
        };
        let zero = if let Some(arg0) = source.arguments.first() {
            resolve_delete_value(arg0, state, home)
        } else {
            BindingVal::Values(vec![ValueItem::Trusted])
        };
        let reader_words: Vec<String> = match &items[source.reader] {
            ShellItem::SimpleCommand { words, .. } => words.clone(),
            _ => Vec::new(),
        };
        let scripts_to_run = match texts {
            Some(ref t) if !t.is_empty() => t.as_slice(),
            _ => std::slice::from_ref(&text),
        };
        for script in scripts_to_run {
            let mut child = state.child(positional.clone(), zero.clone());
            command_environment(&reader_words, state, &mut child, home);
            delete_text_events(script, &mut child, ctx, events.as_deref_mut());
        }
    }
    printed_script_events(items, index, &views, state, home, ctx, events);
}

pub(super) fn printed_script_events(
    items: &[ShellItem],
    index: usize,
    views: &[ProgramView],
    state: &DeleteGuardState,
    home: &str,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    if views.len() != 1 {
        return;
    }
    let (literal, raw) = &views[0];
    let head = posix_basename(&literal[0]);
    if !is_producer(head) || redirects_output(&items[index]) {
        return;
    }
    let Some(reader) = stdin_shell_stage(items, index) else {
        return;
    };
    let printed = match producer_output(head, literal, raw, state, home) {
        Ok(p) => p,
        Err(ExpandErr::Deferred) => return,
        Err(ExpandErr::Unenumerable | ExpandErr::Overflowed) => {
            let text = raw.join(" ");
            if could_run_delete(&text) {
                if let Some(ev) = events.as_deref_mut() {
                    ev.push(DeleteEvent::Opaque(text, 0));
                }
            }
            return;
        }
    };
    let reader_words: Vec<String> = match &items[reader] {
        ShellItem::SimpleCommand { words, .. } => words.clone(),
        _ => Vec::new(),
    };
    for value in printed {
        let text = text_of(&value);
        if !text.trim().is_empty() {
            let mut child = state.child(
                (Vec::new(), BindingVal::Values(Vec::new())),
                BindingVal::Values(vec![ValueItem::Trusted]),
            );
            command_environment(&reader_words, state, &mut child, home);
            delete_text_events(&text, &mut child, ctx, events.as_deref_mut());
        }
    }
}

pub(super) fn command_environment(
    words: &[String],
    state: &DeleteGuardState,
    child: &mut DeleteGuardState,
    home: &str,
) {
    let mut pos = 0usize;
    while pos < words.len() {
        let word = &words[pos];
        if let Some(caps) = assignment_word_re().captures(word) {
            if caps.get(2).is_none_or(|m| m.as_str().is_empty()) {
                let name = caps.get(1).expect("name").as_str().to_owned();
                let val_start = caps.get(0).expect("m0").end();
                let val = resolve_delete_value(&word[val_start..], state, home);
                child.bindings.insert(name, val);
                pos += 1;
                continue;
            }
        }
        if literal_command_word(word) == "env" {
            pos += 1;
            while pos < words.len() && literal_command_word(&words[pos]).starts_with('-') {
                let opt = literal_command_word(&words[pos]);
                if matches!(opt.as_str(), "-i" | "--ignore-environment" | "-") {
                    child.bindings.clear();
                    child.environment = Some(Rc::new(HashMap::new()));
                } else if matches!(opt.as_str(), "-u" | "--unset") && pos + 1 < words.len() {
                    pos += 1;
                    child.bindings.insert(
                        literal_command_word(&words[pos]),
                        BindingVal::Values(vec![ValueItem::Literal(String::new())]),
                    );
                }
                pos += 1;
            }
            continue;
        }
        return;
    }
}
