//! Pure data operations in the task VM. No wall clock, local timezone or external handles.
use super::{EvalResult, EvalSignal, JsValue};
use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use indexmap::IndexSet;
use std::{cell::RefCell, rc::Rc};

pub(super) fn construct(
    kind: &str,
    args: Vec<JsValue>,
    tick: &mut dyn FnMut() -> EvalResult<()>,
) -> EvalResult<JsValue> {
    match kind {
        "Date" => {
            let date = match args.as_slice() {
                [JsValue::String(s)] => JsDate::parse(s),
                [JsValue::Date(date)] => *date,
                [JsValue::Number(ms)] => JsDate(
                    ms.is_finite()
                        .then(|| DateTime::from_timestamp_millis(*ms as i64))
                        .flatten(),
                ),
                [JsValue::Null] => JsDate(DateTime::from_timestamp_millis(0)),
                [JsValue::Undefined] => JsDate(None),
                _ => {
                    return Err(EvalSignal::Fatal(
                        "new Date requires one explicit ISO timestamp or epoch milliseconds".into(),
                    ))
                }
            };
            Ok(JsValue::Date(date))
        }
        "Set" => {
            let mut items = IndexSet::new();
            match args.into_iter().next() {
                None | Some(JsValue::Null | JsValue::Undefined) => {}
                Some(JsValue::Array(values)) => {
                    for value in values {
                        tick()?;
                        items.insert(Key::from_js(value)?);
                    }
                }
                Some(JsValue::Set(set)) => {
                    for key in set.0.borrow().iter() {
                        tick()?;
                        items.insert(key.clone());
                    }
                }
                Some(JsValue::String(s)) => {
                    for ch in s.chars() {
                        tick()?;
                        items.insert(Key::String(ch.into()));
                    }
                }
                _ => {
                    return Err(EvalSignal::Fatal(
                        "Set requires an iterable of scalar keys".into(),
                    ))
                }
            }
            Ok(JsValue::Set(JsSet(Rc::new(RefCell::new(items)))))
        }
        _ => unreachable!(),
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct JsDate(Option<DateTime<Utc>>);

impl JsDate {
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

    pub(super) fn method(self, method: &str) -> EvalResult<JsValue> {
        match method {
            "getTime" | "valueOf" => Ok(JsValue::Number(self.millis())),
            "toISOString" if self.0.is_none() => Err(EvalSignal::Throw(JsValue::String(
                "RangeError: Invalid time value".into(),
            ))),
            "toISOString" => Ok(JsValue::String(self.display())),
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
}

#[derive(Debug, Clone)]
pub(super) struct JsSet(Rc<RefCell<IndexSet<Key>>>);

impl JsSet {
    pub(super) fn len(&self) -> usize {
        self.0.borrow().len()
    }

    pub(super) fn values(&self) -> Vec<JsValue> {
        self.0.borrow().iter().map(Key::to_js).collect()
    }

    pub(super) fn for_each_value(
        &self,
        mut f: impl FnMut(JsValue) -> EvalResult<()>,
    ) -> EvalResult<()> {
        for key in self.0.borrow().iter() {
            f(key.to_js())?;
        }
        Ok(())
    }

    pub(super) fn accumulate_bytes(&self, limit: usize, total: &mut usize) -> bool {
        if *total > limit {
            return false;
        }
        let guard = self.0.borrow();
        let key_size = std::mem::size_of::<Key>();
        if guard
            .len()
            .checked_mul(key_size)
            .is_none_or(|n| n > limit - *total)
        {
            return false;
        }
        for key in guard.iter() {
            let Some(next) = total.checked_add(key_size) else {
                return false;
            };
            let next = if let Key::String(s) = key {
                let Some(with_str) = next.checked_add(s.len()) else {
                    return false;
                };
                with_str
            } else {
                next
            };
            if next > limit {
                return false;
            }
            *total = next;
        }
        true
    }

    pub(super) fn method(self, method: &str, args: Vec<JsValue>) -> EvalResult<JsValue> {
        let key = || Key::from_js(args.into_iter().next().unwrap_or(JsValue::Undefined));
        match method {
            "has" => Ok(JsValue::Bool(self.0.borrow().contains(&key()?))),
            "delete" => Ok(JsValue::Bool(self.0.borrow_mut().shift_remove(&key()?))),
            "add" => {
                self.0.borrow_mut().insert(key()?);
                Ok(JsValue::Set(self))
            }
            "clear" => {
                self.0.borrow_mut().clear();
                Ok(JsValue::Undefined)
            }
            _ => Err(EvalSignal::Fatal(format!("Set.{method} is not supported"))),
        }
    }
}
