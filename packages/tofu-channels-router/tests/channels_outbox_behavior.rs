//! Behavioral contracts for the channel outbox state machine, UTF-8 line-aware chunking,
//! policy admission, attachment bindings, part/chunk reconciliation, and execution planning.

use serde_json::{json, Value};
use tofu_channels_router::channels;
use tofu_channels_router::RpcError;

fn call(op: &str, payload: &Value) -> Result<Value, RpcError> {
    channels::dispatch(op, payload)
}

fn assert_chan_err(err: RpcError, expected_code: &str, needle: &str) {
    assert_eq!(err.error_type, "ChannelError", "err={err:?}");
    assert_eq!(err.code(), Some(expected_code), "err={err:?}");
    assert!(
        err.message.contains(needle),
        "expected message containing {needle:?}, got {:?}",
        err.message
    );
}

fn enabled_dx_account() -> Value {
    json!({
        "enabled": true,
        "identity": {"uid": "owner-1"},
        "commandChat": "dx:uid:999",
    })
}

fn enabled_wechat_account() -> Value {
    json!({
        "enabled": true,
        "appId": "wx-app-1",
        "identity": {"uid": "wx-owner"},
        "credential": {"name": "cred-1"},
        "apiBaseUrl": "https://ilink.test",
        "commandChat": "wechat:uid:cmd1",
    })
}

#[test]
fn markers_utf8_chunking_bridge_checks_and_deferral_classification() {
    // Part markers roundtrip; non-numeric suffix returns index=null.
    let pm = call(
        "channels.outbox.part_marker",
        &json!({"item_id": "ob-1", "index": 3}),
    )
    .expect("part_marker");
    assert_eq!(pm["marker"], json!("ob-1/3"));
    assert_eq!(
        call("channels.outbox.split_marker", &json!({"marker": "ob-1/3"})).expect("split"),
        json!({"item_id": "ob-1", "index": 3})
    );
    assert_eq!(
        call(
            "channels.outbox.split_marker",
            &json!({"marker": "ob-1/t0"})
        )
        .expect("split chunk"),
        json!({"item_id": "ob-1", "index": null})
    );
    assert_eq!(
        call(
            "channels.outbox.split_marker",
            &json!({"marker": "ob-plain"})
        )
        .expect("split plain"),
        json!({"item_id": "ob-plain", "index": null})
    );

    // UTF-8 byte-bounded chunking respects line breaks (\r\n, \n, \u{2028}) and multi-byte char boundaries.
    let text = "你好世界\r\n第二行🚀测试内容\u{2028}尾行";
    let ends_res = call(
        "channels.outbox.chunk_ends",
        &json!({"text": text, "limit": 12}),
    )
    .expect("chunk_ends");
    let ends: Vec<usize> = ends_res["ends"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap() as usize)
        .collect();
    let chunks_val: Vec<Value> = ends.iter().map(|&e| json!({"end": e})).collect();
    let mut rebuilt = String::new();
    for idx in 0..chunks_val.len() {
        let piece = call(
            "channels.outbox.chunk_text",
            &json!({"text": text, "chunks": chunks_val, "index": idx}),
        )
        .expect("chunk_text")["text"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            piece.len() <= 12,
            "chunk {idx} exceeded 12 UTF-8 bytes: {piece:?}"
        );
        rebuilt.push_str(&piece);
    }
    assert_eq!(rebuilt, text);

    // Empty text produces a single zero end offset.
    assert_eq!(
        call(
            "channels.outbox.chunk_ends",
            &json!({"text": "", "limit": 16})
        )
        .unwrap()["ends"],
        json!([0])
    );

    // Limit smaller than one 4-byte emoji fails closed with ValueError.
    let too_small = call(
        "channels.outbox.chunk_ends",
        &json!({"text": "🚀", "limit": 3}),
    )
    .unwrap_err();
    assert_eq!(too_small.error_type, "ValueError");
    assert!(too_small.message.contains("cannot hold one character"));

    // Bridge checks.
    assert_eq!(
        call(
            "channels.outbox.require_bridge",
            &json!({"state": "running", "channel": "wechat"})
        )
        .expect("running bridge"),
        json!({"state": "running"})
    );
    assert_chan_err(
        call(
            "channels.outbox.require_bridge",
            &json!({"state": "not_hosted", "channel": "wechat"}),
        )
        .unwrap_err(),
        "channel_bridge_not_hosted",
        "no running message bridge",
    );
    assert_chan_err(
        call(
            "channels.outbox.require_bridge",
            &json!({"state": "unknown", "channel": "dx"}),
        )
        .unwrap_err(),
        "channel_bridge_unverified",
        "cannot verify a live",
    );

    // Deferral classification.
    assert_eq!(
        call("channels.outbox.deferral", &json!({"result": {"ok": true}})).unwrap(),
        json!({"deferred": false})
    );
    assert_eq!(
        call(
            "channels.outbox.deferral",
            &json!({"result": {"ok": false, "error": {"code": "rate_limited"}, "retryAfterMs": 5000}})
        )
        .unwrap(),
        json!({"deferred": true, "code": "rate_limited", "retry_after_ms": 5000})
    );
    assert_eq!(
        call(
            "channels.outbox.deferral",
            &json!({"result": {"ok": false, "error": {"code": "not_connected"}, "retryAfterMs": true}})
        )
        .unwrap(),
        json!({"deferred": true, "code": "not_connected", "retry_after_ms": null})
    );
    assert_eq!(
        call(
            "channels.outbox.deferral",
            &json!({"result": {"ok": false, "error": {"code": "invalid_input"}}})
        )
        .unwrap(),
        json!({"deferred": false})
    );
}

