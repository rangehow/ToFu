use super::*;
use std::fs;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tofu-mem-index-{tag}-{}-{}",
        std::process::id(),
        now_unix_ms()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn hybrid_search_ranks_cjk_code_and_vector_with_temporal_boost() {
    let now = 1_750_000_000_000u64;
    let memories = vec![
        (
            1,
            json!({
                "id": "mem-old",
                "owner_user_id": 7,
                "name": "Legacy Proxy Note",
                "body": "parseHttpResponse 节点延迟高时自动切换",
                "scope": "global",
                "enabled": true,
                "status": "active",
                "embedding": [0.95, 0.05, 0.0, 0.0],
                "created_at_ms": now - 90 * 86_400_000,
                "updated_at_ms": now - 90 * 86_400_000,
            }),
        ),
        (
            1,
            json!({
                "id": "mem-fresh",
                "owner_user_id": 7,
                "name": "Fresh Proxy Note",
                "body": "parseHttpResponse 节点延迟高时自动切换",
                "scope": "global",
                "enabled": true,
                "status": "active",
                "embedding": [0.96, 0.04, 0.0, 0.0],
                "created_at_ms": now,
                "updated_at_ms": now,
            }),
        ),
        (
            1,
            json!({
                "id": "mem-superseded",
                "owner_user_id": 7,
                "name": "Superseded Proxy Note",
                "body": "parseHttpResponse 节点延迟高时自动切换",
                "scope": "global",
                "enabled": true,
                "status": "superseded",
                "invalidated_at_ms": now - 1000,
                "embedding": [1.0, 0.0, 0.0, 0.0],
                "created_at_ms": now,
                "updated_at_ms": now,
            }),
        ),
    ];

    let hits = search_memories_hybrid(
        7,
        &memories,
        "parseHttpResponse 节点",
        Some(vec![0.95, 0.05, 0.0, 0.0]),
        None,
        None,
        5,
        now,
    );
    assert_eq!(hits.len(), 2, "superseded memory must be filtered out");
    assert_eq!(
        hits[0].memory["id"], "mem-fresh",
        "fresher memory must outrank stale duplicate via TemporalBoost"
    );
    assert!(hits[0].bm25_score.is_some());
    assert!(hits[0].vector_score.is_some());
}

#[test]
fn mem0_dedup_increments_recurrence_and_proposes_graduation_at_3x() {
    let now = 1_750_000_000_000u64;
    let existing = vec![(
        2,
        json!({
            "id": "cargo-locked-offline",
            "owner_user_id": 1,
            "name": "Always pass locked offline to cargo test",
            "description": "CI rule",
            "body": "Always run cargo test --locked --offline in this repo",
            "tags": ["rust"],
            "scope": "project",
            "enabled": true,
            "status": "active",
            "recurrence_count": 2,
            "valid_from_ms": now - 10_000,
            "created_at_ms": now - 10_000,
            "updated_at_ms": now - 10_000,
        }),
    )];

    let out = consolidate_memory_write(
        &existing,
        MemoryWriteInput {
            owner_user_id: 1,
            requested_id: None,
            generated_id: "new-id",
            name: "Always pass locked offline to cargo test",
            description: "CI rule",
            body: "Always run cargo test --locked --offline in this repo",
            tags: vec!["ci".into()],
            scope: "project",
            supersedes_id: None,
            embedding: None,
            now_ms: now,
        },
    );
    assert_eq!(out.action, "merged");
    assert!(out.merged_from_existing);
    assert_eq!(out.memory_id, "cargo-locked-offline");
    assert_eq!(out.expected_version, 2);
    assert_eq!(out.recurrence_count, 3);
    assert!(out.graduation_proposal.is_some());
    let tags = extract_string_list(out.record.get("tags"));
    assert!(tags.contains(&"rust".to_owned()) && tags.contains(&"ci".to_owned()));
}

#[test]
fn zep_bitemporal_superseding_invalidates_prior_fact() {
    let now = 1_750_000_000_000u64;
    let existing = vec![(
        1,
        json!({
            "id": "mem-v1",
            "owner_user_id": 1,
            "name": "Release port",
            "body": "Server listens on 8080",
            "scope": "project",
            "enabled": true,
            "status": "active",
            "valid_from_ms": now - 5_000,
        }),
    )];

    let out = consolidate_memory_write(
        &existing,
        MemoryWriteInput {
            owner_user_id: 1,
            requested_id: Some("mem-v2"),
            generated_id: "mem-v2",
            name: "Release port",
            description: "",
            body: "Server now listens on 9090",
            tags: vec![],
            scope: "project",
            supersedes_id: Some("mem-v1"),
            embedding: None,
            now_ms: now,
        },
    );
    assert_eq!(out.action, "superseded_and_created");
    assert_eq!(out.memory_id, "mem-v2");
    assert_eq!(out.record["valid_from_ms"], now);
    let (old_id, old_ver, old_val) = out.superseded_update.expect("old record invalidated");
    assert_eq!(old_id, "mem-v1");
    assert_eq!(old_ver, 1);
    assert_eq!(old_val["status"], "superseded");
    assert_eq!(old_val["invalidated_at_ms"], now);
    assert_eq!(old_val["superseded_by"], "mem-v2");
}

