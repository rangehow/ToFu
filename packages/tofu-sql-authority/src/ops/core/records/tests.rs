use super::hybrid_index_search;
use crate::error::Failure;
use crate::session::Session;
use serde_json::{json, Map, Value};
use tofu_contracts::storage_protocol::HYBRID_INDEX_MAX_QUERY_CHARS;

fn run_query(query: &str) -> crate::error::OpResult<Value> {
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    {
        let session = Session::new(&connection, "test", None, true);
        crate::schema::initialize_schema(&session).unwrap();
    }
    let session = Session::new(&connection, "test", None, false);
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), json!(1));
    payload.insert("query".to_owned(), Value::String(query.to_owned()));
    hybrid_index_search(&session, &payload)
}

#[test]
fn hybrid_index_search_validates_query_bound_after_trim() {
    let padded_4097 = format!(" {} ", "a".repeat(HYBRID_INDEX_MAX_QUERY_CHARS - 1));
    assert_eq!(padded_4097.chars().count(), HYBRID_INDEX_MAX_QUERY_CHARS + 1);
    let ok_padded = run_query(&padded_4097).unwrap();
    assert_eq!(ok_padded["count"], 0);

    let exact_padded = format!("  {}  ", "中".repeat(HYBRID_INDEX_MAX_QUERY_CHARS));
    let ok_exact = run_query(&exact_padded).unwrap();
    assert_eq!(ok_exact["count"], 0);

    let whitespace_only = " ".repeat(HYBRID_INDEX_MAX_QUERY_CHARS + 10);
    let ok_empty = run_query(&whitespace_only).unwrap();
    assert_eq!(ok_empty["mode"], "empty");
    assert_eq!(ok_empty["count"], 0);

    let too_long = format!(" {} ", "a".repeat(HYBRID_INDEX_MAX_QUERY_CHARS + 1));
    let err = run_query(&too_long).unwrap_err();
    assert!(matches!(err, Failure::Storage(ref s) if s.code == "database_protocol_error"));
}

#[test]
fn utf8_prefix_upper_bound_matches_byte_order() {
    assert_eq!(super::utf8_prefix_upper_bound("p_1/"), Some("p_10".to_owned()));
    assert_eq!(super::utf8_prefix_upper_bound("task:"), Some("task;".to_owned()));
    assert_eq!(super::utf8_prefix_upper_bound("你好:"), Some("你好;".to_owned()));
    assert_eq!(super::utf8_prefix_upper_bound("a\u{10FFFF}"), Some("b".to_owned()));
    assert_eq!(super::utf8_prefix_upper_bound("\u{10FFFF}"), None);
    assert_eq!(super::utf8_prefix_upper_bound(""), None);
}
