//! Cross-platform aesthetic rendering pipeline driven by `x-channelTraits`.
//!
//! Renders either a strongly-typed [`ReportEnvelope`] or arbitrary Markdown into
//! the target platform's native aesthetic representation:
//! - **WeCom (`wecom_markdown`)**: WeCom Markdown subset (`<font color="...">`
//!   status badges, bold, quotes, tables transformed into clean bullets) plus
//!   optional `template_card` JSON for `ReportEnvelope`.
//! - **Feishu / Lark (`feishu_card`)**: Feishu Interactive Card Schema 2.0 JSON
//!   with severity-tinted header template, structured markdown blocks, dividers,
//!   and note footer, plus clean markdown fallback.
//! - **WeChat / QQ (`plain_structured`)**: Clean visual hierarchy (`【标题】`,
//!   `▍小节`, `──────────` separators, status badges, `┌─ code ─` boxes) with
//!   ZERO exposed `**`, `###`, `__`, or raw `[label](url)` Markdown syntax.
//! - **GitHub (`gfm`)**: Full GitHub Flavored Markdown with tables and checklists.
//! - **Telegram (`telegram_html`)**: Bot API `HTML` (`<b>`, `<i>`, `<code>`,
//!   `<pre>`, `<blockquote>`, `<a href="...">`) with strict XML escaping.
//! - **Slack (`slack_mrkdwn`)**: Native Slack mrkdwn plus Block Kit JSON.
//! - **Webhook (`webhook_json`)**: Canonical structured JSON envelope carrying
//!   the full IR, markdown, and plain-structured text.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::channels::registry::{render_format_for_channel, RenderFormat};
use crate::channels::reporting::{
    sanitize_owner_copy, DigestHealth, ReportEnvelope, ReportKind, ReportSeverity,
};

const PLAIN_DIVIDER: &str = "──────────";

/// Rendered cross-platform payload ready for outbox delivery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderedMessage {
    pub format: RenderFormat,
    /// Primary text payload formatted for `format` (Markdown, WeCom Markdown,
    /// Telegram HTML, Slack mrkdwn, clean plain-structured text, or JSON string
    /// for Webhook fallback).
    pub text: String,
    /// Platform-native structured card / Block Kit / Webhook JSON payload when
    /// the target platform supports structured cards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_json: Option<Value>,
    /// Always-safe clean plain-structured fallback text (no raw `**` or HTML).
    pub fallback_text: String,
}

/// Render a strongly-typed [`ReportEnvelope`] for the given channel ID using
/// its `x-channelTraits` `renderFormat`.
pub fn render_report_for_channel(envelope: &ReportEnvelope, channel: &str) -> RenderedMessage {
    render_report(envelope, render_format_for_channel(channel))
}

/// Render a strongly-typed [`ReportEnvelope`] for an explicit [`RenderFormat`].
pub fn render_report(envelope: &ReportEnvelope, format: RenderFormat) -> RenderedMessage {
    // Single owner-copy publish gate: even a raw/deserialized envelope is
    // normalized across every field before any platform payload is built.
    let gated = envelope.sanitized();
    let envelope = &gated;
    let fallback_text = render_report_plain(envelope);
    match format {
        RenderFormat::PlainStructured => RenderedMessage {
            format,
            text: fallback_text.clone(),
            card_json: None,
            fallback_text,
        },
        RenderFormat::WecomMarkdown => RenderedMessage {
            format,
            text: render_report_wecom_markdown(envelope),
            card_json: Some(build_wecom_template_card(envelope)),
            fallback_text,
        },
        RenderFormat::FeishuCard => {
            let md = render_report_markdown(envelope, false);
            RenderedMessage {
                format,
                text: md,
                card_json: Some(build_feishu_interactive_card(envelope)),
                fallback_text,
            }
        }
        RenderFormat::Gfm => RenderedMessage {
            format,
            text: render_report_markdown(envelope, true),
            card_json: None,
            fallback_text,
        },
        RenderFormat::Markdown => RenderedMessage {
            format,
            text: render_report_markdown(envelope, false),
            card_json: None,
            fallback_text,
        },
        RenderFormat::TelegramHtml => {
            let md = render_report_markdown(envelope, false);
            RenderedMessage {
                format,
                text: markdown_to_telegram_html(&md),
                card_json: None,
                fallback_text,
            }
        }
        RenderFormat::SlackMrkdwn => {
            let md = render_report_markdown(envelope, false);
            RenderedMessage {
                format,
                text: markdown_to_slack_mrkdwn(&md),
                card_json: Some(build_slack_block_kit(envelope)),
                fallback_text,
            }
        }
        RenderFormat::WebhookJson => {
            let md = render_report_markdown(envelope, true);
            let card = build_webhook_payload(envelope, &md, &fallback_text);
            RenderedMessage {
                format,
                text: fallback_text.clone(),
                card_json: Some(card),
                fallback_text,
            }
        }
    }
}

/// Render free-form Markdown text for the given channel ID according to
/// `x-channelTraits` (used by the outbox pipeline for conversational replies).
pub fn render_markdown_for_channel(markdown: &str, channel: &str) -> RenderedMessage {
    render_markdown(markdown, render_format_for_channel(channel))
}

/// Render free-form Markdown text for an explicit [`RenderFormat`].
pub fn render_markdown(markdown: &str, format: RenderFormat) -> RenderedMessage {
    let fallback_text = markdown_to_plain_structured(markdown);
    match format {
        RenderFormat::PlainStructured => RenderedMessage {
            format,
            text: fallback_text.clone(),
            card_json: None,
            fallback_text,
        },
        RenderFormat::WecomMarkdown => RenderedMessage {
            format,
            text: markdown_to_wecom_markdown(markdown),
            card_json: None,
            fallback_text,
        },
        RenderFormat::FeishuCard => {
            let card = build_feishu_markdown_card(markdown);
            RenderedMessage {
                format,
                text: markdown.to_owned(),
                card_json: Some(card),
                fallback_text,
            }
        }
        RenderFormat::Gfm | RenderFormat::Markdown => RenderedMessage {
            format,
            text: markdown.to_owned(),
            card_json: None,
            fallback_text,
        },
        RenderFormat::TelegramHtml => RenderedMessage {
            format,
            text: markdown_to_telegram_html(markdown),
            card_json: None,
            fallback_text,
        },
        RenderFormat::SlackMrkdwn => RenderedMessage {
            format,
            text: markdown_to_slack_mrkdwn(markdown),
            card_json: None,
            fallback_text,
        },
        RenderFormat::WebhookJson => {
            let card = json!({
                "schemaVersion": 1,
                "type": "message",
                "markdown": markdown,
                "plainText": fallback_text,
            });
            RenderedMessage {
                format,
                text: fallback_text.clone(),
                card_json: Some(card),
                fallback_text,
            }
        }
    }
}