#[test]
fn prepare_enqueue_admission_policy_build_record_and_idempotency_enforcement() {
    let dx_acc = enabled_dx_account();

    // Command chat always queues directly with decided_by="command_chat".
    let cmd_enq = call(
        "channels.outbox.prepare_enqueue",
        &json!({
            "authority": "owner",
            "thread": "dx:uid:999",
            "text": "Status update",
            "idempotency_key": "k-1",
            "account": dx_acc,
            "thread_record": {"replyPolicy": "never"},
            "require_command_chat": true,
        }),
    )
    .expect("command chat bypasses replyPolicy");
    assert_eq!(cmd_enq["command"], json!(true));
    assert_eq!(cmd_enq["state"], json!("queued"));
    assert_eq!(cmd_enq["decided_by"], json!("command_chat"));

    // Non-command thread with require_command_chat=true fails closed.
    assert_chan_err(
        call(
            "channels.outbox.prepare_enqueue",
            &json!({
                "authority": "owner",
                "thread": "dx:uid:100",
                "text": "Hi",
                "idempotency_key": "k-2",
                "account": dx_acc,
                "require_command_chat": true,
            }),
        )
        .unwrap_err(),
        "command_chat_changed",
        "no longer uses this thread as its command chat",
    );

    // replyPolicy=never rejects writes.
    assert_chan_err(
        call(
            "channels.outbox.prepare_enqueue",
            &json!({
                "authority": "owner",
                "thread": "dx:uid:100",
                "text": "Hi",
                "idempotency_key": "k-3",
                "account": dx_acc,
                "thread_record": {"replyPolicy": "never"},
            }),
        )
        .unwrap_err(),
        "reply_policy_never",
        "reply policy never",
    );

    // Third-party authority: outside review refused; notify refused; auto + reply_to in review -> queued/auto_reply; otherwise draft.
    assert_chan_err(
        call(
            "channels.outbox.prepare_enqueue",
            &json!({
                "authority": "third_party",
                "thread": "dx:uid:100",
                "text": "Reply",
                "idempotency_key": "k-4",
                "account": dx_acc,
                "thread_record": {"replyPolicy": "auto"},
                "review": ["dx:uid:200/1"],
            }),
        )
        .unwrap_err(),
        "outside_review",
        "is not under review",
    );

    assert_chan_err(
        call(
            "channels.outbox.prepare_enqueue",
            &json!({
                "authority": "third_party",
                "thread": "dx:uid:100",
                "text": "Reply",
                "idempotency_key": "k-5",
                "account": dx_acc,
                "thread_record": {"replyPolicy": "notify"},
                "review": ["dx:uid:100/1"],
            }),
        )
        .unwrap_err(),
        "reply_policy_notify",
        "notify-only",
    );

    let tp_auto = call(
        "channels.outbox.prepare_enqueue",
        &json!({
            "authority": "third_party",
            "thread": "dx:uid:100",
            "text": "Auto reply",
            "idempotency_key": "k-6",
            "account": dx_acc,
            "thread_record": {"replyPolicy": "auto"},
            "review": ["dx:uid:100/1"],
            "reply_to": "dx:uid:100/1",
            "needs_approval": false,
        }),
    )
    .expect("third_party auto reply in review");
    assert_eq!(tp_auto["state"], json!("queued"));
    assert_eq!(tp_auto["decided_by"], json!("auto_reply"));
    assert_eq!(tp_auto["reply_external"], json!("1"));

    let tp_draft = call(
        "channels.outbox.prepare_enqueue",
        &json!({
            "authority": "third_party",
            "thread": "dx:uid:100",
            "text": "Draft reply",
            "idempotency_key": "k-7",
            "account": dx_acc,
            "thread_record": {"replyPolicy": "auto"},
            "review": ["dx:uid:100/1"],
            "needs_approval": true,
        }),
    )
    .expect("third_party needs_approval -> draft");
    assert_eq!(tp_draft["state"], json!("draft"));

    // Cross-thread reply_to, WeChat group attachments, empty text, disabled account, bad authority.
    assert_chan_err(
        call(
            "channels.outbox.prepare_enqueue",
            &json!({
                "authority": "owner",
                "thread": "dx:uid:100",
                "text": "Reply",
                "idempotency_key": "k-8",
                "account": dx_acc,
                "reply_to": "dx:uid:200/1",
            }),
        )
        .unwrap_err(),
        "invalid_reply_to",
        "same thread",
    );
    let wx_group = call(
        "channels.bots_ids.thread_key",
        &json!({"channel": "wechat", "kind": "gid", "provider_id": "group1"}),
    )
    .expect("wechat group key")["str"]
        .clone();
    assert_chan_err(
        call(
            "channels.outbox.prepare_enqueue",
            &json!({
                "authority": "owner",
                "thread": wx_group,
                "text": "File",
                "idempotency_key": "k-9",
                "account": enabled_wechat_account(),
                "attachments": [{"name": "a.pdf", "sha256": "abc"}],
            }),
        )
        .unwrap_err(),
        "unsupported_target",
        "only in private chats",
    );
    assert_chan_err(
        call(
            "channels.outbox.prepare_enqueue",
            &json!({
                "authority": "owner",
                "thread": "dx:uid:100",
                "text": "   ",
                "idempotency_key": "k-10",
                "account": dx_acc,
            }),
        )
        .unwrap_err(),
        "invalid_text",
        "Text must be non-empty",
    );
    assert_chan_err(
        call(
            "channels.outbox.prepare_enqueue",
            &json!({
                "authority": "owner",
                "thread": "dx:uid:100",
                "text": "ok",
                "idempotency_key": "k-11",
                "account": {"enabled": false},
            }),
        )
        .unwrap_err(),
        "account_unavailable",
        "not enabled",
    );
    let bad_auth = call(
        "channels.outbox.prepare_enqueue",
        &json!({"authority": "rogue", "thread": "dx:uid:100", "text": "x", "idempotency_key": "k"}),
    )
    .unwrap_err();
    assert_eq!(bad_auth.error_type, "ValueError");
    assert!(bad_auth.message.contains("unknown outbox authority"));

    // Build enqueue record: non-command chat prepends disclosure label, github degrades attachments, wechat binds account.
    let wx_acc = enabled_wechat_account();
    let wx_uid = call(
        "channels.bots_ids.thread_key",
        &json!({"channel": "wechat", "kind": "uid", "provider_id": "u1"}),
    )
    .expect("wechat uid key")["str"]
        .clone();
    let wx_rec = call(
        "channels.outbox.build_enqueue_record",
        &json!({
            "item_id": "ob-wx-1",
            "thread": wx_uid,
            "text": "Report attached",
            "idempotency_key": "k-wx-1",
            "state": "queued",
            "decided_by": "owner_request",
            "command": false,
            "origin": {"kind": "router_reply", "turnId": "t-1", "conversationId": "c-1"},
            "created_at_ms": 1000,
            "queue_seq": 1,
            "attachments": [{"name": "report.pdf", "kind": "file", "sha256": "deadbeef", "size": 1024}],
            "account": wx_acc,
        }),
    )
    .expect("build wechat record")["record"]
        .clone();
    assert!(wx_rec["text"]
        .as_str()
        .unwrap()
        .ends_with("Report attached"));
    assert_ne!(wx_rec["text"], json!("Report attached")); // disclosure label added
    assert_eq!(wx_rec["trackPartSubmission"], json!(true));
    assert_eq!(
        wx_rec["attachmentBinding"],
        json!(["wx-app-1", "wx-owner", "cred-1", "https://ilink.test"])
    );
    assert_eq!(
        call(
            "channels.outbox.attachment_binding_matches",
            &json!({"account": wx_acc, "record": wx_rec})
        )
        .unwrap()["matches"],
        json!(true)
    );
    let mut rotated_acc = wx_acc.clone();
    rotated_acc["credential"]["name"] = json!("cred-2");
    assert_eq!(
        call(
            "channels.outbox.attachment_binding_matches",
            &json!({"account": rotated_acc, "record": wx_rec})
        )
        .unwrap()["matches"],
        json!(false)
    );

    // GitHub degrades attachments into text notes.
    let gh_rec = call(
        "channels.outbox.build_enqueue_record",
        &json!({
            "item_id": "ob-gh-1",
            "thread": "github:org/repo#1",
            "text": "See notes",
            "idempotency_key": "k-gh-1",
            "state": "draft",
            "command": true,
            "created_at_ms": 2000,
            "queue_seq": 2,
            "attachments": [{"name": "deck.pptx", "source": {"kind": "file", "path": "/tmp/deck.pptx"}}],
        }),
    )
    .expect("build github degraded record")["record"]
        .clone();
    assert!(gh_rec["text"].as_str().unwrap().contains("deck.pptx"));
    assert_eq!(gh_rec["degradedAttachments"].as_array().unwrap().len(), 1);

    // Idempotency check accepts identical replay & rejects text/attachment drift.
    assert_eq!(
        call(
            "channels.outbox.check_idempotency",
            &json!({
                "stored": wx_rec,
                "text": "Report attached",
                "attachments": [{"name": "report.pdf", "kind": "file", "sha256": "deadbeef", "size": 1024}],
            })
        )
        .expect("identical replay ok"),
        json!({"ok": true})
    );
    assert_chan_err(
        call(
            "channels.outbox.check_idempotency",
            &json!({
                "stored": wx_rec,
                "text": "Different text",
                "attachments": [{"name": "report.pdf", "kind": "file", "sha256": "deadbeef", "size": 1024}],
            }),
        )
        .unwrap_err(),
        "idempotency_conflict",
        "already used with different content",
    );
}

