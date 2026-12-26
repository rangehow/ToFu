use super::*;
use std::collections::HashMap;

#[test]
fn report_date_validation_rejects_non_canonical_and_invalid_dates() {
    assert_eq!(parse_report_date("2026-12-01"), Some((2026, 12, 1)));
    assert_eq!(parse_report_date("2024-02-29"), Some((2024, 2, 29)));
    assert_eq!(parse_report_date("2026-02-29"), None);
    assert_eq!(parse_report_date("2026-2-01"), None);
    assert_eq!(parse_report_date("bad"), None);
    assert_eq!(shift_date_days(2026, 3, 1, -1), (2026, 2, 28));
    assert_eq!(shift_date_days(2024, 3, 1, -1), (2024, 2, 29));
}

#[test]
fn sk_redaction_preserves_short_tokens_and_fingerprints_keys() {
    assert_eq!(redact_sk_key_shapes_str("sk-learn"), "sk-learn");
    let redacted = redact_sk_key_shapes_str("token sk-1234567890abcdef1234 end");
    assert!(redacted.starts_with("token [redacted credential: sk-key sha256:"));
    assert!(redacted.ends_with("] end"));
}

struct CalendarMockStore {
    conversations: Vec<Value>,
    turn_usage: HashMap<String, Value>,
    records: BTreeMap<String, Vec<Value>>,
    fail_all: bool,
}

impl crate::routes::ApiStoragePort for CalendarMockStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, crate::routes::RouteStorageError> {
        if self.fail_all {
            return Err(crate::routes::RouteStorageError::new(
                "database_unavailable",
                "storage offline",
                true,
                None,
                None,
            ));
        }
        match operation {
            "record.get" => Ok(Value::Null),
            "conversation.activity_dates" => Ok(json!({ "counts": [] })),
            "conversation.list" => Ok(Value::Array(self.conversations.clone())),
            "conversation.turn_usage" => {
                let cid = payload
                    .get("conv_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                Ok(self
                    .turn_usage
                    .get(cid)
                    .cloned()
                    .unwrap_or_else(|| json!({ "turns": [] })))
            }
            "record.list" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let prefix = payload
                    .get("prefix")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let rows = self
                    .records
                    .get(ns)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|row| {
                        row.get("key")
                            .and_then(Value::as_str)
                            .is_some_and(|k| k.starts_with(prefix))
                    })
                    .collect();
                Ok(Value::Array(rows))
            }
            _ => Ok(Value::Null),
        }
    }

    fn command(
        &self,
        _operation: &str,
        _payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, crate::routes::RouteStorageError> {
        Ok(Value::Null)
    }
}

fn owner_principal(owner_id: i64) -> AuthContext {
    AuthContext {
        key_id: "key-cal".to_owned(),
        name: "Owner".to_owned(),
        scopes: std::collections::BTreeSet::from(["admin".to_owned()]),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner_id),
        account_user_id: "acct-cal".to_owned(),
        tenant_id: None,
    }
}

