use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[test]
fn blended_price_uses_aa_7_2_1_cache_hit_weights() {
    let priced = json!({"input": 8.0, "output": 40.0, "cache_read": 0.4})
        .as_object()
        .unwrap()
        .clone();
    assert!((blended_price(&priced).unwrap() - 5.88).abs() < 1e-9);
    let uncached = json!({"input": 2.0, "output": 10.0})
        .as_object()
        .unwrap()
        .clone();
    assert!((blended_price(&uncached).unwrap() - 2.8).abs() < 1e-9);
}

#[test]
fn aa_parse_page_and_project_scores_speeds_and_creator_aliases() {
    let page1 = json!({
        "intelligence_index_version": 5,
        "pagination": { "page": 1, "has_more": true },
        "data": [
            {
                "name": "Grok 4.1 Fast (Reasoning)",
                "slug": "grok-4-1-fast-reasoning",
                "model_creator": { "name": "SpaceX AI" },
                "evaluations": {
                    "artificial_analysis_intelligence_index": 71.5,
                    "artificial_analysis_coding_index": 64.0,
                    "artificial_analysis_agentic_index": 58.2,
                    "artificial_analysis_math_index": 82.0
                },
                "performance_v3": {
                    "mean_output_tokens_per_second": 180.0,
                    "mean_time_to_first_token_seconds": 0.42,
                    "mean_time_to_first_answer_token_seconds": 1.15
                }
            },
            {
                "name": "Ling-1T",
                "slug": "ling-1t",
                "model_creator": { "name": "InclusionAI" },
                "evaluations": {
                    "artificial_analysis_intelligence_index": 66.0,
                    "artificial_analysis_coding_index": null,
                    "artificial_analysis_agentic_index": null,
                    "artificial_analysis_math_index": null
                },
                "performance_v3": {
                    "mean_output_tokens_per_second": 60.0,
                    "mean_time_to_first_token_seconds": 0.90,
                    "mean_time_to_first_answer_token_seconds": 1.80
                }
            }
        ]
    });

    let (rows, ver, next) = parse_aa_page(&page1, 1).expect("parse page 1");
    assert_eq!(ver, json!(5));
    assert_eq!(next, Some(2));
    assert_eq!(rows.len(), 2);

    let catalog_models = vec![
        json!({
            "creator_id": "xai",
            "model_id": "grok-4.1-fast-reasoning",
            "display_name": "Grok 4.1 Fast (Reasoning)"
        }),
        json!({
            "creator_id": "bailing",
            "model_id": "Ling-1T",
            "display_name": "Ling-1T"
        }),
        json!({
            "creator_id": "meta",
            "model_id": "Ling-1T",
            "display_name": "Ling-1T"
        }),
    ];

    let block = project_aa_block(
        &catalog_models,
        "ok",
        Some(1_797_000_000.0),
        ver,
        &rows,
        "settings",
        "aa_v***test",
    );
    assert_eq!(block["status"], json!("ok"));
    assert_eq!(block["index_version"], json!(5));
    assert_eq!(
        block["scores"]["xai::grok-4.1-fast-reasoning"]["intelligence"],
        json!(71.5)
    );
    assert_eq!(
        block["scores"]["bailing::Ling-1T"]["intelligence"],
        json!(66.0)
    );
    assert!(block["scores"].get("meta::Ling-1T").is_none());
    assert_eq!(
        block["speeds"]["xai::grok-4.1-fast-reasoning"]["fast"],
        json!(true)
    );
    assert_eq!(block["speeds"]["bailing::Ling-1T"]["fast"], json!(false));
    assert_eq!(
        block["speed_reference"],
        json!({
            "median_output_tokens_per_second": 120.0,
            "measured_models": 2,
        })
    );
}

