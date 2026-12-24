//! Behavior specs for DDL smart submission campaigns, cross-source paper
//! discovery (`project.recent.list` + coordination bindings + folder presets +
//! owned conversation workspaces with parent/child deduplication), owner
//! isolation, and deterministic ZIP + local-directory submission collection.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http::header::CONTENT_TYPE;
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};

#[derive(Default)]
struct InMemoryStoreState {
    records: BTreeMap<(String, String), (Value, u64)>,
    bindings: Vec<(i64, String, String, String)>,
    conversations: Vec<(i64, String, String)>,
}

struct MockCampaignStore {
    state: Mutex<InMemoryStoreState>,
}

impl MockCampaignStore {
    fn new(
        bindings: Vec<(i64, String, String, String)>,
        conversations: Vec<(i64, String, String)>,
    ) -> Self {
        Self {
            state: Mutex::new(InMemoryStoreState {
                records: BTreeMap::new(),
                bindings,
                conversations,
            }),
        }
    }
}

impl ApiStoragePort for MockCampaignStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        let guard = self.state.lock().unwrap();
        match operation {
            "project.recent.list" => Ok(Value::Array(Vec::new())),
            "conversation.list" => {
                let uid = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let items: Vec<Value> = guard
                    .conversations
                    .iter()
                    .filter(|(owner, _, _)| *owner == uid)
                    .enumerate()
                    .map(|(i, (_, conv_id, proj_path))| {
                        json!({
                            "metadata": {
                                "id": conv_id,
                                "updated_at": 1_700_000_000_000i64 - (i as i64 * 1000),
                                "settings": {
                                    "projectPath": proj_path
                                }
                            }
                        })
                    })
                    .collect();
                let count = items.len() as i64;
                Ok(json!({
                    "items": items,
                    "total_count": count,
                    "has_more": false,
                }))
            }
            "record.list" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                if ns == "project.coordination.binding.v1" {
                    let mut rows = Vec::new();
                    for (owner, proj_path, conv_id, display_name) in &guard.bindings {
                        let key = format!("{owner}:{proj_path}");
                        if key.starts_with(prefix) {
                            rows.push(json!({
                                "key": key,
                                "version": 1,
                                "value": {
                                    "user_id": owner,
                                    "projectPath": proj_path,
                                    "conversationId": conv_id,
                                    "displayName": display_name,
                                    "availability": "available"
                                }
                            }));
                        }
                    }
                    return Ok(Value::Array(rows));
                }
                let mut rows = Vec::new();
                for ((rns, rkey), (val, ver)) in &guard.records {
                    if rns == ns && rkey.starts_with(prefix) {
                        rows.push(json!({
                            "key": rkey,
                            "version": ver,
                            "value": val,
                        }));
                    }
                }
                Ok(Value::Array(rows))
            }
            "record.get" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let key = payload
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if let Some((val, ver)) = guard.records.get(&(ns, key)) {
                    Ok(json!({ "version": ver, "value": val }))
                } else {
                    Ok(Value::Null)
                }
            }
            _ => Ok(Value::Null),
        }
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        let mut guard = self.state.lock().unwrap();
        let ns = payload
            .get("namespace")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let key = payload
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        match operation {
            "record.put" => {
                let expected = payload
                    .get("expected_version")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let cur = guard
                    .records
                    .get(&(ns.clone(), key.clone()))
                    .map(|(_, v)| *v)
                    .unwrap_or(0);
                if expected != cur {
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        "version mismatch",
                        true,
                        None,
                        Some("record.put".to_owned()),
                    ));
                }
                let val = payload.get("value").cloned().unwrap_or(Value::Null);
                let next = cur + 1;
                guard.records.insert((ns, key.clone()), (val.clone(), next));
                Ok(json!({ "key": key, "value": val, "version": next }))
            }
            "record.delete" => {
                guard.records.remove(&(ns, key));
                Ok(json!({ "deleted": true }))
            }
            _ => Ok(Value::Null),
        }
    }
}

