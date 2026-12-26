//! Reference-counted JS containers, iterative Drop (AST & values), bounded/cycle-safe
//! conversions, exact BigInt/Number comparisons, and ECMA-262 regex replacement.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::{Rc, Weak};

use regex::Captures;
use serde_json::{json, Map, Value};

use crate::tools_catalog::json_exact::ExactJson;

use super::{
    ArrayItem, ArrayPatternElem, EvalResult, EvalSignal, Expr, JsValue, ObjectItem,
    ObjectPatternElem, ObjectPatternKey, ParsedTemplatePart, Pattern, PromiseState, Stmt,
    JS_MAX_SAFE_INT, PTC_MAX_CALL_DEPTH, PTC_MAX_RESULT_BYTES,
};

// ── Reference-counted JS container wrappers ──────────────────────────────────

#[derive(Clone)]
pub(super) struct JsArray(pub(super) Rc<RefCell<Vec<JsValue>>>);

impl JsArray {
    pub(super) fn new(items: Vec<JsValue>) -> Self {
        Self(Rc::new(RefCell::new(items)))
    }

    pub(super) fn ptr_id(&self) -> usize {
        Rc::as_ptr(&self.0) as usize
    }

    pub(super) fn ptr_eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub(super) fn borrow(&self) -> std::cell::Ref<'_, Vec<JsValue>> {
        self.0.borrow()
    }

    pub(super) fn borrow_mut(&self) -> std::cell::RefMut<'_, Vec<JsValue>> {
        self.0.borrow_mut()
    }

    pub(super) fn downgrade(&self) -> Weak<RefCell<Vec<JsValue>>> {
        Rc::downgrade(&self.0)
    }
}

impl std::fmt::Debug for JsArray {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.try_borrow() {
            Ok(v) => write!(f, "JsArray(len={})", v.len()),
            Err(_) => write!(f, "JsArray(<borrowed>)"),
        }
    }
}

#[derive(Clone)]
pub(super) struct JsObject(pub(super) Rc<RefCell<BTreeMap<String, JsValue>>>);

impl JsObject {
    pub(super) fn new(map: BTreeMap<String, JsValue>) -> Self {
        Self(Rc::new(RefCell::new(map)))
    }

    pub(super) fn ptr_id(&self) -> usize {
        Rc::as_ptr(&self.0) as usize
    }

    pub(super) fn ptr_eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub(super) fn borrow(&self) -> std::cell::Ref<'_, BTreeMap<String, JsValue>> {
        self.0.borrow()
    }

    pub(super) fn borrow_mut(&self) -> std::cell::RefMut<'_, BTreeMap<String, JsValue>> {
        self.0.borrow_mut()
    }

    pub(super) fn downgrade(&self) -> Weak<RefCell<BTreeMap<String, JsValue>>> {
        Rc::downgrade(&self.0)
    }
}

impl std::fmt::Debug for JsObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.try_borrow() {
            Ok(m) => write!(f, "JsObject(len={})", m.len()),
            Err(_) => write!(f, "JsObject(<borrowed>)"),
        }
    }
}

#[derive(Clone)]
pub(super) struct JsPromise(pub(super) Rc<RefCell<PromiseState>>);

impl JsPromise {
    pub(super) fn new(state: PromiseState) -> Self {
        Self(Rc::new(RefCell::new(state)))
    }

    pub(super) fn borrow(&self) -> std::cell::Ref<'_, PromiseState> {
        self.0.borrow()
    }

    pub(super) fn into_state(self) -> PromiseState {
        if Rc::strong_count(&self.0) == 1 {
            if let Ok(mut slot) = self.0.try_borrow_mut() {
                return std::mem::replace(&mut *slot, PromiseState::Fulfilled(JsValue::Undefined));
            }
        }
        self.0.borrow().clone()
    }
}

impl std::fmt::Debug for JsPromise {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "JsPromise")
    }
}

#[derive(Clone)]
pub(super) struct JsPromiseSettler(pub(super) Rc<RefCell<Option<PromiseState>>>);

impl JsPromiseSettler {
    pub(super) fn new() -> Self {
        Self(Rc::new(RefCell::new(None)))
    }

    pub(super) fn borrow_mut(&self) -> std::cell::RefMut<'_, Option<PromiseState>> {
        self.0.borrow_mut()
    }
}

impl std::fmt::Debug for JsPromiseSettler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "JsPromiseSettler")
    }
}

/// Shared lexical scope cell linked to its enclosing lexical parent.
pub(super) struct EnvFrame {
    pub(super) bindings: RefCell<HashMap<String, JsValue>>,
    pub(super) parent: RefCell<Option<Rc<EnvFrame>>>,
}

impl EnvFrame {
    pub(super) fn new(parent: Option<Rc<EnvFrame>>) -> Self {
        Self {
            bindings: RefCell::new(HashMap::new()),
            parent: RefCell::new(parent),
        }
    }
}

impl std::fmt::Debug for EnvFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "EnvFrame")
    }
}

// ── Iterative Drop for JsValue containers & EnvFrame ─────────────────────────

enum JsDropItem {
    Value(JsValue),
    Env(Rc<EnvFrame>),
}

fn is_leaf_js_value(v: &JsValue) -> bool {
    matches!(
        v,
        JsValue::Undefined
            | JsValue::Null
            | JsValue::Bool(_)
            | JsValue::Number(_)
            | JsValue::BigInt(_)
            | JsValue::String(_)
            | JsValue::Regex(_, _)
            | JsValue::Date(_)
            | JsValue::Set(_)
            | JsValue::HostObject(_)
            | JsValue::PendingCall { .. }
            | JsValue::PendingSearch(_)
    )
}

fn push_promise_state(state: &mut PromiseState, stack: &mut Vec<JsDropItem>) {
    match state {
        PromiseState::Fulfilled(v) | PromiseState::Rejected(v) => {
            if !is_leaf_js_value(v) {
                stack.push(JsDropItem::Value(std::mem::replace(v, JsValue::Undefined)));
            }
        }
    }
}

