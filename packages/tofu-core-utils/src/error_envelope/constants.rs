//! Canonical error-envelope constants, classification sets, and bilingual
//! title/hint tables.

use serde_json::{Map, Value};

use crate::error::CoreUtilsResult;

/// Closed enum of valid `kind` values (40 kinds).
pub const KINDS: &[&str] = &[
    "quota",
    "ratelimit",
    "permission",
    "no_slot",
    "dispatch_exhausted",
    "timeout",
    "network",
    "endpoint_unreachable",
    "content_filter",
    "invalid_image",
    "prompt_too_long",
    "stream_only",
    "model_limit",
    "tool_rounds_exhausted",
    "tool_timeout",
    "tool_loop",
    "premature_close",
    "abnormal_stop",
    "aborted",
    "server_offline",
    "server_busy",
    "task_start_failed",
    "event_delivery_failed",
    "context_compaction",
    "internal",
    "generic",
    "bad_request",
    "not_found",
    "upstream_error",
    "worker_lost",
    "budget_exceeded",
    "content_refused",
    "tool_not_available",
    "tool_call_rejected",
    "storage_fence",
    "storage_unavailable",
    "dispatch_grant_revoked",
    "dispatch_authority_lost",
    "oauth_reauth",
    "execution_token_usage_unknown",
];

/// Kinds whose default severity is `"warning"` (27 kinds).
pub const WARNING_KINDS: &[&str] = &[
    "ratelimit",
    "no_slot",
    "timeout",
    "network",
    "endpoint_unreachable",
    "tool_rounds_exhausted",
    "tool_timeout",
    "tool_loop",
    "premature_close",
    "abnormal_stop",
    "aborted",
    "server_offline",
    "server_busy",
    "task_start_failed",
    "event_delivery_failed",
    "context_compaction",
    "upstream_error",
    "worker_lost",
    "budget_exceeded",
    "content_refused",
    "tool_not_available",
    "tool_call_rejected",
    "storage_fence",
    "storage_unavailable",
    "dispatch_grant_revoked",
    "oauth_reauth",
    "execution_token_usage_unknown",
];

/// Kinds where retrying the same request is genuinely likely to help (19 kinds).
pub const RETRYABLE_KINDS: &[&str] = &[
    "ratelimit",
    "no_slot",
    "timeout",
    "network",
    "endpoint_unreachable",
    "premature_close",
    "abnormal_stop",
    "server_offline",
    "server_busy",
    "task_start_failed",
    "event_delivery_failed",
    "context_compaction",
    "tool_timeout",
    "tool_loop",
    "upstream_error",
    "worker_lost",
    "content_refused",
    "storage_fence",
    "storage_unavailable",
];

pub const REQUIRED_ENVELOPE_FIELDS: &[(&str, &str)] = &[
    ("kind", "str"),
    ("severity", "str"),
    ("retryable", "bool"),
    ("message", "str"),
    ("hint", "str"),
    ("detail", "str"),
    ("model", "str"),
    ("context", "str"),
    ("source", "str"),
    ("raw", "str"),
];

pub const OPTIONAL_ENVELOPE_FIELDS: &[(&str, &str)] = &[("titleKey", "str"), ("hintKey", "str")];

pub const CORE_FIELDS: &[&str] = &[
    "kind",
    "severity",
    "retryable",
    "message",
    "hint",
    "detail",
    "model",
    "context",
    "source",
    "raw",
    "titleKey",
    "hintKey",
];

pub const SEVERITIES: &[&str] = &["warning", "error"];

pub const SETTINGS_HINT_CN: &str = concat!(
    "• 打开 「设置 → Keys / Providers」，检查是否有 Key 被自动停用（429/余额耗尽），",
    "手动重新启用或添加新 Key。\n",
    "• 或者稍等几分钟，让 API 限额窗口重置后再试。\n",
    "• 若问题持续，可在设置中切换到其他可用模型 / Provider。"
);

pub const SETTINGS_HINT_EN: &str = concat!(
    "• Open \"Settings → Keys / Providers\" — check if any key was auto-disabled ",
    "(429 / quota exhausted) and re-enable or add a new key.\n",
    "• Or wait a few minutes for the API rate-limit window to reset, then retry.\n",
    "• If the issue persists, switch to another available model / provider in Settings."
);

