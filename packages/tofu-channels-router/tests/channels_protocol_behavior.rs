//! Behavioral contracts for channel protocol negotiation, thread/event models,
//! policy classification, envelope codecs, attachments, quotes, delivery rendering,
//! WeChat/QQ/WeCom/bot platform normalizers, and runtime/host/ingress/autoreply ops.

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine as _;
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

#[test]
fn contracts_model_and_policy_enforce_thread_keys_bot_ids_and_command_vs_passive_modes() {
    // Contract negotiation, health entries, adapter descriptors, and channels list.
    assert_eq!(
        call(
            "channels.contract.negotiate_version",
            &json!({"spoken": [1, 99]})
        )
        .unwrap(),
        json!({"version": 1})
    );
    let neg_err = call(
        "channels.contract.negotiate_version",
        &json!({"spoken": [99]}),
    )
    .unwrap_err();
    assert_eq!(neg_err.error_type, "ProtocolError");
    assert_eq!(neg_err.code(), Some("-32001"));
    assert_eq!(neg_err.data().unwrap()["supported"], json!([1]));

    let health_ok = call("channels.contract.health_entry", &json!({"code": "ok"})).expect("health");
    assert_eq!(health_ok["entry"]["state"], json!("connected"));
    assert_eq!(health_ok["entry"]["remedy"], json!("none"));
    assert_eq!(
        call(
            "channels.contract.health_entry",
            &json!({"code": "no_such_code"})
        )
        .unwrap_err()
        .error_type,
        "KeyError"
    );

    let desc = call(
        "channels.contract.adapter_descriptor",
        &json!({"channel": "wechat"}),
    )
    .expect("wechat descriptor");
    assert_eq!(desc["descriptor"]["channel"], json!("wechat"));
    let chs = call("channels.contract.adapter_channels", &json!({})).expect("adapter channels");
    assert!(chs["channels"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c == "dx"));

    // Model: ThreadKey parse/validate, event IDs, ordering, approval codes, bot base32 roundtrip.
    let dx_tk = call(
        "channels.model.parse_thread_key",
        &json!({"text": "dx:uid:12345"}),
    )
    .expect("dx thread");
    assert_eq!(dx_tk["channel"], json!("dx"));
    assert_eq!(dx_tk["kind"], json!("uid"));
    assert_eq!(dx_tk["external_id"], json!("12345"));

    let gh_tk = call(
        "channels.model.parse_thread_key",
        &json!({"text": "github:Owner/Repo#42"}),
    )
    .expect("github thread canonicalizes case");
    assert_eq!(gh_tk["kind"], json!("issue"));
    assert_eq!(gh_tk["external_id"], json!("owner/repo#42"));

    // Repo traversal `.` / `..` and unknown channel fail closed.
    assert_chan_err(
        call(
            "channels.model.parse_thread_key",
            &json!({"text": "github:../repo#1"}),
        )
        .unwrap_err(),
        "invalid_thread",
        "Thread key",
    );
    assert_chan_err(
        call(
            "channels.model.parse_thread_key",
            &json!({"text": "slack:uid:1"}),
        )
        .unwrap_err(),
        "invalid_thread",
        "Thread key",
    );

    let parsed_ev = call(
        "channels.model.parse_event_id",
        &json!({"text": "dx:uid:12345/98765"}),
    )
    .expect("parse event_id");
    assert_eq!(parsed_ev["thread"]["external_id"], json!("12345"));
    assert_eq!(parsed_ev["external_id"], json!("98765"));

    assert_eq!(
        call(
            "channels.model.external_id_after",
            &json!({"left": "100", "right": "99"})
        )
        .unwrap()["after"],
        json!(true)
    );
    assert_eq!(
        call(
            "channels.model.external_id_after",
            &json!({"left": "99", "right": "100"})
        )
        .unwrap()["after"],
        json!(false)
    );
    let ok_42 = call("channels.model.order_key", &json!({"external_id": "42"})).unwrap()
        ["order_key"]
        .as_str()
        .unwrap()
        .to_owned();
    let ok_100 = call("channels.model.order_key", &json!({"external_id": "100"})).unwrap()
        ["order_key"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(ok_42, "00000000000000000000000000000042");
    assert_eq!(ok_100, "00000000000000000000000000000100");
    assert!(ok_42 < ok_100);

    // Approval code is deterministic 6 uppercase base32 chars.
    let c1 = call(
        "channels.model.approval_code",
        &json!({"item_id": "ob-abc-123"}),
    )
    .unwrap()["code"]
        .as_str()
        .unwrap()
        .to_owned();
    let c2 = call(
        "channels.model.approval_code",
        &json!({"item_id": "ob-abc-123"}),
    )
    .unwrap()["code"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(c1, c2);
    assert_eq!(c1.len(), 6);

    // Bot IDs base32 encode/decode roundtrip & thread_key / external_id helpers.
    let enc = call(
        "channels.bots_ids.encode",
        &json!({"provider_id": "o9cq80-test@im.wechat"}),
    )
    .expect("encode bot id")["encoded"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        call("channels.bots_ids.decode", &json!({"key": enc})).unwrap()["decoded"],
        json!("o9cq80-test@im.wechat")
    );
    assert_chan_err(
        call("channels.bots_ids.decode", &json!({"key": "!!!"})).unwrap_err(),
        "invalid_thread",
        "Not a bot thread key",
    );
    let btk = call(
        "channels.bots_ids.thread_key",
        &json!({"channel": "wechat", "kind": "uid", "provider_id": "u@wx"}),
    )
    .expect("bot thread key");
    assert_eq!(btk["channel"], json!("wechat"));
    let bext = call(
        "channels.bots_ids.external_id",
        &json!({"seconds": 1_700_000_000i64, "provider_message_id": "msg-1"}),
    )
    .expect("bot external_id");
    assert!(bext["external_id"]
        .as_str()
        .unwrap()
        .starts_with("1700000000"));

    // Outbox item view projects wechat delivery evidence & attachments cleanly.
    let view = call(
        "channels.model.outbox_item_view",
        &json!({
            "record": {
                "id": "ob-1",
                "thread": "wechat:uid:abc",
                "state": "sent",
                "text": "hi",
                "attachments": [{"name": "a.pdf", "kind": "file", "state": "sent", "confirmation": "provider_ack"}],
            }
        }),
    )
    .expect("outbox_item_view");
    assert_eq!(
        view["view"]["deliveryEvidence"],
        json!("acceptance_unverified")
    );
    assert_eq!(view["view"]["attachments"][0]["name"], json!("a.pdf"));

    // Policy: command chat overrides thread mode; owner vs other vs bot vs robot_chat classifications.
    assert_eq!(
        call(
            "channels.policy.effective_mode",
            &json!({"thread": "dx:uid:999", "record": {"mode": "ignore"}, "account": {"commandChat": "dx:uid:999"}})
        )
        .unwrap()["mode"],
        json!("command")
    );
    assert_eq!(
        call(
            "channels.policy.effective_reply_policy",
            &json!({"record": {"replyPolicy": "auto"}})
        )
        .unwrap()["reply_policy"],
        json!("auto")
    );
    assert_eq!(
        call(
            "channels.policy.has_command_chat",
            &json!({"channel": "dx"})
        )
        .unwrap()["has_command_chat"],
        json!(true)
    );
    assert_eq!(
        call(
            "channels.policy.has_command_chat",
            &json!({"channel": "github"})
        )
        .unwrap()["has_command_chat"],
        json!(false)
    );

    // Owner on command chat -> command; owner on non-command watch -> context; GitHub owner on watch -> candidate.
    assert_eq!(
        call(
            "channels.policy.classify",
            &json!({"channel": "dx", "is_private": true, "sender_id": "u1", "sender_kind": "user", "mode": "command", "owner": "u1"})
        )
        .unwrap()["disposition"],
        json!("command")
    );
    assert_eq!(
        call(
            "channels.policy.classify",
            &json!({"channel": "dx", "is_private": true, "sender_id": "u1", "sender_kind": "user", "mode": "watch", "owner": "u1"})
        )
        .unwrap()["disposition"],
        json!("context")
    );
    assert_eq!(
        call(
            "channels.policy.classify",
            &json!({"channel": "github", "is_private": false, "sender_id": "u1", "sender_kind": "user", "mode": "watch", "owner": "u1"})
        )
        .unwrap()["disposition"],
        json!("candidate")
    );
    // Non-owner in command/watch -> candidate, downgraded to context for bot senders or robot_chat.
    assert_eq!(
        call(
            "channels.policy.classify",
            &json!({"channel": "dx", "is_private": true, "sender_id": "u2", "sender_kind": "user", "mode": "command", "owner": "u1"})
        )
        .unwrap()["disposition"],
        json!("candidate")
    );
    assert_eq!(
        call(
            "channels.policy.classify",
            &json!({"channel": "dx", "is_private": true, "sender_id": "u2", "sender_kind": "bot", "mode": "command", "owner": "u1"})
        )
        .unwrap()["disposition"],
        json!("context")
    );
    assert_eq!(
        call(
            "channels.policy.classify",
            &json!({"channel": "dx", "is_private": true, "sender_id": "u2", "sender_kind": "user", "mode": "command", "owner": "u1", "robot_chat": true})
        )
        .unwrap()["disposition"],
        json!("context")
    );
    // Mentions mode: mention owner, mentions_all, or reply to owner -> candidate; unrelated group message -> drop.
    assert_eq!(
        call(
            "channels.policy.classify",
            &json!({"channel": "dx", "is_private": false, "sender_id": "u2", "sender_kind": "user", "mentioned_ids": ["u1"], "mode": "mentions", "owner": "u1"})
        )
        .unwrap()["disposition"],
        json!("candidate")
    );
    assert_eq!(
        call(
            "channels.policy.classify",
            &json!({"channel": "dx", "is_private": false, "sender_id": "u2", "sender_kind": "user", "mentions_all": true, "mode": "mentions", "owner": "u1"})
        )
        .unwrap()["disposition"],
        json!("candidate")
    );
    assert_eq!(
        call(
            "channels.policy.classify",
            &json!({"channel": "dx", "is_private": false, "sender_id": "u2", "sender_kind": "user", "reply_to_sender_id": "u1", "mode": "mentions", "owner": "u1"})
        )
        .unwrap()["disposition"],
        json!("candidate")
    );
    assert_eq!(
        call(
            "channels.policy.classify",
            &json!({"channel": "dx", "is_private": false, "sender_id": "u2", "sender_kind": "user", "mode": "mentions", "owner": "u1"})
        )
        .unwrap()["disposition"],
        json!("drop")
    );
    let bad_mode = call(
        "channels.policy.classify",
        &json!({"channel": "dx", "is_private": true, "sender_id": "u2", "sender_kind": "user", "mode": "bogus", "owner": "u1"}),
    )
    .unwrap_err();
    assert_eq!(bad_mode.error_type, "ValueError");
    assert!(bad_mode.message.contains("unclassifiable thread mode"));
}

#[test]
fn codec_roundtrips_envelopes_changes_quotes_receipts_and_health_and_rejects_malformed() {
    // Thread ref <-> key for dx (digits), github (github_issue), wechat (base32).
    let wx_tk = call(
        "channels.codec.thread_key",
        &json!({"channel": "wechat", "ref": {"kind": "uid", "id": "wx@user"}}),
    )
    .expect("wechat thread key");
    let wx_ref = call(
        "channels.codec.thread_ref",
        &json!({"thread": wx_tk["str"], "title": "Alice"}),
    )
    .expect("wechat thread ref");
    assert_eq!(
        wx_ref["ref"],
        json!({"kind": "uid", "id": "wx@user", "title": "Alice"})
    );

    assert_chan_err(
        call(
            "channels.codec.thread_key",
            &json!({"channel": "github", "ref": {"kind": "uid", "id": "org/repo#1"}}),
        )
        .unwrap_err(),
        "invalid_thread",
        "GitHub threads are issues or pull requests",
    );

    // external_id_pure: seq, timed, minted, and missing-all error.
    assert_eq!(
        call(
            "channels.codec.external_id_pure",
            &json!({"message": {"seq": "123"}})
        )
        .unwrap(),
        json!({"kind": "seq", "external_id": "123"})
    );
    assert_eq!(
        call(
            "channels.codec.external_id_pure",
            &json!({"message": {"id": "m1", "timeMs": 1_700_000_000_000i64}})
        )
        .unwrap()["kind"],
        json!("timed")
    );
    assert_eq!(
        call(
            "channels.codec.external_id_pure",
            &json!({"message": {"id": "m1"}, "clock_seconds": 1_700_000_000i64})
        )
        .unwrap()["kind"],
        json!("minted")
    );
    assert_chan_err(
        call(
            "channels.codec.external_id_pure",
            &json!({"message": {"id": "m1"}}),
        )
        .unwrap_err(),
        "invalid_event",
        "minted through the store",
    );

    // Envelope -> ChannelEvent -> Envelope roundtrip with text, card, mentions, quote, media, echo.
    let envelope = json!({
        "type": "message",
        "thread": {"kind": "gid", "id": "1001", "title": "Dev Room"},
        "message": {"id": "m-9", "seq": "9001", "timeMs": 1_700_000_000_000i64},
        "sender": {"id": "u-5", "name": "Alice", "kind": "user"},
        "parts": [
            {"type": "text", "text": "Look at this"},
            {"type": "card", "fallbackText": "[Deploy Card]"},
            {"type": "mention", "userId": "u-owner"},
            {"type": "mention", "all": true},
            {
                "type": "quote",
                "seq": "8999",
                "messageId": "m-8",
                "message": {
                    "sender": {"id": "u-owner", "name": "Owner", "kind": "user"},
                    "timeMs": 1_699_999_000_000i64,
                    "parts": [{"type": "text", "text": "Earlier note"}],
                }
            },
            {
                "type": "attachment",
                "kind": "image",
                "name": "shot.png",
                "mimeType": "image/png",
                "sizeBytes": 2048,
                "source": "https://cdn.test/shot.png",
            }
        ],
        "echo": {"marker": "ob-1", "clientId": "cid-1", "hostSent": true},
        "url": "https://im.test/m/9001",
    });
    let ev = call(
        "channels.codec.event_from_envelope",
        &json!({"channel": "dx", "envelope": envelope, "external_id": "9001"}),
    )
    .expect("event_from_envelope")["event"]
        .clone();
    assert_eq!(ev["text"], json!("Look at this\n[Deploy Card]"));
    assert_eq!(ev["mentioned_ids"], json!(["u-owner"]));
    assert_eq!(ev["mentions_all"], json!(true));
    assert_eq!(ev["reply_to_external_id"], json!("8999"));
    assert_eq!(ev["quoted"]["text"], json!("Earlier note"));
    assert_eq!(ev["media"][0]["name"], json!("shot.png"));
    assert_eq!(ev["host_sent"], json!(true));

    let mut ev_wire = ev.clone();
    ev_wire["thread"] = ev["thread"]["str"].clone();
    let back_env = call(
        "channels.codec.envelope_from_event",
        &json!({"event": ev_wire, "source": "live"}),
    )
    .expect("envelope_from_event")["envelope"]
        .clone();
    assert_eq!(back_env["type"], json!("message"));
    assert_eq!(back_env["echo"]["marker"], json!("ob-1"));
    assert_eq!(back_env["url"], json!("https://im.test/m/9001"));

    // Quoted message protocol roundtrip.
    let q_proto = call(
        "channels.codec.quoted_to_protocol",
        &json!({"quoted": ev["quoted"]}),
    )
    .expect("quoted_to_protocol")["message"]
        .clone();
    let q_back = call(
        "channels.codec.quoted_from_protocol",
        &json!({"message": q_proto}),
    )
    .expect("quoted_from_protocol")["quoted"]
        .clone();
    assert_eq!(q_back["text"], json!("Earlier note"));
    assert_eq!(q_back["sender_id"], json!("u-owner"));

    // Non-message envelope fails event_from_envelope; edit/recall succeeds change_from_envelope.
    assert_chan_err(
        call(
            "channels.codec.event_from_envelope",
            &json!({"channel": "dx", "envelope": {"type": "recall"}, "external_id": "1"}),
        )
        .unwrap_err(),
        "unsupported_event",
        "no ChannelEvent form",
    );

    let edit_change = call(
        "channels.codec.change_from_envelope",
        &json!({
            "channel": "dx",
            "resolved_target": "9001",
            "envelope": {
                "type": "edit",
                "eventId": "ev-edit-1",
                "thread": {"kind": "gid", "id": "1001"},
                "sender": {"id": "u-5"},
                "message": {"timeMs": 1_700_000_050_000i64},
                "parts": [{"type": "text", "text": "Updated text"}],
            }
        }),
    )
    .expect("edit change")["change"]
        .clone();
    assert_eq!(edit_change["kind"], json!("edit"));
    assert_eq!(edit_change["text"], json!("Updated text"));

    // Receipt <-> legacy roundtrip for sent, accepted, failed, deferred, unknown.
    let intent_att =
        json!({"intentId": "i-1", "identity": {"uid": "u1"}, "part": {"type": "attachment"}});
    let rec_acc = call(
        "channels.codec.receipt_from_legacy",
        &json!({"intent": intent_att, "result": {"ok": true, "externalId": "e-1", "clientId": "c-1"}}),
    )
    .expect("accepted receipt")["receipt"]
        .clone();
    assert_eq!(rec_acc["status"], json!("accepted"));
    let leg_acc = call(
        "channels.codec.legacy_from_receipt",
        &json!({"receipt": rec_acc}),
    )
    .expect("legacy from accepted")["result"]
        .clone();
    assert_eq!(
        leg_acc,
        json!({"ok": true, "externalId": "e-1", "clientId": "c-1"})
    );

    let rec_unk = call(
        "channels.codec.receipt_from_legacy",
        &json!({"intent": intent_att, "result": {"ok": false, "error": {"code": "mystery", "message": "boom"}}}),
    )
    .expect("unknown receipt")["receipt"]
        .clone();
    assert_eq!(rec_unk["status"], json!("unknown"));
    assert_eq!(rec_unk["code"], json!("answer_lost"));
    assert_eq!(rec_unk["detail"], json!("mystery boom"));

    // Health <-> legacy roundtrip.
    let health = call(
        "channels.codec.health_from_legacy",
        &json!({"state": "connected", "detail": "ready", "at_ms": 1000}),
    )
    .expect("health_from_legacy")["health"]
        .clone();
    assert_eq!(health["code"], json!("ok"));
    assert_eq!(health["state"], json!("connected"));
    let back_health = call(
        "channels.codec.legacy_from_health",
        &json!({"health": health}),
    )
    .expect("legacy_from_health");
    assert_eq!(back_health["state"], json!("connected"));
    assert_eq!(back_health["detail"], json!("ok: ready"));
}

#[test]
fn attachments_quotes_and_delivery_enforce_limits_markdown_links_and_xml_escaping() {
    // Attachments: classify, build_record (carried vs uncarried, oversize), degraded notes, artifact/slides URLs, linked references.
    let img_cls = call(
        "channels.attachments.classify",
        &json!({"name": "diagram.PNG"}),
    )
    .expect("classify png");
    assert_eq!(img_cls["kind"], json!("image"));
    assert_eq!(img_cls["mime"], json!("image/png"));

    assert_chan_err(
        call(
            "channels.attachments.classify",
            &json!({"name": "payload.exe"}),
        )
        .unwrap_err(),
        "attachment_type_unsupported",
        "documented upload types",
    );

    assert_chan_err(
        call(
            "channels.attachments.build_record",
            &json!({"name": "big.pdf", "data_size": 200_000_000i64, "sha256": "aa", "source": {}, "carried": true}),
        )
        .unwrap_err(),
        "attachment_too_large",
        "MiB",
    );

    let uncarried = call(
        "channels.attachments.build_record",
        &json!({"name": "notes.bin", "data_size": 500, "sha256": "bb", "source": {"store": "file", "artifact": "art-1"}, "carried": false, "guessed_mime": "application/x-bin"}),
    )
    .expect("uncarried allows arbitrary extension")["record"]
        .clone();
    assert_eq!(uncarried["kind"], json!("file"));
    assert_eq!(uncarried["type"], json!("application/x-bin"));

    let deg_note = call(
        "channels.attachments.degraded_note",
        &json!({"record": uncarried, "platform": "GitHub"}),
    )
    .unwrap()["note"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(deg_note.contains("/api/artifacts/art-1/download"));

    let art = call(
        "channels.attachments.artifact_source",
        &json!({"reference": "/api/response-assets/img_42?v=1", "conversation_id": "c-1"}),
    )
    .unwrap();
    assert_eq!(art["source"]["store"], json!("asset"));
    assert_eq!(art["source"]["artifact"], json!("img_42"));

    // Linked references ignore fenced code blocks, inline code, and `#anchor` links, and dedup.
    let md = "```\n[ignored](/api/artifacts/bad/download)\n```\nSee `[also_ignored](/a)` and [one](/api/artifacts/a1/download) and [dup](/api/artifacts/a1/download) and [frag](#top) and ![img](/api/response-assets/r1 \"title\")";
    let refs = call(
        "channels.attachments.linked_references",
        &json!({"markdown": md}),
    )
    .expect("linked references")["references"]
        .clone();
    assert_eq!(
        refs,
        json!(["/api/artifacts/a1/download", "/api/response-assets/r1"])
    );

    assert_eq!(
        call(
            "channels.attachments.scheme",
            &json!({"reference": "https://a.test/x"})
        )
        .unwrap()["scheme"],
        json!("https")
    );
    assert_eq!(
        call(
            "channels.attachments.image_filename",
            &json!({"artifact": "abcd1234efgh", "mime": "image/webp"})
        )
        .unwrap()["name"],
        json!("image-abcd1234.webp")
    );
    assert_chan_err(
        call(
            "channels.attachments.check_size",
            &json!({"name": "x.pdf", "size": 200_000_000i64}),
        )
        .unwrap_err(),
        "attachment_too_large",
        "MiB",
    );
    let valid_entries = call(
        "channels.attachments.validate_entries",
        &json!({
            "entries": [
                {"path": "/abs/a.pdf"},
                {"path": "rel.pdf", "project": "/proj/alpha"},
                {"path": "out.png", "worker": "asgn-1"}
            ]
        }),
    )
    .expect("valid entries")["entries"]
        .clone();
    assert_eq!(valid_entries[0]["mode"], json!("path"));
    assert_eq!(valid_entries[1]["mode"], json!("project"));
    assert_eq!(valid_entries[2]["mode"], json!("worker"));
    assert_chan_err(
        call(
            "channels.attachments.validate_entries",
            &json!({"entries": [{"path": "a.pdf", "project": "  "}]}),
        )
        .unwrap_err(),
        "invalid_attachments",
        "both non-empty",
    );
    assert_chan_err(
        call(
            "channels.attachments.validate_entries",
            &json!({"entries": [{"path": "a.pdf", "project": "/p", "extra": true}]}),
        )
        .unwrap_err(),
        "invalid_attachments",
        "Each attachment is",
    );

    // Quotes: constants, resolve_outbox_or_record (recalled overrides outbox), from_record (edited revisions), render_text, failure_code.
    let q_consts = call("channels.quotes.constants", &json!({})).expect("quote constants");
    assert_eq!(q_consts["AUTHOR_LABELS"]["tofu"], json!("Tofu 发出的消息"));

    let resolved_q = call(
        "channels.quotes.resolve_outbox_or_record",
        &json!({
            "found": {"message_id": "m-1", "event_id": "dx:uid:1:m-1"},
            "owner_uid": "u1",
            "marker": "ob-1",
            "sent": {"text": "Sent by Tofu", "attachments": [], "sent_at_ms": 1000},
            "copy": {"recalled": true},
        }),
    )
    .expect("recalled copy overrides outbox");
    assert_eq!(resolved_q["done"], json!(true));
    assert_eq!(resolved_q["quote"]["state"], json!("recalled"));
    assert_eq!(resolved_q["quote"]["text"], json!(""));

    let from_rec = call(
        "channels.quotes.from_record",
        &json!({
            "found": {"message_id": "m-2"},
            "owner_uid": "u1",
            "tofu": false,
            "record": {
                "senderId": "u2",
                "senderName": "Bob",
                "text": "Original",
                "revisions": [{"text": "Edited version"}],
                "media": [{"kind": "file", "name": "spec.pdf", "sizeBytes": 1024}],
            }
        }),
    )
    .expect("from_record edited")["quote"]
        .clone();
    assert_eq!(from_rec["edited"], json!(true));
    assert_eq!(from_rec["text"], json!("Edited version"));

    let rendered_q = call(
        "channels.quotes.render_text",
        &json!({"quote": from_rec, "inline_limit": 8000}),
    )
    .expect("render_quote_text")["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(rendered_q.contains("Edited version"));
    assert!(rendered_q.contains("spec.pdf"));

    let rendered_unreadable = call(
        "channels.quotes.render_text",
        &json!({"quote": {"state": "unreadable", "reason": "not_found"}, "inline_limit": 8000}),
    )
    .expect("render unreadable")["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        rendered_unreadable,
        "↪ 引用了一条无法读取的消息（id 平台未给出，原因：not_found：平台答复这个会话里没有这条消息（已删除，或这个账号从未看到））"
    );

    assert_eq!(
        call(
            "channels.quotes.failure_code",
            &json!({"data_code": "err_data", "code_int": 500, "type_name": "RuntimeError"})
        )
        .unwrap()["code"],
        json!("err_data")
    );
    assert_eq!(
        call(
            "channels.quotes.failure_code",
            &json!({"code_int": -32001, "type_name": "E"})
        )
        .unwrap()["code"],
        json!("unsupportedProtocolVersion")
    );
    assert_eq!(
        call(
            "channels.quotes.failure_code",
            &json!({"code_int": -32000, "type_name": "E"})
        )
        .unwrap()["code"],
        json!("E")
    );
    assert_eq!(
        call(
            "channels.quotes.failure_code",
            &json!({"code_str": "rate_limited", "type_name": "E"})
        )
        .unwrap()["code"],
        json!("rate_limited")
    );

    // Delivery: command_content (voice transcript + failed media), dedup_attachments, owner_note_lines XML escaping,
    // render_events, build_delivery, build_command_delivery, require_owner_named.
    let cmd_content = call(
        "channels.delivery.command_content",
        &json!({
            "event": {
                "text": "Run tests",
                "media": [
                    {"kind": "voice", "name": "v.ogg", "status": "attached", "attachment": {"attachmentId": "a1"}, "transcript_status": "ok", "transcript": "please deploy"},
                    {"kind": "file", "name": "bad.bin", "status": "failed", "detail": "too big"},
                ]
            }
        }),
    )
    .expect("command_content")["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(cmd_content.contains("att_media_a1"));
    assert!(cmd_content.contains("[transcript] please deploy"));
    assert!(cmd_content.contains("[file not attached: bad.bin — too big]"));

    let dedup = call(
        "channels.delivery.dedup_attachments",
        &json!({
            "events": [
                {"media": [{"status": "attached", "attachment": {"attachmentId": "a1"}}, {"status": "attached", "attachment": {"attachmentId": "a1"}}]},
                {"media": [{"status": "attached", "attachment": {"attachmentId": "a2"}}]},
            ]
        }),
    )
    .expect("dedup_attachments");
    assert_eq!(dedup["attachments"].as_array().unwrap().len(), 2);

    let notes = call(
        "channels.assistant.owner_note_lines",
        &json!({
            "account": {"assistantNote": "Be <concise> & polite"},
            "threads": {"dx:uid:1": {"note": "VIP \"client\""}},
            "keys": ["dx:uid:1"],
        }),
    )
    .expect("owner_note_lines")["lines"]
        .clone();
    assert_eq!(
        notes[0],
        json!("<owner-note scope=\"owner\">Be &lt;concise&gt; &amp; polite</owner-note>")
    );
    assert!(notes[1]
        .as_str()
        .unwrap()
        .contains("VIP &quot;client&quot;"));

    let built_del = call(
        "channels.delivery.build_delivery",
        &json!({
            "events": [{
                "disposition": "candidate",
                "event": {
                    "event_id": "dx:uid:100/1",
                    "thread": "dx:uid:100",
                    "external_id": "1",
                    "sender_id": "u2",
                    "sender_name": "Bob",
                    "text": "Can we ship?",
                    "sent_at_ms": 1_700_000_000_000i64,
                }
            }],
            "threads": {"dx:uid:100": {"title": "Ship Chat", "replyPolicy": "draft"}},
            "owner_uid": "u1",
            "review_account": {"identity": {"uid": "u1"}, "assistantNote": "Always ask before release"},
            "conversation_id": "router-1",
            "quotes": {},
            "spilled_refs": {},
        }),
    )
    .expect("build_delivery");
    assert!(built_del["projection"]["content"]
        .as_str()
        .unwrap()
        .contains("Can we ship?"));
    assert_eq!(built_del["event_ids"], json!(["dx:uid:100/1"]));
    assert!(built_del["command_id"]
        .as_str()
        .unwrap()
        .starts_with("channel-event-"));

    // require_owner_named enforces exact draft approval-code (or item_id) token matching in owner's own messages.
    let draft_code = call(
        "channels.model.approval_code",
        &json!({"item_id": "ob-draft-77"}),
    )
    .unwrap()["code"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        call(
            "channels.assistant.require_owner_named",
            &json!({"owner_texts": [format!("批准 {draft_code}")], "item_id": "ob-draft-77"})
        )
        .unwrap(),
        json!({"ok": true})
    );
    assert_chan_err(
        call(
            "channels.assistant.require_owner_named",
            &json!({"owner_texts": [format!("X{draft_code}Y")], "item_id": "ob-draft-77"}),
        )
        .unwrap_err(),
        "approval_code_required",
        &draft_code,
    );
    assert_chan_err(
        call(
            "channels.assistant.require_owner_named",
            &json!({"owner_texts": ["go ahead"], "item_id": "ob-draft-77"}),
        )
        .unwrap_err(),
        "approval_code_required",
        &draft_code,
    );
}

#[test]
fn platforms_and_runtime_normalize_wechat_qq_wecom_bots_and_host_ingress_ops() {
    // WeChat: client_version, trusted_base, send_refusal, message_text, normalize_image/file/inbound.
    let cv = call("channels.wechat.client_version", &json!({})).unwrap()["version"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(cv.parse::<u32>().unwrap() > 0);

    assert_eq!(
        call(
            "channels.wechat.trusted_base",
            &json!({"url": "https://ilink.test/path", "configured": "https://ilink.test"})
        )
        .unwrap()["base"],
        json!("https://ilink.test")
    );
    assert_eq!(
        call(
            "channels.wechat.trusted_base",
            &json!({"url": "https://evil.example/path", "configured": "https://ilink.test"})
        )
        .unwrap()["base"],
        Value::Null
    );
    assert_eq!(
        call(
            "channels.wechat.send_refusal",
            &json!({"code": -14, "detail": "expired"})
        )
        .unwrap()["refusal"][0],
        json!("auth_failed")
    );
    assert_eq!(
        call(
            "channels.wechat.message_text",
            &json!({"items": [{"type": 1, "text_item": {"text": "hi"}}, {"type": 2}, {"type": 3, "voice_item": {"text": "spoken"}}, {"type": 4, "file_item": {"file_name": "a.pdf"}}, {"type": 5}]})
        )
        .unwrap()["text"],
        json!("hi [image] spoken [file: a.pdf] [video]")
    );

    let key16_b64 = BASE64_STD.encode([7u8; 16]);
    let wx_in = call(
        "channels.wechat.normalize_inbound",
        &json!({
            "message": {
                "message_type": 1,
                "from_user_id": "u-wx",
                "message_id": "m-1",
                "create_time_ms": 1_700_000_000_000i64,
                "context_token": "ctx-tok",
                "item_list": [
                    {
                        "type": 1,
                        "text_item": {"text": "Check photo"},
                        "ref_msg": {"svr_id": "svr-1", "title": "Quoted title"}
                    },
                    {
                        "type": 2,
                        "msg_id": "img-1",
                        "image_item": {
                            "mid_size": 4096,
                            "media": {"encrypt_type": 1, "aes_key": key16_b64, "encrypt_query_param": "eqp=1"}
                        }
                    },
                    {
                        "type": 4,
                        "file_item": {
                            "file_name": "doc.pdf",
                            "len": "2048",
                            "media": {"encrypt_type": 1, "aes_key": key16_b64, "encrypt_query_param": "eqp=2"}
                        }
                    }
                ]
            },
            "file_mimes": {"doc.pdf": "application/pdf"},
        }),
    )
    .expect("wechat normalize_inbound")["inbound"]
        .clone();
    assert_eq!(wx_in["kind"], json!("uid"));
    assert_eq!(wx_in["text"], json!("Check photo"));
    assert_eq!(wx_in["quote_message_id"], json!("svr-1"));
    assert_eq!(wx_in["quoted"]["text"], json!("Quoted title"));
    assert_eq!(wx_in["media"].as_array().unwrap().len(), 2);
    assert_eq!(wx_in["media"][0]["status"], json!("pending"));
    assert_eq!(wx_in["media"][1]["status"], json!("pending"));

    // QQ: deterministic msg_seq in [1, 2^31-1], C2C & GROUP_AT normalize with quote, bot skip, passive window.
    let seq1 = call("channels.qq.msg_seq", &json!({"item_id": "ob-1"})).unwrap()["seq"]
        .as_i64()
        .unwrap();
    let seq2 = call("channels.qq.msg_seq", &json!({"item_id": "ob-1"})).unwrap()["seq"]
        .as_i64()
        .unwrap();
    assert_eq!(seq1, seq2);
    assert!((1..=(i32::MAX as i64)).contains(&seq1));

    let qq_grp = call(
        "channels.qq.normalize",
        &json!({
            "event": "GROUP_AT_MESSAGE_CREATE",
            "data": {
                "id": "qq-m1",
                "group_openid": "grp-1",
                "author": {"member_openid": "mem-1", "username": "Alice"},
                "content": "  hello qq  ",
                "timestamp": "2023-11-14T22:13:20Z",
                "message_type": 103,
                "message_scene": {"ext": ["ref_msg_idx=ref-9"]},
                "msg_elements": [{"content": "Prior msg", "author": {"member_openid": "mem-2", "username": "Bob"}}],
                "attachments": [{"content_type": "image/png"}, {"content_type": "voice", "asr_refer_text": "hi"}]
            }
        }),
    )
    .expect("qq group normalize")["inbound"]
        .clone();
    assert_eq!(qq_grp["kind"], json!("gid"));
    assert_eq!(qq_grp["text"], json!("hello qq [image] hi"));
    assert_eq!(qq_grp["quote_message_id"], json!("ref-9"));
    assert_eq!(qq_grp["quoted"]["text"], json!("Prior msg"));

    // Bot-authored QQ messages return null.
    assert_eq!(
        call(
            "channels.qq.normalize",
            &json!({"event": "C2C_MESSAGE_CREATE", "data": {"id": "m2", "author": {"bot": true, "user_openid": "b"}}})
        )
        .unwrap()["inbound"],
        Value::Null
    );
    assert_eq!(
        call(
            "channels.qq.passive_allowed",
            &json!({"kind": "uid", "reply": {"msgId": "m1", "atS": 1000, "used": 0}, "now_s": 1060.0})
        )
        .unwrap()["allowed"],
        json!(true)
    );

    // WeCom: normalize text/mixed/quote, compat_info skipped, classify_send_frame.
    let wc_mixed = call(
        "channels.wecom.normalize",
        &json!({
            "body": {
                "msgid": "wc-1",
                "chattype": "group",
                "chatid": "chat-1",
                "from": {"userid": "u-wc"},
                "msgtype": "mixed",
                "mixed": {"msg_item": [{"msgtype": "text", "text": {"content": "Hi"}}, {"msgtype": "image"}]},
                "quote": {"msgtype": "text", "text": {"content": "Earlier"}}
            }
        }),
    )
    .expect("wecom mixed")["inbound"]
        .clone();
    assert_eq!(wc_mixed["kind"], json!("gid"));
    assert_eq!(wc_mixed["text"], json!("Hi [image]"));
    assert_eq!(wc_mixed["quoted"]["text"], json!("Earlier"));
    assert_eq!(
        call(
            "channels.wecom.normalize",
            &json!({"body": {"compat_info": {"x": 1}, "msgid": "1", "from": {"userid": "u"}}})
        )
        .unwrap()["inbound"],
        Value::Null
    );
    assert_eq!(
        call(
            "channels.wecom.classify_send_frame",
            &json!({"frame": {"errcode": 0}})
        )
        .unwrap()["result"]["ok"],
        json!(true)
    );
    assert_eq!(
        call(
            "channels.wecom.classify_send_frame",
            &json!({"frame": null})
        )
        .unwrap()["result"]["error"]["code"],
        json!("unknown")
    );

    // Bots update validation & application.
    assert_chan_err(
        call(
            "channels.bots.validate_update",
            &json!({"channel": "wechat", "update": {"appId": "x"}, "account": {}}),
        )
        .unwrap_err(),
        "invalid_update",
        "QR login",
    );
    let qq_upd = call(
        "channels.bots.apply_update",
        &json!({
            "channel": "qq",
            "current": {},
            "update": {"enabled": true, "appId": "qq-1"},
            "app_id": "qq-1",
            "pairing_code": "PAIR-1",
            "moment_ms": 5000,
        }),
    )
    .expect("qq apply update")["account"]
        .clone();
    assert_eq!(qq_upd["enabled"], json!(true));
    assert_eq!(qq_upd["pairing"]["code"], json!("PAIR-1"));

    // Runtime ops: safe_name, store record_change (edit/recall/edit-after-recall), configure_thread,
    // ingress echo_classify & advance_watermark, host check_call & finalize_receipt, autoreply.
    assert_eq!(
        call(
            "channels.media.safe_name",
            &json!({"name": "../../evil\nfile.pdf", "fallback": "f"})
        )
        .unwrap()["name"],
        json!("evilfile.pdf")
    );

    let edit1 = call(
        "channels.store.record_change",
        &json!({
            "current": {"text": "v1", "revisions": []},
            "change": {"kind": "edit", "change_id": "chg-1", "text": "v2", "sent_at_ms": 100, "sender_id": "u1"},
            "now_ms": 100,
        }),
    )
    .expect("record edit");
    assert_eq!(edit1["outcome"], json!("recorded"));
    assert_eq!(edit1["record"]["text"], json!("v1"));
    assert_eq!(edit1["record"]["revisions"][0]["text"], json!("v2"));

    // Duplicate edit change_id is deduplicated.
    let edit_dup = call(
        "channels.store.record_change",
        &json!({
            "current": edit1["record"],
            "change": {"kind": "edit", "change_id": "chg-1", "text": "v2", "sent_at_ms": 100, "sender_id": "u1"},
            "now_ms": 150,
        }),
    )
    .expect("duplicate edit");
    assert_eq!(edit_dup["outcome"], json!("duplicate"));

    let recall1 = call(
        "channels.store.record_change",
        &json!({
            "current": edit1["record"],
            "change": {"kind": "recall", "change_id": "chg-2", "sent_at_ms": 200},
            "now_ms": 200,
        }),
    )
    .expect("record recall");
    assert_eq!(recall1["outcome"], json!("recorded"));
    assert_eq!(recall1["record"]["recalled"], json!(true));
    assert_eq!(recall1["record"]["text"], json!(""));
    assert_eq!(recall1["record"]["revisions"], json!([]));

    // Edit after recall is dropped.
    let edit_after_recall = call(
        "channels.store.record_change",
        &json!({
            "current": recall1["record"],
            "change": {"kind": "edit", "change_id": "chg-3", "text": "v3", "sent_at_ms": 300},
            "now_ms": 300,
        }),
    )
    .expect("edit after recall dropped");
    assert_eq!(edit_after_recall["outcome"], json!("dropped"));

    // Validate & apply configure_thread.
    let cfg_val = call(
        "channels.service.validate_configure_thread",
        &json!({
            "thread": "dx:uid:100",
            "has_mode": true,
            "mode": "watch",
            "has_reply_policy": true,
            "reply_policy": "draft",
            "has_note": true,
            "note": "  Prefer bullets  ",
        }),
    )
    .expect("validate configure thread");
    assert_eq!(cfg_val["clean_note"], json!("Prefer bullets"));

    let echo_cls = call(
        "channels.ingress.echo_classify",
        &json!({"owner_uid": "u1", "sender_id": "u1", "outbox_marker": "ob-1", "marker_exists": true}),
    )
    .expect("echo_classify marker");
    assert_eq!(echo_cls["echo"], json!("ob-1"));

    let wm = call(
        "channels.ingress.advance_watermark",
        &json!({"current": {"watermark": "10", "lastEventAtMs": 500}, "newest_external_id": "20", "max_sent_at_ms": 600, "title": "Chat"}),
    )
    .expect("advance watermark");
    assert_eq!(wm["record"]["watermark"], json!("20"));
    assert_eq!(wm["record"]["lastEventAtMs"], json!(600));

    // Host capabilities & receipt finalization & autoreply terminal classification.
    let fin = call(
        "channels.host.finalize_receipt",
        &json!({
            "intent": {"intentId": "in-1", "identity": "self", "part": {"type": "text"}},
            "receipt": {"intentId": "in-1", "status": "sent", "platformMessageId": "pm-1"},
        }),
    )
    .expect("finalize receipt");
    assert_eq!(fin["result"]["ok"], json!(true));
    assert_eq!(fin["result"]["externalId"], json!("pm-1"));

    // Deferred rate-limited receipt backfills retryAfterMs from the minimum descriptor window.
    let fin_rl = call(
        "channels.host.finalize_receipt",
        &json!({
            "intent": {"intentId": "in-2", "identity": "self", "part": {"type": "text"}},
            "receipt": {"intentId": "in-2", "status": "deferred", "code": "rate_limited", "detail": "slow down"},
            "descriptor": {"identities": {"self": {"rateLimits": [{"windowMs": 5000}, {"windowMs": 1500}]}}},
        }),
    )
    .expect("rate limited receipt");
    assert_eq!(fin_rl["result"]["ok"], json!(false));
    assert_eq!(fin_rl["result"]["error"]["code"], json!("rate_limited"));
    assert_eq!(fin_rl["result"]["retryAfterMs"], json!(1500));

    // Mismatched receipt intentId fails with ProtocolError -32602.
    let fin_mismatch = call(
        "channels.host.finalize_receipt",
        &json!({
            "intent": {"intentId": "in-1", "identity": "self"},
            "receipt": {"intentId": "in-other", "status": "sent"},
        }),
    )
    .unwrap_err();
    assert_eq!(fin_mismatch.error_type, "ProtocolError");
    assert_eq!(fin_mismatch.code(), Some("-32602"));

    assert_eq!(
        call(
            "channels.autoreply.classify_terminal",
            &json!({"status": "completed"})
        )
        .unwrap()["outcome"],
        json!("done")
    );
    assert_eq!(
        call(
            "channels.autoreply.classify_terminal",
            &json!({"status": "interrupted"})
        )
        .unwrap()["outcome"],
        json!("aborted")
    );
    assert_eq!(
        call(
            "channels.autoreply.classify_terminal",
            &json!({"status": "interrupted", "exec_limit": true})
        )
        .unwrap()["outcome"],
        json!("error")
    );
    assert_eq!(
        call(
            "channels.autoreply.classify_terminal",
            &json!({"cause": "invocation_stalled", "status": "failed"})
        )
        .unwrap()["outcome"],
        json!("interrupted")
    );
}

#[test]
fn runtime_media_store_service_tools_ingress_host_autoreply_and_delivery_ops() {
    // 1. Media resolve_plan (attached/keep, non-retryable failed/keep, retryable+no_port, download).
    assert_eq!(
        call(
            "channels.media.resolve_plan",
            &json!({"item": {"status": "attached"}, "has_port": true})
        )
        .unwrap()["action"],
        json!("keep")
    );
    assert_eq!(
        call("channels.media.resolve_plan", &json!({"item": {"status": "failed", "retryable": false, "source": "s"}, "has_port": true}))
            .unwrap()["action"],
        json!("keep")
    );
    assert_eq!(
        call(
            "channels.media.resolve_plan",
            &json!({"item": {"status": "pending", "source": "s"}, "has_port": false})
        )
        .unwrap()["action"],
        json!("no_port")
    );
    assert_eq!(
        call(
            "channels.media.resolve_plan",
            &json!({"item": {"status": "pending", "source": "s"}, "has_port": true})
        )
        .unwrap()["action"],
        json!("download")
    );

    // 2. Store helpers: digest, default_account, default_thread, mutate_event (media/delivery/routed/missing/unknown), outbox_item_id, set_status.
    assert_eq!(
        call("channels.store.digest", &json!({"value": "abc"})).unwrap()["digest"]
            .as_str()
            .unwrap()
            .len(),
        32
    );
    let def_acc = call(
        "channels.store.default_account",
        &json!({"channel": "dx", "now_ms": 100}),
    )
    .unwrap()["account"]
        .clone();
    assert_eq!(def_acc["enabled"], json!(false));
    assert_eq!(def_acc["status"]["state"], json!("disabled"));
    let def_thr = call(
        "channels.store.default_thread",
        &json!({"key": "dx:uid:1", "kind": "uid"}),
    )
    .unwrap()["thread"]
        .clone();
    assert_eq!(def_thr["subscribers"], json!([]));

    let m1 = call(
        "channels.store.mutate_event",
        &json!({"current": {"state": "pending"}, "kind": "media", "media": [{"kind": "image"}]}),
    )
    .unwrap()["record"]
        .clone();
    let m2 = call(
        "channels.store.mutate_event",
        &json!({"current": m1, "kind": "delivery", "delivery": {"conversationId": "c1", "kind": "turn"}}),
    )
    .unwrap()["record"]
        .clone();
    let m3 = call(
        "channels.store.mutate_event",
        &json!({"current": m2, "kind": "routed"}),
    )
    .unwrap()["record"]
        .clone();
    assert_eq!(m3["state"], json!("routed"));
    assert_eq!(m3["deliveries"].as_array().unwrap().len(), 1);
    assert_chan_err(
        call("channels.store.mutate_event", &json!({"kind": "routed"})).unwrap_err(),
        "event_missing",
        "disappeared",
    );
    assert_eq!(
        call(
            "channels.store.mutate_event",
            &json!({"current": {}, "kind": "bogus"})
        )
        .unwrap_err()
        .error_type,
        "ValueError"
    );

    let ob_id = call(
        "channels.store.outbox_item_id",
        &json!({"owner": 7, "thread": "dx:uid:1", "idempotency_key": "k1"}),
    )
    .unwrap()["item_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(ob_id.starts_with("ob") && ob_id.len() == 34);

    let st1 = call(
        "channels.store.set_status",
        &json!({"account": def_acc, "state": "connected", "detail": "ok", "connected_at_ms": 500, "now_ms": 500}),
    )
    .unwrap();
    assert_eq!(st1["changed"], json!(true));
    assert_eq!(st1["account"]["status"]["connectedAtMs"], json!(500));
    let st_noop = call(
        "channels.store.set_status",
        &json!({"account": st1["account"], "state": "connected", "detail": "ok", "now_ms": 600}),
    )
    .unwrap();
    assert_eq!(st_noop["changed"], json!(false));

    // 3. Service ops: owner_note (valid/null/overlong), thread_view, validate_channel, validate/apply configure_thread, validate_outbox_attachment.
    assert_eq!(
        call(
            "channels.service.owner_note",
            &json!({"value": "  hello  "})
        )
        .unwrap()["note"],
        json!("hello")
    );
    assert_eq!(
        call(
            "channels.service.owner_note",
            &json!({"value": "x".repeat(2000)})
        )
        .unwrap()["note"]
            .as_str()
            .unwrap()
            .len(),
        2000
    );
    assert_chan_err(
        call(
            "channels.service.owner_note",
            &json!({"value": "x".repeat(2001)}),
        )
        .unwrap_err(),
        "invalid_note",
        "at most 2000",
    );
    let tview = call(
        "channels.service.thread_view",
        &json!({"record": {"key": "dx:uid:9", "title": "Boss", "note": "vip"}, "account": {"commandChat": "dx:uid:9"}}),
    )
    .unwrap()["view"]
        .clone();
    assert_eq!(tview["isCommandChat"], json!(true));
    assert_eq!(tview["mode"], json!("command"));
    assert_eq!(
        call(
            "channels.service.validate_channel",
            &json!({"channel": "dx"})
        )
        .unwrap(),
        json!({"ok": true})
    );
    assert_chan_err(
        call(
            "channels.service.validate_channel",
            &json!({"channel": "irc"}),
        )
        .unwrap_err(),
        "invalid_channel",
        "channel must be one of",
    );
    assert_chan_err(
        call(
            "channels.service.validate_configure_thread",
            &json!({"thread": "dx:uid:9", "has_mode": true, "mode": "bogus"}),
        )
        .unwrap_err(),
        "invalid_mode",
        "mode must be one of",
    );
    assert_chan_err(
        call(
            "channels.service.validate_configure_thread",
            &json!({"thread": "dx:uid:9", "has_reply_policy": true, "reply_policy": "bogus"}),
        )
        .unwrap_err(),
        "invalid_reply_policy",
        "reply_policy must be one of",
    );
    // Switching from ignore -> watch resets watermark and sets sinceMs & modeChangedAtMs.
    let cfg_applied = call(
        "channels.service.apply_configure_thread",
        &json!({
            "thread": "dx:uid:9",
            "current": {"key": "dx:uid:9", "mode": "ignore", "watermark": "50"},
            "has_mode": true,
            "mode": "watch",
            "has_reply_policy": true,
            "reply_policy": "auto",
            "has_note": true,
            "clean_note": "fast lane",
            "now_ms": 9999,
        }),
    )
    .unwrap()["record"]
        .clone();
    assert_eq!(cfg_applied["watermark"], Value::Null);
    assert_eq!(cfg_applied["sinceMs"], json!(9999));
    assert_eq!(cfg_applied["modeChangedAtMs"], json!(9999));
    assert_eq!(cfg_applied["note"], json!("fast lane"));

    assert_eq!(
        call(
            "channels.service.validate_outbox_attachment",
            &json!({"records": [{"kind": "image", "renditionOf": null}], "index": 0})
        )
        .unwrap(),
        json!({"ok": true})
    );
    assert_chan_err(
        call(
            "channels.service.validate_outbox_attachment",
            &json!({"records": [{"kind": "file"}], "index": 0}),
        )
        .unwrap_err(),
        "not_found",
        "No original image",
    );

    // 4. Tools ops: event_view, read_target (both valid & cross-thread mismatch), wechat_status_note, confine_review (allow/refuse), send_result.
    let ev_view = call(
        "channels.tools.event_view",
        &json!({"record": {"eventId": "dx:uid:1/9", "text": "hi", "revisions": [{"text": "hi2"}], "recalled": true}}),
    )
    .unwrap()["view"]
        .clone();
    assert_eq!(ev_view["recalled"], json!(true));
    assert_eq!(ev_view["senderKind"], json!("user"));
    assert_eq!(ev_view["revisions"][0]["text"], json!("hi2"));

    let rt = call(
        "channels.tools.read_target",
        &json!({"args": {"thread": "dx:uid:1", "event_id": "dx:uid:1/99"}}),
    )
    .unwrap();
    assert_eq!(rt["external_id"], json!("99"));
    assert_chan_err(
        call(
            "channels.tools.read_target",
            &json!({"args": {"thread": "dx:uid:1", "event_id": "dx:uid:2/99"}}),
        )
        .unwrap_err(),
        "invalid_arguments",
        "different threads",
    );

    let wx_note_exp = call(
        "channels.tools.wechat_status_note",
        &json!({"item": {"id": "ob-1", "error": "context_expired", "errorDetail": "stale ctx"}}),
    )
    .unwrap()["note"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(wx_note_exp.contains("reply context expired") && wx_note_exp.contains("stale ctx"));
    let wx_note_auth = call(
        "channels.tools.wechat_status_note",
        &json!({"item": {"id": "ob-2", "error": "auth_failed"}}),
    )
    .unwrap()["note"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(wx_note_auth.contains("needs_login"));

    // confine_review allows channel_read/channel_outbox/channel_send within review + command chat, refuses outside.
    assert_eq!(
        call(
            "channels.tools.confine_review",
            &json!({"name": "channel_read", "args": {"thread": "dx:uid:100"}, "authority_threads": ["dx:uid:100"], "command_chat_threads": ["dx:uid:999"]})
        )
        .unwrap(),
        json!({"ok": true})
    );
    assert_chan_err(
        call(
            "channels.tools.confine_review",
            &json!({"name": "channel_read", "args": {"thread": "dx:uid:999"}, "authority_threads": ["dx:uid:100"], "command_chat_threads": ["dx:uid:999"]}),
        )
        .unwrap_err(),
        "outside_review",
        "read only the threads under review",
    );
    assert_eq!(
        call(
            "channels.tools.confine_review",
            &json!({"name": "channel_outbox", "args": {}, "authority_threads": ["dx:uid:100"], "command_chat_threads": ["dx:uid:999"], "outbox_item_thread": "dx:uid:999"})
        )
        .unwrap(),
        json!({"ok": true})
    );
    assert_chan_err(
        call(
            "channels.tools.confine_review",
            &json!({"name": "channel_outbox", "args": {}, "authority_threads": ["dx:uid:100"], "command_chat_threads": ["dx:uid:999"], "outbox_item_thread": "dx:uid:555"}),
        )
        .unwrap_err(),
        "outside_review",
        "read the outbox",
    );
    assert_eq!(
        call(
            "channels.tools.confine_review",
            &json!({"name": "channel_send", "args": {"thread": "dx:uid:999"}, "authority_threads": ["dx:uid:100"], "command_chat_threads": ["dx:uid:999"]})
        )
        .unwrap(),
        json!({"ok": true})
    );
    let sr_dx = call(
        "channels.tools.send_result",
        &json!({"item": {"id": "ob-1"}, "channel": "dx"}),
    )
    .unwrap();
    assert!(sr_dx["note"]
        .as_str()
        .unwrap()
        .contains("not proof of delivery"));

    // 5. Ingress ops: plan_routing (command + subscribers + observation + fallback candidate), echo_classify all branches, touch_ignored, missing_subscriber_candidates.
    let units = call(
        "channels.ingress.plan_routing",
        &json!({
            "routable": [
                {"event_id": "dx:uid:999/1", "thread": "dx:uid:999", "disposition": "command"},
                {"event_id": "dx:uid:100/2", "thread": "dx:uid:100", "disposition": "candidate"},
                {"event_id": "dx:uid:200/3", "thread": "dx:uid:200", "disposition": "candidate"},
            ],
            "threads": {
                "dx:uid:100": {"subscribers": ["sub-1"]},
                "dx:uid:200": {"subscribers": []},
            },
            "delivered": {},
            "router_id": "router-1",
        }),
    )
    .unwrap()["units"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(units.len(), 4);
    assert_eq!(units[0]["human"], json!(true));
    assert_eq!(units[1]["conversation_id"], json!("sub-1"));
    assert_eq!(units[2]["observe"]["thread"], json!("dx:uid:100"));
    assert_eq!(units[3]["conversation_id"], json!("router-1"));

    assert_eq!(
        call(
            "channels.ingress.echo_classify",
            &json!({"owner_uid": "", "sender_id": "u1"})
        )
        .unwrap()["echo"],
        Value::Null
    );
    assert_eq!(
        call(
            "channels.ingress.echo_classify",
            &json!({"owner_uid": "u1", "sender_id": "u2", "robot_echo": true})
        )
        .unwrap()["echo"],
        json!("-")
    );
    assert_eq!(
        call(
            "channels.ingress.echo_classify",
            &json!({"owner_uid": "u1", "sender_id": "u1", "stored_echo": "ob-saved"})
        )
        .unwrap()["echo"],
        json!("ob-saved")
    );
    assert_eq!(
        call("channels.ingress.echo_classify", &json!({"owner_uid": "u1", "sender_id": "u1", "outbox_marker": "ob-ghost", "marker_exists": false})).unwrap()["log"],
        json!("unknown_marker")
    );
    assert_eq!(
        call(
            "channels.ingress.echo_classify",
            &json!({"owner_uid": "u1", "sender_id": "u1", "host_sent": true})
        )
        .unwrap()["remember_host"],
        json!(true)
    );
    assert_eq!(
        call(
            "channels.ingress.echo_classify",
            &json!({"owner_uid": "u1", "sender_id": "u1", "own_connection": true})
        )
        .unwrap()["echo"],
        json!("-")
    );

    let touched = call(
        "channels.ingress.touch_ignored",
        &json!({"current": {"lastEventAtMs": 500}, "title": "Muted", "sent_at_ms": 900}),
    )
    .unwrap()["record"]
        .clone();
    assert_eq!(touched["lastEventAtMs"], json!(900));
    assert_eq!(touched["title"], json!("Muted"));

    let missing_cands = call(
        "channels.ingress.missing_subscriber_candidates",
        &json!({
            "events": [
                {"event_id": "e1", "disposition": "candidate"},
                {"event_id": "e2", "disposition": "candidate"},
                {"event_id": "e3", "disposition": "context"},
            ],
            "delivered": {"e1": [{"conversationId": "r1", "kind": "turn"}]},
            "router_id": "r1",
        }),
    )
    .unwrap()["indices"]
        .clone();
    assert_eq!(missing_cands, json!([1]));

    // 6. Renditions preview_plan, Host ops (supports, identity_for, rate_limit_remaining_ms, documented_window_ms, max_text_bytes, check_call, check_health, build_text_intent), Catchup history_query.
    let pplan = call(
        "channels.renditions.preview_plan",
        &json!({
            "records": [{"name": "deck.pptx"}, {"name": "stale.pptx"}],
            "converters": [
                {"converter": "slide_renderer"},
                {"converter": "", "reason": "它的 Tofu 幻灯片源文件在导出后改过，预览会与文件不符"},
            ]
        }),
    )
    .unwrap()["plan"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(pplan.len(), 2);
    assert!(pplan[0]["preview"]
        .as_str()
        .unwrap()
        .contains("one image per slide"));
    assert!(pplan[1]["preview"]
        .as_str()
        .unwrap()
        .contains("deck source changed"));

    let desc = json!({
        "identities": {
            "self": {"markers": true, "maxTextBytes": 4096, "formats": ["markdown"], "rateLimits": [{"windowMs": 3000}, {"windowMs": 1000}]},
            "bot": {"markers": false, "maxTextBytes": 2048, "formats": ["plain"]},
        },
        "history": {"read": true},
    });
    assert_eq!(
        call(
            "channels.host.supports",
            &json!({"descriptor": desc, "capability_path": ["history", "read"]})
        )
        .unwrap()["supported"],
        json!(true)
    );
    assert_eq!(
        call(
            "channels.host.identity_for",
            &json!({"descriptor": desc, "is_robot_thread": true})
        )
        .unwrap()["identity"],
        json!("bot")
    );
    assert_eq!(
        call(
            "channels.host.identity_for",
            &json!({"descriptor": desc, "is_robot_thread": false})
        )
        .unwrap()["identity"],
        json!("self")
    );
    assert_eq!(
        call(
            "channels.host.rate_limit_remaining_ms",
            &json!({"last_health": {"state": "rate_limited", "resumeAtMs": 5000}, "now_ms": 2000})
        )
        .unwrap()["remaining_ms"],
        json!(3000)
    );
    assert_eq!(
        call(
            "channels.host.documented_window_ms",
            &json!({"descriptor": desc, "identity": "self"})
        )
        .unwrap()["window_ms"],
        json!(1000)
    );
    assert_eq!(
        call(
            "channels.host.max_text_bytes",
            &json!({"descriptor": desc, "identity": "self"})
        )
        .unwrap()["max_text_bytes"],
        json!(4096)
    );
    // Without markers + history.read=true, max_text_bytes returns null (no split).
    assert_eq!(
        call(
            "channels.host.max_text_bytes",
            &json!({"descriptor": desc, "identity": "bot"})
        )
        .unwrap()["max_text_bytes"],
        Value::Null
    );

    let hq_wm = call(
        "channels.catchup.history_query",
        &json!({"thread_ref": {"kind": "uid", "id": "1"}, "record": {"watermark": "42"}, "frontier": 100}),
    )
    .unwrap()["query"]
        .clone();
    assert_eq!(hq_wm["afterSeq"], json!("42"));
    let hq_since = call(
        "channels.catchup.history_query",
        &json!({"thread_ref": {"kind": "uid", "id": "1"}, "record": {"sinceMs": 500}, "frontier": 200}),
    )
    .unwrap()["query"]
        .clone();
    assert_eq!(hq_since["sinceMs"], json!(500));

    let cc_ok = call(
        "channels.host.check_call",
        &json!({"method": "initialize", "descriptor": null}),
    )
    .unwrap();
    assert_eq!(cc_ok["params_def"], json!("InitializeParams"));
    let cc_uninit = call(
        "channels.host.check_call",
        &json!({"method": "send", "descriptor": null}),
    )
    .unwrap_err();
    assert_eq!(cc_uninit.error_type, "ProtocolError");
    assert_eq!(cc_uninit.code(), Some("-32002"));

    assert_eq!(
        call(
            "channels.host.check_health",
            &json!({"health": {"code": "ok", "state": "connected"}})
        )
        .unwrap()["connected"],
        json!(true)
    );
    let ch_bad = call(
        "channels.host.check_health",
        &json!({"health": {"code": "ok", "state": "disconnected"}}),
    )
    .unwrap_err();
    assert_eq!(ch_bad.error_type, "ProtocolError");
    assert_eq!(ch_bad.code(), Some("-32602"));

    let text_intent = call(
        "channels.host.build_text_intent",
        &json!({"thread": "dx:uid:1", "marker": "ob-1", "text": "hello", "identity": "self", "descriptor": desc, "reply_to": "99"}),
    )
    .unwrap()["intent"]
        .clone();
    assert_eq!(text_intent["part"]["format"], json!("markdown"));
    assert_eq!(text_intent["replyTo"]["seq"], json!("99"));

    // 7. Autoreply helpers: labels, parse_progress, notice_failure_reason/text/plan, segment_revision.
    let labels = call("channels.autoreply.labels", &json!({})).unwrap();
    assert_eq!(labels["terminal"]["done"], json!("总负责人处理完成。"));
    assert_eq!(
        call("channels.autoreply.parse_progress", &json!({"tool_name": "update_task_progress", "tool_content": r#"{"changed": true, "revision": 7}"#}))
            .unwrap()["revision"],
        json!(7)
    );
    assert_eq!(
        call(
            "channels.autoreply.parse_progress",
            &json!({"tool_name": "other", "tool_content": r#"{"changed": true, "revision": 7}"#})
        )
        .unwrap()["revision"],
        Value::Null
    );
    assert!(call(
        "channels.autoreply.notice_failure_reason",
        &json!({"task": {"_executionLimitReason": "max_steps"}, "outcome": "error"})
    )
    .unwrap()["reason"]
        .as_str()
        .unwrap()
        .contains("max_steps"));
    assert!(call("channels.autoreply.notice_failure_text", &json!({"task": {"_invocationStopReason": "stalled"}, "outcome": "interrupted", "recovering": true}))
        .unwrap()["text"]
        .as_str()
        .unwrap()
        .contains("已自动从断点继续"));
    assert_eq!(
        call(
            "channels.autoreply.segment_revision",
            &json!({"text": "hello"})
        )
        .unwrap()["revision"]
            .as_str()
            .unwrap()
            .len(),
        16
    );
    let nf_plan = call(
        "channels.autoreply.notice_failure_plan",
        &json!({
            "source": {"projection": {"origin": {"initiator": "channel", "channel": {"channel": "dx", "thread": "dx:uid:1", "eventIds": ["dx:uid:1/5"]}}}},
            "command_chat": "dx:uid:1",
            "task": {"error": {"message": "provider down"}},
            "outcome": "error",
            "recovering": false,
        }),
    )
    .unwrap();
    assert_eq!(nf_plan["enqueue"], json!(true));
    assert_eq!(nf_plan["reply_to"], json!("dx:uid:1/5"));
    assert!(nf_plan["text"].as_str().unwrap().contains("provider down"));

    // 8. Remaining delivery & assistant ops: build_command_delivery, observe_router_payload, draft_notice_text, authored_text, origin_events, notice_command_chat.
    let cmd_del = call(
        "channels.delivery.build_command_delivery",
        &json!({
            "event": {
                "event_id": "dx:uid:1/5",
                "thread": "dx:uid:1",
                "text": "Run tests",
                "sender_id": "u1",
                "sender_name": "Alice",
                "sent_at_ms": 1_700_000_000_000i64,
                "media": [{"kind": "file", "status": "attached", "attachmentId": "a1", "name": "a.txt"}],
            },
            "conversation_id": "router-1",
            "title": "Command Chat",
            "quote_text": "↪ 引用 prior",
        }),
    )
    .unwrap();
    assert_eq!(
        cmd_del["projection"]["content"],
        json!("Run tests\n[file attached: a.txt — ]")
    );
    assert_eq!(cmd_del["projection"]["origin"]["initiator"], json!("human"));
    assert_eq!(
        cmd_del["projection"]["replyQuotes"],
        json!(["↪ 引用 prior"])
    );
    assert!(cmd_del["command_id"]
        .as_str()
        .unwrap()
        .starts_with("channel-owner-"));

    let obs = call(
        "channels.delivery.observe_router_payload",
        &json!({"thread": "github:foo/bar#12", "event_ids": ["github:foo/bar#12/1"], "subscribers": ["sub-1"]}),
    )
    .unwrap();
    assert!(obs["idempotency_key"]
        .as_str()
        .unwrap()
        .starts_with("channel-observation:"));
    assert!(obs["content"]
        .as_str()
        .unwrap()
        .contains("1 event(s) of thread github:foo/bar#12"));

    let dnotice = call(
        "channels.assistant.draft_notice_text",
        &json!({"record": {"id": "ob-1", "thread": "dx:uid:1", "text": "Draft body"}, "thread_title": "Ops"}),
    )
    .unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(dnotice.contains("Ops") && dnotice.contains("Draft body"));

    assert_eq!(
        call(
            "channels.assistant.authored_text",
            &json!({"turn": {"projection": {"originalContent": "owner raw"}}})
        )
        .unwrap()["text"],
        json!("owner raw")
    );
    assert_eq!(
        call(
            "channels.assistant.origin_events",
            &json!({
                "parent": {
                    "projection": {
                        "origin": {
                            "initiator": "channel",
                            "channel": {
                                "eventIds": [
                                    "dx:uid:1/10",
                                    "dx:uid:1/10",
                                    "invalid-event-id",
                                    "github:org/repo#1/20"
                                ]
                            }
                        }
                    }
                }
            })
        )
        .unwrap()["events"],
        json!(["dx:uid:1/10", "github:org/repo#1/20"])
    );
}