fn drain_js_stack(mut stack: Vec<JsDropItem>) {
    while let Some(item) = stack.pop() {
        match item {
            JsDropItem::Value(val) => match val {
                JsValue::Array(arr) => {
                    if Rc::strong_count(&arr.0) == 1 {
                        if let Ok(mut vec) = arr.0.try_borrow_mut() {
                            for child in vec.drain(..) {
                                if !is_leaf_js_value(&child) {
                                    stack.push(JsDropItem::Value(child));
                                }
                            }
                        }
                    }
                }
                JsValue::Object(obj) => {
                    if Rc::strong_count(&obj.0) == 1 {
                        if let Ok(mut map) = obj.0.try_borrow_mut() {
                            for (_, child) in std::mem::take(&mut *map) {
                                if !is_leaf_js_value(&child) {
                                    stack.push(JsDropItem::Value(child));
                                }
                            }
                        }
                    }
                }
                JsValue::Promise(promise) => {
                    if Rc::strong_count(&promise.0) == 1 {
                        if let Ok(mut slot) = promise.0.try_borrow_mut() {
                            push_promise_state(&mut slot, &mut stack);
                        }
                    }
                }
                JsValue::PromiseSettler { state, .. } => {
                    if Rc::strong_count(&state.0) == 1 {
                        if let Ok(mut slot) = state.0.try_borrow_mut() {
                            if let Some(mut ps) = slot.take() {
                                push_promise_state(&mut ps, &mut stack);
                            }
                        }
                    }
                }
                JsValue::Function(func) if Rc::strong_count(&func) == 1 => {
                    if let Ok(mut env_slot) = func.env.try_borrow_mut() {
                        if let Some(env) = env_slot.take() {
                            stack.push(JsDropItem::Env(env));
                        }
                    }
                }
                _ => {}
            },
            JsDropItem::Env(env) => {
                if Rc::strong_count(&env) == 1 {
                    if let Ok(mut bindings) = env.bindings.try_borrow_mut() {
                        for (_, child) in bindings.drain() {
                            if !is_leaf_js_value(&child) {
                                stack.push(JsDropItem::Value(child));
                            }
                        }
                    }
                    if let Ok(mut parent) = env.parent.try_borrow_mut() {
                        if let Some(p) = parent.take() {
                            stack.push(JsDropItem::Env(p));
                        }
                    }
                }
            }
        }
    }
}

impl Drop for JsArray {
    fn drop(&mut self) {
        if Rc::strong_count(&self.0) != 1 {
            return;
        }
        let mut stack = Vec::new();
        if let Ok(mut vec) = self.0.try_borrow_mut() {
            if vec.is_empty() {
                return;
            }
            for child in vec.drain(..) {
                if !is_leaf_js_value(&child) {
                    stack.push(JsDropItem::Value(child));
                }
            }
        }
        if !stack.is_empty() {
            drain_js_stack(stack);
        }
    }
}

impl Drop for JsObject {
    fn drop(&mut self) {
        if Rc::strong_count(&self.0) != 1 {
            return;
        }
        let mut stack = Vec::new();
        if let Ok(mut map) = self.0.try_borrow_mut() {
            if map.is_empty() {
                return;
            }
            for (_, child) in std::mem::take(&mut *map) {
                if !is_leaf_js_value(&child) {
                    stack.push(JsDropItem::Value(child));
                }
            }
        }
        if !stack.is_empty() {
            drain_js_stack(stack);
        }
    }
}

impl Drop for JsPromise {
    fn drop(&mut self) {
        if Rc::strong_count(&self.0) != 1 {
            return;
        }
        let mut stack = Vec::new();
        if let Ok(mut slot) = self.0.try_borrow_mut() {
            push_promise_state(&mut slot, &mut stack);
        }
        if !stack.is_empty() {
            drain_js_stack(stack);
        }
    }
}

impl Drop for JsPromiseSettler {
    fn drop(&mut self) {
        if Rc::strong_count(&self.0) != 1 {
            return;
        }
        let mut stack = Vec::new();
        if let Ok(mut slot) = self.0.try_borrow_mut() {
            if let Some(mut ps) = slot.take() {
                push_promise_state(&mut ps, &mut stack);
            }
        }
        if !stack.is_empty() {
            drain_js_stack(stack);
        }
    }
}

impl Drop for EnvFrame {
    fn drop(&mut self) {
        let mut stack = Vec::new();
        if let Ok(mut bindings) = self.bindings.try_borrow_mut() {
            for (_, child) in bindings.drain() {
                if !is_leaf_js_value(&child) {
                    stack.push(JsDropItem::Value(child));
                }
            }
        }
        if let Ok(mut parent) = self.parent.try_borrow_mut() {
            if let Some(p) = parent.take() {
                stack.push(JsDropItem::Env(p));
            }
        }
        if !stack.is_empty() {
            drain_js_stack(stack);
        }
    }
}

// ── Iterative Drop for AST (Expr, Stmt, Pattern) ─────────────────────────────

enum AstDropItem {
    Expr(Expr),
    Stmt(Stmt),
    Pattern(Pattern),
}

