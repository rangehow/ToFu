//! End-to-end tests for Single Reporting Policy (`ReportEnvelope`),
//! cross-platform aesthetic rendering, semantic chunking, registry-driven
//! channels (Feishu/Telegram/Webhook), and the Rust `channel_protocol_v1`
//! bidirectional Stdio JSON-RPC 2.0 & Webhook host.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};
use tofu_channels_router::channels::delivery::{draft_notice_envelope, notice_command_chat_select};
use tofu_channels_router::channels::outbox::{
    semantic_chunk_ends, semantic_chunk_slices, transition_retry_unknown,
};
use tofu_channels_router::channels::platforms::{
    feishu_classify_api_error, feishu_normalize_event, telegram_classify_api_error,
    telegram_normalize_update, webhook_normalize_inbound, webhook_validate_target_url,
    wecom_classify_send_frame,
};
use tofu_channels_router::channels::protocol_host::{
    sign_webhook_payload, verify_webhook_signature, EventAckItem, EventBatch, EventBatchAck,
    Health, LookupQuery, OutboundIntent, OutboundPart, ProtocolCallbacks, ReceiptStatus,
    StdioAdapterConfig, StdioAdapterHost, ThreadRef,
};
use tofu_channels_router::channels::registry::{
    active_channels, is_bot_channel, is_known_channel, lookup, render_format_for_channel,
    RenderFormat,
};
use tofu_channels_router::channels::render::{
    format_outbox_text_for_channel, render_markdown_for_channel, render_report,
    render_report_for_channel,
};
use tofu_channels_router::channels::reporting::{
    gate_owner_copy, is_idle_heartbeat_or_noise, owner_copy_lint, sanitize_owner_copy,
    CostOverview, OwnerCopyIssue, ReportDeduplicator, ReportEnvelope, ReportEvidence, ReportMetric,
};
use tofu_channels_router::router::decision_gate::{
    DecisionLifecycleState, DecisionOption, MemoStatus, OptimisticDecisionMemo, PresenterSurface,
    RedlineCategory, StoredRedlineDecision, TimeoutFallbackAction,
};
use tofu_channels_router::router::digest::{
    build_progress_digest_envelope, render_digest_for_channel,
};
use tofu_channels_router::router::relay_forwarding::owner_question_envelope;
use tofu_channels_router::router::watchdog::signal_to_incident_envelope;
use tofu_channels_router::RpcError;

#[test]
fn registry_promotes_feishu_telegram_webhook_and_marks_dx_retired() {
    assert!(is_known_channel("feishu"));
    assert!(is_known_channel("telegram"));
    assert!(is_known_channel("webhook"));
    assert!(is_bot_channel("feishu"));
    assert!(is_bot_channel("telegram"));
    assert!(is_bot_channel("webhook"));
    assert!(lookup("dx").expect("dx spec").retired);

    let active_names: Vec<String> = active_channels().into_iter().map(|s| s.channel).collect();
    assert!(!active_names.contains(&"dx".to_string()));
    assert!(active_names.contains(&"feishu".to_string()));
    assert!(active_names.contains(&"wecom".to_string()));
    assert!(active_names.contains(&"qq".to_string()));
    assert!(active_names.contains(&"wechat".to_string()));
    assert!(active_names.contains(&"telegram".to_string()));
    assert!(active_names.contains(&"webhook".to_string()));
    assert!(active_names.contains(&"github".to_string()));

    assert_eq!(
        render_format_for_channel("wecom"),
        RenderFormat::WecomMarkdown
    );
    assert_eq!(
        render_format_for_channel("feishu"),
        RenderFormat::FeishuCard
    );
    assert_eq!(
        render_format_for_channel("wechat"),
        RenderFormat::PlainStructured
    );
    assert_eq!(
        render_format_for_channel("qq"),
        RenderFormat::PlainStructured
    );
    assert_eq!(render_format_for_channel("github"), RenderFormat::Gfm);
    assert_eq!(
        render_format_for_channel("telegram"),
        RenderFormat::TelegramHtml
    );
    assert_eq!(
        render_format_for_channel("webhook"),
        RenderFormat::WebhookJson
    );

    // Command-chat selection falls back across active channels, never stalling on dx.
    let accounts = json!({
        "feishu": {
            "enabled": true,
            "identity": { "uid": "ou_123" },
            "commandChat": "feishu:uid:mfrggzdf"
        }
    });
    assert_eq!(
        notice_command_chat_select("github", &accounts),
        "feishu:uid:mfrggzdf"
    );
}

#[test]
fn all_four_report_scenarios_render_natively_across_all_platforms() {
    let milestone = ReportEnvelope::milestone_delivery(
        "zh",
        "ToFu",
        "IM 渠道体系升级完成",
        "4 大核心目标已全部落地，跨平台渲染与断线自愈验证通过。",
        vec![
            ReportMetric {
                label: "通过测试".into(),
                value: "128/128".into(),
                delta: Some("+36".into()),
            },
            ReportMetric {
                label: "新增一等通道".into(),
                value: "飞书 / Telegram / Webhook".into(),
                delta: None,
            },
        ],
        vec![ReportEvidence {
            label: "verify-live".into(),
            detail: "SIGTERM 重启恢复 & 探针全绿".into(),
            url: Some("https://ci.example.test/runs/42".into()),
        }],
        vec!["合入 main 分支".into(), "开启飞书卡片推送".into()],
    );

    // 1. WeChat & QQ: zero raw `**`, `###`, ``` or `[label](url)` syntax.
    for ch in ["wechat", "qq"] {
        let rendered = render_report_for_channel(&milestone, ch);
        assert_eq!(rendered.format, RenderFormat::PlainStructured);
        assert!(rendered.text.contains("IM 渠道体系升级完成"));
        assert!(rendered.text.contains("──────────"));
        assert!(
            !rendered.text.contains("**"),
            "{ch} leaked raw **: {}",
            rendered.text
        );
        assert!(
            !rendered.text.contains("###"),
            "{ch} leaked raw ###: {}",
            rendered.text
        );
        assert!(
            !rendered.text.contains("```"),
            "{ch} leaked raw ```: {}",
            rendered.text
        );
        assert!(
            !rendered.text.contains("[verify-live]("),
            "{ch} leaked raw markdown link: {}",
            rendered.text
        );
    }

    // 2. WeCom: native <font color> + template_card JSON.
    let wecom = render_report_for_channel(&milestone, "wecom");
    assert_eq!(wecom.format, RenderFormat::WecomMarkdown);
    assert!(wecom.text.contains("<font color=\"info\">"));
    let card = wecom.card_json.expect("wecom template card");
    assert_eq!(card["card_type"], json!("text_notice"));

    // 3. Feishu: Interactive Card Schema 2.0 JSON.
    let feishu = render_report_for_channel(&milestone, "feishu");
    assert_eq!(feishu.format, RenderFormat::FeishuCard);
    let fcard = feishu.card_json.expect("feishu card 2.0");
    assert_eq!(fcard["schema"], json!("2.0"));
    assert_eq!(fcard["header"]["template"], json!("green"));
    assert!(fcard["body"]["elements"]
        .as_array()
        .is_some_and(|a| !a.is_empty()));

    // 4. Telegram: strict HTML escaping and <b> tags.
    let xss_incident = ReportEnvelope::incident_alert(
        "zh",
        "Watchdog",
        "Gateway <script>&alert</script>",
        "HTTP 502 from upstream attemptId=att-99999999 {\"error\":{\"message\":\"Bad Gateway\"}}",
        vec!["已自动重连网关".into()],
        false,
        None,
        Some("Telegram".into()),
    );
    let tg = render_report_for_channel(&xss_incident, "telegram");
    assert_eq!(tg.format, RenderFormat::TelegramHtml);
    assert!(
        !tg.text.contains("<script>"),
        "must escape HTML: {}",
        tg.text
    );
    assert!(tg.text.contains("&lt;script&gt;"));
    assert!(
        !tg.text.contains("att-99999999"),
        "must scrub attemptId: {}",
        tg.text
    );
    assert!(tg.text.contains("Bad Gateway"));

    // 5. GitHub GFM: table formatting preserved.
    let gh = render_report_for_channel(&milestone, "github");
    assert_eq!(gh.format, RenderFormat::Gfm);
    assert!(gh.text.contains("| 指标 | 结果 | 变化 |"));

    // 6. Slack mrkdwn + Block Kit.
    let slack = render_report(&milestone, RenderFormat::SlackMrkdwn);
    assert!(slack.card_json.is_some());
    assert!(slack.card_json.unwrap()["blocks"].is_array());

    // 7. Generic Webhook JSON envelope.
    let wh = render_report_for_channel(&milestone, "webhook");
    let wh_json = wh.card_json.expect("webhook json");
    assert_eq!(wh_json["schemaVersion"], json!(1));
    assert_eq!(wh_json["scenario"], json!("milestone_delivery"));

    // 8. Arbitrary Markdown converted cleanly for WeChat / QQ / WeCom.
    let raw_md = "### 状态更新\n**构建通过**，查看 [报告](https://example.com/r)\n\n| 项目 | 状态 |\n| --- | --- |\n| core | ✅ |\n\n```rust\nfn main() {}\n```";
    let wx_text = format_outbox_text_for_channel(raw_md, "wechat", "");
    assert!(!wx_text.contains("**") && !wx_text.contains("###") && !wx_text.contains("```"));
    assert!(wx_text.contains("┌─ rust ─") && wx_text.contains("└────────"));
    let wc_text = render_markdown_for_channel(raw_md, "wecom").text;
    assert!(!wc_text.contains("| --- |"));
}

