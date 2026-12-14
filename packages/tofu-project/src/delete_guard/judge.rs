use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::shlex_compat::{
    checkout_chain, lexists, posix_glob, posix_join, posix_normpath, posix_realpath,
};

use super::control_flow::*;
use super::lattice::*;
use super::state::*;
use super::word_scan::*;

pub fn could_run_delete(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let bytes = text.as_bytes();
    for word in ["rm", "unlink"] {
        let mut search = 0usize;
        while let Some(rel) = text[search..].find(word) {
            let start = search + rel;
            let mut end = start + word.len();
            if word == "rm" && text[end..].starts_with("dir") {
                end += 3;
            }
            let left_joins = start > 0 && {
                let prev = text[..start].chars().next_back().expect("prev");
                joins_word(prev)
            };
            let right_joins = end < bytes.len() && {
                let next = text[end..].chars().next().expect("next");
                joins_word(next)
            };
            if !left_joins && !right_joins {
                return true;
            }
            search = start + 1;
        }
    }
    false
}

pub(super) fn joins_word(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '.' | '-')
}

pub(super) fn candidate_depth(path: &str) -> (String, usize) {
    let (raw, glob) = match path.strip_suffix(GLOB_MARK) {
        Some(stripped) => (stripped, true),
        None => (path, false),
    };
    let mut normalized = posix_normpath(raw);
    if glob {
        let mut components: Vec<&str> = normalized.split('/').filter(|c| !c.is_empty()).collect();
        while components
            .last()
            .is_some_and(|c| c.chars().all(|ch| matches!(ch, '*' | '?')))
        {
            components.pop();
        }
        normalized = if components.is_empty() {
            "/".into()
        } else {
            format!("/{}", components.join("/"))
        };
    }
    let depth = normalized.split('/').filter(|c| !c.is_empty()).count();
    (normalized, depth)
}

// ── DeleteJudge, public entry points ────────────────────────────────────

pub(super) fn repository_metadata_anchors(cwd: Option<&str>, home: &str) -> Vec<String> {
    let Some(cwd_str) = cwd.filter(|c| !c.is_empty()) else {
        return Vec::new();
    };
    let home_opt = (!home.is_empty()).then_some(home);
    let Ok(chain) = checkout_chain(cwd_str, home_opt) else {
        return Vec::new();
    };
    let mut anchors = Vec::new();
    for (root, common, git_dir) in chain {
        for raw_path in [posix_join(&root, ".git"), git_dir, common] {
            let p = posix_normpath(&raw_path);
            if !anchors.contains(&p) {
                anchors.push(p);
            }
        }
    }
    anchors
}

pub(super) fn names_something(path: &str) -> bool {
    if has_glob(path) {
        !posix_glob(path).is_empty()
    } else {
        lexists(path)
    }
}

pub(super) fn empty_names(raw_operand: &str, state: &DeleteGuardState) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut names = Vec::new();
    for caps in referenced_name_re().captures_iter(raw_operand) {
        let name = caps.get(1).expect("name").as_str();
        if !seen.insert(name.to_owned()) {
            continue;
        }
        if matches!(name, "PWD" | "HOME") {
            continue;
        }
        if let BindingVal::Values(vals) = state.held(name) {
            if vals
                .iter()
                .any(|v| matches!(v, ValueItem::Literal(s) if s.is_empty()))
            {
                names.push(format!("${name}"));
            }
        }
    }
    names
}

pub(super) struct DeleteJudge {
    pub(super) home: String,
    pub(super) cwd: Option<String>,
    pub(super) ws_real: Option<String>,
    pub(super) min_delete_depth: usize,
    pub(super) protected: Vec<(&'static str, String)>,
    pub(super) repository: Option<Vec<String>>,
}

impl DeleteJudge {
    pub(super) fn new(
        cwd: Option<&str>,
        ws_real: Option<String>,
        home: String,
        min_delete_depth: usize,
    ) -> Self {
        let norm_cwd = cwd
            .filter(|c| !c.is_empty() && c.starts_with('/'))
            .map(posix_normpath);
        let mut protected = Vec::new();
        if !home.is_empty() && home.starts_with('/') {
            protected.push(("home", posix_normpath(&home)));
        }
        if let Some(ref c) = norm_cwd {
            protected.push(("workspace", c.clone()));
        }
        Self {
            home,
            cwd: norm_cwd,
            ws_real,
            min_delete_depth: min_delete_depth.max(1),
            protected,
            repository: None,
        }
    }

