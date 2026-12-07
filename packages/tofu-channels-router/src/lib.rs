//! Pure-Rust channels and router domain engine for ToFu.
//!
//! Zero `libpython`, zero `unsafe`, zero CPU/RAM-sized worker caps.
//! Embeddable directly via the `tofu_channels_router` rlib.
#![forbid(unsafe_code)]

pub mod channels;
pub mod error;
pub mod router;
pub mod util;

pub use error::RpcError;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    struct TestDispatch;

    impl TestDispatch {
        fn new() -> Self {
            Self
        }

        fn dispatch(&mut self, op: &str, payload: &Value) -> Result<Value, RpcError> {
            if op.starts_with("channels.") {
                return crate::channels::dispatch(op, payload);
            }
            if let Some(rest) = op.strip_prefix("router.") {
                return crate::router::dispatch(rest, payload);
            }
            Err(RpcError::unknown_op(op))
        }
    }

    #[test]
    fn unknown_op_fails_closed() {
        let mut eng = TestDispatch::new();
        let err = eng
            .dispatch("router.nonexistent.op", &json!({}))
            .expect_err("unknown op fails closed");
        assert_eq!(err.error_type, "ValueError");
        assert!(err.message.contains("unknown operation"));
    }

    #[test]
    fn channels_model_and_bot_ids_roundtrip() {
        let mut eng = TestDispatch::new();

        let tk = eng
            .dispatch(
                "channels.model.parse_thread_key",
                &json!({ "text": "dx:uid:12345" }),
            )
            .expect("parse dx thread");
        assert_eq!(tk["channel"], json!("dx"));
        assert_eq!(tk["kind"], json!("uid"));
        assert_eq!(tk["external_id"], json!("12345"));

        let gh = eng
            .dispatch(
                "channels.model.parse_thread_key",
                &json!({ "text": "github:Owner/Repo#42" }),
            )
            .expect("parse github thread");
        assert_eq!(gh["channel"], json!("github"));
        assert_eq!(gh["kind"], json!("issue"));
        assert_eq!(gh["external_id"], json!("owner/repo#42"));

        let bad = eng
            .dispatch(
                "channels.model.parse_thread_key",
                &json!({ "text": "unknown:uid:1" }),
            )
            .expect_err("bad channel fails");
        assert_eq!(bad.error_type, "ChannelError");

        let cmp = eng
            .dispatch(
                "channels.model.external_id_after",
                &json!({ "left": "100", "right": "99" }),
            )
            .expect("external_id_after");
        assert_eq!(cmp["after"], json!(true));

        let code = eng
            .dispatch(
                "channels.model.approval_code",
                &json!({ "item_id": "item-abc-123" }),
            )
            .expect("approval_code");
        assert!(code["code"].as_str().unwrap_or("").len() >= 4);

        let encoded = eng
            .dispatch(
                "channels.bots_ids.encode",
                &json!({ "provider_id": "o9cq80-test@im.wechat" }),
            )
            .expect("base32 encode");
        let token = encoded["encoded"].as_str().unwrap();
        let decoded = eng
            .dispatch("channels.bots_ids.decode", &json!({ "key": token }))
            .expect("base32 decode");
        assert_eq!(decoded["decoded"], json!("o9cq80-test@im.wechat"));
    }

    #[test]
    fn channels_outbox_chunking_and_markers() {
        let mut eng = TestDispatch::new();

        // Multi-byte UTF-8 boundary chunking
        let text = "你好世界\n第二行测试内容很长很长";
        let chunks = eng
            .dispatch(
                "channels.outbox.chunk_ends",
                &json!({ "text": text, "limit": 16 }),
            )
            .expect("chunk_ends");
        let ends = chunks["ends"].as_array().unwrap();
        assert!(ends.len() >= 2);
        let mut prev = 0usize;
        let chars: Vec<char> = text.chars().collect();
        for end_val in ends {
            let end = end_val.as_u64().unwrap() as usize;
            let piece: String = chars[prev..end].iter().collect();
            assert!(piece.len() <= 16, "UTF-8 byte limit exceeded: {piece:?}");
            prev = end;
        }
        assert_eq!(prev, chars.len());

        let pm = eng
            .dispatch(
                "channels.outbox.part_marker",
                &json!({ "item_id": "outbox-1", "index": 2 }),
            )
            .expect("part_marker");
        let marker = pm["marker"].as_str().unwrap();
        let split = eng
            .dispatch("channels.outbox.split_marker", &json!({ "marker": marker }))
            .expect("split_marker");
        assert_eq!(split["item_id"], json!("outbox-1"));
        assert_eq!(split["index"], json!(2));

        let refused = eng
            .dispatch(
                "channels.outbox.require_bridge",
                &json!({ "state": "not_hosted", "channel": "wechat" }),
            )
            .expect_err("require_bridge fails closed when not hosted");
        assert_eq!(refused.error_type, "ChannelError");
    }

    #[test]
    fn channels_github_and_host_and_bots_ops() {
        let mut eng = TestDispatch::new();

        let item_id = "ob0123456789abcdef0123456789abcdef";
        let suffix = eng
            .dispatch(
                "channels.github.marker_suffix",
                &json!({ "item_id": item_id }),
            )
            .expect("marker_suffix");
        let body = format!("Hello world{}", suffix["suffix"].as_str().unwrap());
        let extracted = eng
            .dispatch("channels.github.outbox_marker", &json!({ "body": body }))
            .expect("outbox_marker");
        assert_eq!(extracted["marker"], json!(item_id));

        let mentioned = eng
            .dispatch(
                "channels.github.mentions",
                &json!({ "body": "Please check `@alice` and ```\n@alice\n```\n@alice!", "login": "alice" }),
            )
            .expect("mentions");
        assert_eq!(mentioned["mentioned"], json!(true));

        let code_only = eng
            .dispatch(
                "channels.github.mentions",
                &json!({ "body": "Only in code: `@alice`", "login": "alice" }),
            )
            .expect("mentions ignored in code");
        assert_eq!(code_only["mentioned"], json!(false));

        let due = eng
            .dispatch(
                "channels.github.due_work",
                &json!({
                    "now": 10_000,
                    "next_poll_at": 15_000,
                    "poll_requested": false,
                    "outbox_pending": false,
                    "blocked_until": 0,
                }),
            )
            .expect("due_work");
        assert_eq!(due["run_poll"], json!(false));
        assert_eq!(due["wait_seconds"], json!(5.0));

        let host_sup = eng
            .dispatch(
                "channels.host.supports",
                &json!({
                    "descriptor": { "history": { "read": true } },
                    "capability_path": ["history", "read"],
                }),
            )
            .expect("host.supports");
        assert_eq!(host_sup["supported"], json!(true));

        let code_ok = eng
            .dispatch(
                "channels.bots.code_matches",
                &json!({ "text": " ab cd-12 ", "code": "ABCD-12" }),
            )
            .expect("bots.code_matches");
        assert_eq!(code_ok["matches"], json!(true));

        let q = eng
            .dispatch(
                "channels.catchup.history_query",
                &json!({
                    "thread_ref": { "kind": "uid", "id": "u1" },
                    "record": { "sinceMs": 2000 },
                    "frontier": 5000,
                }),
            )
            .expect("catchup.history_query");
        assert_eq!(q["query"]["sinceMs"], json!(5000));
    }

    #[test]
    fn router_digest_languages_and_render() {
        let mut eng = TestDispatch::new();
        for lang in ["zh", "en", "ja", "ko", "fr", "de", "ru"] {
            let res = eng
                .dispatch(
                    "router.digest_messages.messages",
                    &json!({ "language": lang }),
                )
                .expect("catalog exists");
            assert_eq!(res["language"], json!(lang));
            assert!(res["messages"]["title"].as_str().unwrap_or("").len() > 2);
        }
        let fallback = eng
            .dispatch(
                "router.digest_messages.messages",
                &json!({ "language": "xx-unknown" }),
            )
            .expect("unknown fallback");
        assert!(!fallback["messages"]["title"]
            .as_str()
            .unwrap_or("")
            .is_empty());

        let silent = eng
            .dispatch(
                "router.digest.render",
                &json!({
                    "language": "en",
                    "questions": [],
                    "overdue": [],
                    "faults": [],
                    "deliveries": [],
                    "silent": [],
                }),
            )
            .expect("empty digest");
        assert_eq!(silent["text"], serde_json::Value::Null);
    }

    #[test]
    fn router_portfolio_and_forwarding_and_owner_ops() {
        let mut eng = TestDispatch::new();

        let ranked = eng
            .dispatch(
                "router.portfolio.rank",
                &json!({
                    "candidates": [
                        {
                            "opportunityId": "op-low",
                            "state": "proposed",
                            "value": { "amount": 10.0, "probability": 0.5, "unit": "cny_per_day" },
                            "validation": { "cost": { "gpuHours": 10.0 } },
                            "createdAt": 100,
                        },
                        {
                            "opportunityId": "op-high",
                            "state": "proposed",
                            "value": { "amount": 500.0, "probability": 0.9, "unit": "cny_per_day" },
                            "validation": { "cost": { "gpuHours": 5.0 } },
                            "createdAt": 200,
                        },
                    ]
                }),
            )
            .expect("portfolio.rank");
        let order = ranked["ranked"].as_array().unwrap();
        assert_eq!(order[0]["opportunity"]["opportunityId"], json!("op-high"));

        let qids = eng
            .dispatch(
                "router.forwarding.answered_questions_in_note",
                &json!({ "note": "Regarding hg_abcdef123456 and hg_001122334455" }),
            )
            .expect("answered_questions_in_note");
        let ids = qids["question_ids"].as_array().unwrap();
        assert_eq!(ids.len(), 2);

        let quiet = eng
            .dispatch(
                "router.misc.held.quiet_hours_active",
                &json!({ "hour": 23, "minute": 30, "start": "22:00", "end": "07:00" }),
            )
            .expect("quiet_hours midnight wrap");
        assert_eq!(quiet["active"], json!(true));

        let seeds = eng
            .dispatch("router.misc.home.seeds", &json!({}))
            .expect("home.seeds");
        assert!(seeds["readme"]
            .as_str()
            .unwrap()
            .contains("Global Router home"));
        assert!(seeds["resources"]
            .as_str()
            .unwrap()
            .contains("# Owner resource registry"));

        let wire = eng
            .dispatch(
                "router.misc.exec_health.wire",
                &json!({
                    "facts": {
                        "state": "observed",
                        "turn_id": "t1",
                        "status": "completed",
                        "authority_withdrawn": false,
                    }
                }),
            )
            .expect("exec_health.wire");
        assert_eq!(wire["wire"]["turnId"], json!("t1"));
        assert_eq!(wire["wire"]["authorityWithdrawn"], json!(false));
    }

    #[test]
    fn router_watchdog_and_office_facts_ops() {
        let mut eng = TestDispatch::new();

        let sid = eng
            .dispatch(
                "router.watchdog.signals.signal_id",
                &json!({ "owner": 7, "source": "storage", "identity": ["fence", 1000] }),
            )
            .expect("signal_id");
        let sid_str = sid["signal_id"].as_str().unwrap();
        assert_eq!(sid_str.len(), 32);
        assert!(sid_str.chars().all(|c| c.is_ascii_hexdigit()));

        let fence = eng
            .dispatch(
                "router.watchdog.storage.build_fence",
                &json!({
                    "episode": {
                        "since": 1700000000.0,
                        "until": 1700000045.0,
                        "cause": "probe_timeout",
                        "restartAttempts": 2,
                    }
                }),
            )
            .expect("storage.build_fence");
        assert_eq!(fence["error"]["kind"], json!("storage_fenced"));
        assert!(fence["error"]["detail"].as_str().unwrap().contains("45s"));

        let bad_fence = eng
            .dispatch(
                "router.watchdog.storage.build_fence",
                &json!({ "episode": { "since": "not a time" } }),
            )
            .expect_err("non-numeric since fails closed");
        assert_eq!(bad_fence.error_type, "ValueError");

        let diff = eng
            .dispatch(
                "router.office_facts.commit_diff",
                &json!({
                    "facts": {},
                    "groups_index": {},
                    "groups": {
                        "busy": {
                            "busy:c1": { "key": "busy:c1", "kind": "busy", "conversationId": "c1" }
                        }
                    }
                }),
            )
            .expect("office_facts.commit_diff");
        let changes = diff["changes"].as_array().unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0][0], json!("set"));
    }

    #[test]
    fn channels_policy_and_codec_and_platforms() {
        let mut eng = TestDispatch::new();

        let mode = eng
            .dispatch(
                "channels.policy.effective_mode",
                &json!({
                    "thread": "dx:uid:12345",
                    "thread_record": {},
                    "account": { "commandChat": "dx:uid:12345" },
                }),
            )
            .expect("effective_mode command chat");
        assert_eq!(mode["mode"], json!("command"));

        let seq = eng
            .dispatch(
                "channels.qq.msg_seq",
                &json!({ "item_id": "ob0123456789abcdef0123456789abcdef" }),
            )
            .expect("qq.msg_seq");
        assert!(seq["seq"].as_i64().unwrap() >= 1);

        let wc = eng
            .dispatch(
                "channels.wecom.normalize",
                &json!({
                    "body": {
                        "msgid": "m1",
                        "chattype": "single",
                        "from": { "userid": "u1" },
                        "msgtype": "text",
                        "text": { "content": "  hello wecom  " },
                    }
                }),
            )
            .expect("wecom.normalize");
        assert_eq!(wc["inbound"]["text"], json!("hello wecom"));
        assert_eq!(wc["inbound"]["kind"], json!("uid"));

        let cv = eng
            .dispatch("channels.wechat.client_version", &json!({}))
            .expect("wechat.client_version");
        assert!(!cv["version"].as_str().unwrap_or("").is_empty());
    }

    #[test]
    fn router_owner_settings_and_relay_and_watchdog_due_time() {
        let mut eng = TestDispatch::new();

        let rendered = eng
            .dispatch(
                "router.relay.render_notice",
                &json!({
                    "report": {
                        "projectPath": "/tmp/demo",
                        "coordinatorId": "conv-1",
                        "kind": "progress",
                        "turnId": "turn-1",
                        "title": "Build green",
                        "message": "All checks passed",
                    }
                }),
            )
            .expect("relay.render_notice");
        let subj = eng
            .dispatch(
                "router.relay.notice_subject",
                &json!({ "text": rendered["text"] }),
            )
            .expect("relay.notice_subject");
        assert!(subj["subject"]
            .as_str()
            .unwrap_or("")
            .contains("Build green"));

        let due = eng
            .dispatch(
                "router.watchdog.review.due_time",
                &json!({ "now_iso": "2026-11-18T10:15:30", "after_minutes": 10 }),
            )
            .expect("review.due_time");
        assert_eq!(due["schedule"], json!("once:2026-11-18 10:25"));

        let ver = eng
            .dispatch(
                "channels.contract.negotiate_version",
                &json!({ "spoken": [1, 99] }),
            )
            .expect("negotiate_version");
        assert_eq!(ver["version"], json!(1));
    }
}
