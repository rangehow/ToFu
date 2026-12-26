use super::*;

#[test]
fn parses_codex_wham_usage_and_reset_offer() {
    let body = json!({
        "plan_type": "pro",
        "rate_limit": {
            "primary_window": {
                "used_percent": 18.5,
                "limit_window_seconds": 18000,
                "reset_at": 1_800_000_000
            },
            "secondary_window": {
                "used_percent": 42.0,
                "limit_window_seconds": 604800,
                "reset_after_seconds": 3600
            }
        },
        "rate_limit_reset_credits": {
            "available_count": 2
        }
    });
    let plan = op_parse_codex_usage(&json!({"payload": body, "now": 1_799_990_000.0})).unwrap();
    let windows = plan["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0]["name"], "rolling");
    assert_eq!(windows[0]["remaining_percent"], 81.5);
    assert_eq!(windows[0]["resets_at"], 1_800_000_000);
    assert_eq!(windows[1]["name"], "weekly");
    assert_eq!(windows[1]["remaining_percent"], 58.0);
    assert_eq!(windows[1]["resets_at"], 1_799_993_600);

    let status_quota = parse_codex_status_quota(&body, 1_799_990_000).unwrap();
    assert_eq!(status_quota["source"], "usage_api");
    assert_eq!(status_quota["plan_type"], "pro");
    assert_eq!(status_quota["primary"]["window_minutes"], 300);
    assert_eq!(status_quota["secondary"]["window_minutes"], 10_080);

    let offer = parse_codex_reset_offer(&body, 1_799_990_000);
    assert_eq!(offer["state"], "available");
    assert_eq!(offer["available_count"], 2);
}

#[test]
fn parses_claude_oauth_usage() {
    let body = json!({
        "five_hour": {"utilization": 33.0, "resets_at": "2026-12-14T07:00:00Z"},
        "seven_day": {"utilization": 13.5, "resets_at": "2026-12-20T00:59:59+00:00"}
    });
    let plan = op_parse_claude_usage(&json!({"payload": body, "now": 1_797_173_000.0})).unwrap();
    assert_eq!(plan["windows"][0]["name"], "rolling");
    assert_eq!(plan["windows"][0]["remaining_percent"], 67.0);
    assert_eq!(plan["windows"][1]["name"], "weekly");
    assert_eq!(plan["windows"][1]["remaining_percent"], 86.5);

    let status = parse_claude_status_quota(&body, 1_797_173_000).unwrap();
    assert_eq!(status["primary"]["window_minutes"], 300);
    assert_eq!(status["secondary"]["window_minutes"], 10_080);
}

#[test]
fn parses_kimi_and_glm_coding_usage() {
    let kimi = json!({
        "usage": {"limit": "100", "remaining": "75", "resetTime": "2026-12-21T00:00:00Z"},
        "limits": [{
            "window": {"duration": 300, "timeUnit": "TIME_UNIT_MINUTE"},
            "detail": {"limit": "100", "used": "12", "remaining": "88", "resetTime": "2026-12-14T10:00:00Z"}
        }]
    });
    let kp = op_parse_kimi_usage(&json!({"payload": kimi, "now": 1_797_173_000.0})).unwrap();
    assert_eq!(kp["windows"][0]["name"], "rolling");
    assert_eq!(kp["windows"][0]["used_percent"], 12.0);
    assert_eq!(kp["windows"][1]["name"], "weekly");
    assert_eq!(kp["windows"][1]["used_percent"], 25.0);

    let glm = json!({
        "success": true,
        "data": {
            "limits": [
                {"unit": 3, "percentage": 25.5, "nextResetTime": 1_797_200_000_000i64},
                {"unit": 6, "currentValue": 120.0, "usage": 500.0, "nextResetTime": 1_797_500_000_000i64}
            ]
        }
    });
    let gp = op_parse_glm_coding_usage(&json!({"payload": glm, "now": 1_797_173_000.0})).unwrap();
    assert_eq!(gp["windows"][0]["name"], "rolling");
    assert_eq!(gp["windows"][0]["remaining_percent"], 74.5);
    assert_eq!(gp["windows"][0]["resets_at"], 1_797_200_000);
    assert_eq!(gp["windows"][1]["name"], "weekly");
    assert_eq!(gp["windows"][1]["used_percent"], 24.0);
}

#[test]
fn command_code_usage_parses_windows_clamps_bounds_and_converts_ms_timestamps() {
    let res = op_parse_command_code_usage(&json!({
        "now": 1_700_000_000.0,
        "payload": {
            "credits": {
                "windowLimits": {
                    "fiveHour": {
                        "used": 125.0,
                        "cap": 100.0,
                        "resetAt": 1_700_010_000_000_i64
                    },
                    "weekly": {
                        "used": -5.0,
                        "cap": 500.0,
                        "resetAt": 1_700_500_000_i64
                    }
                }
            }
        }
    }))
    .unwrap();

    assert_eq!(res["source"], "provider_api");
    assert_eq!(res["captured_at"], 1_700_000_000);
    let windows = res["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 2);
    // Clamped used > cap to 100%, converted ms resetAt -> seconds.
    assert_eq!(windows[0]["name"], "rolling");
    assert_eq!(windows[0]["used_percent"], 100.0);
    assert_eq!(windows[0]["remaining_percent"], 0.0);
    assert_eq!(windows[0]["resets_at"], 1_700_010_000);
    // Clamped negative used to 0%, preserved seconds resetAt.
    assert_eq!(windows[1]["name"], "weekly");
    assert_eq!(windows[1]["used_percent"], 0.0);
    assert_eq!(windows[1]["remaining_percent"], 100.0);
    assert_eq!(windows[1]["resets_at"], 1_700_500_000);

    // Zero cap, boolean meters, or missing windowLimits return Null.
    assert_eq!(
        op_parse_command_code_usage(&json!({
            "now": 100.0,
            "payload": {
                "credits": {
                    "windowLimits": {
                        "fiveHour": {"used": 10, "cap": 0},
                        "weekly": {"used": true, "cap": 100}
                    }
                }
            }
        }))
        .unwrap(),
        Value::Null
    );
    assert_eq!(
        op_parse_command_code_usage(&json!({"payload": "corrupt"})).unwrap(),
        Value::Null
    );
}

#[test]
fn command_code_org_id_and_status_reason_cover_types_and_http_codes() {
    assert_eq!(
        op_command_code_org_id(&json!({"payload": {"org": {"id": "  org_abc  "}}})).unwrap(),
        json!("org_abc")
    );
    assert_eq!(
        op_command_code_org_id(&json!({"payload": {"org": {"id": 98765}}})).unwrap(),
        json!("98765")
    );
    assert_eq!(
        op_command_code_org_id(&json!({"payload": {"org": {"id": "   "}}})).unwrap(),
        json!("")
    );
    assert_eq!(
        op_command_code_org_id(&json!({"payload": null})).unwrap(),
        json!("")
    );

    assert_eq!(
        op_command_code_status_reason(&json!({"status": 401})).unwrap(),
        json!("unauthorized")
    );
    assert_eq!(
        op_command_code_status_reason(&json!({"status": 403})).unwrap(),
        json!("entitlement")
    );
    assert_eq!(
        op_command_code_status_reason(&json!({"status": 503})).unwrap(),
        json!("http_503")
    );
}

#[test]
fn opencode_go_usage_parses_windows_rfc3339_resets_and_caps_status_text() {
    let long_status = "x".repeat(60);
    let res = op_parse_opencode_go_usage(&json!({
        "now": 1_700_000_000.0,
        "payload": {
            "usage": {
                "rolling": {
                    "percent": 33.33333,
                    "resetsAt": "2026-12-01T00:00:00Z",
                    "status": format!("  {long_status}  ")
                },
                "weekly": {
                    "percent": 150.0,
                    "resetsAt": "not-a-timestamp",
                    "status": "   "
                },
                "monthly": {
                    "percent": true
                }
            }
        }
    }))
    .unwrap();

    let windows = res["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0]["name"], "rolling");
    assert_eq!(windows[0]["used_percent"], 33.333);
    assert_eq!(windows[0]["remaining_percent"], 66.667);
    assert_eq!(windows[0]["resets_at"], 1_796_083_200);
    assert_eq!(windows[0]["status"].as_str().unwrap().chars().count(), 32);

    assert_eq!(windows[1]["name"], "weekly");
    assert_eq!(windows[1]["used_percent"], 100.0);
    assert_eq!(windows[1]["remaining_percent"], 0.0);
    assert!(windows[1].get("resets_at").is_none());
    assert!(windows[1].get("status").is_none());

    assert_eq!(
        op_parse_opencode_go_usage(&json!({"payload": {"usage": {}}})).unwrap(),
        Value::Null
    );
}

#[test]
fn plan_usage_summary_and_unreadable_plan_handle_empty_single_and_multi_accounts() {
    // Empty accounts -> credential_unavailable.
    let empty = op_summarize_plan_usage(&json!({"accounts": {}, "now": 500})).unwrap();
    assert_eq!(empty["status"], "unavailable");
    assert_eq!(empty["reason"], "credential_unavailable");

    // Single failed account returns that account's error directly.
    let single_err = op_summarize_plan_usage(&json!({
        "accounts": {
            "oa_1": {"source": "provider_api", "status": "unavailable", "reason": "unauthorized"}
        },
        "now": 500
    }))
    .unwrap();
    assert_eq!(single_err["status"], "unavailable");
    assert_eq!(single_err["reason"], "unauthorized");

    // Single ok account flattens its windows to the top level while retaining `accounts`.
    let single_ok = op_summarize_plan_usage(&json!({
        "accounts": {
            "oa_1": {"status": "ok", "windows": [{"name": "rolling", "used_percent": 20.0}]}
        },
        "default_account_id": "oa_1",
        "now": 500
    }))
    .unwrap();
    assert_eq!(single_ok["status"], "ok");
    assert_eq!(single_ok["default_account_id"], "oa_1");
    assert_eq!(single_ok["windows"][0]["used_percent"], 20.0);

    // Multi-account keeps per-account details nested without flattening windows.
    let multi = op_summarize_plan_usage(&json!({
        "accounts": {
            "oa_1": {"status": "ok", "windows": []},
            "oa_2": {"status": "unavailable", "reason": "http_500"}
        },
        "now": 500
    }))
    .unwrap();
    assert_eq!(multi["status"], "ok");
    assert!(multi.get("windows").is_none());
    assert_eq!(multi["accounts"]["oa_2"]["reason"], "http_500");

    // Multi-account where ALL accounts are unavailable must report status="unavailable", not "ok".
    let multi_all_bad = op_summarize_plan_usage(&json!({
        "accounts": {
            "oa_1": {"status": "unavailable", "reason": "unauthorized"},
            "oa_2": {"status": "unavailable", "reason": "http_500"}
        },
        "default_account_id": "oa_1",
        "now": 500
    }))
    .unwrap();
    assert_eq!(multi_all_bad["status"], "unavailable");
    assert_eq!(multi_all_bad["reason"], "unauthorized");

    // Unreadable plan summaries cover null ids, empty ids, provider-specific reasons, and sorted keys.
    assert_eq!(
        op_unreadable_plan_summary(&json!({"provider_id": "codex"})).unwrap()["reason"],
        "credential_unavailable"
    );
    assert_eq!(
        op_unreadable_plan_summary(&json!({"provider_id": "codex", "account_ids": []})).unwrap()
            ["reason"],
        "not_connected"
    );
    let bailian = op_unreadable_plan_summary(&json!({
        "provider_id": "bailian_coding_plan",
        "account_ids": ["oa_b", "oa_a"],
        "default_account_id": "oa_a"
    }))
    .unwrap();
    assert_eq!(bailian["reason"], "account_credential_required");
    assert_eq!(bailian["default_account_id"], "oa_a");
    assert_eq!(
        bailian["accounts"]["oa_a"]["reason"],
        "account_credential_required"
    );
    let generic = op_unreadable_plan_summary(&json!({
        "provider_id": "other_plan",
        "account_ids": ["oa_1"]
    }))
    .unwrap();
    assert_eq!(generic["reason"], "usage_not_integrated");
}
