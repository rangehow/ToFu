use super::*;
use crate::context_ledger::MemoryLedgerStore;

#[test]
fn term_index_stops_reading_fields_when_both_buckets_are_full() {
    let identifiers = (0..MAX_TERMS_PER_TEXT)
        .map(|i| format!("symbol_{i:02}"))
        .collect::<Vec<_>>()
        .join(" ");
    let fields = [identifiers.as_str(), "甲乙丙丁戊己庚辛壬癸子丑寅"];
    let expected = tokenize(&fields.join(" "));
    assert_eq!(expected.len(), MAX_TERMS_PER_TEXT);
    assert_eq!(
        expected.iter().filter(|term| term.is_ascii()).count(),
        MAX_TERMS_PER_TEXT / 2
    );
    assert!(expected.contains(&"丑寅".to_owned()));
    let parts = fields.into_iter().chain(std::iter::once_with(|| {
        panic!("later tool arguments cannot affect the term index")
    }));
    assert_eq!(tokenize_parts(parts), expected);
}

#[test]
fn term_index_keeps_field_boundaries_and_reuses_spare_slots() {
    let fields = ["ABC", "def the 甲乙", "丙丁 已经 abc"];
    assert_eq!(
        tokenize_parts(fields.into_iter()),
        ["abc", "def", "丙丁", "甲乙"]
    );

    let longest = "a".repeat(MAX_TERM_BYTES);
    let oversized = "b".repeat(MAX_TERM_BYTES + 1);
    let fields = [
        longest.as_str(),
        oversized.as_str(),
        "甲乙丙丁戊己庚辛壬癸子丑寅卯",
    ];
    let terms = tokenize_parts(fields.into_iter());
    assert!(terms.contains(&longest));
    assert!(!terms.contains(&oversized));
    assert!(terms.contains(&"寅卯".to_owned()));
}

/// Counting wrapper around `MemoryLedgerStore` storing raw JSON bytes
/// natively so `scan_doc_bytes_range` and `read_doc_bytes` never construct
/// intermediate `serde_json::Value` trees.
#[derive(Default)]
struct CountingByteStore {
    inner: MemoryLedgerStore,
    raw_docs: BTreeMap<(String, String), (Vec<u8>, u64)>,
    span_point_reads: usize,
    span_range_scans: usize,
    span_value_scans: usize,
    span_bytes_read: usize,
    term_scans: usize,
    meta_range_scans: usize,
    meta_bytes_read: usize,
    episode_point_reads: usize,
    episode_range_scans: usize,
}

impl LedgerStore for CountingByteStore {
    fn tenant_id_str(&self) -> String {
        self.inner.tenant_id_str()
    }

    fn read_doc(&mut self, namespace: &str, logical_key: &str) -> io::Result<Option<(Value, u64)>> {
        if namespace == SPAN_NAMESPACE {
            self.span_point_reads += 1;
        } else if namespace == EPISODE_NAMESPACE {
            self.episode_point_reads += 1;
        }
        self.inner.read_doc(namespace, logical_key)
    }

    fn read_doc_bytes(
        &mut self,
        namespace: &str,
        logical_key: &str,
    ) -> io::Result<Option<(Vec<u8>, u64)>> {
        let row = self
            .raw_docs
            .get(&(namespace.to_owned(), logical_key.to_owned()));
        if namespace == SPAN_NAMESPACE {
            self.span_point_reads += 1;
            self.span_bytes_read += row.map_or(0, |(bytes, _)| bytes.len());
        } else if namespace == EPISODE_NAMESPACE {
            self.episode_point_reads += 1;
        }
        Ok(row.cloned())
    }

    fn write_doc(
        &mut self,
        namespace: &str,
        logical_key: &str,
        value: &Value,
        updated_at_ms: u64,
    ) -> io::Result<()> {
        let bytes =
            serde_json::to_vec(value).map_err(|_| invalid_data("test write_doc encode failed"))?;
        let key = (namespace.to_owned(), logical_key.to_owned());
        let next_ver = self
            .raw_docs
            .get(&key)
            .map_or(1, |(_, v)| v.saturating_add(1));
        self.raw_docs.insert(key, (bytes, next_ver));
        self.inner
            .write_doc(namespace, logical_key, value, updated_at_ms)
    }

    fn delete_doc(&mut self, namespace: &str, logical_key: &str) -> io::Result<()> {
        self.raw_docs
            .remove(&(namespace.to_owned(), logical_key.to_owned()));
        self.inner.delete_doc(namespace, logical_key)
    }

    fn scan_doc_range(
        &mut self,
        namespace: &str,
        logical_prefix: &str,
        logical_start: Option<&str>,
        logical_end: Option<&str>,
        maximum_bytes: usize,
    ) -> io::Result<Vec<(String, Value)>> {
        if namespace == SPAN_NAMESPACE {
            self.span_value_scans += 1;
        } else if namespace == EPISODE_NAMESPACE {
            self.episode_range_scans += 1;
        }
        self.inner.scan_doc_range(
            namespace,
            logical_prefix,
            logical_start,
            logical_end,
            maximum_bytes,
        )
    }

