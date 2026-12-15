//! Machine-readable channel registry driven by `contracts/channels_v1.schema.json`
//! and `contracts/channel_protocol_v1.schema.json`.
//!
//! Single source of truth for registered channels, their `x-channelTraits`
//! rendering capabilities, authentication modes, and protocol adapter metadata.
//! Replaces hardcoded `ALL_CHANNELS` / `BOT_CHANNELS` arrays across the workspace.

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::channels::contracts::{channels_contract, with_current_overrides};
use crate::channels::model::{bot_channels, contract_channels};

/// Platform-native rendering target declared in `channels_v1.schema.json` `x-channelTraits`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RenderFormat {
    Markdown,
    Gfm,
    WecomMarkdown,
    FeishuCard,
    PlainStructured,
    TelegramHtml,
    SlackMrkdwn,
    WebhookJson,
}

impl RenderFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Markdown => "markdown",
            Self::Gfm => "gfm",
            Self::WecomMarkdown => "wecom_markdown",
            Self::FeishuCard => "feishu_card",
            Self::PlainStructured => "plain_structured",
            Self::TelegramHtml => "telegram_html",
            Self::SlackMrkdwn => "slack_mrkdwn",
            Self::WebhookJson => "webhook_json",
        }
    }

    pub fn from_contract_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "gfm" => Self::Gfm,
            "wecom_markdown" => Self::WecomMarkdown,
            "feishu_card" => Self::FeishuCard,
            "plain_structured" | "plain" => Self::PlainStructured,
            "telegram_html" | "html" => Self::TelegramHtml,
            "slack_mrkdwn" | "mrkdwn" => Self::SlackMrkdwn,
            "webhook_json" | "json" => Self::WebhookJson,
            _ => Self::Markdown,
        }
    }
}

/// How an owner binds credentials for a channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelAuthMode {
    AppIdSecret,
    QrLogin,
    BotToken,
    WebhookUrlSecret,
    PersonalAccessToken,
    LegacySso,
}

/// Complete capability and rendering specification for one registered channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelSpec {
    pub channel: String,
    pub label: String,
    pub command_chat: bool,
    pub quote_reply: bool,
    pub attachments: bool,
    pub render_format: RenderFormat,
    pub supports_cards: bool,
    pub supports_markdown: bool,
    pub max_text_bytes: Option<usize>,
    pub retired: bool,
    pub bot_channel: bool,
    pub auth_mode: ChannelAuthMode,
}

impl ChannelSpec {
    pub fn to_registry_entry_json(&self) -> Value {
        json!({
            "channel": self.channel,
            "label": self.label,
            "commandChat": self.command_chat,
            "quoteReply": self.quote_reply,
            "attachments": self.attachments,
            "renderFormat": self.render_format.as_str(),
            "supportsCards": self.supports_cards,
            "supportsMarkdown": self.supports_markdown,
            "maxTextBytes": self.max_text_bytes,
            "retired": self.retired,
            "botChannel": self.bot_channel,
        })
    }
}

fn auth_mode_for(channel: &str) -> ChannelAuthMode {
    match channel {
        "wechat" => ChannelAuthMode::QrLogin,
        "telegram" => ChannelAuthMode::BotToken,
        "webhook" => ChannelAuthMode::WebhookUrlSecret,
        "github" => ChannelAuthMode::PersonalAccessToken,
        "dx" => ChannelAuthMode::LegacySso,
        _ => ChannelAuthMode::AppIdSecret,
    }
}

fn build_spec(channel: &str, traits: &Value, bots: &[String]) -> ChannelSpec {
    let label = traits
        .get("label")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(channel)
        .to_owned();
    let command_chat = traits
        .get("commandChat")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let quote_reply = traits
        .get("quoteReply")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let attachments = traits
        .get("attachments")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let render_format = traits
        .get("renderFormat")
        .and_then(Value::as_str)
        .map(RenderFormat::from_contract_str)
        .unwrap_or(RenderFormat::Markdown);
    let supports_cards = traits
        .get("supportsCards")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let supports_markdown = traits
        .get("supportsMarkdown")
        .and_then(Value::as_bool)
        .unwrap_or(render_format != RenderFormat::PlainStructured);
    let max_text_bytes = traits
        .get("maxTextBytes")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let retired = traits
        .get("retired")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let bot_channel = bots.iter().any(|b| b == channel);
    ChannelSpec {
        channel: channel.to_owned(),
        label,
        command_chat,
        quote_reply,
        attachments,
        render_format,
        supports_cards,
        supports_markdown,
        max_text_bytes,
        retired,
        bot_channel,
        auth_mode: auth_mode_for(channel),
    }
}

static STATIC_REGISTRY: OnceLock<Vec<ChannelSpec>> = OnceLock::new();