/// Apply channel-appropriate text formatting while preserving an optional
/// leading disclosure prefix such as `[Tofu 代发] ` verbatim.
pub fn format_outbox_text_for_channel(raw_text: &str, channel: &str, disclosure: &str) -> String {
    let format = render_format_for_channel(channel);
    if matches!(format, RenderFormat::Gfm | RenderFormat::Markdown) {
        return raw_text.to_owned();
    }
    let trimmed_disclosure = disclosure.trim();
    let (prefix, body) = if !trimmed_disclosure.is_empty() {
        if let Some(rest) = raw_text.strip_prefix(trimmed_disclosure) {
            let sep = if rest.starts_with('\n') {
                "\n"
            } else if rest.starts_with(' ') {
                " "
            } else {
                ""
            };
            (
                format!("{trimmed_disclosure}{sep}"),
                rest.strip_prefix(sep).unwrap_or(rest),
            )
        } else {
            (String::new(), raw_text)
        }
    } else {
        (String::new(), raw_text)
    };
    let rendered = render_markdown(body, format);
    if prefix.is_empty() {
        rendered.text
    } else {
        format!("{prefix}{}", rendered.text)
    }
}

// ── Badge & localized labels ────────────────────────────────────────────────

fn is_zh(lang: &str) -> bool {
    lang.eq_ignore_ascii_case("zh")
}

fn severity_badge(severity: ReportSeverity, kind: &ReportKind) -> &'static str {
    match kind {
        ReportKind::MilestoneDelivery { .. } => "✅",
        ReportKind::DecisionRequest { blocking: true, .. } => "⏸",
        ReportKind::DecisionRequest {
            blocking: false, ..
        } => "💡",
        ReportKind::ProgressDigest { health, .. } => match health {
            DigestHealth::Healthy => "📋",
            DigestHealth::Attention => "⚠️",
            DigestHealth::Degraded => "🚨",
        },
        ReportKind::IncidentAlert {
            owner_intervention_needed,
            ..
        } => {
            if *owner_intervention_needed {
                "🚨"
            } else {
                "⚠️"
            }
        }
    }
    .tap_severity(severity)
}

trait BadgeExt {
    fn tap_severity(self, _severity: ReportSeverity) -> Self;
}
impl BadgeExt for &'static str {
    fn tap_severity(self, _severity: ReportSeverity) -> Self {
        self
    }
}

fn wecom_color(severity: ReportSeverity) -> &'static str {
    match severity {
        ReportSeverity::Success => "info",
        ReportSeverity::Warning | ReportSeverity::Critical | ReportSeverity::ActionRequired => {
            "warning"
        }
        ReportSeverity::Info => "comment",
    }
}

fn feishu_header_template(severity: ReportSeverity) -> &'static str {
    match severity {
        ReportSeverity::Success => "green",
        ReportSeverity::Info => "blue",
        ReportSeverity::ActionRequired => "orange",
        ReportSeverity::Warning => "yellow",
        ReportSeverity::Critical => "red",
    }
}

fn scenario_label(env: &ReportEnvelope) -> &'static str {
    let zh = is_zh(&env.language);
    match &env.kind {
        ReportKind::MilestoneDelivery { .. } => {
            if zh {
                "交付完成"
            } else {
                "Milestone Delivered"
            }
        }
        ReportKind::DecisionRequest { blocking, .. } => match (zh, *blocking) {
            (true, true) => "待拍板决策",
            (true, false) => "决策备忘",
            (false, true) => "Decision Required",
            (false, false) => "Decision Memo",
        },
        ReportKind::ProgressDigest { .. } => {
            if zh {
                "进展简报"
            } else {
                "Progress Digest"
            }
        }
        ReportKind::IncidentAlert {
            owner_intervention_needed,
            ..
        } => match (zh, *owner_intervention_needed) {
            (true, true) => "告警 · 需你介入",
            (true, false) => "告警 · 已自动处置",
            (false, true) => "Incident · Action Needed",
            (false, false) => "Incident · Self-Healed",
        },
    }
}

/// Avoid repeating the scenario tag twice in headings such as
/// `【🚨 进展简报 · 总负责人】进展简报 · 实时进展` -> `【🚨 进展简报 · 总负责人】实时进展`.
fn header_headline(env: &ReportEnvelope, tag: &str) -> String {
    let headline = env.headline();
    if headline == tag {
        String::new()
    } else if let Some(rest) = headline.strip_prefix(&format!("{tag} · ")) {
        rest.to_owned()
    } else {
        headline
    }
}

fn progress_digest_owner_action(zh: bool, has_blockers: bool, has_incidents: bool) -> String {
    match (zh, has_blockers, has_incidents) {
        (true, true, true) => {
            "请查看上面的待决项并回复你的决定，同时留意上方异常说明。".to_owned()
        }
        (true, true, false) => "请查看上面的阻塞项并回复你的决定。".to_owned(),
        (true, false, true) => {
            "请根据上方异常说明排查（如配额、授权或通道状态），或直接回复指令让我处理。".to_owned()
        }
        (true, false, false) => "无需操作，进展正常。".to_owned(),
        (false, true, true) => {
            "Review the blockers above and reply with your decision; also check the incidents listed.".to_owned()
        }
        (false, true, false) => "Review the blockers above and reply with your decision.".to_owned(),
        (false, false, true) => {
            "Check the incident details above (e.g. quota, credentials, or channel status), or reply with instructions.".to_owned()
        }
        (false, false, false) => "No action needed — progress is normal.".to_owned(),
    }
}

// ── Plain-structured renderer (WeChat / QQ: zero raw Markdown) ──────────────

