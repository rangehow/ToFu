use std::collections::HashMap;

use super::*;

#[test]
fn delete_guard_catches_shallow_and_unset_collapse_and_allows_safe_deep() {
    let env: HashMap<String, String> = HashMap::new();
    let v1 = catastrophic_delete_detail(
        "rm -rf /",
        Some("/tmp/ws/sub"),
        Some(env.clone()),
        "/home/test",
        2,
        None,
    );
    assert!(v1.is_some());
    assert_eq!(v1.as_ref().unwrap().1, "shallow");

    let v2 = catastrophic_delete_detail(
        "rm -rf \"$UNSET/\"",
        Some("/tmp/ws/sub"),
        Some(env.clone()),
        "/home/test",
        2,
        None,
    );
    assert!(v2.is_some());
    assert!(v2.as_ref().unwrap().2.contains("$UNSET"));

    let v3 = catastrophic_delete_detail(
        "D=/tmp/a/b; rm -rf \"$D\"",
        Some("/tmp/ws/sub"),
        Some(env.clone()),
        "/home/test",
        2,
        None,
    );
    assert!(v3.is_none());

    let v4 = catastrophic_delete_detail(
        "echo 'rm -rf /'",
        Some("/tmp/ws/sub"),
        Some(env),
        "/home/test",
        2,
        None,
    );
    assert!(v4.is_none());
}
