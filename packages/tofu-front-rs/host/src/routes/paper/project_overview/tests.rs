use super::*;
use std::collections::BTreeSet;
use std::process::Command;
use std::sync::Mutex;

fn git_validation_runs(canon: &Path) -> u64 {
    TEST_GIT_VALIDATION_RUNS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .get(canon)
        .copied()
        .unwrap_or(0)
}

fn sample_pdf(pages: usize, marker: &str) -> Vec<u8> {
    use std::io::Write;
    let mut out = b"%PDF-1.5\n".to_vec();
    let kids = (0..pages)
        .map(|i| format!("{} 0 R", i + 5))
        .collect::<Vec<_>>()
        .join(" ");
    let mut stream = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    write!(stream, "BT /F1 12 Tf 10 250 Td ({marker}) Tj ET").unwrap();
    let data = stream.finish().unwrap();
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!("<< /Type /Pages /Kids [{kids}] /Count {pages} >>").into_bytes(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        [
            format!(
                "<< /Length {} /Filter /FlateDecode >>\nstream\n",
                data.len()
            )
            .as_bytes(),
            &data,
            b"\nendstream",
        ]
        .concat(),
    ];
    for _ in 0..pages {
        objects.push(b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 3 0 R >> >> /MediaBox [0 0 300 300] /Contents 4 0 R >>".to_vec());
    }
    let size = objects.len() + 1;
    let mut xref = format!("xref\n0 {size}\n0000000000 65535 f \n");
    for (i, obj) in objects.iter().enumerate() {
        xref.push_str(&format!("{:010} 00000 n \n", out.len()));
        writeln!(out, "{} 0 obj", i + 1).unwrap();
        out.extend(obj);
        out.extend_from_slice(b"\nendobj\n");
    }
    let offset = out.len();
    writeln!(
        out,
        "{xref}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{offset}\n%%EOF"
    )
    .unwrap();
    out
}

fn summary_runs(owner: i64, tenant: &str, canon: &Path) -> u64 {
    TEST_SUMMARY_SCAN_RUNS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .get(&(owner, tenant.to_owned(), canon.to_path_buf()))
        .copied()
        .unwrap_or(0)
}

fn overview_runs(owner: i64, tenant: &str, canon: &Path) -> u64 {
    TEST_OVERVIEW_SCAN_RUNS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .get(&(owner, tenant.to_owned(), canon.to_path_buf()))
        .copied()
        .unwrap_or(0)
}

fn pdf_hash_runs(owner: i64, tenant: &str, canon: &Path, pdf: &Path) -> u64 {
    TEST_PDF_HASH_RUNS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .get(&(
            owner,
            tenant.to_owned(),
            canon.to_path_buf(),
            pdf.to_path_buf(),
        ))
        .copied()
        .unwrap_or(0)
}

#[test]
fn paper_summary_and_overview_cache_hit_and_invalidate_on_tex_and_pdf_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let canon = std::fs::canonicalize(tmp.path()).unwrap();
    std::fs::write(
        canon.join("main.tex"),
        "\\documentclass{article}\n\\title{Initial Title}\n\\begin{document}Hi\\end{document}\n",
    )
    .unwrap();

    let make_input = || PaperOverviewInput {
        project_id: "proj-1".to_owned(),
        project_path: canon.clone(),
        project_name: "demo".to_owned(),
        asset_url_prefix: "/a?file=".to_owned(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 1,
    };
    let owner = 8_200_001;

    // Summary cold -> hit -> edit `.tex` -> add `.pdf` -> add new `.tex`.
    let s1 = load_or_analyze_paper_summary_sync(owner, "t1".to_owned(), make_input());
    assert_eq!(s1.as_ref().as_ref().unwrap().title, "Initial Title");
    assert_eq!(summary_runs(owner, "t1", &canon), 1);

    let s2 = load_or_analyze_paper_summary_sync(owner, "t1".to_owned(), make_input());
    assert!(Arc::ptr_eq(&s1, &s2));
    assert_eq!(summary_runs(owner, "t1", &canon), 1);

    // Tenant isolation: same owner & path, different tenant must not share entry.
    let s_t2 = load_or_analyze_paper_summary_sync(owner, "t2".to_owned(), make_input());
    assert!(!Arc::ptr_eq(&s1, &s_t2));
    assert_eq!(summary_runs(owner, "t2", &canon), 1);

    std::fs::write(
        canon.join("main.tex"),
        "\\documentclass{article}\n\\title{Updated Longer Title}\n\\begin{document}Hi\\end{document}\n",
    )
    .unwrap();
    let s3 = load_or_analyze_paper_summary_sync(owner, "t1".to_owned(), make_input());
    assert_eq!(s3.as_ref().as_ref().unwrap().title, "Updated Longer Title");
    assert_eq!(summary_runs(owner, "t1", &canon), 2);

    std::fs::write(canon.join("main.pdf"), sample_pdf(4, "alpha")).unwrap();
    let s4 = load_or_analyze_paper_summary_sync(owner, "t1".to_owned(), make_input());
    assert_eq!(s4.as_ref().as_ref().unwrap().compile_status, "compiled");
    assert_eq!(s4.as_ref().as_ref().unwrap().page_count, 4);
    assert_eq!(summary_runs(owner, "t1", &canon), 3);

    std::fs::create_dir_all(canon.join("sub")).unwrap();
    std::fs::write(
        canon.join("sub/second.tex"),
        "\\documentclass{article}\n\\title{Second Paper}\n\\begin{document}Hi\\end{document}\n",
    )
    .unwrap();
    let s5 = load_or_analyze_paper_summary_sync(owner, "t1".to_owned(), make_input());
    assert_eq!(s5.as_ref().as_ref().unwrap().manuscript_count, 2);
    assert_eq!(summary_runs(owner, "t1", &canon), 4);

    // Full overview cold -> hit -> modify PDF invalidates immediately.
    let o1 = load_or_analyze_paper_overview_sync(owner, "t1".to_owned(), make_input());
    let o2 = load_or_analyze_paper_overview_sync(owner, "t1".to_owned(), make_input());
    assert!(Arc::ptr_eq(&o1, &o2));
    assert_eq!(overview_runs(owner, "t1", &canon), 1);

    std::fs::write(canon.join("main.pdf"), sample_pdf(6, "beta-updated")).unwrap();
    let o3 = load_or_analyze_paper_overview_sync(owner, "t1".to_owned(), make_input());
    assert_eq!(o3.manuscripts[0].page_count, 6);
    assert_eq!(overview_runs(owner, "t1", &canon), 2);
}

#[test]
fn paper_summary_cache_handles_git_repo_and_untracked_subdir_tex() {
    let tmp = tempfile::tempdir().unwrap();
    let canon = std::fs::canonicalize(tmp.path()).unwrap();
    let git_ok = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["init", "-q"])
        .status()
        .is_ok_and(|s| s.success());
    if !git_ok {
        return;
    }
    std::fs::create_dir_all(canon.join("empty_sub")).unwrap();
    std::fs::write(
        canon.join("main.tex"),
        "\\documentclass{article}\n\\title{Git Paper}\n\\begin{document}Hi\\end{document}\n",
    )
    .unwrap();
    let _ = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["add", "main.tex"])
        .status();

    let make_input = || PaperOverviewInput {
        project_id: "git-1".to_owned(),
        project_path: canon.clone(),
        project_name: "gitdemo".to_owned(),
        asset_url_prefix: "/a?file=".to_owned(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 1,
    };
    let owner = 8_200_002;
    let s1 = load_or_analyze_paper_summary_sync(owner, "".to_owned(), make_input());
    let s2 = load_or_analyze_paper_summary_sync(owner, "".to_owned(), make_input());
    assert!(Arc::ptr_eq(&s1, &s2));
    assert_eq!(summary_runs(owner, "", &canon), 1);

    // Dropping an untracked `.tex` inside a pre-existing empty directory invalidates immediately.
    std::fs::write(
        canon.join("empty_sub/extra.tex"),
        "\\documentclass{article}\n\\title{Untracked Extra}\n\\begin{document}Hi\\end{document}\n",
    )
    .unwrap();
    let s3 = load_or_analyze_paper_summary_sync(owner, "".to_owned(), make_input());
    assert_eq!(s3.as_ref().as_ref().unwrap().manuscript_count, 2);
    assert_eq!(summary_runs(owner, "", &canon), 2);
}

