use std::collections::HashSet;

use crate::command_structure::{AndOr, CompoundParts, ControlNode, Pipeline, ShellItem};
use crate::dangerous_cmd::literal_command_word;

use super::command_dispatch::*;
use super::judge::could_run_delete;
use super::lattice::*;
use super::producers::*;
use super::state::*;

// ── Control-flow event walker ───────────────────────────────────────────

pub(super) fn command_events(
    root_script: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
) -> Vec<DeleteEvent> {
    let mut events = Vec::new();
    delete_events(root_script, state, ctx, Some(&mut events));
    let mut judged: HashSet<TrapId> = HashSet::new();
    while judged.len() < ctx.traps.len() {
        let total = ctx.traps.len();
        for trap_id in 0..total {
            if judged.insert(trap_id) {
                let text = ctx.traps[trap_id].text.clone();
                if let Some(seen) = ctx.traps[trap_id].seen.as_ref() {
                    let mut forked = seen.fork();
                    delete_text_events(&text, &mut forked, ctx, Some(&mut events));
                }
            }
        }
    }
    events
}

pub(super) fn delete_text_events(
    text: &str,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    match ctx.parse_script(text) {
        Err((_, offset)) => {
            if could_run_delete(text) {
                if let Some(ev) = events.as_deref_mut() {
                    ev.push(DeleteEvent::Opaque(text.to_owned(), offset));
                }
            }
        }
        Ok(script_id) => delete_events(script_id, state, ctx, events),
    }
}

pub(super) fn delete_events(
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    events: Option<&mut Vec<DeleteEvent>>,
) {
    let ctrl = ctx.controls[script_id].clone();
    match ctrl {
        None => unstructured_events(script_id, state, ctx, events),
        Some(and_ors) => list_events(&and_ors, script_id, state, ctx, events),
    }
}

pub(super) fn list_events(
    script: &[AndOr],
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    for and_or in script {
        if and_or.background {
            let mut forked = state.fork();
            and_or_events(and_or, script_id, &mut forked, ctx, events.as_deref_mut());
        } else {
            and_or_events(and_or, script_id, state, ctx, events.as_deref_mut());
        }
    }
}

pub(super) fn and_or_events(
    and_or: &AndOr,
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let Some(((_, first), rest)) = and_or.pipelines.split_first() else {
        return;
    };
    if rest.is_empty() {
        pipeline_events(first, script_id, state, ctx, events);
        return;
    }
    state.cd_outcome = None;
    pipeline_events(first, script_id, state, ctx, events.as_deref_mut());
    let items = ctx.scripts[script_id].clone();
    let (mut succeeded, mut failed) = outcomes_after(first, &items, state.branch());
    // Wait: `succeeded` is `Some(s)`, `failed` is `Some(f)`
    for (operator, pipeline) in rest {
        let Some(mut runs) = (if operator == "&&" {
            succeeded.take()
        } else {
            failed.take()
        }) else {
            continue;
        };
        let leaves = pipeline_leaves(pipeline, &runs);
        runs.cd_outcome = None;
        pipeline_events(pipeline, script_id, &mut runs, ctx, events.as_deref_mut());
        let (ran_ok, ran_failed) = if leaves {
            (None, None)
        } else {
            outcomes_after(pipeline, &items, runs)
        };
        if operator == "&&" {
            succeeded = ran_ok;
            failed = union_states(failed, ran_failed);
        } else {
            succeeded = union_states(succeeded, ran_ok);
            failed = ran_failed;
        }
    }
    if let Some(final_state) = union_states(succeeded, failed) {
        state.assign(final_state);
    }
}

