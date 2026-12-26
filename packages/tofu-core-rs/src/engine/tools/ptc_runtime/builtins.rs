//! Pure data operations in the task VM. No wall clock, local timezone or external handles.
use super::{EvalResult, EvalSignal, JsValue};
use chrono::{DateTime, Datelike, NaiveDate, SecondsFormat, Timelike, Utc};
use indexmap::IndexSet;
use std::{cell::RefCell, rc::Rc};

/// ECMA-262 Number.prototype.toFixed. Keep the original binary fraction
/// until formatting, including when a decimal input lies just below a tie.
pub(super) fn to_fixed(n: f64, precision: Option<&JsValue>) -> EvalResult<JsValue> {
    let digits = precision.map_or(0.0, JsValue::to_number).trunc();
    let digits = if digits.is_nan() { 0.0 } else { digits };
    if !(0.0..=100.0).contains(&digits) {
        return Err(EvalSignal::Throw(JsValue::String(
            "RangeError: toFixed precision must be between 0 and 100".into(),
        )));
    }
    if !n.is_finite() {
        return Ok(JsValue::String(JsValue::Number(n).to_js_string()));
    }
    if n.abs() >= 1e21 {
        return Ok(JsValue::String(format!("{n:e}").replace('e', "e+")));
    }
    let places = digits as usize;
    let n = if n == 0.0 { 0.0 } else { n };
    let mut out = format!("{n:.places$}");
    // Rust rounds exact ties to even, JS rounds them away from zero.
    // Scaling by 2^places is exact. The remaining factor 5^places is
    // 1 modulo 4, preserving the half and the parity of its lower integer.
    if (n.abs() * 2.0_f64.powi(places as i32)) % 2.0 == 0.5 {
        if let Some(last) = out.pop() {
            out.push(char::from(last as u8 + 1));
        }
    }
    Ok(JsValue::String(out))
}

