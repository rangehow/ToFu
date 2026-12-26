use super::*;
use http_body_util::BodyExt;
use std::collections::BTreeSet;

fn test_principal(owner_id: i64, tenant_id: Option<&str>) -> AuthContext {
    AuthContext {
        key_id: format!("k-{owner_id}"),
        name: format!("user-{owner_id}"),
        scopes: BTreeSet::from(["chat".to_owned()]),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: tenant_id.is_none(),
        owner_user_id: Some(owner_id),
        account_user_id: format!("acct-{owner_id}"),
        tenant_id: tenant_id.map(str::to_owned),
    }
}

async fn read_json(resp: Response<BoxBody>) -> (StatusCode, Value) {
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn test_routes() -> std::sync::Arc<NativeRoutes> {
    struct NoopStore;
    impl crate::routes::ApiStoragePort for NoopStore {
        fn query(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            Ok(Value::Null)
        }
        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            Ok(json!({ "ok": true }))
        }
    }
    NativeRoutes::with_store(std::sync::Arc::new(NoopStore))
}

#[tokio::test]
async fn gitignore_state_isolates_same_owner_across_tenants() {
    let routes = test_routes();
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let big = repo.join("dismiss_me_dir");
    std::fs::create_dir_all(&big).unwrap();
    for i in 0..1005 {
        std::fs::write(big.join(format!("f_{i}.dat")), b"x").unwrap();
    }
    let repo_str = repo.to_string_lossy().into_owned();
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("projectPath", &repo_str)
        .finish();

    let owner_id = 88_101;
    let tenant_a = test_principal(owner_id, Some("tenant-a"));
    let tenant_b = test_principal(owner_id, Some("tenant-b"));

    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        http::header::HeaderValue::from_static("application/json"),
    );

    let (st, _) = read_json(
        handle_gitignore_suggestions(
            &routes,
            &Method::GET,
            "/api/v4/project/gitignore/suggestions",
            Some(&query),
            &HeaderMap::new(),
            Some(&tenant_a),
            "req-gi-1",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let dismiss_body = serde_json::to_vec(&json!({
        "projectPath": repo_str,
        "dirs": ["dismiss_me_dir"],
    }))
    .unwrap();
    let (st, _) = read_json(
        handle_gitignore_dismiss(
            &routes,
            &Method::POST,
            "/api/v4/project/gitignore/dismiss",
            &headers,
            &dismiss_body,
            Some(&tenant_a),
            "req-gi-2",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, body_a) = read_json(
        handle_gitignore_suggestions(
            &routes,
            &Method::GET,
            "/api/v4/project/gitignore/suggestions",
            Some(&query),
            &HeaderMap::new(),
            Some(&tenant_a),
            "req-gi-3",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        body_a["data"]["suggestions"].as_array().unwrap().is_empty(),
        "tenant A should no longer see dismissed dir: {body_a}"
    );

    let (st, body_b) = read_json(
        handle_gitignore_suggestions(
            &routes,
            &Method::GET,
            "/api/v4/project/gitignore/suggestions",
            Some(&query),
            &HeaderMap::new(),
            Some(&tenant_b),
            "req-gi-4",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let dirs_b: Vec<&str> = body_b["data"]["suggestions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["dir"].as_str())
        .collect();
    assert_eq!(
        dirs_b,
        vec!["dismiss_me_dir"],
        "tenant B with same owner_id must not share tenant A's dismissed gitignore state"
    );
}

#[tokio::test]
async fn workspace_snapshot_isolates_owners_tenants_and_host_instances() {
    let routes_a = test_routes();
    let routes_b = test_routes();
    let tmp = tempfile::tempdir().unwrap();
    let dir_1 = tmp.path().join("proj-1");
    let dir_2 = tmp.path().join("proj-2");
    std::fs::create_dir_all(&dir_1).unwrap();
    std::fs::create_dir_all(&dir_2).unwrap();

    let owner_1_ta = test_principal(1, Some("tenant-a"));
    let owner_2_ta = test_principal(2, Some("tenant-a"));
    let owner_1_tb = test_principal(1, Some("tenant-b"));

    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        http::header::HeaderValue::from_static("application/json"),
    );

    let body_1 = serde_json::to_vec(&json!({ "path": dir_1.to_string_lossy() })).unwrap();
    let (st, _) = read_json(
        handle_project_set(
            &routes_a,
            &Method::POST,
            "/api/v4/project/set",
            &headers,
            &body_1,
            Some(&owner_1_ta),
            "req-ws-1",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, status_o2) = read_json(
        handle_project_status(
            &routes_a,
            &Method::GET,
            "/api/v4/project/status",
            None,
            &HeaderMap::new(),
            Some(&owner_2_ta),
            "req-ws-2",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(status_o2["data"]["path"].is_null());

    let (st, status_tb) = read_json(
        handle_project_status(
            &routes_a,
            &Method::GET,
            "/api/v4/project/status",
            None,
            &HeaderMap::new(),
            Some(&owner_1_tb),
            "req-ws-3",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(status_tb["data"]["path"].is_null());

    let (st, status_other_host) = read_json(
        handle_project_status(
            &routes_b,
            &Method::GET,
            "/api/v4/project/status",
            None,
            &HeaderMap::new(),
            Some(&owner_1_ta),
            "req-ws-4",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(status_other_host["data"]["path"].is_null());

    let body_2 = serde_json::to_vec(&json!({ "path": dir_2.to_string_lossy() })).unwrap();
    let (st, _) = read_json(
        handle_project_set(
            &routes_a,
            &Method::POST,
            "/api/v4/project/set",
            &headers,
            &body_2,
            Some(&owner_2_ta),
            "req-ws-5",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, status_o1) = read_json(
        handle_project_status(
            &routes_a,
            &Method::GET,
            "/api/v4/project/status",
            None,
            &HeaderMap::new(),
            Some(&owner_1_ta),
            "req-ws-6",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        status_o1["data"]["path"].as_str(),
        Some(dir_1.to_string_lossy().as_ref())
    );
}

#[test]
fn gitignore_state_store_evicts_oldest_beyond_retention_cap() {
    let mut store = state::GitignoreStateStore::default();
    for i in 0..=GITIGNORE_REGISTRY_MAX_BASES {
        store.get_or_insert_mut(("t".to_owned(), i as i64));
    }
    assert_eq!(store.entries.len(), GITIGNORE_REGISTRY_MAX_BASES);
    assert!(!store.entries.contains_key(&("t".to_owned(), 0)));
    assert!(store
        .entries
        .contains_key(&("t".to_owned(), GITIGNORE_REGISTRY_MAX_BASES as i64)));

    let owner_state = store.get_or_insert_mut(("t".to_owned(), 1));
    for i in 0..=GITIGNORE_REGISTRY_MAX_BASES {
        owner_state
            .dismissed_entry_mut(format!("/repo/{i}"))
            .insert("cache".to_owned());
    }
    assert_eq!(owner_state.dismissed.len(), GITIGNORE_REGISTRY_MAX_BASES);
    assert!(!owner_state.dismissed.contains_key("/repo/0"));
}

#[test]
fn probe_git_branch_reads_branch_detached_worktree_and_snapshot_fields() {
    let tmp = tempfile::tempdir().unwrap();

    let repo = tmp.path().join("repo");
    let nested = repo.join("packages/app");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feat/wave2\n").unwrap();
    assert_eq!(probe_git_branch(&repo).as_deref(), Some("feat/wave2"));
    assert_eq!(probe_git_branch(&nested).as_deref(), Some("feat/wave2"));

    let detached = tmp.path().join("detached");
    std::fs::create_dir_all(detached.join(".git")).unwrap();
    std::fs::write(
        detached.join(".git/HEAD"),
        "0123456789abcdef0123456789abcdef01234567\n",
    )
    .unwrap();
    assert_eq!(
        probe_git_branch(&detached).as_deref(),
        Some("detached@0123456")
    );

    let wt_gitdir = tmp.path().join("main-repo/.git/worktrees/wt1");
    let wt = tmp.path().join("wt1");
    std::fs::create_dir_all(&wt_gitdir).unwrap();
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::write(wt_gitdir.join("HEAD"), "ref: refs/heads/fix/trust\n").unwrap();
    std::fs::write(
        wt.join(".git"),
        format!("gitdir: {}\n", wt_gitdir.to_string_lossy()),
    )
    .unwrap();
    assert_eq!(probe_git_branch(&wt).as_deref(), Some("fix/trust"));

    let plain = tmp.path().join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    assert_eq!(probe_git_branch(&plain), None);

    let snap = WorkspaceSnapshot {
        primary: Some(repo.clone()),
        extra_roots: vec![wt.clone()],
        ..Default::default()
    };
    let payload = snapshot_to_json(&snap);
    assert_eq!(payload["gitBranch"], "feat/wave2");
    assert_eq!(payload["gitBranches"].as_array().unwrap().len(), 2);
    assert_eq!(payload["gitBranches"][0]["branch"], "feat/wave2");
    assert_eq!(payload["gitBranches"][1]["branch"], "fix/trust");
}