pub const QUOTA_HINT_CN: &str = concat!(
    "• 打开 「设置 → Keys / Providers」，找到因余额耗尽（402）而停用的 Key，",
    "充值后重新启用，或添加其他有余额的 Key。\n",
    "• 该 Key 在充值或次日额度重置前不会自动恢复，等待限频窗口重置无效。\n",
    "• 若问题持续，可在设置中切换到其他可用模型 / Provider。"
);

pub const QUOTA_HINT_EN: &str = concat!(
    "• Open \"Settings → Keys / Providers\" and find the key disabled for credit ",
    "exhaustion (402): top it up and re-enable it, or add another key with credit.\n",
    "• This key does NOT recover by waiting for a rate-limit window — only a top-up ",
    "or the next daily reset restores it.\n",
    "• If the issue persists, switch to another available model / provider in Settings."
);

pub const PERMISSION_HINT_CN: &str = concat!(
    "• 展开错误详情确认具体 HTTP 状态和上游原因；403 也可能只表示当前模型未授权，",
    "并不等于 Key 永久失效。\n",
    "• 若其它请求也持续失败，再到「设置 → Keys」检查凭证；若仅该模型失败，",
    "请切换模型或申请模型权限。"
);

pub const PERMISSION_HINT_EN: &str = concat!(
    "• Expand the error details for the exact HTTP status and upstream reason. ",
    "A 403 can be model-specific and does not by itself prove the key is permanently invalid.\n",
    "• If other requests also keep failing, check Settings → Keys. If only this ",
    "model fails, switch models or request model access."
);

pub const TIMEOUT_HINT_CN: &str =
    "• 稍后重试。若持续超时，可在 「设置 → 模型默认」 切换到响应更快的模型。";

pub const TIMEOUT_HINT_EN: &str = concat!(
    "• Retry shortly. If timeouts persist, switch to a faster model ",
    "in \"Settings → Model defaults\"."
);

pub const NETWORK_HINT_CN: &str = "• 检查本机网络 / 代理设置，然后重试。";
pub const NETWORK_HINT_EN: &str = "• Check your network / proxy settings, then retry.";

pub const UNREACHABLE_HINT_CN: &str = concat!(
    "• 无法连接到模型服务端点（连接被拒绝或超时）——可能是本机代理/网络中断，",
    "也可能是自建/BYO 服务已宕机、端口未监听或防火墙不通。\n",
    "• 先检查本机网络/代理后重试；若确认服务可达仍失败，可在 ",
    "「设置 → 模型默认」 切换到其他可用模型。"
);

pub const UNREACHABLE_HINT_EN: &str = concat!(
    "• The model endpoint could not be reached (connection refused or timed out) — ",
    "this can be a local proxy/network outage OR the self-hosted / BYO server ",
    "being down, the port not listening, or a firewall blocking it.\n",
    "• Check your network / proxy and retry; if the server is confirmed reachable, ",
    "switch to another available model in \"Settings → Model defaults\"."
);

pub const GENERIC_HINT_CN: &str = concat!(
    "• 展开下方错误详情查看原始原因。\n",
    "• 若反复出现，请查看服务器日志（logs/error.log）定位根因；",
    "若确认是 Key/配额问题，再前往 「设置 → Keys / Providers」 处理。"
);

pub const GENERIC_HINT_EN: &str = concat!(
    "• Expand the error detail below for the underlying cause.\n",
    "• If it recurs, check the server logs (logs/error.log) for the root cause; ",
    "only if it proves to be a key/quota problem, go to \"Settings → Keys / Providers\"."
);

pub const OAUTH_REAUTH_HINT_CN: &str = concat!(
    "• 订阅登录已过期或已登出。前往 「设置 → 订阅登录」 重新登录对应服务（Codex / Claude / Kimi），",
    "登录成功后模型会立即恢复。\n",
    "• 这不是 API Key / 配额问题，无需修改 Keys。"
);

pub const OAUTH_REAUTH_HINT_EN: &str = concat!(
    "• The subscription session expired or was logged out. Open ",
    "\"Settings → Subscription sign-in\" and sign the service (Codex / Claude / Kimi) ",
    "back in — models recover immediately after.\n",
    "• This is NOT an API key / quota problem; do not edit Keys."
);

