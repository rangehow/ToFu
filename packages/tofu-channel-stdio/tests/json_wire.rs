//! Frozen bytes for the JSON representation used by legacy stdio peers.

use tofu_channel_stdio::pyjson::{dumps, loads};

#[test]
fn keeps_the_wire_bytes_for_unicode_numbers_and_duplicate_members() {
    let cases = [
        (
            r#"{"a":1,"b":[1.0,2.50,-0,-0.0,1e5,1E-7,123456789012345678901234567890,1e400,-1e400]}"#,
            r#"{"a": 1, "b": [1.0, 2.5, 0, -0.0, 100000.0, 1e-07, 123456789012345678901234567890, Infinity, -Infinity]}"#,
        ),
        (
            r#"{"s":"\u00e9\u2028\ud83d\ude00 \" \\ \/ \b\f\n\r\t\u0001\u007f","z":{},"y":[]}"#,
            concat!("{\"s\": \"é\u{2028}😀", r#" \" \\ / \b\f\n\r\t\u0001"#, "\u{007f}\", \"z\": {}, \"y\": []}"),
        ),
        (r#""é✓ 😀""#, r#""é✓ 😀""#),
        (r#"{"dup":1,"other":2,"dup":3}"#, r#"{"dup": 3, "other": 2}"#),
        (
            "[0.1,0.2,0.30000000000000004,1e16,1e15,1e-4,1e-5,5e-324,1.7976931348623157e308]",
            "[0.1, 0.2, 0.30000000000000004, 1e+16, 1000000000000000.0, 0.0001, 1e-05, 5e-324, 1.7976931348623157e+308]",
        ),
        ("  true  ", "true"),
        ("null", "null"),
    ];
    for (input, expected) in cases {
        assert_eq!(
            dumps(&loads(input.as_bytes()).unwrap()),
            expected,
            "{input}"
        );
    }
}

#[test]
fn rejects_invalid_utf8_and_incomplete_json_lines() {
    for input in [
        b"not json".as_slice(),
        br#"{"a": }"#,
        b"\xff\"x\"",
        b"",
        b"[1,]",
    ] {
        assert!(loads(input).is_none(), "{input:?}");
    }
}