fn drain_expr_children(e: &mut Expr, stack: &mut Vec<AstDropItem>) {
    match e {
        Expr::Undefined
        | Expr::Null
        | Expr::Bool(_)
        | Expr::Number(_)
        | Expr::BigInt(_)
        | Expr::Str(_)
        | Expr::Regex(_, _)
        | Expr::Ident(_) => {}
        Expr::Template(parts) => {
            for part in std::mem::take(parts) {
                if let ParsedTemplatePart::Expr(sub) = part {
                    stack.push(AstDropItem::Expr(sub));
                }
            }
        }
        Expr::TaggedTemplate { tag, exprs, .. } => {
            stack.push(AstDropItem::Expr(std::mem::replace(
                tag.as_mut(),
                Expr::Undefined,
            )));
            for sub in std::mem::take(exprs) {
                stack.push(AstDropItem::Expr(sub));
            }
        }
        Expr::Array(items) => {
            for item in std::mem::take(items) {
                match item {
                    ArrayItem::Expr(sub) | ArrayItem::Spread(sub) => {
                        stack.push(AstDropItem::Expr(sub));
                    }
                }
            }
        }
        Expr::Object(items) => {
            for item in std::mem::take(items) {
                match item {
                    ObjectItem::Prop(_, val) | ObjectItem::Spread(val) => {
                        stack.push(AstDropItem::Expr(val));
                    }
                    ObjectItem::ComputedProp(k, v) => {
                        stack.push(AstDropItem::Expr(k));
                        stack.push(AstDropItem::Expr(v));
                    }
                }
            }
        }
        Expr::Arrow { params, body, .. } => {
            for param in std::mem::take(params) {
                stack.push(AstDropItem::Pattern(param.pattern));
                if let Some(def) = param.default {
                    stack.push(AstDropItem::Expr(def));
                }
            }
            for stmt in std::mem::take(body) {
                stack.push(AstDropItem::Stmt(stmt));
            }
        }
        Expr::Unary { expr, .. }
        | Expr::Await(expr)
        | Expr::PrefixUpdate { target: expr, .. }
        | Expr::PostfixUpdate { target: expr, .. }
        | Expr::Member { object: expr, .. } => {
            stack.push(AstDropItem::Expr(std::mem::replace(
                expr.as_mut(),
                Expr::Undefined,
            )));
        }
        Expr::Binary { left, right, .. } => {
            stack.push(AstDropItem::Expr(std::mem::replace(
                left.as_mut(),
                Expr::Undefined,
            )));
            stack.push(AstDropItem::Expr(std::mem::replace(
                right.as_mut(),
                Expr::Undefined,
            )));
        }
        Expr::Ternary {
            cond,
            then_e,
            else_e,
        } => {
            stack.push(AstDropItem::Expr(std::mem::replace(
                cond.as_mut(),
                Expr::Undefined,
            )));
            stack.push(AstDropItem::Expr(std::mem::replace(
                then_e.as_mut(),
                Expr::Undefined,
            )));
            stack.push(AstDropItem::Expr(std::mem::replace(
                else_e.as_mut(),
                Expr::Undefined,
            )));
        }
        Expr::Assign { target, value, .. } => {
            stack.push(AstDropItem::Expr(std::mem::replace(
                target.as_mut(),
                Expr::Undefined,
            )));
            stack.push(AstDropItem::Expr(std::mem::replace(
                value.as_mut(),
                Expr::Undefined,
            )));
        }
        Expr::Index { object, index, .. } => {
            stack.push(AstDropItem::Expr(std::mem::replace(
                object.as_mut(),
                Expr::Undefined,
            )));
            stack.push(AstDropItem::Expr(std::mem::replace(
                index.as_mut(),
                Expr::Undefined,
            )));
        }
        Expr::Call { callee, args, .. } => {
            stack.push(AstDropItem::Expr(std::mem::replace(
                callee.as_mut(),
                Expr::Undefined,
            )));
            for item in std::mem::take(args) {
                match item {
                    ArrayItem::Expr(sub) | ArrayItem::Spread(sub) => {
                        stack.push(AstDropItem::Expr(sub));
                    }
                }
            }
        }
        Expr::Sequence(exprs) => {
            for sub in std::mem::take(exprs) {
                stack.push(AstDropItem::Expr(sub));
            }
        }
    }
}

fn drain_stmt_children(s: &mut Stmt, stack: &mut Vec<AstDropItem>) {
    match s {
        Stmt::VarDecl(decls) => {
            for (pat, init) in std::mem::take(decls) {
                stack.push(AstDropItem::Pattern(pat));
                if let Some(e) = init {
                    stack.push(AstDropItem::Expr(e));
                }
            }
        }
        Stmt::FuncDecl { params, body, .. } => {
            for param in std::mem::take(params) {
                stack.push(AstDropItem::Pattern(param.pattern));
                if let Some(def) = param.default {
                    stack.push(AstDropItem::Expr(def));
                }
            }
            for stmt in std::mem::take(body) {
                stack.push(AstDropItem::Stmt(stmt));
            }
        }
        Stmt::Block(stmts) => {
            for stmt in std::mem::take(stmts) {
                stack.push(AstDropItem::Stmt(stmt));
            }
        }
        Stmt::If {
            cond,
            then_br,
            else_br,
        } => {
            stack.push(AstDropItem::Expr(std::mem::replace(cond, Expr::Undefined)));
            stack.push(AstDropItem::Stmt(std::mem::replace(
                then_br.as_mut(),
                Stmt::Break,
            )));
            if let Some(mut eb) = else_br.take() {
                stack.push(AstDropItem::Stmt(std::mem::replace(
                    eb.as_mut(),
                    Stmt::Break,
                )));
            }
        }
        Stmt::While { cond, body } => {
            stack.push(AstDropItem::Expr(std::mem::replace(cond, Expr::Undefined)));
            stack.push(AstDropItem::Stmt(std::mem::replace(
                body.as_mut(),
                Stmt::Break,
            )));
        }
        Stmt::ForClassic {
            init,
            cond,
            update,
            body,
        } => {
            if let Some(mut i) = init.take() {
                stack.push(AstDropItem::Stmt(std::mem::replace(
                    i.as_mut(),
                    Stmt::Break,
                )));
            }
            if let Some(c) = cond.take() {
                stack.push(AstDropItem::Expr(c));
            }
            if let Some(u) = update.take() {
                stack.push(AstDropItem::Expr(u));
            }
            stack.push(AstDropItem::Stmt(std::mem::replace(
                body.as_mut(),
                Stmt::Break,
            )));
        }
        Stmt::ForOf {
            pattern,
            iter,
            body,
            ..
        } => {
            stack.push(AstDropItem::Pattern(std::mem::replace(
                pattern,
                Pattern::Ident(String::new()),
            )));
            stack.push(AstDropItem::Expr(std::mem::replace(iter, Expr::Undefined)));
            stack.push(AstDropItem::Stmt(std::mem::replace(
                body.as_mut(),
                Stmt::Break,
            )));
        }
        Stmt::Return(expr) => {
            if let Some(e) = expr.take() {
                stack.push(AstDropItem::Expr(e));
            }
        }
        Stmt::Throw(expr) | Stmt::Expr(expr) => {
            stack.push(AstDropItem::Expr(std::mem::replace(expr, Expr::Undefined)));
        }
        Stmt::TryCatch {
            try_body,
            catch_body,
            finally_body,
            ..
        } => {
            for stmt in std::mem::take(try_body) {
                stack.push(AstDropItem::Stmt(stmt));
            }
            if let Some(cb) = catch_body.take() {
                for stmt in cb {
                    stack.push(AstDropItem::Stmt(stmt));
                }
            }
            if let Some(fb) = finally_body.take() {
                for stmt in fb {
                    stack.push(AstDropItem::Stmt(stmt));
                }
            }
        }
        Stmt::Break | Stmt::Continue => {}
    }
}

