use std::collections::BTreeSet;

use crate::shlex_compat::fnmatchcase;

use super::lattice::*;
use super::state::*;
use super::word_scan::*;

impl WordExpansion {
    pub(super) fn parameter(
        &mut self,
        inner: &str,
        quoted: bool,
        state: &DeleteGuardState,
        home: &str,
    ) -> Result<(), ExpandErr> {
        if matches!(inner, "@" | "*") {
            return self.arguments(inner == "*" && quoted, quoted, state);
        }
        if matches!(inner, "#" | "?" | "$") || (inner.starts_with('#') && inner.len() > 1) {
            self.literal("0", true);
            return Ok(());
        }
        if inner == "-" {
            self.literal("h", true);
            return Ok(());
        }
        if inner == "0" {
            let vals = value_tuple(&state.zero)?;
            return self.splice(&vals, Some("$0"), quoted, state);
        }
        if inner.starts_with('!') {
            let label = format!("${inner}");
            return self.splice(&[ValueItem::Dynamic], Some(&label), quoted, state);
        }
        let Some(m) = parameter_name_re().find(inner) else {
            return Err(ExpandErr::Unenumerable);
        };
        let name = m.as_str();
        let rest = &inner[m.end()..];
        if rest.starts_with('[') {
            return self.splice(&[ValueItem::Dynamic], Some(name), quoted, state);
        }
        if matches!(name, "@" | "*") {
            if !rest.starts_with(':')
                || rest.starts_with(":-")
                || rest.starts_with(":=")
                || rest.starts_with(":?")
                || rest.starts_with(":+")
            {
                return Err(ExpandErr::Unenumerable);
            }
            return self.arguments(name == "*" && quoted, quoted, state);
        }
        let mut values = self.parameter_values(name, state, home)?;
        if !rest.is_empty() {
            let Some(&op) = PARAMETER_OPERATORS.iter().find(|&&op| rest.starts_with(op)) else {
                return Err(ExpandErr::Unenumerable);
            };
            values = self.operate(&values, op, &rest[op.len()..], state, home)?;
        }
        self.splice(&values, Some(name), quoted, state)
    }

    pub(super) fn parameter_values(
        &self,
        name: &str,
        state: &DeleteGuardState,
        home: &str,
    ) -> Result<Vec<ValueItem>, ExpandErr> {
        if !name.is_empty() && name.chars().all(|c| c.is_ascii_digit()) {
            let num = name.parse::<usize>().unwrap_or(0);
            let bv = state.positional_value(num);
            return value_tuple(&bv);
        }
        if matches!(name, "@" | "*") {
            return Ok(vec![ValueItem::Dynamic]);
        }
        if matches!(name, "#" | "?" | "$") {
            return Ok(vec![ValueItem::Literal("0".into())]);
        }
        if name == "PWD" && !state.bindings.contains_key("PWD") {
            let Some(cwds) = state.cwd_values()? else {
                return Err(ExpandErr::Unenumerable);
            };
            return Ok(cwds.into_iter().map(ValueItem::Literal).collect());
        }
        if name == "HOME"
            && !state.bindings.contains_key("HOME")
            && state
                .environment
                .as_ref()
                .and_then(|e| e.get("HOME"))
                .is_none_or(String::is_empty)
        {
            return Ok(if !home.is_empty() {
                vec![ValueItem::Literal(home.to_owned())]
            } else {
                vec![ValueItem::Dynamic]
            });
        }
        let value = state.get_value(name)?;
        if matches!(value, BindingVal::Overflow) && !self.split {
            return Err(ExpandErr::Overflowed);
        }
        value_tuple(&value)
    }

    pub(super) fn word_values(
        &self,
        word: &str,
        state: &DeleteGuardState,
        home: &str,
    ) -> Result<Vec<ValueItem>, ExpandErr> {
        Ok(expand_word(word, state, home, false, false)?.values())
    }