#[derive(Clone, Copy, Debug)]
pub struct TitleEntry {
    pub kind: &'static str,
    pub cn_title: &'static str,
    pub en_title: &'static str,
    pub cn_hint: &'static str,
    pub en_hint: &'static str,
}

pub const TITLES: &[TitleEntry] = &[
    TitleEntry {
        kind: "execution_token_usage_unknown",
        cn_title: "先前的模型用量尚未确认",
        en_title: "Previous model usage is unconfirmed",
        cn_hint: concat!(
            "先前模型请求的实际用量未能确认，因此暂停了新的模型调用。",
            "已生成的内容都会保留。\n",
            "点击“继续生成”即可在已保存的进度上接着生成；",
            "新的额度上限由系统自动分配，你不需要填写任何参数。继续可能产生额外费用。"
        ),
        en_hint: concat!(
            "Actual usage from an earlier model request could not be confirmed, so the next ",
            "model call was paused. Everything generated so far is kept.\n",
            "Choose “Continue generating” to carry on from the saved progress; the new, ",
            "limited budget is allocated automatically, so nothing has to be entered. ",
            "Continuing may incur additional charges."
        ),
    },
    TitleEntry {
        kind: "quota",
        cn_title: "⚠️ API Key 余额/配额已用尽",
        en_title: "API key quota exhausted",
        cn_hint: QUOTA_HINT_CN,
        en_hint: QUOTA_HINT_EN,
    },
    TitleEntry {
        kind: "ratelimit",
        cn_title: "⚠️ API 请求已达限频（429）",
        en_title: "API rate-limited (HTTP 429)",
        cn_hint: SETTINGS_HINT_CN,
        en_hint: SETTINGS_HINT_EN,
    },
    TitleEntry {
        kind: "permission",
        cn_title: "⚠️ 请求被拒绝（HTTP 401/403，凭证或模型权限不足）",
        en_title: "Request rejected (HTTP 401/403: credential or model permission)",
        cn_hint: PERMISSION_HINT_CN,
        en_hint: PERMISSION_HINT_EN,
    },
    TitleEntry {
        kind: "no_slot",
        cn_title: "⚠️ 当前没有可用的 API Key",
        en_title: "No available API key slot",
        cn_hint: SETTINGS_HINT_CN,
        en_hint: SETTINGS_HINT_EN,
    },
    TitleEntry {
        kind: "dispatch_exhausted",
        cn_title: "⚠️ 该模型所有 Key 的重试次数都已用尽",
        en_title: "All keys for this model have been exhausted",
        cn_hint: SETTINGS_HINT_CN,
        en_hint: SETTINGS_HINT_EN,
    },
    TitleEntry {
        kind: "timeout",
        cn_title: "⚠️ 请求超时",
        en_title: "Request timed out",
        cn_hint: TIMEOUT_HINT_CN,
        en_hint: TIMEOUT_HINT_EN,
    },
    TitleEntry {
        kind: "network",
        cn_title: "⚠️ 网络连接错误",
        en_title: "Network connection error",
        cn_hint: NETWORK_HINT_CN,
        en_hint: NETWORK_HINT_EN,
    },
    TitleEntry {
        kind: "endpoint_unreachable",
        cn_title: "⚠️ 模型服务端点无法连接",
        en_title: "Model endpoint unreachable",
        cn_hint: UNREACHABLE_HINT_CN,
        en_hint: UNREACHABLE_HINT_EN,
    },
    TitleEntry {
        kind: "content_filter",
        cn_title: "⚠️ 该回复被模型安全过滤器拦截",
        en_title: "Response blocked by the model's safety filter",
        cn_hint: "• 尝试换一种方式提问，或切换到其他模型。",
        en_hint: "• Try rephrasing the question or switching to another model.",
    },
    TitleEntry {
        kind: "invalid_image",
        cn_title: "⚠️ 图像内容被拒绝",
        en_title: "Image rejected by the API",
        cn_hint: "• 缩小或减少图片，再发送。",
        en_hint: "• Reduce image size or count and try again.",
    },
    TitleEntry {
        kind: "prompt_too_long",
        cn_title: "⚠️ 上下文已超过模型上限",
        en_title: "Context exceeds the model's limit",
        cn_hint: "• 已尝试自动压缩仍失败，请清理对话历史或切换到上下文更大的模型。",
        en_hint: concat!(
            "• Auto-compaction did not free enough room — ",
            "trim the history or switch to a larger-context model."
        ),
    },
    TitleEntry {
        kind: "stream_only",
        cn_title: "⚠️ 该模型仅支持流式调用",
        en_title: "Model only supports streaming",
        cn_hint: "• 请切换到其他模型（系统已自动避开该模型）。",
        en_hint: "• Switch to another model (this one is auto-excluded).",
    },
    TitleEntry {
        kind: "model_limit",
        cn_title: "⚠️ 输出长度超过模型上限",
        en_title: "Output exceeds model max_tokens",
        cn_hint: "• 系统已记住新的上限，可重试。",
        en_hint: "• The new limit has been recorded — retry.",
    },
    TitleEntry {
        kind: "tool_rounds_exhausted",
        cn_title: "⚠️ 工具调用轮数已达上限",
        en_title: "Tool call round limit reached",
        cn_hint: "• 模型未在限定轮数内得出最终答复，可点击 Continue 续写。",
        en_hint: concat!(
            "• The model did not finish within the per-task budget — ",
            "click Continue to extend."
        ),
    },
    TitleEntry {
        kind: "tool_timeout",
        cn_title: "⚠️ 工具调用连续超时",
        en_title: "Repeated tool-execution timeouts",
        cn_hint: "• 工具持续超时，建议简化任务或在 「设置 → 工具」 中调高超时时间。",
        en_hint: concat!(
            "• The tool keeps timing out — simplify the request or ",
            "raise the tool-timeout in Settings."
        ),
    },
    TitleEntry {
        kind: "tool_loop",
        cn_title: "⚠️ 模型陷入重复工具调用循环，已主动停止",
        en_title: "Model stuck in a repeated tool-call loop",
        cn_hint: concat!(
            "• 模型连续多轮重复完全相同或语义等价的工具调用，未获得新证据；系统先发送一次带恢复路径的纠偏指令，模型仍未推进后才主动停止，避免继续烧费。\n",
            "• 优先点击 Continue 从最近检查点继续；若没有 Continue 再 Retry。反复触发时请换个说法/拆小任务，或在 「设置 → 模型默认」 换一个模型。"
        ),
        en_hint: concat!(
            "• The model repeatedly issued identical or semantically equivalent tool calls ",
            "without obtaining new evidence. The system first sent one recovery instruction ",
            "and stopped only after there was still no progress, preventing further wasted spend.\n",
            "• Prefer Continue to resume from the latest checkpoint; use Retry if Continue is unavailable. If the same task keeps tripping this, rephrase / ",
            "split the task, or switch models in \"Settings → Model defaults\"."
        ),
    },
    TitleEntry {
        kind: "premature_close",
        cn_title: "⚠️ 网关/代理过早关闭流",
        en_title: "Gateway closed the stream prematurely",
        cn_hint: "• 重试已用完，回复可能不完整。可点击 Retry 重新生成。",
        en_hint: concat!(
            "• Retries exhausted — the response may be incomplete. ",
            "Click Retry to regenerate."
        ),
    },
    TitleEntry {
        kind: "abnormal_stop",
        cn_title: "⚠️ API 流异常终止（缺失 finish 标记）",
        en_title: "Stream ended without finish marker",
        cn_hint: "• 回复可能不完整。可点击 Retry 重新生成。",
        en_hint: "• The reply may be truncated. Click Retry to regenerate.",
    },
    TitleEntry {
        kind: "aborted",
        cn_title: "⏹️ 用户已中止",
        en_title: "Stopped by user",
        cn_hint: "",
        en_hint: "",
    },
    TitleEntry {
        kind: "server_offline",
        cn_title: "⚠️ 服务器离线",
        en_title: "Server offline",
        cn_hint: "• 等待服务器恢复后页面会自动重连，并尝试拉取已生成的内容。",
        en_hint: concat!(
            "• When the server comes back, this page will reconnect ",
            "automatically and try to recover any content that was generated."
        ),
    },
    TitleEntry {
        kind: "server_busy",
        cn_title: "⚠️ 服务器当前繁忙",
        en_title: "Server is temporarily busy",
        cn_hint: concat!(
            "• 服务暂时无法完成请求，请查看错误详情和服务端日志。",
            "本地并发任务数和内存余量不限制任务准入。"
        ),
        en_hint: concat!(
            "• The service could not complete the request. Check the ",
            "error detail and server logs. Local task counts and memory ",
            "headroom do not limit task admission."
        ),
    },
    TitleEntry {
        kind: "event_delivery_failed",
        cn_title: "⚠️ 本轮事件保存失败",
        en_title: "Turn event persistence failed",
        cn_hint: concat!(
            "• 服务端未能确认本轮事件已保存，后续发布已暂停；",
            "已确认保存的内容仍可读取。请检查错误详情中的存储或执行器故障，",
            "修复后重试。无需修改 API Key 或模型设置。"
        ),
        en_hint: concat!(
            "• The server could not confirm this turn event was saved, ",
            "so later publication is paused. Confirmed content remains ",
            "readable. Check the storage or worker failure in the error ",
            "detail, repair it, then retry. API keys and model settings ",
            "do not need to change."
        ),
    },
    TitleEntry {
        kind: "storage_unavailable",
        cn_title: "⚠️ 存储服务暂时不可用",
        en_title: "Storage service temporarily unavailable",
        cn_hint: concat!(
            "• 数据库暂时无法完成请求，请稍后重试；这与 API Key 或模型设置无关。\n",
            "• 若错误详情显示存储运行时已 degraded（连续崩溃后熔断，存储被围栏），",
            "重试无用——需要重启服务器进程才能恢复（服务器管理端执行 ",
            "python3 serverctl.py restart）。\n",
            "• 可在 logs/app.log 中检索 tofu.storage.runtime 确认存储运行时状态。"
        ),
        en_hint: concat!(
            "• The database could not complete the request; retry shortly. ",
            "This is unrelated to API keys or model settings.\n",
            "• If the error detail says the storage runtime is degraded ",
            "(fenced after repeated crashes), retrying will not help — only a ",
            "server process restart restores it (server manager: ",
            "python3 serverctl.py restart).\n",
            "• Check the tofu.storage.runtime entries in logs/app.log to ",
            "confirm the storage runtime state."
        ),
    },
    TitleEntry {
        kind: "task_start_failed",
        cn_title: "⚠️ 生成执行器未能启动",
        en_title: "Generation executor did not start",
        cn_hint: "• 本次请求已安全终止，没有后台任务仍在运行。请直接点击 Retry；若反复出现，请查看服务器日志（logs/error.log）。",
        en_hint: concat!(
            "• This request was settled safely and no background task is still running. ",
            "Click Retry; if it recurs, check logs/error.log."
        ),
    },
    TitleEntry {
        kind: "internal",
        cn_title: "⚠️ 内部错误",
        en_title: "Internal error",
        cn_hint: "• 请查看服务器日志（logs/error.log）了解详情。",
        en_hint: "• Check the server logs (logs/error.log) for details.",
    },
    TitleEntry {
        kind: "context_compaction",
        cn_title: "⚠️ 上下文压缩暂时未能完成",
        en_title: "Context compaction could not complete",
        cn_hint: concat!(
            "• 对话历史完整保留，未删除任何消息；本轮会在短暂退避后自动重试压缩。\n",
            "• 若反复出现，请展开错误详情查看压缩失败码（如 summary_dispatch_failed）：",
            "它指出是哪一步本地摘要没有完成，便于定位摘要路由或供应商限制；",
            "不需要仅凭此提示切换模型或删除历史。"
        ),
        en_hint: concat!(
            "• Conversation history is intact — no message was dropped. ",
            "The turn retries compaction automatically after a short backoff.\n",
            "• If it recurs, expand the details for the compaction failure code ",
            "(for example summary_dispatch_failed): it names the local summary ",
            "step that did not complete, which points at the summary route or a ",
            "provider limit; you do not need to switch models or delete history ",
            "because of this message alone."
        ),
    },
    TitleEntry {
        kind: "oauth_reauth",
        cn_title: "⚠️ 订阅登录已过期，请重新登录",
        en_title: "Subscription session expired — sign in again",
        cn_hint: OAUTH_REAUTH_HINT_CN,
        en_hint: OAUTH_REAUTH_HINT_EN,
    },
    TitleEntry {
        kind: "generic",
        cn_title: "⚠️ 模型调用失败",
        en_title: "LLM call failed",
        cn_hint: GENERIC_HINT_CN,
        en_hint: GENERIC_HINT_EN,
    },
    TitleEntry {
        kind: "bad_request",
        cn_title: "⚠️ 请求被上游 API 拒绝（HTTP 400）",
        en_title: "Request rejected by the API (HTTP 400)",
        cn_hint: concat!(
            "• 这不是 Key / 配额 / 429 问题——上游判定请求内容无效。展开下方错误详情查看具体原因。\n",
            "• 若反复出现且原因不明，请查看服务器日志（logs/error.log）。"
        ),
        en_hint: concat!(
            "• This is NOT a key / quota / 429 problem — the API rejected the request ",
            "payload itself. Expand the error detail below for the exact reason.\n",
            "• If it recurs with no clear cause, check the server logs (logs/error.log)."
        ),
    },
    TitleEntry {
        kind: "not_found",
        cn_title: "⚠️ 上游找不到该模型或路由（HTTP 404）",
        en_title: "Model or route not found upstream (HTTP 404)",
        cn_hint: concat!(
            "• 这不是 Key / 配额 / 429 问题——上游端点上不存在该模型或路由。订阅通道的瞬时 404 系统已自动重试；仍然出现说明上游持续故障或该模型已下线。\n",
            "• 可稍后重试；若反复出现，在 「设置 → 模型默认」 临时切换到其他可用模型。"
        ),
        en_hint: concat!(
            "• This is NOT a key / quota / 429 problem — the model or route does not exist on the upstream endpoint. Transient 404s on subscription channels are already retried automatically; a persistent one means the upstream is failing or the model was retired.\n",
            "• Retry shortly; if it recurs, temporarily switch to another available model in \"Settings → Model defaults\"."
        ),
    },
    TitleEntry {
        kind: "upstream_error",
        cn_title: "⚠️ 上游模型服务暂时不可用",
        en_title: "Upstream model service temporarily unavailable",
        cn_hint: concat!(
            "• 模型厂商或网关侧故障（不是本机 Key 问题），稍后重试通常可自行恢复。\n",
            "• 若持续数分钟仍失败，可在 「设置 → 模型默认」 临时切换到其他可用模型。"
        ),
        en_hint: concat!(
            "• The model vendor or gateway is failing (not a problem with your API keys) — ",
            "retrying shortly usually recovers.\n",
            "• If it keeps failing for several minutes, temporarily switch to another ",
            "available model in \"Settings → Model defaults\"."
        ),
    },
    TitleEntry {
        kind: "budget_exceeded",
        cn_title: "⚠️ 任务已达资源预算上限，已主动停止",
        en_title: "Task stopped at a resource budget cap",
        cn_hint: concat!(
            "• 本次任务达到已配置的费用、模型轮次、输入 token、工具输出或时长上限；已生成的内容已保留。\n",
            "• 如需继续：检查错误详情中的具体上限，调整对应任务预算后再继续。"
        ),
        en_hint: concat!(
            "• The task reached its configured cost, model-round, input-token, ",
            "tool-output, or elapsed-time limit; generated content is preserved.\n",
            "• To continue, inspect the specific limit in the error details and ",
            "adjust that task budget."
        ),
    },
    TitleEntry {
        kind: "content_refused",
        cn_title: "⚠️ 翻译质量校验未通过",
        en_title: "Translation rejected by quality check",
        cn_hint: concat!(
            "• 模型多次输出错误语言 / 空结果 / 失控文本，系统拒绝采用并已自动重试。稍后再试通常会命中正常模型。\n",
            "• 若反复出现，可在 「设置 → 模型默认」 为翻译换一个更稳定的模型。"
        ),
        en_hint: concat!(
            "• The models repeatedly produced wrong-language / empty / runaway output; ",
            "it was rejected and retried automatically. Retrying shortly usually lands a healthy model.\n",
            "• If it recurs, switch the translation model in \"Settings → Model defaults\"."
        ),
    },
    TitleEntry {
        kind: "worker_lost",
        cn_title: "⚠️ 任务工作进程丢失（长时间无进展）",
        en_title: "Task worker lost (no progress)",
        cn_hint: concat!(
            "• 后台工作进程长时间没有产出任何进展，已被判定死亡——重新发起任务是安全的，已生成的部分内容可能丢失。\n",
            "• 若反复出现，请查看服务器日志（logs/error.log）确认进程是否被异常终止。"
        ),
        en_hint: concat!(
            "• The background worker produced no progress for too long and was declared dead — ",
            "retrying the task is safe; partial output may have been lost.\n",
            "• If it recurs, check the server logs (logs/error.log) to see whether the process was killed."
        ),
    },
    TitleEntry {
        kind: "storage_fence",
        cn_title: "⚠️ 本轮被服务端存储一致性检查中止",
        en_title: "Turn stopped by a server-side storage consistency fence",
        cn_hint: concat!(
            "• 这不是你手动停止，也不是模型或网络问题——服务端存储权威端拒绝了本轮的事件写入",
            "（database_integrity），为保护数据一致性中止了本轮，已生成的内容已保留。\n",
            "• 点「重试」或「重新生成」通常会成功；若反复出现：先运行 ",
            "python3 -m lib.logging_pkg.log_diagnostics --conversation-id <会话ID>",
            "（或 GET /api/v4/logs/diagnostics?conversation_id=<会话ID>），",
            "再把故障时段 logs/app.log 中 tofu.storage.engine / lib.turn_lifecycle ",
            "的记录发给维护者定位。"
        ),
        en_hint: concat!(
            "• This was neither a manual stop nor a model/network issue — the server ",
            "storage authority rejected this turn's event writes (database_integrity) ",
            "and stopped the turn to protect consistency; generated content is preserved.\n",
            "• Retry / Regenerate usually succeeds; if it recurs, run ",
            "python3 -m lib.logging_pkg.log_diagnostics --conversation-id <id> ",
            "(or GET /api/v4/logs/diagnostics?conversation_id=<id>) first, ",
            "then share the logs/app.log entries from tofu.storage.engine / ",
            "lib.turn_lifecycle around the failure time with the maintainers."
        ),
    },
    TitleEntry {
        kind: "tool_not_available",
        cn_title: "⚠️ 模型调用了本轮不存在的工具，任务未完成",
        en_title: "Model called a tool that is not available this turn",
        cn_hint: concat!(
            "• 这不是 Key / 配额问题——模型反复调用了一个**本轮工具集里没有**的工具，",
            "该调用从未执行，任务因此停在半途。展开下方详情可看到具体工具名。\n",
            "• 常见原因：该能力在本会话未开启（如代码执行 / 浏览器 / 项目工具）。",
            "在工具栏打开对应开关后重试，或直接告诉模型改用已有的工具。"
        ),
        en_hint: concat!(
            "• This is NOT a key / quota problem — the model repeatedly called a tool that ",
            "is **not in this turn's toolset**, so it never executed and the task stopped ",
            "part-way. Expand the detail below for the exact tool name.\n",
            "• Usually the capability is switched OFF for this conversation (e.g. code ",
            "execution / browser / project tools). Enable it in the toolbar and retry, or ",
            "tell the model to use a tool it actually has."
        ),
    },
    TitleEntry {
        kind: "dispatch_grant_revoked",
        cn_title: "⏹️ 派发授权已撤销，任务已停止",
        en_title: "Stopped: the dispatch grant was revoked",
        cn_hint: concat!(
            "• 这不是在本会话中点击的停止：授权这个派发任务的项目派发授权已被撤销",
            "（由协调者取消、协调者会话中的停止或项目范围变更引起）。",
            "任务在下一次模型或工具调用前停止，不会自动重试；已生成的内容已保留。\n",
            "• 如仍需要这项工作，请在协调者会话中重新委派。"
        ),
        en_hint: concat!(
            "• This was not a Stop in this conversation: the project dispatch grant ",
            "that authorized this task was revoked (cancelled by the Coordinator, by a ",
            "Stop in the Coordinator conversation, or by a scope change). The task ",
            "stopped before its next model or tool call and is not retried ",
            "automatically; generated content is preserved.\n",
            "• If the work is still needed, delegate it again from the Coordinator ",
            "conversation."
        ),
    },
    TitleEntry {
        kind: "dispatch_authority_lost",
        cn_title: "⚠️ 派发授权丢失，任务已停止",
        en_title: "Stopped: dispatch authority was lost",
        cn_hint: concat!(
            "• 这不是手动停止：这个派发任务的授权载体丢失，或其授权无法重新确认",
            "（例如任务身份、执行关联或已登记的隔离工作区发生变化，或授权记录读取失败）。",
            "任务在下一次模型或工具调用前停止，不会自动重试；已生成的内容已保留。\n",
            "• 如仍需要这项工作，请在协调者会话中重新委派；若反复出现，",
            "请把 logs/app.log 中该任务的 project_dispatch 记录发给维护者。"
        ),
        en_hint: concat!(
            "• This was not a manual Stop: this dispatched task lost its admission ",
            "carrier, or its authority could not be re-established (for example a ",
            "changed task identity, execution association or registered isolated ",
            "workspace, or an unreadable grant record). It stopped before its next ",
            "model or tool call and is not retried automatically; generated content ",
            "is preserved.\n",
            "• If the work is still needed, delegate it again from the Coordinator ",
            "conversation; if this recurs, share the task's project_dispatch entries ",
            "from logs/app.log with the maintainers."
        ),
    },
    TitleEntry {
        kind: "tool_call_rejected",
        cn_title: "⚠️ 工具调用在执行前被拦截，任务未完成",
        en_title: "Tool call was blocked before execution",
        cn_hint: concat!(
            "• 这不是 Key / 配额问题。工具在执行前被安全、权限、模式、审批或参数校验拦截；",
            "展开下方详情可查看具体工具与原因。"
        ),
        en_hint: concat!(
            "• This is NOT a key / quota problem. A safety, authority, mode, approval, or ",
            "argument check blocked the tool before it ran; expand the detail for the exact ",
            "tool and reason."
        ),
    },
];