fn render_report_plain(env: &ReportEnvelope) -> String {
    let zh = is_zh(&env.language);
    let badge = severity_badge(env.severity, &env.kind);
    let tag = scenario_label(env);
    let headline = header_headline(env, tag);
    let mut sections: Vec<String> = Vec::new();

    let header = match (env.source.is_empty(), headline.is_empty()) {
        (true, true) => format!("【{badge} {tag}】\n{PLAIN_DIVIDER}"),
        (true, false) => format!("【{badge} {tag}】{headline}\n{PLAIN_DIVIDER}"),
        (false, true) => format!("【{badge} {tag} · {}】\n{PLAIN_DIVIDER}", env.source),
        (false, false) => format!(
            "【{badge} {tag} · {}】{headline}\n{PLAIN_DIVIDER}",
            env.source
        ),
    };
    sections.push(header);

    match &env.kind {
        ReportKind::MilestoneDelivery {
            conclusion,
            metrics,
            evidence,
            next_steps,
            ..
        } => {
            if !conclusion.is_empty() {
                let lbl = if zh { "结论" } else { "Conclusion" };
                sections.push(format!(
                    "▍{lbl}\n{}",
                    markdown_to_plain_structured(conclusion)
                ));
            }
            if !metrics.is_empty() {
                let lbl = if zh { "量化成果" } else { "Key Outcomes" };
                let mut lines = vec![format!("▍{lbl}")];
                for m in metrics {
                    match &m.delta {
                        Some(d) => lines.push(format!("• {}：{} ({})", m.label, m.value, d)),
                        None => lines.push(format!("• {}：{}", m.label, m.value)),
                    }
                }
                sections.push(lines.join("\n"));
            }
            if !evidence.is_empty() {
                let lbl = if zh { "验收证据" } else { "Verification" };
                let mut lines = vec![format!("▍{lbl}")];
                for ev in evidence {
                    match &ev.url {
                        Some(u) => lines.push(format!("• {}：{} ({})", ev.label, ev.detail, u)),
                        None => lines.push(format!("• {}：{}", ev.label, ev.detail)),
                    }
                }
                sections.push(lines.join("\n"));
            }
            let lbl = if zh { "下一步" } else { "Next Steps" };
            let mut lines = vec![format!("▍{lbl}")];
            if next_steps.is_empty() {
                lines.push(if zh {
                    "无需操作，交付已完成。".to_owned()
                } else {
                    "No action needed — delivered.".to_owned()
                });
            } else {
                for (i, step) in next_steps.iter().enumerate() {
                    lines.push(format!("{}. {}", i + 1, markdown_to_plain_structured(step)));
                }
            }
            sections.push(lines.join("\n"));
        }
        ReportKind::DecisionRequest {
            problem,
            blocking,
            recommended,
            alternatives,
            reply_instruction,
            ..
        } => {
            let status_note = match (zh, *blocking) {
                (true, true) => "当前已暂停，等待你的拍板",
                (true, false) => "已先按推荐默认推进，可随时回复覆盖",
                (false, true) => "Paused pending your decision",
                (false, false) => "Proceeding with recommended default unless you override",
            };
            sections.push(format!(
                "{}\n（{status_note}）",
                markdown_to_plain_structured(problem)
            ));

            let rec_lbl = if zh { "推荐方案" } else { "Recommended" };
            let mut opt_lines = vec![format!("▍{rec_lbl}")];
            if recommended.rationale.is_empty() {
                opt_lines.push(format!("★ [{}] {}", recommended.code, recommended.label));
            } else {
                opt_lines.push(format!(
                    "★ [{}] {} — {}",
                    recommended.code, recommended.label, recommended.rationale
                ));
            }
            if !alternatives.is_empty() {
                let alt_lbl = if zh { "备选方案" } else { "Alternatives" };
                opt_lines.push(format!("▍{alt_lbl}"));
                for alt in alternatives {
                    if alt.rationale.is_empty() {
                        opt_lines.push(format!("• [{}] {}", alt.code, alt.label));
                    } else {
                        opt_lines.push(format!(
                            "• [{}] {} — {}",
                            alt.code, alt.label, alt.rationale
                        ));
                    }
                }
            }
            sections.push(opt_lines.join("\n"));

            if !reply_instruction.is_empty() {
                let lbl = if zh { "回复指令" } else { "How to Reply" };
                sections.push(format!(
                    "{PLAIN_DIVIDER}\n▍{lbl}：{}",
                    markdown_to_plain_structured(reply_instruction)
                ));
            }
        }
        ReportKind::ProgressDigest {
            health,
            health_summary,
            progress,
            blockers,
            incidents,
            memory_graduations,
            cost_overview,
            silent_projects,
            ..
        } => {
            let h_icon = match health {
                DigestHealth::Healthy => "🟢",
                DigestHealth::Attention => "🟡",
                DigestHealth::Degraded => "🔴",
            };
            let h_lbl = if zh { "全局健康度" } else { "Health" };
            sections.push(format!("▍{h_lbl}：{h_icon} {health_summary}"));

            if !progress.is_empty() {
                let lbl = if zh { "真实推进" } else { "Progress" };
                let mut lines = vec![format!("▍{lbl} ({})", progress.len())];
                for item in progress {
                    lines.push(format_digest_item_plain(item));
                }
                sections.push(lines.join("\n"));
            }
            if !blockers.is_empty() {
                let lbl = if zh { "阻塞与待决" } else { "Blockers" };
                let mut lines = vec![format!("▍{lbl} ({})", blockers.len())];
                for item in blockers {
                    lines.push(format_digest_item_plain(item));
                }
                sections.push(lines.join("\n"));
            }
            if !incidents.is_empty() {
                let lbl = if zh {
                    "需关注的异常"
                } else {
                    "Incidents"
                };
                let mut lines = vec![format!("▍{lbl} ({})", incidents.len())];
                for item in incidents {
                    lines.push(format_digest_item_plain(item));
                }
                sections.push(lines.join("\n"));
            }
            if !memory_graduations.is_empty() {
                let lbl = if zh {
                    "待晋升经验 (≥3×)"
                } else {
                    "Ready to Promote (≥3×)"
                };
                let mut lines = vec![format!("▍{lbl} ({})", memory_graduations.len())];
                for item in memory_graduations {
                    lines.push(format_digest_item_plain(item));
                }
                sections.push(lines.join("\n"));
            }
            if !silent_projects.is_empty() {
                let lbl = if zh {
                    "活跃未汇报"
                } else {
                    "Active Without Report"
                };
                let sep = if zh { "、" } else { ", " };
                sections.push(format!("▍{lbl}：{}", silent_projects.join(sep)));
            }
            if let Some(cost) = cost_overview {
                let lbl = if zh { "成本概览" } else { "Cost Overview" };
                let mut parts = vec![cost.total_cost.clone()];
                if let Some(reqs) = cost.requests {
                    parts.push(if zh {
                        format!("{reqs} 次调用")
                    } else {
                        format!("{reqs} requests")
                    });
                }
                if let Some(note) = &cost.note {
                    parts.push(note.clone());
                }
                sections.push(format!("{PLAIN_DIVIDER}\n▍{lbl}：{}", parts.join(" · ")));
            }
            let act_lbl = if zh {
                "需要你做什么"
            } else {
                "What You Need to Do"
            };
            let act = progress_digest_owner_action(zh, !blockers.is_empty(), !incidents.is_empty());
            sections.push(format!("{PLAIN_DIVIDER}\n▍{act_lbl}：{act}"));
        }
        ReportKind::IncidentAlert {
            impact,
            self_healing_actions,
            owner_intervention_needed,
            owner_action,
            subject,
            ..
        } => {
            let mut body_lines = Vec::new();
            if let Some(subj) = subject {
                let lbl = if zh { "对象" } else { "Target" };
                body_lines.push(format!("• {lbl}：{subj}"));
            }
            let imp_lbl = if zh { "影响面" } else { "Impact" };
            body_lines.push(format!(
                "• {imp_lbl}：{}",
                markdown_to_plain_structured(impact)
            ));
            sections.push(body_lines.join("\n"));

            if !self_healing_actions.is_empty() {
                let lbl = if zh {
                    "已执行自愈动作"
                } else {
                    "Self-Healing Actions"
                };
                let mut lines = vec![format!("▍{lbl}")];
                for action in self_healing_actions {
                    lines.push(format!("• {}", markdown_to_plain_structured(action)));
                }
                sections.push(lines.join("\n"));
            }

            let gate_line = match (zh, *owner_intervention_needed, owner_action.as_deref()) {
                (true, true, Some(act)) => format!("▍是否需你介入：是 — {act}"),
                (true, true, None) => "▍是否需你介入：是，请查看并处理。".to_owned(),
                (true, false, _) => "▍是否需你介入：否（系统已自动处置，无需操作）".to_owned(),
                (false, true, Some(act)) => format!("▍Owner action needed: Yes — {act}"),
                (false, true, None) => "▍Owner action needed: Yes.".to_owned(),
                (false, false, _) => "▍Owner action needed: No (handled automatically).".to_owned(),
            };
            sections.push(format!("{PLAIN_DIVIDER}\n{gate_line}"));
        }
    }

    sections.join("\n\n")
}

fn format_digest_item_plain(item: &crate::channels::reporting::DigestItem) -> String {
    let prefix = match &item.project {
        Some(p) => format!("[{p}] "),
        None => String::new(),
    };
    match &item.detail {
        Some(d) => format!("• {prefix}{} — {}", item.title, d),
        None => format!("• {prefix}{}", item.title),
    }
}

