use std::collections::{HashMap, HashSet};

use crate::dangerous_cmd::{literal_command_word, shell_string_script, trap_action, ProgramViews};
use crate::shlex_compat::posix_basename;

use super::control_flow::*;
use super::directory::*;
use super::judge::could_run_delete;
use super::lattice::*;
use super::producers::*;
use super::state::*;
use super::word_scan::*;

// ── Simple commands, assignments, builtins, functions ───────────────────

pub(super) fn simple_command_events(
    words: &[String],
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    if words.is_empty() {
        return;
    }
    let home = state.home.clone();
    default_assignments(words, state, &home);
    let mut count = 0usize;
    while count < words.len() && assignment_word_re().is_match(&words[count]) {
        count += 1;
    }
    let prefix = &words[..count];
    let rest = &words[count..];
    if rest.is_empty() {
        for token in prefix {
            assign_word(state, token, &home);
        }
        return;
    }
    let head = literal_command_word(&rest[0]);
    if head.starts_with("((") {
        let names: Vec<String> = shell_identifier_re()
            .find_iter(&head)
            .map(|m| m.as_str().to_owned())
            .collect();
        may_change(state, &names);
        return;
    }
    if !prefix.is_empty()
        && (SPECIAL_BUILTINS.contains(&head.as_str()) || state.functions.contains_key(&head))
    {
        persist_prefix(prefix, state, &home);
    }
    if DECLARATION_BUILTINS.contains(&head.as_str()) {
        declaration_builtin(&head, &rest[1..], state, &home, ctx);
        return;
    }
    if matches!(head.as_str(), "break" | "continue" | "return") {
        jump_builtin(&head, &rest[1..], state, ctx);
        return;
    }
    let views = ctx.views(words);
    match views {
        ProgramViews::Unknown => {
            let text = words.join(" ");
            if could_run_delete(&text) {
                if let Some(ev) = events.as_deref_mut() {
                    ev.push(DeleteEvent::Opaque(text, 0));
                }
                let literal: Vec<String> = words.iter().map(|w| literal_command_word(w)).collect();
                for (start, w) in literal.iter().enumerate() {
                    if DELETE_COMMANDS.contains(&posix_basename(w)) {
                        program_delete_events(
                            &literal[start..],
                            &words[start..],
                            state,
                            &home,
                            ctx,
                            events,
                        );
                        break;
                    }
                }
            }
            return;
        }
        ProgramViews::Known(vs) => {
            for (literal, raw) in &vs {
                program_delete_events(literal, raw, state, &home, ctx, events.as_deref_mut());
            }
        }
    }
    if state.functions.contains_key(&head) {
        function_call_events(&head, &rest[1..], prefix, state, &home, ctx, events);
    }
}

pub(super) fn assign_word(state: &mut DeleteGuardState, token: &str, home: &str) {
    let Some(caps) = assignment_word_re().captures(token) else {
        return;
    };
    let name = caps.get(1).expect("name").as_str().to_owned();
    let appending = caps.get(2).is_some_and(|m| !m.as_str().is_empty());
    let val_start = caps.get(0).expect("m0").end();
    let value_str = if appending {
        format!("${{{name}}}{}", &token[val_start..])
    } else {
        token[val_start..].to_owned()
    };
    let resolved = resolve_delete_value(&value_str, state, home);
    state.bindings.insert(name.clone(), resolved);
    if state.allexport == Allexport::On {
        state.exports.insert(name, ExportState::Yes);
    } else if state.allexport == Allexport::Maybe && state.exported(&name) != ExportState::Yes {
        state.exports.insert(name, ExportState::Maybe);
    }
}

pub(super) fn persist_prefix(prefix: &[String], state: &mut DeleteGuardState, home: &str) {
    for token in prefix {
        let Some(caps) = assignment_word_re().captures(token) else {
            continue;
        };
        let name = caps.get(1).expect("name").as_str().to_owned();
        let before = state.held(&name);
        assign_word(state, token, home);
        let after = state
            .bindings
            .get(&name)
            .cloned()
            .unwrap_or(BindingVal::Dynamic);
        state.bindings.insert(name, join_values(&before, &after));
    }
}

pub(super) fn may_change(state: &mut DeleteGuardState, names: &[String]) {
    for name in names {
        let merged = join_values(&state.held(name), &BindingVal::Dynamic);
        state.bindings.insert(name.clone(), merged);
    }
}