pub(super) fn outcomes_after(
    pipeline: &Pipeline,
    items: &[ShellItem],
    mut state: DeleteGuardState,
) -> (Option<DeleteGuardState>, Option<DeleteGuardState>) {
    let outcome = state.cd_outcome.take();
    let mut failed = state.branch();
    if let Some(cd) = outcome {
        if pipeline.commands.len() == 1 {
            if let ControlNode::ItemRun { index, words } = &pipeline.commands[0] {
                if let Some(ent) = cd.entered {
                    state.cwds = ent;
                    state.cwd_lost = false;
                }
                failed.cwds = cd.old_cwds;
                failed.cwd_lost = cd.old_cwd_lost;
                match cd.old_pwd {
                    None => {
                        failed.bindings.remove("PWD");
                    }
                    Some(v) => {
                        failed.bindings.insert("PWD".into(), v);
                    }
                }
                match cd.old_oldpwd {
                    None => {
                        failed.bindings.remove("OLDPWD");
                    }
                    Some(v) => {
                        failed.bindings.insert("OLDPWD".into(), v);
                    }
                }
                if is_negated(*index, words.as_deref(), items) {
                    return (Some(failed), Some(state));
                }
            }
        }
    }
    (Some(state), Some(failed))
}

pub(super) fn is_negated(index: usize, run_words: Option<&[String]>, items: &[ShellItem]) -> bool {
    let ShellItem::SimpleCommand { words, .. } = &items[index] else {
        return false;
    };
    let run_len = run_words.map_or(0, |w| w.len());
    let prefix_len = words.len().saturating_sub(run_len);
    words[..prefix_len]
        .iter()
        .filter(|w| w.as_str() == "!")
        .count()
        % 2
        == 1
}

pub(super) fn union_states(
    mine: Option<DeleteGuardState>,
    theirs: Option<DeleteGuardState>,
) -> Option<DeleteGuardState> {
    match (mine, theirs) {
        (None, t) => t,
        (Some(mut m), Some(t)) => {
            m.join(&t);
            Some(m)
        }
        (Some(m), None) => Some(m),
    }
}

pub(super) fn joined_states(states: Vec<DeleteGuardState>) -> DeleteGuardState {
    let mut iter = states.into_iter();
    let mut joined = iter.next().expect("non-empty states");
    for s in iter {
        joined.join(&s);
    }
    joined
}

pub(super) fn pipeline_leaves(pipeline: &Pipeline, state: &DeleteGuardState) -> bool {
    if pipeline.commands.len() != 1 {
        return false;
    }
    match &pipeline.commands[0] {
        ControlNode::Compound { kind, parts, .. } => {
            if kind != "group" {
                return false;
            }
            let CompoundParts::Group { body } = parts else {
                return false;
            };
            let Some(last) = body.last() else {
                return false;
            };
            last.pipelines.len() == 1
                && !last.background
                && pipeline_leaves(&last.pipelines[0].1, state)
        }
        ControlNode::ItemRun { words, .. } => {
            let non_assign: Vec<&String> = words
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .filter(|w| !assignment_word_re().is_match(w))
                .collect();
            let Some(first) = non_assign.first() else {
                return false;
            };
            let head = literal_command_word(first);
            if head == "exit" {
                return true;
            }
            if head == "return" {
                return state.jumps.call.is_some();
            }
            matches!(head.as_str(), "break" | "continue") && !state.jumps.loops.is_empty()
        }
    }
}

pub(super) fn pipeline_events(
    pipeline: &Pipeline,
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    if pipeline.commands.len() == 1 {
        node_events(&pipeline.commands[0], script_id, state, ctx, events);
        return;
    }
    for node in &pipeline.commands {
        let mut forked = state.fork();
        node_events(node, script_id, &mut forked, ctx, events.as_deref_mut());
    }
}

pub(super) fn node_events(
    node: &ControlNode,
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    match node {
        ControlNode::ItemRun { index, words } => {
            item_events(*index, words.as_deref(), script_id, state, ctx, events);
        }
        ControlNode::Compound { kind, parts, items } => {
            for &idx in items {
                nested_events(script_id, idx, state, ctx, events.as_deref_mut());
            }
            match (kind.as_str(), parts) {
                ("group", CompoundParts::Group { body }) => {
                    list_events(body, script_id, state, ctx, events);
                }
                ("if", CompoundParts::If { clauses, else_body }) => {
                    if_events(clauses, else_body.as_deref(), script_id, state, ctx, events);
                }
                ("while" | "until", CompoundParts::Loop { condition, body }) => {
                    while_events(condition, body, script_id, state, ctx, events);
                }
                ("for", CompoundParts::For { header, body }) => {
                    for_events(header, body, script_id, state, ctx, events);
                }
                ("case", CompoundParts::Case { clauses }) => {
                    case_events(clauses, script_id, state, ctx, events);
                }
                ("function", CompoundParts::Function { name, body }) => {
                    if SHELL_CALLED_FUNCTIONS.contains(&name.as_str()) {
                        let mut forked = state.fork();
                        node_events(body, script_id, &mut forked, ctx, events);
                    }
                    let def_id = ctx.intern_def(script_id, items, body);
                    state.functions.insert(name.clone(), vec![Some(def_id)]);
                }
                _ => {}
            }
        }
    }
}