// ── Markdown & GFM renderer ─────────────────────────────────────────────────

fn render_report_markdown(env: &ReportEnvelope, gfm: bool) -> String {
    let zh = is_zh(&env.language);
    let badge = severity_badge(env.severity, &env.kind);
    let tag = scenario_label(env);
    let headline = header_headline(env, tag);
    let mut parts: Vec<String> = Vec::new();

    if env.source.is_empty() {
        if headline.is_empty() {
            parts.push(format!("### {badge} {tag}"));
        } else {
            parts.push(format!("### {badge} {tag} · {headline}"));
        }
    } else if headline.is_empty() {
        parts.push(
            format!("### {badge} [{tag}]\n> {} ", env.source)
                .trim_end()
                .to_owned(),
        );
    } else {
        parts.push(
            format!("### {badge} [{tag}] {headline}\n> {} ", env.source)
                .trim_end()
                .to_owned(),
        );
    }

    match &env.kind {
        ReportKind::MilestoneDelivery {
            conclusion,
            metrics,
            evidence,
            next_steps,
            ..
        } => {
            if !conclusion.is_empty() {
                let lbl = if zh { "结论" } else { "Conclusion" };
                parts.push(format!("**{lbl}**：{conclusion}"));
            }
            if !metrics.is_empty() {
                let lbl = if zh { "量化成果" } else { "Outcomes" };
                if gfm {
                    let mut rows = vec![
                        format!("#### {lbl}"),
                        if zh {
                            "| 指标 | 结果 | 变化 |\n| --- | --- | --- |".to_owned()
                        } else {
                            "| Metric | Value | Delta |\n| --- | --- | --- |".to_owned()
                        },
                    ];
                    for m in metrics {
                        rows.push(format!(
                            "| {} | {} | {} |",
                            m.label.replace('|', "\\|"),
                            m.value.replace('|', "\\|"),
                            m.delta.as_deref().unwrap_or("—").replace('|', "\\|")
                        ));
                    }
                    parts.push(rows.join("\n"));
                } else {
                    let mut lines = vec![format!("**{lbl}**")];
                    for m in metrics {
                        match &m.delta {
                            Some(d) => {
                                lines.push(format!("- **{}**：{}（{}）", m.label, m.value, d))
                            }
                            None => lines.push(format!("- **{}**：{}", m.label, m.value)),
                        }
                    }
                    parts.push(lines.join("\n"));
                }
            }
            if !evidence.is_empty() {
                let lbl = if zh { "验收证据" } else { "Verification" };
                let mut lines = vec![format!("**{lbl}**")];
                for ev in evidence {
                    match &ev.url {
                        Some(u) => lines.push(format!("- [{}]({})：{}", ev.label, u, ev.detail)),
                        None => lines.push(format!("- **{}**：{}", ev.label, ev.detail)),
                    }
                }
                parts.push(lines.join("\n"));
            }
            let lbl = if zh { "下一步" } else { "Next Steps" };
            let mut lines = vec![format!("**{lbl}**")];
            if next_steps.is_empty() {
                lines.push(if zh {
                    "无需操作，交付已完成。".to_owned()
                } else {
                    "No action needed — delivered.".to_owned()
                });
            } else {
                for (i, step) in next_steps.iter().enumerate() {
                    if gfm {
                        lines.push(format!("- [ ] {step}"));
                    } else {
                        lines.push(format!("{}. {step}", i + 1));
                    }
                }
            }
            parts.push(lines.join("\n"));
        }
        ReportKind::DecisionRequest {
            problem,
            blocking,
            recommended,
            alternatives,
            reply_instruction,
            ..
        } => {
            let status_note = match (zh, *blocking) {
                (true, true) => "阻塞中 · 等待你的决定",
                (true, false) => "非阻塞 · 已按默认继续",
                (false, true) => "Blocking · Waiting for your decision",
                (false, false) => "Non-blocking · Proceeding with default",
            };
            parts.push(format!("> {status_note}\n\n{problem}"));
            let rec_lbl = if zh { "推荐方案" } else { "Recommended" };
            let mut opts = vec![format!(
                "**{rec_lbl}**：`{}` **{}**{}",
                recommended.code,
                recommended.label,
                if recommended.rationale.is_empty() {
                    String::new()
                } else {
                    format!(" — {}", recommended.rationale)
                }
            )];
            for alt in alternatives {
                opts.push(format!(
                    "- `{}` {}{}",
                    alt.code,
                    alt.label,
                    if alt.rationale.is_empty() {
                        String::new()
                    } else {
                        format!(" — {}", alt.rationale)
                    }
                ));
            }
            parts.push(opts.join("\n"));
            if !reply_instruction.is_empty() {
                let lbl = if zh { "回复指令" } else { "Reply" };
                parts.push(format!("---\n**{lbl}**：{reply_instruction}"));
            }
        }
        ReportKind::ProgressDigest {
            health,
            health_summary,
            progress,
            blockers,
            incidents,
            memory_graduations,
            cost_overview,
            silent_projects,
            ..
        } => {
            let icon = match health {
                DigestHealth::Healthy => "🟢",
                DigestHealth::Attention => "🟡",
                DigestHealth::Degraded => "🔴",
            };
            let h_lbl = if zh { "全局健康度" } else { "Health" };
            parts.push(format!("**{h_lbl}**：{icon} {health_summary}"));
            if !progress.is_empty() {
                let lbl = if zh { "真实推进" } else { "Progress" };
                let mut lines = vec![format!("**{lbl} ({})**", progress.len())];
                for item in progress {
                    lines.push(format_digest_item_md(item));
                }
                parts.push(lines.join("\n"));
            }
            if !blockers.is_empty() {
                let lbl = if zh { "阻塞与待决" } else { "Blockers" };
                let mut lines = vec![format!("**{lbl} ({})**", blockers.len())];
                for item in blockers {
                    lines.push(format_digest_item_md(item));
                }
                parts.push(lines.join("\n"));
            }
            if !incidents.is_empty() {
                let lbl = if zh {
                    "需关注的异常"
                } else {
                    "Incidents"
                };
                let mut lines = vec![format!("**{lbl} ({})**", incidents.len())];
                for item in incidents {
                    lines.push(format_digest_item_md(item));
                }
                parts.push(lines.join("\n"));
            }
            if !memory_graduations.is_empty() {
                let lbl = if zh {
                    "待晋升经验 (≥3×)"
                } else {
                    "Ready to Promote (≥3×)"
                };
                let mut lines = vec![format!("**{lbl} ({})**", memory_graduations.len())];
                for item in memory_graduations {
                    lines.push(format_digest_item_md(item));
                }
                parts.push(lines.join("\n"));
            }
            if !silent_projects.is_empty() {
                let lbl = if zh {
                    "活跃未汇报"
                } else {
                    "Active Without Report"
                };
                parts.push(format!("**{lbl}**：{}", silent_projects.join(", ")));
            }
            if let Some(cost) = cost_overview {
                let lbl = if zh { "成本概览" } else { "Cost" };
                let mut segs = vec![cost.total_cost.clone()];
                if let Some(reqs) = cost.requests {
                    segs.push(if zh {
                        format!("{reqs} 次请求")
                    } else {
                        format!("{reqs} requests")
                    });
                }
                if let Some(note) = &cost.note {
                    segs.push(note.clone());
                }
                parts.push(format!("---\n**{lbl}**：{}", segs.join(" · ")));
            }
            let act_lbl = if zh {
                "需要你做什么"
            } else {
                "What You Need to Do"
            };
            let act = progress_digest_owner_action(zh, !blockers.is_empty(), !incidents.is_empty());
            parts.push(format!("---\n**{act_lbl}**：{act}"));
        }
        ReportKind::IncidentAlert {
            impact,
            self_healing_actions,
            owner_intervention_needed,
            owner_action,
            subject,
            ..
        } => {
            let mut lines = Vec::new();
            if let Some(s) = subject {
                let lbl = if zh { "对象" } else { "Target" };
                lines.push(format!("- **{lbl}**：{s}"));
            }
            let imp_lbl = if zh { "影响面" } else { "Impact" };
            lines.push(format!("- **{imp_lbl}**：{impact}"));
            parts.push(lines.join("\n"));

            if !self_healing_actions.is_empty() {
                let lbl = if zh {
                    "已执行自愈动作"
                } else {
                    "Self-Healing Actions"
                };
                let mut alines = vec![format!("**{lbl}**")];
                for a in self_healing_actions {
                    alines.push(format!("- {a}"));
                }
                parts.push(alines.join("\n"));
            }
            let gate = match (zh, *owner_intervention_needed, owner_action.as_deref()) {
                (true, true, Some(act)) => format!("**是否需你介入**：是 — {act}"),
                (true, true, None) => "**是否需你介入**：是，请尽快处理。".to_owned(),
                (true, false, _) => "**是否需你介入**：否（系统已自动处置）".to_owned(),
                (false, true, Some(act)) => format!("**Owner intervention**: Yes — {act}"),
                (false, true, None) => "**Owner intervention**: Yes.".to_owned(),
                (false, false, _) => "**Owner intervention**: No (auto-mitigated).".to_owned(),
            };
            parts.push(format!("---\n{gate}"));
        }
    }
    parts.join("\n\n")
}