pub(super) fn set_dynamic(state: &mut DeleteGuardState, names: &[String]) {
    for name in names {
        if shell_identifier_full_re().is_match(name) {
            state.bindings.insert(name.clone(), BindingVal::Dynamic);
        }
    }
}

pub(super) fn default_assignments(texts: &[String], state: &mut DeleteGuardState, home: &str) {
    for raw in texts {
        for caps in default_assignment_re().captures_iter(raw) {
            let m0 = caps.get(0).expect("m0");
            let Some(end) = parameter_end(raw, m0.start() + 2) else {
                continue;
            };
            if in_single_quotes(raw, m0.start()) {
                continue;
            }
            let name = caps.get(1).expect("name").as_str().to_owned();
            let default_res = expand_word(&raw[m0.end()..end], state, home, false, false);
            let values_res = state.get_value(&name).and_then(|v| value_tuple(&v));
            match (default_res, values_res) {
                (Ok(dw), Ok(values)) => {
                    let default_vals = dw.values();
                    let mut out = Vec::new();
                    for v in values {
                        if may_be_empty(&v) {
                            out.extend(default_vals.iter().cloned());
                        } else {
                            out.push(v);
                        }
                    }
                    state.bindings.insert(name, value_set(dedupe_values(out)));
                }
                _ => {
                    may_change(state, &[name]);
                }
            }
        }
    }
}

pub(super) fn in_single_quotes(raw: &str, byte_index: usize) -> bool {
    let mut quote: Option<char> = None;
    let mut pos = 0usize;
    while pos < byte_index && pos < raw.len() {
        let ch = raw[pos..].chars().next().expect("char");
        if ch == '\\' && quote != Some('\'') {
            pos += 1;
            if pos < raw.len() {
                let next = raw[pos..].chars().next().expect("char");
                pos += next.len_utf8();
            }
            continue;
        }
        if ch == '\'' && quote != Some('"') {
            quote = if quote == Some('\'') {
                None
            } else {
                Some('\'')
            };
        } else if ch == '"' && quote != Some('\'') {
            quote = if quote == Some('"') { None } else { Some('"') };
        }
        pos += ch.len_utf8();
    }
    quote == Some('\'')
}

pub(super) fn declaration_builtin(
    head: &str,
    raws: &[String],
    state: &mut DeleteGuardState,
    home: &str,
    ctx: &mut EvalContext,
) {
    let mut flags: HashSet<String> = HashSet::new();
    let mut operands: &[String] = &[];
    for (pos, raw) in raws.iter().enumerate() {
        let word = literal_command_word(raw);
        if word == "--" {
            operands = &raws[pos + 1..];
            break;
        }
        if word.len() > 1
            && matches!(word.as_bytes()[0], b'-' | b'+')
            && word[1..].chars().all(|c| c.is_alphabetic())
        {
            let prefix = word.chars().next().expect("p");
            for letter in word[1..].chars() {
                flags.insert(format!("{prefix}{letter}"));
            }
            continue;
        }
        operands = &raws[pos..];
        break;
    }
    let exporting = (head == "export" && !flags.contains("-n")) || flags.contains("-x");
    let withdrawing = (head == "export" && flags.contains("-n")) || flags.contains("+x");
    let untracked =
        head != "export" && (flags.contains("-a") || flags.contains("-A") || flags.contains("-n"));
    let local_exit =
        if head == "local" || (matches!(head, "declare" | "typeset") && !flags.contains("-g")) {
            state.jumps.call
        } else {
            None
        };
    for raw in operands {
        let matched = assignment_word_re().captures(raw);
        let name = match &matched {
            Some(c) => c.get(1).expect("name").as_str().to_owned(),
            None => literal_command_word(raw),
        };
        if !shell_identifier_full_re().is_match(&name) {
            continue;
        }
        if flags.contains("-f") {
            if exporting {
                state.exported_functions.insert(name);
            }
            continue;
        }
        if let Some(call_id) = local_exit {
            let held = state.held(&name);
            let exits = &mut ctx.exits[call_id];
            match exits.saved.get(&name).cloned() {
                Some(prev) => {
                    exits.saved.insert(name.clone(), join_values(&prev, &held));
                }
                None => {
                    exits.saved.insert(name.clone(), held);
                }
            }
        }
        if matched.is_some() && untracked {
            state.bindings.insert(name.clone(), BindingVal::Dynamic);
        } else if matched.is_some() {
            assign_word(state, raw, home);
        } else if local_exit.is_some() {
            let merged = join_values(
                &state.held(&name),
                &BindingVal::Values(vec![ValueItem::Literal(String::new())]),
            );
            state.bindings.insert(name.clone(), merged);
        }
        if exporting || withdrawing {
            state.exports.insert(
                name,
                if exporting {
                    ExportState::Yes
                } else {
                    ExportState::No
                },
            );
        }
    }
}

