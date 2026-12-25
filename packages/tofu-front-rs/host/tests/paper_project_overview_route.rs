//! HTTP contract and security tests for:
//! - `GET /api/v4/projects/{project_id}/paper-overview`
//! - `GET /api/v4/paper/projects`
//! - `GET /api/v4/paper/project-asset`

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use bytes::Bytes;
use http::header::{CONTENT_TYPE, ETAG, IF_NONE_MATCH, RANGE};
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_paper::project_overview::stable_project_id;

struct MockProjectStore {
    recent_paths: Vec<PathBuf>,
}

impl ApiStoragePort for MockProjectStore {
    fn query(
        &self,
        operation: &str,
        _payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        if operation == "project.recent.list" {
            let items: Vec<Value> = self
                .recent_paths
                .iter()
                .map(|p| json!({ "path": p.to_string_lossy() }))
                .collect();
            return Ok(Value::Array(items));
        }
        if operation == "record.list" {
            return Ok(Value::Array(Vec::new()));
        }
        Ok(Value::Null)
    }

    fn command(
        &self,
        _operation: &str,
        _payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        Ok(Value::Null)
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

fn build_sample_paper_dir(root: &std::path::Path) {
    std::fs::create_dir_all(root.join("figures")).unwrap();
    std::fs::write(
        root.join("main.tex"),
        r#"
\documentclass{article}
\usepackage{iclr2026_conference}
\title{ToFu Paper Showcase Integration Test}
\author{Jane Doe \and John Roe}
\begin{document}
\begin{abstract}
We validate automatic paper project showcase detection and fast-read guidance.
\end{abstract}
\section{Introduction}\label{sec:intro}
Our contributions are:
\begin{itemize}
\item Zero-config paper project detection.
\item Seamless jump from project overview into Paper Mode.
\end{itemize}
\section{Method}\label{sec:method}
We parse manuscripts cleanly.
\begin{figure}[t]
\includegraphics{figures/pipeline.png}
\caption{End-to-end showcase architecture.}
\label{fig:pipeline}
\end{figure}
\section{Experiments}\label{sec:exp}
All benchmarks pass.
\end{document}
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("figures/pipeline.png"),
        b"\x89PNG\r\n\x1a\nPNGDATA",
    )
    .unwrap();
    std::fs::write(
        root.join("main.pdf"),
        b"%PDF-1.5\n/Type /Pages\n/Type /Page\n/Type /Page\n(Showcase page text)\n",
    )
    .unwrap();
    std::fs::write(root.join(".env"), "SECRET=do_not_expose\n").unwrap();
}

#[tokio::test]
async fn unauthenticated_requests_fail_closed_with_401() {
    let routes = NativeRoutes::with_store(Arc::new(MockProjectStore {
        recent_paths: Vec::new(),
    }));
    let headers = HeaderMap::new();

    for (path, query) in [
        ("/api/v4/projects/abc/paper-overview", None),
        ("/api/v4/paper/projects", None),
        (
            "/api/v4/paper/project-asset",
            Some("project=abc&file=main.pdf"),
        ),
    ] {
        let resp = routes
            .handle(
                &Method::GET,
                path,
                query,
                &headers,
                Bytes::new(),
                None,
                "req-unauth",
            )
            .await
            .expect("route must match");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "path={path}");
    }
}

#[tokio::test]
async fn paper_overview_lists_manuscripts_supports_etag_304_and_serves_assets_safely() {
    let paper_dir = tempfile::tempdir().unwrap();
    let code_dir = tempfile::tempdir().unwrap();
    build_sample_paper_dir(paper_dir.path());
    std::fs::write(code_dir.path().join("README.md"), "# Plain code repo\n").unwrap();

    let paper_canon = std::fs::canonicalize(paper_dir.path()).unwrap();
    let code_canon = std::fs::canonicalize(code_dir.path()).unwrap();
    let paper_id = stable_project_id(paper_canon.to_string_lossy().trim_end_matches('/'));
    let code_id = stable_project_id(code_canon.to_string_lossy().trim_end_matches('/'));

    let routes = NativeRoutes::with_store(Arc::new(MockProjectStore {
        recent_paths: vec![paper_canon.clone(), code_canon.clone()],
    }));
    let auth = owner_principal(42);
    let headers = HeaderMap::new();

    // 1. Paper project overview returns full structured showcase & 5-step guide
    let resp = routes
        .handle(
            &Method::GET,
            &format!("/api/v4/projects/{paper_id}/paper-overview"),
            None,
            &headers,
            Bytes::new(),
            Some(&auth),
            "req-overview-1",
        )
        .await
        .expect("overview handled");
    assert_eq!(resp.status(), StatusCode::OK);
    let etag = resp
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("etag")
        .to_owned();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let data = &body["data"];
    assert_eq!(data["is_paper_project"], true, "{body}");
    assert_eq!(data["manuscripts"].as_array().unwrap().len(), 1);
    let ms = &data["manuscripts"][0];
    assert_eq!(ms["title"], "ToFu Paper Showcase Integration Test");
    assert_eq!(ms["venue_hint"], "ICLR");
    assert_eq!(ms["compile_status"], "compiled");
    assert_eq!(ms["page_count"], 2);
    assert_eq!(ms["reading_guide"].as_array().unwrap().len(), 5);
    let pdf_url = ms["pdf_url"].as_str().expect("pdf_url");
    assert!(pdf_url.starts_with("/api/v4/paper/project-asset?"));

    // 2. Conditional GET with matching ETag returns 304 Not Modified
    let mut cond_headers = HeaderMap::new();
    cond_headers.insert(IF_NONE_MATCH, HeaderValue::from_str(&etag).unwrap());
    let resp_304 = routes
        .handle(
            &Method::GET,
            &format!("/api/v4/projects/{paper_id}/paper-overview"),
            None,
            &cond_headers,
            Bytes::new(),
            Some(&auth),
            "req-overview-304",
        )
        .await
        .expect("overview 304 handled");
    assert_eq!(resp_304.status(), StatusCode::NOT_MODIFIED);

    // 3. Non-paper code repo returns is_paper_project: false
    let code_resp = routes
        .handle(
            &Method::GET,
            &format!("/api/v4/projects/{code_id}/paper-overview"),
            None,
            &headers,
            Bytes::new(),
            Some(&auth),
            "req-code-overview",
        )
        .await
        .expect("code overview handled");
    assert_eq!(code_resp.status(), StatusCode::OK);
    let code_bytes = code_resp.into_body().collect().await.unwrap().to_bytes();
    let code_body: Value = serde_json::from_slice(&code_bytes).unwrap();
    assert_eq!(code_body["data"]["is_paper_project"], false);

    // 4. GET /api/v4/paper/projects returns only the paper project
    let list_resp = routes
        .handle(
            &Method::GET,
            "/api/v4/paper/projects",
            None,
            &headers,
            Bytes::new(),
            Some(&auth),
            "req-projects-list",
        )
        .await
        .expect("projects list handled");
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_bytes = list_resp.into_body().collect().await.unwrap().to_bytes();
    let list_body: Value = serde_json::from_slice(&list_bytes).unwrap();
    let listed = list_body["data"]["projects"].as_array().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["project_id"], paper_id);