    fn scan_doc_bytes_range(
        &mut self,
        namespace: &str,
        logical_prefix: &str,
        logical_start: Option<&str>,
        logical_end: Option<&str>,
        maximum_bytes: usize,
    ) -> io::Result<Vec<(String, Vec<u8>)>> {
        if namespace == SPAN_NAMESPACE {
            self.span_range_scans += 1;
        } else if namespace == SPAN_META_NAMESPACE {
            self.meta_range_scans += 1;
        } else if namespace == EPISODE_NAMESPACE {
            self.episode_range_scans += 1;
        }
        let mut out = Vec::new();
        for ((ns, key), (bytes, _)) in &self.raw_docs {
            if ns.as_str() != namespace {
                continue;
            }
            if !logical_prefix.is_empty() && !key.starts_with(logical_prefix) {
                continue;
            }
            if let Some(start) = logical_start {
                if key.as_str() < start {
                    continue;
                }
            }
            if let Some(end) = logical_end {
                if key.as_str() >= end {
                    continue;
                }
            }
            if bytes.len() > maximum_bytes {
                return Err(invalid_input("row exceeds bound"));
            }
            if namespace == SPAN_NAMESPACE {
                self.span_bytes_read += bytes.len();
            } else if namespace == SPAN_META_NAMESPACE {
                self.meta_bytes_read += bytes.len();
            }
            out.push((key.clone(), bytes.clone()));
        }
        Ok(out)
    }

    fn has_any_in_prefix(&mut self, namespace: &str, logical_prefix: &str) -> io::Result<bool> {
        self.inner.has_any_in_prefix(namespace, logical_prefix)
    }

    fn retire_prefix(&mut self, namespace: &str, logical_prefix: &str) -> io::Result<()> {
        self.raw_docs
            .retain(|(ns, k), _| !(ns == namespace && k.starts_with(logical_prefix)));
        self.inner.retire_prefix(namespace, logical_prefix)
    }

    fn put_raw(&mut self, namespace: &str, logical_key: &str, value: &[u8]) -> io::Result<()> {
        self.inner.put_raw(namespace, logical_key, value)
    }

    fn get_raw_exists(&mut self, namespace: &str, logical_key: &str) -> io::Result<bool> {
        self.inner.get_raw_exists(namespace, logical_key)
    }

    fn scan_raw_keys_reverse(
        &mut self,
        namespace: &str,
        logical_prefix: &str,
        limit: usize,
    ) -> io::Result<Vec<String>> {
        if namespace == SPAN_TERM_NAMESPACE {
            self.term_scans += 1;
        }
        self.inner
            .scan_raw_keys_reverse(namespace, logical_prefix, limit)
    }

    fn doc_logical_bytes(&mut self, namespace: &str, logical_key: &str) -> io::Result<Option<u64>> {
        self.inner.doc_logical_bytes(namespace, logical_key)
    }

    fn read_working_facts_doc(&mut self, digest: &str) -> io::Result<Option<Value>> {
        self.inner.read_working_facts_doc(digest)
    }

    fn latest_legacy_compaction_summary(
        &mut self,
        conversation_id: &str,
    ) -> io::Result<Option<String>> {
        self.inner.latest_legacy_compaction_summary(conversation_id)
    }

    fn mirror_episode_archive(&mut self, mirror: LegacyArchiveMirror) -> io::Result<()> {
        self.inner.mirror_episode_archive(mirror)
    }

    fn delete_ledger_archive_mirrors(
        &mut self,
        conversation_id: &str,
        archive_ids: &BTreeSet<String>,
    ) -> io::Result<u64> {
        self.inner
            .delete_ledger_archive_mirrors(conversation_id, archive_ids)
    }
}

fn rollup_owner() -> LedgerOwner {
    LedgerOwner {
        owner_user_id: 7,
        conversation_id: "rollup".into(),
        frame_id: FrameId(0),
    }
}

fn rollup_seal(first: u64, last: u64) -> LedgerOp {
    LedgerOp::SealEra(SealEraRequest {
        owner: rollup_owner(),
        expected_prev_era_covered_ep: first - 1,
        covered_episode_range: (first, last),
        fallback_deterministic: true,
        era_payload: None,
        created_at_ms: 2,
    })
}