fn owner_principal(owner_id: i64) -> AuthContext {
    AuthContext {
        key_id: "test-key".into(),
        name: "test-owner".into(),
        scopes: BTreeSet::new(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner_id),
        account_user_id: owner_id.to_string(),
        tenant_id: None,
    }
}

fn write_acl_paper(dir: &Path, title: &str, venue: &str) {
    fs::create_dir_all(dir.join("figures")).unwrap();
    fs::create_dir_all(dir.join(".tofu")).unwrap();
    fs::write(
        dir.join(".tofu_paper_meta.json"),
        serde_json::to_string(&json!({
            "venue": venue,
            "entry_tex": "main.tex",
            "stage": "submission",
            "paper_type": "long"
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        dir.join("main.tex"),
        format!(
            "\\documentclass[11pt]{{article}}\n\\usepackage[review]{{acl}}\n\\title{{{title}}}\n\\author{{Anonymous Authors}}\n\\begin{{document}}\n\\maketitle\n\\begin{{abstract}}\nAbstract for {title}.\n\\end{{abstract}}\n\\section{{Introduction}}\nText.\n\\end{{document}}\n"
        ),
    )
    .unwrap();
    fs::write(dir.join("acl.sty"), "% acl\n").unwrap();
    fs::write(dir.join("figures/fig1.pdf"), b"%PDF-1.4\nfig1").unwrap();
    fs::write(dir.join("main.pdf"), b"%PDF-1.4\npaper body").unwrap();
    fs::write(
        dir.join(".tofu/paper_novelty_audit.json"),
        r#"{"status":"passed"}"#,
    )
    .unwrap();
}

macro_rules! body_bytes {
    ($resp:expr) => {
        $resp.into_body().collect().await.unwrap().to_bytes()
    };
}

#[tokio::test]
async fn discovers_conversation_acl_papers_auto_collects_and_bundles_zip_and_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let parallel_repo = tmp.path().join("parallel-restored");
    let acl_repo = tmp.path().join("acl2027-papers");

    // 2 ACL papers under a Lead-bound repo, 3 ACL papers under a conversation-only repo.
    write_acl_paper(
        &parallel_repo.join("paper/acl2027"),
        "Para-A ACL Paper",
        "ACL 2027",
    );
    write_acl_paper(
        &parallel_repo.join("paper3/acl2027"),
        "Para-3 ACL Paper",
        "ACL 2027",
    );
    write_acl_paper(
        &acl_repo.join("acl3_tool_disclosure"),
        "ACL-3 Tool Disclosure",
        "ACL 2027",
    );
    write_acl_paper(
        &acl_repo.join("acl4_exec_verify"),
        "ACL-4 Exec Verify",
        "ACL 2027",
    );
    write_acl_paper(
        &acl_repo.join("acl5_reasoning_stop"),
        "ACL-5 Reasoning Stop",
        "ACL 2027",
    );
    // Ephemeral worker assignment worktree with a duplicated copy of Para-A must be ignored
    // so worker conversations never duplicate real papers or bloat discovery latency.
    let worker_wt = tmp.path().join("data/worktrees/asgn-deadbeef1234");
    write_acl_paper(
        &worker_wt.join("paper/acl2027"),
        "Para-A ACL Paper (Worker Copy)",
        "ACL 2027",
    );

    let store = Arc::new(MockCampaignStore::new(
        vec![(
            42,
            parallel_repo.to_string_lossy().into_owned(),
            "coord-parallel".to_owned(),
            "Parallel Lead".to_owned(),
        )],
        vec![
            (
                42,
                "conv-acl-parent".to_owned(),
                acl_repo.to_string_lossy().into_owned(),
            ),
            // Nested child conversation must collapse cleanly without double-counting ACL-3.
            (
                42,
                "conv-acl-child".to_owned(),
                acl_repo
                    .join("acl3_tool_disclosure")
                    .to_string_lossy()
                    .into_owned(),
            ),
            // Internal worker assignment worktree conversation must be excluded.
            (
                42,
                "conv-worker-asgn".to_owned(),
                worker_wt.to_string_lossy().into_owned(),
            ),
        ],
    ));
    let routes = NativeRoutes::with_store(store).with_data_dir(&data_dir);
    let owner_a = owner_principal(42);
    let owner_b = owner_principal(43);
    let mut json_headers = HeaderMap::new();
    json_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

    // 1. `/api/v4/paper/projects` discovers BOTH repos (not just recent/bound ones) with 5 papers total.
    let proj_resp = routes
        .handle(
            &Method::GET,
            "/api/v4/paper/projects",
            None,
            &HeaderMap::new(),
            Bytes::new(),
            Some(&owner_a),
            "req-proj",
        )
        .await
        .expect("projects route");
    assert_eq!(proj_resp.status(), StatusCode::OK);
    let proj_json: Value = serde_json::from_slice(&body_bytes!(proj_resp)).unwrap();
    let projects = proj_json["data"]["projects"].as_array().unwrap();
    assert_eq!(
        projects.len(),
        2,
        "expected parallel-restored + acl2027-papers"
    );
    let total_papers: usize = projects
        .iter()
        .map(|p| p["papers"].as_array().map_or(0, Vec::len))
        .sum();
    assert_eq!(
        total_papers, 5,
        "all 5 ACL papers visible without duplication"
    );

    // 2. `/api/v4/paper/campaigns` auto-groups all 5 ACL 2027 papers even before creating a DDL.
    let hub_resp = routes
        .handle(
            &Method::GET,
            "/api/v4/paper/campaigns",
            None,
            &HeaderMap::new(),
            Bytes::new(),
            Some(&owner_a),
            "req-hub",
        )
        .await
        .expect("campaigns GET");
    assert_eq!(hub_resp.status(), StatusCode::OK);
    let hub: Value = serde_json::from_slice(&body_bytes!(hub_resp)).unwrap();
    let smart_groups = hub["data"]["smart_venue_groups"].as_array().unwrap();
    let acl_group = smart_groups
        .iter()
        .find(|g| g["key"] == "acl-2027")
        .expect("smart acl-2027 group");
    assert_eq!(acl_group["paper_count"], 5);
    assert_eq!(acl_group["policy"]["venue_id"], "acl-arr");
    // Papers from the bound repo carry their World Lead identity.
    let lead_tagged = acl_group["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["lead_conversation_id"] == "coord-parallel")
        .count();
    assert_eq!(lead_tagged, 2);

    // 3. Owner A creates an ACL 2027 DDL campaign (target 5 papers) -> auto-collects all 5.
    let create_body = serde_json::to_vec(&json!({
        "title": "ACL 2027 五篇投稿冲刺",
        "venue": "ACL 2027",
        "target_count": 5,
        "submission_deadline_ms": 1_800_000_000_000i64,
        "deadline_timezone": "AoE",
        "auto_collect": true
    }))
    .unwrap();
    let create_resp = routes
        .handle(
            &Method::POST,
            "/api/v4/paper/campaigns",
            None,
            &json_headers,
            Bytes::from(create_body),
            Some(&owner_a),
            "req-create",
        )
        .await
        .expect("campaigns POST");
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let created: Value = serde_json::from_slice(&body_bytes!(create_resp)).unwrap();
    let campaign_id = created["data"]["campaign"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(created["data"]["campaign"]["collected_count"], 5);

    // Owner B cannot see or mutate Owner A's campaign.
    let owner_b_get = routes
        .handle(
            &Method::GET,
            "/api/v4/paper/campaigns",
            None,
            &HeaderMap::new(),
            Bytes::new(),
            Some(&owner_b),
            "req-b-get",
        )
        .await
        .unwrap();
    let owner_b_json: Value = serde_json::from_slice(&body_bytes!(owner_b_get)).unwrap();
    assert_eq!(
        owner_b_json["data"]["campaigns"].as_array().unwrap().len(),
        0
    );

    let owner_b_del = routes
        .handle(
            &Method::DELETE,
            &format!("/api/v4/paper/campaigns/{campaign_id}"),
            None,
            &HeaderMap::new(),
            Bytes::new(),
            Some(&owner_b),
            "req-b-del",
        )
        .await
        .unwrap();
    assert_eq!(owner_b_del.status(), StatusCode::NOT_FOUND);

    // 4. Mark first manuscript submitted via PUT.
    let first_key = created["data"]["campaign"]["items"][0]["key"]
        .as_str()
        .unwrap()
        .to_owned();
    let put_body = serde_json::to_vec(&json!({
        "manuscript_status": {
            "key": first_key,
            "status": "submitted",
            "submission_id": "ARR-2027-001"
        }
    }))
    .unwrap();
    let put_resp = routes
        .handle(
            &Method::PUT,
            &format!("/api/v4/paper/campaigns/{campaign_id}"),
            None,
            &json_headers,
            Bytes::from(put_body),
            Some(&owner_a),
            "req-put",
        )
        .await
        .unwrap();
    assert_eq!(put_resp.status(), StatusCode::OK);
    let updated: Value = serde_json::from_slice(&body_bytes!(put_resp)).unwrap();
    assert_eq!(updated["data"]["campaign"]["submitted_count"], 1);

    // 5. Download full campaign ZIP bundle with all 5 papers.
    let zip_resp = routes
        .handle(
            &Method::POST,
            &format!("/api/v4/paper/campaigns/{campaign_id}/bundle.zip"),
            None,
            &json_headers,
            Bytes::from_static(b"{}"),
            Some(&owner_a),
            "req-zip",
        )
        .await
        .unwrap();
    assert_eq!(zip_resp.status(), StatusCode::OK);
    assert_eq!(
        zip_resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/zip")
    );
    let zip_bytes = body_bytes!(zip_resp);
    let parsed = tofu_research::zip_util::read_zip_bytes(&zip_bytes).expect("valid bundle zip");
    let pdf_count = parsed
        .entries
        .iter()
        .filter(|(name, _)| name.ends_with("/paper.pdf"))
        .count();
    let src_zip_count = parsed
        .entries
        .iter()
        .filter(|(name, _)| name.ends_with("/latex_source.zip"))
        .count();
    assert_eq!(pdf_count, 5);
    assert_eq!(src_zip_count, 5);
    assert!(parsed
        .entries
        .iter()
        .any(|(name, _)| name.ends_with("/MANIFEST.json")));
    assert!(parsed
        .entries
        .iter()
        .any(|(name, _)| name.ends_with("/CHECKLIST.md")));

    // 6. Export full campaign bundle to a local folder.
    let export_root = tmp.path().join("collected-acl2027");
    let export_body = serde_json::to_vec(&json!({
        "export_dir": export_root.to_string_lossy(),
        "mark_packaged": true
    }))
    .unwrap();
    let export_resp = routes
        .handle(
            &Method::POST,
            &format!("/api/v4/paper/campaigns/{campaign_id}/export"),
            None,
            &json_headers,
            Bytes::from(export_body),
            Some(&owner_a),
            "req-export",
        )
        .await
        .unwrap();
    assert_eq!(export_resp.status(), StatusCode::OK);
    let export_json: Value = serde_json::from_slice(&body_bytes!(export_resp)).unwrap();
    assert_eq!(export_json["data"]["receipt"]["paper_count"], 5);
    let export_path = export_json["data"]["receipt"]["export_path"]
        .as_str()
        .unwrap();
    assert!(Path::new(export_path).join("MANIFEST.json").is_file());
    assert!(Path::new(export_path).join("CHECKLIST.md").is_file());

    // 7. Ad-hoc smart-venue ZIP download works directly by venue_key.
    let adhoc_body = serde_json::to_vec(&json!({ "venue_key": "acl-2027" })).unwrap();
    let adhoc_resp = routes
        .handle(
            &Method::POST,
            "/api/v4/paper/submissions/bundle.zip",
            None,
            &json_headers,
            Bytes::from(adhoc_body),
            Some(&owner_a),
            "req-adhoc",
        )
        .await
        .unwrap();
    assert_eq!(adhoc_resp.status(), StatusCode::OK);
    let adhoc_zip = tofu_research::zip_util::read_zip_bytes(&body_bytes!(adhoc_resp)).unwrap();
    assert_eq!(
        adhoc_zip
            .entries
            .iter()
            .filter(|(n, _)| n.ends_with("/paper.pdf"))
            .count(),
        5
    );
}