fn format_digest_item_md(item: &crate::channels::reporting::DigestItem) -> String {
    let proj = match &item.project {
        Some(p) => format!("`{p}` "),
        None => String::new(),
    };
    match &item.detail {
        Some(d) => format!("- {proj}**{}** — {d}", item.title),
        None => format!("- {proj}**{}**", item.title),
    }
}

// ── WeCom Markdown & Template Card ──────────────────────────────────────────

fn render_report_wecom_markdown(env: &ReportEnvelope) -> String {
    let color = wecom_color(env.severity);
    let badge = severity_badge(env.severity, &env.kind);
    let tag = scenario_label(env);
    let headline = header_headline(env, tag);
    let md = render_report_markdown(env, false);
    // Replace top heading with WeCom native colored status tag.
    let body = md
        .split_once('\n')
        .map(|(_, rest)| rest.trim_start())
        .unwrap_or(&md);
    if headline.is_empty() {
        format!("### {badge} <font color=\"{color}\">[{tag}]</font>\n{body}")
    } else {
        format!("### {badge} <font color=\"{color}\">[{tag}]</font> {headline}\n{body}")
    }
}

fn build_wecom_template_card(env: &ReportEnvelope) -> Value {
    let badge = severity_badge(env.severity, &env.kind);
    let tag = scenario_label(env);
    let mut horizontal: Vec<Value> = Vec::new();
    let sub_title = match &env.kind {
        ReportKind::MilestoneDelivery {
            conclusion,
            metrics,
            ..
        } => {
            for m in metrics.iter().take(6) {
                horizontal.push(json!({
                    "keyname": m.label,
                    "value": match &m.delta {
                        Some(d) => format!("{} ({d})", m.value),
                        None => m.value.clone(),
                    }
                }));
            }
            conclusion.clone()
        }
        ReportKind::DecisionRequest {
            problem,
            recommended,
            reply_instruction,
            ..
        } => {
            horizontal.push(json!({ "keyname": "推荐方案", "value": format!("[{}] {}", recommended.code, recommended.label) }));
            horizontal.push(json!({ "keyname": "回复指令", "value": reply_instruction }));
            problem.clone()
        }
        ReportKind::ProgressDigest {
            health_summary,
            progress,
            blockers,
            incidents,
            memory_graduations,
            cost_overview,
            ..
        } => {
            horizontal.push(json!({ "keyname": "推进", "value": progress.len().to_string() }));
            horizontal.push(json!({ "keyname": "待决", "value": blockers.len().to_string() }));
            if !incidents.is_empty() {
                horizontal.push(json!({ "keyname": "异常", "value": incidents.len().to_string() }));
            }
            if !memory_graduations.is_empty() {
                horizontal.push(json!({ "keyname": "待晋升经验", "value": memory_graduations.len().to_string() }));
            }
            if let Some(c) = cost_overview {
                horizontal.push(json!({ "keyname": "成本", "value": c.total_cost }));
            }
            health_summary.clone()
        }
        ReportKind::IncidentAlert {
            impact,
            owner_intervention_needed,
            owner_action,
            ..
        } => {
            horizontal.push(json!({
                "keyname": "需主人介入",
                "value": if *owner_intervention_needed {
                    owner_action.as_deref().unwrap_or("是")
                } else {
                    "否（已自愈）"
                }
            }));
            impact.clone()
        }
    };
    json!({
        "card_type": "text_notice",
        "source": {
            "desc": if env.source.is_empty() { format!("ToFu · {tag}") } else { format!("{} · {tag}", env.source) },
            "desc_color": match env.severity {
                ReportSeverity::Success => 1,
                ReportSeverity::Warning | ReportSeverity::Critical | ReportSeverity::ActionRequired => 2,
                ReportSeverity::Info => 0,
            }
        },
        "main_title": {
            "title": format!("{badge} {}", env.headline()),
            "desc": sub_title,
        },
        "horizontal_content_list": horizontal,
    })
}

// ── Feishu Interactive Card Schema 2.0 ──────────────────────────────────────

fn build_feishu_interactive_card(env: &ReportEnvelope) -> Value {
    let badge = severity_badge(env.severity, &env.kind);
    let tag = scenario_label(env);
    let template = feishu_header_template(env.severity);
    let md = render_report_markdown(env, false);
    // Drop the top markdown heading since Feishu card header carries the title cleanly.
    let body_md = md.split_once("\n\n").map(|(_, rest)| rest).unwrap_or(&md);

    let mut elements = vec![json!({
        "tag": "markdown",
        "content": body_md,
    })];
    if !env.source.is_empty() {
        elements.push(json!({ "tag": "hr" }));
        elements.push(json!({
            "tag": "markdown",
            "content": format!("<font color='grey'>ToFu · {} · {}</font>", env.source, tag),
        }));
    }

    json!({
        "schema": "2.0",
        "config": {
            "wide_screen_mode": true,
            "update_multi": true
        },
        "header": {
            "template": template,
            "title": {
                "tag": "plain_text",
                "content": format!("{badge} {}", env.headline())
            },
            "subtitle": {
                "tag": "plain_text",
                "content": tag
            }
        },
        "body": {
            "elements": elements
        }
    })
}

fn build_feishu_markdown_card(markdown: &str) -> Value {
    json!({
        "schema": "2.0",
        "config": {
            "wide_screen_mode": true
        },
        "body": {
            "elements": [{
                "tag": "markdown",
                "content": markdown
            }]
        }
    })
}