#[test]
fn episode_ranges_use_one_scan_per_slice_seal_and_incremental_snapshot() {
    let mut store = CountingByteStore::default();
    let owner = rollup_owner();
    let prefix = frame_prefix(&owner.conversation_id, owner.frame_id).unwrap();
    let batch = ERA_ROLLUP_BATCH_SIZE;
    let mut meta = FrameMeta::new(owner.frame_id, None);
    meta.latest_episode_id = batch + 128;
    meta.latest_sealed_seq = meta.latest_episode_id;
    store_meta(&mut store, &owner, &meta, 1).unwrap();
    let mut expected = Vec::new();
    for id in (1..=batch).chain([batch + 1, meta.latest_episode_id]) {
        let mut episode = synthesize_deterministic_episode(id, owner.frame_id, (id, id), &[]);
        episode.unresolved_threads.push(format!("failure {id}"));
        let value = json!(episode);
        store
            .write_doc(EPISODE_NAMESPACE, &format!("{prefix}{id:016x}"), &value, 1)
            .unwrap();
        expected.push(value);
    }
    let load = |kind| {
        LedgerOp::LoadSlice(LoadSliceRequest {
            owner: owner.clone(),
            kind,
        })
    };
    let slice = load(LoadSliceKind::EraEpisodes {
        episode_start: 1,
        episode_end: batch,
    })
    .execute_on(&mut store)
    .unwrap();
    assert_eq!(slice["episodes"], json!(&expected[..batch as usize]));
    let seal = rollup_seal(1, batch).execute_on(&mut store).unwrap();
    assert_eq!(seal["covered_episode_end"], batch);
    assert_eq!(
        (store.episode_point_reads, store.episode_range_scans),
        (0, 2)
    );
    let snapshot = load(LoadSliceKind::ArchiveSnapshot {
        after_episode_id: batch,
        after_era_id: 1,
    })
    .execute_on(&mut store)
    .unwrap();
    assert_eq!(snapshot["episodes"], json!(&expected[batch as usize..]));
    assert_eq!(
        (store.episode_point_reads, store.episode_range_scans),
        (0, 3)
    );
}