fn drain_pattern_children(p: &mut Pattern, stack: &mut Vec<AstDropItem>) {
    match p {
        Pattern::Ident(_) => {}
        Pattern::Array(elems) => {
            for elem in std::mem::take(elems) {
                match elem {
                    ArrayPatternElem::Hole => {}
                    ArrayPatternElem::Elem { pattern, default } => {
                        stack.push(AstDropItem::Pattern(pattern));
                        if let Some(d) = default {
                            stack.push(AstDropItem::Expr(d));
                        }
                    }
                    ArrayPatternElem::Rest(mut pat) => {
                        stack.push(AstDropItem::Pattern(std::mem::replace(
                            pat.as_mut(),
                            Pattern::Ident(String::new()),
                        )));
                    }
                }
            }
        }
        Pattern::Object(elems) => {
            for elem in std::mem::take(elems) {
                match elem {
                    ObjectPatternElem::Prop {
                        key,
                        pattern,
                        default,
                    } => {
                        if let ObjectPatternKey::Computed(e) = key {
                            stack.push(AstDropItem::Expr(e));
                        }
                        stack.push(AstDropItem::Pattern(pattern));
                        if let Some(d) = default {
                            stack.push(AstDropItem::Expr(d));
                        }
                    }
                    ObjectPatternElem::Rest(_) => {}
                }
            }
        }
    }
}

fn drain_ast_stack(mut stack: Vec<AstDropItem>) {
    while let Some(mut item) = stack.pop() {
        match &mut item {
            AstDropItem::Expr(e) => drain_expr_children(e, &mut stack),
            AstDropItem::Stmt(s) => drain_stmt_children(s, &mut stack),
            AstDropItem::Pattern(p) => drain_pattern_children(p, &mut stack),
        }
    }
}

impl Drop for Expr {
    fn drop(&mut self) {
        if matches!(
            self,
            Expr::Undefined
                | Expr::Null
                | Expr::Bool(_)
                | Expr::Number(_)
                | Expr::BigInt(_)
                | Expr::Str(_)
                | Expr::Regex(_, _)
                | Expr::Ident(_)
        ) {
            return;
        }
        let mut stack = Vec::new();
        drain_expr_children(self, &mut stack);
        if !stack.is_empty() {
            drain_ast_stack(stack);
        }
    }
}

impl Drop for Stmt {
    fn drop(&mut self) {
        if matches!(self, Stmt::Break | Stmt::Continue) {
            return;
        }
        let mut stack = Vec::new();
        drain_stmt_children(self, &mut stack);
        if !stack.is_empty() {
            drain_ast_stack(stack);
        }
    }
}

impl Drop for Pattern {
    fn drop(&mut self) {
        if matches!(self, Pattern::Ident(_)) {
            return;
        }
        let mut stack = Vec::new();
        drain_pattern_children(self, &mut stack);
        if !stack.is_empty() {
            drain_ast_stack(stack);
        }
    }
}

// ── Iterative, Depth-Bounded & Cycle-Safe Conversions ────────────────────────

enum ToSerdeFrame {
    Array {
        ptr: usize,
        arr: JsArray,
        idx: usize,
        out: Vec<Value>,
    },
    Object {
        ptr: usize,
        pending_rev: Vec<(String, JsValue)>,
        pending_key: Option<String>,
        out: Map<String, Value>,
    },
}