    // 5. Asset route serves PDF (with Range 206), PNG, and TeX, and blocks `.env` & `..`
    let pdf_query = pdf_url.split_once('?').unwrap().1;
    let mut range_headers = HeaderMap::new();
    range_headers.insert(RANGE, HeaderValue::from_static("bytes=0-7"));
    let pdf_resp = routes
        .handle(
            &Method::GET,
            "/api/v4/paper/project-asset",
            Some(pdf_query),
            &range_headers,
            Bytes::new(),
            Some(&auth),
            "req-pdf-range",
        )
        .await
        .expect("pdf range handled");
    assert_eq!(pdf_resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        pdf_resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/pdf")
    );
    let pdf_slice = pdf_resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&pdf_slice[..], b"%PDF-1.5");

    // Disallowed `.env` must be refused with 403
    let env_resp = routes
        .handle(
            &Method::GET,
            "/api/v4/paper/project-asset",
            Some(&format!("project={paper_id}&file=.env")),
            &headers,
            Bytes::new(),
            Some(&auth),
            "req-env-block",
        )
        .await
        .expect("env block handled");
    assert_eq!(env_resp.status(), StatusCode::FORBIDDEN);

    // Path traversal must be refused with 404
    let trav_resp = routes
        .handle(
            &Method::GET,
            "/api/v4/paper/project-asset",
            Some(&format!("project={paper_id}&file=../../etc/passwd.pdf")),
            &headers,
            Bytes::new(),
            Some(&auth),
            "req-trav-block",
        )
        .await
        .expect("traversal block handled");
    assert_eq!(trav_resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn paper_submission_override_persists_force_submit_and_keeps_honest_verdict() {
    let paper_dir = tempfile::tempdir().unwrap();
    build_sample_paper_dir(paper_dir.path());
    let paper_canon = std::fs::canonicalize(paper_dir.path()).unwrap();
    let paper_id = stable_project_id(paper_canon.to_string_lossy().trim_end_matches('/'));
    let routes = NativeRoutes::with_store(Arc::new(MockProjectStore {
        recent_paths: vec![paper_canon.clone()],
    }));
    let auth = owner_principal(42);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

    // Read the manuscript id and the gate-derived verdict before any override.
    let resp = routes
        .handle(
            &Method::GET,
            &format!("/api/v4/projects/{paper_id}/paper-overview"),
            None,
            &headers,
            Bytes::new(),
            Some(&auth),
            "req-override-before",
        )
        .await
        .expect("overview handled");
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let ms = &body["data"]["manuscripts"][0];
    let manuscript_id = ms["id"].as_str().expect("manuscript id").to_owned();
    let verdict_before = ms["submission_readiness"]["verdict"]
        .as_str()
        .expect("verdict")
        .to_owned();
    assert_ne!(
        verdict_before, "green",
        "sample fixture is not a venue-clean green paper"
    );

    // Unauthenticated override is refused.
    let unauth = routes
        .handle(
            &Method::POST,
            &format!("/api/v4/projects/{paper_id}/paper-submission-override"),
            None,
            &headers,
            Bytes::from(
                serde_json::to_vec(&json!({
                    "manuscript_id": manuscript_id,
                    "force_submit": true,
                    "reason": "deadline"
                }))
                .unwrap(),
            ),
            None,
            "req-override-unauth",
        )
        .await
        .expect("unauth override handled");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Force submit without a reason is refused.
    let no_reason = routes
        .handle(
            &Method::POST,
            &format!("/api/v4/projects/{paper_id}/paper-submission-override"),
            None,
            &headers,
            Bytes::from(
                serde_json::to_vec(&json!({
                    "manuscript_id": manuscript_id,
                    "force_submit": true
                }))
                .unwrap(),
            ),
            Some(&auth),
            "req-override-no-reason",
        )
        .await
        .expect("no-reason override handled");
    assert_eq!(no_reason.status(), StatusCode::BAD_REQUEST);

    // Record the force-submit override.
    let saved = routes
        .handle(
            &Method::POST,
            &format!("/api/v4/projects/{paper_id}/paper-submission-override"),
            None,
            &headers,
            Bytes::from(
                serde_json::to_vec(&json!({
                    "manuscript_id": manuscript_id,
                    "force_submit": true,
                    "reason": "紧急截止，先投出去（投炸弹）"
                }))
                .unwrap(),
            ),
            Some(&auth),
            "req-override-save",
        )
        .await
        .expect("override save handled");
    assert_eq!(saved.status(), StatusCode::OK, "{:?}", saved.status());
    let saved_body: Value =
        serde_json::from_slice(&saved.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(saved_body["data"]["user_override"]["force_submit"], true);

    // The override file exists under `.tofu/` and the overview projects the
    // override while keeping the honest gate-derived verdict unchanged.
    assert!(paper_canon
        .join(".tofu/paper_submission_overrides.json")
        .is_file());
    let after = routes
        .handle(
            &Method::GET,
            &format!("/api/v4/projects/{paper_id}/paper-overview"),
            None,
            &headers,
            Bytes::new(),
            Some(&auth),
            "req-override-after",
        )
        .await
        .expect("overview after override handled");
    assert_eq!(after.status(), StatusCode::OK);
    let after_body: Value =
        serde_json::from_slice(&after.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let after_ms = &after_body["data"]["manuscripts"][0];
    assert_eq!(after_ms["submission_readiness"]["verdict"], verdict_before);
    assert_eq!(
        after_ms["submission_readiness"]["user_override"]["force_submit"],
        true
    );
    assert!(after_ms["submission_readiness"]["user_override"]["reason"]
        .as_str()
        .unwrap_or("")
        .contains("投炸弹"));

    // Clearing the override restores the absence of user_override.
    let cleared = routes
        .handle(
            &Method::POST,
            &format!("/api/v4/projects/{paper_id}/paper-submission-override"),
            None,
            &headers,
            Bytes::from(
                serde_json::to_vec(&json!({
                    "manuscript_id": manuscript_id,
                    "force_submit": false
                }))
                .unwrap(),
            ),
            Some(&auth),
            "req-override-clear",
        )
        .await
        .expect("override clear handled");
    assert_eq!(cleared.status(), StatusCode::OK);
    let cleared_body: Value =
        serde_json::from_slice(&cleared.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(cleared_body["data"]["user_override"].is_null());
}

#[tokio::test]
async fn retained_document_pdf_is_selected_consistently_by_overview_and_project_list() {
    struct RetainedStore {
        canon: PathBuf,
        document_current: Value,
    }

    impl ApiStoragePort for RetainedStore {
        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            let path = self.canon.to_string_lossy().into_owned();
            match operation {
                "project.recent.list" => Ok(json!([{ "path": path }])),
                "record.get" => Ok(json!({
                    "version": 1,
                    "value": {
                        "user_id": 42,
                        "projectPath": path,
                        "conversationId": "conv-coord"
                    }
                })),
                "conversation.get" => Ok(json!({
                    "settings": { "projectPath": path }
                })),
                "paper.document.current" => Ok(self.document_current.clone()),
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    let paper_dir = tempfile::tempdir().unwrap();
    build_sample_paper_dir(paper_dir.path());
    let canon = std::fs::canonicalize(paper_dir.path()).unwrap();
    let canon_str = canon.to_string_lossy().into_owned();
    let paper_id = stable_project_id(canon_str.trim_end_matches('/'));
    let doc_id = "a".repeat(64);
    let build_id = "b".repeat(32);
    let expected = format!("/api/v4/paper/builds/{doc_id}/{build_id}/artifacts/document.pdf");
    let current = json!({
        "document_id": doc_id,
        "status": "ready",
        "source": {
            "source": "local",
            "path": "main.tex",
            "project_root": canon_str,
            "main_file": "main.tex",
            "label": "main.tex"
        },
        "receipt": {
            "schema_version": 1,
            "build_id": build_id,
            "document_id": doc_id,
            "owner_user_id": 42,
            "target": "host",
            "source_digest": "c".repeat(64),
            "version_verified": true,
            "main_file": "main.tex",
            "engine": "pdflatex",
            "toolchain": "texlive",
            "status": "success",
            "started_at": 1000,
            "completed_at": 4_102_444_800_000_i64,
            "artifacts": [{
                "name": "document.pdf",
                "sha256": "d".repeat(64),
                "size_bytes": 12
            }],
            "diagnostics": []
        }
    });
    let routes = NativeRoutes::with_store(Arc::new(RetainedStore {
        canon,
        document_current: current,
    }));
    let auth = owner_principal(42);
    let headers = HeaderMap::new();

    let overview = routes
        .handle(
            &Method::GET,
            &format!("/api/v4/projects/{paper_id}/paper-overview"),
            None,
            &headers,
            Bytes::new(),
            Some(&auth),
            "req-overview-retained",
        )
        .await
        .expect("overview handled");
    assert_eq!(overview.status(), StatusCode::OK);
    let overview_body: Value =
        serde_json::from_slice(&overview.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(overview_body["data"]["manuscripts"][0]["pdf_url"], expected);

    let list = routes
        .handle(
            &Method::GET,
            "/api/v4/paper/projects",
            None,
            &headers,
            Bytes::new(),
            Some(&auth),
            "req-list-retained",
        )
        .await
        .expect("projects list handled");
    assert_eq!(list.status(), StatusCode::OK);
    let list_body: Value =
        serde_json::from_slice(&list.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let listed = &list_body["data"]["projects"][0];
    assert_eq!(listed["pdf_url"], expected);
    assert_eq!(
        listed["manuscript_id"],
        overview_body["data"]["primary_manuscript_id"]
    );
}
