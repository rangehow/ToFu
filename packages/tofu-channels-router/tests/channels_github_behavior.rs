//! Behavioral contracts for GitHub channel normalization, mention extraction,
//! rate-limit backoff calculation, URL normalization, credential isolation, and polling schedules.

use serde_json::{json, Value};
use tofu_channels_router::channels;
use tofu_channels_router::channels::github::{
    api_version, default_api_base_url, is_managed_credential, secondary_rate_limit_wait_ms,
    token_fingerprint,
};
use tofu_channels_router::RpcError;

fn call(op: &str, payload: &Value) -> Result<Value, RpcError> {
    channels::dispatch(op, payload)
}

#[test]
fn credentials_fingerprints_markers_and_external_ids_enforce_isolation_and_bounds() {
    assert_eq!(api_version(), "2022-11-28");
    assert_eq!(default_api_base_url(), "https://api.github.com");

    // Managed credential names are owner-isolated and validate exact 24-hex version suffixes.
    assert!(is_managed_credential(7, "channel.u7.github.token"));
    assert!(is_managed_credential(
        7,
        "channel.u7.github.token.0123456789abcdef01234567"
    ));
    assert!(!is_managed_credential(8, "channel.u7.github.token"));
    assert!(!is_managed_credential(
        7,
        "channel.u7.github.token.0123456789abcdef0123456" // 23 chars
    ));
    assert!(!is_managed_credential(
        7,
        "channel.u7.github.token.0123456789ABCDEF01234567" // uppercase hex rejected
    ));
    assert!(!is_managed_credential(7, "manual.secret"));

    let fp1 = token_fingerprint("ghp_alpha");
    let fp2 = token_fingerprint("ghp_beta");
    assert_eq!(fp1.len(), 64);
    assert_ne!(fp1, fp2);

    // External ID packs 10-digit unix seconds + kind + 20-digit object ID; rejects out-of-range inputs.
    let ext = call(
        "channels.github.external_id",
        &json!({"created_ms": 1_700_000_000_500i64, "kind": 2, "object_id": 42}),
    )
    .expect("valid external_id");
    assert_eq!(ext["external_id"], json!("1700000000200000000000000000042"));
    let bad_obj = call(
        "channels.github.external_id",
        &json!({"created_ms": 1_700_000_000_000i64, "kind": 2, "object_id": 0}),
    )
    .unwrap_err();
    assert_eq!(bad_obj.error_type, "ChannelError");
    assert_eq!(bad_obj.code(), Some("invalid_external_id"));

    let bad_time = call(
        "channels.github.external_id",
        &json!({"created_ms": -1000, "kind": 1, "object_id": 1}),
    )
    .unwrap_err();
    assert_eq!(bad_time.code(), Some("invalid_external_id"));

    // Outbox marker extraction picks the LAST valid 34-char `ob<32-hex>` marker and ignores invalid ones.
    let id1 = "ob00000000000000000000000000000001";
    let id2 = "obabcdef0123456789abcdef0123456789";
    let suf1 = call("channels.github.marker_suffix", &json!({"item_id": id1})).unwrap()["suffix"]
        .as_str()
        .unwrap()
        .to_owned();
    let suf2 = call("channels.github.marker_suffix", &json!({"item_id": id2})).unwrap()["suffix"]
        .as_str()
        .unwrap()
        .to_owned();
    let body = format!("Quoted {suf1}\nFake <!-- tofu-channel-outbox:obZZZZ -->\nFinal {suf2}");
    assert_eq!(
        call("channels.github.outbox_marker", &json!({"body": body})).unwrap()["marker"],
        json!(id2)
    );
    assert_eq!(
        call(
            "channels.github.outbox_marker",
            &json!({"body": "no marker here"})
        )
        .unwrap()["marker"],
        json!("")
    );
}