pub(super) fn jump_builtin(
    head: &str,
    arguments: &[String],
    state: &DeleteGuardState,
    ctx: &mut EvalContext,
) {
    if head == "return" {
        if let Some(call_id) = state.jumps.call {
            ctx.exits[call_id].reach("returns", state);
        }
        return;
    }
    let loops = &state.jumps.loops;
    let count_str = arguments.first().map(String::as_str).unwrap_or("1");
    let target_loops: &[ExitId] =
        if !count_str.is_empty() && count_str.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(n) = count_str.parse::<usize>() {
                if n > 0 && !loops.is_empty() {
                    let idx = loops.len().saturating_sub(n);
                    &loops[idx..=idx]
                } else {
                    loops
                }
            } else {
                loops
            }
        } else {
            loops
        };
    let kind = if head == "break" {
        "breaks"
    } else {
        "continues"
    };
    for &exit_id in target_loops {
        ctx.exits[exit_id].reach(kind, state);
    }
}

pub(super) fn function_call_events(
    name: &str,
    arguments: &[String],
    prefix: &[String],
    state: &mut DeleteGuardState,
    home: &str,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let positional = positional_from(arguments, state, home);
    let defs = state.functions.get(name).cloned().unwrap_or_default();
    let mut outcomes = Vec::new();
    for def_opt in defs {
        let mut path = state.branch();
        match def_opt {
            Some(def_id) if state.calls.contains(&def_id) => {
                if let Some(ev) = events.as_deref_mut() {
                    ev.push(DeleteEvent::Recursion(name.to_owned()));
                }
            }
            Some(def_id) => {
                let exit_id = ctx.new_exits();
                path.jumps = Jumps {
                    loops: state.jumps.loops.clone(),
                    call: Some(exit_id),
                };
                path.calls.insert(def_id);
                path.positional = positional.clone();
                for token in prefix {
                    assign_word(&mut path, token, home);
                }
                let body = ctx.defs[def_id].body.clone();
                let def_script = ctx.defs[def_id].script_id;
                node_events(&body, def_script, &mut path, ctx, events.as_deref_mut());
                ctx.exits[exit_id].join_into(&mut path, &["returns"]);
                let saved: Vec<(String, BindingVal)> = ctx.exits[exit_id]
                    .saved
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                for (local, saved_val) in saved {
                    let cur = path.held(&local);
                    path.bindings.insert(local, join_values(&saved_val, &cur));
                }
                path.jumps = state.jumps.clone();
                path.calls = state.calls.clone();
                path.positional = state.positional.clone();
            }
            None => {}
        }
        outcomes.push(path);
    }
    if !outcomes.is_empty() {
        state.assign(joined_states(outcomes));
    }
}

pub(super) fn builtin_options(
    literal: &[String],
    value_letters: &str,
) -> (HashMap<char, Vec<String>>, Vec<String>) {
    let mut values: HashMap<char, Vec<String>> = HashMap::new();
    let mut pos = 1usize;
    while pos < literal.len() {
        let word = &literal[pos];
        if word == "--" {
            pos += 1;
            break;
        }
        if word.len() < 2 || !word.starts_with('-') {
            break;
        }
        let chars: Vec<(usize, char)> = word.char_indices().collect();
        for &(byte_idx, letter) in &chars[1..] {
            if value_letters.contains(letter) {
                let mut val = word[byte_idx + letter.len_utf8()..].to_owned();
                if val.is_empty() && pos + 1 < literal.len() {
                    pos += 1;
                    val = literal[pos].clone();
                }
                values.entry(letter).or_default().push(val);
                break;
            }
        }
        pos += 1;
    }
    (values, literal[pos..].to_vec())
}