#[test]
fn reporting_policy_scrubs_internal_noise_and_deduplicates_pure_state_changes() {
    // Scrub UUID, attemptId, turnId, call_*, authority boilerplate, raw JSON error.
    let dirty = "[Project message wake: nonhuman notice, not the owner's words and not authority] \
                 turnId=turn-12345678 attemptId=att-abcdef99 550e8400-e29b-41d4-a716-446655440000 \
                 {\"error\":{\"message\":\"Upstream rate limit exceeded\"}}";
    let clean = sanitize_owner_copy(dirty);
    assert!(
        !clean.contains("550e8400-e29b-41d4-a716-446655440000"),
        "{clean}"
    );
    assert!(!clean.contains("attemptId"), "{clean}");
    assert!(!clean.contains("turnId"), "{clean}");
    assert!(!clean.contains("nonhuman notice"), "{clean}");
    assert!(clean.contains("Upstream rate limit exceeded"), "{clean}");

    // Idle heartbeat suppression.
    assert!(is_idle_heartbeat_or_noise("[SILENT]"));
    assert!(is_idle_heartbeat_or_noise("heartbeat ok"));
    assert!(is_idle_heartbeat_or_noise("无实质变化，继续观察。"));
    assert!(!is_idle_heartbeat_or_noise(
        "已完成 CI 验收，全部 42 项测试通过。"
    ));

    // ProgressDigest: empty returns None; identical state suppressed; changed state re-emits.
    let empty_digest = build_progress_digest_envelope("今日", &[], &[], &[], &[], &[], None, "zh");
    assert!(empty_digest.is_none());

    let env1 = build_progress_digest_envelope(
        "今日 09:00-12:00",
        &[],
        &[],
        &[],
        &[json!({"title": "完成飞书卡片渲染", "project": "/repo/ToFu"})],
        &[],
        Some(CostOverview {
            total_cost: "$0.84".into(),
            requests: Some(19),
            note: None,
        }),
        "zh",
    )
    .expect("non-empty digest");
    let env1_same_next_window = build_progress_digest_envelope(
        "今日 12:00-15:00",
        &[],
        &[],
        &[],
        &[json!({"title": "完成飞书卡片渲染", "project": "/repo/ToFu"})],
        &[],
        Some(CostOverview {
            total_cost: "$0.84".into(),
            requests: Some(19),
            note: None,
        }),
        "zh",
    )
    .expect("non-empty digest");

    let mut dedup = ReportDeduplicator::new();
    assert!(render_digest_for_channel("digest:global", &env1, "feishu", &mut dedup).is_some());
    // Same substantive state in a later window MUST be suppressed (no spam!).
    assert!(render_digest_for_channel(
        "digest:global",
        &env1_same_next_window,
        "feishu",
        &mut dedup
    )
    .is_none());

    // Once new real progress happens, emit again.
    let env2 = build_progress_digest_envelope(
        "今日 12:00-15:00",
        &[],
        &[],
        &[],
        &[
            json!({"title": "完成飞书卡片渲染", "project": "/repo/ToFu"}),
            json!({"title": "完成 Telegram 适配器", "project": "/repo/ToFu"}),
        ],
        &[],
        None,
        "zh",
    )
    .expect("updated digest");
    assert!(render_digest_for_channel("digest:global", &env2, "feishu", &mut dedup).is_some());

    // Decision gate, watchdog, relay question, and draft notice all project cleanly into ReportEnvelope.
    let redline = StoredRedlineDecision {
        decision_id: "dec:1".into(),
        owner_id: 1,
        project_path: "/repo/ToFu".into(),
        coordinator_conv_id: "conv-1".into(),
        task_node_id: "node-1".into(),
        category: RedlineCategory::PublicReleaseOrPush,
        redline_evidence: "准备推送 release v2.0 至远端".into(),
        question_title: "是否发布 v2.0".into(),
        options: vec![
            DecisionOption {
                option_id: "A".into(),
                label: "立即发布".into(),
                impact_summary: "对外生效".into(),
            },
            DecisionOption {
                option_id: "B".into(),
                label: "暂缓至明天".into(),
                impact_summary: "零风险".into(),
            },
        ],
        timeout_fallback: TimeoutFallbackAction::ApplyConservativeOption {
            option_id: "B".into(),
        },
        expected_dag_revision: 1,
        context_sha256: "abc".into(),
        created_at_ms: 1000,
        state: DecisionLifecycleState::PendingOwner {
            expires_at_ms: 500_000,
            presenter_surface: PresenterSurface::StudioUnifiedInbox,
        },
    };
    let rd_rendered = render_report_for_channel(&redline.to_report_envelope("zh"), "qq");
    assert!(rd_rendered.text.contains("暂缓至明天") && !rd_rendered.text.contains("**"));

    let memo = OptimisticDecisionMemo {
        memo_id: "memo:1".into(),
        owner_id: 1,
        project_path: "/repo/ToFu".into(),
        dag_revision: 2,
        task_node_id: "node-2".into(),
        title: "默认使用暗色卡片主题".into(),
        applied_default_option: "暗色主题".into(),
        alternative_options: vec![DecisionOption {
            option_id: "light".into(),
            label: "浅色主题".into(),
            impact_summary: "白底黑字".into(),
        }],
        rework_objective_template: "Switch to {option_label}".into(),
        created_at_ms: 1000,
        status: MemoStatus::ActiveDefaultApplied,
    };
    assert!(
        render_report_for_channel(&memo.to_report_envelope("zh"), "wecom")
            .text
            .contains("暗色主题")
    );

    let wd_sig = json!({
        "signalId": "sig-42",
        "subject": { "channel": "wecom", "attemptId": "att-12345" },
        "error": { "kind": "channel_disconnected", "detail": "WebSocket ping timeout attemptId=att-12345" }
    });
    let wd_env = signal_to_incident_envelope(
        &wd_sig,
        vec!["已自动重建 WebSocket 长连接".into()],
        false,
        None,
        "zh",
    );
    let wd_rendered = render_report_for_channel(&wd_env, "wechat");
    assert!(wd_rendered.text.contains("已自动重建 WebSocket 长连接"));
    assert!(!wd_rendered.text.contains("att-12345"));

    let q_env = owner_question_envelope(
        &json!({
            "projectPath": "/repo/ToFu",
            "guidanceId": "hg_123456",
            "blocking": true,
            "question": "是否合并 PR #99？",
            "options": [{"label": "合并", "description": "CI 全绿"}, {"label": "暂缓", "description": "明日再审"}]
        }),
        "zh",
    );
    assert!(render_report_for_channel(&q_env, "feishu")
        .card_json
        .is_some());

    let draft_env = draft_notice_envelope(
        &json!({"id": "obabcdef123456", "thread": "wecom:uid:abc", "text": "您好，已修复。"}),
        "产品群",
        "zh",
    );
    assert!(render_report_for_channel(&draft_env, "wechat")
        .text
        .contains("ABCDEF"));
}