#[test]
fn state_machine_transitions_enforce_legal_edges_and_reconcile_text_and_chunks() {
    let draft = json!({
        "id": "ob-1",
        "thread": "dx:uid:100",
        "state": "draft",
        "text": "Hello world\nSecond line of message",
        "authoredText": "Hello world\nSecond line of message",
        "queueSeq": 1,
        "attemptAtMs": 0,
        "updatedAtMs": 1000,
    });

    // draft -> queued via approve.
    let approved = call(
        "channels.outbox.transition_approve",
        &json!({"record": draft, "now_ms": 2000, "queue_seq": 5, "by": "owner", "turn_id": "t1"}),
    )
    .expect("approve draft");
    assert_eq!(approved["changed"], json!(true));
    let queued = approved["record"].clone();
    assert_eq!(queued["state"], json!("queued"));
    assert_eq!(queued["queueSeq"], json!(5));
    assert_eq!(queued["decision"]["kind"], json!("approved"));

    // Idempotent approve on already queued -> changed=false; approve on failed -> invalid_state.
    assert_eq!(
        call(
            "channels.outbox.transition_approve",
            &json!({"record": queued})
        )
        .unwrap()["changed"],
        json!(false)
    );
    let mut failed_rec = queued.clone();
    failed_rec["state"] = json!("failed");
    assert_chan_err(
        call(
            "channels.outbox.transition_approve",
            &json!({"record": failed_rec}),
        )
        .unwrap_err(),
        "invalid_state",
        "Only drafts can be approved",
    );

    // queued -> sending via claim.
    let claimed = call(
        "channels.outbox.transition_claim",
        &json!({"record": queued, "now_ms": 3000, "claim": "cl-1"}),
    )
    .expect("claim queued");
    assert_eq!(claimed["changed"], json!(true));
    let sending = claimed["record"].clone();
    assert_eq!(sending["state"], json!("sending"));
    assert_eq!(sending["partClaim"], json!("cl-1"));

    // Discard refuses sending/unknown/sent states, accepts draft/queued/failed.
    assert_chan_err(
        call(
            "channels.outbox.transition_discard",
            &json!({"record": sending}),
        )
        .unwrap_err(),
        "invalid_state",
        "cannot be discarded",
    );
    let discarded = call(
        "channels.outbox.transition_discard",
        &json!({"record": queued, "now_ms": 3100, "by": "owner"}),
    )
    .expect("discard queued");
    assert_eq!(discarded["record"]["state"], json!("discarded"));
    assert_eq!(
        call(
            "channels.outbox.transition_discard",
            &json!({"record": discarded["record"]})
        )
        .unwrap()["changed"],
        json!(false)
    );

    // sending -> queued via defer with retry_after_ms.
    let deferred = call(
        "channels.outbox.transition_defer",
        &json!({"record": sending, "code": "rate_limited", "now_ms": 4000, "retry_after_ms": 1500}),
    )
    .expect("defer sending");
    assert_eq!(deferred["record"]["state"], json!("queued"));
    assert_eq!(deferred["record"]["notBeforeMs"], json!(5500));

    // sending -> sent / failed / unknown via settle_send.
    let sent = call(
        "channels.outbox.transition_settle_send",
        &json!({"record": sending, "result": {"ok": true, "externalId": "ext-1", "clientId": "cid-1"}}),
    )
    .expect("settle sent");
    assert_eq!(sent["record"]["state"], json!("sent"));
    assert_eq!(sent["record"]["externalId"], json!("ext-1"));

    let definite_fail = call(
        "channels.outbox.transition_settle_send",
        &json!({"record": sending, "result": {"ok": false, "error": {"code": "invalid_input", "message": "too long"}}}),
    )
    .expect("settle definite failure");
    assert_eq!(definite_fail["record"]["state"], json!("failed"));
    assert_eq!(definite_fail["record"]["errorDetail"], json!("too long"));

    let unknown = call(
        "channels.outbox.transition_settle_send",
        &json!({"record": sending, "result": {"ok": false, "clientId": "cid-u", "error": {"code": "timeout", "message": "net drop"}}}),
    )
    .expect("settle unknown")["record"]
        .clone();
    assert_eq!(unknown["state"], json!("unknown"));
    assert_eq!(unknown["error"], json!("timeout"));

    // Confirm echo recovers unknown -> sent.
    let echoed = call(
        "channels.outbox.transition_confirm_echo",
        &json!({"record": unknown, "external_id": "ext-echo", "client_id": "cid-u"}),
    )
    .expect("confirm echo");
    assert_eq!(echoed["record"]["state"], json!("sent"));
    assert_eq!(echoed["record"]["externalId"], json!("ext-echo"));

    // Reconcile text: match by client_id -> sent; miss -> re-queued; robotTexts match -> sent with robot_echoes.
    let rec_hit = call(
        "channels.outbox.reconcile_text",
        &json!({
            "record": unknown,
            "owner_uid": "owner-1",
            "now_ms": 5000,
            "history": [{"client_id": "cid-u", "external_id": "ext-hist"}],
        }),
    )
    .expect("reconcile hit");
    assert_eq!(rec_hit["record"]["state"], json!("sent"));
    assert_eq!(rec_hit["record"]["externalId"], json!("ext-hist"));

    let rec_miss = call(
        "channels.outbox.reconcile_text",
        &json!({"record": unknown, "owner_uid": "owner-1", "now_ms": 5000, "history": []}),
    )
    .expect("reconcile miss");
    assert_eq!(rec_miss["record"]["state"], json!("queued"));

    // Robot texts reconciliation & echo match & sent_message lookup.
    let with_rtexts = call(
        "channels.outbox.transition_robot_texts",
        &json!({"record": sending, "texts": ["part-A", "part-B"]}),
    )
    .expect("set robotTexts")["record"]
        .clone();
    assert_eq!(
        call(
            "channels.outbox.robot_echo_match",
            &json!({"text": "part-B", "items": [with_rtexts]})
        )
        .unwrap()["matched"],
        json!(true)
    );
    let r_reconciled = call(
        "channels.outbox.reconcile_text",
        &json!({
            "record": with_rtexts,
            "owner_uid": "owner-1",
            "now_ms": 6000,
            "history": [
                {"sender_id": "bot-1", "text": "part-A", "external_id": "m-1"},
                {"sender_id": "bot-1", "text": "part-B", "external_id": "m-2"},
            ]
        }),
    )
    .expect("robot reconcile");
    assert_eq!(r_reconciled["record"]["state"], json!("sent"));
    assert_eq!(r_reconciled["robot_echoes"], json!(["m-1", "m-2"]));

    let with_rposted = call(
        "channels.outbox.transition_robot_posted",
        &json!({"record": with_rtexts, "message_ids": ["m-1", "m-2"]}),
    )
    .expect("robot posted")["record"]
        .clone();
    let sent_r = call(
        "channels.outbox.sent_message",
        &json!({"record": with_rposted, "marker": "ob-1", "message_id": "m-2", "thread": "dx:uid:100"}),
    )
    .expect("sent_message robot");
    assert_eq!(sent_r["result"]["text"], json!("part-B"));

    // Chunked text flow: plan_chunks -> record_chunk (0 sent, 1 unknown) -> settle_chunks (unknown) -> reconcile_chunks (sent).
    let planned = call(
        "channels.outbox.transition_plan_chunks",
        &json!({"record": sending, "limit": 15}),
    )
    .expect("plan chunks")["record"]
        .clone();
    let chunk_count = planned["textChunks"].as_array().unwrap().len();
    assert!(chunk_count >= 2);

    let after_c0 = call(
        "channels.outbox.transition_record_chunk",
        &json!({"record": planned, "index": 0, "result": {"ok": true, "externalId": "cx-0", "clientId": "cc-0"}}),
    )
    .expect("record chunk 0")["record"]
        .clone();
    let after_c1 = call(
        "channels.outbox.transition_record_chunk",
        &json!({"record": after_c0, "index": 1, "result": {"ok": false, "clientId": "cc-1", "error": {"code": "timeout"}}}),
    )
    .expect("record chunk 1 unknown")["record"]
        .clone();
    let settled_unknown = call(
        "channels.outbox.transition_settle_chunks",
        &json!({"record": after_c1}),
    )
    .expect("settle chunks unknown")["record"]
        .clone();
    assert_eq!(settled_unknown["state"], json!("unknown"));
    assert_eq!(settled_unknown["error"], json!("timeout"));

    // Build history matching all remaining chunks so reconcile_chunks settles to sent!
    let mut history = Vec::new();
    for idx in 1..chunk_count {
        history.push(json!({
            "outbox_marker": format!("ob-1/t{idx}"),
            "external_id": format!("cx-{idx}"),
            "client_id": format!("cc-{idx}"),
        }));
    }
    let rec_chunks = call(
        "channels.outbox.reconcile_chunks",
        &json!({"record": settled_unknown, "now_ms": 7000, "history": history}),
    )
    .expect("reconcile chunks to sent");
    assert_eq!(rec_chunks["record"]["state"], json!("sent"));
    assert_eq!(rec_chunks["record"]["externalId"], json!("cx-0"));
    assert_eq!(
        call(
            "channels.outbox.sent_message",
            &json!({"record": rec_chunks["record"], "marker": "ob-1/t0", "message_id": "", "thread": "dx:uid:100"})
        )
        .unwrap()["result"]["text"],
        json!("Hello world\n")
    );
}