#[test]
fn mention_extraction_ignores_code_fences_inline_code_and_non_boundary_tokens() {
    let is_mentioned = |body: &str, login: &str| -> bool {
        call(
            "channels.github.mentions",
            &json!({"body": body, "login": login}),
        )
        .expect("mentions")["mentioned"]
            .as_bool()
            .unwrap()
    };

    // Real prose mentions (case-insensitive, punctuation boundary, blockquote prose).
    assert!(is_mentioned("Hey @Alice, please review!", "alice"));
    assert!(is_mentioned("> Quote referencing @alice-dev.", "alice-dev"));
    assert!(is_mentioned("Ping (@tofu-bot) now", "TOFU-BOT"));

    // Ignored inside fenced backtick blocks, fenced tilde blocks, unclosed fences, and inline code spans.
    assert!(!is_mentioned(
        "```rust\n// @alice\n```\nNo ping here",
        "alice"
    ));
    assert!(!is_mentioned("~~~\n@alice\n~~~\nDone", "alice"));
    assert!(!is_mentioned("```\nunclosed fence with @alice", "alice"));
    assert!(!is_mentioned("Use ``@alice`` or `@alice` in code", "alice"));

    // Real mention AFTER a closed code fence is still detected.
    assert!(is_mentioned("```\n@bob\n```\nNow ping @alice", "alice"));

    // Ignored inside emails, paths, team handles (@org/team), double @@, and prefix/suffix joins.
    assert!(!is_mentioned("Email bob@alice.com", "alice"));
    assert!(!is_mentioned("Path foo/@alice", "alice"));
    assert!(!is_mentioned("Team @alice/core", "alice"));
    assert!(!is_mentioned("Double @@alice", "alice"));
    assert!(!is_mentioned("Prefix foo@alice", "alice"));
    assert!(!is_mentioned("Suffix @alice_extra", "alice"));
    assert!(!is_mentioned("Hyphen suffix @alice-2", "alice"));
    assert!(!is_mentioned("", "alice"));
    assert!(!is_mentioned("@alice", ""));
}

#[test]
fn rate_limit_time_parsing_link_headers_and_url_normalization() {
    // ISO formatting & parsing (Z, offset, fractional seconds, naive, invalid).
    assert_eq!(
        call(
            "channels.github.iso_seconds",
            &json!({"ms": 1_700_000_000_999i64})
        )
        .unwrap()["iso"],
        json!("2023-11-14T22:13:20Z")
    );
    assert_eq!(
        call(
            "channels.github.parse_time_ms",
            &json!({"value": "2023-11-14T22:13:20Z"})
        )
        .unwrap()["ms"],
        json!(1_700_000_000_000i64)
    );
    assert_eq!(
        call(
            "channels.github.parse_time_ms",
            &json!({"value": "2023-11-14 22:13:20"})
        )
        .unwrap()["ms"],
        json!(1_700_000_000_000i64)
    );
    assert_eq!(
        call(
            "channels.github.parse_time_ms",
            &json!({"value": "not-a-date"})
        )
        .unwrap()["ms"],
        Value::Null
    );

    // RFC 2822 HTTP Date & Link header parsing.
    let date_ms = call(
        "channels.github.http_date_ms",
        &json!({"value": "Tue, 14 Nov 2023 22:13:20 GMT"}),
    )
    .unwrap()["ms"]
        .as_i64()
        .unwrap();
    assert_eq!(date_ms, 1_700_000_000_000i64);
    assert_eq!(
        call("channels.github.http_date_ms", &json!({"value": "invalid"})).unwrap()["ms"],
        Value::Null
    );

    let link = r#"<https://api.github.com/notifications?page=2>; rel="next", <https://api.github.com/notifications?page=5>; rel="last""#;
    assert_eq!(
        call(
            "channels.github.parse_link_rel",
            &json!({"header": link, "rel": "next"})
        )
        .unwrap()["url"],
        json!("https://api.github.com/notifications?page=2")
    );
    assert_eq!(
        call(
            "channels.github.parse_link_rel",
            &json!({"header": link, "rel": "prev"})
        )
        .unwrap()["url"],
        json!("")
    );

    // Rate-limit resume calculation across all precedence rules:
    // 1. Retry-After seconds takes precedence.
    assert_eq!(
        call(
            "channels.github.rate_limit_resume_ms",
            &json!({"status": 429, "retry_after": "30", "now": 100_000})
        )
        .unwrap()["resume_ms"],
        json!(130_000)
    );
    // 2. X-RateLimit-Remaining=0 + Reset adjusted by server Date skew.
    assert_eq!(
        call(
            "channels.github.rate_limit_resume_ms",
            &json!({
                "status": 403,
                "remaining": "0",
                "reset": "1700000060",
                "date_ms": 1_700_000_000_000i64,
                "now": 500_000,
            })
        )
        .unwrap()["resume_ms"],
        json!(560_000)
    );
    // 3. Secondary rate limit fallback on 403 with "rate limit" message or bare 429.
    let wait = secondary_rate_limit_wait_ms();
    assert_eq!(
        call(
            "channels.github.rate_limit_resume_ms",
            &json!({"status": 403, "message": "You have exceeded a secondary rate limit", "now": 200_000})
        )
        .unwrap()["resume_ms"],
        json!(200_000 + wait)
    );
    // 4. Non-rate-limit 403 or 200 returns null.
    assert_eq!(
        call(
            "channels.github.rate_limit_resume_ms",
            &json!({"status": 403, "message": "Resource not accessible by token", "now": 200_000})
        )
        .unwrap()["resume_ms"],
        Value::Null
    );
    assert_eq!(
        call(
            "channels.github.rate_limit_resume_ms",
            &json!({"status": 200, "now": 200_000})
        )
        .unwrap()["resume_ms"],
        Value::Null
    );

    // API base URL normalization & web base URL derivation.
    assert_eq!(
        call(
            "channels.github.normalize_api_base_url",
            &json!({"value": null})
        )
        .unwrap()["url"],
        json!("https://api.github.com")
    );
    assert_eq!(
        call(
            "channels.github.normalize_api_base_url",
            &json!({"value": " https://ghe.corp.test/api/v3/ "})
        )
        .unwrap()["url"],
        json!("https://ghe.corp.test/api/v3")
    );
    for bad_url in [
        "http://api.github.com",
        "https://user:pass@ghe.corp.test/api/v3",
        "https://ghe.corp.test/api/v3?foo=bar",
        "https://ghe.corp.test/api/v3#frag",
        "not-a-url",
    ] {
        let err = call(
            "channels.github.normalize_api_base_url",
            &json!({"value": bad_url}),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "ChannelError", "{bad_url}");
        assert_eq!(err.code(), Some("invalid_update"), "{bad_url}");
    }
    assert_eq!(
        call(
            "channels.github.web_base_url",
            &json!({"api_base": "https://api.github.com"})
        )
        .unwrap()["url"],
        json!("https://github.com")
    );
    assert_eq!(
        call(
            "channels.github.web_base_url",
            &json!({"api_base": "https://ghe.corp.test/api/v3"})
        )
        .unwrap()["url"],
        json!("https://ghe.corp.test")
    );
    assert_eq!(
        call(
            "channels.github.web_base_url",
            &json!({"api_base": "https://ghe.corp.test:8443/custom"})
        )
        .unwrap()["url"],
        json!("https://ghe.corp.test:8443")
    );
}

