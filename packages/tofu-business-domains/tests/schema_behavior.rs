//! Exact numeric equality contracts for schema/fence comparisons.
//!
//! Fence and row-equality checks in automations/billing compare stored
//! JSON values that may carry large integers. Routing those comparisons
//! through f64 equates distinct integers (9007199254740993 becomes
//! 9007199254740992.0), which would let a drifted fence pass as unchanged.

use serde_json::{json, Value};
use tofu_business_domains::schema::{json_schema_equal, strict_json_equal};

#[test]
fn schema_equality_is_exact_at_large_magnitudes() {
    let big = json!(9_007_199_254_740_993i64);
    let near = json!(9_007_199_254_740_992.0f64);
    assert!(
        !json_schema_equal(&big, &near),
        "f64 rounding must not equate distinct values"
    );
    assert!(json_schema_equal(&big, &big.clone()));
    assert!(
        json_schema_equal(&json!(1), &json!(1.0)),
        "schema: 1 == 1.0 numerically"
    );
    assert!(json_schema_equal(&json!(-5), &json!(-5.0)));
    assert!(!json_schema_equal(&json!(1), &json!(1.5)));
    assert!(!json_schema_equal(
        &json!(9007199254740993u64),
        &json!(9007199254740992u64)
    ));
    // Nested structures compare elementwise with the same exactness.
    let a = json!({"amount": 9007199254740993i64, "tags": ["x", 2]});
    let b = json!({"amount": 9007199254740992.0f64, "tags": ["x", 2.0]});
    assert!(!json_schema_equal(&a, &b));
    let c = json!({"amount": 9007199254740993i64, "tags": ["x", 2.0]});
    assert!(json_schema_equal(&a, &c));
}

#[test]
fn strict_equality_distinguishes_int_float_and_bool() {
    assert!(strict_json_equal(&json!(1), &json!(1)));
    assert!(!strict_json_equal(&json!(1), &json!(1.0)));
    assert!(!strict_json_equal(&json!(1.0), &json!(1)));
    assert!(strict_json_equal(&json!(1.0), &json!(1.0)));
    assert!(!strict_json_equal(&json!(true), &json!(1)));
    assert!(!strict_json_equal(&json!(0), &json!(false)));
    // Integer width (i64/u64) is not a type distinction.
    assert!(strict_json_equal(&json!(5u64), &json!(5i64)));
    assert!(!strict_json_equal(
        &json!({"n": 9007199254740993i64}),
        &json!({"n": 9007199254740992.0f64})
    ));
    assert!(strict_json_equal(
        &json!([1, "a", null]),
        &json!([1, "a", null])
    ));
    assert!(!strict_json_equal(&json!([1, "a"]), &json!([1.0, "a"])));
}

#[test]
fn schema_equality_keeps_bool_distinct_from_number() {
    assert!(!json_schema_equal(&json!(true), &json!(1)));
    assert!(!json_schema_equal(&json!(false), &json!(0)));
    assert!(json_schema_equal(&Value::Null, &Value::Null));
    assert!(!json_schema_equal(&json!(0), &Value::Null));
}