#[test]
fn semantic_chunking_preserves_code_blocks_lists_and_header_conclusion() {
    let doc = "# 里程碑完成\n核心结论：4 大目标全部验收通过。\n\n## 详情\n- 第一条较长列表说明\n  包含缩进补充说明内容\n- 第二条列表说明\n\n```rust\nfn verify() {\n    assert_eq!(2 + 2, 4);\n}\n```\n\n尾声总结完成。";

    let limit = 110;
    let slices = semantic_chunk_slices(doc, limit).expect("semantic slices");
    assert!(slices.len() >= 2, "expected multiple chunks: {slices:?}");

    // Concatenation is byte-exact and every chunk respects the UTF-8 byte cap.
    assert_eq!(slices.concat(), doc);
    for (idx, piece) in slices.iter().enumerate() {
        assert!(
            piece.len() <= limit,
            "chunk {idx} exceeded {limit} bytes ({}): {piece:?}",
            piece.len()
        );
    }

    // Chunk 0 keeps header + core conclusion together!
    assert!(
        slices[0].contains("# 里程碑完成")
            && slices[0].contains("核心结论：4 大目标全部验收通过。"),
        "chunk 0 split header from conclusion: {:?}",
        slices[0]
    );

    // The fenced code block fits within `limit` (54 bytes) and MUST stay whole in one chunk!
    let code_block = "```rust\nfn verify() {\n    assert_eq!(2 + 2, 4);\n}\n```";
    assert!(
        slices.iter().any(|s| s.contains(code_block)),
        "code block was split across chunks: {slices:?}"
    );

    // The first list item + its indented continuation MUST stay whole in one chunk!
    let list_item = "- 第一条较长列表说明\n  包含缩进补充说明内容";
    assert!(
        slices.iter().any(|s| s.contains(list_item)),
        "list item was split from its continuation: {slices:?}"
    );

    // Also verify semantic_chunk_ends agrees with slices.
    let ends = semantic_chunk_ends(doc, limit).expect("ends");
    assert_eq!(ends.len(), slices.len());
    assert_eq!(*ends.last().unwrap(), doc.chars().count());
}

#[test]
fn platform_normalizers_and_retry_unknown_transition_work_cleanly() {
    // WeCom auth errcode classification.
    let auth_frame = wecom_classify_send_frame(Some(
        &json!({"errcode": 40014, "errmsg": "invalid access_token"}),
    ));
    assert_eq!(auth_frame["error"]["code"], json!("auth_failed"));

    // Feishu event normalization + error classification.
    let feishu_ev = feishu_normalize_event(&json!({
        "event": {
            "sender": { "sender_type": "user", "sender_id": { "open_id": "ou_owner1" } },
            "message": {
                "message_id": "om_123",
                "chat_id": "oc_chat1",
                "chat_type": "p2p",
                "message_type": "text",
                "content": "{\"text\":\"hello feishu\"}",
                "create_time": "1734000000000"
            }
        }
    }));
    assert_eq!(feishu_ev["kind"], json!("uid"));
    assert_eq!(feishu_ev["peer"], json!("ou_owner1"));
    assert_eq!(feishu_ev["text"], json!("hello feishu"));
    assert_eq!(
        feishu_classify_api_error(200, 99991663, "token expired").0,
        "auth_failed"
    );
    assert_eq!(
        feishu_classify_api_error(429, 99991400, "too fast").0,
        "rate_limited"
    );

    // Telegram update normalization + error classification.
    let tg_ev = telegram_normalize_update(&json!({
        "update_id": 1001,
        "message": {
            "message_id": 42,
            "date": 1734000001,
            "chat": { "id": 987654, "type": "private" },
            "from": { "id": 987654, "is_bot": false, "first_name": "Range" },
            "text": "hi telegram"
        }
    }));
    assert_eq!(tg_ev["kind"], json!("uid"));
    assert_eq!(tg_ev["peer"], json!("987654"));
    assert_eq!(tg_ev["text"], json!("hi telegram"));
    assert_eq!(
        telegram_classify_api_error(429, "Too Many Requests").0,
        "rate_limited"
    );
    assert_eq!(
        telegram_classify_api_error(401, "Unauthorized").0,
        "auth_failed"
    );

    // Webhook URL validation, signing, and inbound normalization.
    assert!(webhook_validate_target_url("https://hooks.example.com/tofu", false).is_ok());
    assert!(webhook_validate_target_url("http://evil.example.com/hook", false).is_err());
    assert!(webhook_validate_target_url("http://127.0.0.1:8080/hook", true).is_ok());
    let sig = sign_webhook_payload("topsecret", b"{\"ok\":true}");
    assert!(verify_webhook_signature(
        "topsecret",
        b"{\"ok\":true}",
        &sig
    ));
    assert!(!verify_webhook_signature("wrong", b"{\"ok\":true}", &sig));

    let wh_ev = webhook_normalize_inbound(&json!({
        "senderId": "usr_1",
        "messageId": "wh_1",
        "text": "PAIR123",
        "sentAtS": 1734000002
    }));
    assert_eq!(wh_ev["peer"], json!("usr_1"));
    assert_eq!(wh_ev["text"], json!("PAIR123"));

    // P4 explicit owner retry transition for `unknown` outbox items.
    let unknown_item = json!({
        "id": "ob001",
        "state": "unknown",
        "error": "unknown",
        "errorDetail": "socket closed before ack"
    });
    let retried = transition_retry_unknown(&unknown_item, 1734000005000, "owner_settings")
        .expect("retry unknown")
        .expect("changed");
    assert_eq!(retried["state"], json!("queued"));
    assert_eq!(retried["error"], Value::Null);
    assert_eq!(retried["decision"]["kind"], json!("retried"));
}

struct RecordingHandler {
    batches: Arc<Mutex<Vec<EventBatch>>>,
    healths: Arc<Mutex<Vec<Health>>>,
}

impl ProtocolCallbacks for RecordingHandler {
    fn on_events(&self, batch: EventBatch) -> Result<EventBatchAck, RpcError> {
        let results: Vec<EventAckItem> = batch
            .events
            .iter()
            .map(|e| EventAckItem {
                event_id: e.event_id.clone(),
                outcome: "stored".to_string(),
            })
            .collect();
        self.batches.lock().unwrap().push(batch);
        Ok(EventBatchAck { results })
    }