#[test]
fn aa_projects_reasoning_depth_variants_official_pricing_and_cost_per_task() {
    let page = json!({
        "intelligence_index_version": 5.1,
        "pagination": { "page": 1, "has_more": false },
        "data": [
            {
                "name": "GPT-6.3 Astra (Low)",
                "slug": "gpt-6-3-astra-low",
                "model_creator": { "name": "OpenAI" },
                "evaluations": { "artificial_analysis_intelligence_index": 43.0 },
                "artificial_analysis_intelligence_index_cost": {
                    "total_cost": 1200.0,
                    "cost_per_task": { "total_cost": 1.43 }
                },
                "pricing": {
                    "price_1m_input_tokens": 8.0,
                    "price_1m_output_tokens": 40.0,
                    "price_1m_cache_hit_tokens": 0.4,
                    "price_1m_cache_write_tokens": null
                }
            },
            {
                "name": "GPT-6.3 Astra (High)",
                "slug": "gpt-6-3-astra-high",
                "model_creator": { "name": "OpenAI" },
                "evaluations": { "artificial_analysis_intelligence_index": 61.0 },
                "pricing": {
                    "price_1m_input_tokens": 8.0,
                    "price_1m_output_tokens": 40.0,
                    "price_1m_cache_hit_tokens": 0.4
                }
            },
            {
                "name": "GPT-6.3 Astra (Max)",
                "slug": "gpt-6-3-astra",
                "model_creator": { "name": "OpenAI" },
                "evaluations": {
                    "artificial_analysis_intelligence_index": 64.0,
                    "artificial_analysis_coding_index": 60.0,
                    "artificial_analysis_agentic_index": 55.0,
                    "artificial_analysis_math_index": 80.0
                },
                "artificial_analysis_intelligence_index_cost": {
                    "total_cost": 3500.0,
                    "cost_per_task": { "total_cost": 8.06 }
                },
                "pricing": {
                    "price_1m_input_tokens": 8.0,
                    "price_1m_output_tokens": 40.0,
                    "price_1m_cache_hit_tokens": 0.4,
                    "price_1m_cache_write_tokens": 10.0
                }
            },
            {
                "name": "GPT-6 Astra (Max)",
                "slug": "gpt-6-astra",
                "model_creator": { "name": "OpenAI" },
                "evaluations": { "artificial_analysis_intelligence_index": 57.0 }
            },
            {
                "name": "Kimi K3 (Max)",
                "slug": "kimi-k3",
                "model_creator": { "name": "Moonshot" },
                "evaluations": { "artificial_analysis_intelligence_index": null }
            },
            {
                "name": "Kimi K3 (Low)",
                "slug": "kimi-k3-low",
                "model_creator": { "name": "Moonshot" },
                "evaluations": { "artificial_analysis_intelligence_index": 17.0 }
            }
        ]
    });
    let (rows, ver, next) = parse_aa_page(&page, 1).expect("parse page");
    assert_eq!(ver, json!(5.1));
    assert_eq!(next, None);
    let catalog = vec![
        json!({
            "creator_id": "openai",
            "model_id": "gpt-6.3-astra",
            "display_name": "GPT-6.3 Astra"
        }),
        json!({
            "creator_id": "moonshot",
            "model_id": "kimi-k3",
            "display_name": "Kimi K3"
        }),
    ];
    let block = project_aa_block(
        &catalog,
        "ok",
        Some(1_797_000_000.0),
        ver,
        &rows,
        "settings",
        "aa_v***test",
    );
    let score = &block["scores"]["openai::gpt-6.3-astra"];
    assert_eq!(score["intelligence"], json!(64.0));
    assert_eq!(score["effort"], json!("max"));
    assert_eq!(
        score["pricing"],
        json!({"input": 8.0, "output": 40.0, "cache_read": 0.4, "cache_write": 10.0})
    );
    assert_eq!(score["cost_per_task"], json!(8.06));
    assert_eq!(score["total_cost"], json!(3500.0));
    let variants = score["variants"].as_array().expect("variants");
    let summary: Vec<(&str, &str, f64)> = variants
        .iter()
        .map(|variant| {
            (
                variant["effort"].as_str().unwrap(),
                variant["aa_slug"].as_str().unwrap(),
                variant["intelligence"].as_f64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            ("low", "gpt-6-3-astra-low", 43.0),
            ("high", "gpt-6-3-astra-high", 61.0),
            ("max", "gpt-6-3-astra", 64.0),
        ]
    );
    assert_eq!(variants[0]["cost_per_task"], json!(1.43));
    assert_eq!(variants[0]["total_cost"], json!(1200.0));
    let variant_only = &block["scores"]["moonshot::kimi-k3"];
    assert!(variant_only["intelligence"].is_null());
    let fallback_variants = variant_only["variants"]
        .as_array()
        .expect("variant-only ladder");
    assert_eq!(fallback_variants.len(), 1);
    assert_eq!(fallback_variants[0]["effort"], json!("low"));
    assert_eq!(fallback_variants[0]["intelligence"], json!(17.0));
}

#[test]
fn aa_disk_cache_roundtrip_strips_internal_keys_and_rehydrates() {
    let dir = tempfile::tempdir().expect("tempdir");
    let page = json!({
        "intelligence_index_version": 5,
        "pagination": { "page": 1, "has_more": false },
        "data": [{
            "name": "GPT-5.2",
            "slug": "gpt-5-2",
            "model_creator": { "name": "OpenAI" },
            "evaluations": {
                "artificial_analysis_intelligence_index": 78.4
            },
            "performance_v3": {
                "mean_output_tokens_per_second": 110.5
            }
        }]
    });
    let (rows, ver, next) = parse_aa_page(&page, 1).expect("parse");
    assert_eq!(next, None);
    write_aa_disk_cache(dir.path(), 1_797_000_123.0, &ver, &rows);

    let raw_text =
        std::fs::read_to_string(dir.path().join("aa_index").join("models.json")).expect("read");
    assert!(!raw_text.contains("\"_keys\""));
    assert!(!raw_text.contains("\"_creator_keys\""));

    let (fetched_at, cached_ver, cached_rows) =
        read_aa_disk_cache(dir.path()).expect("read disk cache");
    assert_eq!(fetched_at, 1_797_000_123.0);
    assert_eq!(cached_ver, json!(5));
    let catalog = vec![json!({
        "creator_id": "openai",
        "model_id": "gpt-5.2",
        "display_name": "GPT-5.2"
    })];
    let block = project_aa_block(
        &catalog,
        "stale",
        Some(fetched_at),
        cached_ver,
        &cached_rows,
        "settings",
        "aa_v***test",
    );
    assert_eq!(
        block["scores"]["openai::gpt-5.2"]["intelligence"],
        json!(78.4)
    );
    assert_eq!(
        block["speeds"]["openai::gpt-5.2"]["output_tokens_per_second"],
        json!(110.5)
    );
}

#[tokio::test]
async fn aa_paginated_http_fetch_collects_all_pages() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 2048];
            let n = sock.read(&mut buf).await.expect("read");
            let req = String::from_utf8_lossy(&buf[..n]);
            let body = if req.contains("page=2") {
                json!({
                    "intelligence_index_version": 5,
                    "pagination": { "page": 2, "has_more": false },
                    "data": [{
                        "name": "Model B",
                        "slug": "model-b",
                        "model_creator": { "name": "OpenAI" },
                        "evaluations": { "artificial_analysis_intelligence_index": 72.0 },
                        "performance_v3": { "mean_output_tokens_per_second": 95.0 }
                    }]
                })
                .to_string()
            } else {
                json!({
                    "intelligence_index_version": 5,
                    "pagination": { "page": 1, "has_more": true },
                    "data": [{
                        "name": "Model A",
                        "slug": "model-a",
                        "model_creator": { "name": "Anthropic" },
                        "evaluations": { "artificial_analysis_intelligence_index": 80.0 },
                        "performance_v3": { "mean_output_tokens_per_second": 85.0 }
                    }]
                })
                .to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.expect("write");
        }
    });

    let url = format!("http://{addr}/api/v2/language/models/free");
    let (ver, rows) = fetch_aa_dataset_from_base_url(&url, "aa_test_key")
        .await
        .expect("paginated fetch");
    server.await.expect("server");
    assert_eq!(ver, json!(5));
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["aa_slug"], json!("model-a"));
    assert_eq!(rows[1]["aa_slug"], json!("model-b"));
}