    pub(super) fn operate(
        &self,
        values: &[ValueItem],
        operator: &str,
        word: &str,
        state: &DeleteGuardState,
        home: &str,
    ) -> Result<Vec<ValueItem>, ExpandErr> {
        let colon = operator.starts_with(':');
        if matches!(operator, ":-" | "-" | ":=" | "=") {
            let default = self.word_values(word, state, home)?;
            let mut out = Vec::new();
            for value in values {
                match value {
                    ValueItem::Literal(s) if s.is_empty() => {
                        out.extend(default.iter().cloned());
                        if !colon {
                            out.push(ValueItem::Literal(String::new()));
                        }
                    }
                    ValueItem::Dynamic => {
                        out.extend(default.iter().cloned());
                        out.push(if colon {
                            ValueItem::Trusted
                        } else {
                            ValueItem::Dynamic
                        });
                    }
                    _ => out.push(value.clone()),
                }
            }
            return Ok(dedupe_values(out));
        }
        if matches!(operator, ":?" | "?") {
            let mut out = Vec::new();
            for value in values {
                match value {
                    ValueItem::Literal(s) if s.is_empty() && colon => {}
                    ValueItem::Dynamic => out.push(if colon {
                        ValueItem::Trusted
                    } else {
                        ValueItem::Dynamic
                    }),
                    _ => out.push(value.clone()),
                }
            }
            return Ok(dedupe_values(out));
        }
        if matches!(operator, ":+" | "+") {
            let alternate = self.word_values(word, state, home)?;
            let mut out = Vec::new();
            for value in values {
                match value {
                    ValueItem::Dynamic => {
                        out.push(ValueItem::Literal(String::new()));
                        out.extend(alternate.iter().cloned());
                    }
                    ValueItem::Literal(s) if s.is_empty() && !colon => {
                        out.push(ValueItem::Literal(String::new()));
                        out.extend(alternate.iter().cloned());
                    }
                    ValueItem::Literal(s) if s.is_empty() => {
                        out.push(ValueItem::Literal(String::new()));
                    }
                    _ => out.extend(alternate.iter().cloned()),
                }
            }
            return Ok(dedupe_values(out));
        }
        if matches!(operator, "#" | "##" | "%" | "%%") {
            let patterns = self.word_values(word, state, home)?;
            let mut out = Vec::new();
            for value in values {
                for pat in &patterns {
                    out.push(trim_value(value, pat, operator));
                }
            }
            return Ok(dedupe_values(out));
        }
        if matches!(operator, "/" | "//" | "/#" | "/%") {
            let (pattern, replacement) = match word.split_once('/') {
                Some((p, r)) => (p, r),
                None => (word, ""),
            };
            let patterns = self.word_values(pattern, state, home)?;
            let replacements = self.word_values(replacement, state, home)?;
            let mut out = Vec::new();
            for value in values {
                for pat in &patterns {
                    for rep in &replacements {
                        out.push(replace_pattern(value, operator, pat, rep));
                    }
                }
            }
            return Ok(dedupe_values(out));
        }
        if operator == ":" {
            return Ok(dedupe_values(
                values.iter().map(|v| substring_value(v, word)),
            ));
        }
        if matches!(operator, "^" | "^^" | "," | ",,") && word.is_empty() {
            return Ok(dedupe_values(
                values.iter().map(|v| convert_case(v, operator)),
            ));
        }
        Ok(vec![ValueItem::Dynamic])
    }

    pub(super) fn arguments(
        &mut self,
        joined: bool,
        quoted: bool,
        state: &DeleteGuardState,
    ) -> Result<(), ExpandErr> {
        let (prefix, tail) = &state.positional;
        if joined {
            for (pos, value) in prefix.iter().enumerate() {
                if pos > 0 {
                    self.literal(" ", true);
                }
                let vals = value_tuple(value)?;
                let label = format!("${}", pos + 1);
                self.splice(&vals, Some(&label), true, state)?;
            }
            if !tail.is_empty_tuple() {
                let without = self.alternatives.clone();
                if !prefix.is_empty() {
                    self.literal(" ", true);
                }
                let vals = value_tuple(tail)?;
                self.splice(&vals, Some("$*"), true, state)?;
                let mut combined = without;
                combined.append(&mut self.alternatives);
                self.keep(combined)?;
            }
            return Ok(());
        }
        let unquoted = self.split && !quoted;
        let ifs = if unquoted {
            self.ifs(state)?
        } else {
            String::new()
        };
        let mut alts = std::mem::take(&mut self.alternatives);
        for (pos, value) in prefix.iter().enumerate() {
            if pos > 0 {
                alts = alts.into_iter().map(close_field).collect();
            }
            let vals = value_tuple(value)?;
            let label = format!("${}", pos + 1);
            let mut next = Vec::new();
            for alt in &alts {
                for item in &vals {
                    next.push(splice_alt(alt, item, Some(&label), quoted, unquoted, &ifs));
                }
            }
            if next.len() > DELETE_BINDING_CAP {
                return Err(ExpandErr::Overflowed);
            }
            alts = next;
        }
        if !tail.is_empty_tuple() {
            let vals = value_tuple(tail)?;
            let mut more = Vec::new();
            for alt in &alts {
                let base = if !prefix.is_empty() {
                    close_field(alt.clone())
                } else {
                    alt.clone()
                };
                for item in &vals {
                    more.push(splice_alt(&base, item, Some("$@"), quoted, unquoted, &ifs));
                }
            }
            alts.extend(more);
            for alt in &mut alts {
                alt.uncertain.insert("$@".into());
            }
        }
        self.keep(alts)
    }
}