#[test]
fn episode_range_preserves_seal_conflicts_before_later_decode_errors() {
    let mut store = MemoryLedgerStore::default();
    let owner = rollup_owner();
    let prefix = frame_prefix(&owner.conversation_id, owner.frame_id).unwrap();
    let mut meta = FrameMeta::new(owner.frame_id, None);
    let (first, last) = (u64::MAX - 2, u64::MAX);
    meta.latest_era_covered_ep = first - 1;
    meta.latest_episode_id = last;
    meta.latest_sealed_seq = last;
    store_meta(&mut store, &owner, &meta, 1).unwrap();
    let episode = synthesize_deterministic_episode(first, owner.frame_id, (first, first), &[]);
    let key = |id: u64| format!("{prefix}{id:016x}");
    store
        .write_doc(EPISODE_NAMESPACE, &key(first), &json!(episode), 1)
        .unwrap();
    store
        .write_doc(EPISODE_NAMESPACE, &key(last), &json!({}), 1)
        .unwrap();
    let seal = rollup_seal(first, last);
    assert_eq!(
        seal.execute_on(&mut store).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(load_meta(&mut store, &owner).unwrap(), meta);
    assert_eq!(
        read_episode_range(&mut store, &owner, (first, last))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn passive_recall_skips_index_and_blobs_until_a_group_precedes_l0() {
    let mut store = CountingByteStore::default();
    let execute = |op, mut payload: Value, store: &mut CountingByteStore| {
        payload["conversation_id"] = json!("passive-recall");
        payload["owner_user_id"] = json!(7);
        payload["b_hist_tokens"] = json!(120_000);
        parse(op, payload.as_object().unwrap(), 7)
            .unwrap()
            .unwrap()
            .execute_on(store)
            .unwrap()
    };
    let append = "turn.ledger.append_group";
    let seed = execute(
        append,
        json!({"spans": [
            {"role": "assistant", "tool_calls": [{"id": "a", "name": "run_command"}]},
            {"role": "tool_result", "tool_call_id": "a", "tool_name": "run_command",
             "is_error": true, "content_text": format!("error: missing crate\n{}\nexit 101", ".".repeat(1 << 20))}
        ]}),
        &mut store,
    );
    assert_eq!(seed["saved_l0_start_group"], 1);
    let query = json!({"spans": [
        {"role": "user", "content_text": "Explain the missing crate error",
         "l0_recalled_attachment": "stale"}
    ]});
    let live = execute(append, query.clone(), &mut store);
    assert_eq!(live["has_recalled_attachment"], false);
    assert_eq!(
        (
            store.term_scans,
            store.span_point_reads,
            store.span_bytes_read
        ),
        (0, 0, 0)
    );

    // The skipped lookup must not suppress indexing for later recall.
    execute(
        "turn.frame.fold",
        json!({"op": "settle_cold_resume"}),
        &mut store,
    );
    let resumed = execute(append, query, &mut store);
    assert_eq!(resumed["has_recalled_attachment"], true);
    let view = execute("turn.ledger.compile_view", json!({}), &mut store);
    let last = view["messages"].as_array().unwrap().last().unwrap();
    let content = last["content"].as_str().unwrap();
    assert!(content.contains("[seq=2] error: missing crate"));
    assert!(content.contains("[seq=3] Explain the missing crate error"));
    assert!(!content.contains("stale"));
}

#[test]
fn episode_seals_read_active_metadata_once_and_mirror_only_covered_spans() {
    let mut store = CountingByteStore::default();
    let execute = |op, payload: Value, store: &mut CountingByteStore| {
        parse(op, payload.as_object().unwrap(), 7)
            .unwrap()
            .unwrap()
            .execute_on(store)
            .unwrap()
    };
    for round in 1..=3 {
        execute(
            "turn.ledger.append_group",
            json!({
                "conversation_id": "seals", "owner_user_id": 7, "b_hist_tokens": 120_000,
                "spans": [
                    {"role": "assistant", "content_text": format!("Round {round}")},
                    {"role": "tool_result", "tool_call_id": format!("run-{round}"),
                     "tool_name": "run_command", "is_error": true,
                     "content_text": format!("error: round {round}\n{}\nexit 101", ".".repeat(8192))}
                ]
            }),
            &mut store,
        );
    }
    let active_bytes: usize = store
        .raw_docs
        .iter()
        .filter(|((ns, _), _)| ns == SPAN_META_NAMESPACE)
        .map(|(_, (bytes, _))| bytes.len())
        .sum();
    store.meta_range_scans = 0;
    store.meta_bytes_read = 0;
    // The second seal has both an earlier staged episode and a later live group.
    for (round, start, end) in [(1, 1, 2), (2, 3, 4)] {
        let result = execute(
            "turn.compaction.seal_episode",
            json!({
                "conversation_id": "seals", "owner_user_id": 7, "b_hist_tokens": 120_000,
                "expected_prev_sealed_seq": start - 1, "covered_seq_range": [start, end],
                "fallback_deterministic": round == 2,
                "episode_payload": {"schema_version": "tofu.episode-seal/v1",
                    "covered_seq_start": start, "covered_seq_end": end, "objective_narrative": "First"}
            }),
            &mut store,
        );
        assert_eq!(result["projected_sealed_seq"], 0);
        let mirror = store
            .inner
            .archive_mirrors()
            .values()
            .find(|mirror| mirror.round_num == round)
            .unwrap();
        let messages: Value = serde_json::from_slice(&mirror.messages_json).unwrap();
        let receipt: Value = serde_json::from_slice(&mirror.receipt_json).unwrap();
        assert_eq!(messages, json!([]));
        assert!(mirror.tokens_before > 0);
        assert_eq!(mirror.msgs_before, 2);
        assert_eq!(mirror.msgs_after, 1);
        assert_eq!(receipt["covered_seq_range"], json!([start, end]));
        assert_eq!(receipt["itemCounts"]["foldedToolRounds"], 1);
        assert_eq!(
            store.span_bytes_read, 0,
            "seal mirror never reads raw spans when L1 previews suffice"
        );
        if round == 2 {
            let thread = receipt["ledgerEpisode"]["unresolvedThreads"][0]
                .as_str()
                .unwrap();
            assert!(thread.contains("error: round 2") && thread.contains("exit 101"));
        }
    }
    assert_eq!(
        (store.meta_range_scans, store.meta_bytes_read),
        (2, 2 * active_bytes)
    );
}

#[test]
fn emergency_seal_matches_raw_episode_without_loading_the_tool_log() {
    let mut store = CountingByteStore::default();
    let append = |budget, spans| {
        let payload = json!({
            "conversation_id": "emergency", "owner_user_id": 7,
            "b_hist_tokens": budget, "spans": spans
        });
        parse("turn.ledger.append_group", payload.as_object().unwrap(), 7)
            .unwrap()
            .unwrap()
    };
    let seed = append(
        120_000,
        json!([
            {"role": "user", "content_text": "Check the failing build"},
            {"role": "assistant", "tool_calls": [{"id": "a", "name": "run_command",
                "arguments_json": r#"{"command":"cargo check"}"#}]},
            {"role": "tool_result", "tool_call_id": "a", "tool_name": "run_command",
             "is_error": true, "content_text": format!("error: missing src/lib.rs\n{}\nexit 101", ".".repeat(1 << 20))}
        ]),
    );
    seed.execute_on(&mut store).unwrap();
    let LedgerOp::AppendGroup(request) = seed else {
        unreachable!()
    };
    let owner = request.owner;
    let raw = scan_spans_range(&mut store, &owner, 1, 3).unwrap();
    let expected = synthesize_deterministic_episode(1, owner.frame_id, (1, 3), &raw);
    assert!(expected.objective_narrative.contains("cargo check"));
    assert!(expected.unresolved_threads[0].contains("exit 101"));
    assert!(store.span_bytes_read > 1 << 20);
    store.span_bytes_read = 0;

    // Short, irreducible spans push the previous group over the hard watermark.
    let latest = vec![json!({"role": "assistant", "content_text": "界".repeat(650)}); 4];
    let result = append(4096, Value::Array(latest))
        .execute_on(&mut store)
        .unwrap();
    assert_eq!(result["sync_fallback_episode_ranges"], json!([[1, 3]]));
    assert_eq!(
        read_episode_range(&mut store, &owner, (1, 1)).unwrap(),
        vec![expected]
    );
    assert_eq!(store.span_bytes_read, 0);
}

#[test]
fn fallback_spans_scan_only_gaps_and_propagate_required_row_errors() {
    let mut store = CountingByteStore::default();
    let payload = json!({
        "conversation_id": "mixed-seal", "owner_user_id": 7, "b_hist_tokens": 120_000,
        "spans": [
            {"role": "user", "content_text": "Check status"},
            {"role": "assistant", "tool_calls": [{"id": "a", "name": "git_status"}]},
            {"role": "tool_result", "tool_call_id": "a", "tool_name": "git_status",
             "content_text": "modified src/main.rs\n".repeat(1024)},
            {"role": "assistant", "content_text": "One modified file"}
        ]
    });
    let payload = payload.as_object().unwrap();
    parse("turn.ledger.append_group", payload, 7)
        .unwrap()
        .unwrap()
        .execute_on(&mut store)
        .unwrap();
    let owner = owner_from_payload(payload, 7).unwrap();
    let meta = load_meta(&mut store, &owner).unwrap();
    let mut active = read_active_spans(&mut store, &owner, &meta).unwrap();
    // A legacy raw-only span and an absent preview share the first scan.
    // The final span needs a second scan after the inline tool receipt.
    active.metas.remove(0);
    active.metas[0].l1_preview = None;
    active.metas[2].l1_preview = None;
    let spans = active.fallback_spans(&mut store, &owner, (1, 4)).unwrap();
    assert_eq!(store.span_range_scans, 2);
    assert_eq!(spans[0].content_text, "Check status");
    assert_eq!(spans[1].tool_calls[0].name, "git_status");
    assert!(spans[2].content_text.is_empty() && spans[2].l1_stub_text.contains("src/main.rs"));
    assert_eq!(spans[3].content_text, "One modified file");

    let key = span_key(&owner.conversation_id, owner.frame_id, 4).unwrap();
    store
        .write_doc(SPAN_NAMESPACE, &key, &json!({}), 2)
        .unwrap();
    let err = active
        .fallback_spans(&mut store, &owner, (1, 4))
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn compile_view_skips_inline_failure_blob_between_verbatim_spans() {
    let mut store = CountingByteStore::default();
    let payload = json!({
        "conversation_id": "mixed-spans", "owner_user_id": 7, "created_at_ms": 1,
        "b_hist_tokens": 120_000,
        "spans": [
            {"role": "user", "content_text": "Run tests and inspect status"},
            {"role": "assistant", "reasoning_blocks": [{"signature": "signed"}],
             "tool_calls": [{"id": "a", "name": "run_command"}, {"id": "b", "name": "git_status"}]},
            {"role": "tool_result", "tool_call_id": "a", "tool_name": "run_command",
             "is_error": true, "content_text": format!("error: missing crate\n{}\nexit 101", ".".repeat(1 << 20))},
            {"role": "tool_result", "tool_call_id": "b", "tool_name": "git_status", "content_text": "clean"}
        ]
    });
    let Some(LedgerOp::AppendGroup(request)) =
        parse("turn.ledger.append_group", payload.as_object().unwrap(), 7).unwrap()
    else {
        panic!("expected append_group");
    };
    let owner = request.owner.clone();
    LedgerOp::AppendGroup(request)
        .execute_on(&mut store)
        .unwrap();
    let meta = load_meta(&mut store, &owner).unwrap();
    assert!(meta.forced_stub_seqs.contains(&3));

    // Compare the entire wire view (including signatures and receipt) to
    // rendering from all four raw spans, but charge only spans 1, 2 and 4.
    store.span_bytes_read = 0;
    let all = scan_spans_range(&mut store, &owner, 1, 4).unwrap();
    let expected = compile_view_readonly(
        "",
        CompileMode::Normal,
        &meta,
        &RuleBoard::default(),
        &[],
        &[],
        &all,
    );
    let key = span_key(&owner.conversation_id, owner.frame_id, 3).unwrap();
    let required_bytes =
        store.span_bytes_read - store.raw_docs[&(SPAN_NAMESPACE.into(), key)].0.len();

    store.span_bytes_read = 0;
    store.span_range_scans = 0;
    let compile = LedgerOp::CompileView(CompileViewRequest {
        owner,
        mode: CompileMode::Normal,
        system_prompt: String::new(),
    });
    let compiled = compile.execute_on(&mut store).unwrap();
    assert_eq!(compiled["messages"], json!(expected.messages));
    assert_eq!(store.span_bytes_read, required_bytes);
    assert_eq!(store.span_range_scans, 2);

    // A corrupt required row in the second range must still fail the view.
    let last = span_key("mixed-spans", FrameId(0), 4).unwrap();
    store
        .write_doc(SPAN_NAMESPACE, &last, &json!({}), 2)
        .unwrap();
    assert_eq!(
        compile.execute_on(&mut store).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn compile_view_uses_single_contiguous_typed_span_scan_and_stable_watermark() {
    let mut store = CountingByteStore::default();
    let owner_id = 7u64;
    let conv = "conv-scan-n-to-1";

    // Seed 1 user turn + 10 tool rounds (21 spans total).
    let seed_payload = json!({
        "owner_user_id": owner_id,
        "conversation_id": conv,
        "frame_id": 0,
        "b_hist_tokens": 120_000,
        "spans": [
            {"role": "user", "content_text": "Investigate 10 files"}
        ]
    });
    let r0 = parse(
        "turn.ledger.append_group",
        seed_payload.as_object().unwrap(),
        owner_id,
    )
    .unwrap()
    .unwrap()
    .execute_on(&mut store)
    .unwrap();
    let gen0 = r0["ledger_generation"].as_u64().unwrap();
    let sealed0 = r0["sealed_count"].as_u64().unwrap();
    let wm0 = r0["active_watermark"].as_u64().unwrap();
    assert_eq!(sealed0, 0);
    assert_eq!(wm0, 1);

    for round in 1..=10u32 {
        let payload = json!({
            "owner_user_id": owner_id,
            "conversation_id": conv,
            "frame_id": 0,
            "b_hist_tokens": 120_000,
            "spans": [
                {
                    "role": "assistant",
                    "content_text": format!("round {round}"),
                    "tool_calls": [{
                        "id": format!("call-{round}"),
                        "name": "read_file",
                        "arguments_json": format!("{{\"path\":\"src/f{round}.rs\"}}")
                    }]
                },
                {
                    "role": "tool_result",
                    "tool_call_id": format!("call-{round}"),
                    "tool_name": "read_file",
                    "tool_arguments_json": format!("{{\"path\":\"src/f{round}.rs\"}}"),
                    "content_text": format!("body of f{round}.rs"),
                    "is_error": false
                }
            ]
        });
        let reply = parse(
            "turn.ledger.append_group",
            payload.as_object().unwrap(),
            owner_id,
        )
        .unwrap()
        .unwrap()
        .execute_on(&mut store)
        .unwrap();
        assert_eq!(
            reply["ledger_generation"].as_u64().unwrap(),
            gen0,
            "normal disjoint tool round {round} must preserve ledger_generation"
        );
        assert_eq!(reply["sealed_count"].as_u64().unwrap(), sealed0);
        assert_eq!(reply["active_watermark"].as_u64().unwrap(), wm0);
        assert_eq!(reply["has_recalled_attachment"].as_bool(), Some(false));
    }

    // Compile view across all 21 active L0 spans: MUST perform 0 point reads
    // and exactly 1 contiguous typed byte-range scan (N -> 1)!
    store.span_point_reads = 0;
    store.span_range_scans = 0;
    store.span_value_scans = 0;
    let compile_payload = json!({
        "owner_user_id": owner_id,
        "conversation_id": conv,
        "frame_id": 0,
        "mode": "normal"
    });
    let compiled = parse(
        "turn.ledger.compile_view",
        compile_payload.as_object().unwrap(),
        owner_id,
    )
    .unwrap()
    .unwrap()
    .execute_on(&mut store)
    .unwrap();

    assert_eq!(
        store.span_point_reads, 0,
        "multi-span compile_view must eliminate N+1 read_span point lookups"
    );
    assert_eq!(
        store.span_range_scans, 1,
        "multi-span compile_view must collapse N span reads into exactly 1 contiguous scan"
    );
    assert_eq!(
        store.span_value_scans, 0,
        "direct serde_json::from_slice must bypass scan_doc_range Value construction"
    );
    assert_eq!(compiled["ledger_generation"].as_u64(), Some(gen0));
    assert_eq!(compiled["sealed_count"].as_u64(), Some(sealed0));
    assert_eq!(compiled["active_watermark"].as_u64(), Some(wm0));
    assert_eq!(compiled["last_span_is_l0"].as_bool(), Some(true));
    // 1 empty system message + 1 user + 20 assistant/tool spans = 22 messages.
    assert_eq!(compiled["messages"].as_array().unwrap().len(), 22);
}

#[test]
fn seal_episode_accepts_first_unsealed_group_across_sequence_gap() {
    let mut store = MemoryLedgerStore::new("gap-tenant");
    let owner = LedgerOwner {
        owner_user_id: 7,
        conversation_id: "conv-seq-gap".into(),
        frame_id: FrameId(0),
    };
    let mut meta = FrameMeta::new(owner.frame_id, None);
    meta.latest_sealed_seq = 2;
    meta.latest_episode_id = 1;
    store_meta(&mut store, &owner, &meta, 1).unwrap();
    store_head(
        &mut store,
        &owner,
        &FrameHead {
            next_seq: 5,
            next_group: 2,
        },
        1,
    )
    .unwrap();

    // Append group starting at seq=5 (leaving a gap at seq 3..=4).
    let append = parse(
        "turn.ledger.append_group",
        json!({
            "owner_user_id": 7,
            "conversation_id": "conv-seq-gap",
            "b_hist_tokens": 120_000,
            "spans": [
                {"role": "user", "content_text": "After gap"},
                {"role": "assistant", "content_text": "Ack"}
            ]
        })
        .as_object()
        .unwrap(),
        7,
    )
    .unwrap()
    .unwrap()
    .execute_on(&mut store)
    .unwrap();
    assert_eq!(append["seq_start"], 5);
    assert_eq!(append["seq_end"], 6);

    // Non-matching start seq (6 instead of first_group.first_seq=5) still returns StaleCasRejected.
    let bad = parse(
        "turn.compaction.seal_episode",
        json!({
            "owner_user_id": 7,
            "conversation_id": "conv-seq-gap",
            "expected_prev_sealed_seq": 2,
            "covered_seq_range": [6, 6],
            "fallback_deterministic": true,
            "b_hist_tokens": 120_000
        })
        .as_object()
        .unwrap(),
        7,
    )
    .unwrap()
    .unwrap()
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(bad.kind(), io::ErrorKind::WouldBlock);

    // Sealing [5, 6] matches first unsealed group and succeeds without livelock.
    let sealed = parse(
        "turn.compaction.seal_episode",
        json!({
            "owner_user_id": 7,
            "conversation_id": "conv-seq-gap",
            "expected_prev_sealed_seq": 2,
            "covered_seq_range": [5, 6],
            "fallback_deterministic": true,
            "b_hist_tokens": 120_000
        })
        .as_object()
        .unwrap(),
        7,
    )
    .unwrap()
    .unwrap()
    .execute_on(&mut store)
    .unwrap();
    assert_eq!(sealed["episode_id"], 2);
    assert_eq!(sealed["sealed_seq"], 6);
}

#[test]
fn load_slice_checked_rejects_stale_watermarks_before_scanning() {
    let mut store = CountingByteStore::default();
    let owner = LedgerOwner {
        owner_user_id: 7,
        conversation_id: "conv-load-stale".into(),
        frame_id: FrameId(0),
    };
    let mut meta = FrameMeta::new(owner.frame_id, None);
    meta.latest_sealed_seq = 10;
    meta.latest_era_covered_ep = 16;
    store_meta(&mut store, &owner, &meta, 1).unwrap();

    let ep_err = parse(
        "turn.compaction.load_slice",
        json!({
            "owner_user_id": 7,
            "conversation_id": "conv-load-stale",
            "kind": "episode_spans",
            "seq_start": 1,
            "seq_end": 5,
            "expected_prev_sealed_seq": 0
        })
        .as_object()
        .unwrap(),
        7,
    )
    .unwrap()
    .unwrap()
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(ep_err.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(store.meta_range_scans, 0);

    let era_err = parse(
        "turn.compaction.load_slice",
        json!({
            "owner_user_id": 7,
            "conversation_id": "conv-load-stale",
            "kind": "era_episodes",
            "episode_start": 1,
            "episode_end": 16,
            "expected_prev_era_covered_ep": 0
        })
        .as_object()
        .unwrap(),
        7,
    )
    .unwrap()
    .unwrap()
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(era_err.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(store.episode_range_scans, 0);
}

#[test]
fn span_meta_serialized_bound_prevents_frame_bricking() {
    let mut store = MemoryLedgerStore::new("meta-bound");
    // 3000 quotes/newlines/control chars expand 2x-6x in JSON, plus 80 tool calls.
    let nasty_text = "\"\n\u{0001}\"".repeat(1000);
    let tool_calls: Vec<Value> = (0..80)
        .map(|i| {
            json!({
                "id": format!("call_{i:03}_quoted"),
                "name": "run_command",
                "arguments_json": format!("{{\"cmd\":\"{}\"}}", "\\\"\\n".repeat(4))
            })
        })
        .collect();
    parse(
        "turn.ledger.append_group",
        json!({
            "owner_user_id": 7,
            "conversation_id": "conv-meta-bound",
            "b_hist_tokens": 120_000,
            "spans": [
                {"role": "user", "content_text": "go"},
                {
                    "role": "assistant",
                    "content_text": nasty_text,
                    "tool_calls": tool_calls
                }
            ]
        })
        .as_object()
        .unwrap(),
        7,
    )
    .unwrap()
    .unwrap()
    .execute_on(&mut store)
    .unwrap();

    // Must remain readable via read_span_metas_range (which enforces SPAN_META_MAX_BYTES)
    // and compile_view cleanly!
    let owner = LedgerOwner {
        owner_user_id: 7,
        conversation_id: "conv-meta-bound".into(),
        frame_id: FrameId(0),
    };
    let metas = read_span_metas_range(&mut store, &owner, 1, 2).unwrap();
    assert_eq!(metas.len(), 2);
    for meta in &metas {
        assert!(serde_json::to_vec(meta).unwrap().len() <= SPAN_META_MAX_BYTES);
    }
    let view = parse(
        "turn.ledger.compile_view",
        json!({
            "owner_user_id": 7,
            "conversation_id": "conv-meta-bound",
            "mode": "normal"
        })
        .as_object()
        .unwrap(),
        7,
    )
    .unwrap()
    .unwrap()
    .execute_on(&mut store)
    .unwrap();
    assert_eq!(view["messages"].as_array().unwrap().len(), 3);
}

#[test]
fn large_frame_meta_over_4096_bytes_does_not_brick_enter_or_slim() {
    let mut store = MemoryLedgerStore::new("large-meta");
    let owner = LedgerOwner {
        owner_user_id: 7,
        conversation_id: "conv-large-meta".into(),
        frame_id: FrameId(0),
    };
    let mut meta = FrameMeta::new(owner.frame_id, None);
    for seq in 1..=600u64 {
        meta.pinned_tombstones.insert(seq, seq + 1000);
    }
    assert!(serde_json::to_vec(&meta).unwrap().len() > 4096);
    store_meta(&mut store, &owner, &meta, 1).unwrap();

    let child = next_child_frame(&mut store, "conv-large-meta").unwrap();
    assert_eq!(child, FrameId(1));

    let report = slim_conversation_ledger(&mut store, 1, 7, "conv-large-meta", 2, true).unwrap();
    assert_eq!(report.frames_scanned, 1);
}

#[test]
fn settle_cold_resume_does_not_resurrect_sealed_tombstones() {
    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.projected_sealed_seq = 0;
    meta.latest_sealed_seq = 2;
    let groups = vec![
        TurnGroupSummary {
            group_id: TurnGroupId(1),
            first_seq: 1,
            last_seq: 2,
            spans: vec![
                SpanHeader {
                    seq_no: 1,
                    role: SpanRoleKind::ToolResult,
                    lineage_key: LineageKey::FileFullRead {
                        normalized_path: "src/a.rs".into(),
                    },
                    raw_token_cost: 500,
                    l1_token_cost: 120,
                },
                SpanHeader {
                    seq_no: 2,
                    role: SpanRoleKind::ToolResult,
                    lineage_key: LineageKey::FileFullRead {
                        normalized_path: "src/a.rs".into(),
                    },
                    raw_token_cost: 500,
                    l1_token_cost: 120,
                },
            ],
        },
        TurnGroupSummary {
            group_id: TurnGroupId(2),
            first_seq: 3,
            last_seq: 3,
            spans: vec![SpanHeader {
                seq_no: 3,
                role: SpanRoleKind::ToolResult,
                lineage_key: LineageKey::FileFullRead {
                    normalized_path: "src/a.rs".into(),
                },
                raw_token_cost: 500,
                l1_token_cost: 120,
            }],
        },
    ];
    settle_cold_resume_meta(
        &mut meta,
        &RuleBoard::default(),
        &groups,
        10_000,
        |_| ArchiveTokenBreakdown::default(),
        |_| None,
    );
    assert!(
        meta.pinned_tombstones.keys().all(|&seq| seq > 2),
        "sealed seqs <= 2 must not be resurrected in pinned_tombstones: {:?}",
        meta.pinned_tombstones
    );
}

#[test]
fn tokens_image_size_utf8_vp8l_jpeg_and_anchor_rust_edit_file() {
    use base64::Engine as _;
    // Multibyte UTF-8 inside base64 data URL must never panic.
    let utf8_url = "data:image/png;base64,你好世界🚀🔥🎉";
    assert_eq!(crate::tokens::data_url_image_size(utf8_url), None);

    // Minimal 25-byte VP8L header (width=32, height=16 => bits = 31 | (15 << 14)).
    let mut vp8l = vec![0u8; 25];
    vp8l[..4].copy_from_slice(b"RIFF");
    vp8l[8..16].copy_from_slice(b"WEBPVP8L");
    let bits: u32 = 31 | (15 << 14);
    vp8l[21..25].copy_from_slice(&bits.to_le_bytes());
    let vp8l_url = format!(
        "data:image/webp;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&vp8l)
    );
    assert_eq!(
        crate::tokens::data_url_image_size(&vp8l_url),
        Some((32, 16))
    );

    // Crafted JPEG with long 0xFF fill run terminates quickly and parses SOF0.
    let mut jpg = vec![0xFF, 0xD8];
    jpg.extend(std::iter::repeat_n(0xFFu8, 1024));
    jpg.extend_from_slice(&[0xC0, 0x00, 0x0B, 0x08, 0x00, 0x40, 0x00, 0x80]);
    let jpg_url = format!(
        "data:image/jpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&jpg)
    );
    assert_eq!(
        crate::tokens::data_url_image_size(&jpg_url),
        Some((128, 64))
    );

    // Rust edit_file output recognized by anchor::result_indicates_success.
    assert!(crate::anchor::result_indicates_success(
        "edit_file",
        "Edited src/lib.rs (1 replacement)"
    ));
}