#[tokio::test]
async fn calendar_aggregates_turn_compaction_and_translation_costs_with_honest_unavailability() {
    use http_body_util::BodyExt;
    use std::sync::Arc;

    let tmp = tempfile::tempdir().unwrap();
    let today = local_now();
    let today_start_ms = local_midnight_ms(today.year, today.month, today.day);
    let today_mid_ms = today_start_ms + 3_600_000;
    let today_str = format!("{:04}-{:02}-{:02}", today.year, today.month, today.day);

    let pricing_data = pricing::load_pricing_data(
        &NativeRoutes::with_store(Arc::new(CalendarMockStore {
            conversations: Vec::new(),
            turn_usage: HashMap::new(),
            records: BTreeMap::new(),
            fail_all: false,
        }))
        .with_data_dir(tmp.path()),
    )
    .await;

    let turn_usage_map = Map::from_iter([
        ("prompt_tokens".to_owned(), json!(10_000)),
        ("completion_tokens".to_owned(), json!(2_000)),
        ("cache_read_tokens".to_owned(), json!(4_000)),
    ]);
    let comp_usage_map = Map::from_iter([
        ("prompt_tokens".to_owned(), json!(5_000)),
        ("completion_tokens".to_owned(), json!(1_000)),
    ]);
    let trans_usage_map = Map::from_iter([
        ("prompt_tokens".to_owned(), json!(3_000)),
        ("completion_tokens".to_owned(), json!(500)),
    ]);

    let expected_turn =
        pricing::compute_cost(&turn_usage_map, "qwen3.5-plus", None, &pricing_data).unwrap();
    let expected_comp =
        pricing::compute_cost(&comp_usage_map, "qwen3.5-plus", None, &pricing_data).unwrap();
    let expected_trans =
        pricing::compute_cost(&trans_usage_map, "qwen3.5-plus", None, &pricing_data).unwrap();
    let sum_components = |v: &Value| {
        v["inputCostCny"].as_f64().unwrap()
            + v["outputCostCny"].as_f64().unwrap()
            + v["cacheReadCostCny"].as_f64().unwrap()
            + v["cacheWriteCostCny"].as_f64().unwrap()
    };
    let expected_total_cny = sum_components(&expected_turn)
        + sum_components(&expected_comp)
        + sum_components(&expected_trans);
    assert!(expected_total_cny > 0.0);

    let mut turn_usage = HashMap::new();
    turn_usage.insert(
        "conv-today".to_owned(),
        json!({
            "metadata": { "id": "conv-today", "settings": { "model": "qwen3.5-plus" } },
            "turns": [{
                "timestamp": today_mid_ms,
                "model": "qwen3.5-plus",
                "usage": Value::Object(turn_usage_map.clone()),
            }]
        }),
    );
    let mut records = BTreeMap::new();
    records.insert(
        COMPACTION_USAGE_NAMESPACE.to_owned(),
        vec![
            json!({
                "key": format!("u7:conv-today:{today_mid_ms}"),
                "value": {
                    "ownerUserId": 7,
                    "conversationId": "conv-today",
                    "model": "qwen3.5-plus",
                    "promptTokens": 5_000,
                    "completionTokens": 1_000,
                    "recordedAtMs": today_mid_ms,
                }
            }),
            // Cross-owner record must be excluded.
            json!({
                "key": format!("u99:conv-other:{today_mid_ms}"),
                "value": {
                    "ownerUserId": 99,
                    "model": "qwen3.5-plus",
                    "promptTokens": 500_000,
                    "completionTokens": 500_000,
                    "recordedAtMs": today_mid_ms,
                }
            }),
        ],
    );
    records.insert(
        TRANSLATION_USAGE_NAMESPACE.to_owned(),
        vec![json!({
            "key": format!("u7:tr-1:{today_mid_ms}"),
            "value": {
                "ownerUserId": 7,
                "model": "qwen3.5-plus",
                "promptTokens": 3_000,
                "completionTokens": 500,
                "recordedAtMs": today_mid_ms,
            }
        })],
    );

    let routes = NativeRoutes::with_store(Arc::new(CalendarMockStore {
        conversations: vec![json!({
            "id": "conv-today",
            "updatedAt": today_mid_ms,
            "msgCount": 2,
            "settings": { "model": "qwen3.5-plus" },
        })],
        turn_usage,
        records,
        fail_all: false,
    }))
    .with_data_dir(tmp.path());

    let principal = owner_principal(7);
    let path = format!(
        "/api/v4/daily-report/calendar/{}/{}",
        today.year, today.month
    );
    let resp = handle_calendar(
        &routes,
        today.year,
        today.month as i32,
        &Method::GET,
        &path,
        &HeaderMap::new(),
        Some(&principal),
        "req-cal-1",
    )
    .await
    .unwrap();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let data = &body["data"];

    let today_key = today.day.to_string();
    let cost_days = data["cost_days"].as_object().unwrap();
    assert_eq!(
        cost_days.len(),
        1,
        "days with no usage evidence must not be fabricated as zero entries"
    );
    let day_cost = cost_days[&today_key]["cost"].as_f64().unwrap();
    assert!(
        (day_cost - round_cny(expected_total_cny, 4)).abs() < 1e-6,
        "expected {expected_total_cny} rounded, got {day_cost}"
    );

    let tc = &data["today_token_costs"];
    assert_eq!(tc["date"], today_str);
    assert_eq!(tc["partial"], false);
    // Uncached input = (10_000 - 4_000) + 5_000 + 3_000 = 14_000
    assert_eq!(tc["buckets"]["input"]["tokens"], 14_000);
    // Output = 2_000 + 1_000 + 500 = 3_500
    assert_eq!(tc["buckets"]["output"]["tokens"], 3_500);
    // Cache read = 4_000
    assert_eq!(tc["buckets"]["cache_read"]["tokens"], 4_000);
    assert_eq!(tc["buckets"]["cache_write"]["tokens"], 0);
    assert!((tc["total_cny"].as_f64().unwrap() - round_cny(expected_total_cny, 6)).abs() < 1e-6);
    assert!(
        !tc["models"].as_array().unwrap().is_empty(),
        "model estimates must be populated when observed tokens > 0"
    );

    // When all usage scans fail, `today_token_costs` must be omitted (not fabricated zeros).
    let failing_routes = NativeRoutes::with_store(Arc::new(CalendarMockStore {
        conversations: Vec::new(),
        turn_usage: HashMap::new(),
        records: BTreeMap::new(),
        fail_all: true,
    }))
    .with_data_dir(tmp.path());
    let fail_resp = handle_calendar(
        &failing_routes,
        today.year,
        today.month as i32,
        &Method::GET,
        &path,
        &HeaderMap::new(),
        Some(&principal),
        "req-cal-2",
    )
    .await
    .unwrap();
    let fail_bytes = fail_resp.into_body().collect().await.unwrap().to_bytes();
    let fail_body: Value = serde_json::from_slice(&fail_bytes).unwrap();
    assert!(fail_body["data"].get("today_token_costs").is_none());
    assert_eq!(fail_body["data"]["cost_days"], json!({}));
}

