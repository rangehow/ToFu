//! Direct pure-Rust `tofu_turn_lifecycle` rlib embedding integration tests.

use tofu_turn_lifecycle::{progress, projection, review_loops, search_title, text};

#[test]
fn rlib_direct_pure_rust_apis() {
    assert_eq!(
        text::later_turn_preview("  first  line \nnext"),
        "first  line"
    );
    assert!(projection::is_frame_overflow_error(
        "database_protocol_error",
        "frame exceeds the size limit"
    ));
    assert_eq!(
        search_title::clean_title("  \"Hello World!\"  "),
        "Hello World!"
    );
    assert_eq!(
        review_loops::reviewer_verdict("Looks broken.\nREVIEW_VERDICT: FAIL"),
        Some("fail".to_owned())
    );
    assert!(progress::generic_action("wait"));
    assert!(!progress::generic_action("run integration tests"));
}
