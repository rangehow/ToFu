//! Standalone pure-Rust engine for ToFu business domains:
//! `billing`, `automations`, `conv_ref`, and `myday`.
//!
//! Zero CPython / `libpython` linkage, `#![forbid(unsafe_code)]`, and zero
//! hardware-derived worker caps (Design Principle 3).

#![forbid(unsafe_code)]

pub mod automations;
pub mod billing;
pub mod conv_ref;
pub mod error;
pub mod myday;
pub mod schema;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_VERSION: u32 = 1;

#[cfg(test)]
mod tests {
    use serde_json::{json, Number, Value};

    use crate::myday;
    use crate::schema::{canonical_json_utf8, format_py_float};

    fn fmt_f(f: f64) -> String {
        let n = Number::from_f64(f).expect("finite f64");
        format_py_float(f, &n).expect("format")
    }

    #[test]
    fn canonical_json_matches_python_float_formatting() {
        assert_eq!(fmt_f(1e-9), "1e-09");
        assert_eq!(fmt_f(1e20), "1e+20");
        assert_eq!(fmt_f(-0.0), "-0.0");
        assert_eq!(fmt_f(0.0), "0.0");
        assert_eq!(fmt_f(42.5), "42.5");

        let text = canonical_json_utf8(&json!({"z": 1e-9, "a": "你好"})).expect("canonical");
        assert_eq!(text, "{\"a\":\"你好\",\"z\":1e-09}");
    }

    #[test]
    fn myday_domain_ops() {
        let mut state = myday::MyDayState::default();
        let info = myday::dispatch(&mut state, "myday_contract_info", &json!({})).expect("info");
        assert!(info.get("contract").and_then(Value::as_object).is_some());

        let norm = myday::dispatch(
            &mut state,
            "myday_normalized_text",
            &json!({"text": "  Ship   Rust  Cutover  "}),
        )
        .expect("normalized_text");
        assert_eq!(norm, json!("shiprustcutover"));

        let err = myday::dispatch(
            &mut state,
            "myday_validate",
            &json!({"name": "GoalCreateRequest", "value": {}}),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }
}