#[test]
fn paper_text_hash_cache_hits_on_unchanged_pdf_and_invalidates_on_edit() {
    let tmp = tempfile::tempdir().unwrap();
    let canon = std::fs::canonicalize(tmp.path()).unwrap();
    let pdf = canon.join("paper.pdf");
    std::fs::write(&pdf, sample_pdf(2, "first text")).unwrap();
    let owner = 8_200_003;

    let h1 = cached_pdf_paper_text_hash_sync(owner, "".to_owned(), &canon, &pdf).unwrap();
    let h2 = cached_pdf_paper_text_hash_sync(owner, "".to_owned(), &canon, &pdf).unwrap();
    assert_eq!(h1, h2);
    assert_eq!(pdf_hash_runs(owner, "", &canon, &pdf), 1);

    std::fs::write(&pdf, sample_pdf(2, "second different text")).unwrap();
    let h3 = cached_pdf_paper_text_hash_sync(owner, "".to_owned(), &canon, &pdf).unwrap();
    assert_ne!(h1, h3);
    assert_eq!(pdf_hash_runs(owner, "", &canon, &pdf), 2);
}

#[tokio::test]
async fn handle_project_paper_overview_patches_cached_review_without_rescan() {
    struct ReviewStore {
        project_path: String,
        queried_langs: Mutex<Vec<String>>,
    }

    impl crate::routes::ApiStoragePort for ReviewStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "project.recent.list" => Ok(json!([{"path": self.project_path}])),
                "record.list" => Ok(json!({"items": []})),
                "paper.report.get" => {
                    let lang = payload
                        .get("lang")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    self.queried_langs.lock().unwrap().push(lang.clone());
                    if lang == "review:iclr:en" {
                        return Ok(json!({
                            "content": format!(
                                "# Review\n\n{}\n\n## Quantitative Scores\n- **Overall Rating**: 8\n",
                                tofu_paper::review::SCORECARD_SEPARATOR_EN
                            )
                        }));
                    }
                    if lang == "review:generic:en" {
                        return Ok(json!({
                            "content": format!(
                                "# Review\n\n{}\n\n## Quantitative Scores\n- **Overall Rating**: 3\n",
                                tofu_paper::review::SCORECARD_SEPARATOR_EN
                            )
                        }));
                    }
                    Ok(Value::Null)
                }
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

    let tmp = tempfile::tempdir().unwrap();
    let canon = std::fs::canonicalize(tmp.path()).unwrap();
    std::fs::write(
        canon.join("main.tex"),
        "\\documentclass{article}\n\\title{Single Pass Paper}\n\\begin{document}\\section{Intro}Body.\\end{document}\n",
    )
    .unwrap();
    std::fs::write(canon.join("main.pdf"), sample_pdf(3, "reviewable body")).unwrap();
    let canon_str = canon.to_string_lossy().into_owned();
    let project_id = stable_project_id(&normalize_project_path(&canon_str));
    let store = Arc::new(ReviewStore {
        project_path: canon_str.clone(),
        queried_langs: Mutex::new(Vec::new()),
    });
    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(tmp.path().join("data"));
    let owner = 8_200_004;
    let principal = AuthContext {
        key_id: "k".to_owned(),
        name: "n".to_owned(),
        scopes: BTreeSet::from(["admin".to_owned()]),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: true,
        owner_user_id: Some(owner),
        account_user_id: format!("u{owner}"),
        tenant_id: None,
    };
    let query = format!("path={}", percent_encode_component(&canon_str));
    let resp = handle_project_paper_overview(
        &routes,
        &project_id,
        &Method::GET,
        &format!("/api/v4/projects/{project_id}/paper-overview"),
        Some(&query),
        &HeaderMap::new(),
        Some(&principal),
        "req-ov",
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let health = &body["data"]["manuscripts"][0]["check_health"];
    assert_eq!(health["review_score"], "8");
    let ms = &body["data"]["manuscripts"][0];
    let mut req =
        json!({"project_id":project_id,"manuscript_id":ms["id"],"paper_hash":health["paper_hash"]});
    let source = project_review_source(
        &routes,
        &principal,
        req.as_object().unwrap(),
        &Method::POST,
        "/test",
        "review",
    )
    .await
    .unwrap();
    assert!(source.contains("reviewable body"));
    req["paper_hash"] = json!("stale");
    assert_eq!(
        project_review_source(
            &routes,
            &principal,
            req.as_object().unwrap(),
            &Method::POST,
            "/test",
            "review"
        )
        .await
        .unwrap_err()
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(health["review_venue"], "ICLR");
    assert!(
        body["data"]["manuscripts"][0]["reading_guide"][4]["summary"]
            .as_str()
            .unwrap_or("")
            .starts_with("ICLR 8")
    );
    // Analyzed strictly ONCE (patched `CachedReviewHint` instead of second full pass).
    assert_eq!(overview_runs(owner, "", &canon), 1);
    // Both languages for each venue issued concurrently, and `iclr` won over `generic`.
    assert_eq!(
        store.queried_langs.lock().unwrap().len(),
        REVIEW_VENUES.len() * 2
    );
}

#[test]
fn paper_overview_git_cache_hits_with_stat_dirty_index_and_invalidates_untracked_subdir() {
    let tmp = tempfile::tempdir().unwrap();
    let canon = std::fs::canonicalize(tmp.path()).unwrap();
    let git_ok = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["init", "-q"])
        .status()
        .is_ok_and(|s| s.success());
    if !git_ok {
        return;
    }
    let _ = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["config", "user.email", "t@example.com"])
        .status();
    let _ = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["config", "user.name", "T"])
        .status();

    let tex = |title: &str| {
        format!("\\documentclass{{article}}\n\\title{{{title}}}\n\\begin{{document}}Hi\\end{{document}}\n")
    };
    std::fs::write(canon.join("main.tex"), tex("Main Paper")).unwrap();
    let _ = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["add", "main.tex"])
        .status();
    let _ = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["commit", "-qm", "init"])
        .status();

    std::fs::create_dir_all(canon.join("drafts/empty_sub")).unwrap();
    std::fs::write(canon.join("drafts/notes.txt"), "non-empty\n").unwrap();
    std::fs::create_dir_all(canon.join("node_modules/pkg")).unwrap();
    std::fs::write(canon.join("node_modules/pkg/d.tex"), tex("Ignored NM")).unwrap();
    std::fs::create_dir_all(canon.join(".worktrees/w1")).unwrap();
    std::fs::write(canon.join(".worktrees/w1/d.tex"), tex("Ignored WT")).unwrap();
    std::fs::create_dir_all(canon.join("child/.git")).unwrap();
    std::fs::write(canon.join("child/d.tex"), tex("Ignored Child")).unwrap();

    // Make `.git/index` stat-dirty so `git status` without `--no-optional-locks` rewrites it.
    let past = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_577_836_800);
    std::fs::File::options()
        .write(true)
        .open(canon.join("main.tex"))
        .unwrap()
        .set_modified(past)
        .unwrap();
    let index_before = PaperFileStamp::from_symlink_path(&canon.join(".git/index"));

    let make_input = || PaperOverviewInput {
        project_id: "git-warm".to_owned(),
        project_path: canon.clone(),
        project_name: "git-warm".to_owned(),
        asset_url_prefix: "/a?file=".to_owned(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 1,
    };
    let owner = 8_200_005;

    let o1 = load_or_analyze_paper_overview_sync(owner, "t1".to_owned(), make_input());
    assert_eq!(o1.manuscripts.len(), 1);
    assert_eq!(overview_runs(owner, "t1", &canon), 1);
    assert_eq!(
        git_validation_runs(&canon),
        0,
        "cold overview scan must reuse manifest digests without duplicate pre-scan git calls"
    );
    assert_eq!(
        PaperFileStamp::from_symlink_path(&canon.join(".git/index")),
        index_before,
        "cold overview scan must not rewrite .git/index"
    );

    let o2 = load_or_analyze_paper_overview_sync(owner, "t1".to_owned(), make_input());
    assert!(Arc::ptr_eq(&o1, &o2), "expected warm cache hit");
    assert_eq!(overview_runs(owner, "t1", &canon), 1);
    assert_eq!(git_validation_runs(&canon), 2);

    // Cold summary scan also reuses `manifest.untracked_files_digest` with zero pre-scan calls.
    let s1 = load_or_analyze_paper_summary_sync(owner, "t1".to_owned(), make_input());
    assert!(s1.is_some());
    assert_eq!(git_validation_runs(&canon), 2);
    let s2 = load_or_analyze_paper_summary_sync(owner, "t1".to_owned(), make_input());
    assert!(Arc::ptr_eq(&s1, &s2));
    assert_eq!(git_validation_runs(&canon), 3);

    // Adding a `.tex` inside an already-non-empty untracked dir invalidates via `watched_dirs`.
    std::fs::write(canon.join("drafts/second.tex"), tex("Second Draft")).unwrap();
    let o3 = load_or_analyze_paper_overview_sync(owner, "t1".to_owned(), make_input());
    assert_eq!(o3.manuscripts.len(), 2);
    assert_eq!(overview_runs(owner, "t1", &canon), 2);

    // Adding a `.tex` inside a previously empty subdir of an untracked dir also invalidates.
    std::fs::write(canon.join("drafts/empty_sub/third.tex"), tex("Third Draft")).unwrap();
    let o4 = load_or_analyze_paper_overview_sync(owner, "t1".to_owned(), make_input());
    assert_eq!(o4.manuscripts.len(), 3);
    assert_eq!(overview_runs(owner, "t1", &canon), 3);

    // Adding a nested `.gitignore` and later removing its exclusion invalidates via `watched_files`.
    std::fs::write(canon.join("drafts/.gitignore"), "third.tex\n").unwrap();
    let o5 = load_or_analyze_paper_overview_sync(owner, "t1".to_owned(), make_input());
    assert_eq!(o5.manuscripts.len(), 2);
    assert_eq!(overview_runs(owner, "t1", &canon), 4);

    std::fs::write(canon.join("drafts/.gitignore"), "").unwrap();
    let o6 = load_or_analyze_paper_overview_sync(owner, "t1".to_owned(), make_input());
    assert_eq!(o6.manuscripts.len(), 3);
    assert_eq!(overview_runs(owner, "t1", &canon), 5);
}