pub(super) fn to_serde_iter(root: &JsValue) -> Result<Value, String> {
    let mut frames: Vec<ToSerdeFrame> = Vec::new();
    let mut active: HashSet<usize> = HashSet::new();
    let mut current: Option<JsValue> = Some(root.clone());

    loop {
        if let Some(mut node) = current.take() {
            let mut promise_depth = 0usize;
            while let JsValue::Promise(promise) = node {
                promise_depth += 1;
                if promise_depth > PTC_MAX_CALL_DEPTH {
                    return Err(format!(
                        "RangeError: maximum value nesting depth exceeded ({PTC_MAX_CALL_DEPTH})"
                    ));
                }
                match promise.into_state() {
                    PromiseState::Fulfilled(inner) => node = inner,
                    PromiseState::Rejected(_) => {
                        return Err("Promise was rejected before serialization".into());
                    }
                }
            }
            let leaf_val = match node {
                JsValue::Undefined | JsValue::Null => Value::Null,
                JsValue::Bool(b) => Value::Bool(b),
                JsValue::Number(n) => {
                    if !n.is_finite() {
                        Value::Null
                    } else if n.fract() == 0.0
                        && n >= (i64::MIN as f64)
                        && n < 9_223_372_036_854_775_808.0
                    {
                        json!(n as i64)
                    } else {
                        json!(n)
                    }
                }
                JsValue::BigInt(bi) => {
                    if let Ok(i) = i64::try_from(bi) {
                        Value::Number(i.into())
                    } else if let Ok(u) = u64::try_from(bi) {
                        Value::Number(u.into())
                    } else {
                        Value::String(bi.to_string())
                    }
                }
                JsValue::String(s) => Value::String(s),
                JsValue::Regex(_, _) => Value::Object(Map::new()),
                JsValue::Array(arr) => {
                    let ptr = arr.ptr_id();
                    if !active.insert(ptr) {
                        return Err("TypeError: Converting circular structure to JSON".into());
                    }
                    if frames.len() >= PTC_MAX_CALL_DEPTH {
                        return Err(format!(
                            "RangeError: maximum value nesting depth exceeded ({PTC_MAX_CALL_DEPTH})"
                        ));
                    }
                    let cap = arr.borrow().len().min(1024);
                    frames.push(ToSerdeFrame::Array {
                        ptr,
                        arr,
                        idx: 0,
                        out: Vec::with_capacity(cap),
                    });
                    continue;
                }
                JsValue::Object(obj) => {
                    let ptr = obj.ptr_id();
                    if !active.insert(ptr) {
                        return Err("TypeError: Converting circular structure to JSON".into());
                    }
                    if frames.len() >= PTC_MAX_CALL_DEPTH {
                        return Err(format!(
                            "RangeError: maximum value nesting depth exceeded ({PTC_MAX_CALL_DEPTH})"
                        ));
                    }
                    let mut entries: Vec<(String, JsValue)> = obj
                        .borrow()
                        .iter()
                        .filter(|(_, v)| !matches!(v, JsValue::Undefined | JsValue::Function(_)))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    entries.reverse();
                    frames.push(ToSerdeFrame::Object {
                        ptr,
                        pending_rev: entries,
                        pending_key: None,
                        out: Map::new(),
                    });
                    continue;
                }
                JsValue::Date(_) => {
                    return Err(
                        "Convert Date with toISOString() or getTime() before returning JSON".into(),
                    );
                }
                JsValue::Set(_) => {
                    return Err("Convert Set to Array.from(set) before returning JSON".into());
                }
                JsValue::Function(_) | JsValue::PromiseSettler { .. } | JsValue::HostObject(_) => {
                    Value::Null
                }
                JsValue::PendingCall { .. } | JsValue::PendingSearch(_) => {
                    return Err("Promise was not awaited before serialization".into());
                }
                JsValue::Promise(_) => Value::Null,
            };
            if let Some(parent) = frames.last_mut() {
                match parent {
                    ToSerdeFrame::Array { out, .. } => out.push(leaf_val),
                    ToSerdeFrame::Object {
                        pending_key, out, ..
                    } => {
                        if let Some(k) = pending_key.take() {
                            out.insert(k, leaf_val);
                        }
                    }
                }
            } else {
                return Ok(leaf_val);
            }
        }

        let Some(top) = frames.last_mut() else {
            return Ok(Value::Null);
        };
        match top {
            ToSerdeFrame::Array { arr, idx, .. } => {
                let next_elem = arr.borrow().get(*idx).cloned();
                if let Some(elem) = next_elem {
                    *idx += 1;
                    current = Some(elem);
                    continue;
                }
            }
            ToSerdeFrame::Object {
                pending_rev,
                pending_key,
                ..
            } => {
                if let Some((k, v)) = pending_rev.pop() {
                    *pending_key = Some(k);
                    current = Some(v);
                    continue;
                }
            }
        }

        let finished = match frames.pop() {
            Some(ToSerdeFrame::Array { ptr, out, .. }) => {
                active.remove(&ptr);
                Value::Array(out)
            }
            Some(ToSerdeFrame::Object { ptr, out, .. }) => {
                active.remove(&ptr);
                Value::Object(out)
            }
            None => return Ok(Value::Null),
        };
        if let Some(parent) = frames.last_mut() {
            match parent {
                ToSerdeFrame::Array { out, .. } => out.push(finished),
                ToSerdeFrame::Object {
                    pending_key, out, ..
                } => {
                    if let Some(k) = pending_key.take() {
                        out.insert(k, finished);
                    }
                }
            }
        } else {
            return Ok(finished);
        }
    }
}

enum FromSerdeFrame<'a> {
    Array {
        iter: std::slice::Iter<'a, Value>,
        out: Vec<JsValue>,
    },
    Object {
        iter: serde_json::map::Iter<'a>,
        pending_key: Option<String>,
        out: BTreeMap<String, JsValue>,
    },
}

fn serde_number_to_js(n: &serde_json::Number) -> JsValue {
    if let Some(i) = n.as_i64() {
        let wide = i as i128;
        if (-JS_MAX_SAFE_INT..=JS_MAX_SAFE_INT).contains(&wide) {
            JsValue::Number(i as f64)
        } else {
            JsValue::BigInt(wide)
        }
    } else if let Some(u) = n.as_u64() {
        let wide = u as i128;
        if wide <= JS_MAX_SAFE_INT {
            JsValue::Number(u as f64)
        } else {
            JsValue::BigInt(wide)
        }
    } else {
        JsValue::Number(n.as_f64().unwrap_or(0.0))
    }
}

pub(super) fn from_serde_tracked(
    root: &Value,
    tracked_arrays: &mut Vec<Weak<RefCell<Vec<JsValue>>>>,
    tracked_objects: &mut Vec<Weak<RefCell<BTreeMap<String, JsValue>>>>,
) -> Result<JsValue, String> {
    let mut frames: Vec<FromSerdeFrame<'_>> = Vec::new();
    let mut current: Option<&Value> = Some(root);

    loop {
        if let Some(node) = current.take() {
            let leaf = match node {
                Value::Null => JsValue::Null,
                Value::Bool(b) => JsValue::Bool(*b),
                Value::Number(n) => serde_number_to_js(n),
                Value::String(s) => JsValue::String(s.clone()),
                Value::Array(items) => {
                    if frames.len() >= PTC_MAX_CALL_DEPTH {
                        return Err(format!(
                            "RangeError: maximum value nesting depth exceeded ({PTC_MAX_CALL_DEPTH})"
                        ));
                    }
                    frames.push(FromSerdeFrame::Array {
                        iter: items.iter(),
                        out: Vec::with_capacity(items.len().min(1024)),
                    });
                    continue;
                }
                Value::Object(map) => {
                    if frames.len() >= PTC_MAX_CALL_DEPTH {
                        return Err(format!(
                            "RangeError: maximum value nesting depth exceeded ({PTC_MAX_CALL_DEPTH})"
                        ));
                    }
                    frames.push(FromSerdeFrame::Object {
                        iter: map.iter(),
                        pending_key: None,
                        out: BTreeMap::new(),
                    });
                    continue;
                }
            };
            if let Some(parent) = frames.last_mut() {
                match parent {
                    FromSerdeFrame::Array { out, .. } => out.push(leaf),
                    FromSerdeFrame::Object {
                        pending_key, out, ..
                    } => {
                        if let Some(k) = pending_key.take() {
                            out.insert(k, leaf);
                        }
                    }
                }
            } else {
                return Ok(leaf);
            }
        }

        let Some(top) = frames.last_mut() else {
            return Ok(JsValue::Undefined);
        };
        match top {
            FromSerdeFrame::Array { iter, .. } => {
                if let Some(next_v) = iter.next() {
                    current = Some(next_v);
                    continue;
                }
            }
            FromSerdeFrame::Object {
                iter, pending_key, ..
            } => {
                if let Some((k, next_v)) = iter.next() {
                    *pending_key = Some(k.clone());
                    current = Some(next_v);
                    continue;
                }
            }
        }

        let finished = match frames.pop() {
            Some(FromSerdeFrame::Array { out, .. }) => {
                let arr = JsArray::new(out);
                tracked_arrays.push(arr.downgrade());
                JsValue::Array(arr)
            }
            Some(FromSerdeFrame::Object { out, .. }) => {
                let obj = JsObject::new(out);
                tracked_objects.push(obj.downgrade());
                JsValue::Object(obj)
            }
            None => return Ok(JsValue::Undefined),
        };
        if let Some(parent) = frames.last_mut() {
            match parent {
                FromSerdeFrame::Array { out, .. } => out.push(finished),
                FromSerdeFrame::Object {
                    pending_key, out, ..
                } => {
                    if let Some(k) = pending_key.take() {
                        out.insert(k, finished);
                    }
                }
            }
        } else {
            return Ok(finished);
        }
    }
}