#[tokio::test]
async fn calendar_persists_v3_day_projection_with_billing_channel_split() {
    use std::sync::{Arc, Mutex};

    struct RecordingCalendarStore {
        conversations: Vec<Value>,
        turn_usage: HashMap<String, Value>,
        puts: Mutex<Vec<Map<String, Value>>>,
    }

    impl crate::routes::ApiStoragePort for RecordingCalendarStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            match operation {
                "record.get" => Ok(Value::Null),
                "record.list" => Ok(Value::Array(Vec::new())),
                "conversation.activity_dates" => Ok(json!({ "counts": [] })),
                "conversation.list" => Ok(Value::Array(self.conversations.clone())),
                "conversation.turn_usage" => {
                    let cid = payload
                        .get("conv_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    Ok(self
                        .turn_usage
                        .get(cid)
                        .cloned()
                        .unwrap_or_else(|| json!({ "turns": [] })))
                }
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            if operation == "record.put" {
                self.puts.lock().unwrap().push(payload.clone());
                return Ok(json!({ "version": 1 }));
            }
            Ok(Value::Null)
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let today = local_now();
    let day_start_ms = local_midnight_ms(today.year, today.month, today.day);
    let (ny, nm, nd) = shift_date_days(today.year, today.month, today.day, 1);
    let day_end_ms = local_midnight_ms(ny, nm, nd);
    let mid_ms = day_start_ms + 3_600_000;
    let today_str = format!("{:04}-{:02}-{:02}", today.year, today.month, today.day);

    let pricing_routes = NativeRoutes::with_store(Arc::new(RecordingCalendarStore {
        conversations: Vec::new(),
        turn_usage: HashMap::new(),
        puts: Mutex::new(Vec::new()),
    }))
    .with_data_dir(tmp.path());
    let pricing_data = pricing::load_pricing_data(&pricing_routes).await;
    let pricing_hash = pricing::pricing_config_hash(&pricing_data);

    let usage_map = Map::from_iter([
        ("prompt_tokens".to_owned(), json!(10_000)),
        ("completion_tokens".to_owned(), json!(2_000)),
    ]);
    let sub_round_cost =
        pricing::compute_cost_struct(&usage_map, "qwen3.5-plus", Some("kimi_code"), &pricing_data)
            .unwrap();
    let cash_round_cost =
        pricing::compute_cost_struct(&usage_map, "qwen3.5-plus", Some("openai"), &pricing_data)
            .unwrap();
    let sub_turn_cost = pricing::compute_cost_struct(
        &usage_map,
        "qwen3.5-plus",
        Some("ark_coding_plan"),
        &pricing_data,
    )
    .unwrap();
    let cash_turn_cost =
        pricing::compute_cost_struct(&usage_map, "qwen3.5-plus", Some("deepseek"), &pricing_data)
            .unwrap();

    let turns = vec![
        json!({
            "timestamp": mid_ms,
            "model": "qwen3.5-plus",
            "apiRounds": [
                {
                    "requestTimestampMs": mid_ms,
                    "model": "qwen3.5-plus",
                    "providerId": "kimi_code",
                    "usage": Value::Object(usage_map.clone()),
                },
                {
                    "requestTimestampMs": mid_ms + 1_000,
                    "model": "qwen3.5-plus",
                    "providerId": "openai",
                    "usage": Value::Object(usage_map.clone()),
                },
                {
                    "requestTimestampMs": mid_ms + 2_000,
                    "model": "qwen3.5-plus",
                    "providerId": "oauth_openai",
                    "cost": { "costCny": 1.25, "costUsd": 0.17, "inputTokens": 100 },
                },
                {
                    "requestTimestampMs": mid_ms + 3_000,
                    "model": "qwen3.5-plus",
                    "providerId": "openai",
                    "cost": { "costCny": 0.50, "costUsd": 0.07, "outputTokens": 50 },
                },
            ],
        }),
        json!({
            "timestamp": mid_ms + 4_000,
            "model": "qwen3.5-plus",
            "providerId": "ark_coding_plan",
            "usage": Value::Object(usage_map.clone()),
        }),
        json!({
            "timestamp": mid_ms + 5_000,
            "model": "qwen3.5-plus",
            "providerId": "deepseek",
            "usage": Value::Object(usage_map),
        }),
    ];

    let store = Arc::new(RecordingCalendarStore {
        conversations: vec![json!({
            "id": "conv-split",
            "rev": 4,
            "createdAt": day_start_ms,
            "updatedAt": mid_ms + 5_000,
            "msgCount": 6,
            "settings": { "model": "qwen3.5-plus" },
        })],
        turn_usage: HashMap::from([(
            "conv-split".to_owned(),
            json!({
                "metadata": { "id": "conv-split", "settings": { "model": "qwen3.5-plus" } },
                "turns": turns.clone(),
            }),
        )]),
        puts: Mutex::new(Vec::new()),
    });
    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(tmp.path());
    let principal = owner_principal(7);
    let path = format!(
        "/api/v4/daily-report/calendar/{}/{}",
        today.year, today.month
    );
    let resp = handle_calendar(
        &routes,
        today.year,
        today.month as i32,
        &Method::GET,
        &path,
        &HeaderMap::new(),
        Some(&principal),
        "req-cal-v3",
    )
    .await
    .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let expected_key = office_payroll::day_projection_key(7, &today_str);
    let puts = store.puts.lock().unwrap();
    let put = puts
        .iter()
        .find(|p| {
            p.get("namespace").and_then(Value::as_str)
                == Some(office_payroll::PAYROLL_DAY_PROJECTION_NAMESPACE)
                && p.get("key").and_then(Value::as_str) == Some(expected_key.as_str())
        })
        .expect("expected persisted day projection record.put for today");
    let val = &put["value"];
    assert_eq!(
        val["v"],
        json!(office_payroll::PROJECTION_SCHEMA_VERSION),
        "projection schema version must match PROJECTION_SCHEMA_VERSION"
    );
    let doc: office_payroll::PersistedDayProjection = serde_json::from_value(val.clone()).unwrap();
    assert!(
        doc.matches_scope(7, &today_str, day_start_ms, day_end_ms, &pricing_hash),
        "persisted doc must match office_payroll scope"
    );
    let totals = doc
        .entries
        .get("conv-split")
        .and_then(|e| e.t.as_ref())
        .expect("conv-split totals");
    let expected_sub_cny = sub_round_cost.cost_cny + 1.25 + sub_turn_cost.cost_cny;
    let expected_cash_cny = cash_round_cost.cost_cny + 0.50 + cash_turn_cost.cost_cny;
    assert_eq!(totals.subscription_rounds, 3);
    assert_eq!(totals.api_cash_rounds, 3);
    assert!((totals.subscription_cost_cny - expected_sub_cny).abs() < 1e-9);
    assert!((totals.api_cash_cost_cny - expected_cash_cny).abs() < 1e-9);

    let usd_to_cny = pricing_data
        .get("usdToCny")
        .and_then(Value::as_f64)
        .filter(|&v| v > 0.0 && v.is_finite())
        .unwrap_or(pricing::DEFAULT_USD_CNY_RATE);
    let plan_ids = tofu_model_routing::subscriptions::known_plan_subscription_ids();
    let expected_totals = office_payroll::compile_turns_day_cost(
        &turns,
        "qwen3.5-plus",
        &pricing_data,
        usd_to_cny,
        &plan_ids,
    );
    let expected_doc = office_payroll::PersistedDayProjection::new(
        7,
        today_str,
        day_start_ms,
        day_end_ms,
        pricing_hash,
        BTreeMap::from([(
            "conv-split".to_owned(),
            office_payroll::PersistedConvEntry {
                r: 4,
                u: mid_ms + 5_000,
                t: Some(expected_totals),
            },
        )]),
    );
    assert_eq!(
        serde_json::to_vec(val).unwrap(),
        serde_json::to_vec(&serde_json::to_value(&expected_doc).unwrap()).unwrap(),
        "daily_report persisted projection must match office_payroll v3 byte-for-byte"
    );
}

#[tokio::test]
async fn mutation_error_responses_omit_debug_formatting() {
    use http_body_util::BodyExt;
    use std::sync::Arc;

    let tmp = tempfile::tempdir().unwrap();
    let routes = NativeRoutes::with_store(Arc::new(CalendarMockStore {
        conversations: Vec::new(),
        turn_usage: HashMap::new(),
        records: BTreeMap::new(),
        fail_all: false,
    }))
    .with_data_dir(tmp.path());
    let date_str = "2026-12-10";
    let fpath = report_file_path(&routes, 7, date_str);
    std::fs::create_dir_all(&fpath).unwrap();

    let principal = owner_principal(7);
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    let tmp_str = tmp.path().to_string_lossy().into_owned();

    let responses = [
        handle_task_status(
            &routes,
            &Method::PATCH,
            "/api/v4/daily-report/task-status",
            &headers,
            br#"{"date":"2026-12-10","task_id":"t1","status":"done"}"#,
            Some(&principal),
            "r-status",
        )
        .await,
        handle_todo_toggle(
            &routes,
            &Method::PATCH,
            "/api/v4/daily-report/todo-toggle",
            &headers,
            br#"{"date":"2026-12-10","todo_id":"t1","done":true}"#,
            Some(&principal),
            "r-toggle",
        )
        .await,
        handle_delete_inherited_todo(
            &routes,
            &Method::DELETE,
            "/api/v4/daily-report/inherited-todo",
            &headers,
            br#"{"origin_date":"2026-12-10","todo_id":"t1"}"#,
            Some(&principal),
            "r-del-inh",
        )
        .await,
        handle_add_task(
            &routes,
            &Method::POST,
            "/api/v4/daily-report/task",
            &headers,
            br#"{"date":"2026-12-10","task":"follow up"}"#,
            Some(&principal),
            "r-add",
        )
        .await,
        handle_delete_task(
            &routes,
            &Method::DELETE,
            "/api/v4/daily-report/task",
            &headers,
            br#"{"date":"2026-12-10","task_id":"t1"}"#,
            Some(&principal),
            "r-del",
        )
        .await,
    ];
    for resp in responses {
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains("Io("), "leaked Debug Io: {text}");
        assert!(!text.contains("Corrupt("), "leaked Debug Corrupt: {text}");
        assert!(!text.contains("Mutator("), "leaked Debug Mutator: {text}");
        assert!(!text.contains("os error"), "leaked os error: {text}");
        assert!(!text.contains(&tmp_str), "leaked path: {text}");
    }
}