pub(super) fn split_by_ifs<'a>(text: &'a str, ifs: &str) -> Vec<&'a str> {
    if ifs.is_empty() || text.is_empty() {
        return vec![text];
    }
    let mut parts = Vec::new();
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i < text.len() {
        let ch = text[i..].chars().next().expect("char");
        if ifs.contains(ch) {
            parts.push(&text[seg_start..i]);
            i += ch.len_utf8();
            while i < text.len() {
                let c2 = text[i..].chars().next().expect("char");
                if ifs.contains(c2) {
                    i += c2.len_utf8();
                } else {
                    break;
                }
            }
            seg_start = i;
        } else {
            i += ch.len_utf8();
        }
    }
    parts.push(&text[seg_start..]);
    parts
}

pub(super) fn splice_alt(
    alternative: &Alternative,
    value: &ValueItem,
    name: Option<&str>,
    quoted: bool,
    unquoted: bool,
    ifs: &str,
) -> Alternative {
    let mut alt = alternative.clone();
    match value {
        ValueItem::Dynamic | ValueItem::Trusted => {
            let label = name.unwrap_or("an expansion").to_owned();
            let is_dynamic = matches!(value, ValueItem::Dynamic);
            let is_trusted = matches!(value, ValueItem::Trusted);
            if is_dynamic {
                alt.names.insert(label.clone());
            }
            alt.present = alt.present || quoted || is_trusted;
            alt.trusted = alt.trusted || is_trusted;
            if unquoted {
                alt.uncertain.insert(label);
            }
            return alt;
        }
        ValueItem::Literal(_) | ValueItem::Collapsed { .. } => {}
    }
    let (raw_text, names) = match value {
        ValueItem::Collapsed { text, names } => (text.as_str(), names.clone()),
        ValueItem::Literal(s) => (s.as_str(), BTreeSet::new()),
        _ => unreachable!(),
    };
    let (text, marked) = match raw_text.strip_suffix(GLOB_MARK) {
        Some(stripped) => (stripped, true),
        None => (raw_text, false),
    };
    let segments = split_by_ifs(text, ifs);
    let last_pos = segments.len() - 1;
    for (pos, seg) in segments.into_iter().enumerate() {
        if pos > 0 {
            alt = close_field(alt);
        }
        alt.text.push_str(seg);
        alt.names.extend(names.iter().cloned());
        alt.glob = alt.glob || (unquoted && has_glob(seg)) || (marked && pos == last_pos);
        alt.present = alt.present || quoted || !seg.is_empty();
    }
    if !ifs.is_empty()
        && ifs
            .chars()
            .any(|ch| !DEFAULT_IFS.contains(ch) && text.contains(ch))
    {
        alt.uncertain.insert("IFS".into());
    }
    alt
}

pub(super) fn close_field(mut alt: Alternative) -> Alternative {
    if alt.present || !alt.text.is_empty() {
        alt.closed.push(Field {
            text: std::mem::take(&mut alt.text),
            names: std::mem::take(&mut alt.names),
            glob: alt.glob,
            trusted: alt.trusted,
        });
    } else {
        alt.text.clear();
        alt.names.clear();
    }
    alt.glob = false;
    alt.present = false;
    alt.trusted = false;
    alt
}