enum FromExactFrame {
    Array {
        iter: std::vec::IntoIter<ExactJson>,
        out: Vec<JsValue>,
    },
    Object {
        iter: std::vec::IntoIter<(String, ExactJson)>,
        pending_key: Option<String>,
        out: BTreeMap<String, JsValue>,
    },
}

pub(super) fn from_exact_json_tracked(
    root: ExactJson,
    tracked_arrays: &mut Vec<Weak<RefCell<Vec<JsValue>>>>,
    tracked_objects: &mut Vec<Weak<RefCell<BTreeMap<String, JsValue>>>>,
) -> Result<JsValue, String> {
    let mut frames: Vec<FromExactFrame> = Vec::new();
    let mut current: Option<ExactJson> = Some(root);

    loop {
        if let Some(node) = current.take() {
            let leaf = match node {
                ExactJson::Null => JsValue::Null,
                ExactJson::Bool(b) => JsValue::Bool(b),
                ExactJson::Number(s) => {
                    if !s.contains(['.', 'e', 'E']) {
                        if let Ok(n) = s.parse::<i128>() {
                            if (-JS_MAX_SAFE_INT..=JS_MAX_SAFE_INT).contains(&n) {
                                JsValue::Number(n as f64)
                            } else {
                                JsValue::BigInt(n)
                            }
                        } else {
                            JsValue::Number(s.parse::<f64>().unwrap_or(f64::NAN))
                        }
                    } else {
                        JsValue::Number(s.parse::<f64>().unwrap_or(f64::NAN))
                    }
                }
                ExactJson::String(s) => JsValue::String(s),
                ExactJson::Array(items) => {
                    if frames.len() >= PTC_MAX_CALL_DEPTH {
                        return Err(format!(
                            "RangeError: maximum value nesting depth exceeded ({PTC_MAX_CALL_DEPTH})"
                        ));
                    }
                    let cap = items.len().min(1024);
                    frames.push(FromExactFrame::Array {
                        iter: items.into_iter(),
                        out: Vec::with_capacity(cap),
                    });
                    continue;
                }
                ExactJson::Object(entries) => {
                    if frames.len() >= PTC_MAX_CALL_DEPTH {
                        return Err(format!(
                            "RangeError: maximum value nesting depth exceeded ({PTC_MAX_CALL_DEPTH})"
                        ));
                    }
                    frames.push(FromExactFrame::Object {
                        iter: entries.into_iter(),
                        pending_key: None,
                        out: BTreeMap::new(),
                    });
                    continue;
                }
            };
            if let Some(parent) = frames.last_mut() {
                match parent {
                    FromExactFrame::Array { out, .. } => out.push(leaf),
                    FromExactFrame::Object {
                        pending_key, out, ..
                    } => {
                        if let Some(k) = pending_key.take() {
                            out.insert(k, leaf);
                        }
                    }
                }
            } else {
                return Ok(leaf);
            }
        }

        let Some(top) = frames.last_mut() else {
            return Ok(JsValue::Undefined);
        };
        match top {
            FromExactFrame::Array { iter, .. } => {
                if let Some(next_v) = iter.next() {
                    current = Some(next_v);
                    continue;
                }
            }
            FromExactFrame::Object {
                iter, pending_key, ..
            } => {
                if let Some((k, next_v)) = iter.next() {
                    *pending_key = Some(k);
                    current = Some(next_v);
                    continue;
                }
            }
        }

        let finished = match frames.pop() {
            Some(FromExactFrame::Array { out, .. }) => {
                let arr = JsArray::new(out);
                tracked_arrays.push(arr.downgrade());
                JsValue::Array(arr)
            }
            Some(FromExactFrame::Object { out, .. }) => {
                let obj = JsObject::new(out);
                tracked_objects.push(obj.downgrade());
                JsValue::Object(obj)
            }
            None => return Ok(JsValue::Undefined),
        };
        if let Some(parent) = frames.last_mut() {
            match parent {
                FromExactFrame::Array { out, .. } => out.push(finished),
                FromExactFrame::Object {
                    pending_key, out, ..
                } => {
                    if let Some(k) = pending_key.take() {
                        out.insert(k, finished);
                    }
                }
            }
        } else {
            return Ok(finished);
        }
    }
}

// ── Iterative String Conversion (non-fallible fallback) ──────────────────────

fn scalar_to_js_string(val: &JsValue) -> String {
    match val {
        JsValue::Undefined => "undefined".into(),
        JsValue::Null => "null".into(),
        JsValue::Bool(b) => b.to_string(),
        JsValue::Number(n) => {
            if n.is_nan() {
                "NaN".into()
            } else if n.is_infinite() {
                if *n > 0.0 { "Infinity" } else { "-Infinity" }.into()
            } else if n.fract() == 0.0 && n.abs() < 1e20 {
                format!("{}", *n as i128)
            } else {
                n.to_string()
            }
        }
        JsValue::BigInt(b) => b.to_string(),
        JsValue::String(s) => s.clone(),
        JsValue::Regex(pat, flags) => format!("/{pat}/{flags}"),
        JsValue::Date(date) => date.get().display(),
        JsValue::Set(_) => "[object Set]".into(),
        JsValue::Object(_) => "[object Object]".into(),
        JsValue::Function(_) | JsValue::PromiseSettler { .. } => "[Function]".into(),
        JsValue::HostObject(name) => format!("[object {name}]"),
        JsValue::Promise(_) | JsValue::PendingCall { .. } | JsValue::PendingSearch(_) => {
            "[object Promise]".into()
        }
        JsValue::Array(_) => String::new(),
    }
}