#[test]
fn daily_report_job_put_command_id_is_content_addressed_and_bounded() {
    let mut p1 = Map::new();
    p1.insert("namespace".into(), json!(DAILY_REPORT_JOB_NAMESPACE));
    p1.insert("key".into(), json!("7:2026-12-17"));
    p1.insert("user_id".into(), json!(7));
    p1.insert(
        "value".into(),
        json!({"status": "generating", "progress": {"stage": "starting", "pct": 0}}),
    );

    let mut p2 = Map::new();
    p2.insert(
        "value".into(),
        json!({"progress": {"pct": 0, "stage": "starting"}, "status": "generating"}),
    );
    p2.insert("user_id".into(), json!(7));
    p2.insert("key".into(), json!("7:2026-12-17"));
    p2.insert("namespace".into(), json!(DAILY_REPORT_JOB_NAMESPACE));

    let ts = 1_765_967_755_118i64;
    let (ret1, id1) = daily_report_job_put_command_id(7, "2026-12-17", ts, p1.clone());
    let (_, id2) = daily_report_job_put_command_id(7, "2026-12-17", ts, p2);
    assert_eq!(ret1, p1);
    assert_eq!(id1, id2, "key insertion order must not change cmd_id");
    let suffix = id1
        .strip_prefix("daily-report-job:7:2026-12-17:1765967755118:")
        .expect("short cmd_id preserves prefix and appends digest");
    assert!(
        suffix.len() == 16
            && suffix
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    );

    let mut p_changed = p1.clone();
    p_changed.insert("value".into(), json!({"status": "done"}));
    let (_, id_changed) = daily_report_job_put_command_id(7, "2026-12-17", ts, p_changed);
    assert_ne!(id1, id_changed, "same-ms changed payload must differ");

    let mut p_meta = p1.clone();
    p_meta.insert("tenant_id".into(), json!(2));
    let (_, id_meta) = daily_report_job_put_command_id(7, "2026-12-17", ts, p_meta);
    assert_ne!(id1, id_meta, "differing metadata must differ");

    let (_, id_other_ts) = daily_report_job_put_command_id(7, "2026-12-17", ts + 1, p1.clone());
    assert_ne!(id1, id_other_ts, "differing timestamp must differ");

    let long_date = "d".repeat(250);
    let (_, long_id1) = daily_report_job_put_command_id(7, &long_date, ts, p1.clone());
    let (_, long_id2) = daily_report_job_put_command_id(7, &long_date, ts, p1.clone());
    let mut p_long_diff = p1.clone();
    p_long_diff.insert("expected_version".into(), json!(1));
    let (_, long_id_diff) = daily_report_job_put_command_id(7, &long_date, ts, p_long_diff);
    assert_eq!(long_id1, long_id2);
    assert_ne!(long_id1, long_id_diff);
    assert!(long_id1.len() <= 200);
    assert!(!long_id1.as_bytes().contains(&0));

    let (_, nul_id) = daily_report_job_put_command_id(7, "2026\0bad", ts, p1);
    assert!(nul_id.len() <= 200);
    assert!(!nul_id.as_bytes().contains(&0));
}