#[test]
fn paper_overview_cache_invalidates_on_build_cache_marker_removal_and_edit() {
    const VALID_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# Created by test.\n";
    let tmp = tempfile::tempdir().unwrap();
    let canon = std::fs::canonicalize(tmp.path()).unwrap();
    let git_ok = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["init", "-q"])
        .status()
        .is_ok_and(|s| s.success());
    if !git_ok {
        return;
    }
    let _ = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["config", "user.email", "t@example.com"])
        .status();
    let _ = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["config", "user.name", "T"])
        .status();
    let tex = |title: &str| {
        format!(
            "\\documentclass{{article}}\n\\title{{{title}}}\n\\begin{{document}}Hi\\end{{document}}\n"
        )
    };
    std::fs::write(canon.join("main.tex"), tex("Main Paper")).unwrap();
    let _ = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["add", "main.tex"])
        .status();
    let _ = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["commit", "-qm", "init"])
        .status();

    std::fs::create_dir_all(canon.join("cargo_cache/sub")).unwrap();
    std::fs::write(canon.join("cargo_cache/.rustc_info.json"), "{}").unwrap();
    std::fs::write(canon.join("cargo_cache/sub/hidden.tex"), tex("Hidden 1")).unwrap();
    std::fs::create_dir_all(canon.join("tag_cache/sub")).unwrap();
    std::fs::write(canon.join("tag_cache/CACHEDIR.TAG"), VALID_TAG).unwrap();
    std::fs::write(canon.join("tag_cache/sub/hidden2.tex"), tex("Hidden 2")).unwrap();

    let make_input = || PaperOverviewInput {
        project_id: "cache-marker".to_owned(),
        project_path: canon.clone(),
        project_name: "cache-marker".to_owned(),
        asset_url_prefix: "/a?file=".to_owned(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 1,
    };
    let owner = 8_200_007;

    let o1 = load_or_analyze_paper_overview_sync(owner, "t1".to_owned(), make_input());
    assert_eq!(o1.manuscripts.len(), 1);
    assert_eq!(overview_runs(owner, "t1", &canon), 1);
    let o2 = load_or_analyze_paper_overview_sync(owner, "t1".to_owned(), make_input());
    assert!(Arc::ptr_eq(&o1, &o2), "expected warm cache hit");

    // Removing `.rustc_info.json` inside a still-non-empty top-level untracked dir
    // keeps `untracked_files_digest` unchanged, so invalidation relies on `skipped_dir_markers`.
    std::fs::remove_file(canon.join("cargo_cache/.rustc_info.json")).unwrap();
    let o3 = load_or_analyze_paper_overview_sync(owner, "t1".to_owned(), make_input());
    assert_eq!(o3.manuscripts.len(), 2);
    assert_eq!(overview_runs(owner, "t1", &canon), 2);

    // Altering `CACHEDIR.TAG` to an invalid header also invalidates via `skipped_dir_markers`.
    std::fs::write(
        canon.join("tag_cache/CACHEDIR.TAG"),
        "Signature: 00000000000000000000000000000000\n",
    )
    .unwrap();
    let o4 = load_or_analyze_paper_overview_sync(owner, "t1".to_owned(), make_input());
    assert_eq!(o4.manuscripts.len(), 3);
    assert_eq!(overview_runs(owner, "t1", &canon), 3);
}

