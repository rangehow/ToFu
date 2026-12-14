use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use crate::command_structure::{
    control_structure, parse_shell_structure, AndOr, ControlNode, ShellItem,
};
use crate::dangerous_cmd::{program_views, ProgramViews};
use crate::shlex_compat::posix_normpath;

use super::lattice::*;
use super::word_scan::expand_word;

// ── State, Exits, Jumps, Traps, EvalContext ─────────────────────────────

pub(super) type ScriptId = usize;
pub(super) type DefId = usize;
pub(super) type ExitId = usize;
pub(super) type TrapId = usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum ExportState {
    Yes,
    No,
    Maybe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Allexport {
    On,
    Off,
    Maybe,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Jumps {
    pub(super) loops: Vec<ExitId>,
    pub(super) call: Option<ExitId>,
}

#[derive(Debug, Clone)]
pub(super) struct CdOutcome {
    pub(super) entered: Option<Vec<String>>,
    pub(super) old_cwds: Vec<String>,
    pub(super) old_cwd_lost: bool,
    pub(super) old_pwd: Option<BindingVal>,
    pub(super) old_oldpwd: Option<BindingVal>,
}

#[derive(Debug, Clone)]
pub(super) struct DeleteGuardState {
    pub(super) bindings: BTreeMap<String, BindingVal>,
    pub(super) cwds: Vec<String>,
    pub(super) cwd_given: bool,
    pub(super) cwd_lost: bool,
    pub(super) environment: Option<Rc<HashMap<String, String>>>,
    pub(super) functions: BTreeMap<String, Vec<Option<DefId>>>,
    pub(super) positional: (Vec<BindingVal>, BindingVal),
    pub(super) zero: BindingVal,
    pub(super) exports: BTreeMap<String, ExportState>,
    pub(super) allexport: Allexport,
    pub(super) exported_functions: BTreeSet<String>,
    pub(super) aliases: BTreeMap<String, Vec<String>>,
    pub(super) traps: Vec<TrapId>,
    // Position-only fields (not assigned by `assign`, not compared in `signature`)
    pub(super) jumps: Jumps,
    pub(super) calls: BTreeSet<DefId>,
    pub(super) alias_active: BTreeSet<String>,
    pub(super) elsewhere: bool,
    pub(super) cd_outcome: Option<CdOutcome>,
    pub(super) home: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct StateSignature {
    pub(super) bindings: BTreeMap<String, ComparableVal>,
    pub(super) cwds: BTreeSet<String>,
    pub(super) cwd_lost: bool,
    pub(super) functions: BTreeMap<String, BTreeSet<Option<DefId>>>,
    pub(super) positional_prefix: Vec<ComparableVal>,
    pub(super) positional_tail: ComparableVal,
    pub(super) zero: ComparableVal,
    pub(super) exports: BTreeMap<String, ExportState>,
    pub(super) exported_functions: BTreeSet<String>,
    pub(super) allexport: Allexport,
    pub(super) aliases: BTreeMap<String, BTreeSet<String>>,
    pub(super) traps: BTreeSet<TrapId>,
}

impl DeleteGuardState {
    pub(super) fn new(
        cwd: Option<&str>,
        environment: Option<Rc<HashMap<String, String>>>,
        home: String,
    ) -> Self {
        let start = cwd
            .filter(|c| !c.is_empty() && c.starts_with('/'))
            .map(posix_normpath);
        let cwd_given = start.is_some();
        let cwds = start.into_iter().collect();
        Self {
            bindings: BTreeMap::new(),
            cwds,
            cwd_given,
            cwd_lost: false,
            environment,
            functions: BTreeMap::new(),
            positional: (Vec::new(), BindingVal::Values(Vec::new())),
            zero: BindingVal::Values(vec![ValueItem::Trusted]),
            exports: BTreeMap::new(),
            allexport: Allexport::Off,
            exported_functions: BTreeSet::new(),
            aliases: BTreeMap::new(),
            traps: Vec::new(),
            jumps: Jumps::default(),
            calls: BTreeSet::new(),
            alias_active: BTreeSet::new(),
            elsewhere: false,
            cd_outcome: None,
            home,
        }
    }

    pub(super) fn branch(&self) -> Self {
        self.clone()
    }

    pub(super) fn fork(&self) -> Self {
        let mut c = self.clone();
        c.jumps = Jumps::default();
        c.traps.clear();
        c
    }

    pub(super) fn child(
        &self,
        positional: (Vec<BindingVal>, BindingVal),
        zero: BindingVal,
    ) -> Self {
        let mut c = self.fork();
        c.zero = zero;
        c.bindings.clear();
        c.exports.clear();
        let mut names = Vec::new();
        let mut seen = HashSet::new();
        for k in self.bindings.keys().chain(self.exports.keys()) {
            if seen.insert(k.clone()) {
                names.push(k.clone());
            }
        }
        for name in names {
            let exported = self.exported(&name);
            match exported {
                ExportState::Maybe => {
                    let fallback = if self.environment.is_none() {
                        BindingVal::Deferred
                    } else {
                        BindingVal::Values(vec![ValueItem::Literal(String::new())])
                    };
                    c.bindings
                        .insert(name.clone(), join_values(&self.held(&name), &fallback));
                    c.exports.insert(name, ExportState::Yes);
                }
                ExportState::Yes => {
                    c.bindings.insert(name.clone(), self.held(&name));
                    c.exports.insert(name, ExportState::Yes);
                }
                ExportState::No => {
                    if self.environment.is_none()
                        || self
                            .environment
                            .as_ref()
                            .is_some_and(|e| e.contains_key(&name))
                    {
                        c.bindings.insert(
                            name,
                            BindingVal::Values(vec![ValueItem::Literal(String::new())]),
                        );
                    }
                }
            }
        }
        let mut child_funcs = BTreeMap::new();
        for name in &self.exported_functions {
            if let Some(defs) = self.functions.get(name) {
                child_funcs.insert(name.clone(), defs.clone());
            }
        }
        c.exported_functions = child_funcs.keys().cloned().collect();
        c.functions = child_funcs;
        c.positional = positional;
        c.allexport = Allexport::Off;
        c.aliases.clear();
        c.calls.clear();
        c.alias_active.clear();
        c
    }

    pub(super) fn exported(&self, name: &str) -> ExportState {
        if let Some(&exp) = self.exports.get(name) {
            return exp;
        }
        match &self.environment {
            None => ExportState::Maybe,
            Some(env) => {
                if env.contains_key(name) {
                    ExportState::Yes
                } else {
                    ExportState::No
                }
            }
        }
    }

    pub(super) fn assign(&mut self, other: DeleteGuardState) {
        self.bindings = other.bindings;
        self.cwds = other.cwds;
        self.cwd_given = other.cwd_given;
        self.cwd_lost = other.cwd_lost;
        self.environment = other.environment;
        self.functions = other.functions;
        self.positional = other.positional;
        self.zero = other.zero;
        self.exports = other.exports;
        self.allexport = other.allexport;
        self.exported_functions = other.exported_functions;
        self.aliases = other.aliases;
        self.traps = other.traps;
    }

    pub(super) fn join(&mut self, other: &DeleteGuardState) {
        let binding_names: Vec<String> = self
            .bindings
            .keys()
            .chain(other.bindings.keys())
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        for name in binding_names {
            let merged = join_values(&self.held(&name), &other.held(&name));
            self.bindings.insert(name, merged);
        }
        for cwd in &other.cwds {
            if !self.cwds.contains(cwd) {
                self.cwds.push(cwd.clone());
            }
        }
        self.cwds.truncate(CWD_CAP);
        self.cwd_lost = self.cwd_lost || other.cwd_lost;

        let func_names: BTreeSet<String> = self
            .functions
            .keys()
            .chain(other.functions.keys())
            .cloned()
            .collect();
        for name in func_names {
            let mut combined = self
                .functions
                .get(&name)
                .cloned()
                .unwrap_or_else(|| vec![None]);
            let theirs = other
                .functions
                .get(&name)
                .cloned()
                .unwrap_or_else(|| vec![None]);
            for d in theirs {
                if !combined.contains(&d) {
                    combined.push(d);
                }
            }
            self.functions.insert(name, combined);
        }

        self.positional = join_positional(&self.positional, &other.positional);

        let exp_names: BTreeSet<String> = self
            .exports
            .keys()
            .chain(other.exports.keys())
            .cloned()
            .collect();
        for name in exp_names {
            let mine = self.exported(&name);
            let theirs = other.exported(&name);
            self.exports.insert(
                name,
                if mine == theirs {
                    mine
                } else {
                    ExportState::Maybe
                },
            );
        }

        self.exported_functions
            .extend(other.exported_functions.iter().cloned());

        let alias_names: BTreeSet<String> = self
            .aliases
            .keys()
            .chain(other.aliases.keys())
            .cloned()
            .collect();
        for name in alias_names {
            let mut combined = self.aliases.get(&name).cloned().unwrap_or_default();
            if let Some(theirs) = other.aliases.get(&name) {
                for t in theirs {
                    if !combined.contains(t) {
                        combined.push(t.clone());
                    }
                }
            }
            self.aliases.insert(name, combined);
        }

        if self.allexport != other.allexport {
            self.allexport = Allexport::Maybe;
        }

        for &watch in &other.traps {
            if !self.traps.contains(&watch) {
                self.traps.push(watch);
            }
        }
    }

    pub(super) fn signature(&self) -> StateSignature {
        StateSignature {
            bindings: self
                .bindings
                .iter()
                .map(|(k, v)| (k.clone(), v.comparable()))
                .collect(),
            cwds: self.cwds.iter().cloned().collect(),
            cwd_lost: self.cwd_lost,
            functions: self
                .functions
                .iter()
                .map(|(k, v)| (k.clone(), v.iter().copied().collect()))
                .collect(),
            positional_prefix: self
                .positional
                .0
                .iter()
                .map(BindingVal::comparable)
                .collect(),
            positional_tail: self.positional.1.comparable(),
            zero: self.zero.comparable(),
            exports: self.exports.clone(),
            exported_functions: self.exported_functions.clone(),
            allexport: self.allexport,
            aliases: self
                .aliases
                .iter()
                .map(|(k, v)| (k.clone(), v.iter().cloned().collect()))
                .collect(),
            traps: self.traps.iter().copied().collect(),
        }
    }

    pub(super) fn held(&self, name: &str) -> BindingVal {
        if let Some(v) = self.bindings.get(name) {
            return v.clone();
        }
        match &self.environment {
            None => BindingVal::Deferred,
            Some(env) => {
                let s = env.get(name).cloned().unwrap_or_default();
                BindingVal::Values(vec![ValueItem::Literal(s)])
            }
        }
    }

    pub(super) fn get_value(&self, name: &str) -> Result<BindingVal, ExpandErr> {
        let v = self.held(name);
        if matches!(v, BindingVal::Deferred) {
            return Err(ExpandErr::Deferred);
        }
        Ok(v)
    }

    pub(super) fn positional_value(&self, number: usize) -> BindingVal {
        let (prefix, tail) = &self.positional;
        if number >= 1 && number <= prefix.len() {
            return prefix[number - 1].clone();
        }
        let empty = BindingVal::Values(vec![ValueItem::Literal(String::new())]);
        if tail.is_empty_tuple() {
            empty
        } else {
            join_values(tail, &empty)
        }
    }

    pub(super) fn cwd_values(&self) -> Result<Option<Vec<String>>, ExpandErr> {
        if !self.cwd_given && (self.cwd_lost || self.cwds.is_empty()) {
            return Err(ExpandErr::Deferred);
        }
        if self.cwd_lost || self.cwds.is_empty() {
            return Ok(None);
        }
        Ok(Some(self.cwds.clone()))
    }
}

pub(super) fn join_positional(
    mine: &(Vec<BindingVal>, BindingVal),
    theirs: &(Vec<BindingVal>, BindingVal),
) -> (Vec<BindingVal>, BindingVal) {
    let (mine_prefix, mine_tail) = mine;
    let (their_prefix, their_tail) = theirs;
    let shared = mine_prefix.len().min(their_prefix.len());
    let prefix: Vec<BindingVal> = (0..shared)
        .map(|i| join_values(&mine_prefix[i], &their_prefix[i]))
        .collect();
    let mut rest: Vec<&BindingVal> = mine_prefix[shared..].iter().collect();
    rest.extend(their_prefix[shared..].iter());
    let mut tail = if !rest.is_empty() {
        BindingVal::Values(vec![ValueItem::Literal(String::new())])
    } else {
        BindingVal::Values(Vec::new())
    };
    for v in rest {
        tail = join_values(&tail, v);
    }
    if !mine_tail.is_empty_tuple() {
        tail = join_values(&tail, mine_tail);
    }
    if !their_tail.is_empty_tuple() {
        tail = join_values(&tail, their_tail);
    }
    (prefix, tail)
}

pub(super) fn positional_from(
    raws: &[String],
    state: &DeleteGuardState,
    home: &str,
) -> (Vec<BindingVal>, BindingVal) {
    let mut prefix: Vec<BindingVal> = Vec::new();
    let mut tail = BindingVal::Values(Vec::new());
    for raw in raws {
        let alts = match expand_word(raw, state, home, true, false) {
            Ok(w) => w.fields(),
            Err(ExpandErr::Deferred) => {
                tail = join_values(&tail, &BindingVal::Deferred);
                continue;
            }
            Err(ExpandErr::Unenumerable | ExpandErr::Overflowed) => {
                tail = join_values(&tail, &BindingVal::Dynamic);
                continue;
            }
        };
        if tail.is_empty_tuple()
            && alts.iter().all(|(fields, uncertain)| {
                fields.len() == 1 && uncertain.is_empty() && !fields[0].glob
            })
        {
            let vals = dedupe_values(alts.iter().map(|(fields, _)| {
                let f = &fields[0];
                field_value(&f.text, &f.names, f.glob, f.trusted)
            }));
            prefix.push(value_set(vals));
            continue;
        }
        let mut values = Vec::new();
        for (fields, _) in &alts {
            for f in fields {
                values.push(field_value(&f.text, &f.names, f.glob, f.trusted));
            }
        }
        if alts.iter().any(|(_, uncertain)| !uncertain.is_empty()) {
            values.push(ValueItem::Dynamic);
        }
        if !values.is_empty() {
            let vs = value_set(dedupe_values(values));
            tail = join_values(&tail, &vs);
        }
    }
    (prefix, tail)
}

pub(super) fn shift_positional(state: &mut DeleteGuardState, count: Option<usize>) {
    let (prefix, tail) = std::mem::replace(
        &mut state.positional,
        (Vec::new(), BindingVal::Values(Vec::new())),
    );
    match count {
        None => {
            let mut rest = BindingVal::Values(Vec::new());
            let mut has_any = false;
            for v in &prefix {
                rest = if has_any {
                    join_values(&rest, v)
                } else {
                    has_any = true;
                    v.clone()
                };
            }
            if !tail.is_empty_tuple() {
                rest = if has_any {
                    join_values(&rest, &tail)
                } else {
                    has_any = true;
                    tail
                };
            }
            let new_tail = if has_any {
                join_values(
                    &rest,
                    &BindingVal::Values(vec![ValueItem::Literal(String::new())]),
                )
            } else {
                BindingVal::Values(Vec::new())
            };
            state.positional = (Vec::new(), new_tail);
        }
        Some(n) => {
            if n <= prefix.len() {
                state.positional = (prefix[n..].to_vec(), tail);
            } else {
                state.positional = (Vec::new(), tail);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Exits {
    pub(super) breaks: Option<DeleteGuardState>,
    pub(super) continues: Option<DeleteGuardState>,
    pub(super) returns: Option<DeleteGuardState>,
    pub(super) saved: BTreeMap<String, BindingVal>,
}

impl Exits {
    pub(super) fn reach(&mut self, kind: &str, state: &DeleteGuardState) {
        let slot = match kind {
            "breaks" => &mut self.breaks,
            "continues" => &mut self.continues,
            "returns" => &mut self.returns,
            _ => return,
        };
        match slot {
            None => *slot = Some(state.branch()),
            Some(existing) => existing.join(state),
        }
    }

    pub(super) fn join_into(&self, state: &mut DeleteGuardState, kinds: &[&str]) {
        for &kind in kinds {
            let slot = match kind {
                "breaks" => &self.breaks,
                "continues" => &self.continues,
                "returns" => &self.returns,
                _ => &None,
            };
            if let Some(reached) = slot {
                state.join(reached);
            }
        }
    }
}

pub(super) struct TrapWatch {
    pub(super) text: String,
    pub(super) seen: Option<DeleteGuardState>,
}

impl TrapWatch {
    pub(super) fn observe(&mut self, state: &DeleteGuardState) {
        match &mut self.seen {
            None => self.seen = Some(state.branch()),
            Some(existing) => existing.join(state),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum SubScriptKey {
    Nested(ScriptId, usize, usize),
    HeredocNested(ScriptId, usize, usize, usize),
    Subshell(ScriptId, usize),
}

pub(super) struct FunctionDef {
    pub(super) body: ControlNode,
    pub(super) script_id: ScriptId,
}

pub(super) enum DeleteEvent {
    Operand(String, DeleteGuardState),
    EmptyDirectory(String, DeleteGuardState),
    Opaque(String, usize),
    Recursion(String),
}

pub(super) struct EvalContext {
    pub(super) scripts: Vec<Rc<Vec<ShellItem>>>,
    pub(super) controls: Vec<Option<Rc<Vec<AndOr>>>>,
    pub(super) parsed_text: HashMap<String, Result<ScriptId, (String, usize)>>,
    pub(super) subscripts: HashMap<SubScriptKey, ScriptId>,
    pub(super) views_memo: HashMap<Vec<String>, ProgramViews>,
    pub(super) defs: Vec<FunctionDef>,
    pub(super) def_keys: HashMap<(ScriptId, Vec<usize>), DefId>,
    pub(super) exits: Vec<Exits>,
    pub(super) traps: Vec<TrapWatch>,
    pub(super) trap_by_text: HashMap<String, TrapId>,
}

impl EvalContext {
    pub(super) fn new() -> Self {
        Self {
            scripts: Vec::new(),
            controls: Vec::new(),
            parsed_text: HashMap::new(),
            subscripts: HashMap::new(),
            views_memo: HashMap::new(),
            defs: Vec::new(),
            def_keys: HashMap::new(),
            exits: Vec::new(),
            traps: Vec::new(),
            trap_by_text: HashMap::new(),
        }
    }

    pub(super) fn register_script(&mut self, items: Vec<ShellItem>) -> ScriptId {
        let id = self.scripts.len();
        let ctrl = control_structure(&items).map(Rc::new);
        self.scripts.push(Rc::new(items));
        self.controls.push(ctrl);
        id
    }

    pub(super) fn parse_script(&mut self, text: &str) -> Result<ScriptId, (String, usize)> {
        if let Some(res) = self.parsed_text.get(text) {
            return res.clone();
        }
        let res = match parse_shell_structure(text) {
            Ok(items) => Ok(self.register_script(items)),
            Err(err) => {
                let offset = match &err {
                    crate::error::ProjectError::ShellStructureUnknown { offset, .. } => *offset,
                    _ => 0,
                };
                Err((err.to_string(), offset))
            }
        };
        self.parsed_text.insert(text.to_owned(), res.clone());
        res
    }

    pub(super) fn intern_subscript(&mut self, key: SubScriptKey, items: &[ShellItem]) -> ScriptId {
        if let Some(&id) = self.subscripts.get(&key) {
            return id;
        }
        let id = self.register_script(items.to_vec());
        self.subscripts.insert(key, id);
        id
    }

    pub(super) fn views(&mut self, words: &[String]) -> ProgramViews {
        if let Some(v) = self.views_memo.get(words) {
            return v.clone();
        }
        let v = program_views(words, 0);
        self.views_memo.insert(words.to_vec(), v.clone());
        v
    }

    pub(super) fn intern_def(
        &mut self,
        script_id: ScriptId,
        owned: &[usize],
        body: &ControlNode,
    ) -> DefId {
        let key = (script_id, owned.to_vec());
        if let Some(&id) = self.def_keys.get(&key) {
            return id;
        }
        let id = self.defs.len();
        self.defs.push(FunctionDef {
            body: body.clone(),
            script_id,
        });
        self.def_keys.insert(key, id);
        id
    }

    pub(super) fn new_exits(&mut self) -> ExitId {
        let id = self.exits.len();
        self.exits.push(Exits::default());
        id
    }

    pub(super) fn intern_trap(&mut self, text: &str) -> TrapId {
        if let Some(&id) = self.trap_by_text.get(text) {
            return id;
        }
        let id = self.traps.len();
        self.traps.push(TrapWatch {
            text: text.to_owned(),
            seen: None,
        });
        self.trap_by_text.insert(text.to_owned(), id);
        id
    }
}