pub(super) fn nested_events(
    script_id: ScriptId,
    item_idx: usize,
    state: &DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let items = ctx.scripts[script_id].clone();
    let item = &items[item_idx];
    for (k, sub) in item.nested().iter().enumerate() {
        let sub_id = ctx.intern_subscript(SubScriptKey::Nested(script_id, item_idx, k), sub);
        let mut forked = state.fork();
        delete_events(sub_id, &mut forked, ctx, events.as_deref_mut());
    }
    for (h, hd) in item.heredocs().iter().enumerate() {
        for (k, sub) in hd.nested.iter().enumerate() {
            let sub_id =
                ctx.intern_subscript(SubScriptKey::HeredocNested(script_id, item_idx, h, k), sub);
            let mut forked = state.fork();
            delete_events(sub_id, &mut forked, ctx, events.as_deref_mut());
        }
    }
}

pub(super) fn item_events(
    index: usize,
    run_words: Option<&[String]>,
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    nested_events(script_id, index, state, ctx, events.as_deref_mut());
    let items = ctx.scripts[script_id].clone();
    match &items[index] {
        ShellItem::Subshell { body, .. } => {
            let sub_id = ctx.intern_subscript(SubScriptKey::Subshell(script_id, index), body);
            let mut forked = state.fork();
            delete_events(sub_id, &mut forked, ctx, events);
        }
        ShellItem::SimpleCommand { .. } => {
            let words = run_words.unwrap_or(&[]);
            command_run_events(&items, index, words, state, ctx, events);
        }
        _ => {}
    }
    for &trap_id in &state.traps {
        ctx.traps[trap_id].observe(state);
    }
}

pub(super) fn if_events(
    clauses: &[(Vec<AndOr>, Vec<AndOr>)],
    else_body: Option<&[AndOr]>,
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let mut outcomes = Vec::new();
    for (condition, body) in clauses {
        list_events(condition, script_id, state, ctx, events.as_deref_mut());
        let mut taken = state.branch();
        list_events(body, script_id, &mut taken, ctx, events.as_deref_mut());
        outcomes.push(taken);
    }
    let mut rest = state.branch();
    if let Some(eb) = else_body {
        list_events(eb, script_id, &mut rest, ctx, events);
    }
    outcomes.push(rest);
    state.assign(joined_states(outcomes));
}

pub(super) fn in_loop(
    head: &DeleteGuardState,
    state: &DeleteGuardState,
    exit_id: ExitId,
) -> DeleteGuardState {
    let mut path = head.branch();
    let mut loops = state.jumps.loops.clone();
    loops.push(exit_id);
    path.jumps = Jumps {
        loops,
        call: state.jumps.call,
    };
    path
}

pub(super) fn loop_head<F>(
    state: &DeleteGuardState,
    exit_id: ExitId,
    ctx: &mut EvalContext,
    mut iteration: F,
) -> DeleteGuardState
where
    F: FnMut(&mut DeleteGuardState, &mut EvalContext),
{
    let mut head = state.branch();
    loop {
        let mut path = in_loop(&head, state, exit_id);
        iteration(&mut path, ctx);
        let mut merged = head.branch();
        merged.join(&path);
        ctx.exits[exit_id].join_into(&mut merged, &["continues"]);
        if merged.signature() == head.signature() {
            return head;
        }
        head = merged;
    }
}