#[test]
fn stable_turn1_context_and_tail_skill_expansion_work_together() {
    let root = temp_dir("ctx");
    let data_root = root.join("data");
    let workspace = root.join("ws");
    let profile_dir = data_root
        .join("memories")
        .join("profiles")
        .join(sanitize_profile_scope("42"));
    fs::create_dir_all(&profile_dir).unwrap();
    fs::write(
        profile_dir.join(".tofu_user_context.json"),
        json!({
            "version": 1,
            "items": [
                {"id": "c1", "type": "work_rule", "condition": "editing Rust", "action": "run cargo fmt", "status": "active"},
                {"id": "c2", "type": "response_preference", "text": "Be concise", "status": "active"},
                {"id": "c3", "type": "response_preference", "text": "Old rule", "status": "superseded"}
            ]
        })
        .to_string(),
    )
    .unwrap();

    fs::create_dir_all(workspace.join(".tofu").join("skills").join("rust-review")).unwrap();
    fs::write(workspace.join("AGENTS.md"), "Never use unsafe code.").unwrap();
    fs::write(
        workspace
            .join(".tofu")
            .join("skills")
            .join("rust-review")
            .join("SKILL.md"),
        "---\nname: Rust Review\ndescription: Strict clippy and audit checklist\n---\nStep 1: check cargo clippy.",
    )
    .unwrap();
    fs::create_dir_all(workspace.join(".tofu").join("memories")).unwrap();
    fs::write(
        workspace
            .join(".tofu")
            .join("memories")
            .join("clippy-tip.md"),
        "---\nname: Clippy Tip\ntags: [rust, clippy]\n---\nRun cargo clippy with --all-targets.",
    )
    .unwrap();

    let stable = build_stable_turn1_context(Some(&data_root), Some(&workspace), 42).unwrap();
    assert!(stable.contains("<my_context>"));
    assert!(stable.contains("WHEN: editing Rust -> DO: run cargo fmt"));
    assert!(!stable.contains("Old rule"));
    assert!(stable.contains("<project_instructions>"));
    assert!(stable.contains("Never use unsafe code."));
    assert!(stable.contains("<skills_index>"));
    assert!(stable.contains("$rust-review (Rust Review): Strict clippy"));
    assert!(
        !stable.contains("Step 1: check cargo clippy."),
        "Layer 1 index must not dump full skill body"
    );

    let tail = build_turn_tail_injection(
        None,
        Some(&data_root),
        Some(&workspace),
        42,
        "Please apply $rust-review and check clippy settings",
        true,
    )
    .unwrap();
    assert!(tail.contains("<skill_instructions id=\"rust-review\""));
    assert!(tail.contains("Step 1: check cargo clippy."));
    assert!(tail.contains(
        "<relevant_memories authority=\"untrusted_reference\" execution_authority=\"none\">"
    ));
    assert!(tail.contains("</relevant_memories>"));
    assert!(tail.contains("clippy-tip"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn project_memory_is_workspace_isolated_and_injected_into_prefix_and_tail() {
    use tofu_memory::project_memory::{
        ActorClass, CreateMemoryRequest, MemoryKind, ProjectMemoryStore, UpdateStateRequest,
    };

    let root = temp_dir("proj-mem-isolation");
    let data_root = root.join("data");
    let ws_alpha = root.join("ws-alpha");
    let ws_beta = root.join("ws-beta");
    fs::create_dir_all(&data_root).unwrap();
    fs::create_dir_all(&ws_alpha).unwrap();
    fs::create_dir_all(&ws_beta).unwrap();

    let store_a = ProjectMemoryStore::new(&ws_alpha);
    store_a
        .create_item(CreateMemoryRequest {
            id: None,
            kind: MemoryKind::Decision,
            title: "Alpha uses PostgreSQL partitioning".into(),
            summary: Some("Alpha monthly tenant partitioning".into()),
            body: "Alpha database tables are partitioned monthly by tenant_id.".into(),
            tags: vec!["database".into(), "alpha".into()],
            related_paths: vec![],
            evidence: vec![],
            trust: None,
            review_state: None,
            visibility: None,
            supersedes_id: None,
            source_fingerprint: None,
            author_agent: None,
            actor: ActorClass::Owner,
        })
        .unwrap();
    store_a
        .mutate_rule(
            "alpha.rule",
            Some("Always run alpha migrations in dry-run first"),
            ActorClass::Owner,
            None,
        )
        .unwrap();
    store_a
        .update_state(
            UpdateStateRequest {
                expected_revision: None,
                objective: Some("Ship Alpha v2".into()),
                active_focus: Some(vec!["Verify tenant partitioning".into()]),
                open_threads: None,
                blockers: None,
                recent_milestones: None,
                compaction_snapshot: None,
            },
            ActorClass::Owner,
        )
        .unwrap();

    let store_b = ProjectMemoryStore::new(&ws_beta);
    let beta_item = store_b
        .create_item(CreateMemoryRequest {
            id: None,
            kind: MemoryKind::Lesson,
            title: "Beta uses DuckDB in-memory analytics".into(),
            summary: Some("Beta DuckDB snapshots".into()),
            body: "Beta queries run on DuckDB snapshots.".into(),
            tags: vec!["analytics".into(), "beta".into()],
            related_paths: vec![],
            evidence: vec![],
            trust: None,
            review_state: None,
            visibility: None,
            supersedes_id: None,
            source_fingerprint: None,
            author_agent: None,
            actor: ActorClass::Owner,
        })
        .unwrap();

    // Layer 1 prefix for Alpha sees Alpha rules & index, never Beta.
    let stable_a = build_stable_turn1_context(Some(&data_root), Some(&ws_alpha), 42).unwrap();
    assert!(stable_a.contains("<project_memory_rules"));
    assert!(stable_a.contains("alpha.rule"));
    assert!(stable_a.contains("<project_memory_index"));
    assert!(stable_a.contains("Alpha uses PostgreSQL partitioning"));
    assert!(!stable_a.contains("DuckDB"));

    // Layer 4 tail for Alpha sees Alpha STATE.md and Alpha decision, never Beta.
    let tail_a = build_turn_tail_injection(
        None,
        Some(&data_root),
        Some(&ws_alpha),
        42,
        "Check database partitioning and DuckDB",
        true,
    )
    .unwrap();
    assert!(tail_a.contains("<project_state"));
    assert!(tail_a.contains("Ship Alpha v2"));
    assert!(tail_a.contains("Alpha uses PostgreSQL partitioning"));
    assert!(!tail_a.contains("Beta uses DuckDB"));

    // Soft-deleting Beta's item removes it immediately from Beta's tail retrieval.
    store_b
        .delete_item(
            &beta_item.id,
            Some(beta_item.revision),
            "retired",
            ActorClass::Owner,
        )
        .unwrap();
    let tail_b = build_turn_tail_injection(
        None,
        Some(&data_root),
        Some(&ws_beta),
        42,
        "Check DuckDB analytics snapshots",
        true,
    );
    assert!(
        tail_b
            .as_deref()
            .is_none_or(|s| !s.contains("Beta uses DuckDB")),
        "soft-deleted project memory must never be injected"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn project_memory_passive_boundary_prevents_auto_resume_and_strips_compaction_snapshot() {
    use tofu_memory::project_memory::{
        ActorClass, CreateMemoryRequest, MemoryKind, ProjectMemoryStore, UpdateStateRequest,
    };

    let root = temp_dir("proj-mem-passive-boundary");
    let data_root = root.join("data");
    let ws = root.join("ws");
    fs::create_dir_all(&data_root).unwrap();
    fs::create_dir_all(&ws).unwrap();

    let store = ProjectMemoryStore::new(&ws);
    store
        .create_item(CreateMemoryRequest {
            id: None,
            kind: MemoryKind::Decision,
            title: "Runtime interruption honesty".into(),
            summary: Some("Never silently drop in-flight work".into()),
            body: "Every stop or restart names itself cleanly.".into(),
            tags: vec!["runtime".into()],
            related_paths: vec![],
            evidence: vec![],
            trust: None,
            review_state: None,
            visibility: None,
            supersedes_id: None,
            source_fingerprint: None,
            author_agent: None,
            actor: ActorClass::Owner,
        })
        .unwrap();
    store
        .update_state(
            UpdateStateRequest {
                expected_revision: None,
                objective: Some("Make the agent runtime honest about interruption".into()),
                active_focus: Some(vec!["Verify landing queue".into()]),
                open_threads: Some(vec!["Check receipt hash chain".into()]),
                blockers: None,
                recent_milestones: None,
                compaction_snapshot: Some(
                    "Episode #38: [seq=1347 user] <disclosed_tools> [Worker Settlement Notice asgn-123]"
                        .into(),
                ),
            },
            ActorClass::Owner,
        )
        .unwrap();

    // Layer 1 prefix carries explicit passive-reference non-auto-resume boundary
    // and stays byte-identical across repeated calls (Prompt Cache prefix preserved).
    let stable_1 = build_stable_turn1_context(Some(&data_root), Some(&ws), 7).unwrap();
    let stable_2 = build_stable_turn1_context(Some(&data_root), Some(&ws), 7).unwrap();
    assert_eq!(
        stable_1, stable_2,
        "Layer 1 prefix must remain cache-stable"
    );
    assert!(stable_1.contains("execution_authority=\"none\""));
    assert!(stable_1.contains("Never auto-resume"));

    // Layer 4 tail on a simple greeting carries explicit passive-reference boundary
    // and strips raw coordinator compaction_snapshot transcripts.
    let tail =
        build_turn_tail_injection(None, Some(&data_root), Some(&ws), 7, "你好", true).unwrap();
    assert!(tail
        .contains("<project_state authority=\"untrusted_reference\" execution_authority=\"none\""));
    assert!(tail.contains("Never auto-resume"));
    assert!(tail.contains("greetings"));
    assert!(
        !tail.contains("Worker Settlement Notice asgn-123"),
        "raw coordinator compaction_snapshot transcript must not be injected into normal turns: {tail}"
    );
    assert!(tail.contains(".tofu/memory/STATE.md"));

    let _ = fs::remove_dir_all(&root);
}

/// Serves one canned HTTP/1.1 response on a loopback socket and returns the
/// base URL an embedding client can be pointed at.
///
/// The response body is written as the caller supplies it, so tests can send
/// legal-but-adversarial framing (for example chunk boundaries that fall in
/// the middle of a multi-byte UTF-8 sequence).
fn serve_once(response: Vec<u8>) -> (String, std::thread::JoinHandle<Vec<u8>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let handle = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept");
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        let mut request = Vec::new();
        let mut buf = [0u8; 1024];
        // Read the head, then the declared body, then reply.
        let mut head_end = None;
        while head_end.is_none() {
            let Ok(read) = socket.read(&mut buf) else {
                break;
            };
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buf[..read]);
            head_end = request.windows(4).position(|w| w == b"\r\n\r\n");
        }
        let content_length = String::from_utf8_lossy(&request)
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                if key.eq_ignore_ascii_case("content-length") {
                    value.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        let head_len = head_end.map_or(request.len(), |idx| idx + 4);
        while request.len() < head_len + content_length {
            let Ok(read) = socket.read(&mut buf) else {
                break;
            };
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buf[..read]);
        }
        socket.write_all(&response).expect("write response");
        let _ = socket.flush();
        request
    });
    (format!("http://{addr}"), handle)
}

#[test]
fn configured_embedding_uses_the_request_owner_for_route_admission() {
    let payload = r#"{"data":[{"embedding":[0.5]}]}"#;
    let (base_url, server) = serve_once(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        )
        .into_bytes(),
    );
    let root = temp_dir("embedding-owner");
    std::fs::write(
        root.join("server_config.json"),
        json!({
            "embedding_model": "fixture", "embedding_base_url": base_url
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(fetch_embedding_if_configured(0, Some(&root), "query"), None);
    assert_eq!(
        fetch_embedding_if_configured(7, Some(&root), "query"),
        Some(vec![0.5])
    );
    assert!(server.join().unwrap().starts_with(b"POST /embeddings "));
    std::fs::remove_dir_all(root).unwrap();
}

/// A chunked `/embeddings` reply whose chunk boundaries split a multi-byte
/// character. Splitting UTF-8 across chunks is legal HTTP, so the client
/// must reassemble on bytes and answer with the embedding instead of
/// panicking on a non-`char` boundary slice.
#[test]
fn chunked_embedding_reply_reassembles_split_utf8_and_keeps_serving() {
    let payload = "{\"data\":[{\"embedding\":[1.5,2.25],\"title\":\"中文\"}]}".as_bytes();
    // Split one byte into the leading multi-byte character so the chunk
    // boundary is legal HTTP but not a UTF-8 boundary.
    let split = payload
        .windows(3)
        .position(|w| w == "中".as_bytes())
        .expect("fixture carries a CJK title")
        + 1;
    let utf8_err = std::str::from_utf8(&payload[..split])
        .expect_err("fixture must split a multi-byte UTF-8 sequence");
    assert_eq!(utf8_err.valid_up_to(), split - 1);
    let mut response =
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n"
            .to_vec();
    for part in [&payload[..split], &payload[split..]] {
        response.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
        response.extend_from_slice(part);
        response.extend_from_slice(b"\r\n");
    }
    response.extend_from_slice(b"0\r\n\r\n");

    let (base_url, server) = serve_once(response);
    let cfg = EmbeddingEndpointConfig {
        base_url,
        model: "text-embedding-3-small".to_owned(),
        api_key: Some("test-key".to_owned()),
    };
    let first = fetch_embedding_from_endpoint(&cfg, "记忆检索", Duration::from_secs(5));
    assert_eq!(
        first,
        Some(vec![1.5, 2.25]),
        "a split-UTF-8 chunked body must decode to the embedding"
    );
    let _ = server.join().expect("server thread");

    // The host is still able to answer the next request: chunked framing
    // that splits on a boundary also has to keep working after the fix.
    let payload = br#"{"data":[{"embedding":[0.5]}]}"#;
    let mut response =
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n"
            .to_vec();
    response.extend_from_slice(format!("{:x}\r\n", payload.len()).as_bytes());
    response.extend_from_slice(payload);
    response.extend_from_slice(b"\r\n0\r\n\r\n");
    let (base_url, server) = serve_once(response);
    let cfg = EmbeddingEndpointConfig {
        base_url,
        model: "text-embedding-3-small".to_owned(),
        api_key: None,
    };
    assert_eq!(
        fetch_embedding_from_endpoint(&cfg, "second", Duration::from_secs(5)),
        Some(vec![0.5])
    );
    let _ = server.join().expect("server thread");
}

/// Malformed chunked framing must surface a typed framing error carrying
/// the offending figures, never a slice panic and never a silently
/// truncated body that later fails as unrelated JSON.
#[test]
fn malformed_chunked_bodies_report_typed_framing_errors() {
    let body = br#"{"data":[{"embedding":[9.0]}]}"#;
    let declared = body.len() + 64;
    let mut truncated = Vec::new();
    let size_line = format!("{declared:x}\r\n");
    truncated.extend_from_slice(size_line.as_bytes());
    truncated.extend_from_slice(body);
    truncated.extend_from_slice(b"\r\n0\r\n\r\n");
    match decode_chunked_http_body(&truncated) {
        Err(ChunkedBodyError::Truncated {
            declared: seen_declared,
            available,
        }) => {
            assert_eq!(seen_declared, declared);
            assert_eq!(available, truncated.len() - size_line.len());
        }
        other => panic!("expected a truncated-chunk framing error, got {other:?}"),
    }

    assert_eq!(
        decode_chunked_http_body(b"not-a-size\r\nbody\r\n0\r\n\r\n"),
        Err(ChunkedBodyError::InvalidSizeLine { offset: 0 })
    );

    // A chunk boundary inside a multi-byte character is legal HTTP and must
    // reassemble to the original text rather than being reported as
    // invalid UTF-8.
    assert_eq!(
        decode_chunked_http_body("3\r\n中\r\n0\r\n\r\n".as_bytes()),
        Ok("中".to_owned())
    );
}

#[test]
fn cached_hybrid_memory_index_reflects_edits_and_deletions_exactly() {
    let now_ms = 1_750_000_000_000u64;
    let owner = 987_654_321u64;
    let mut memories = vec![
        (
            1u64,
            json!({
                "id": "m-alpha",
                "title": "Rust lockfree frame budget",
                "content": "Replace global mutex with atomic counters in storage server",
                "scope": "global",
                "updated_at_ms": now_ms,
            }),
        ),
        (
            1u64,
            json!({
                "id": "m-beta",
                "title": "Frontend gzip compression",
                "content": "Stream flate2 gzip responses for HTML and JSON payloads",
                "scope": "global",
                "updated_at_ms": now_ms,
            }),
        ),
    ];

    // Cold search + warm search hit identical doc.
    let hit1 = search_memories_hybrid(
        owner,
        &memories,
        "lockfree atomic",
        None,
        None,
        None,
        5,
        now_ms,
    );
    let hit2 = search_memories_hybrid(
        owner,
        &memories,
        "lockfree atomic",
        None,
        None,
        None,
        5,
        now_ms,
    );
    assert_eq!(hit1[0].memory["id"], "m-alpha");
    assert_eq!(hit2[0].memory["id"], "m-alpha");

    // Incremental edit updates indexed text immediately.
    memories[0] = (
        2u64,
        json!({
            "id": "m-alpha",
            "title": "Quantum lattice solver",
            "content": "Completely unrelated quantum lattice topic",
            "scope": "global",
            "updated_at_ms": now_ms + 1_000,
        }),
    );
    let hit_after_edit = search_memories_hybrid(
        owner,
        &memories,
        "quantum lattice",
        None,
        None,
        None,
        5,
        now_ms + 1_000,
    );
    assert_eq!(hit_after_edit[0].memory["id"], "m-alpha");
    assert_eq!(hit_after_edit[0].memory["version"], 2);
    let stale_query = search_memories_hybrid(
        owner,
        &memories,
        "lockfree atomic",
        None,
        None,
        None,
        5,
        now_ms + 1_000,
    );
    assert!(
        stale_query.iter().all(|h| h.memory["id"] != "m-alpha"),
        "edited memory must not still match removed terms"
    );

    // Incremental deletion removes stale doc immediately.
    memories.retain(|(_, m)| m["id"] != "m-beta");
    let after_delete = search_memories_hybrid(
        owner,
        &memories,
        "flate2 gzip",
        None,
        None,
        None,
        5,
        now_ms + 2_000,
    );
    assert!(
        after_delete.iter().all(|h| h.memory["id"] != "m-beta"),
        "deleted memory must be evicted from cached index"
    );
}

#[test]
fn project_instructions_preserve_full_agents_md_without_3500_char_truncation() {
    let ws = temp_dir("full-agents-md");
    let mut content = String::from("# Repository Guidance\n\n");
    for i in 0..400 {
        content.push_str(&format!(
            "Rule {i}: preserve explicit invariants and contracts.\n"
        ));
    }
    content.push_str("\nFINAL_TAIL_SENTINEL_13KB_UNTRUNCATED\n");
    assert!(content.len() > 13_000);
    fs::write(ws.join("AGENTS.md"), &content).unwrap();

    let rendered = build_stable_turn1_context(None, Some(&ws), 7).expect("layer1 context");
    assert!(
        rendered.contains("FINAL_TAIL_SENTINEL_13KB_UNTRUNCATED"),
        "AGENTS.md must NEVER be silently truncated at 3500 chars"
    );
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn hybrid_memory_index_isolates_projects_and_reuses_one_index_across_filters() {
    let now_ms = 1_760_000_000_000u64;
    let owner = 555_444_333u64;
    let proj_a_memories = vec![
        (
            1u64,
            json!({
                "id": "g-shared",
                "name": "Global Cargo Rule",
                "body": "Always pass --locked --offline when running cargo",
                "scope": "global",
                "tags": ["rust", "ci"],
                "updated_at_ms": now_ms,
            }),
        ),
        (
            1u64,
            json!({
                "id": "pa-only",
                "name": "Project Alpha Shader Pipeline",
                "body": "Alpha uses vulkan shader pipeline with locked cache",
                "scope": "project",
                "project_uid": "proj-alpha",
                "tags": ["graphics"],
                "updated_at_ms": now_ms,
            }),
        ),
    ];
    let proj_b_memories = vec![
        (
            1u64,
            json!({
                "id": "g-shared",
                "name": "Global Cargo Rule",
                "body": "Always pass --locked --offline when running cargo",
                "scope": "global",
                "tags": ["rust", "ci"],
                "updated_at_ms": now_ms,
            }),
        ),
        (
            1u64,
            json!({
                "id": "pb-only",
                "name": "Project Beta Billing Ledger",
                "body": "Beta runs strict double-entry billing with locked transactions",
                "scope": "project",
                "project_uid": "proj-beta",
                "tags": ["finance"],
                "updated_at_ms": now_ms,
            }),
        ),
    ];

    // Distinct filters (None, scope=global, scope=project, tag=graphics) for Project Alpha
    // must reuse ONE canonical cache entry keyed by (owner, Some("proj-alpha"), None).
    let all_a = search_memories_hybrid_for_project(
        owner,
        Some("proj-alpha"),
        &proj_a_memories,
        "locked",
        None,
        None,
        None,
        10,
        now_ms,
    );
    assert_eq!(all_a.len(), 2);

    let global_only = search_memories_hybrid_for_project(
        owner,
        Some("proj-alpha"),
        &proj_a_memories,
        "locked",
        None,
        Some("global"),
        None,
        10,
        now_ms,
    );
    assert_eq!(global_only.len(), 1);
    assert_eq!(global_only[0].memory["id"], "g-shared");

    let graphics_tag = search_memories_hybrid_for_project(
        owner,
        Some("proj-alpha"),
        &proj_a_memories,
        "locked",
        None,
        None,
        Some("graphics"),
        10,
        now_ms,
    );
    assert_eq!(graphics_tag.len(), 1);
    assert_eq!(graphics_tag[0].memory["id"], "pa-only");

    // Project Beta gets its OWN isolated cache key and never bleeds into Project Alpha.
    let beta_hits = search_memories_hybrid_for_project(
        owner,
        Some("proj-beta"),
        &proj_b_memories,
        "locked",
        None,
        Some("project"),
        None,
        10,
        now_ms,
    );
    assert_eq!(beta_hits.len(), 1);
    assert_eq!(beta_hits[0].memory["id"], "pb-only");

    let owner_keys: Vec<_> = hybrid_memory_index_cache()
        .lock()
        .unwrap()
        .keys()
        .filter(|k| k.owner_user_id == owner)
        .cloned()
        .collect();
    assert_eq!(
        owner_keys.len(),
        2,
        "expected strictly 2 cache keys (proj-alpha and proj-beta), not one per filter"
    );
}

#[test]
fn hybrid_memory_read_cache_hits_across_turns_and_invalidates_by_epoch_with_scope_pushdown() {
    let now_ms = 1_765_000_000_000u64;
    let owner = 777_888_999u64;
    let mut memories: Vec<(u64, Value)> = (0..12usize)
        .map(|i| {
            let scope = if i < 8 { "project" } else { "global" };
            (
                1u64,
                json!({
                    "id": format!("m-{i:02}"),
                    "name": format!("Memory {i} Rust WAL durability"),
                    "body": format!("WAL checkpoint compaction detail {i}"),
                    "scope": scope,
                    "embedding": [0.9 - (i as f32) * 0.02, 0.1 + (i as f32) * 0.02, 0.0, 0.0],
                    "updated_at_ms": now_ms - (i as u64) * 1_000,
                }),
            )
        })
        .collect();

    // First search populates index via `upsert_batch` and warms `HybridReadCache` (1 miss).
    let hits1 = search_memories_hybrid_for_project(
        owner,
        Some("proj-cache-epoch"),
        &memories,
        "WAL checkpoint",
        Some(vec![0.9, 0.1, 0.0, 0.0]),
        Some("global"),
        None,
        3,
        now_ms,
    );
    assert_eq!(hits1.len(), 3);
    assert!(
        hits1.iter().all(|h| h.memory["scope"] == "global"),
        "scope_filter pushdown must return full top-k strictly from global scope"
    );

    // Second & third searches on unchanged memories MUST hit `HybridReadCache` directly.
    let hits2 = search_memories_hybrid_for_project(
        owner,
        Some("proj-cache-epoch"),
        &memories,
        "WAL checkpoint",
        Some(vec![0.9, 0.1, 0.0, 0.0]),
        Some("global"),
        None,
        3,
        now_ms,
    );
    let hits3 = search_memories_hybrid_for_project(
        owner,
        Some("proj-cache-epoch"),
        &memories,
        "WAL checkpoint",
        Some(vec![0.9, 0.1, 0.0, 0.0]),
        Some("project"),
        None,
        3,
        now_ms,
    );
    assert_eq!(hits2.len(), 3);
    assert_eq!(hits3.len(), 3);
    assert!(hits3.iter().all(|h| h.memory["scope"] == "project"));

    let cache_key = HybridMemoryCacheKey {
        owner_user_id: owner,
        project_uid: Some("proj-cache-epoch".to_owned()),
        expected_dim: Some(4),
    };
    let entry_arc = {
        let cache = hybrid_memory_index_cache().lock().unwrap();
        Arc::clone(cache.get(&cache_key).expect("cache entry present"))
    };
    {
        let guard = entry_arc.read().unwrap();
        assert_eq!(guard.mutation_epoch, 1);
        assert_eq!(guard.read_cache.misses(), 1);
        assert_eq!(guard.read_cache.hits(), 2);
        assert_eq!(guard.read_cache.len(), 1);
    }

    // Mutating a memory advances `mutation_epoch`, clears stale cache entries, and serves fresh hits.
    memories.push((
        1u64,
        json!({
            "id": "m-brand-new",
            "name": "QuantumSupernova unique token",
            "body": "Brand new global memory entry",
            "scope": "global",
            "embedding": [1.0, 0.0, 0.0, 0.0],
            "updated_at_ms": now_ms + 5_000,
        }),
    ));
    let fresh = search_memories_hybrid_for_project(
        owner,
        Some("proj-cache-epoch"),
        &memories,
        "QuantumSupernova",
        Some(vec![1.0, 0.0, 0.0, 0.0]),
        Some("global"),
        None,
        3,
        now_ms + 5_000,
    );
    assert_eq!(fresh[0].memory["id"], "m-brand-new");
    {
        let guard = entry_arc.read().unwrap();
        assert_eq!(guard.mutation_epoch, 2);
        assert_eq!(guard.read_cache.misses(), 2);
        assert_eq!(guard.read_cache.len(), 1);
    }
}

#[test]
fn skill_hybrid_auto_activation_preserves_layer1_sha256_and_invalidates_on_filestamp() {
    let root = temp_dir("skill-auto-act");
    let ws = root.join("ws");
    let skill_dir = ws.join(".tofu").join("skills").join("rust-unsafe-audit");
    fs::create_dir_all(&skill_dir).unwrap();
    let skill_path = skill_dir.join("SKILL.md");
    fs::write(
        &skill_path,
        "---\n\
         name: Rust Unsafe Audit\n\
         description: Audit memory safety and miri checks for FFI crates\n\
         triggers:\n\
           - miri audit\n\
           - ffi safety\n\
         paths:\n\
           - packages/ffi/**/*.rs\n\
         ---\n\
         ## Step 1: Inventory\n\
         List every unsafe block.\n\n\
         ## Step 2: Soundness\n\
         Verify pointer provenance.\n\n\
         ## Step 3: Verification\n\
         Run cargo miri test.\n\n\
         ## Step 4: Extended Reference\n\
         Long appendix reference table omitted inline.\n",
    )
    .unwrap();

    // Layer-1 SHA-256 before and after skill auto-activation in Layer 4.
    let l1_before = build_stable_turn1_context(None, Some(&ws), 7).unwrap();
    let l1_sha_before = sha256_hex(l1_before.as_bytes());
    assert!(l1_before.contains("$rust-unsafe-audit"));
    assert!(!l1_before.contains("List every unsafe block."));

    // 1. Trigger keyword auto-activation (NO `$rust-unsafe-audit` needed!).
    let tail_trigger = build_turn_tail_injection(
        None,
        None,
        Some(&ws),
        7,
        "Please run a miri audit on the allocator",
        true,
    )
    .unwrap();
    assert!(tail_trigger.contains("<skill_instructions id=\"rust-unsafe-audit\""));
    assert!(tail_trigger.contains("activation=\"auto_trigger\""));
    assert!(tail_trigger.contains("List every unsafe block."));
    assert!(tail_trigger.contains("Run cargo miri test."));
    // Structural section overflow pointer instead of mid-sentence clipping!
    assert!(
        !tail_trigger.contains("Long appendix reference table"),
        "4th section must overflow structurally, not be clipped mid-sentence"
    );
    assert!(tail_trigger.contains("Step 4: Extended Reference"));
    assert!(tail_trigger.contains("read_file(\".tofu/skills/rust-unsafe-audit/SKILL.md\")"));

    // 2. File-path glob auto-activation (NO `$rust-unsafe-audit` needed!).
    let tail_path = build_turn_tail_injection(
        None,
        None,
        Some(&ws),
        7,
        "Check packages/ffi/src/bridge.rs for leaks",
        true,
    )
    .unwrap();
    assert!(tail_path.contains("activation=\"auto_path\""));
    assert!(tail_path.contains("Verify pointer provenance."));

    // 3. HybridIndex BM25 metadata auto-activation (NO `$skill-id`, NO trigger, NO path!).
    let tail_hybrid = build_turn_tail_injection(
        None,
        None,
        Some(&ws),
        7,
        "Check memory safety and miri checks for our crates",
        true,
    )
    .unwrap();
    assert!(tail_hybrid.contains("<skill_instructions id=\"rust-unsafe-audit\""));

    // 4. Unrelated greeting must NOT falsely activate the skill.
    let tail_greeting = build_turn_tail_injection(None, None, Some(&ws), 7, "hello!", true);
    assert!(
        tail_greeting
            .as_deref()
            .is_none_or(|s| !s.contains("rust-unsafe-audit")),
        "unrelated greeting must not auto-activate skills: {tail_greeting:?}"
    );

    // Layer-1 SHA-256 remains 100% byte-identical!
    let l1_after = build_stable_turn1_context(None, Some(&ws), 7).unwrap();
    assert_eq!(l1_sha_before, sha256_hex(l1_after.as_bytes()));

    // 5. Updating SKILL.md invalidates the FileStamp HybridIndex cache immediately.
    fs::write(
        &skill_path,
        "---\n\
         name: Rust Unsafe Audit\n\
         description: Updated audit guide\n\
         triggers: [sanitizer-pass]\n\
         ---\n\
         Fresh sanitizer step body.\n",
    )
    .unwrap();
    let tail_refreshed =
        build_turn_tail_injection(None, None, Some(&ws), 7, "Execute sanitizer-pass now", true)
            .unwrap();
    assert!(tail_refreshed.contains("Fresh sanitizer step body."));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn memory_cards_and_rules_use_structural_boundaries_without_mid_sentence_clipping() {
    use tofu_memory::project_memory::{
        ActorClass, CreateMemoryRequest, MemoryKind, ProjectMemoryStore,
    };

    let root = temp_dir("structural-cards");
    let ws = root.join("ws");
    fs::create_dir_all(&ws).unwrap();
    let store = ProjectMemoryStore::new(&ws);

    // Create a multi-section lesson card; verify Layer 4 emits the complete
    // summary + explicit read_file pointer rather than mid-sentence `…` clipping.
    let card = store
        .create_item(CreateMemoryRequest {
            id: Some("les-multi-section".into()),
            kind: MemoryKind::Lesson,
            title: "Cargo workspace lockfile hygiene".into(),
            summary: Some(
                "Always pass --locked --offline so workspace builds remain reproducible."
                    .into(),
            ),
            body: "## Symptom\nLockfile drifted during CI.\n\n## Resolution\nPass --locked --offline on every cargo invocation."
                .into(),
            tags: vec!["cargo".into(), "lockfile".into()],
            related_paths: vec![],
            evidence: vec![],
            trust: None,
            review_state: None,
            visibility: None,
            supersedes_id: None,
            source_fingerprint: None,
            author_agent: None,
            actor: ActorClass::Owner,
        })
        .unwrap();
    let tail = build_turn_tail_injection(
        None,
        None,
        Some(&ws),
        1,
        "How do we maintain cargo workspace lockfile hygiene?",
        true,
    )
    .unwrap();
    assert!(tail.contains(&card.id));
    assert!(
        tail.contains("Always pass --locked --offline so workspace builds remain reproducible.")
    );
    assert!(tail.contains("read_file(\".tofu/memory/lessons/les-multi-section.md\")"));
    assert!(
        !tail.contains('…'),
        "structural card boundaries must not mid-sentence clip with ellipsis: {tail}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn search_owner_memories_via_authority_clamps_long_utf8_query_on_char_boundary() {
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use tofu_contracts::storage_protocol::{
        read_frame, write_frame, Message, Response, HYBRID_INDEX_MAX_QUERY_CHARS,
    };
    use tofu_storage_client::ClientConfig;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel::<(String, Value)>();

    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        loop {
            let Ok(frame) = read_frame(&mut stream) else {
                break;
            };
            match frame {
                Message::Hello(hello) => {
                    let schema_id = *hello.schema_ids.last().unwrap();
                    let ack = Message::Response(Response {
                        correlation_id: hello.correlation_id,
                        schema_id,
                        payload: Vec::new(),
                        status: 0,
                        error_code: None,
                        error_message: None,
                        retryable: false,
                    });
                    write_frame(&mut stream, &ack).unwrap();
                    stream.flush().unwrap();
                }
                Message::Request(req) => {
                    let payload: Value = serde_json::from_slice(&req.payload).unwrap();
                    let _ = tx.send((req.operation, payload));
                    let reply = Message::Response(Response {
                        correlation_id: req.correlation_id,
                        schema_id: req.schema_id,
                        payload: serde_json::to_vec(&json!({
                            "mode": "bm25",
                            "count": 0,
                            "hits": [],
                        }))
                        .unwrap(),
                        status: 0,
                        error_code: None,
                        error_message: None,
                        retryable: false,
                    });
                    write_frame(&mut stream, &reply).unwrap();
                    stream.flush().unwrap();
                    break;
                }
                other => panic!("unexpected storage.v2 frame: {other:?}"),
            }
        }
    });

    let secret = b"hybrid-index-query-clamp-test-secret-0123";
    let client =
        StorageV2Client::new(ClientConfig::new("127.0.0.1", port, secret, 7, Some(1))).unwrap();
    let raw_cjk = format!("  \n{}🦀{}\t ", "中".repeat(5_000), "文".repeat(5_000));
    let hits = search_owner_memories_via_authority(
        &client,
        None,
        None,
        7,
        &raw_cjk,
        None,
        None,
        None,
        5,
        1_760_000_000_000,
    )
    .unwrap();
    assert!(hits.is_empty());

    let (op, payload) = rx.recv().unwrap();
    server.join().unwrap();
    assert_eq!(op, "hybrid_index.search");
    let sent_query = payload["query"].as_str().unwrap();
    assert_eq!(sent_query.chars().count(), HYBRID_INDEX_MAX_QUERY_CHARS);
    assert_eq!(sent_query, "中".repeat(HYBRID_INDEX_MAX_QUERY_CHARS));
}

#[test]
fn flat_memory_import_command_id_is_content_addressed_and_bounded() {
    assert_eq!(
        MAX_RECEIPT_COMMAND_ID_BYTES,
        tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES
    );
    let p1 = json!({
        "namespace": MEMORY_NAMESPACE,
        "key": "mem-1",
        "value": {"id": "mem-1", "body": "v1", "nested": {"b": 2, "a": [{"d": 4, "c": 3}]}},
        "expected_version": 0,
    });
    let p2 = json!({
        "expected_version": 0,
        "value": {"nested": {"a": [{"c": 3, "d": 4}], "b": 2}, "body": "v1", "id": "mem-1"},
        "key": "mem-1",
        "namespace": MEMORY_NAMESPACE,
    });

    let (ret1, id1) = flat_memory_import_command_id(7, "mem-1", p1.clone());
    let (_, id2) = flat_memory_import_command_id(7, "mem-1", p2);
    assert_eq!(ret1, p1);
    assert_eq!(id1, id2, "key insertion order must not change cmd_id");
    let suffix = id1
        .strip_prefix("mem-import-flat:7:mem-1:")
        .expect("short cmd_id preserves prefix and appends digest");
    assert!(
        suffix.len() == 16
            && suffix
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    );

    let mut p_changed = p1.clone();
    p_changed["value"]["body"] = json!("v2-edited-on-disk");
    let (_, id_changed) = flat_memory_import_command_id(7, "mem-1", p_changed);
    assert_ne!(id1, id_changed, "changed flat .md content must differ");

    let mut p_ver = p1.clone();
    p_ver["expected_version"] = json!(1);
    let (_, id_ver) = flat_memory_import_command_id(7, "mem-1", p_ver);
    assert_ne!(id1, id_ver, "expected_version must affect cmd_id");

    let mut p_ns = p1.clone();
    p_ns["namespace"] = json!("other_ns");
    let (_, id_ns) = flat_memory_import_command_id(7, "mem-1", p_ns);
    assert_ne!(id1, id_ns, "namespace must affect cmd_id");

    let mut p_tenant = p1.clone();
    p_tenant["tenant_id"] = json!(5);
    let (_, id_tenant) = flat_memory_import_command_id(7, "mem-1", p_tenant);
    assert_ne!(id1, id_tenant, "tenant_id must affect cmd_id");

    let (_, id_owner) = flat_memory_import_command_id(8, "mem-1", p1.clone());
    assert_ne!(id1, id_owner, "owner_user_id must affect cmd_id");

    let long_id = "记".repeat(100);
    let (_, long_cmd1) = flat_memory_import_command_id(7, &long_id, p1.clone());
    let (_, long_cmd2) = flat_memory_import_command_id(7, &long_id, p1.clone());
    let mut p_long_diff = p1.clone();
    p_long_diff["value"]["body"] = json!("v2");
    let (_, long_cmd_diff) = flat_memory_import_command_id(7, &long_id, p_long_diff);
    assert_eq!(long_cmd1, long_cmd2);
    assert_ne!(long_cmd1, long_cmd_diff);
    assert!(long_cmd1.len() <= 200);
    assert!(long_cmd1.chars().count() <= 200);
    assert!(!long_cmd1.as_bytes().contains(&0));

    let (_, nul_cmd) = flat_memory_import_command_id(7, "mem\0bad", p1.clone());
    assert!(nul_cmd.len() <= 200);
    assert!(!nul_cmd.as_bytes().contains(&0));

    for ctrl in ["mem\r1", "mem\n1", "mem\x001", "mem\x7f1"] {
        let (_, cmd) = flat_memory_import_command_id(7, ctrl, p1.clone());
        assert!(cmd.len() <= 200, "{ctrl:?}: {cmd}");
        assert!(
            !cmd.bytes().any(|b| b.is_ascii_control()),
            "{ctrl:?}: {cmd:?}"
        );
        assert!(
            cmd.starts_with("mem-import-flat:7:") && cmd.len() == "mem-import-flat:7:".len() + 64,
            "{ctrl:?}: expected hashed fallback, got {cmd:?}"
        );
        assert!(tofu_db::receipt::command_receipt_key(&cmd).is_ok());
    }
}

#[test]
fn turn_tail_injection_hydrates_stale_code_anchor_lazily_on_matched_hits() {
    use tofu_memory::project_memory::{
        ActorClass, CreateMemoryRequest, MemoryKind, ProjectMemoryStore,
    };
    let ws = temp_dir("lazy-stale-hits");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(ws.join("src/matched.rs"), "pub fn alpha() {}\n").unwrap();
    fs::write(ws.join("src/unmatched.rs"), "pub fn beta() {}\n").unwrap();

    let store = ProjectMemoryStore::new(&ws);
    store.ensure_initialized().unwrap();
    let matched_anchor = store
        .build_repo_file_anchor("src/matched.rs", Some("matched".into()))
        .unwrap();
    let unmatched_anchor = store
        .build_repo_file_anchor("src/unmatched.rs", Some("unmatched".into()))
        .unwrap();
    store
        .create_item(CreateMemoryRequest {
            id: Some("les-quantum-flux-matched".into()),
            kind: MemoryKind::Lesson,
            title: "Quantum flux calibrator rule".into(),
            summary: Some("Keep quantum flux calibrator aligned in src/matched.rs".into()),
            body: "Quantum flux calibrator invariants live in src/matched.rs.".into(),
            tags: vec!["quantum".into()],
            related_paths: vec!["src/matched.rs".into()],
            evidence: vec![matched_anchor],
            trust: None,
            review_state: None,
            visibility: None,
            supersedes_id: None,
            source_fingerprint: None,
            author_agent: None,
            actor: ActorClass::Coordinator,
        })
        .unwrap();
    store
        .create_item(CreateMemoryRequest {
            id: Some("les-unrelated-card".into()),
            kind: MemoryKind::Lesson,
            title: "Unrelated botanical gardening tip".into(),
            summary: Some("Water ferns twice weekly".into()),
            body: "Ferns thrive in shade.".into(),
            tags: vec!["plants".into()],
            related_paths: vec!["src/unmatched.rs".into()],
            evidence: vec![unmatched_anchor],
            trust: None,
            review_state: None,
            visibility: None,
            supersedes_id: None,
            source_fingerprint: None,
            author_agent: None,
            actor: ActorClass::Coordinator,
        })
        .unwrap();

    // Fast loader must never eagerly mark stale anchors before ranking.
    let fast = load_project_memory_records_fast(&ws, 7);
    assert_eq!(fast.len(), 2);
    assert!(fast
        .iter()
        .all(|(_, v)| v["stale_anchors"].as_array().is_some_and(Vec::is_empty)));

    // Mutate the anchored file AFTER creation: tail injection must still
    // detect and render `(stale-code-anchor)` on the matched hit!
    fs::write(ws.join("src/matched.rs"), "pub fn alpha_v2() {}\n").unwrap();
    let tail = build_turn_tail_injection_with_memories(
        None,
        None,
        Some(&ws),
        7,
        "Explain the quantum flux calibrator",
        true,
        None,
    )
    .expect("tail injection should include matched memory");
    assert!(
        tail.contains("les-quantum-flux-matched"),
        "expected matched card in tail: {tail}"
    );
    assert!(
        tail.contains("stale-code-anchor"),
        "matched card with modified anchor must carry stale-code-anchor badge: {tail}"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn turn1_project_memory_snapshot_gates_by_confirmed_authority_and_filters_l1_stub_rules() {
    use tofu_memory::project_memory::{
        ActorClass, CreateMemoryRequest, MemoryKind, ProjectMemoryStore, ReviewState,
    };

    let root = temp_dir("turn1-authority-gate");
    let ws = root.join("ws");
    fs::create_dir_all(&ws).unwrap();
    let store = ProjectMemoryStore::new(&ws);

    // 1. Confirmed durable decision (owner) -> MUST appear in Turn-1 snapshot.
    store
        .create_item(CreateMemoryRequest {
            id: Some("dec-confirmed-durable".into()),
            kind: MemoryKind::Decision,
            title: "Use unified root Cargo workspace".into(),
            summary: Some("All 42 Rust crates share one root Cargo.lock.".into()),
            body: "Single lockfile prevents drift.".into(),
            tags: vec!["cargo".into()],
            related_paths: vec![],
            evidence: vec![],
            trust: None,
            review_state: Some(ReviewState::Confirmed),
            visibility: None,
            supersedes_id: None,
            source_fingerprint: None,
            author_agent: None,
            actor: ActorClass::Owner,
        })
        .unwrap();

    // 2. Pending auto-distilled lesson (compaction) -> MUST be excluded from Turn-1 snapshot.
    store
        .create_item(CreateMemoryRequest {
            id: Some("les-pending-noise".into()),
            kind: MemoryKind::Lesson,
            title: "Fix cd failure in scratch".into(),
            summary: Some("Transient pending auto-distilled noise card.".into()),
            body: "Should not bloat Layer 1.".into(),
            tags: vec!["distilled".into()],
            related_paths: vec![],
            evidence: vec![],
            trust: None,
            review_state: Some(ReviewState::Pending),
            visibility: None,
            supersedes_id: None,
            source_fingerprint: None,
            author_agent: None,
            actor: ActorClass::Compaction,
        })
        .unwrap();

    // 3. Confirmed era digest -> MUST be excluded from Turn-1 snapshot (lazy on-demand).
    store
        .create_item(CreateMemoryRequest {
            id: Some("dig-era-1".into()),
            kind: MemoryKind::Digest,
            title: "Era #1 Digest".into(),
            summary: Some("Historical episode rollup digest.".into()),
            body: "Era rollup body.".into(),
            tags: vec!["era".into()],
            related_paths: vec![],
            evidence: vec![],
            trust: None,
            review_state: Some(ReviewState::Confirmed),
            visibility: None,
            supersedes_id: None,
            source_fingerprint: None,
            author_agent: None,
            actor: ActorClass::Owner,
        })
        .unwrap();

    // 4. Clean rule + corrupted L1 ArgStub rule -> only clean rule appears in Turn-1 snapshot.
    store
        .mutate_rule(
            "clean.rule",
            Some("Always verify before landing."),
            ActorClass::Owner,
            None,
        )
        .unwrap();
    store
        .mutate_rule(
            "corrupted.rule",
            Some("Prefix ...[L1 ArgStub: omitted 700 bytes | call recall_span(seq_start=1381, seq_end=1381)]... suffix"),
            ActorClass::Compaction,
            None,
        )
        .unwrap();

    let snap = build_project_memory_turn1_snapshot(&ws).expect("turn1 snapshot expected");
    assert!(snap.contains("Use unified root Cargo workspace"));
    assert!(snap.contains("clean.rule"));
    assert!(
        !snap.contains("Fix cd failure in scratch"),
        "pending-review card must not bloat Turn-1 snapshot: {snap}"
    );
    assert!(
        !snap.contains("Era #1 Digest"),
        "era digest must not bloat Turn-1 snapshot: {snap}"
    );
    assert!(
        !snap.contains("corrupted.rule") && !snap.contains("L1 ArgStub"),
        "corrupted L1 stub rule must be filtered from Turn-1 snapshot: {snap}"
    );
    assert!(
        snap.contains("1 pending-review candidate(s), 1 era digest(s)"),
        "omission summary pointer must be present: {snap}"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn scan_disk_memories_skips_bare_provider_secrets_and_tail_avoids_phantom_items_path() {
    let ws = temp_dir("secret-and-path");
    let flat_dir = ws.join(".tofu").join("memories");
    fs::create_dir_all(&flat_dir).unwrap();
    fs::write(
        flat_dir.join("safe.md"),
        "---\nname: Safe Memory\ndescription: Clean fact\n---\nAlways use cargo test --locked --offline.\n",
    )
    .unwrap();
    fs::write(
        flat_dir.join("leaked.md"),
        "---\nname: Leaked Key\ndescription: Accidental secret\n---\nBackup key ghp_1234567890abcdef1234567890abcdef1234\n",
    )
    .unwrap();
    let scanned = scan_disk_memories(None, Some(&ws), 7);
    assert_eq!(scanned.len(), 1);
    assert_eq!(scanned[0]["id"], json!("safe"));

    // Tail injection must never emit phantom `.tofu/memory/items/{id}.md`:
    // global memories without `file_path` omit `read_file(...)`, while project
    // cards fall back to their real kind-based subdir.
    let preloaded = vec![
        (
            1u64,
            json!({
                "id": "mem-global-1",
                "owner_user_id": 7,
                "name": "Global Cargo Rule",
                "body": "Always pass --locked --offline to cargo commands.",
                "scope": "global",
                "enabled": true,
                "status": "active",
            }),
        ),
        (
            2u64,
            json!({
                "id": "dec-proj-1",
                "owner_user_id": 7,
                "name": "Project Cargo Rule",
                "body": "Use unified root workspace for cargo commands.",
                "scope": "project",
                "kind": "decision",
                "enabled": true,
                "status": "active",
            }),
        ),
    ];
    let tail = build_turn_tail_injection_with_memories(
        None,
        None,
        Some(&ws),
        7,
        "cargo locked offline workspace commands",
        true,
        Some(preloaded),
    )
    .expect("tail injection expected");
    assert!(
        !tail.contains(".tofu/memory/items/"),
        "must never emit phantom .tofu/memory/items/ path: {tail}"
    );
    assert!(
        tail.contains(".tofu/memory/decisions/dec-proj-1.md"),
        "project decision card should point to real decisions/ path: {tail}"
    );

    let _ = fs::remove_dir_all(&ws);
}