enum ToStrStep {
    Value(JsValue),
    Comma,
    LeaveArray(usize),
}

pub(super) fn js_value_to_string_iter(val: &JsValue) -> String {
    if !matches!(val, JsValue::Array(_)) {
        return scalar_to_js_string(val);
    }
    let mut out = String::new();
    let mut stack = vec![ToStrStep::Value(val.clone())];
    let mut active_arrays: HashSet<usize> = HashSet::new();
    let mut array_depth = 0usize;
    while let Some(step) = stack.pop() {
        if out.len() >= PTC_MAX_RESULT_BYTES {
            break;
        }
        match step {
            ToStrStep::Comma => out.push(','),
            ToStrStep::LeaveArray(ptr) => {
                active_arrays.remove(&ptr);
                array_depth = array_depth.saturating_sub(1);
            }
            ToStrStep::Value(JsValue::Array(arr)) => {
                let ptr = arr.ptr_id();
                if !active_arrays.insert(ptr) || array_depth >= PTC_MAX_CALL_DEPTH {
                    continue;
                }
                array_depth += 1;
                let snapshot = arr.borrow().clone();
                stack.push(ToStrStep::LeaveArray(ptr));
                for (i, item) in snapshot.into_iter().enumerate().rev() {
                    stack.push(ToStrStep::Value(item));
                    if i > 0 {
                        stack.push(ToStrStep::Comma);
                    }
                }
            }
            ToStrStep::Value(other) => {
                let piece = scalar_to_js_string(&other);
                let remaining = PTC_MAX_RESULT_BYTES.saturating_sub(out.len());
                if piece.len() <= remaining {
                    out.push_str(&piece);
                } else {
                    let mut end = remaining;
                    while end > 0 && !piece.is_char_boundary(end) {
                        end -= 1;
                    }
                    out.push_str(&piece[..end]);
                    break;
                }
            }
        }
    }
    out
}

// ── Cycle-Safe Byte Accounting ───────────────────────────────────────────────

pub(super) fn add_within(total: &mut usize, add: usize, limit: usize) -> bool {
    match total.checked_add(add) {
        Some(next) if next <= limit => {
            *total = next;
            true
        }
        _ => false,
    }
}

enum BytesStep {
    Value(JsValue),
    Leave(usize),
}

pub(super) fn accumulate_bytes_with_active(
    val: &JsValue,
    limit: usize,
    total: &mut usize,
    initial_active: Option<usize>,
) -> bool {
    if *total > limit {
        return false;
    }
    let slot_size = std::mem::size_of::<JsValue>();
    let key_size = std::mem::size_of::<String>();
    let mut active: HashSet<usize> = HashSet::new();
    if let Some(root_ptr) = initial_active {
        active.insert(root_ptr);
    }
    let mut stack: Vec<BytesStep> = vec![BytesStep::Value(val.clone())];
    while let Some(step) = stack.pop() {
        match step {
            BytesStep::Leave(ptr) => {
                active.remove(&ptr);
            }
            BytesStep::Value(cur) => {
                if !add_within(total, slot_size, limit) {
                    return false;
                }
                match cur {
                    JsValue::String(s) => {
                        if !add_within(total, s.len(), limit) {
                            return false;
                        }
                    }
                    JsValue::Regex(pat, flags) => {
                        if !add_within(total, pat.len(), limit)
                            || !add_within(total, flags.len(), limit)
                        {
                            return false;
                        }
                    }
                    JsValue::Array(arr) => {
                        let ptr = arr.ptr_id();
                        if !active.insert(ptr) {
                            continue;
                        }
                        let guard = arr.borrow();
                        if guard
                            .len()
                            .checked_mul(slot_size)
                            .is_none_or(|n| n > limit - *total)
                        {
                            return false;
                        }
                        stack.push(BytesStep::Leave(ptr));
                        for item in guard.iter() {
                            stack.push(BytesStep::Value(item.clone()));
                        }
                    }
                    JsValue::Object(obj) => {
                        let ptr = obj.ptr_id();
                        if !active.insert(ptr) {
                            continue;
                        }
                        let guard = obj.borrow();
                        if guard
                            .len()
                            .checked_mul(slot_size)
                            .is_none_or(|n| n > limit - *total)
                        {
                            return false;
                        }
                        stack.push(BytesStep::Leave(ptr));
                        for (k, v) in guard.iter() {
                            if !add_within(total, key_size, limit)
                                || !add_within(total, k.len(), limit)
                            {
                                return false;
                            }
                            stack.push(BytesStep::Value(v.clone()));
                        }
                    }
                    JsValue::Promise(promise) => match &*promise.borrow() {
                        PromiseState::Fulfilled(v) | PromiseState::Rejected(v) => {
                            stack.push(BytesStep::Value(v.clone()));
                        }
                    },
                    JsValue::Set(set) => {
                        if !set.accumulate_bytes(limit, total) {
                            return false;
                        }
                    }
                    JsValue::Function(_)
                    | JsValue::Undefined
                    | JsValue::Null
                    | JsValue::Bool(_)
                    | JsValue::Number(_)
                    | JsValue::BigInt(_)
                    | JsValue::Date(_)
                    | JsValue::PromiseSettler { .. }
                    | JsValue::HostObject(_)
                    | JsValue::PendingCall { .. }
                    | JsValue::PendingSearch(_) => {}
                }
            }
        }
    }
    true
}

pub(super) fn object_map_bytes_with_active(
    map: &BTreeMap<String, JsValue>,
    skip_key: Option<&str>,
    limit: usize,
    owner_ptr: Option<usize>,
) -> Option<usize> {
    let key_size = std::mem::size_of::<String>();
    let mut total = 0usize;
    for (k, v) in map {
        if skip_key == Some(k.as_str()) {
            continue;
        }
        if !add_within(&mut total, key_size, limit)
            || !add_within(&mut total, k.len(), limit)
            || !accumulate_bytes_with_active(v, limit, &mut total, owner_ptr)
        {
            return None;
        }
    }
    Some(total)
}