pub(super) fn while_events(
    condition: &[AndOr],
    body: &[AndOr],
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let exit_id = ctx.new_exits();
    let head = loop_head(state, exit_id, ctx, |path, c| {
        list_events(condition, script_id, path, c, None);
        list_events(body, script_id, path, c, None);
    });
    let mut path = in_loop(&head, state, exit_id);
    list_events(condition, script_id, &mut path, ctx, events.as_deref_mut());
    let mut leaving = path.branch();
    list_events(body, script_id, &mut path, ctx, events);
    ctx.exits[exit_id].join_into(&mut leaving, &["breaks"]);
    state.assign(leaving);
}

pub(super) fn for_events(
    header: &[String],
    body: &[AndOr],
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    events: Option<&mut Vec<DeleteEvent>>,
) {
    let (name, values, runs) = loop_variable(header, state, &state.home);
    if values.is_empty_tuple() {
        return;
    }
    let exit_id = ctx.new_exits();
    let head = loop_head(state, exit_id, ctx, |path, c| {
        if let Some(ref n) = name {
            path.bindings.insert(n.clone(), values.clone());
        }
        list_events(body, script_id, path, c, None);
    });
    let mut path = in_loop(&head, state, exit_id);
    if let Some(ref n) = name {
        path.bindings.insert(n.clone(), values);
    }
    list_events(body, script_id, &mut path, ctx, events);
    ctx.exits[exit_id].join_into(&mut path, &["continues", "breaks"]);
    if !runs {
        path.join(&head);
    }
    state.assign(path);
}

pub(super) fn case_events(
    clauses: &[(usize, Vec<AndOr>, String)],
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let items = ctx.scripts[script_id].clone();
    let mut outcomes = Vec::new();
    let mut carried: Option<DeleteGuardState> = None;
    let mut matches_all = false;
    for (marker, body, terminator) in clauses {
        let mut path = state.branch();
        if let Some(ref c) = carried {
            path.join(c);
        }
        nested_events(script_id, *marker, &path, ctx, events.as_deref_mut());
        list_events(body, script_id, &mut path, ctx, events.as_deref_mut());
        if let ShellItem::CaseClause { patterns, .. } = &items[*marker] {
            if patterns.iter().any(|p| p == "*") {
                matches_all = true;
            }
        }
        if matches!(terminator.as_str(), ";&" | ";;&") {
            carried = Some(match carried {
                None => path.branch(),
                Some(mut prev) => {
                    prev.join(&path);
                    prev
                }
            });
        }
        outcomes.push(path);
    }
    if !matches_all {
        outcomes.push(state.branch());
    }
    state.assign(joined_states(outcomes));
}

pub(super) fn unstructured_events(
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let items_len = ctx.scripts[script_id].len();
    let exit_id = ctx.new_exits();
    let head = loop_head(state, exit_id, ctx, |path, c| {
        for idx in 0..items_len {
            let mut step = path.branch();
            unstructured_item_events(script_id, idx, &mut step, c, None);
            path.join(&step);
        }
    });
    let mut path = head.branch();
    for idx in 0..items_len {
        let mut step = path.branch();
        unstructured_item_events(script_id, idx, &mut step, ctx, events.as_deref_mut());
        path.join(&step);
    }
    state.assign(path);
}

pub(super) fn unstructured_item_events(
    script_id: ScriptId,
    index: usize,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    nested_events(script_id, index, state, ctx, events.as_deref_mut());
    let items = ctx.scripts[script_id].clone();
    match &items[index] {
        ShellItem::Subshell { body, .. } => {
            let sub_id = ctx.intern_subscript(SubScriptKey::Subshell(script_id, index), body);
            let mut forked = state.fork();
            delete_events(sub_id, &mut forked, ctx, events);
        }
        ShellItem::SimpleCommand {
            words: raw_words, ..
        } => {
            let mut words = raw_words.clone();
            while words
                .first()
                .is_some_and(|w| UNPAIRED_SYNTAX.contains(&w.as_str()))
            {
                words.remove(0);
            }
            if matches!(words.first().map(String::as_str), Some("for" | "select")) {
                shell_input_events(&items, index, &words, state, ctx, events);
                let (name, values, _runs) = loop_variable(&words, state, &state.home);
                if let Some(n) = name {
                    if !values.is_empty_tuple() {
                        state.bindings.insert(n, values);
                    }
                }
                return;
            }
            command_run_events(&items, index, &words, state, ctx, events);
        }
        _ => {}
    }
}