// ── Slack Block Kit & Webhook JSON ──────────────────────────────────────────

fn build_slack_block_kit(env: &ReportEnvelope) -> Value {
    let badge = severity_badge(env.severity, &env.kind);
    let tag = scenario_label(env);
    let md = render_report_markdown(env, false);
    let mrkdwn = markdown_to_slack_mrkdwn(&md);
    json!({
        "blocks": [
            {
                "type": "header",
                "text": {
                    "type": "plain_text",
                    "text": format!("{badge} {}", env.headline()),
                    "emoji": true
                }
            },
            {
                "type": "section",
                "text": {
                    "type": "mrkdwn",
                    "text": mrkdwn
                }
            },
            { "type": "divider" },
            {
                "type": "context",
                "elements": [
                    {
                        "type": "mrkdwn",
                        "text": format!("*ToFu* · {tag}{}", if env.source.is_empty() { String::new() } else { format!(" · {}", env.source) })
                    }
                ]
            }
        ]
    })
}

fn build_webhook_payload(env: &ReportEnvelope, markdown: &str, plain: &str) -> Value {
    json!({
        "schemaVersion": env.schema_version,
        "scenario": env.scenario_name(),
        "severity": env.severity,
        "source": env.source,
        "title": env.headline(),
        "fingerprint": env.state_fingerprint(),
        "envelope": env,
        "markdown": markdown,
        "plainText": plain,
    })
}

// ── Markdown transformations (PlainStructured / WeCom / Telegram HTML / Slack) ─

/// Transform Markdown into clean structured plain text for WeChat & QQ:
/// - Headings (`#`..`######`) -> `【...】` / `▍...`
/// - Horizontal rules (`---`, `***`) -> `──────────`
/// - Fenced code blocks -> `┌─ lang ─` / indented code / `└────────`
/// - Tables (`| a | b |`) -> aligned `• a：b` rows
/// - Strips ALL raw `**`, `__`, `` ` ``, `[label](url)` -> `label (url)`
pub fn markdown_to_plain_structured(markdown: &str) -> String {
    let lines: Vec<&str> = markdown.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut in_code = false;
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if let Some(fence_rest) = trimmed.strip_prefix("```") {
            if !in_code {
                in_code = true;
                let lang = fence_rest.trim();
                if lang.is_empty() {
                    out.push("┌─ 代码 ─".to_owned());
                } else {
                    out.push(format!("┌─ {lang} ─"));
                }
            } else {
                in_code = false;
                out.push("└────────".to_owned());
            }
            i += 1;
            continue;
        }
        if in_code {
            out.push(format!("│ {line}"));
            i += 1;
            continue;
        }

        // Horizontal rule
        if is_horizontal_rule(trimmed) {
            out.push(PLAIN_DIVIDER.to_owned());
            i += 1;
            continue;
        }

        // Markdown table block (header + separator + data rows)
        if trimmed.starts_with('|')
            && trimmed.ends_with('|')
            && i + 1 < lines.len()
            && is_table_separator(lines[i + 1].trim())
        {
            let headers = split_table_row(trimmed);
            i += 2;
            while i < lines.len() {
                let r = lines[i].trim();
                if !(r.starts_with('|') && r.ends_with('|')) {
                    break;
                }
                let cells = split_table_row(r);
                let formatted = format_table_row_plain(&headers, &cells);
                if !formatted.is_empty() {
                    out.push(formatted);
                }
                i += 1;
            }
            continue;
        }

        // Headings
        if let Some((level, content)) = parse_heading(trimmed) {
            let clean = strip_inline_markdown(content);
            if level <= 2 {
                out.push(format!("【{clean}】"));
            } else {
                out.push(format!("▍{clean}"));
            }
            i += 1;
            continue;
        }

        // Blockquotes
        if let Some(q) = trimmed.strip_prefix('>') {
            let clean = strip_inline_markdown(q.trim());
            if !clean.is_empty() {
                out.push(format!("│ {clean}"));
            }
            i += 1;
            continue;
        }

        // Task list & unordered bullets
        if let Some(rest) = trimmed
            .strip_prefix("- [x] ")
            .or_else(|| trimmed.strip_prefix("- [X] "))
        {
            out.push(format!("☑ {}", strip_inline_markdown(rest)));
            i += 1;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("- [ ] ") {
            out.push(format!("☐ {}", strip_inline_markdown(rest)));
            i += 1;
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            let indent = leading_spaces(line);
            let prefix = if indent >= 2 { "  ◦ " } else { "• " };
            out.push(format!("{prefix}{}", strip_inline_markdown(rest)));
            i += 1;
            continue;
        }

        out.push(strip_inline_markdown(line));
        i += 1;
    }

    if in_code {
        out.push("└────────".to_owned());
    }

    collapse_blank_lines(&out)
}

/// Adapt generic Markdown for WeCom's supported Markdown subset (converting
/// unsupported Markdown tables into clean bulleted key-value items).
pub fn markdown_to_wecom_markdown(markdown: &str) -> String {
    let lines: Vec<&str> = markdown.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut in_code = false;
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_code = !in_code;
            out.push(line.to_owned());
            i += 1;
            continue;
        }
        if !in_code
            && trimmed.starts_with('|')
            && trimmed.ends_with('|')
            && i + 1 < lines.len()
            && is_table_separator(lines[i + 1].trim())
        {
            let headers = split_table_row(trimmed);
            i += 2;
            while i < lines.len() {
                let r = lines[i].trim();
                if !(r.starts_with('|') && r.ends_with('|')) {
                    break;
                }
                let cells = split_table_row(r);
                let mut segs = Vec::new();
                for (idx, cell) in cells.iter().enumerate() {
                    let h = headers.get(idx).map(String::as_str).unwrap_or("");
                    if h.is_empty() {
                        segs.push(cell.clone());
                    } else if idx == 0 {
                        segs.push(format!("**{cell}**"));
                    } else {
                        segs.push(format!("{h}：{cell}"));
                    }
                }
                out.push(format!("- {}", segs.join(" · ")));
                i += 1;
            }
            continue;
        }
        out.push(line.to_owned());
        i += 1;
    }
    out.join("\n")
}

/// Convert Markdown into strictly valid Telegram Bot API HTML (`<b>`, `<i>`,
/// `<code>`, `<pre>`, `<blockquote>`, `<a href="...">`).
pub fn markdown_to_telegram_html(markdown: &str) -> String {
    let lines: Vec<&str> = markdown.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut in_code = false;
    let mut code_buf: Vec<String> = Vec::new();

    for line in lines {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            if !in_code {
                in_code = true;
                code_buf.clear();
            } else {
                in_code = false;
                out.push(format!("<pre>{}</pre>", escape_html(&code_buf.join("\n"))));
                code_buf.clear();
            }
            continue;
        }
        if in_code {
            code_buf.push(line.to_owned());
            continue;
        }
        if is_horizontal_rule(trimmed) {
            out.push(PLAIN_DIVIDER.to_owned());
            continue;
        }
        if let Some((_, heading)) = parse_heading(trimmed) {
            out.push(format!(
                "<b>{}</b>",
                inline_markdown_to_telegram_html(heading)
            ));
            continue;
        }
        if let Some(q) = trimmed.strip_prefix('>') {
            out.push(format!(
                "<blockquote>{}</blockquote>",
                inline_markdown_to_telegram_html(q.trim())
            ));
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            out.push(format!("• {}", inline_markdown_to_telegram_html(rest)));
            continue;
        }
        out.push(inline_markdown_to_telegram_html(line));
    }
    if in_code && !code_buf.is_empty() {
        out.push(format!("<pre>{}</pre>", escape_html(&code_buf.join("\n"))));
    }
    out.join("\n")
}