#[test]
fn notification_issue_comment_normalization_account_updates_and_polling_schedule() {
    // Notification -> canonical lowercase github:owner/repo#number thread key.
    let notif = call(
        "channels.github.notification_thread",
        &json!({
            "item": {
                "subject": {
                    "type": "PullRequest",
                    "title": "Fix race",
                    "url": "https://api.github.com/repos/Org/Repo/pulls/99"
                },
                "repository": {"full_name": "Org/Repo"}
            }
        }),
    )
    .expect("pr notification");
    assert_eq!(notif["result"]["is_pull"], json!(true));
    assert_eq!(
        notif["result"]["thread"]["external_id"],
        json!("org/repo#99")
    );
    assert_eq!(notif["result"]["title"], json!("Fix race"));

    // Unsupported subject type (Discussion) returns null.
    assert_eq!(
        call(
            "channels.github.notification_thread",
            &json!({"item": {"subject": {"type": "Discussion", "url": "/discussions/1"}, "repository": {"full_name": "a/b"}}})
        )
        .unwrap()["result"],
        Value::Null
    );

    // Issue and comment event normalization, quoted comment, and comment reference.
    let identity = json!({"uid": "1001", "mis": "alice"});
    let issue_ev = call(
        "channels.github.issue_event",
        &json!({
            "thread": "github:org/repo#99",
            "identity": identity,
            "issue": {
                "id": 777,
                "title": "Crash on boot",
                "body": "cc @Alice please check",
                "created_at": "2023-11-14T22:13:20Z",
                "user": {"id": 55, "login": "bob"},
                "html_url": "https://github.com/org/repo/issues/99"
            }
        }),
    )
    .expect("issue event")["event"]
        .clone();
    assert_eq!(issue_ev["mentioned_ids"], json!(["1001"]));
    assert_eq!(issue_ev["sender_id"], json!("55"));
    assert_eq!(
        issue_ev["text"],
        json!("Crash on boot\n\ncc @Alice please check")
    );

    let comment_obj = json!({
        "id": 888,
        "body": "LGTM!\n\n<!-- tofuOutbox:ob0123456789abcdef0123456789abcdef -->",
        "created_at": "2023-11-14T22:15:00Z",
        "user": {"id": 99, "login": "ci-bot", "type": "Bot"},
        "html_url": "https://github.com/org/repo/issues/99#issuecomment-888"
    });
    let comment_ev = call(
        "channels.github.comment_event",
        &json!({
            "thread": "github:org/repo#99",
            "kind": 2,
            "identity": identity,
            "title": "Crash on boot",
            "reply_to_external_id": "ext-parent",
            "reply_to_sender_id": "55",
            "comment": comment_obj,
        }),
    )
    .expect("comment event")["event"]
        .clone();
    assert_eq!(
        comment_ev["outbox_marker"],
        json!("ob0123456789abcdef0123456789abcdef")
    );
    assert_eq!(comment_ev["reply_to_external_id"], json!("ext-parent"));

    let quoted = call(
        "channels.github.quoted_comment",
        &json!({"comment": comment_obj}),
    )
    .expect("quoted comment")["quoted"]
        .clone();
    assert_eq!(quoted["sender_kind"], json!("bot"));
    assert_eq!(
        quoted["marker"],
        json!("ob0123456789abcdef0123456789abcdef")
    );

    let cref = call(
        "channels.github.comment_reference",
        &json!({"comment": comment_obj, "kind": 2}),
    )
    .expect("comment reference");
    assert_eq!(cref["author_id"], json!("99"));
    assert!(cref["external_id"]
        .as_str()
        .unwrap()
        .ends_with("00000000000000000888"));

    // Account update transitions (probed identity, frontier from serverNowMs, disable on null credential).
    let updated = call(
        "channels.github.apply_account_update",
        &json!({
            "current": {},
            "update": {"enabled": true, "apiBaseUrl": "https://ghe.corp.test/api/v3"},
            "api_base": "https://ghe.corp.test/api/v3",
            "has_credential": true,
            "credential": {"name": "channel.u7.github.token"},
            "probed": {"identity": {"uid": "1001", "mis": "alice"}, "pollIntervalS": 60, "serverNowMs": 1_700_000_000_000i64},
            "moment_ms": 1_700_000_005_000i64,
        }),
    )
    .expect("enable github account")["account"]
        .clone();
    assert_eq!(updated["enabled"], json!(true));
    assert_eq!(updated["frontierAtMs"], json!(1_700_000_000_000i64));
    assert_eq!(updated["poll"]["nextAtMs"], json!(1_700_000_065_000i64));
    assert_eq!(updated["status"]["state"], json!("starting"));

    let disabled = call(
        "channels.github.apply_account_update",
        &json!({
            "current": updated,
            "update": {},
            "has_credential": true,
            "credential": null,
            "moment_ms": 1_700_000_100_000i64,
        }),
    )
    .expect("clear cred disables account")["account"]
        .clone();
    assert_eq!(disabled["enabled"], json!(false));
    assert_eq!(disabled["status"]["state"], json!("disabled"));

    // Polling schedule (due_work), account_binding, thread_window, and send_error_code.
    assert_eq!(
        call(
            "channels.github.due_work",
            &json!({"now": 10_000, "next_poll_at": 15_000, "poll_requested": true, "outbox_pending": true, "blocked_until": 20_000})
        )
        .unwrap(),
        json!({"run_poll": false, "run_outbox": false, "wait_seconds": 10.0})
    );
    assert_eq!(
        call(
            "channels.github.due_work",
            &json!({"now": 20_000, "next_poll_at": 15_000, "poll_requested": false, "outbox_pending": true, "blocked_until": 20_000})
        )
        .unwrap(),
        json!({"run_poll": true, "run_outbox": true, "wait_seconds": 0.0})
    );
    assert_eq!(
        call(
            "channels.github.account_binding",
            &json!({"account": updated})
        )
        .unwrap()["binding"],
        json!([
            "1001",
            "channel.u7.github.token",
            "https://ghe.corp.test/api/v3"
        ])
    );
    assert_eq!(
        call(
            "channels.github.thread_window",
            &json!({"record": {"sinceMs": 10_000}, "frontier": 5_000, "skew": 1_000})
        )
        .unwrap(),
        json!({"floor": 9_000, "start": 9_000})
    );
    assert_eq!(
        call(
            "channels.github.thread_window",
            &json!({"record": {"sinceMs": 10_000}, "frontier": 12_000, "skew": 1_000})
        )
        .unwrap(),
        json!({"floor": 9_000, "start": 12_000})
    );
    for (status, expected_code) in [
        (400, "invalid_input"),
        (401, "unknown"),
        (403, "forbidden"),
        (404, "unsupported_target"),
        (410, "unsupported_target"),
        (422, "invalid_input"),
        (429, "unknown"),
        (502, "unknown"),
    ] {
        assert_eq!(
            call(
                "channels.github.send_error_code",
                &json!({"status": status})
            )
            .unwrap()["code"],
            json!(expected_code),
            "status {status}"
        );
    }
}

