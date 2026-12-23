use std::collections::BTreeSet;

use crate::dangerous_cmd::ansi_c_span;

use super::lattice::*;
use super::param_expand::*;
use super::producers::*;
use super::state::*;

// ── Word expansion ──────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(super) struct Field {
    pub(super) text: String,
    pub(super) names: BTreeSet<String>,
    pub(super) glob: bool,
    pub(super) trusted: bool,
}

#[derive(Debug, Clone)]
pub(super) struct Alternative {
    pub(super) closed: Vec<Field>,
    pub(super) text: String,
    pub(super) names: BTreeSet<String>,
    pub(super) glob: bool,
    pub(super) present: bool,
    pub(super) uncertain: BTreeSet<String>,
    pub(super) trusted: bool,
}

impl Alternative {
    pub(super) fn start() -> Self {
        Self {
            closed: Vec::new(),
            text: String::new(),
            names: BTreeSet::new(),
            glob: false,
            present: false,
            uncertain: BTreeSet::new(),
            trusted: false,
        }
    }
}

pub(super) struct Expansion {
    pub(super) candidates: Vec<String>,
    pub(super) unproven: BTreeSet<String>,
    pub(super) collapsed: Vec<BTreeSet<String>>,
}

pub(super) enum WordResult {
    Single(WordExpansion),
    Braced(Vec<(Vec<Field>, BTreeSet<String>)>),
}

impl WordResult {
    pub(super) fn fields(self) -> Vec<(Vec<Field>, BTreeSet<String>)> {
        match self {
            WordResult::Single(we) => we.fields(),
            WordResult::Braced(alts) => alts,
        }
    }

    pub(super) fn values(self) -> Vec<ValueItem> {
        match self {
            WordResult::Single(we) => we.values(),
            WordResult::Braced(_) => vec![ValueItem::Dynamic],
        }
    }
}

pub(super) fn brace_variants(raw: &str) -> Result<Option<Vec<String>>, ExpandErr> {
    let Some((start, end, parts)) = first_brace(raw)? else {
        return Ok(None);
    };
    let mut variants = Vec::new();
    for part in parts {
        let word = format!("{}{}{}", &raw[..start], part, &raw[end + 1..]);
        match brace_variants(&word)? {
            Some(sub) => variants.extend(sub),
            None => variants.push(word),
        }
        if variants.len() > DELETE_BINDING_CAP {
            return Err(ExpandErr::Overflowed);
        }
    }
    Ok(Some(variants))
}