pub(super) fn program_delete_events(
    literal: &[String],
    raw: &[String],
    state: &mut DeleteGuardState,
    home: &str,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    if literal.is_empty() {
        return;
    }
    let head = posix_basename(&literal[0]);
    match head {
        "cd" => {
            change_directory(state, &directory_operands(literal, raw), home);
            return;
        }
        "pushd" => {
            let operands = directory_operands(literal, raw);
            if operands.len() == 1
                && !pushd_stack_arg_re().is_match(&literal_command_word(&operands[0]))
            {
                change_directory(state, &operands, home);
            } else {
                popd_effect(state);
            }
            return;
        }
        "popd" => {
            popd_effect(state);
            return;
        }
        "eval" => {
            eval_events(raw, state, home, ctx, events);
            return;
        }
        "source" | "." => {
            let keys: Vec<String> = state.bindings.keys().cloned().collect();
            may_change(state, &keys);
            return;
        }
        "unset" => {
            let functions = literal[1..].iter().any(|w| w == "-f");
            for name in &literal[1..] {
                if !shell_identifier_full_re().is_match(name) {
                    continue;
                }
                if functions {
                    state.functions.remove(name);
                } else {
                    state.bindings.insert(
                        name.clone(),
                        BindingVal::Values(vec![ValueItem::Literal(String::new())]),
                    );
                }
            }
            return;
        }
        "read" => {
            let (vals, mut operands) = builtin_options(literal, "adinNptu");
            if let Some(a_vals) = vals.get(&'a') {
                operands.extend(a_vals.iter().cloned());
            }
            if operands.is_empty() {
                operands.push("REPLY".into());
            }
            set_dynamic(state, &operands);
            return;
        }
        "getopts" => {
            let mut names: Vec<String> = literal.get(2).into_iter().cloned().collect();
            names.push("OPTARG".into());
            names.push("OPTIND".into());
            set_dynamic(state, &names);
            return;
        }
        "printf" => {
            let (vals, _) = builtin_options(literal, "v");
            if let Some(v_vals) = vals.get(&'v') {
                set_dynamic(state, v_vals);
            }
            return;
        }
        "mapfile" | "readarray" => {
            let (_, operands) = builtin_options(literal, "dnOsuCc");
            let names = if let Some(first) = operands.first() {
                vec![first.clone()]
            } else {
                vec!["MAPFILE".into()]
            };
            set_dynamic(state, &names);
            return;
        }
        "let" => {
            let names: Vec<String> = literal[1..]
                .iter()
                .flat_map(|w| {
                    shell_identifier_re()
                        .find_iter(w)
                        .map(|m| m.as_str().to_owned())
                })
                .collect();
            may_change(state, &names);
            return;
        }
        "set" => {
            set_effect(literal, raw, state, home);
            return;
        }
        "shift" => {
            let count_str = literal.get(1).map(String::as_str).unwrap_or("1");
            let count = if !count_str.is_empty() && count_str.chars().all(|c| c.is_ascii_digit()) {
                count_str.parse::<usize>().ok()
            } else {
                None
            };
            shift_positional(state, count);
            return;
        }
        "trap" => {
            trap_effect(raw, state, home, ctx, events);
            return;
        }
        "alias" => {
            alias_effect(raw, state, home, events);
            return;
        }
        _ => {}
    }

    if !DELETE_COMMANDS.contains(&head) {
        return;
    }
    let is_rmdir = head == "rmdir";
    let mut end_of_options = false;
    for (lit_word, raw_word) in literal[1..].iter().zip(raw[1..].iter()) {
        if !end_of_options {
            if lit_word == "--" {
                end_of_options = true;
                continue;
            }
            if lit_word.starts_with('-') {
                continue;
            }
        }
        if let Some(ev) = events.as_deref_mut() {
            if is_rmdir {
                ev.push(DeleteEvent::EmptyDirectory(
                    raw_word.clone(),
                    state.branch(),
                ));
            } else {
                ev.push(DeleteEvent::Operand(raw_word.clone(), state.branch()));
            }
        }
    }
}