/// Built-in contract channel descriptors in canonical contract order.
pub fn builtin_channels() -> &'static [ChannelSpec] {
    STATIC_REGISTRY.get_or_init(|| {
        let contract = channels_contract();
        let bots: Vec<String> = contract["x-botChannels"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let traits_table = &contract["x-channelTraits"];
        contract["$defs"]["Channel"]["enum"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|ch| build_spec(ch, &traits_table[ch], &bots))
                    .collect()
            })
            .unwrap_or_default()
    })
}

/// All channels (including any thread-local test overrides).
pub fn all_channels() -> Vec<ChannelSpec> {
    let mut out = builtin_channels().to_vec();
    let bots = bot_channels();
    with_current_overrides(|ov| {
        if let Some(o) = ov {
            for ch in &o.channels {
                if !out.iter().any(|s| s.channel == *ch) {
                    let traits = o.traits.get(ch).cloned().unwrap_or(Value::Null);
                    out.push(build_spec(ch, &traits, &bots));
                }
            }
        }
    });
    out
}

/// Active (non-retired) channels suitable for user-facing settings and supervision.
pub fn active_channels() -> Vec<ChannelSpec> {
    all_channels()
        .into_iter()
        .filter(|spec| !spec.retired)
        .collect()
}

/// Lookup one channel specification by identifier.
pub fn lookup(channel: &str) -> Option<ChannelSpec> {
    let canonical = channel.trim();
    if let Some(found) = builtin_channels().iter().find(|s| s.channel == canonical) {
        return Some(found.clone());
    }
    let channels = contract_channels();
    if !channels.iter().any(|c| c == canonical) {
        return None;
    }
    let bots = bot_channels();
    let traits = with_current_overrides(|ov| {
        ov.and_then(|o| o.traits.get(canonical).cloned())
            .unwrap_or(Value::Null)
    });
    Some(build_spec(canonical, &traits, &bots))
}

/// True when `channel` is a known channel in the registry (including retired channels).
pub fn is_known_channel(channel: &str) -> bool {
    lookup(channel).is_some()
}

/// True when `channel` is a registered bot/IM channel (non-retired).
pub fn is_bot_channel(channel: &str) -> bool {
    lookup(channel).is_some_and(|s| s.bot_channel && !s.retired)
}

/// Resolve the render format for any channel ID (including external protocol
/// targets like `"slack"` that may not be a built-in v1 enum entry).
pub fn render_format_for_channel(channel: &str) -> RenderFormat {
    if let Some(spec) = lookup(channel) {
        return spec.render_format;
    }
    match channel.trim().to_ascii_lowercase().as_str() {
        "slack" => RenderFormat::SlackMrkdwn,
        "feishu" | "lark" => RenderFormat::FeishuCard,
        "wecom" => RenderFormat::WecomMarkdown,
        "wechat" | "qq" => RenderFormat::PlainStructured,
        "github" => RenderFormat::Gfm,
        "telegram" => RenderFormat::TelegramHtml,
        "webhook" => RenderFormat::WebhookJson,
        _ => RenderFormat::Markdown,
    }
}

/// Serialize the public `ChannelRegistryView` (`GET /api/v4/channels/registry`).
pub fn registry_view_json(include_retired: bool) -> Value {
    let entries: Vec<Value> = all_channels()
        .into_iter()
        .filter(|s| include_retired || !s.retired)
        .map(|s| s.to_registry_entry_json())
        .collect();
    json!({ "channels": entries })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_exposes_all_first_class_channels_and_marks_dx_retired() {
        let all = builtin_channels();
        assert!(all.iter().any(|c| c.channel == "feishu" && !c.retired));
        assert!(all.iter().any(|c| c.channel == "telegram" && !c.retired));
        assert!(all.iter().any(|c| c.channel == "webhook" && !c.retired));
        assert!(all.iter().any(|c| c.channel == "wecom" && !c.retired));
        assert!(all.iter().any(|c| c.channel == "qq" && !c.retired));
        assert!(all.iter().any(|c| c.channel == "wechat" && !c.retired));
        assert!(all.iter().any(|c| c.channel == "github" && !c.retired));
        assert!(all.iter().any(|c| c.channel == "dx" && c.retired));

        let feishu = lookup("feishu").expect("feishu registered");
        assert_eq!(feishu.render_format, RenderFormat::FeishuCard);
        assert!(feishu.supports_cards);
        assert_eq!(feishu.max_text_bytes, Some(30_720));

        let wechat = lookup("wechat").expect("wechat registered");
        assert_eq!(wechat.render_format, RenderFormat::PlainStructured);
        assert!(!wechat.supports_markdown);

        let telegram = lookup("telegram").expect("telegram registered");
        assert_eq!(telegram.render_format, RenderFormat::TelegramHtml);
        assert_eq!(telegram.max_text_bytes, Some(4096));

        let active = active_channels();
        assert!(active.iter().all(|c| c.channel != "dx"));
        assert_eq!(
            render_format_for_channel("slack"),
            RenderFormat::SlackMrkdwn
        );
    }
}