    pub(super) fn repository_anchors(&mut self) -> &[String] {
        if self.repository.is_none() {
            self.repository = Some(repository_metadata_anchors(self.cwd.as_deref(), &self.home));
        }
        self.repository.as_deref().unwrap_or(&[])
    }

    pub(super) fn anchor_reason(&mut self, normalized: &str) -> Option<(String, String)> {
        let prefix_with_slash = if normalized == "/" {
            "/".to_owned()
        } else {
            format!("{normalized}/")
        };
        for (label, anchor) in &self.protected {
            if normalized == anchor || anchor.starts_with(&prefix_with_slash) {
                return Some((
                    (*label).to_owned(),
                    format!("target is the {label} directory ({normalized}) itself or an ancestor of it"),
                ));
            }
        }
        if let Some(ref cwd) = self.cwd {
            let cwd_prefix = format!("{}/", cwd.trim_end_matches('/'));
            if normalized.starts_with(&cwd_prefix)
                && !normalized.split('/').any(|seg| seg == ".git")
            {
                return None;
            }
        }
        if has_glob(normalized) || !lexists(normalized) {
            return None;
        }
        let repo_anchors = self.repository_anchors().to_vec();
        if !repo_anchors.is_empty() {
            let real = posix_realpath(normalized);
            for anchor in &repo_anchors {
                for target in [normalized, real.as_str()] {
                    let t_prefix = format!("{}/", target.trim_end_matches('/'));
                    if target == anchor || anchor.starts_with(&t_prefix) {
                        return Some((
                            "repository".into(),
                            format!(
                                "target {normalized} is the Git metadata ({anchor}) of the checkout holding the working directory or an ancestor of it"
                            ),
                        ));
                    }
                }
            }
        }
        None
    }