/// Convert standard Markdown into Slack `mrkdwn` (`*bold*`, `<url|text>`, `> quote`).
pub fn markdown_to_slack_mrkdwn(markdown: &str) -> String {
    let mut out = Vec::new();
    let mut in_code = false;
    for line in markdown.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_code = !in_code;
            out.push("```".to_owned());
            continue;
        }
        if in_code {
            out.push(line.to_owned());
            continue;
        }
        if let Some((_, heading)) = parse_heading(trimmed) {
            out.push(format!("*{}*", strip_inline_markdown(heading)));
            continue;
        }
        let converted = inline_markdown_to_slack(line);
        out.push(converted);
    }
    out.join("\n")
}

// ── Internal parsing helpers ────────────────────────────────────────────────

fn leading_spaces(line: &str) -> usize {
    line.bytes().take_while(|&b| b == b' ').count()
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    if trimmed.len() < 3 {
        return false;
    }
    let ch = trimmed.chars().next().unwrap_or(' ');
    matches!(ch, '-' | '*' | '_') && trimmed.chars().all(|c| c == ch || c == ' ')
}

fn parse_heading(trimmed: &str) -> Option<(usize, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &trimmed[hashes..];
    let body = rest.strip_prefix(' ')?;
    Some((hashes, body.trim()))
}

fn is_table_separator(trimmed: &str) -> bool {
    trimmed.starts_with('|')
        && trimmed.ends_with('|')
        && trimmed.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
        && trimmed.contains('-')
}

fn split_table_row(trimmed: &str) -> Vec<String> {
    trimmed
        .trim_matches('|')
        .split('|')
        .map(|cell| strip_inline_markdown(cell.trim()))
        .collect()
}

fn format_table_row_plain(headers: &[String], cells: &[String]) -> String {
    if cells.is_empty() {
        return String::new();
    }
    if cells.len() == 1 {
        return format!("• {}", cells[0]);
    }
    let mut pairs = Vec::new();
    for (idx, cell) in cells.iter().enumerate() {
        if cell.is_empty() || cell == "—" {
            continue;
        }
        let header = headers.get(idx).map(String::as_str).unwrap_or("");
        if idx == 0 {
            pairs.push(cell.clone());
        } else if !header.is_empty() {
            pairs.push(format!("{header}：{cell}"));
        } else {
            pairs.push(cell.clone());
        }
    }
    if pairs.is_empty() {
        String::new()
    } else {
        format!("• {}", pairs.join(" · "))
    }
}

fn collapse_blank_lines(lines: &[String]) -> String {
    let mut out = Vec::with_capacity(lines.len());
    let mut prev_blank = false;
    for line in lines {
        let blank = line.trim().is_empty();
        if blank && prev_blank {
            continue;
        }
        prev_blank = blank;
        out.push(line.as_str());
    }
    out.join("\n").trim().to_owned()
}

/// Remove inline Markdown markers (`**bold**`, `__bold__`, `*italic*`, `` `code` ``,
/// `[label](url)`, `![alt](url)`, HTML tags like `<font ...>`) leaving clean human text.
pub fn strip_inline_markdown(input: &str) -> String {
    let mut s = input.to_owned();
    // 1. Strip `<font ...>` / `</font>` / simple inline HTML tags.
    s = strip_simple_html_tags(&s);
    // 2. Convert Markdown links `[label](url)` and images `![alt](url)`.
    s = replace_markdown_links(&s, |label, url| {
        if url.is_empty() {
            label.to_owned()
        } else if label.is_empty() || label == url {
            url.to_owned()
        } else {
            format!("{label} ({url})")
        }
    });
    // 3. Strip `**bold**`, `__bold__`, `~~strike~~`, `` `code` ``.
    s = strip_paired_delimiter(&s, "**");
    s = strip_paired_delimiter(&s, "__");
    s = strip_paired_delimiter(&s, "~~");
    s = strip_paired_delimiter(&s, "`");
    // Remove any lingering stray double asterisks.
    s = s.replace("**", "");
    s
}