#[test]
fn bounded_nofollow_load_normalized_report_rejects_oversize_symlink_fifo_and_scopes_owner() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = tmp.path().join("config");
    let date = "2026-12-17";

    // Missing file returns None.
    assert!(load_normalized_report_in(&cfg, 7, date).is_none());

    // Normal file loads only for its owning owner_id.
    let ok_path = report_file_path_in(&cfg, 7, date);
    std::fs::create_dir_all(ok_path.parent().unwrap()).unwrap();
    std::fs::write(&ok_path, r#"{"summary":"owner 7"}"#).unwrap();
    assert_eq!(
        load_normalized_report_in(&cfg, 7, date)
            .unwrap()
            .get("summary")
            .and_then(Value::as_str),
        Some("owner 7")
    );
    assert!(load_normalized_report_in(&cfg, 8, date).is_none());

    // Oversized (> MAX_NATIVE_JSON_BODY_BYTES) returns None.
    let big_cfg = tmp.path().join("big");
    let big_path = report_file_path_in(&big_cfg, 7, date);
    std::fs::create_dir_all(big_path.parent().unwrap()).unwrap();
    let prefix = r#"{"summary":"big","pad":""#;
    let suffix = r#""}"#;
    let pad = "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len());
    std::fs::write(&big_path, format!("{prefix}{pad}{suffix}")).unwrap();
    assert!(load_normalized_report_in(&big_cfg, 7, date).is_none());

    #[cfg(unix)]
    {
        let link_cfg = tmp.path().join("link");
        let link_path = report_file_path_in(&link_cfg, 7, date);
        std::fs::create_dir_all(link_path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&ok_path, &link_path).unwrap();
        assert!(load_normalized_report_in(&link_cfg, 7, date).is_none());

        let fifo_cfg = tmp.path().join("fifo");
        let fifo_path = report_file_path_in(&fifo_cfg, 7, date);
        std::fs::create_dir_all(fifo_path.parent().unwrap()).unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");
        let fifo_cfg_bg = fifo_cfg.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(load_normalized_report_in(&fifo_cfg_bg, 7, date).is_none());
        });
        match rx.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(is_none) => {
                let _ = handle.join();
                assert!(is_none, "FIFO daily report must be rejected");
            }
            Err(_) => {
                let _ = rustix::fs::open(
                    &fifo_path,
                    rustix::fs::OFlags::WRONLY
                        | rustix::fs::OFlags::NONBLOCK
                        | rustix::fs::OFlags::CLOEXEC,
                    rustix::fs::Mode::empty(),
                );
                let _ = handle.join();
                panic!("load_normalized_report_in blocked on FIFO");
            }
        }
    }
}