    pub(super) fn judge(
        &mut self,
        raw_operand: &str,
        state: &DeleteGuardState,
    ) -> Option<(String, String, String)> {
        let expanded = match expand_delete_operand(raw_operand, state, &self.home) {
            Ok(Some(e)) => e,
            Ok(None) | Err(ExpandErr::Deferred) => return None,
            Err(_) => return None,
        };
        for (candidate, unproven_names) in expanded.candidates.iter().zip(expanded.collapsed.iter())
        {
            if !unproven_names.is_empty() {
                continue;
            }
            let (text, glob_marked) = match candidate.strip_suffix(GLOB_MARK) {
                Some(stripped) => (stripped, true),
                None => (candidate.as_str(), false),
            };
            if text.is_empty() {
                continue;
            }
            if !text.starts_with('/') && (state.cwd_lost || state.cwds.is_empty()) {
                continue;
            }
            let marker = if glob_marked { GLOB_MARK } else { "" };
            let paths: Vec<String> = if text.starts_with('/') {
                vec![format!("{text}{marker}")]
            } else {
                state
                    .cwds
                    .iter()
                    .map(|base| format!("{}{marker}", posix_join(base, text)))
                    .collect()
            };
            for path in paths {
                let (normalized, depth) = candidate_depth(&path);
                let mut verdict_reason: Option<(String, String)> = None;
                if depth < self.min_delete_depth
                    && (state.elsewhere || names_something(&normalized))
                {
                    verdict_reason = Some((
                        "shallow".into(),
                        format!(
                            "resolves to {normalized} (<{} path components)",
                            self.min_delete_depth
                        ),
                    ));
                }
                if verdict_reason.is_none() {
                    verdict_reason = self.anchor_reason(&normalized);
                }
                if verdict_reason.is_none() {
                    if let Some(ref ws_real) = self.ws_real {
                        let tgt_real = posix_realpath(&normalized);
                        let ws_prefix = if ws_real == "/" {
                            "/".to_owned()
                        } else {
                            format!("{ws_real}/")
                        };
                        if tgt_real != *ws_real && !tgt_real.starts_with(&ws_prefix) {
                            verdict_reason = Some((
                                "containment".into(),
                                "target resolves outside the workspace".into(),
                            ));
                        }
                    }
                }
                if let Some((reason, mut detail)) = verdict_reason {
                    let empty = empty_names(raw_operand, state);
                    if !empty.is_empty() && matches!(reason.as_str(), "shallow" | "home") {
                        detail.push_str(&format!(" when {} is empty", empty.join(", ")));
                    }
                    return Some((raw_operand.to_owned(), reason, detail));
                }
            }
        }
        None
    }
}

pub(super) fn unparsed_excerpt(text: &str, offset: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    let clamped = offset.min(chars.len());
    let start = clamped.saturating_sub(20);
    let end = (start + 40).min(chars.len());
    chars[start..end].iter().collect()
}

pub fn catastrophic_delete_detail(
    command: &str,
    cwd: Option<&str>,
    environment: Option<HashMap<String, String>>,
    home: &str,
    min_delete_depth: usize,
    ws_real: Option<String>,
) -> Option<(String, String, String)> {
    if command.is_empty() || !could_run_delete(command) {
        return None;
    }
    let mut ctx = EvalContext::new();
    let Ok(root_script) = ctx.parse_script(command) else {
        return None;
    };
    let mut judge = DeleteJudge::new(cwd, ws_real, home.to_owned(), min_delete_depth);
    let mut state = DeleteGuardState::new(cwd, environment.map(Rc::new), home.to_owned());
    for event in command_events(root_script, &mut state, &mut ctx) {
        if let DeleteEvent::Operand(payload, ev_state) = event {
            if let Some(verdict) = judge.judge(&payload, &ev_state) {
                return Some(verdict);
            }
        }
    }
    None
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedDeleteTarget {
    pub operand: String,
    pub candidates: Option<Vec<String>>,
    pub unproven: Vec<String>,
}

pub fn resolve_delete_targets(
    command: &str,
    cwd: Option<&str>,
    environment: Option<HashMap<String, String>>,
    home: &str,
) -> Vec<ResolvedDeleteTarget> {
    if command.trim().is_empty() {
        return Vec::new();
    }
    let mut ctx = EvalContext::new();
    let root_script = match ctx.parse_script(command) {
        Ok(id) => id,
        Err((_, offset)) => {
            if !could_run_delete(command) {
                return Vec::new();
            }
            return vec![ResolvedDeleteTarget {
                operand: unparsed_excerpt(command, offset),
                candidates: None,
                unproven: vec!["<opaque>".into()],
            }];
        }
    };
    let mut state = DeleteGuardState::new(cwd, environment.map(Rc::new), home.to_owned());
    let mut resolved_targets = Vec::new();
    for event in command_events(root_script, &mut state, &mut ctx) {
        match event {
            DeleteEvent::Operand(payload, ev_state)
            | DeleteEvent::EmptyDirectory(payload, ev_state) => {
                resolved_targets.push(resolved_target(&payload, &ev_state, home));
            }
            DeleteEvent::Opaque(payload, offset) => {
                resolved_targets.push(ResolvedDeleteTarget {
                    operand: unparsed_excerpt(&payload, offset),
                    candidates: None,
                    unproven: vec!["<opaque>".into()],
                });
            }
            DeleteEvent::Recursion(name) => {
                if could_run_delete(command) {
                    resolved_targets.push(ResolvedDeleteTarget {
                        operand: name,
                        candidates: None,
                        unproven: vec!["<opaque>".into()],
                    });
                }
            }
        }
    }
    resolved_targets
}

pub(super) fn resolved_target(
    operand: &str,
    state: &DeleteGuardState,
    home: &str,
) -> ResolvedDeleteTarget {
    let expanded = match expand_delete_operand(operand, state, home) {
        Ok(Some(e)) => e,
        Ok(None) | Err(_) => {
            return ResolvedDeleteTarget {
                operand: operand.to_owned(),
                candidates: None,
                unproven: vec!["<opaque>".into()],
            };
        }
    };
    let mut paths = Vec::new();
    for candidate in &expanded.candidates {
        let text = candidate.strip_suffix(GLOB_MARK).unwrap_or(candidate);
        if text.is_empty() {
            continue;
        }
        if text.starts_with('/') {
            paths.push(posix_normpath(text));
        } else if state.cwd_lost {
            return ResolvedDeleteTarget {
                operand: operand.to_owned(),
                candidates: None,
                unproven: vec!["<opaque>".into()],
            };
        } else {
            for base in &state.cwds {
                paths.push(posix_normpath(&posix_join(base, text)));
            }
        }
    }
    ResolvedDeleteTarget {
        operand: operand.to_owned(),
        candidates: Some(paths),
        unproven: expanded.unproven.into_iter().collect(),
    }
}

pub(super) fn python_repr_str(s: &str) -> String {
    let use_double = s.contains('\'') && !s.contains('"');
    let quote = if use_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

pub fn delete_refusal_message(target: &str, reason: &str, why: &str) -> String {
    let lead = match reason {
        "shallow" => "refusing to delete top-level path",
        "home" => "refusing to delete the home directory",
        "workspace" => "refusing to delete the workspace directory",
        "repository" => "refusing to delete the repository metadata",
        "containment" => "refusing to delete outside the workspace",
        _ => "refusing to delete",
    };
    format!(
        "Command blocked for safety: {lead} {} — {why}.",
        python_repr_str(target)
    )
}