    fn on_health(&self, health: Health) {
        self.healths.lock().unwrap().push(health);
    }
}

#[test]
fn stdio_adapter_host_roundtrips_jsonrpc_events_send_lookup_and_fail_closed_crash() {
    // Minimal real JSON-RPC 2.0 channel_protocol_v1 reference adapter running in a child Node process.
    let script = r#"
const rl = require('readline').createInterface({ input: process.stdin });
function write(obj) { process.stdout.write(JSON.stringify(obj) + '\n'); }
const sent = new Map();
rl.on('line', (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {
    if (msg.params.account && msg.params.account.secret) {
      write({ jsonrpc: '2.0', id: msg.id, error: { code: -32602, message: 'secret leaked into account' } });
      return;
    }
    write({
      jsonrpc: '2.0',
      id: msg.id,
      result: {
        protocolVersion: 1,
        adapter: { name: 'mock-stdio', version: '0.1.0' },
        capabilities: {
          channel: msg.params.channel,
          threadKinds: ['uid', 'gid'],
          commandChat: true,
          inbound: { mode: 'push', senderKinds: ['user'], mentions: true, quotes: true, edits: false, recalls: false, attachments: [], echoes: false },
          history: { read: true, threads: false, byMessageId: true },
          outbound: { lookup: true, idempotentResend: 'server', requiresInboundFirst: false, replyWindows: null },
          identities: {
            bot: { notifiesOwner: true, formats: ['markdown', 'card'], maxTextBytes: 4096, quoteReply: true, markers: false, attachments: {}, rateLimits: [] }
          }
        }
      }
    });
  } else if (msg.method === 'start') {
    write({ jsonrpc: '2.0', method: 'health', params: { state: 'connected', code: 'ok', detail: 'ready', atMs: 1734000000000 } });
    write({
      jsonrpc: '2.0',
      id: 'ev-1',
      method: 'events',
      params: {
        checkpoint: { cursor: 'cur-1' },
        events: [{
          type: 'message',
          eventId: 'ev-msg-1',
          thread: { kind: 'uid', id: 'u42', title: 'Owner' },
          message: { id: 'm-1', seq: '1001', timeMs: 1734000000000 },
          sender: { id: 'u42', name: 'Owner', kind: 'user' },
          parts: [{ type: 'text', text: 'ping from stdio adapter' }],
          source: 'live'
        }]
      }
    });
    write({ jsonrpc: '2.0', id: msg.id, result: { ok: true } });
  } else if (msg.method === 'send') {
    const intent = msg.params;
    if (intent.part && intent.part.text === 'CRASH_MID_SEND') {
      process.exit(1);
    }
    const receipt = {
      intentId: intent.intentId,
      status: 'sent',
      identity: intent.identity,
      platformMessageId: 'ext-' + intent.intentId
    };
    sent.set(intent.intentId, receipt);
    write({ jsonrpc: '2.0', id: msg.id, result: receipt });
  } else if (msg.method === 'lookup') {
    const r = sent.get(msg.params.intentId);
    write({ jsonrpc: '2.0', id: msg.id, result: r ? { found: true, platformMessageId: r.platformMessageId } : { found: false } });
  } else if (msg.method === 'stop') {
    write({ jsonrpc: '2.0', id: msg.id, result: { ok: true } });
    process.exit(0);
  }
});
"#;

    let batches = Arc::new(Mutex::new(Vec::new()));
    let healths = Arc::new(Mutex::new(Vec::new()));
    let handler = Arc::new(RecordingHandler {
        batches: Arc::clone(&batches),
        healths: Arc::clone(&healths),
    });

    let mut env = HashMap::new();
    env.insert(
        "TOFU_ADAPTER_SECRET".to_string(),
        "env-only-secret".to_string(),
    );
    let mut account = Map::new();
    account.insert("appId".to_string(), json!("demo-bot"));

    let host = StdioAdapterHost::spawn(
        StdioAdapterConfig {
            channel: "feishu".to_string(),
            program: "node".to_string(),
            args: vec!["-e".to_string(), script.to_string()],
            secret_env: env,
            account_config: account,
        },
        handler,
    )
    .expect("spawn stdio adapter");

    assert_eq!(host.protocol_version(), 1);
    assert!(host.capabilities().outbound.lookup);

    host.start(None).expect("start adapter");

    // Send & verify receipt + lookup reconciliation.
    let receipt = host.send(&OutboundIntent {
        intent_id: "ob-stdio-1".into(),
        idempotency_key: "ob-stdio-1".into(),
        thread: ThreadRef {
            kind: "uid".into(),
            id: "u42".into(),
            title: None,
        },
        identity: "bot".into(),
        part: OutboundPart::Text {
            format: "markdown".into(),
            text: "hello over protocol v1".into(),
        },
        reply_to: None,
    });
    assert_eq!(receipt.status, ReceiptStatus::Sent);
    assert_eq!(
        receipt.platform_message_id.as_deref(),
        Some("ext-ob-stdio-1")
    );

    let looked_up = host
        .lookup(&LookupQuery {
            intent_id: "ob-stdio-1".into(),
            idempotency_key: "ob-stdio-1".into(),
            thread: ThreadRef {
                kind: "uid".into(),
                id: "u42".into(),
                title: None,
            },
            identity: "bot".into(),
            attempted_at_ms: 1734000000000,
            client_id: None,
        })
        .expect("lookup receipt");
    assert!(looked_up.found);
    assert_eq!(
        looked_up.platform_message_id.as_deref(),
        Some("ext-ob-stdio-1")
    );

    // Inbound event & health callbacks were delivered asynchronously by the child adapter.
    assert!(!healths.lock().unwrap().is_empty());
    assert_eq!(healths.lock().unwrap()[0].state, "connected");
    assert_eq!(batches.lock().unwrap().len(), 1);
    assert_eq!(
        batches.lock().unwrap()[0].events[0].parts[0]["text"],
        json!("ping from stdio adapter")
    );

    // Mid-send child crash MUST fail closed as ReceiptStatus::Unknown (never hang, never falsely fail).
    let crashed = host.send(&OutboundIntent {
        intent_id: "ob-stdio-crash".into(),
        idempotency_key: "ob-stdio-crash".into(),
        thread: ThreadRef {
            kind: "uid".into(),
            id: "u42".into(),
            title: None,
        },
        identity: "bot".into(),
        part: OutboundPart::Text {
            format: "markdown".into(),
            text: "CRASH_MID_SEND".into(),
        },
        reply_to: None,
    });
    assert_eq!(crashed.status, ReceiptStatus::Unknown);
    assert_eq!(crashed.intent_id, "ob-stdio-crash");
}

struct NoopCallbacks;

impl ProtocolCallbacks for NoopCallbacks {
    fn on_events(&self, _batch: EventBatch) -> Result<EventBatchAck, RpcError> {
        Ok(EventBatchAck {
            results: Vec::new(),
        })
    }

    fn on_health(&self, _health: Health) {}
}

struct HealthTriggerCallbacks {
    on_health_fn: Box<dyn Fn(Health) + Send + Sync + 'static>,
}

impl ProtocolCallbacks for HealthTriggerCallbacks {
    fn on_events(&self, _batch: EventBatch) -> Result<EventBatchAck, RpcError> {
        Ok(EventBatchAck {
            results: Vec::new(),
        })
    }

    fn on_health(&self, health: Health) {
        (self.on_health_fn)(health);
    }
}