pub fn is_valid_kind(kind: &str) -> bool {
    KINDS.contains(&kind)
}

pub fn is_warning_kind(kind: &str) -> bool {
    WARNING_KINDS.contains(&kind)
}

pub fn is_retryable_kind(kind: &str) -> bool {
    RETRYABLE_KINDS.contains(&kind)
}

pub fn is_core_field(key: &str) -> bool {
    CORE_FIELDS.contains(&key)
}

pub fn lookup_title(kind: &str) -> &'static TitleEntry {
    if let Some(entry) = TITLES.iter().find(|entry| entry.kind == kind) {
        return entry;
    }
    TITLES
        .iter()
        .find(|entry| entry.kind == "generic")
        .expect("generic title entry must exist")
}

/// Export bilingual titles and hint constants for lazy Python PEP 562 hydration.
pub fn op_constants() -> CoreUtilsResult<Value> {
    let mut titles_map = Map::new();
    for entry in TITLES {
        titles_map.insert(
            entry.kind.to_string(),
            Value::Array(vec![
                Value::String(entry.cn_title.to_string()),
                Value::String(entry.en_title.to_string()),
                Value::String(entry.cn_hint.to_string()),
                Value::String(entry.en_hint.to_string()),
            ]),
        );
    }

    let mut hints_map = Map::new();
    for (name, text) in [
        ("_SETTINGS_HINT_CN", SETTINGS_HINT_CN),
        ("_SETTINGS_HINT_EN", SETTINGS_HINT_EN),
        ("_QUOTA_HINT_CN", QUOTA_HINT_CN),
        ("_QUOTA_HINT_EN", QUOTA_HINT_EN),
        ("_PERMISSION_HINT_CN", PERMISSION_HINT_CN),
        ("_PERMISSION_HINT_EN", PERMISSION_HINT_EN),
        ("_TIMEOUT_HINT_CN", TIMEOUT_HINT_CN),
        ("_TIMEOUT_HINT_EN", TIMEOUT_HINT_EN),
        ("_NETWORK_HINT_CN", NETWORK_HINT_CN),
        ("_NETWORK_HINT_EN", NETWORK_HINT_EN),
        ("_UNREACHABLE_HINT_CN", UNREACHABLE_HINT_CN),
        ("_UNREACHABLE_HINT_EN", UNREACHABLE_HINT_EN),
        ("_GENERIC_HINT_CN", GENERIC_HINT_CN),
        ("_GENERIC_HINT_EN", GENERIC_HINT_EN),
        ("_OAUTH_REAUTH_HINT_CN", OAUTH_REAUTH_HINT_CN),
        ("_OAUTH_REAUTH_HINT_EN", OAUTH_REAUTH_HINT_EN),
    ] {
        hints_map.insert(name.to_string(), Value::String(text.to_string()));
    }

    let mut out = Map::new();
    out.insert("titles".into(), Value::Object(titles_map));
    out.insert("hints".into(), Value::Object(hints_map));
    Ok(Value::Object(out))
}