pub(super) fn construct(
    kind: &str,
    args: Vec<JsValue>,
    max_bytes: usize,
    tick: &mut dyn FnMut() -> EvalResult<()>,
) -> EvalResult<JsValue> {
    match kind {
        "Date" => {
            let date = match args.as_slice() {
                [JsValue::String(s)] => JsDate::parse(s),
                [JsValue::Date(date)] => date.get(),
                [_, _, ..] => JsDate::utc(&args),
                [JsValue::Number(ms)] => JsDate(
                    ms.is_finite()
                        .then(|| DateTime::from_timestamp_millis(*ms as i64))
                        .flatten(),
                ),
                [JsValue::Null] => JsDate(DateTime::from_timestamp_millis(0)),
                [JsValue::Undefined] => JsDate(None),
                _ => {
                    return Err(EvalSignal::Fatal(
                        "new Date requires an explicit ISO timestamp, epoch milliseconds or calendar components".into(),
                    ))
                }
            };
            Ok(JsValue::Date(Rc::new(std::cell::Cell::new(date))))
        }
        "Set" => {
            let mut inner = JsSetInner {
                items: IndexSet::new(),
                bytes: 0,
            };
            match args.into_iter().next() {
                None | Some(JsValue::Null | JsValue::Undefined) => {}
                Some(JsValue::Array(arr)) => {
                    let values = arr.borrow().clone();
                    for value in values {
                        tick()?;
                        inner.insert_bounded(Key::from_js(value)?, max_bytes, "Set")?;
                    }
                }
                Some(JsValue::Set(set)) => {
                    let keys: Vec<Key> = set.0.borrow().items.iter().cloned().collect();
                    for key in keys {
                        tick()?;
                        inner.insert_bounded(key, max_bytes, "Set")?;
                    }
                }
                Some(JsValue::String(s)) => {
                    for ch in s.chars() {
                        tick()?;
                        inner.insert_bounded(Key::String(ch.into()), max_bytes, "Set")?;
                    }
                }
                _ => {
                    return Err(EvalSignal::Fatal(
                        "Set requires an iterable of scalar keys".into(),
                    ))
                }
            }
            Ok(JsValue::Set(JsSet(Rc::new(RefCell::new(inner)))))
        }
        other => Err(EvalSignal::Fatal(format!(
            "unsupported constructor: {other}"
        ))),
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct JsDate(Option<DateTime<Utc>>);

impl JsDate {
    /// Date.UTC uses a zero-based month. Normalize month before day/time so
    /// day zero and overflow carry through leap years in the UTC calendar.
    pub(super) fn utc(args: &[JsValue]) -> Self {
        let [mut year, month, day, hour, minute, second, ms] = std::array::from_fn(|i| {
            args.get(i).map_or(
                match i {
                    0 => f64::NAN,
                    2 => 1.0,
                    _ => 0.0,
                },
                |v| v.to_number().trunc(),
            )
        });
        if (0.0..=99.0).contains(&year) {
            year += 1900.0;
        }
        Self::from_parts([year, month, day, hour, minute, second, ms])
    }

    fn from_parts(parts: [f64; 7]) -> Self {
        let [mut year, month, day, hour, minute, second, ms] = parts;
        year += month.div_euclid(12.0);
        if !year.is_finite() {
            return Self(None);
        }
        let Some(first) =
            NaiveDate::from_ymd_opt(year as i32, month.rem_euclid(12.0) as u32 + 1, 1)
        else {
            return Self(None);
        };
        let base = first
            .and_time(chrono::NaiveTime::MIN)
            .and_utc()
            .timestamp_millis();
        let millis = base as f64
            + ((((day - 1.0) * 24.0 + hour) * 60.0 + minute) * 60.0 + second) * 1000.0
            + ms;
        Self(if millis.is_finite() {
            DateTime::from_timestamp_millis(millis as i64)
        } else {
            None
        })
    }

    pub(super) fn parse(text: &str) -> Self {
        let text = text.trim();
        let timestamp = DateTime::parse_from_rfc3339(text)
            .map(|d| d.to_utc())
            .or_else(|_| {
                NaiveDate::parse_from_str(text, "%Y-%m-%d")
                    .map(|d| d.and_time(chrono::NaiveTime::MIN).and_utc())
            })
            .ok();
        Self(timestamp)
    }

    pub(super) fn millis(self) -> f64 {
        self.0.map_or(f64::NAN, |d| d.timestamp_millis() as f64)
    }

    pub(super) fn display(self) -> String {
        self.0.map_or_else(
            || "Invalid Date".into(),
            |d| d.to_rfc3339_opts(SecondsFormat::Millis, true),
        )
    }

    pub(super) fn method(&mut self, method: &str, args: &[JsValue]) -> EvalResult<JsValue> {
        // The deterministic guest's calendar zone is UTC. Setters use the
        // original full year, including years 0..99, unlike constructors.
        if let Some(field) = method.strip_prefix("setUTC") {
            let (index, count) = match field {
                "FullYear" => (0, 3),
                "Month" => (1, 2),
                "Date" => (2, 1),
                "Hours" => (3, 4),
                "Minutes" => (4, 3),
                "Seconds" => (5, 2),
                "Milliseconds" => (6, 1),
                _ => return Err(EvalSignal::Fatal(format!("Date.{method} is not supported"))),
            };
            let Some(date) = self
                .0
                .or_else(|| (index == 0).then_some(DateTime::<Utc>::UNIX_EPOCH))
            else {
                return Ok(JsValue::Number(f64::NAN));
            };
            let mut parts = [
                f64::from(date.year()),
                f64::from(date.month0()),
                f64::from(date.day()),
                f64::from(date.hour()),
                f64::from(date.minute()),
                f64::from(date.second()),
                f64::from(date.timestamp_subsec_millis()),
            ];
            parts[index] = f64::NAN;
            for (component, v) in parts[index..index + count].iter_mut().zip(args) {
                *component = v.to_number().trunc();
            }
            *self = Self::from_parts(parts);
            return Ok(JsValue::Number(self.millis()));
        }
        match method {
            "getTime" | "valueOf" => Ok(JsValue::Number(self.millis())),
            "toISOString" if self.0.is_none() => Err(EvalSignal::Throw(JsValue::String(
                "RangeError: Invalid time value".into(),
            ))),
            "toISOString" => Ok(JsValue::String(self.display())),
            "getUTCFullYear" | "getUTCMonth" | "getUTCDate" | "getUTCDay" | "getUTCHours"
            | "getUTCMinutes" | "getUTCSeconds" | "getUTCMilliseconds" => {
                Ok(JsValue::Number(self.0.map_or(f64::NAN, |d| match method {
                    "getUTCFullYear" => f64::from(d.year()),
                    "getUTCMonth" => f64::from(d.month0()),
                    "getUTCDate" => f64::from(d.day()),
                    "getUTCDay" => f64::from(d.weekday().num_days_from_sunday()),
                    "getUTCHours" => f64::from(d.hour()),
                    "getUTCMinutes" => f64::from(d.minute()),
                    "getUTCSeconds" => f64::from(d.second()),
                    _ => f64::from(d.timestamp_subsec_millis()),
                })))
            }
            _ => Err(EvalSignal::Fatal(format!("Date.{method} is not supported"))),
        }
    }
}

// SameValueZero for scalar keys. Do not invent object identity by hashing serialized JSON.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Null,
    Undefined,
    Bool(bool),
    Number(u64),
    BigInt(i128),
    String(String),
}

impl Key {
    fn from_js(value: JsValue) -> EvalResult<Self> {
        Ok(match value {
            JsValue::Null => Self::Null,
            JsValue::Undefined => Self::Undefined,
            JsValue::Bool(v) => Self::Bool(v),
            JsValue::Number(0.0) => Self::Number(0),
            JsValue::Number(n) if n.is_nan() => Self::Number(f64::NAN.to_bits()),
            JsValue::Number(n) => Self::Number(n.to_bits()),
            JsValue::BigInt(v) => Self::BigInt(v),
            JsValue::String(v) => Self::String(v),
            _ => {
                return Err(EvalSignal::Fatal(
                    "Set keys must be scalar values; project an ID first".into(),
                ))
            }
        })
    }

    fn to_js(&self) -> JsValue {
        match self {
            Self::Null => JsValue::Null,
            Self::Undefined => JsValue::Undefined,
            Self::Bool(v) => JsValue::Bool(*v),
            Self::Number(v) => JsValue::Number(f64::from_bits(*v)),
            Self::BigInt(v) => JsValue::BigInt(*v),
            Self::String(v) => JsValue::String(v.clone()),
        }
    }

    fn byte_size(&self) -> usize {
        let base = std::mem::size_of::<Self>();
        match self {
            Self::String(s) => base.saturating_add(s.len()),
            _ => base,
        }
    }
}

#[derive(Debug)]
struct JsSetInner {
    items: IndexSet<Key>,
    bytes: usize,
}

impl JsSetInner {
    fn insert_bounded(&mut self, key: Key, max_bytes: usize, op: &str) -> EvalResult<()> {
        if self.items.contains(&key) {
            return Ok(());
        }
        let Some(next_bytes) = self
            .bytes
            .checked_add(key.byte_size())
            .filter(|&n| n <= max_bytes)
        else {
            return Err(EvalSignal::Throw(JsValue::String(format!(
                "RangeError: {op} exceeds PTC sandbox size limit ({max_bytes} bytes)"
            ))));
        };
        self.bytes = next_bytes;
        self.items.insert(key);
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub(super) struct JsSet(Rc<RefCell<JsSetInner>>);

impl JsSet {
    pub(super) fn ptr_eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub(super) fn len(&self) -> usize {
        self.0.borrow().items.len()
    }

    pub(super) fn values(&self) -> Vec<JsValue> {
        self.0.borrow().items.iter().map(Key::to_js).collect()
    }

    pub(super) fn for_each_value(
        &self,
        mut f: impl FnMut(JsValue) -> EvalResult<()>,
    ) -> EvalResult<()> {
        let snapshot = self.values();
        for value in snapshot {
            f(value)?;
        }
        Ok(())
    }

    pub(super) fn accumulate_bytes(&self, limit: usize, total: &mut usize) -> bool {
        if *total > limit {
            return false;
        }
        let guard = self.0.borrow();
        match total.checked_add(guard.bytes) {
            Some(next) if next <= limit => {
                *total = next;
                true
            }
            _ => false,
        }
    }

    pub(super) fn method(
        self,
        method: &str,
        args: Vec<JsValue>,
        max_bytes: usize,
    ) -> EvalResult<JsValue> {
        let key = || Key::from_js(args.into_iter().next().unwrap_or(JsValue::Undefined));
        match method {
            "has" => Ok(JsValue::Bool(self.0.borrow().items.contains(&key()?))),
            "delete" => {
                let k = key()?;
                let mut guard = self.0.borrow_mut();
                let removed = guard.items.shift_remove(&k);
                if removed {
                    guard.bytes = guard.bytes.saturating_sub(k.byte_size());
                }
                Ok(JsValue::Bool(removed))
            }
            "add" => {
                let k = key()?;
                self.0
                    .borrow_mut()
                    .insert_bounded(k, max_bytes, "Set.add")?;
                Ok(JsValue::Set(self))
            }
            "clear" => {
                let mut guard = self.0.borrow_mut();
                guard.items.clear();
                guard.bytes = 0;
                Ok(JsValue::Undefined)
            }
            _ => Err(EvalSignal::Fatal(format!("Set.{method} is not supported"))),
        }
    }
}