struct StubStore;
impl crate::routes::ApiStoragePort for StubStore {
    fn query(
        &self,
        _op: &str,
        _payload: &Map<String, Value>,
    ) -> Result<Value, crate::routes::RouteStorageError> {
        Ok(Value::Null)
    }
    fn command(
        &self,
        _op: &str,
        _payload: &Map<String, Value>,
        _cid: Option<&str>,
    ) -> Result<Value, crate::routes::RouteStorageError> {
        Ok(Value::Null)
    }
}

fn padded_json(prefix: &str, suffix: &str, total_len: usize) -> String {
    let pad = "a".repeat(total_len - prefix.len() - suffix.len());
    format!("{prefix}{pad}{suffix}")
}

#[cfg(unix)]
fn make_fifo(path: &Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("run mkfifo");
    assert!(status.success(), "mkfifo failed");
}

#[cfg(unix)]
fn run_sync_without_blocking<T: Send + 'static>(
    fifo: &Path,
    label: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(std::time::Duration::from_secs(2)) {
        Ok(val) => {
            let _ = handle.join();
            val
        }
        Err(_) => {
            let _ = rustix::fs::open(
                fifo,
                rustix::fs::OFlags::WRONLY
                    | rustix::fs::OFlags::NONBLOCK
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            );
            let _ = handle.join();
            panic!("{label} blocked on FIFO");
        }
    }
}