fn minimal_init_capabilities_js() -> &'static str {
    r#"{
      channel: msg.params.channel,
      threadKinds: ['uid'],
      commandChat: true,
      inbound: { mode: 'push', senderKinds: ['user'], mentions: false, quotes: false, edits: false, recalls: false, attachments: [], echoes: false },
      history: { read: false, threads: false, byMessageId: false },
      outbound: { lookup: true, idempotentResend: 'none', requiresInboundFirst: false, replyWindows: null },
      identities: {
        bot: { notifiesOwner: true, formats: ['plain'], maxTextBytes: 4096, quoteReply: false, markers: false, attachments: {}, rateLimits: [] }
      }
    }"#
}

fn spawn_node_adapter(script: String, callbacks: Arc<dyn ProtocolCallbacks>) -> StdioAdapterHost {
    StdioAdapterHost::spawn(
        StdioAdapterConfig {
            channel: "feishu".to_string(),
            program: "node".to_string(),
            args: vec!["-e".to_string(), script],
            secret_env: HashMap::new(),
            account_config: Map::new(),
        },
        callbacks,
    )
    .expect("spawn node test adapter")
}

fn force_kill_pid(pid: u32) {
    let _ = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status();
}

#[cfg(target_os = "linux")]
fn proc_entry_exists(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

#[test]
fn stdio_adapter_host_rejects_malformed_error_responses_with_internal_error_and_stays_alive() {
    let caps = minimal_init_capabilities_js();
    let script = format!(
        r#"
const rl = require('readline').createInterface({{ input: process.stdin }});
function write(obj) {{ process.stdout.write(JSON.stringify(obj) + '\n'); }}
rl.on('line', (line) => {{
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {{
    write({{ jsonrpc: '2.0', id: msg.id, result: {{ protocolVersion: 1, adapter: {{ name: 'err-mock', version: '0.1.0' }}, capabilities: {caps} }} }});
    return;
  }}
  if (msg.method === 'lookup') {{
    const key = msg.params.intentId;
    if (key === 'code-string') write({{ jsonrpc: '2.0', id: msg.id, error: {{ code: 'oops', message: 'bad code' }} }});
    else if (key === 'code-float') write({{ jsonrpc: '2.0', id: msg.id, error: {{ code: 1.5, message: 'float code' }} }});
    else if (key === 'code-float-whole') process.stdout.write('{{"jsonrpc":"2.0","id":' + msg.id + ',"error":{{"code":1.0,"message":"whole float code"}}}}\n');
    else if (key === 'code-bool') write({{ jsonrpc: '2.0', id: msg.id, error: {{ code: true, message: 'bool code' }} }});
    else if (key === 'code-null') write({{ jsonrpc: '2.0', id: msg.id, error: {{ code: null, message: 'null code' }} }});
    else if (key === 'code-missing') write({{ jsonrpc: '2.0', id: msg.id, error: {{ message: 'missing code' }} }});
    else if (key === 'data-array') write({{ jsonrpc: '2.0', id: msg.id, error: {{ code: -32004, message: 'arr data', data: [1] }} }});
    else if (key === 'data-string') write({{ jsonrpc: '2.0', id: msg.id, error: {{ code: -32004, message: 'str data', data: 'str' }} }});
    else if (key === 'data-null') write({{ jsonrpc: '2.0', id: msg.id, error: {{ code: -32004, message: 'null data', data: null }} }});
    else if (key === 'data-number') write({{ jsonrpc: '2.0', id: msg.id, error: {{ code: -32004, message: 'num data', data: 42 }} }});
    else if (key === 'data-bool') write({{ jsonrpc: '2.0', id: msg.id, error: {{ code: -32004, message: 'bool data', data: false }} }});
    else if (key === 'error-string') write({{ jsonrpc: '2.0', id: msg.id, error: 'not-an-object' }});
    else if (key === 'error-null') write({{ jsonrpc: '2.0', id: msg.id, error: null }});
    else if (key === 'valid-no-data') write({{ jsonrpc: '2.0', id: msg.id, error: {{ code: -32005, message: 'owned' }} }});
    else if (key === 'valid-obj-data') write({{ jsonrpc: '2.0', id: msg.id, error: {{ code: -32004, message: 'rate', data: {{ code: 'rate_limited' }} }} }});
    else if (key === 'ok-after-errors') write({{ jsonrpc: '2.0', id: msg.id, result: {{ found: true, platformMessageId: 'pm-9' }} }});
  }}
}});
"#
    );

    let host = spawn_node_adapter(script, Arc::new(NoopCallbacks));
    let make_query = |intent_id: &str| LookupQuery {
        intent_id: intent_id.to_owned(),
        idempotency_key: intent_id.to_owned(),
        thread: ThreadRef {
            kind: "uid".to_owned(),
            id: "u1".to_owned(),
            title: None,
        },
        identity: "bot".to_owned(),
        attempted_at_ms: 1_734_000_000_000,
        client_id: None,
    };

    for case in [
        "code-string",
        "code-float",
        "code-float-whole",
        "code-bool",
        "code-null",
        "code-missing",
        "data-array",
        "data-string",
        "data-null",
        "data-number",
        "data-bool",
        "error-string",
        "error-null",
    ] {
        let err = host
            .lookup(&make_query(case))
            .expect_err(&format!("case {case} must fail with internalError"));
        assert_eq!(err.error_type, "ProtocolError", "case={case} err={err:?}");
        assert_eq!(
            err.code(),
            Some("-32603"),
            "case={case} must fail with -32603 (internalError), got {err:?}"
        );
        assert!(err.data().is_none(), "case={case} err={err:?}");
    }

    let valid_no_data = host.lookup(&make_query("valid-no-data")).unwrap_err();
    assert_eq!(valid_no_data.code(), Some("-32005"));
    assert_eq!(valid_no_data.message, "owned");
    assert!(valid_no_data.data().is_none());

    let valid_obj_data = host.lookup(&make_query("valid-obj-data")).unwrap_err();
    assert_eq!(valid_obj_data.code(), Some("-32004"));
    assert_eq!(
        valid_obj_data.data(),
        Some(&json!({"code": "rate_limited"}))
    );

    // Binding must remain alive and keep answering subsequent requests.
    let ok = host
        .lookup(&make_query("ok-after-errors"))
        .expect("binding must stay alive after malformed error responses");
    assert!(ok.found);
    assert_eq!(ok.platform_message_id.as_deref(), Some("pm-9"));
}

#[test]
fn stdio_adapter_host_shutdown_bounds_hanging_adapter_and_reaps_child() {
    let caps = minimal_init_capabilities_js();
    let script = format!(
        r#"
const rl = require('readline').createInterface({{ input: process.stdin }});
setInterval(() => {{}}, 10000);
rl.on('line', (line) => {{
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {{
    process.stdout.write(JSON.stringify({{
      jsonrpc: '2.0',
      id: msg.id,
      result: {{ protocolVersion: 1, adapter: {{ name: 'hang-mock', version: String(process.pid) }}, capabilities: {caps} }}
    }}) + '\n');
  }}
  // Deliberately ignore 'shutdown' and never exit.
}});
"#
    );

    let host = Arc::new(spawn_node_adapter(script, Arc::new(NoopCallbacks)));
    let pid: u32 = host
        .adapter_meta()
        .version
        .parse()
        .expect("adapter pid in version");
    #[cfg(target_os = "linux")]
    assert!(proc_entry_exists(pid), "child {pid} should be running");

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let host_for_shutdown = Arc::clone(&host);
    let started = std::time::Instant::now();
    std::thread::spawn(move || {
        host_for_shutdown.shutdown();
        let _ = done_tx.send(());
    });

    if done_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .is_err()
    {
        force_kill_pid(pid);
        panic!("shutdown() hung past 5s on a non-responsive adapter");
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "shutdown() took unexpectedly long: {elapsed:?}"
    );
    #[cfg(target_os = "linux")]
    assert!(
        !proc_entry_exists(pid),
        "child {pid} must be killed and reaped (no zombie) after shutdown()"
    );
}

#[test]
fn stdio_adapter_host_shutdown_from_reader_thread_does_not_deadlock() {
    let caps = minimal_init_capabilities_js();
    let script = format!(
        r#"
const rl = require('readline').createInterface({{ input: process.stdin }});
setInterval(() => {{}}, 10000);
rl.on('line', (line) => {{
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {{
    process.stdout.write(JSON.stringify({{
      jsonrpc: '2.0',
      id: msg.id,
      result: {{ protocolVersion: 1, adapter: {{ name: 'reentrant-mock', version: String(process.pid) }}, capabilities: {caps} }}
    }}) + '\n');
  }} else if (msg.method === 'identity') {{
    process.stdout.write(JSON.stringify({{
      jsonrpc: '2.0',
      method: 'health',
      params: {{ state: 'disconnected', code: 'transport_lost', atMs: 1734000000000 }}
    }}) + '\n');
    // Never reply to identity or shutdown.
  }}
}});
"#
    );

    let host_slot: Arc<Mutex<Option<Arc<StdioAdapterHost>>>> = Arc::new(Mutex::new(None));
    let slot_for_cb = Arc::clone(&host_slot);
    let (cb_done_tx, cb_done_rx) = std::sync::mpsc::channel();
    let callbacks = Arc::new(HealthTriggerCallbacks {
        on_health_fn: Box::new(move |_health| {
            let maybe_host = slot_for_cb.lock().unwrap_or_else(|p| p.into_inner()).take();
            if let Some(h) = maybe_host {
                h.shutdown();
            }
            let _ = cb_done_tx.send(());
        }),
    });

    let host = Arc::new(spawn_node_adapter(script, callbacks));
    let pid: u32 = host
        .adapter_meta()
        .version
        .parse()
        .expect("adapter pid in version");
    *host_slot.lock().unwrap() = Some(Arc::clone(&host));

    let (call_tx, call_rx) = std::sync::mpsc::channel();
    let host_for_call = Arc::clone(&host);
    std::thread::spawn(move || {
        let _ = call_tx.send(host_for_call.identity());
    });

    if cb_done_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .is_err()
    {
        force_kill_pid(pid);
        panic!("shutdown() called from reader thread deadlocked");
    }
    let call_res = call_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap_or_else(|_| {
            force_kill_pid(pid);
            panic!("pending request was not failed after reader-thread shutdown()");
        });
    let err = call_res.expect_err("pending identity must fail on shutdown");
    assert_eq!(err.code(), Some("-32004"));
    #[cfg(target_os = "linux")]
    assert!(
        !proc_entry_exists(pid),
        "child {pid} must be killed and reaped after reader-thread shutdown()"
    );
}

#[test]
fn stdio_adapter_host_fails_pending_request_on_oversized_stdout_line_without_parsing_tail() {
    let caps = minimal_init_capabilities_js();
    let limit = tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
    let script = format!(
        r#"
const rl = require('readline').createInterface({{ input: process.stdin }});
setInterval(() => {{}}, 10000);
rl.on('line', (line) => {{
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {{
    process.stdout.write(JSON.stringify({{
      jsonrpc: '2.0',
      id: msg.id,
      result: {{ protocolVersion: 1, adapter: {{ name: 'bigline-mock', version: String(process.pid) }}, capabilities: {caps} }}
    }}) + '\n');
  }} else if (msg.method === 'identity') {{
    const oversized = 'x'.repeat({limit} + 1);
    const spoofed = JSON.stringify({{ jsonrpc: '2.0', id: msg.id, result: {{ id: 'should-never-parse' }} }});
    process.stdout.write(oversized + '\n' + spoofed + '\n');
  }}
}});
"#
    );

    let host = Arc::new(spawn_node_adapter(script, Arc::new(NoopCallbacks)));
    let pid: u32 = host
        .adapter_meta()
        .version
        .parse()
        .expect("adapter pid in version");
    let (tx, rx) = std::sync::mpsc::channel();
    let host_for_call = Arc::clone(&host);
    std::thread::spawn(move || {
        let _ = tx.send(host_for_call.identity());
    });

    let res = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap_or_else(|_| {
            force_kill_pid(pid);
            panic!("identity() did not fail promptly on oversized stdout line");
        });
    let err = res.expect_err("oversized stdout line must fail pending request and skip tail");
    assert_eq!(err.error_type, "ProtocolError");
    assert!(
        err.message.contains("exceeded"),
        "expected descriptive frame-size error, got: {err:?}"
    );
    drop(host);
}

#[test]
fn stdio_adapter_host_fails_promptly_on_newline_less_oversized_stdout_line() {
    let caps = minimal_init_capabilities_js();
    let limit = tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
    let script = format!(
        r#"
const rl = require('readline').createInterface({{ input: process.stdin }});
setInterval(() => {{}}, 10000);
rl.on('line', (line) => {{
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {{
    process.stdout.write(JSON.stringify({{
      jsonrpc: '2.0',
      id: msg.id,
      result: {{ protocolVersion: 1, adapter: {{ name: 'nonl-bigline', version: String(process.pid) }}, capabilities: {caps} }}
    }}) + '\n');
  }} else if (msg.method === 'identity') {{
    // Write MAX_FRAME_BODY_BYTES + 1 bytes with NO trailing newline and stay open.
    process.stdout.write('y'.repeat({limit} + 1));
  }}
}});
"#
    );

    let host = Arc::new(spawn_node_adapter(script, Arc::new(NoopCallbacks)));
    let pid: u32 = host
        .adapter_meta()
        .version
        .parse()
        .expect("adapter pid in version");
    let (tx, rx) = std::sync::mpsc::channel();
    let host_for_call = Arc::clone(&host);
    std::thread::spawn(move || {
        let _ = tx.send(host_for_call.identity());
    });

    let res = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap_or_else(|_| {
            force_kill_pid(pid);
            panic!("identity() waited for newline/EOF on oversized stdout line");
        });
    let err = res.expect_err("newline-less oversized line must fail pending request");
    assert_eq!(err.code(), Some("-32004"));
    assert!(err.message.contains("exceeded"), "got {err:?}");
    drop(host);
}

#[test]
fn stdio_adapter_host_drop_from_reader_thread_does_not_deadlock() {
    let caps = minimal_init_capabilities_js();
    let script = format!(
        r#"
const rl = require('readline').createInterface({{ input: process.stdin }});
setInterval(() => {{}}, 10000);
rl.on('line', (line) => {{
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {{
    process.stdout.write(JSON.stringify({{
      jsonrpc: '2.0',
      id: msg.id,
      result: {{ protocolVersion: 1, adapter: {{ name: 'drop-reentrant', version: String(process.pid) }}, capabilities: {caps} }}
    }}) + '\n');
  }} else if (msg.method === 'start') {{
    process.stdout.write(JSON.stringify({{ jsonrpc: '2.0', id: msg.id, result: {{}} }}) + '\n');
    setTimeout(() => {{
      process.stdout.write(JSON.stringify({{
        jsonrpc: '2.0',
        method: 'health',
        params: {{ state: 'disconnected', code: 'transport_lost', atMs: 1734000000000 }}
      }}) + '\n');
    }}, 50);
  }}
}});
"#
    );

    let host_slot: Arc<Mutex<Option<Arc<StdioAdapterHost>>>> = Arc::new(Mutex::new(None));
    let slot_for_cb = Arc::clone(&host_slot);
    let (main_dropped_tx, main_dropped_rx) = std::sync::mpsc::channel();
    let main_dropped_rx = Arc::new(Mutex::new(main_dropped_rx));
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let callbacks = Arc::new(HealthTriggerCallbacks {
        on_health_fn: Box::new(move |_health| {
            let _ = main_dropped_rx
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .recv_timeout(std::time::Duration::from_secs(5));
            // Drop the final Arc<StdioAdapterHost> directly on the reader thread.
            let last_ref = slot_for_cb.lock().unwrap_or_else(|p| p.into_inner()).take();
            drop(last_ref);
            let _ = done_tx.send(());
        }),
    });

    let host = Arc::new(spawn_node_adapter(script, callbacks));
    let pid: u32 = host
        .adapter_meta()
        .version
        .parse()
        .expect("adapter pid in version");
    *host_slot.lock().unwrap() = Some(Arc::clone(&host));
    host.start(None).expect("start adapter");
    drop(host);
    let _ = main_dropped_tx.send(());

    if done_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .is_err()
    {
        force_kill_pid(pid);
        panic!("Drop on reader thread deadlocked");
    }
    #[cfg(target_os = "linux")]
    assert!(
        !proc_entry_exists(pid),
        "child {pid} must be killed and reaped when dropped on reader thread"
    );
}

fn assert_owner_copy_clean(text: &str, label: &str) {
    let issues = owner_copy_lint(text);
    assert!(
        !issues.iter().any(|i| matches!(
            i,
            OwnerCopyIssue::InternalIdentifier
                | OwnerCopyIssue::InternalBoilerplate
                | OwnerCopyIssue::RawPath
                | OwnerCopyIssue::InternalToolName
                | OwnerCopyIssue::InternalJargon
        )),
        "{label} leaked internal copy: {issues:?} in {text:?}"
    );
    assert!(
        !issues.contains(&OwnerCopyIssue::MissingOwnerStatus),
        "{label} must carry a readable owner status/action: {text:?}"
    );
}

#[test]
fn owner_copy_gate_scrubs_every_report_kind_digest_item_and_notice_path() {
    let leak_hex_32 = "0123456789abcdef0123456789abcdef";
    let leak_hex_40 = "0123456789abcdef0123456789abcdef01234567";
    let leak_hex_64 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let raw_envelopes = vec![
        json!({
            "schemaVersion": 1, "language": "zh", "severity": "success", "source": "ToFu",
            "kind": {
                "scenario": "milestone_delivery",
                "title": "交付完成 ASGN9BAB0F3AE",
                "conclusion": "论文《图注意力》Figure 1 已修复，worker/asgn-7f3c9a21 完成",
                "metrics": [{"label": "Worker", "value": "3", "delta": "+1"}],
                "evidence": [{"label": "conv-a1b2c3d4e5", "detail": format!("{leak_hex_40} 通过")}],
                "nextSteps": []
            }
        }),
        json!({
            "schemaVersion": 1, "language": "zh", "severity": "action_required", "source": "ToFu",
            "kind": {
                "scenario": "decision_request",
                "title": "是否发布《论文 A》",
                "problem": "asgn-7f3c9a21 已就绪，请决定是否立即发布",
                "blocking": true,
                "recommended": {"code": "1", "label": "立即发布", "rationale": "风险可控"},
                "alternatives": [],
                "replyInstruction": "请回复「1」采用推荐方案"
            }
        }),
        json!({
            "schemaVersion": 1, "language": "zh", "severity": "info", "source": "ToFu",
            "kind": {
                "scenario": "progress_digest",
                "windowLabel": "今日",
                "health": "healthy",
                "healthSummary": "进展正常",
                "progress": [{
                    "title": "完成论文《图注意力》Figure 1 修复",
                    "detail": format!("conv-a1b2c3d4e5 在 /repo/ToFu 的 worktree 完成，摘要 {leak_hex_64}"),
                    "project": "/repo/ToFu"
                }],
                "blockers": [],
                "costOverview": {"totalCost": "$0.42"}
            }
        }),
        json!({
            "schemaVersion": 1, "language": "zh", "severity": "warning", "source": "系统监控",
            "kind": {
                "scenario": "incident_alert",
                "title": "通道重连失败 ASGN9BAB0F3AE",
                "impact": "企微连接中断 1 分钟，conv-a1b2c3d4e5 受影响",
                "selfHealingActions": ["Worker 已自动重连"],
                "ownerInterventionNeeded": false,
                "subject": "wecom"
            }
        }),
    ];
    let forbidden_tokens = [
        "ASGN9BAB0F3AE",
        "asgn-7f3c9a21",
        "worker/asgn-7f3c9a21",
        "conv-a1b2c3d4e5",
        leak_hex_40,
        leak_hex_64,
        "/repo/ToFu",
        "worktree",
        "Worker",
    ];
    for raw in &raw_envelopes {
        // Deserialization bypasses the constructors; the render boundary gate
        // must still scrub every field before building any platform payload.
        let env: ReportEnvelope = serde_json::from_value(raw.clone()).expect("valid envelope");
        for ch in [
            "wechat", "qq", "wecom", "feishu", "telegram", "github", "webhook",
        ] {
            let rendered = render_report_for_channel(&env, ch);
            for text in [rendered.text.as_str(), rendered.fallback_text.as_str()] {
                for token in forbidden_tokens {
                    assert!(
                        !text.contains(token),
                        "{ch} leaked {token:?} from scenario {}: {text:?}",
                        env.scenario_name()
                    );
                }
                assert_owner_copy_clean(text, &format!("scenario {} on {ch}", env.scenario_name()));
            }
            if let Some(card) = rendered.card_json {
                let card_str = card.to_string();
                for token in forbidden_tokens {
                    assert!(
                        !card_str.contains(token),
                        "{ch} card leaked {token:?}: {card_str}"
                    );
                }
            }
        }
    }

    // Every scenario carries explicit owner action/next-step wording.
    let milestone = ReportEnvelope::milestone_delivery(
        "zh",
        "ToFu",
        "论文修复完成",
        "Figure 1 箭头已改为水平。",
        vec![],
        vec![],
        vec![],
    );
    let rendered = render_report_for_channel(&milestone, "wechat");
    assert!(rendered.text.contains("无需操作"), "{}", rendered.text);
    assert_owner_copy_clean(&rendered.text, "milestone without next steps");

    // Draft notice, attachment failure notice, and legacy digest all pass the gate.
    let draft = tofu_channels_router::channels::delivery::draft_notice_text(
        &json!({
            "id": "obabcdef123456",
            "thread": "wecom:uid:abc",
            "text": format!("您好，Figure 1 已修复（worker/asgn-9c3e1a2b，{leak_hex_32}）"),
            "attachments": [{"name": "Figure1.pdf"}]
        }),
        "产品群",
    );
    assert!(draft.contains("回复「批准 ABCDEF」发送"), "{draft}");
    assert!(draft.contains("Figure 1 已修复"), "{draft}");
    for token in [leak_hex_32, "worker/asgn-9c3e1a2b"] {
        assert!(!draft.contains(token), "draft leaked {token:?}: {draft}");
    }
    assert_owner_copy_clean(&draft, "draft notice");

    let fail_note = tofu_channels_router::channels::outbox::attachment_failure_text(
        json!({
            "thread": "wecom:uid:abc",
            "attachments": [{"name": "Figure1.pdf", "state": "failed", "error": "not_delivered"}]
        })
        .as_object()
        .unwrap(),
        "产品群",
    );
    assert!(!fail_note.contains("wecom:uid:abc"), "{fail_note}");
    assert!(fail_note.contains("Figure1.pdf"), "{fail_note}");
    assert_owner_copy_clean(&fail_note, "attachment failure notice");

    let legacy = tofu_channels_router::router::digest::render_digest(&json!({
        "language": "zh",
        "now_ms": 1_760_000_000_000_i64,
        "stamp": "12-20 09:00",
        "questions": [{
            "question": "是否发布论文《图注意力》？",
            "blocking": true,
            "createdAt": 1_759_990_000_000_i64,
            "coordinatorId": "conv-a1b2c3d4e5",
            "default": "先发布预印本"
        }],
        "memory_graduations": [{"id": "mem-1", "summary": "Worker worktree 修复 Figure 1", "recurrence_count": 3}]
    }));
    let legacy_text = legacy["text"].as_str().expect("digest text");
    assert!(legacy_text.contains("需要你做什么"), "{legacy_text}");
    for token in ["conv-a1b2c3d4e5", "Worker", "worktree"] {
        assert!(
            !legacy_text.contains(token),
            "legacy digest leaked {token:?}: {legacy_text}"
        );
    }
    assert_owner_copy_clean(legacy_text, "legacy digest");

    // Real leaks are scrubbed by the single gate; a clean technical note is untouched.
    let clean = gate_owner_copy(
        "ASGN9BAB0F3AE worker/asgn-1a2b3c4d conv-9f8e7d6c5b 0123456789abcdef0123456789abcdef",
    );
    for token in [
        "ASGN9BAB0F3AE",
        "worker/asgn-1a2b3c4d",
        "conv-9f8e7d6c5b",
        "0123456789abcdef0123456789abcdef",
    ] {
        assert!(!clean.contains(token), "{clean}");
    }
    assert_eq!(
        sanitize_owner_copy("Figure 1 的箭头歪了，已改为水平"),
        "Figure 1 的箭头歪了，已改为水平"
    );
}

#[test]
fn progress_digest_parses_flat_watchdog_signals_groups_incidents_and_dedups_volatile_counts() {
    use tofu_channels_router::router::digest::build_progress_digest_envelope_with_graduations;

    // 42 raw flat `watchdog.signals.v1` rows (the exact live schema emitted by
    // `emit_watchdog_fault_signal`), mixed with ephemeral probes, resolved rows,
    // and contextless empty stubs — MUST NEVER render as 42 `• fault` lines or
    // impersonate owner decision blockers.
    let mut raw_faults = Vec::new();
    for i in 0..42 {
        raw_faults.push(json!({
            "id": format!("sig:turn_failure:q{i}"),
            "kind": "turn_failure",
            "conversation_id": format!("coordinator-proj-{i}"),
            "code": "quota",
            "detail": "gemini-3.6-flash (429): You exceeded your current quota",
            "project_path": "/repo/ToFu",
            "status": "open",
            "occurrences": 1,
            "last_seen_ms": 1_797_860_000_000_i64 + i as i64 * 1000,
        }));
    }
    // Noise rows that must be rejected completely:
    raw_faults.push(json!({
        "id": "sig:turn_failure:probe1",
        "kind": "turn_failure",
        "conversation_id": "ag-notools-1797147515",
        "code": "generic",
        "detail": "probe failure",
        "status": "open",
        "last_seen_ms": 1_797_860_999_000_i64,
    }));
    raw_faults.push(json!({
        "id": "sig:turn_failure:probe2",
        "kind": "turn_failure",
        "conversation_id": "codex-live-terra-1797146730",
        "code": "generic",
        "detail": "probe failure",
        "status": "open",
        "last_seen_ms": 1_797_860_999_000_i64,
    }));
    raw_faults.push(json!({
        "id": "sig:turn_failure:empty",
        "status": "open",
    }));
    raw_faults.push(json!({
        "id": "sig:turn_failure:closed",
        "kind": "turn_failure",
        "code": "quota",
        "detail": "old resolved quota error",
        "status": "resolved",
    }));

    let env_42 = build_progress_digest_envelope_with_graduations(
        "2026-12-21",
        &[],
        &[],
        &raw_faults,
        &[],
        &[],
        &[],
        None,
        "zh",
    )
    .expect("valid quota fault must build digest");

    let rendered = render_report_for_channel(&env_42, "wechat");
    assert!(
        rendered
            .text
            .starts_with("【🚨 进展简报 · 总负责人】2026-12-21\n"),
        "header must not repeat '进展简报' twice: {}",
        rendered.text
    );
    assert!(
        !rendered.text.contains("• fault"),
        "must never render meaningless '• fault': {}",
        rendered.text
    );
    assert!(
        !rendered.text.contains("阻塞与待决"),
        "system faults must render under incidents, not decision blockers: {}",
        rendered.text
    );
    assert!(
        rendered.text.contains("▍需关注的异常 (1)"),
        "42 same-class same-project faults must collapse into 1 grouped incident: {}",
        rendered.text
    );
    assert!(
        rendered.text.contains("[ToFu] 模型配额或余额不足"),
        "must render localized human-readable fault category + project: {}",
        rendered.text
    );
    assert!(
        rendered.text.contains("You exceeded your current quota"),
        "must preserve concrete error detail: {}",
        rendered.text
    );
    assert!(
        !rendered.text.contains("回复你的决定"),
        "fault-only digest must not tell owner to reply with a decision: {}",
        rendered.text
    );
    assert_owner_copy_clean(&rendered.text, "grouped flat fault digest");

    // +1 occurrence (42 -> 43) on the SAME incident class & project MUST hash to
    // the exact same `state_fingerprint()` so `ReportDeduplicator` suppresses spam!
    raw_faults.push(json!({
        "id": "sig:turn_failure:q43",
        "kind": "turn_failure",
        "conversation_id": "coordinator-proj-43",
        "code": "quota",
        "detail": "gemini-3.6-flash (429): You exceeded your current quota",
        "project_path": "/repo/ToFu",
        "status": "open",
        "occurrences": 43,
        "last_seen_ms": 1_797_860_999_999_i64,
    }));
    let env_43 = build_progress_digest_envelope_with_graduations(
        "实时进展",
        &[],
        &[],
        &raw_faults,
        &[],
        &[],
        &[],
        None,
        "zh",
    )
    .expect("43rd occurrence still builds digest");

    assert_eq!(
        env_42.state_fingerprint(),
        env_43.state_fingerprint(),
        "incrementing occurrence count on an already-reported incident must not change state_fingerprint"
    );
    let mut dedup = ReportDeduplicator::new();
    assert!(render_digest_for_channel("digest:test", &env_42, "wechat", &mut dedup).is_some());
    assert!(
        render_digest_for_channel("digest:test", &env_43, "wechat", &mut dedup).is_none(),
        "43rd occurrence of the same incident must be suppressed"
    );

    // Noise-only input (probes + resolved + contextless stubs) MUST return None!
    let noise_only = vec![
        json!({"kind": "turn_failure", "conversation_id": "final-e2e-123", "code": "generic", "status": "open"}),
        json!({"kind": "turn_failure", "conversation_id": "probe2-model", "code": "quota", "status": "open"}),
        json!({"status": "open"}),
        json!({"kind": "turn_failure", "code": "quota", "status": "resolved"}),
    ];
    assert!(
        build_progress_digest_envelope_with_graduations(
            "2026-12-21",
            &[],
            &[],
            &noise_only,
            &[],
            &[],
            &[],
            None,
            "zh"
        )
        .is_none(),
        "probes, resolved signals, and empty stubs must never produce a digest"
    );
}