pub(super) fn first_brace(raw: &str) -> Result<Option<(usize, usize, Vec<String>)>, ExpandErr> {
    let mut quote: Option<char> = None;
    let mut index = 0usize;
    while index < raw.len() {
        let ch = raw[index..].chars().next().expect("char");
        if ch == '\\' && quote != Some('\'') {
            index += 1;
            if index < raw.len() {
                let next = raw[index..].chars().next().expect("char");
                index += next.len_utf8();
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
        } else if ch == '{' && quote.is_none() && !(index > 0 && raw.as_bytes()[index - 1] == b'$')
        {
            if let Some((end, parts)) = brace_parts(raw, index)? {
                return Ok(Some((index, end, parts)));
            }
        }
        index += ch.len_utf8();
    }
    Ok(None)
}

pub(super) fn brace_parts(
    raw: &str,
    start: usize,
) -> Result<Option<(usize, Vec<String>)>, ExpandErr> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut index = start;
    let mut cut = vec![start];
    let mut closed = false;
    while index < raw.len() {
        let ch = raw[index..].chars().next().expect("char");
        if ch == '\\' && quote != Some('\'') {
            index += 1;
            if index < raw.len() {
                let next = raw[index..].chars().next().expect("char");
                index += next.len_utf8();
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
        } else if quote.is_none() && ch == '{' && !(index > 0 && raw.as_bytes()[index - 1] == b'$')
        {
            depth += 1;
        } else if quote.is_none() && ch == '}' {
            depth -= 1;
            if depth == 0 {
                cut.push(index);
                closed = true;
                break;
            }
        } else if quote.is_none() && ch == ',' && depth == 1 {
            cut.push(index);
        }
        index += ch.len_utf8();
    }
    if !closed {
        return Ok(None);
    }
    let end = *cut.last().expect("cut");
    if cut.len() > 2 {
        let parts = cut
            .windows(2)
            .map(|w| raw[w[0] + 1..w[1]].to_owned())
            .collect();
        return Ok(Some((end, parts)));
    }
    let inner = &raw[start + 1..end];
    let Some(caps) = brace_sequence_re().captures(inner) else {
        return Ok(None);
    };
    let numbers = caps.get(1).is_some();
    let (first, last): (i64, i64) = if numbers {
        let a = caps
            .get(1)
            .ok_or(ExpandErr::Unenumerable)?
            .as_str()
            .parse::<i64>()
            .map_err(|_| ExpandErr::Unenumerable)?;
        let b = caps
            .get(2)
            .ok_or(ExpandErr::Unenumerable)?
            .as_str()
            .parse::<i64>()
            .map_err(|_| ExpandErr::Unenumerable)?;
        (a, b)
    } else {
        let a = caps
            .get(4)
            .and_then(|m| m.as_str().chars().next())
            .ok_or(ExpandErr::Unenumerable)? as i64;
        let b = caps
            .get(5)
            .and_then(|m| m.as_str().chars().next())
            .ok_or(ExpandErr::Unenumerable)? as i64;
        (a, b)
    };
    let raw_step: i64 = caps
        .get(3)
        .or_else(|| caps.get(6))
        .map(|m| m.as_str().parse::<i64>().unwrap_or(1))
        .unwrap_or(1);
    let step = raw_step.unsigned_abs().max(1);
    let span = last.abs_diff(first);
    let count = (span / step).checked_add(1).ok_or(ExpandErr::Overflowed)?;
    if count > DELETE_BINDING_CAP as u64 {
        return Err(ExpandErr::Overflowed);
    }
    let step_i128 = i128::from(step);
    let direction = if last >= first { step_i128 } else { -step_i128 };
    let mut parts = Vec::with_capacity(count as usize);
    for pos in 0..i128::from(count) {
        let val = i128::from(first) + pos * direction;
        if numbers {
            parts.push(val.to_string());
        } else {
            parts.push(char::from_u32(val as u32).unwrap_or('a').to_string());
        }
    }
    Ok(Some((end, parts)))
}

pub(super) fn expand_word(
    raw: &str,
    state: &DeleteGuardState,
    home: &str,
    split: bool,
    heredoc: bool,
) -> Result<WordResult, ExpandErr> {
    if split && !heredoc {
        if let Some(variants) = brace_variants(raw)? {
            let mut fields = scan_word(raw, state, home, split, heredoc)?.fields();
            let mut products: Vec<(Vec<Field>, BTreeSet<String>)> =
                vec![(Vec::new(), BTreeSet::new())];
            for variant in variants {
                let alts = scan_word(&variant, state, home, split, heredoc)?.fields();
                let mut next = Vec::new();
                for (fields_so_far, uncertain) in &products {
                    for (more, more_uncertain) in &alts {
                        let mut f = fields_so_far.clone();
                        f.extend(more.iter().cloned());
                        let mut u = uncertain.clone();
                        u.extend(more_uncertain.iter().cloned());
                        next.push((f, u));
                        if next.len() > DELETE_BINDING_CAP {
                            return Err(ExpandErr::Overflowed);
                        }
                    }
                }
                products = next;
            }
            fields.extend(products);
            return Ok(WordResult::Braced(fields));
        }
    }
    Ok(WordResult::Single(scan_word(
        raw, state, home, split, heredoc,
    )?))
}

pub(super) fn expand_delete_operand(
    raw: &str,
    state: &DeleteGuardState,
    home: &str,
) -> Result<Option<Expansion>, ExpandErr> {
    let mut words = vec![raw.to_owned()];
    match brace_variants(raw) {
        Ok(Some(v)) => words.extend(v),
        Ok(None) => {}
        Err(ExpandErr::Deferred) => return Err(ExpandErr::Deferred),
        Err(ExpandErr::Unenumerable | ExpandErr::Overflowed) => return Ok(None),
    }
    let mut alternatives = Vec::new();
    for word in &words {
        match scan_word(word, state, home, true, false) {
            Ok(we) => alternatives.extend(we.fields()),
            Err(ExpandErr::Deferred) => return Err(ExpandErr::Deferred),
            Err(ExpandErr::Unenumerable | ExpandErr::Overflowed) => return Ok(None),
        }
    }
    let mut candidates = Vec::new();
    let mut collapsed = Vec::new();
    let mut unproven = BTreeSet::new();
    for (fields, _uncertain) in alternatives {
        for field in fields {
            if field.trusted {
                continue;
            }
            let mut cand = field.text;
            if field.glob {
                cand.push_str(GLOB_MARK);
            }
            unproven.extend(field.names.iter().cloned());
            collapsed.push(field.names);
            candidates.push(cand);
        }
    }
    Ok(Some(Expansion {
        candidates,
        unproven,
        collapsed,
    }))
}

pub(super) fn scan_word(
    raw: &str,
    state: &DeleteGuardState,
    home: &str,
    split: bool,
    heredoc: bool,
) -> Result<WordExpansion, ExpandErr> {
    let mut expansion = WordExpansion::new(split);
    let mut quote: Option<char> = None;
    let mut index = 0usize;
    let len = raw.len();
    while index < len {
        let ch = raw[index..].chars().next().expect("char");
        if quote == Some('\'') {
            let Some(rel) = raw[index..].find('\'') else {
                return Err(ExpandErr::Unenumerable);
            };
            expansion.literal(&raw[index..index + rel], true);
            quote = None;
            index = index + rel + 1;
        } else if ch == '\\' {
            index = expansion.escape(raw, index, quote == Some('"'), heredoc);
        } else if ch == '\'' && quote.is_none() && !heredoc {
            expansion.quote_seen();
            quote = Some('\'');
            index += 1;
        } else if ch == '"' && !heredoc {
            if quote.is_none()
                && !raw[index..].starts_with("\"$@\"")
                && !raw[index..].starts_with("\"${@}\"")
            {
                expansion.quote_seen();
            }
            quote = if quote.is_some() { None } else { Some('"') };
            index += 1;
        } else if ch == '$' {
            index = expansion.dollar(raw, index, quote == Some('"') || heredoc, state, home)?;
        } else if ch == '`' {
            index = expansion.backtick(raw, index, quote == Some('"') || heredoc, state, home)?;
        } else if ch == '~' && index == 0 && quote.is_none() && !heredoc {
            index = expansion.tilde(raw, state, home)?;
        } else {
            let mut end = index + ch.len_utf8();
            while end < len {
                let c2 = raw[end..].chars().next().expect("char");
                if matches!(c2, '\\' | '\'' | '"' | '$' | '`') {
                    break;
                }
                end += c2.len_utf8();
            }
            expansion.literal(&raw[index..end], quote.is_some() || heredoc);
            index = end;
        }
    }
    if quote.is_some() {
        return Err(ExpandErr::Unenumerable);
    }
    Ok(expansion)
}

pub(super) struct WordExpansion {
    pub(super) split: bool,
    pub(super) alternatives: Vec<Alternative>,
}

impl WordExpansion {
    pub(super) fn new(split: bool) -> Self {
        Self {
            split,
            alternatives: vec![Alternative::start()],
        }
    }

    pub(super) fn fields(self) -> Vec<(Vec<Field>, BTreeSet<String>)> {
        self.alternatives
            .into_iter()
            .map(|alt| {
                let closed = close_field(alt);
                (closed.closed, closed.uncertain)
            })
            .collect()
    }

    pub(super) fn values(self) -> Vec<ValueItem> {
        dedupe_values(
            self.alternatives
                .into_iter()
                .map(|alt| field_value(&alt.text, &alt.names, alt.glob, alt.trusted)),
        )
    }

    pub(super) fn literal(&mut self, chunk: &str, quoted: bool) {
        let glob = self.split && !quoted && has_glob(chunk);
        for alt in &mut self.alternatives {
            alt.text.push_str(chunk);
            alt.glob = alt.glob || glob;
            alt.present = alt.present || quoted || !chunk.is_empty();
        }
    }

    pub(super) fn quote_seen(&mut self) {
        for alt in &mut self.alternatives {
            alt.present = true;
        }
    }

    pub(super) fn keep(&mut self, alts: Vec<Alternative>) -> Result<(), ExpandErr> {
        if alts.len() > DELETE_BINDING_CAP {
            return Err(ExpandErr::Overflowed);
        }
        self.alternatives = alts;
        Ok(())
    }

    pub(super) fn ifs(&self, state: &DeleteGuardState) -> Result<String, ExpandErr> {
        match state.bindings.get("IFS") {
            None => Ok(DEFAULT_IFS.to_owned()),
            Some(BindingVal::Values(v)) if v.len() == 1 => match &v[0] {
                ValueItem::Literal(s) => Ok(s.clone()),
                _ => Err(ExpandErr::Unenumerable),
            },
            _ => Err(ExpandErr::Unenumerable),
        }
    }

    pub(super) fn splice(
        &mut self,
        values: &[ValueItem],
        name: Option<&str>,
        quoted: bool,
        state: &DeleteGuardState,
    ) -> Result<(), ExpandErr> {
        let unquoted = self.split && !quoted;
        let ifs = if unquoted {
            self.ifs(state)?
        } else {
            String::new()
        };
        let mut next = Vec::new();
        for alt in &self.alternatives {
            for val in values {
                next.push(splice_alt(alt, val, name, quoted, unquoted, &ifs));
            }
        }
        self.keep(next)
    }

    pub(super) fn escape(
        &mut self,
        raw: &str,
        index: usize,
        in_double: bool,
        heredoc: bool,
    ) -> usize {
        let rest = &raw[index + 1..];
        if let Some(following) = rest.chars().next() {
            let special = !(in_double || heredoc)
                || matches!(following, '$' | '`' | '\\' | '\n')
                || (in_double && following == '"');
            if special {
                if following != '\n' {
                    let mut buf = [0u8; 4];
                    self.literal(following.encode_utf8(&mut buf), true);
                }
                return index + 1 + following.len_utf8();
            }
        }
        self.literal("\\", true);
        index + 1
    }

    pub(super) fn dollar(
        &mut self,
        raw: &str,
        index: usize,
        quoted: bool,
        state: &DeleteGuardState,
        home: &str,
    ) -> Result<usize, ExpandErr> {
        let rest = &raw[index + 1..];
        let following = rest.chars().next();
        if following == Some('\'') && !quoted {
            return self.ansi_c(raw, index, state);
        }
        if following == Some('"') && !quoted {
            return Ok(index + 1);
        }
        if raw[index..].starts_with("$((") {
            if let Some(end) = arithmetic_end(raw, index + 3) {
                self.literal("0", true);
                return Ok(end);
            }
        }
        if following == Some('(') {
            let Some(end) = substitution_end_body(raw, index + 2) else {
                return Err(ExpandErr::Unenumerable);
            };
            let body = raw[index + 2..end].trim();
            let vals = substitution_values(body, state, home)?;
            let label = format!("$({})", brief(body));
            self.splice(&vals, Some(&label), quoted, state)?;
            return Ok(end + 1);
        }
        if following == Some('{') {
            let Some(end) = parameter_end(raw, index + 2) else {
                return Err(ExpandErr::Unenumerable);
            };
            self.parameter(&raw[index + 2..end], quoted, state, home)?;
            return Ok(end + 1);
        }
        if let Some(m) = parameter_name_re().find(rest) {
            let matched = m.as_str();
            let first = matched.chars().next().expect("first");
            let name = if first.is_ascii_digit() {
                &matched[..1]
            } else {
                matched
            };
            self.parameter(name, quoted, state, home)?;
            return Ok(index + 1 + name.len());
        }
        self.literal("$", true);
        Ok(index + 1)
    }

    pub(super) fn backtick(
        &mut self,
        raw: &str,
        index: usize,
        quoted: bool,
        state: &DeleteGuardState,
        home: &str,
    ) -> Result<usize, ExpandErr> {
        let mut body = String::new();
        let mut pos = index + 1;
        while pos < raw.len() {
            let ch = raw[pos..].chars().next().expect("char");
            if ch == '`' {
                let text = body.trim();
                let vals = substitution_values(text, state, home)?;
                let label = format!("`{}`", brief(text));
                self.splice(&vals, Some(&label), quoted, state)?;
                return Ok(pos + 1);
            }
            if ch == '\\' {
                if let Some(next) = raw[pos + 1..].chars().next() {
                    if matches!(next, '$' | '`' | '\\') {
                        body.push(next);
                        pos += 1 + next.len_utf8();
                        continue;
                    }
                }
            }
            body.push(ch);
            pos += ch.len_utf8();
        }
        Err(ExpandErr::Unenumerable)
    }

    pub(super) fn tilde(
        &mut self,
        raw: &str,
        state: &DeleteGuardState,
        home: &str,
    ) -> Result<usize, ExpandErr> {
        let tail = match raw.find('/') {
            Some(slash) => &raw[1..slash],
            None => &raw[1..],
        };
        if !tail.is_empty() {
            return Err(ExpandErr::Unenumerable);
        }
        let vals = self.parameter_values("HOME", state, home)?;
        self.splice(&vals, Some("HOME"), true, state)?;
        Ok(1)
    }

    pub(super) fn ansi_c(
        &mut self,
        raw: &str,
        index: usize,
        state: &DeleteGuardState,
    ) -> Result<usize, ExpandErr> {
        let mut decoded = String::new();
        let Some(end) = ansi_c_span(raw, index, &mut decoded) else {
            return Err(ExpandErr::Unenumerable);
        };
        let posix_fallback = format!("${}", &raw[index + 2..end - 1]);
        self.splice(
            &[
                ValueItem::Literal(decoded),
                ValueItem::Literal(posix_fallback),
            ],
            None,
            true,
            state,
        )?;
        Ok(end)
    }
}