#[test]
fn bounded_nofollow_model_intelligence_reads_and_16mib_cache_ceiling() {
    const EXPECTED_CACHE_LIMIT: usize = 16 * 1024 * 1024;
    let between_2_and_16_mib = crate::MAX_NATIVE_JSON_BODY_BYTES + 4096;
    let tmp = tempfile::tempdir().unwrap();

    let make_routes = |data_dir: &Path, mode: AuthMode| {
        NativeRoutes::with_store(std::sync::Arc::new(StubStore))
            .with_data_dir(data_dir.to_path_buf())
            .with_auth_mode_provider(std::sync::Arc::new(move || {
                crate::auth_mode::AuthModeState {
                    mode,
                    since: 0.0,
                    set_by: "test".to_owned(),
                    source: "test",
                }
            }))
    };

    // Missing files return empty/None.
    let empty = tmp.path().join("empty");
    assert_eq!(read_legacy_aa_key(&make_routes(&empty, AuthMode::Open)), "");
    assert!(read_openrouter_disk_cache(&empty).is_none());
    assert!(read_aa_disk_cache(&empty).is_none());

    // Normal regular files load cleanly (and MultiUser skips legacy server_config key).
    let ok_data = tmp.path().join("ok");
    std::fs::create_dir_all(ok_data.join("config")).unwrap();
    std::fs::create_dir_all(ok_data.join("openrouter")).unwrap();
    std::fs::create_dir_all(ok_data.join("aa_index")).unwrap();
    let sc_ok = ok_data.join("config").join("server_config.json");
    let or_ok = ok_data.join("openrouter").join("models.json");
    let aa_ok = ok_data.join("aa_index").join("models.json");
    std::fs::write(&sc_ok, r#"{"aa_api_key":"aa-secret"}"#).unwrap();
    std::fs::write(&or_ok, r#"{"fetched_at":1.0,"models":[{"or_id":"a/b"}]}"#).unwrap();
    std::fs::write(
        &aa_ok,
        format!(r#"{{"schema":{AA_CACHE_SCHEMA},"fetched_at":1.0,"index_version":5,"models":[]}}"#),
    )
    .unwrap();
    assert_eq!(
        read_legacy_aa_key(&make_routes(&ok_data, AuthMode::Open)),
        "aa-secret"
    );
    assert_eq!(
        read_legacy_aa_key(&make_routes(&ok_data, AuthMode::MultiUser)),
        ""
    );
    assert!(read_openrouter_disk_cache(&ok_data).is_some());
    assert!(read_aa_disk_cache(&ok_data).is_some());

    // Cache JSON in (2 MiB, 16 MiB] is accepted (must NOT clamp to 2 MiB).
    let mid_data = tmp.path().join("mid");
    std::fs::create_dir_all(mid_data.join("openrouter")).unwrap();
    std::fs::create_dir_all(mid_data.join("aa_index")).unwrap();
    std::fs::write(
        mid_data.join("openrouter").join("models.json"),
        padded_json(
            r#"{"fetched_at":2.0,"models":[{"or_id":"a/b"}],"pad":""#,
            r#""}"#,
            between_2_and_16_mib,
        ),
    )
    .unwrap();
    std::fs::write(
        mid_data.join("aa_index").join("models.json"),
        padded_json(
            &format!(
                r#"{{"schema":{AA_CACHE_SCHEMA},"fetched_at":2.0,"index_version":5,"models":[],"pad":""#
            ),
            r#""}"#,
            between_2_and_16_mib,
        ),
    )
    .unwrap();
    assert!(
        read_openrouter_disk_cache(&mid_data).is_some(),
        "openrouter cache > 2 MiB and <= 16 MiB must be accepted"
    );
    assert!(
        read_aa_disk_cache(&mid_data).is_some(),
        "aa cache > 2 MiB and <= 16 MiB must be accepted"
    );

    // Oversized server_config (> 2 MiB) and caches (> 16 MiB) are rejected.
    let big_data = tmp.path().join("big");
    std::fs::create_dir_all(big_data.join("config")).unwrap();
    std::fs::create_dir_all(big_data.join("openrouter")).unwrap();
    std::fs::create_dir_all(big_data.join("aa_index")).unwrap();
    std::fs::write(
        big_data.join("config").join("server_config.json"),
        padded_json(
            r#"{"aa_api_key":"aa-secret","pad":""#,
            r#""}"#,
            crate::MAX_NATIVE_JSON_BODY_BYTES + 1,
        ),
    )
    .unwrap();
    std::fs::write(
        big_data.join("openrouter").join("models.json"),
        padded_json(
            r#"{"fetched_at":3.0,"models":[{"or_id":"a/b"}],"pad":""#,
            r#""}"#,
            EXPECTED_CACHE_LIMIT + 1,
        ),
    )
    .unwrap();
    std::fs::write(
        big_data.join("aa_index").join("models.json"),
        padded_json(
            &format!(
                r#"{{"schema":{AA_CACHE_SCHEMA},"fetched_at":3.0,"index_version":5,"models":[],"pad":""#
            ),
            r#""}"#,
            EXPECTED_CACHE_LIMIT + 1,
        ),
    )
    .unwrap();
    assert_eq!(
        read_legacy_aa_key(&make_routes(&big_data, AuthMode::Open)),
        ""
    );
    assert!(read_openrouter_disk_cache(&big_data).is_none());
    assert!(read_aa_disk_cache(&big_data).is_none());

    #[cfg(unix)]
    {
        let link_data = tmp.path().join("link");
        std::fs::create_dir_all(link_data.join("config")).unwrap();
        std::fs::create_dir_all(link_data.join("openrouter")).unwrap();
        std::fs::create_dir_all(link_data.join("aa_index")).unwrap();
        std::os::unix::fs::symlink(&sc_ok, link_data.join("config").join("server_config.json"))
            .unwrap();
        std::os::unix::fs::symlink(&or_ok, link_data.join("openrouter").join("models.json"))
            .unwrap();
        std::os::unix::fs::symlink(&aa_ok, link_data.join("aa_index").join("models.json")).unwrap();
        assert_eq!(
            read_legacy_aa_key(&make_routes(&link_data, AuthMode::Open)),
            ""
        );
        assert!(read_openrouter_disk_cache(&link_data).is_none());
        assert!(read_aa_disk_cache(&link_data).is_none());

        let fifo_data = tmp.path().join("fifo");
        std::fs::create_dir_all(fifo_data.join("config")).unwrap();
        std::fs::create_dir_all(fifo_data.join("openrouter")).unwrap();
        std::fs::create_dir_all(fifo_data.join("aa_index")).unwrap();
        let sc_fifo = fifo_data.join("config").join("server_config.json");
        let or_fifo = fifo_data.join("openrouter").join("models.json");
        let aa_fifo = fifo_data.join("aa_index").join("models.json");
        make_fifo(&sc_fifo);
        make_fifo(&or_fifo);
        make_fifo(&aa_fifo);

        let routes_bg = make_routes(&fifo_data, AuthMode::Open);
        assert_eq!(
            run_sync_without_blocking(&sc_fifo, "read_legacy_aa_key", move || {
                read_legacy_aa_key(&routes_bg)
            }),
            ""
        );
        let d1 = fifo_data.clone();
        assert!(
            run_sync_without_blocking(&or_fifo, "read_openrouter_disk_cache", move || {
                read_openrouter_disk_cache(&d1)
            },)
            .is_none()
        );
        let d2 = fifo_data.clone();
        assert!(
            run_sync_without_blocking(&aa_fifo, "read_aa_disk_cache", move || {
                read_aa_disk_cache(&d2)
            })
            .is_none()
        );
    }
}

#[test]
fn aa_projection_matches_effort_only_dated_models_creator_prefixes_helium_and_kimi() {
    let page = json!({
        "intelligence_index_version": 5.1,
        "pagination": { "page": 1, "has_more": false },
        "data": [
            {
                "name": "DeepSeek V4.1 Flash 1214 (Max)",
                "slug": "deepseek-v4-1-flash",
                "model_creator": { "name": "DeepSeek" },
                "evaluations": { "artificial_analysis_intelligence_index": 38.0 }
            },
            {
                "name": "DeepSeek V4.1 Flash 1214 (High)",
                "slug": "deepseek-v4-1-flash-1214-high",
                "model_creator": { "name": "DeepSeek" },
                "evaluations": { "artificial_analysis_intelligence_index": 36.0 }
            },
            {
                "name": "Tencent Hy4 Flash",
                "slug": "tencent-hy4-flash",
                "model_creator": { "name": "Tencent" },
                "evaluations": { "artificial_analysis_intelligence_index": 22.0 }
            },
            {
                "name": "Gemini Helium (Xhigh)",
                "slug": "gemini-helium",
                "model_creator": { "name": "Google" },
                "evaluations": { "artificial_analysis_intelligence_index": 55.0 }
            },
            {
                "name": "Gemini Helium (High)",
                "slug": "gemini-helium-high",
                "model_creator": { "name": "Google" },
                "evaluations": { "artificial_analysis_intelligence_index": 50.0 }
            },
            {
                "name": "Kimi K3.2 Flash (Max)",
                "slug": "kimi-k3-2-flash",
                "model_creator": { "name": "Kimi" },
                "evaluations": { "artificial_analysis_intelligence_index": 43.0 }
            }
        ]
    });
    let (rows, ver, _) = parse_aa_page(&page, 1).expect("parse page");
    let catalog = vec![
        json!({
            "creator_id": "deepseek",
            "model_id": "deepseek-v4.1-flash-1214",
            "display_name": "DeepSeek V4.1 Flash 1214"
        }),
        json!({
            "creator_id": "tencent",
            "model_id": "hy4-flash",
            "display_name": "Hy4 flash"
        }),
        json!({
            "creator_id": "google",
            "model_id": "gemini-helium",
            "display_name": "Gemini Helium"
        }),
        json!({
            "creator_id": "moonshot",
            "model_id": "kimi-k3.2-flash",
            "display_name": "Kimi K3.2 Flash"
        }),
    ];
    let block = project_aa_block(
        &catalog,
        "ok",
        Some(1_798_046_000.0),
        ver,
        &rows,
        "settings",
        "aa_v***test",
    );
    assert_eq!(
        block["scores"]["deepseek::deepseek-v4.1-flash-1214"]["intelligence"],
        json!(38.0)
    );
    assert_eq!(
        block["scores"]["deepseek::deepseek-v4.1-flash-1214"]["variants"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
    assert_eq!(
        block["scores"]["tencent::hy4-flash"]["intelligence"],
        json!(22.0)
    );
    assert_eq!(
        block["scores"]["google::gemini-helium"]["intelligence"],
        json!(55.0)
    );
    assert_eq!(
        block["scores"]["moonshot::kimi-k3.2-flash"]["intelligence"],
        json!(43.0)
    );
}

#[tokio::test]
async fn scheduled_refresh_refetches_stale_openrouter_and_aa_caches_and_preserves_cache_on_empty_payload(
) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("config")).unwrap();
    std::fs::write(
        dir.path().join("config").join("server_config.json"),
        r#"{"aa_api_key":"aa_live_test_key"}"#,
    )
    .unwrap();

    // Seed stale caches (7 days old) that lack gemini-helium and kimi-k3.2-flash.
    let stale_ts = now_seconds() - (7.0 * 86_400.0);
    write_aa_disk_cache(
        dir.path(),
        stale_ts,
        &json!(5),
        &[json!({
            "aa_name": "Old Model",
            "aa_slug": "old-model",
            "aa_creator": "OpenAI",
            "intelligence": 10.0
        })],
    );
    write_openrouter_disk_cache(
        dir.path(),
        stale_ts,
        &[json!({
            "or_id": "acme/old-model",
            "or_author": "acme",
            "or_slug": "old-model",
            "input": 1.0,
            "output": 2.0,
            "cache_read": null,
            "positive": true
        })],
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.expect("read");
            let req = String::from_utf8_lossy(&buf[..n]);
            let body = if req.contains("/openrouter") {
                json!({
                    "data": [{
                        "id": "moonshot/kimi-k3.2-flash",
                        "pricing": { "prompt": "0.0000003", "completion": "0.0000012" }
                    }]
                })
                .to_string()
            } else if req.contains("/aa-empty") {
                json!({
                    "intelligence_index_version": 5.1,
                    "pagination": { "page": 1, "has_more": false },
                    "data": []
                })
                .to_string()
            } else {
                json!({
                    "intelligence_index_version": 5.1,
                    "pagination": { "page": 1, "has_more": false },
                    "data": [
                        {
                            "name": "Gemini Helium (Xhigh)",
                            "slug": "gemini-helium",
                            "model_creator": { "name": "Google" },
                            "evaluations": { "artificial_analysis_intelligence_index": 55.0 }
                        },
                        {
                            "name": "Kimi K3.2 Flash (Max)",
                            "slug": "kimi-k3-2-flash",
                            "model_creator": { "name": "Kimi" },
                            "evaluations": { "artificial_analysis_intelligence_index": 43.0 }
                        }
                    ]
                })
                .to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.expect("write");
        }
    });

    let routes = NativeRoutes::with_store(std::sync::Arc::new(StubStore))
        .with_data_dir(dir.path().to_path_buf())
        .with_auth_mode_provider(std::sync::Arc::new(|| crate::auth_mode::AuthModeState {
            mode: AuthMode::Open,
            since: 0.0,
            set_by: "test".to_owned(),
            source: "test",
        }));

    let or_url = format!("http://{addr}/openrouter");
    let aa_url = format!("http://{addr}/aa");
    let receipt = run_scheduled_model_intelligence_refresh_with_urls(
        &routes,
        1,
        Some(&or_url),
        Some(&aa_url),
        false,
    )
    .await;
    assert_eq!(receipt["openrouter_status"], json!("ok"));
    assert_eq!(receipt["aa_status"], json!("ok"));
    assert_eq!(receipt["aa_refreshed"], json!(true));

    let (_, idx_ver, cached_rows) = read_aa_disk_cache(dir.path()).expect("fresh AA cache");
    assert_eq!(idx_ver, json!(5.1));
    assert_eq!(cached_rows.len(), 2);

    // An empty upstream AA response must fail closed and preserve the existing
    // 2-row cache rather than overwriting it with zero models.
    let aa_empty_url = format!("http://{addr}/aa-empty");
    let empty_err = refresh_aa_cache_from_url(&routes, 1, "aa_live_test_key", &aa_empty_url, true)
        .await
        .expect_err("empty AA dataset must be rejected");
    assert!(empty_err.contains("empty"));
    let (_, _, preserved_rows) = read_aa_disk_cache(dir.path()).expect("preserved AA cache");
    assert_eq!(preserved_rows.len(), 2);

    server.await.expect("mock server");
}