fn strip_simple_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '<' {
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '>') {
                let inner: String = chars[i + 1..i + 1 + rel_end].iter().collect();
                let lower = inner.trim().to_ascii_lowercase();
                let is_known_tag = lower.starts_with("font ")
                    || lower == "/font"
                    || lower == "br"
                    || lower == "br/"
                    || lower == "b"
                    || lower == "/b"
                    || lower == "strong"
                    || lower == "/strong"
                    || lower == "details"
                    || lower == "/details"
                    || lower == "summary"
                    || lower == "/summary";
                if is_known_tag {
                    if lower.starts_with("br") {
                        out.push('\n');
                    }
                    i += rel_end + 2;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn replace_markdown_links(input: &str, fmt: impl Fn(&str, &str) -> String) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while let Some(ch) = input[i..].chars().next() {
        let is_img = ch == '!' && i + 1 < bytes.len() && bytes[i + 1] == b'[';
        if ch == '[' || is_img {
            let open_bracket = if is_img { i + 1 } else { i };
            if let Some(close_rel) = input[open_bracket + 1..].find(']') {
                let close_bracket = open_bracket + 1 + close_rel;
                if close_bracket + 1 < bytes.len() && bytes[close_bracket + 1] == b'(' {
                    if let Some(close_paren_rel) = input[close_bracket + 2..].find(')') {
                        let close_paren = close_bracket + 2 + close_paren_rel;
                        let label = &input[open_bracket + 1..close_bracket];
                        let url = &input[close_bracket + 2..close_paren];
                        if !label.contains('\n') && !url.contains('\n') {
                            out.push_str(&fmt(label, url));
                            i = close_paren + 1;
                            continue;
                        }
                    }
                }
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_paired_delimiter(input: &str, delim: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(delim) {
        out.push_str(&rest[..start]);
        let after_start = &rest[start + delim.len()..];
        if let Some(end) = after_start.find(delim) {
            out.push_str(&after_start[..end]);
            rest = &after_start[end + delim.len()..];
        } else {
            // Unmatched delimiter: keep text without raw delimiter if it's `**`.
            if delim != "**" {
                out.push_str(delim);
            }
            rest = after_start;
        }
    }
    out.push_str(rest);
    out
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            other => out.push(other),
        }
    }
    out
}

fn inline_markdown_to_telegram_html(line: &str) -> String {
    // Parse inline code, links, and bold cleanly while escaping all raw text.
    let mut out = String::with_capacity(line.len() + 16);
    let mut i = 0;
    let bytes = line.as_bytes();
    while let Some(ch) = line[i..].chars().next() {
        // Inline code: `...`
        if ch == '`' {
            if let Some(end_rel) = line[i + 1..].find('`') {
                let code = &line[i + 1..i + 1 + end_rel];
                out.push_str("<code>");
                out.push_str(&escape_html(code));
                out.push_str("</code>");
                i += end_rel + 2;
                continue;
            }
        }
        // Bold: **...**
        if line[i..].starts_with("**") {
            if let Some(end_rel) = line[i + 2..].find("**") {
                let inner = &line[i + 2..i + 2 + end_rel];
                out.push_str("<b>");
                out.push_str(&escape_html(inner));
                out.push_str("</b>");
                i += end_rel + 4;
                continue;
            }
        }
        // Link: [label](url)
        if ch == '[' {
            if let Some(cb_rel) = line[i + 1..].find(']') {
                let cb = i + 1 + cb_rel;
                if cb + 1 < bytes.len() && bytes[cb + 1] == b'(' {
                    if let Some(cp_rel) = line[cb + 2..].find(')') {
                        let cp = cb + 2 + cp_rel;
                        let label = &line[i + 1..cb];
                        let url = &line[cb + 2..cp];
                        if url.starts_with("http://") || url.starts_with("https://") {
                            out.push_str("<a href=\"");
                            out.push_str(&escape_html(url));
                            out.push_str("\">");
                            out.push_str(&escape_html(label));
                            out.push_str("</a>");
                            i = cp + 1;
                            continue;
                        }
                    }
                }
            }
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
        i += ch.len_utf8();
    }
    out
}

fn escape_slack_mrkdwn(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
    out
}

fn inline_markdown_to_slack(line: &str) -> String {
    // Escape Slack special tokens (`<!channel>`, `<!here>`, `<@U...>`, `&`, `<`, `>`)
    // before converting valid Markdown links into `<url|label>` syntax.
    let escaped = escape_slack_mrkdwn(line);
    let with_links = replace_markdown_links(&escaped, |label, url| {
        if url.is_empty() {
            label.to_owned()
        } else {
            format!("<{url}|{label}>")
        }
    });
    // Convert **bold** to Slack *bold*.
    let mut out = String::with_capacity(with_links.len());
    let mut rest = with_links.as_str();
    while let Some(start) = rest.find("**") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find("**") {
            out.push('*');
            out.push_str(&after[..end]);
            out.push('*');
            rest = &after[end + 2..];
        } else {
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Convenience helper: render a sanitized failure/alert text directly into a
/// channel-appropriate format.
pub fn render_sanitized_text_for_channel(raw: &str, channel: &str) -> String {
    let clean = sanitize_owner_copy(raw);
    render_markdown_for_channel(&clean, channel).text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels::reporting::{DecisionChoice, ReportEvidence, ReportMetric};

    fn sample_milestone() -> ReportEnvelope {
        ReportEnvelope::milestone_delivery(
            "zh",
            "ToFu",
            "IM 信息平台升级完成",
            "已完成统一汇报规范与 6 平台美学渲染管线。",
            vec![
                ReportMetric {
                    label: "覆盖平台".into(),
                    value: "6 个".into(),
                    delta: Some("+3".into()),
                },
                ReportMetric {
                    label: "单测通过".into(),
                    value: "128/128".into(),
                    delta: None,
                },
            ],
            vec![ReportEvidence {
                label: "CI 验收".into(),
                detail: "fmt + clippy + verify-live 全部通过".into(),
                url: Some("https://github.com/org/tofu/pull/42".into()),
            }],
            vec!["重启本地服务并开启飞书/Telegram 通道".into()],
        )
    }

    #[test]
    fn wechat_and_qq_plain_structured_never_expose_raw_markdown_syntax() {
        let env = sample_milestone();
        for ch in ["wechat", "qq"] {
            let rendered = render_report_for_channel(&env, ch);
            assert_eq!(rendered.format, RenderFormat::PlainStructured);
            assert!(
                !rendered.text.contains("**"),
                "raw ** leaked in {ch}: {}",
                rendered.text
            );
            assert!(
                !rendered.text.contains("###"),
                "raw ### leaked in {ch}: {}",
                rendered.text
            );
            assert!(rendered.text.contains("【✅ 交付完成 · ToFu】"));
            assert!(rendered.text.contains("▍量化成果"));
            assert!(rendered.text.contains("▍验收证据"));
        }

        let md = "### 标题\n**加粗** 与 `code` 以及 [链接](https://example.com)\n```rust\nfn main() {}\n```\n| 列1 | 列2 |\n| --- | --- |\n| 指标A | 99% |";
        let plain = render_markdown_for_channel(md, "wechat");
        assert!(!plain.text.contains("**"));
        assert!(!plain.text.contains("###"));
        assert!(!plain.text.contains("```"));
        assert!(plain.text.contains("┌─ rust ─"));
        assert!(plain.text.contains("指标A · 列2：99%"));
    }

    #[test]
    fn feishu_wecom_telegram_github_slack_webhook_render_natively() {
        let env = sample_milestone();

        let feishu = render_report_for_channel(&env, "feishu");
        assert_eq!(feishu.format, RenderFormat::FeishuCard);
        let card = feishu.card_json.expect("feishu card JSON");
        assert_eq!(card["schema"], "2.0");
        assert_eq!(card["header"]["template"], "green");

        let wecom = render_report_for_channel(&env, "wecom");
        assert_eq!(wecom.format, RenderFormat::WecomMarkdown);
        assert!(wecom.text.contains("<font color=\"info\">"));
        assert!(wecom.card_json.is_some());

        let tg = render_report_for_channel(&env, "telegram");
        assert_eq!(tg.format, RenderFormat::TelegramHtml);
        assert!(tg.text.contains("<b>"));
        assert!(tg
            .text
            .contains("<a href=\"https://github.com/org/tofu/pull/42\">"));

        let gh = render_report_for_channel(&env, "github");
        assert_eq!(gh.format, RenderFormat::Gfm);
        assert!(gh.text.contains("| 指标 | 结果 | 变化 |"));
        assert!(gh.text.contains("- [ ] "));

        let slack = render_report(&env, RenderFormat::SlackMrkdwn);
        assert!(slack.card_json.expect("slack blocks")["blocks"].is_array());

        let webhook = render_report_for_channel(&env, "webhook");
        let wh_json = webhook.card_json.expect("webhook payload");
        assert_eq!(wh_json["scenario"], "milestone_delivery");
        assert!(wh_json["fingerprint"]
            .as_str()
            .is_some_and(|s| s.len() == 64));
    }

    #[test]
    fn telegram_html_escapes_special_characters_safely() {
        let md = "Use **x < y & z > 0** and `a < b`";
        let html = markdown_to_telegram_html(md);
        assert_eq!(
            html,
            "Use <b>x &lt; y &amp; z &gt; 0</b> and <code>a &lt; b</code>"
        );
    }

    #[test]
    fn decision_request_renders_one_sentence_reply_instruction_and_separator() {
        let env = ReportEnvelope::decision_request(
            "zh",
            "ToFu",
            "是否推送生产发布",
            "合并后检测到 1 处配置变更，是否立即发布？",
            true,
            DecisionChoice {
                code: "1".into(),
                label: "立即灰度发布".into(),
                rationale: "风险可控且可回滚".into(),
            },
            vec![DecisionChoice {
                code: "2".into(),
                label: "暂缓发布".into(),
                rationale: "等待人工复核".into(),
            }],
            "回复「1」采用推荐方案，或回复「2」暂缓。",
            None,
        );
        let wechat = render_report_for_channel(&env, "wechat");
        assert!(wechat.text.contains(PLAIN_DIVIDER));
        assert!(wechat.text.contains("回复「1」采用推荐方案"));
        assert!(!wechat.text.contains("**"));
    }
}