pub(super) fn trim_value(value: &ValueItem, pattern: &ValueItem, operator: &str) -> ValueItem {
    let ValueItem::Literal(pat) = pattern else {
        return ValueItem::Dynamic;
    };
    let Some((text, names, glob)) = split_value(value) else {
        return ValueItem::Dynamic;
    };
    if glob {
        return ValueItem::Dynamic;
    }
    let bounds: Vec<usize> = text
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(text.len()))
        .collect();
    let trimmed = if matches!(operator, "#" | "##") {
        let cut = if operator == "#" {
            bounds
                .iter()
                .copied()
                .find(|&end| fnmatchcase(&text[..end], pat))
                .unwrap_or(0)
        } else {
            bounds
                .iter()
                .rev()
                .copied()
                .find(|&end| fnmatchcase(&text[..end], pat))
                .unwrap_or(0)
        };
        &text[cut..]
    } else {
        let cut = if operator == "%" {
            bounds
                .iter()
                .rev()
                .copied()
                .find(|&start| fnmatchcase(&text[start..], pat))
                .unwrap_or(text.len())
        } else {
            bounds
                .iter()
                .copied()
                .find(|&start| fnmatchcase(&text[start..], pat))
                .unwrap_or(text.len())
        };
        &text[..cut]
    };
    field_value(trimmed, &names, false, false)
}

pub(super) fn replace_pattern(
    value: &ValueItem,
    operator: &str,
    pattern: &ValueItem,
    replacement: &ValueItem,
) -> ValueItem {
    let (ValueItem::Literal(val), ValueItem::Literal(pat), ValueItem::Literal(rep)) =
        (value, pattern, replacement)
    else {
        return ValueItem::Dynamic;
    };
    if has_glob(pat) || val.ends_with(GLOB_MARK) {
        return ValueItem::Dynamic;
    }
    if pat.is_empty() {
        return ValueItem::Literal(val.clone());
    }
    let out = match operator {
        "/" => val.replacen(pat.as_str(), rep.as_str(), 1),
        "//" => val.replace(pat.as_str(), rep.as_str()),
        "/#" => match val.strip_prefix(pat.as_str()) {
            Some(rest) => format!("{rep}{rest}"),
            None => val.clone(),
        },
        _ => match val.strip_suffix(pat.as_str()) {
            Some(rest) => format!("{rest}{rep}"),
            None => val.clone(),
        },
    };
    ValueItem::Literal(out)
}

pub(super) fn substring_value(value: &ValueItem, specification: &str) -> ValueItem {
    let ValueItem::Literal(val) = value else {
        return ValueItem::Dynamic;
    };
    if val.ends_with(GLOB_MARK) {
        return ValueItem::Dynamic;
    }
    let parts: Vec<&str> = specification.split(':').collect();
    if parts.len() != 1 && parts.len() != 2 {
        return ValueItem::Dynamic;
    }
    let mut numbers = Vec::with_capacity(parts.len());
    for part in parts {
        let Ok(n) = part.trim().parse::<isize>() else {
            return ValueItem::Dynamic;
        };
        numbers.push(n);
    }
    let chars: Vec<char> = val.chars().collect();
    let len = chars.len() as isize;
    let start = if numbers[0] >= 0 {
        numbers[0].min(len) as usize
    } else {
        (len + numbers[0]).max(0) as usize
    };
    if numbers.len() == 1 {
        return ValueItem::Literal(chars[start..].iter().collect());
    }
    let end_isize = if numbers[1] >= 0 {
        (start as isize) + numbers[1]
    } else {
        len + numbers[1]
    };
    let end = end_isize.clamp(0, len) as usize;
    if end <= start {
        ValueItem::Literal(String::new())
    } else {
        ValueItem::Literal(chars[start..end].iter().collect())
    }
}

pub(super) fn convert_case(value: &ValueItem, operator: &str) -> ValueItem {
    let Some((mut text, names, glob)) = split_value(value) else {
        return value.clone();
    };
    match operator {
        "^^" => text = text.to_uppercase(),
        ",," => text = text.to_lowercase(),
        "^" | "," if !text.is_empty() => {
            let mut chars = text.chars();
            if let Some(first) = chars.next() {
                let converted: String = if operator == "^" {
                    first.to_uppercase().collect()
                } else {
                    first.to_lowercase().collect()
                };
                text = format!("{converted}{}", chars.as_str());
            }
        }
        _ => {}
    }
    field_value(&text, &names, glob, false)
}