pub(super) fn popd_effect(state: &mut DeleteGuardState) {
    state.cwd_lost = true;
    let cwd_val = if state.cwds.is_empty() {
        BindingVal::Dynamic
    } else {
        BindingVal::Values(state.cwds.iter().cloned().map(ValueItem::Literal).collect())
    };
    let next_oldpwd = join_values(&state.held("OLDPWD"), &cwd_val);
    state.bindings.insert("OLDPWD".into(), next_oldpwd);
    if state.bindings.contains_key("PWD") {
        state.bindings.insert("PWD".into(), BindingVal::Dynamic);
    }
}

pub(super) fn eval_events(
    raw: &[String],
    state: &mut DeleteGuardState,
    home: &str,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let texts = match script_texts(&raw[1..], state, home, false) {
        Ok(t) => t,
        Err(ExpandErr::Deferred) => return,
        Err(_) => None,
    };
    let Some(texts) = texts else {
        let text = raw[1..].join(" ");
        if could_run_delete(&text) {
            if let Some(ev) = events.as_deref_mut() {
                ev.push(DeleteEvent::Opaque(text, 0));
            }
        }
        return;
    };
    let mut outcomes = Vec::new();
    for text in texts {
        let mut path = state.branch();
        delete_text_events(&text, &mut path, ctx, events.as_deref_mut());
        outcomes.push(path);
    }
    if !outcomes.is_empty() {
        state.assign(joined_states(outcomes));
    }
}

pub(super) fn set_effect(
    literal: &[String],
    raw: &[String],
    state: &mut DeleteGuardState,
    home: &str,
) {
    let mut pos = 1usize;
    while pos < literal.len() {
        let word = literal[pos].as_str();
        if matches!(word, "--" | "-") {
            state.positional = positional_from(&raw[pos + 1..], state, home);
            return;
        }
        if matches!(word, "-o" | "+o") {
            if literal.get(pos + 1).map(String::as_str) == Some("allexport") {
                state.allexport = if word == "-o" {
                    Allexport::On
                } else {
                    Allexport::Off
                };
            }
            pos += 2;
            continue;
        }
        if word.len() > 1 && matches!(word.as_bytes()[0], b'-' | b'+') {
            if word[1..].contains('a') {
                state.allexport = if word.starts_with('-') {
                    Allexport::On
                } else {
                    Allexport::Off
                };
            }
            pos += 1;
            continue;
        }
        state.positional = positional_from(&raw[pos..], state, home);
        return;
    }
}

pub(super) fn trap_effect(
    raw: &[String],
    state: &mut DeleteGuardState,
    home: &str,
    ctx: &mut EvalContext,
    events: Option<&mut Vec<DeleteEvent>>,
) {
    let Some(action) = trap_action(raw) else {
        return;
    };
    let texts = match shell_string_script(&action) {
        None => None,
        Some((script, true)) => Some(vec![script]),
        Some((_, false)) => match script_texts(std::slice::from_ref(&action), state, home, false) {
            Ok(t) => t,
            Err(ExpandErr::Deferred) => return,
            Err(_) => None,
        },
    };
    let Some(texts) = texts else {
        if could_run_delete(&action) {
            if let Some(ev) = events {
                ev.push(DeleteEvent::Opaque(action, 0));
            }
        }
        return;
    };
    for text in texts {
        if !text.trim().is_empty() {
            let trap_id = ctx.intern_trap(&text);
            ctx.traps[trap_id].observe(state);
            if !state.traps.contains(&trap_id) {
                state.traps.push(trap_id);
            }
        }
    }
}

pub(super) fn alias_effect(
    raw: &[String],
    state: &mut DeleteGuardState,
    home: &str,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    for word in &raw[1..] {
        let texts = match script_texts(std::slice::from_ref(word), state, home, false) {
            Ok(t) => t,
            Err(ExpandErr::Deferred) => continue,
            Err(_) => None,
        };
        let Some(texts) = texts else {
            if could_run_delete(word) {
                if let Some(ev) = events.as_deref_mut() {
                    ev.push(DeleteEvent::Opaque(word.clone(), 0));
                }
            }
            continue;
        };
        for text in texts {
            if let Some((name, val)) = text.split_once('=') {
                if alias_name_full_re().is_match(name) {
                    let entry = state.aliases.entry(name.to_owned()).or_default();
                    let v = val.to_owned();
                    if !entry.contains(&v) {
                        entry.push(v);
                    }
                }
            }
        }
    }
}
