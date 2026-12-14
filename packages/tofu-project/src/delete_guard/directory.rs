use std::path::Path;

use crate::dangerous_cmd::literal_command_word;
use crate::shlex_compat::{posix_join, posix_normpath};

use super::lattice::*;
use super::state::*;
use super::word_scan::expand_word;

// ── cd / pushd / popd ───────────────────────────────────────────────────

pub(super) fn directory_operands(literal: &[String], raw: &[String]) -> Vec<String> {
    for pos in 1..literal.len() {
        let word = literal[pos].as_str();
        if word == "--" {
            return raw[pos + 1..].to_vec();
        }
        if !(word.len() > 1
            && word.starts_with('-')
            && word[1..]
                .chars()
                .all(|c| matches!(c, 'L' | 'P' | 'e' | '@')))
        {
            return raw[pos..].to_vec();
        }
    }
    Vec::new()
}

pub(super) fn searches_cdpath(state: &DeleteGuardState, text: &str) -> bool {
    let first = text.split('/').next().unwrap_or("");
    if matches!(first, "." | "..") {
        return false;
    }
    match state.held("CDPATH") {
        BindingVal::Values(v) => v
            .iter()
            .any(|item| !matches!(item, ValueItem::Literal(s) if s.is_empty())),
        _ => true,
    }
}

pub(super) fn cdpath_destinations(
    state: &DeleteGuardState,
    text: &str,
) -> Result<Vec<String>, ExpandErr> {
    let value = state.held("CDPATH");
    let BindingVal::Values(items) = value else {
        return Err(ExpandErr::Unenumerable);
    };
    let mut searches = Vec::with_capacity(items.len());
    for item in items {
        let ValueItem::Literal(s) = item else {
            return Err(ExpandErr::Unenumerable);
        };
        searches.push(s);
    }
    if state.cwd_lost || state.cwds.is_empty() {
        state.cwd_values()?;
        return Err(ExpandErr::Unenumerable);
    }
    let mut destinations = Vec::new();
    for cwd in &state.cwds {
        for search in &searches {
            let mut chosen = None;
            for entry in search.split(':') {
                let candidate = posix_normpath(&posix_join(&posix_join(cwd, entry), text));
                if Path::new(&candidate).is_dir() {
                    chosen = Some(candidate);
                    break;
                }
            }
            let final_dest = chosen.unwrap_or_else(|| posix_normpath(&posix_join(cwd, text)));
            destinations.push(final_dest);
        }
    }
    Ok(destinations)
}

pub(super) fn cd_destinations(
    state: &DeleteGuardState,
    operands: &[String],
    home: &str,
) -> Result<(Vec<String>, bool), ExpandErr> {
    if operands.len() > 1 {
        return Ok((Vec::new(), true));
    }
    let mut raw = if let Some(first) = operands.first() {
        first.as_str()
    } else {
        "\"$HOME\""
    };
    if literal_command_word(raw) == "-" {
        raw = "\"$OLDPWD\"";
    }
    let mut destinations = Vec::new();
    let mut stays = false;
    for (fields, uncertain) in expand_word(raw, state, home, true, false)?.fields() {
        if !uncertain.is_empty() || fields.len() > 1 {
            return Err(ExpandErr::Unenumerable);
        }
        if fields.is_empty() {
            stays = true;
            continue;
        }
        let f = &fields[0];
        if f.trusted || f.glob || !f.names.is_empty() {
            return Err(ExpandErr::Unenumerable);
        }
        if f.text.is_empty() {
            stays = true;
        } else if f.text.starts_with('/') {
            destinations.push(posix_normpath(&f.text));
        } else if searches_cdpath(state, &f.text) {
            destinations.extend(cdpath_destinations(state, &f.text)?);
        } else if state.cwd_lost || state.cwds.is_empty() {
            state.cwd_values()?;
            return Err(ExpandErr::Unenumerable);
        } else {
            for base in &state.cwds {
                destinations.push(posix_normpath(&posix_join(base, &f.text)));
            }
        }
    }
    Ok((destinations, stays))
}

pub(super) fn change_directory(state: &mut DeleteGuardState, operands: &[String], home: &str) {
    let destinations = match cd_destinations(state, operands, home) {
        Ok((dests, _stays)) => Some(dests),
        Err(ExpandErr::Unenumerable | ExpandErr::Deferred | ExpandErr::Overflowed) => None,
    };
    if destinations.as_ref().is_some_and(Vec::is_empty) {
        return;
    }
    let old_pwd = if state.bindings.contains_key("PWD") {
        state.held("PWD")
    } else if state.cwd_lost || state.cwds.is_empty() {
        BindingVal::Dynamic
    } else {
        BindingVal::Values(state.cwds.iter().cloned().map(ValueItem::Literal).collect())
    };
    let entered = destinations.as_ref().map(|d| {
        let mut ded = dedupe_strings(d.iter().cloned());
        ded.truncate(CWD_CAP);
        ded
    });
    if let Some(ref ent) = entered {
        if ent.iter().all(|p| Path::new(p).is_dir()) {
            state.bindings.insert("OLDPWD".into(), old_pwd);
            if state.bindings.contains_key("PWD") {
                state.bindings.insert(
                    "PWD".into(),
                    BindingVal::Values(ent.iter().cloned().map(ValueItem::Literal).collect()),
                );
            }
            state.cwds = ent.clone();
            state.cwd_lost = false;
            return;
        }
    }
    state.cd_outcome = Some(CdOutcome {
        entered,
        old_cwds: state.cwds.clone(),
        old_cwd_lost: state.cwd_lost,
        old_pwd: state.bindings.get("PWD").cloned(),
        old_oldpwd: state.bindings.get("OLDPWD").cloned(),
    });
    let next_oldpwd = join_values(&state.held("OLDPWD"), &old_pwd);
    state.bindings.insert("OLDPWD".into(), next_oldpwd);
    if let Some(cur_pwd) = state.bindings.get("PWD").cloned() {
        let dest_val = match &destinations {
            None => BindingVal::Dynamic,
            Some(d) => BindingVal::Values(
                dedupe_strings(d.iter().cloned())
                    .into_iter()
                    .map(ValueItem::Literal)
                    .collect(),
            ),
        };
        state
            .bindings
            .insert("PWD".into(), join_values(&cur_pwd, &dest_val));
    }
    match destinations {
        None => state.cwd_lost = true,
        Some(d) => {
            let mut combined = d;
            combined.extend(state.cwds.iter().cloned());
            let mut ded = dedupe_strings(combined);
            ded.truncate(CWD_CAP);
            state.cwds = ded;
        }
    }
}