#[tokio::test]
async fn paper_overview_batches_review_lookups_via_query_many() {
    struct BatchReviewStore {
        project_path: String,
        query_many_calls: std::sync::atomic::AtomicUsize,
        single_report_queries: std::sync::atomic::AtomicUsize,
    }

    impl crate::routes::ApiStoragePort for BatchReviewStore {
        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "project.recent.list" => Ok(json!([{"path": self.project_path}])),
                "record.list" => Ok(json!({"items": []})),
                "paper.report.get" => {
                    self.single_report_queries.fetch_add(1, Ordering::SeqCst);
                    Ok(Value::Null)
                }
                _ => Ok(Value::Null),
            }
        }

        fn query_many(
            &self,
            operation: &str,
            payloads: Vec<Map<String, Value>>,
        ) -> Result<Vec<Value>, RouteStorageError> {
            if operation == "paper.report.get" {
                self.query_many_calls.fetch_add(1, Ordering::SeqCst);
                assert_eq!(payloads.len(), REVIEW_VENUES.len() * 2);
            }
            Ok(vec![Value::Null; payloads.len()])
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

    let tmp = tempfile::tempdir().unwrap();
    let canon = std::fs::canonicalize(tmp.path()).unwrap();
    let pdf = canon.join("paper.pdf");
    std::fs::write(&pdf, sample_pdf(2, "batch review check")).unwrap();
    let store = Arc::new(BatchReviewStore {
        project_path: canon.to_string_lossy().into_owned(),
        query_many_calls: std::sync::atomic::AtomicUsize::new(0),
        single_report_queries: std::sync::atomic::AtomicUsize::new(0),
    });
    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(tmp.path().join("data"));
    let hash = cached_pdf_paper_text_hash_sync(8_200_006, "".into(), &canon, &pdf).unwrap();
    lookup_cached_reviews(&routes, 8_200_006, &[(0, hash, None)]).await;
    assert_eq!(store.query_many_calls.load(Ordering::SeqCst), 1);
    assert_eq!(store.single_report_queries.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn lookup_cached_reviews_normalizes_unknown_venues_to_generic() {
    struct VenueStore {
        queried: Mutex<Vec<String>>,
    }

    impl crate::routes::ApiStoragePort for VenueStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            if operation == "paper.report.get" {
                let lang = payload
                    .get("lang")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                self.queried.lock().unwrap().push(lang.clone());
                return match lang.as_str() {
                    "review:generic:en" => Ok(json!({ "content": "Generic cached review" })),
                    "review:acl:zh" => Ok(json!({ "content": "ACL cached review" })),
                    _ => Ok(Value::Null),
                };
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

    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(VenueStore {
        queried: Mutex::new(Vec::new()),
    });
    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(tmp.path().join("data"));

    for target in ["NAACL", "arXiv"] {
        store.queried.lock().unwrap().clear();
        let reviews =
            lookup_cached_reviews(&routes, 42, &[(0, "h1".into(), Some(target.into()))]).await;
        let hint = reviews
            .get(&0)
            .unwrap_or_else(|| panic!("expected cached generic review for {target}"));
        assert_eq!(hint.venue.as_deref(), Some("GENERIC"));
        assert_eq!(hint.review_body, "Generic cached review");
        assert_eq!(
            *store.queried.lock().unwrap(),
            vec!["review:generic:en", "review:generic:zh"]
        );
    }

    store.queried.lock().unwrap().clear();
    let acl = lookup_cached_reviews(&routes, 42, &[(0, "h1".into(), Some("ACL".into()))]).await;
    let acl_hint = acl.get(&0).expect("expected cached ACL review");
    assert_eq!(acl_hint.venue.as_deref(), Some("ACL"));
    assert_eq!(acl_hint.review_body, "ACL cached review");
    assert_eq!(
        *store.queried.lock().unwrap(),
        vec!["review:acl:en", "review:acl:zh"]
    );
}

#[test]
fn retained_build_hints_read_the_current_receipt_contract() {
    let doc_id = "a".repeat(64);
    let build_id = "b".repeat(32);
    let proj = json!({
        "document_id": doc_id,
        "status": "ready",
        "source": {
            "source": "local",
            "path": "main.tex",
            "project_root": "/papers/demo",
            "main_file": "main.tex",
            "label": "main.tex"
        },
        "receipt": {
            "schema_version": 1,
            "build_id": build_id,
            "document_id": doc_id,
            "owner_user_id": 1,
            "target": "host",
            "source_digest": "c".repeat(64),
            "version_verified": true,
            "main_file": "main.tex",
            "engine": "pdflatex",
            "toolchain": "texlive",
            "status": "success",
            "started_at": 1000,
            "completed_at": 2000,
            "artifacts": [{
                "name": "document.pdf",
                "sha256": "d".repeat(64),
                "size_bytes": 12
            }],
            "diagnostics": []
        }
    });
    let hints = retained_build_hints_from_current(proj.as_object().expect("projection"));
    assert_eq!(hints.len(), 1);
    assert_eq!(hints[0].status, "success");
    assert_eq!(hints[0].compiled_at_ms, Some(2000));
    assert_eq!(
        hints[0].pdf_url,
        Some(format!(
            "/api/v4/paper/builds/{doc_id}/{build_id}/artifacts/document.pdf"
        ))
    );

    let legacy_artifact = json!({
        "document_id": doc_id,
        "status": "ready",
        "source": {"main_file": "main.tex"},
        "receipt": {
            "build_id": build_id,
            "status": "success",
            "completed_at": 2000,
            "artifacts": [{"name": "main.pdf"}]
        }
    });
    let hints = retained_build_hints_from_current(legacy_artifact.as_object().expect("projection"));
    assert_eq!(hints[0].pdf_url, None);
}

#[test]
fn cached_pdf_paper_text_hash_skips_oversized_sparse_pdf() {
    let tmp = tempfile::tempdir().unwrap();
    let canon = std::fs::canonicalize(tmp.path()).unwrap();
    let pdf = canon.join("oversized.pdf");
    let file = std::fs::File::create(&pdf).unwrap();
    file.set_len(crate::routes::paper_pipeline::MAX_PDF_DOWNLOAD_BYTES as u64 + 1)
        .unwrap();
    assert_eq!(
        cached_pdf_paper_text_hash_sync(8_200_007, "".into(), &canon, &pdf),
        None
    );
}

#[test]
fn ephemeral_project_path_filter_excludes_hidden_tofu_worktrees() {
    assert!(is_internal_ephemeral_project_path(
        "/mnt/work/ToFu/.tofu-worktrees/w-123"
    ));
    assert!(is_internal_ephemeral_project_path(
        "/mnt/work/ToFu/.tofu-worktrees"
    ));
    assert!(is_internal_ephemeral_project_path(
        "/mnt/work/ToFu/.tofu/worktrees/w-456"
    ));
    assert!(!is_internal_ephemeral_project_path("/mnt/work/ToFu"));
    assert!(!is_internal_ephemeral_project_path(
        "/mnt/work/papers/iclr-2026"
    ));
}