#[test]
fn repo_rules_validation_precedence_and_outbox_admission() {
    use tofu_channels_router::channels::github::{normalize_repo_name, normalize_repo_rules};
    use tofu_channels_router::channels::model::ThreadKey;
    use tofu_channels_router::channels::outbox::admission_decide;
    use tofu_channels_router::channels::policy::{effective_mode, effective_reply_policy_for};

    // Repo name normalization & validation.
    assert_eq!(
        normalize_repo_name(" NiuTrans/ToFu ").unwrap(),
        "niutrans/tofu"
    );
    for bad in [
        "",
        "just-owner",
        "a/b/c",
        "org/..",
        "org/.",
        "-bad/repo",
        "org/repo#1",
    ] {
        assert_eq!(
            normalize_repo_name(bad).unwrap_err().code(),
            Some("invalid_update"),
            "{bad}"
        );
    }

    // Repo rules normalize case, sort deterministically, and reject duplicates / bad fields.
    let rules = normalize_repo_rules(&json!([
        {"repo": "Rangehow/ToFu", "mode": "watch", "replyPolicy": "draft"},
        {"repo": "NiuTrans/ToFu", "mode": "watch", "replyPolicy": "notify"}
    ]))
    .expect("valid repo rules");
    assert_eq!(
        rules,
        vec![
            json!({"repo": "niutrans/tofu", "mode": "watch", "replyPolicy": "notify"}),
            json!({"repo": "rangehow/tofu", "mode": "watch", "replyPolicy": "draft"}),
        ]
    );
    assert_eq!(
        normalize_repo_rules(&json!([
            {"repo": "NiuTrans/ToFu", "mode": "watch", "replyPolicy": "draft"},
            {"repo": "niutrans/tofu", "mode": "mentions", "replyPolicy": "notify"}
        ]))
        .unwrap_err()
        .code(),
        Some("invalid_update")
    );
    assert_eq!(
        normalize_repo_rules(&json!([{"repo": "a/b", "mode": "command", "replyPolicy": "draft"}]))
            .unwrap_err()
            .code(),
        Some("invalid_update")
    );

    let account = json!({
        "repoRules": [
            {"repo": "niutrans/tofu", "mode": "watch", "replyPolicy": "draft"}
        ]
    });
    let tk_watched = ThreadKey::parse("github:niutrans/tofu#8").unwrap();
    let tk_other = ThreadKey::parse("github:other/repo#1").unwrap();

    // Inherited repo rule applies when thread has no explicit override.
    assert_eq!(effective_mode(&tk_watched, None, Some(&account)), "watch");
    assert_eq!(
        effective_reply_policy_for(&tk_watched, None, Some(&account)),
        "draft"
    );

    // Explicit per-thread override always takes precedence over repo rule.
    let overridden = json!({"mode": "ignore", "replyPolicy": "never"});
    assert_eq!(
        effective_mode(&tk_watched, Some(&overridden), Some(&account)),
        "ignore"
    );
    assert_eq!(
        effective_reply_policy_for(&tk_watched, Some(&overridden), Some(&account)),
        "never"
    );

    // Non-matching repo falls back to contract defaults (mentions / notify).
    assert_eq!(effective_mode(&tk_other, None, Some(&account)), "mentions");
    assert_eq!(
        effective_reply_policy_for(&tk_other, None, Some(&account)),
        "notify"
    );

    // Outbox admission respects repo-level replyPolicy ("draft") during third-party review
    // instead of refusing with reply_policy_notify.
    let review = vec!["github:niutrans/tofu#8/1700000000100000000000000000001".to_owned()];
    let (state, decided_by) = admission_decide(
        &tk_watched,
        None,
        Some(&account),
        "third_party",
        &review,
        None,
        false,
    )
    .expect("repo rule draft permits third-party review draft");
    assert_eq!(state, "draft");
    assert_eq!(decided_by, "");

    // Account without repo rule still refuses third-party reply with reply_policy_notify.
    let err = admission_decide(
        &tk_other,
        None,
        Some(&account),
        "third_party",
        &["github:other/repo#1/1700000000100000000000000000001".to_owned()],
        None,
        false,
    )
    .unwrap_err();
    assert_eq!(err.code(), Some("reply_policy_notify"));
}