pub(super) fn check_object_entry_with_active(
    map: &BTreeMap<String, JsValue>,
    key: &str,
    val: &JsValue,
    total: &mut usize,
    limit: usize,
    owner_ptr: Option<usize>,
) -> bool {
    let key_size = std::mem::size_of::<String>();
    let mut candidate = *total;
    if add_within(&mut candidate, key_size, limit)
        && add_within(&mut candidate, key.len(), limit)
        && accumulate_bytes_with_active(val, limit, &mut candidate, owner_ptr)
    {
        *total = candidate;
        return true;
    }
    if !map.contains_key(key) {
        return false;
    }
    let Some(mut fresh) = object_map_bytes_with_active(map, Some(key), limit, owner_ptr) else {
        return false;
    };
    if !add_within(&mut fresh, key_size, limit)
        || !add_within(&mut fresh, key.len(), limit)
        || !accumulate_bytes_with_active(val, limit, &mut fresh, owner_ptr)
    {
        return false;
    }
    *total = fresh;
    true
}

pub(super) fn check_array_assign_bytes(
    vec: &[JsValue],
    index: usize,
    val: &JsValue,
    limit: usize,
    owner_ptr: usize,
) -> bool {
    let mut total = 0usize;
    for (i, existing) in vec.iter().enumerate() {
        if i == index {
            continue;
        }
        if !accumulate_bytes_with_active(existing, limit, &mut total, Some(owner_ptr)) {
            return false;
        }
    }
    accumulate_bytes_with_active(val, limit, &mut total, Some(owner_ptr))
}

// ── Exact BigInt vs IEEE-754 Number Comparison ───────────────────────────────

pub(super) fn cmp_bigint_f64(a: i128, b: f64) -> Option<Ordering> {
    if b.is_nan() {
        return None;
    }
    // 2^127 is exact in IEEE-754 f64 (exponent 127, zero mantissa).
    const TWO_POW_127: f64 = 170_141_183_460_469_231_731_687_303_715_884_105_728.0;
    if b >= TWO_POW_127 {
        return Some(Ordering::Less);
    }
    if b < -TWO_POW_127 {
        return Some(Ordering::Greater);
    }
    let trunc = b.trunc() as i128;
    match a.cmp(&trunc) {
        Ordering::Equal => {
            let frac = b.fract();
            if frac > 0.0 {
                Some(Ordering::Less)
            } else if frac < 0.0 {
                Some(Ordering::Greater)
            } else {
                Some(Ordering::Equal)
            }
        }
        ord => Some(ord),
    }
}

// ── ECMA-262 GetSubstitution for String.prototype.replace / replaceAll ───────

fn push_bounded(out: &mut String, piece: &str, limit: usize, op: &str) -> EvalResult<()> {
    let next = out.len().checked_add(piece.len()).filter(|&n| n <= limit);
    if next.is_none() {
        return Err(EvalSignal::Throw(JsValue::String(format!(
            "RangeError: {op} exceeds PTC sandbox size limit ({limit} bytes)"
        ))));
    }
    out.push_str(piece);
    Ok(())
}

/// ECMA-262 §22.1.3.18.1 `GetSubstitution`: supports `$$`, `$&`, `` $` ``, `$'`,
/// `$n` / `$nn` (`$1`..`$99`), and `$<name>` named capturing groups.
pub(super) fn expand_ecma_replacement_bounded(
    input: &str,
    caps: &Captures<'_>,
    has_named_groups: bool,
    repl: &str,
    out: &mut String,
    limit: usize,
    op: &str,
) -> EvalResult<()> {
    let Some(full_match) = caps.get(0) else {
        return Ok(());
    };
    let m_start = full_match.start();
    let m_end = full_match.end();
    let matched = full_match.as_str();
    let ncaptures = caps.len().saturating_sub(1);
    let bytes = repl.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let Some(rel_dollar) = bytes[i..].iter().position(|&b| b == b'$') else {
            push_bounded(out, &repl[i..], limit, op)?;
            break;
        };
        let dollar = i + rel_dollar;
        if dollar > i {
            push_bounded(out, &repl[i..dollar], limit, op)?;
        }
        if dollar + 1 >= bytes.len() {
            push_bounded(out, "$", limit, op)?;
            break;
        }
        let next = bytes[dollar + 1];
        match next {
            b'$' => {
                push_bounded(out, "$", limit, op)?;
                i = dollar + 2;
            }
            b'&' => {
                push_bounded(out, matched, limit, op)?;
                i = dollar + 2;
            }
            b'`' => {
                push_bounded(out, &input[..m_start], limit, op)?;
                i = dollar + 2;
            }
            b'\'' => {
                push_bounded(out, &input[m_end..], limit, op)?;
                i = dollar + 2;
            }
            b'0'..=b'9' => {
                let d1 = (next - b'0') as usize;
                if dollar + 2 < bytes.len() && bytes[dollar + 2].is_ascii_digit() {
                    let d2 = (bytes[dollar + 2] - b'0') as usize;
                    let nn = d1 * 10 + d2;
                    if (1..=ncaptures).contains(&nn) {
                        if let Some(g) = caps.get(nn) {
                            push_bounded(out, g.as_str(), limit, op)?;
                        }
                        i = dollar + 3;
                        continue;
                    }
                }
                if (1..=ncaptures).contains(&d1) {
                    if let Some(g) = caps.get(d1) {
                        push_bounded(out, g.as_str(), limit, op)?;
                    }
                    i = dollar + 2;
                } else {
                    push_bounded(out, "$", limit, op)?;
                    i = dollar + 1;
                }
            }
            b'<' if has_named_groups => {
                if let Some(rel_gt) = bytes[dollar + 2..].iter().position(|&b| b == b'>') {
                    let close = dollar + 2 + rel_gt;
                    let group_name = &repl[dollar + 2..close];
                    if let Some(g) = caps.name(group_name) {
                        push_bounded(out, g.as_str(), limit, op)?;
                    }
                    i = close + 1;
                } else {
                    push_bounded(out, "$", limit, op)?;
                    i = dollar + 1;
                }
            }
            _ => {
                push_bounded(out, "$", limit, op)?;
                i = dollar + 1;
            }
        }
    }
    Ok(())
}