#[test]
fn multipart_attachments_history_confirmation_wechat_resume_and_execution_planning() {
    // 1. Prepare first plan (normal vs robot thread, preview rendition + oversize note + empty preview reason).
    let first_plan = call(
        "channels.outbox.prepare_first_plan",
        &json!({
            "records": [
                {"name": "slides.pptx", "kind": "file", "state": "pending"},
                {"name": "doc.docx", "kind": "file", "state": "pending"},
            ],
            "files": {"0": "/tmp/slides.pptx", "1": "/tmp/doc.docx"},
            "previews": {
                "0": {
                    "files": [
                        {"name": "slides.pdf", "type": "application/pdf", "size": 1000, "sha256": "aaa", "kind": "file", "path": "/tmp/slides.pdf"},
                        {"name": "huge.pdf", "type": "application/pdf", "size": 999_999_999, "sha256": "bbb", "kind": "file", "path": "/tmp/huge.pdf"},
                    ]
                },
                "1": {"files": [], "reason": "converter offline"}
            },
            "is_robot_thread": true,
        }),
    )
    .expect("prepare_first_plan");
    // Robot thread sends attachments before text (-1 last).
    assert_eq!(first_plan["order"], json!([0, 1, 2, -1]));
    assert_eq!(first_plan["notes"].as_array().unwrap().len(), 2);

    // Retry updates mark missing rendition as preview_unavailable and refresh present rendition.
    let retry = call(
        "channels.outbox.prepare_retry_updates",
        &json!({
            "records": first_plan["records"],
            "previews": {"0": {"files": []}},
        }),
    )
    .expect("prepare_retry_updates");
    assert_eq!(
        retry["updates"]["1"],
        json!({"state": "failed", "error": "preview_unavailable"})
    );

    // 2. Apply prepare, add notes, begin part submission, record parts, apply history gap & confirm.
    let sending_dx = json!({
        "id": "ob-part-1",
        "thread": "dx:uid:200",
        "state": "sending",
        "partClaim": "c-1",
        "text": "Here are the files",
        "authoredText": "Here are the files",
        "attemptAtMs": 1000,
        "origin": {"kind": "router_reply", "conversationId": "conv-1", "turnId": "t-1"},
    });
    let prepped = call(
        "channels.outbox.transition_apply_prepare",
        &json!({
            "record": sending_dx,
            "first": true,
            "records": first_plan["records"],
            "order": first_plan["order"],
            "notes": first_plan["notes"],
        }),
    )
    .expect("apply_prepare first")["record"]
        .clone();

    let with_notes = call(
        "channels.outbox.transition_with_notes",
        &json!({"record": prepped}),
    )
    .expect("with_notes")["record"]
        .clone();
    assert_eq!(with_notes["attachmentNotesAdded"], json!(true));
    assert!(with_notes["text"]
        .as_str()
        .unwrap()
        .contains("converter offline"));

    // plan_prepare_inputs on retry includes pending rendition source.
    let prep_inputs = call(
        "channels.outbox.plan_prepare_inputs",
        &json!({"record": with_notes}),
    )
    .expect("plan_prepare_inputs");
    assert_eq!(prep_inputs["first"], json!(false));
    assert_eq!(prep_inputs["tasks"][0]["wants_copies"], json!(true));

    // Delivery text translation check & merge.
    let dcheck = call(
        "channels.outbox.delivery_text_check",
        &json!({"record": with_notes}),
    )
    .expect("delivery_text_check");
    assert_eq!(dcheck["translate"], json!(true));
    let merged_txt = call(
        "channels.outbox.merge_translated_text",
        &json!({"item_text": "[AI] Hello", "authored": "Hello", "translated": "你好"}),
    )
    .expect("merge_translated_text");
    assert_eq!(merged_txt["text"], json!("[AI] 你好"));
    let applied_txt = call(
        "channels.outbox.transition_apply_delivery_text",
        &json!({"record": with_notes, "authored": "Here are the files", "translated": "文件如下"}),
    )
    .expect("apply_delivery_text")["record"]
        .clone();
    assert_eq!(applied_txt["deliveryTextReady"], json!(true));

    // Begin submission & record text part (-1) sent + attachment 0 acked (dx) + attachment 1 failed.
    let sub_txt = call(
        "channels.outbox.transition_begin_part_submission",
        &json!({"record": applied_txt, "claim": "c-1", "index": -1, "nonce": "n-txt"}),
    )
    .expect("begin text sub")["record"]
        .clone();
    let rec_txt = call(
        "channels.outbox.transition_record_part",
        &json!({
            "record": sub_txt,
            "claim": "c-1",
            "index": -1,
            "now_ms": 2000,
            "result": {"ok": true, "externalId": "500", "clientId": "cid-txt"},
        }),
    )
    .expect("record text sent")["record"]
        .clone();
    assert_eq!(rec_txt["textPart"]["state"], json!("sent"));

    let rec_att0 = call(
        "channels.outbox.transition_record_part",
        &json!({
            "record": rec_txt,
            "claim": "c-1",
            "index": 0,
            "now_ms": 2100,
            "result": {"ok": true, "externalId": "510", "clientId": "cid-a0"},
        }),
    )
    .expect("record att 0 acked")["record"]
        .clone();

    // pick_history_query picks min acked externalId when acked pending exists, else attemptAtMs.
    let hq = call(
        "channels.outbox.pick_history_query",
        &json!({"record": rec_att0}),
    )
    .expect("pick_history_query");
    assert_eq!(hq["kind"], json!("from"));
    assert_eq!(hq["floor"], json!(510));

    // apply_history with newer message 520 and missing 510 detects silent drop -> not_delivered!
    let after_hist = call(
        "channels.outbox.apply_history",
        &json!({
            "record": rec_att0,
            "account": enabled_dx_account(),
            "floor": 510,
            "confirming": true,
            "history": [{"external_id": "520", "sender_id": "other", "text": "later"}],
        }),
    )
    .expect("apply_history gap");
    assert_eq!(after_hist["changed"], json!(true));
    assert_eq!(
        after_hist["record"]["attachments"][0]["state"],
        json!("failed")
    );
    assert_eq!(
        after_hist["record"]["attachments"][0]["error"],
        json!("not_delivered")
    );

    // Abandon marks remaining unsent parts as not_sent; settle_parts settles record to failed/attachment_failed.
    let abandoned = call(
        "channels.outbox.transition_abandon",
        &json!({"record": after_hist["record"]}),
    )
    .expect("abandon")["record"]
        .clone();
    assert_eq!(abandoned["attachments"][1]["error"], json!("not_sent"));
    let settled_fail = call(
        "channels.outbox.transition_settle_parts",
        &json!({"record": abandoned, "claim": "c-1"}),
    )
    .expect("settle_parts failed");
    assert_eq!(settled_fail["record"]["state"], json!("failed"));
    assert_eq!(settled_fail["record"]["error"], json!("attachment_failed"));

    // Failure text & announce_failure_plan & settle_flags.
    let fail_text = call(
        "channels.outbox.attachment_failure_text",
        &json!({"record": settled_fail["record"], "thread_title": "Project Group"}),
    )
    .expect("attachment_failure_text")["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(fail_text.contains("Project Group"));
    assert!(fail_text.contains("not_delivered"));

    let fail_plan = call(
        "channels.outbox.announce_failure_plan",
        &json!({
            "record": settled_fail["record"],
            "account": enabled_dx_account(),
            "notice_command_chat": "dx:uid:999",
            "thread_title": "Project Group",
        }),
    )
    .expect("announce_failure_plan");
    assert_eq!(fail_plan["enqueue"], json!(true));
    assert_eq!(fail_plan["target"], json!("dx:uid:999"));

    let flags = call(
        "channels.outbox.settle_flags",
        &json!({"record": settled_fail["record"], "changed": true}),
    )
    .expect("settle_flags");
    assert_eq!(flags["announce_failure"], json!(true));
    assert_eq!(flags["report_fault"], json!(true));

    // confirmation_read_failed marks acked pending attachment as history_failed.
    let read_fail = call(
        "channels.outbox.transition_confirmation_read_failed",
        &json!({"record": rec_att0}),
    )
    .expect("confirmation_read_failed");
    assert_eq!(read_fail["changed"], json!(true));
    assert_eq!(
        read_fail["record"]["attachments"][0]["error"],
        json!("history_failed")
    );

    // 3. WeChat tracked part submission, reconcile decision (resume vs settle), acknowledge, unbound file refusal.
    let wx_sending = json!({
        "id": "ob-wx-part",
        "thread": "wechat:uid:u1",
        "state": "sending",
        "partClaim": "wc-1",
        "trackPartSubmission": true,
        "text": "wx text",
        "textPart": {"state": "sent", "externalId": "wx-m1"},
        "attachments": [{"name": "a.txt", "kind": "file", "state": "pending"}],
        "attachmentBinding": ["wx-app-1", "wx-owner", "cred-1", "https://ilink.test"],
    });
    assert_eq!(
        call(
            "channels.outbox.wechat_reconcile_decision",
            &json!({"record": wx_sending})
        )
        .unwrap()["action"],
        json!("resume")
    );
    assert_eq!(
        call(
            "channels.outbox.acknowledged_wechat_part",
            &json!({"items": [wx_sending], "message_id": "wx-m1"})
        )
        .unwrap()["marker"],
        json!("ob-wx-part")
    );
    let resumed_wx = call(
        "channels.outbox.transition_resume_wechat",
        &json!({"record": wx_sending, "expected_claim": "wc-1", "now_ms": 9000}),
    )
    .expect("resume wechat");
    assert_eq!(resumed_wx["changed"], json!(true));
    assert_eq!(resumed_wx["record"]["state"], json!("queued"));

    // Refuse unsubmitted marks pending unsubmitted parts unsupported_target.
    let refused_unsub = call(
        "channels.outbox.transition_refuse_unsubmitted",
        &json!({"record": wx_sending}),
    )
    .expect("refuse unsubmitted");
    assert_eq!(
        refused_unsub["record"]["attachments"][0]["error"],
        json!("unsupported_target")
    );

    // Unbound file check & refuse unbound wechat.
    let unbound_rec = json!({
        "id": "ob-wx-unb",
        "thread": "wechat:uid:u1",
        "state": "queued",
        "origin": {"kind": "attachment_notice"},
    });
    assert_eq!(
        call(
            "channels.outbox.unbound_file_check",
            &json!({"record": unbound_rec})
        )
        .unwrap()["unbound"],
        json!(true)
    );
    let refused_unb = call(
        "channels.outbox.transition_refuse_unbound_wechat",
        &json!({"record": unbound_rec}),
    )
    .expect("refuse unbound wechat");
    assert_eq!(refused_unb["record"]["state"], json!("failed"));
    assert_eq!(refused_unb["record"]["error"], json!("unsupported_target"));

    // 4. plan_execute_pass orders per-thread by (queueSeq, id) and excludes draft/failed.
    let pass = call(
        "channels.outbox.plan_execute_pass",
        &json!({
            "items": [
                {"id": "b", "thread": "dx:uid:1", "queueSeq": 2, "state": "queued"},
                {"id": "d", "thread": "dx:uid:1", "queueSeq": 1, "state": "draft"},
                {"id": "a", "thread": "dx:uid:1", "queueSeq": 1, "state": "queued"},
                {"id": "f", "thread": "dx:uid:2", "queueSeq": 1, "state": "failed"},
                {"id": "c", "thread": "dx:uid:2", "queueSeq": 2, "state": "unknown"},
            ]
        }),
    )
    .expect("plan_execute_pass");
    assert_eq!(pass["groups"], json!([[2, 0], [4]]));

    // 5. announce_draft_plan & part_send_action.
    let draft_plan = call(
        "channels.outbox.announce_draft_plan",
        &json!({
            "record": {"id": "ob-d1", "thread": "dx:uid:1", "text": "draft msg", "origin": {"conversationId": "c1", "turnId": "t1"}},
            "command_chat": "dx:uid:999",
            "thread_title": "Ops",
        }),
    )
    .expect("announce_draft_plan");
    assert_eq!(draft_plan["enqueue"], json!(true));
    assert_eq!(draft_plan["idempotency_key"], json!("draft-notice:ob-d1"));

    let psa = call(
        "channels.outbox.part_send_action",
        &json!({
            "record": rec_txt,
            "index": -1,
            "claim": "c-1",
            "result": {"ok": true, "externalId": "500", "clientId": "cid-txt"},
        }),
    )
    .expect("part_send_action");
    assert_eq!(psa["next"], json!("continue"));
    assert_eq!(psa["remember_echo"]["marker"], json!("ob-part-1"));
}
