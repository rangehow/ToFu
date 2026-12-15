//! Single-authority multimodal generation capability compiler & subscription
//! auto-discovery (`contracts/media_generation_v1.schema.json`).
//!
//! Compiles an owner's normalized `tofu.model-routing/v2` document, official
//! `media_model_facts.json` projections, `subscription_accounts`, live quota
//! snapshots, and shared `HealthTable` cooldowns into the unified four-modality
//! capability matrix (`image`, `video`, `music`, `speech`).
//!
//! Design invariants:
//! - Never invents official list prices: uses `media_pricing` or maintained
//!   `official_media_pricing` from `media_model_facts.json`; marks
//!   `pricing_known: false` when official pricing is absent, and
//!   `included_in_subscription: true` when routed through a primary plan/OAuth
//!   subscription channel (`channel_tier == 0`).
//! - Binding ONE subscription or credential automatically exposes every verified
//!   multimodal capability that provider/subscription supports (unless revoked
//!   in `revocation_history` or disabled on the provider access/credential).
//! - Shares `HealthTable` cooldowns, multi-account quota gating, and companion
//!   `sub_credit_<id>` overflow ordering with chat routing.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::{json, Map, Value};
use tofu_contracts::generated_media_generation::{
    MediaCapabilitiesCatalog, MediaExecutionProtocol, MediaInputModality, MediaModality,
    MediaModelCapability, MediaProviderAdapter, MediaQuotaStatus, ModalitySummary,
    ParameterControlType, ParameterField, ParameterGroup, ParameterOption, PricingEstimate,
    SubscriptionSource, SubscriptionSourceKind, CONTRACT_VERSION,
};

use crate::candidate::{account_quota_rank, AccountRow, QuotaSnapshot};
use crate::health::{HealthTable, HealthTarget};
use crate::providers::infer_non_chat_capability;
use crate::subscriptions::{
    canonical_subscription_id, classify_provider, is_local_cli_provider, ProviderRole,
    COMPANION_CREDIT_PREFIX, OAUTH_PROVIDER_PREFIX,
};

const OFFICIAL_MEDIA_FACTS_JSON: &str =
    include_str!("../../../lib/model_info/media_model_facts.json");

#[derive(Clone, Debug)]
struct OfficialMediaFact {
    creator_id: String,
    model_id: String,
    kind: String,
    media_profile: Option<Map<String, Value>>,
    media_pricing: Option<Map<String, Value>>,
}

/// Optional runtime context passed by callers that have live OAuth quota
/// snapshots or in-memory `HealthTable` circuit state.
#[derive(Default)]
pub struct MediaDiscoveryContext<'a> {
    pub now: f64,
    pub health: Option<&'a HealthTable>,
    pub account_quotas: Option<&'a HashMap<String, QuotaSnapshot>>,
    pub extra_media_facts: Option<&'a [Value]>,
}

/// Resolved execution candidate for one media generation attempt (ordered by
/// subscription tier, quota health, and overflow preference).
#[derive(Clone, Debug)]
pub struct CompiledMediaRoute {
    pub capability: MediaModelCapability,
    pub base_url: String,
    pub protocol: String,
    pub connection_id: String,
    pub provider_access_id: String,
    pub credential_id: String,
    pub credential_kind: String,
    pub secret_reference: String,
    pub account_secret_reference: Option<String>,
    pub account_id: Option<String>,
    pub extra_headers: Vec<(String, String)>,
}

fn str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> &'a str {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
}

fn load_official_media_facts(extra: Option<&[Value]>) -> Vec<OfficialMediaFact> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut ingest = |item: &Value| {
        let Some(obj) = item.as_object() else {
            return;
        };
        let creator_id = str_field(obj, "creator_id").to_owned();
        let model_id = str_field(obj, "model_id").to_owned();
        let kind = str_field(obj, "kind").to_owned();
        if creator_id.is_empty() || model_id.is_empty() || kind.is_empty() {
            return;
        }
        let key = (
            creator_id.to_ascii_lowercase(),
            model_id.to_ascii_lowercase(),
        );
        if !seen.insert(key) {
            return;
        }
        out.push(OfficialMediaFact {
            creator_id,
            model_id,
            kind,
            media_profile: obj.get("media_profile").and_then(Value::as_object).cloned(),
            media_pricing: obj.get("media_pricing").and_then(Value::as_object).cloned(),
        });
    };
    if let Some(overlay) = extra {
        for item in overlay {
            ingest(item);
        }
    }
    if let Ok(Value::Object(root)) = serde_json::from_str::<Value>(OFFICIAL_MEDIA_FACTS_JSON) {
        if let Some(arr) = root.get("models").and_then(Value::as_array) {
            for item in arr {
                ingest(item);
            }
        }
    }
    out
}

pub fn modality_from_fact_kind(kind: &str) -> Option<MediaModality> {
    match kind.trim().to_ascii_lowercase().as_str() {
        "image_generation" | "image_gen" => Some(MediaModality::Image),
        "video_generation" | "video_gen" => Some(MediaModality::Video),
        "audio_generation" | "audio_gen" | "music_generation" => Some(MediaModality::Music),
        "speech_synthesis" | "tts" | "speech" => Some(MediaModality::Speech),
        _ => None,
    }
}

pub fn detect_provider_adapter(
    base_url: &str,
    wire_model: &str,
    provider_id: &str,
    creator_id: &str,
) -> MediaProviderAdapter {
    let b = base_url.to_ascii_lowercase();
    let m = wire_model.to_ascii_lowercase();
    let p = provider_id.to_ascii_lowercase();
    let c = creator_id.to_ascii_lowercase();
    let bare = m.rsplit('/').next().unwrap_or(&m);
    let ark_token = p.split(['_', '-']).any(|tok| tok == "ark");

    if b.contains("openrouter.ai") || p.contains("openrouter") {
        MediaProviderAdapter::Openrouter
    } else if b.contains("volces.com")
        || p.contains("volcengine")
        || ark_token
        || bare.contains("doubao-seed")
        || bare.contains("seedream")
        || bare.contains("seedance")
    {
        MediaProviderAdapter::VolcengineArk
    } else if b.contains("minimax.io")
        || b.contains("minimaxi.com")
        || b.contains("minimax.cn")
        || p.contains("minimax")
        || c == "minimax"
        || bare.contains("hailuo")
        || bare.contains("minimax-h3")
        || bare.starts_with("speech-0")
        || bare.starts_with("speech-2")
        || bare.starts_with("music-0")
        || bare.starts_with("music-2")
        || bare == "image-01"
    {
        MediaProviderAdapter::Minimax
    } else if b.contains("suno") || p.contains("suno") || c == "suno" || bare.contains("suno") {
        MediaProviderAdapter::Suno
    } else if (b.contains("x.ai") || p.contains("xai")) && bare.contains("grok-imagine") {
        MediaProviderAdapter::Xai
    } else if bare.starts_with("kling") || b.contains("klingai.com") || p.contains("kling") {
        MediaProviderAdapter::Kling
    } else if bare.starts_with("gen4")
        || bare == "aleph2"
        || bare == "act_two"
        || b.contains("runwayml.com")
        || p.contains("runway")
    {
        MediaProviderAdapter::Runway
    } else if b.contains("pixverse") || p.contains("pixverse") || bare == "v6-max" {
        MediaProviderAdapter::Pixverse
    } else if bare.starts_with("wan")
        || bare.starts_with("qwen-image")
        || bare.starts_with("qwen-tts")
        || bare.starts_with("cosyvoice")
        || b.contains("dashscope.aliyuncs.com")
        || b.contains("maas.aliyuncs.com")
        || p.contains("dashscope")
        || p.contains("bailian")
    {
        MediaProviderAdapter::Dashscope
    } else if b.contains("googleapis.com")
        || p.contains("google")
        || p.contains("gemini")
        || p.contains("antigravity")
        || c == "google"
        || bare.starts_with("veo-")
        || bare.starts_with("lyria-")
        || bare.starts_with("imagen-")
        || bare.starts_with("gemini-")
    {
        MediaProviderAdapter::GoogleGemini
    } else if b.contains("api.openai.com")
        || b.contains("chatgpt.com")
        || p == "openai"
        || p == "oauth_codex"
        || p == "sub_credit_codex"
        || c == "openai"
    {
        MediaProviderAdapter::Openai
    } else {
        MediaProviderAdapter::OpenaiCompat
    }
}

pub fn execution_protocol_for(
    modality: MediaModality,
    adapter: MediaProviderAdapter,
    profile: Option<&Map<String, Value>>,
) -> MediaExecutionProtocol {
    if let Some(raw) = profile
        .and_then(|p| p.get("execution_protocol"))
        .and_then(Value::as_str)
    {
        match raw {
            "sync" => return MediaExecutionProtocol::Sync,
            "async_poll" => return MediaExecutionProtocol::AsyncPoll,
            "sse_stream" => return MediaExecutionProtocol::SseStream,
            _ => {}
        }
    }
    match modality {
        MediaModality::Video => MediaExecutionProtocol::AsyncPoll,
        MediaModality::Image => match adapter {
            MediaProviderAdapter::Dashscope | MediaProviderAdapter::Kling => {
                MediaExecutionProtocol::AsyncPoll
            }
            _ => MediaExecutionProtocol::Sync,
        },
        MediaModality::Music => match adapter {
            MediaProviderAdapter::Openrouter => MediaExecutionProtocol::SseStream,
            MediaProviderAdapter::Suno => MediaExecutionProtocol::AsyncPoll,
            _ => MediaExecutionProtocol::Sync,
        },
        MediaModality::Speech => MediaExecutionProtocol::Sync,
    }
}

fn string_list(profile: Option<&Map<String, Value>>, key: &str) -> Vec<String> {
    profile
        .and_then(|p| p.get(key))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn number_list(profile: Option<&Map<String, Value>>, key: &str) -> Vec<f64> {
    profile
        .and_then(|p| p.get(key))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default()
}

fn bool_flag(profile: Option<&Map<String, Value>>, key: &str) -> Option<bool> {
    profile.and_then(|p| p.get(key)).and_then(Value::as_bool)
}

fn option_items(values: &[String]) -> Vec<ParameterOption> {
    values
        .iter()
        .map(|v| ParameterOption {
            value: v.clone(),
            label: v.clone(),
            hint: None,
        })
        .collect()
}

fn derive_aspect_ratios_from_sizes(sizes: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for s in sizes {
        let ratio = match s.as_str() {
            "1024x1024" | "2048x2048" | "512x512" => "1:1",
            "1536x1024" | "1792x1024" => "3:2",
            "1024x1536" | "1024x1792" => "2:3",
            "2048x1152" | "3840x2160" | "1920x1080" | "1280x720" => "16:9",
            "1152x2048" | "2160x3840" | "1080x1920" | "720x1280" => "9:16",
            "1632x1248" | "1088x832" => "4:3",
            "1248x1632" | "832x1088" => "3:4",
            _ => continue,
        };
        if !out.iter().any(|x| x == ratio) {
            out.push(ratio.to_owned());
        }
    }
    out
}

/// Synthesize declarative UI/API parameter fields from `(modality, adapter, media_profile)`.
pub fn synthesize_parameters(
    modality: MediaModality,
    adapter: MediaProviderAdapter,
    profile: Option<&Map<String, Value>>,
) -> Vec<ParameterField> {
    let mut fields = Vec::new();
    match modality {
        MediaModality::Image => {
            let sizes = string_list(profile, "sizes");
            let mut ratios = string_list(profile, "aspect_ratios");
            if ratios.is_empty() {
                ratios = derive_aspect_ratios_from_sizes(&sizes);
            }
            if ratios.is_empty() {
                ratios = vec![
                    "1:1".into(),
                    "16:9".into(),
                    "9:16".into(),
                    "4:3".into(),
                    "3:4".into(),
                ];
            }
            let default_ratio = ratios.first().cloned().unwrap_or_else(|| "1:1".into());
            fields.push(ParameterField {
                key: "aspect_ratio".into(),
                label: "画面比例".into(),
                control_type: ParameterControlType::Enum,
                group: ParameterGroup::Primary,
                required: false,
                default_value: Some(json!(default_ratio)),
                options: option_items(&ratios),
                min: None,
                max: None,
                step: None,
                unit: None,
                placeholder: None,
                description: Some("输出图像的宽高比".into()),
            });

            let resolutions = string_list(profile, "resolutions");
            if !resolutions.is_empty() {
                let default_res = resolutions[0].clone();
                fields.push(ParameterField {
                    key: "resolution".into(),
                    label: "分辨率".into(),
                    control_type: ParameterControlType::Enum,
                    group: ParameterGroup::Primary,
                    required: false,
                    default_value: Some(json!(default_res)),
                    options: option_items(&resolutions),
                    min: None,
                    max: None,
                    step: None,
                    unit: None,
                    placeholder: None,
                    description: Some("模型声明的输出清晰度档位".into()),
                });
            } else if !sizes.is_empty() {
                let default_size = sizes[0].clone();
                fields.push(ParameterField {
                    key: "size".into(),
                    label: "输出尺寸".into(),
                    control_type: ParameterControlType::Enum,
                    group: ParameterGroup::Primary,
                    required: false,
                    default_value: Some(json!(default_size)),
                    options: option_items(&sizes),
                    min: None,
                    max: None,
                    step: None,
                    unit: Some("px".into()),
                    placeholder: None,
                    description: Some("模型声明的像素尺寸".into()),
                });
            }

            let max_outputs = profile
                .and_then(|p| p.get("max_outputs"))
                .and_then(Value::as_u64)
                .unwrap_or(4);
            let count_choices: Vec<ParameterOption> = [1u64, 2, 4]
                .into_iter()
                .filter(|&c| c <= max_outputs.max(1))
                .map(|c| ParameterOption {
                    value: c.to_string(),
                    label: format!("{c} 张"),
                    hint: None,
                })
                .collect();
            if count_choices.len() > 1 {
                fields.push(ParameterField {
                    key: "n".into(),
                    label: "生成数量".into(),
                    control_type: ParameterControlType::Enum,
                    group: ParameterGroup::Primary,
                    required: false,
                    default_value: Some(json!("1")),
                    options: count_choices,
                    min: Some(1.0),
                    max: Some(max_outputs as f64),
                    step: Some(1.0),
                    unit: Some("张".into()),
                    placeholder: None,
                    description: Some("单次生成的候选图像数量".into()),
                });
            }

            let supports_edit = bool_flag(profile, "supports_edit").unwrap_or_else(|| {
                profile
                    .and_then(|p| p.get("input_modalities"))
                    .and_then(Value::as_array)
                    .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("image")))
            });
            if supports_edit {
                fields.push(ParameterField {
                    key: "reference_images".into(),
                    label: "参考图 / 改图输入".into(),
                    control_type: ParameterControlType::MediaRefList,
                    group: ParameterGroup::Reference,
                    required: false,
                    default_value: None,
                    options: Vec::new(),
                    min: None,
                    max: None,
                    step: None,
                    unit: None,
                    placeholder: Some("拖入或粘贴图片即可进入改图 / 重绘模式".into()),
                    description: Some("可选参考图或原图输入".into()),
                });
            }

            fields.push(ParameterField {
                key: "seed".into(),
                label: "随机种子".into(),
                control_type: ParameterControlType::Integer,
                group: ParameterGroup::Advanced,
                required: false,
                default_value: None,
                options: Vec::new(),
                min: Some(0.0),
                max: Some(2_147_483_647.0),
                step: Some(1.0),
                unit: None,
                placeholder: Some("留空自动随机".into()),
                description: Some("固定种子以复现相似构图".into()),
            });
        }
        MediaModality::Video => {
            let mut ratios = string_list(profile, "aspect_ratios");
            if ratios.is_empty() {
                ratios = vec!["16:9".into(), "9:16".into(), "1:1".into(), "4:3".into()];
            }
            fields.push(ParameterField {
                key: "aspect_ratio".into(),
                label: "画面比例".into(),
                control_type: ParameterControlType::Enum,
                group: ParameterGroup::Primary,
                required: false,
                default_value: Some(json!(ratios[0])),
                options: option_items(&ratios),
                min: None,
                max: None,
                step: None,
                unit: None,
                placeholder: None,
                description: Some("输出视频画幅比例".into()),
            });

            let mut resolutions = string_list(profile, "resolutions");
            if resolutions.is_empty() {
                resolutions = vec!["720p".into(), "1080p".into()];
            }
            fields.push(ParameterField {
                key: "resolution".into(),
                label: "分辨率".into(),
                control_type: ParameterControlType::Enum,
                group: ParameterGroup::Primary,
                required: false,
                default_value: Some(json!(resolutions[0])),
                options: option_items(&resolutions),
                min: None,
                max: None,
                step: None,
                unit: None,
                placeholder: None,
                description: Some("视频清晰度档位".into()),
            });

            let mut durations = number_list(profile, "durations_s");
            if durations.is_empty() {
                durations = vec![5.0, 10.0];
            }
            let dur_opts: Vec<ParameterOption> = durations
                .iter()
                .map(|d| {
                    let s = if (d.fract()).abs() < 1e-6 {
                        format!("{}", *d as i64)
                    } else {
                        format!("{d:.1}")
                    };
                    ParameterOption {
                        value: s.clone(),
                        label: format!("{s}s"),
                        hint: None,
                    }
                })
                .collect();
            let default_dur = dur_opts
                .first()
                .map(|o| o.value.clone())
                .unwrap_or_else(|| "5".into());
            fields.push(ParameterField {
                key: "duration_s".into(),
                label: "时长".into(),
                control_type: ParameterControlType::Enum,
                group: ParameterGroup::Primary,
                required: false,
                default_value: Some(json!(default_dur)),
                options: dur_opts,
                min: durations.first().copied(),
                max: durations.last().copied(),
                step: Some(1.0),
                unit: Some("s".into()),
                placeholder: None,
                description: Some("模型支持的可选视频时长".into()),
            });

            let fps_opts = number_list(profile, "fps_options");
            if !fps_opts.is_empty() {
                let opts: Vec<ParameterOption> = fps_opts
                    .iter()
                    .map(|f| {
                        let v = format!("{}", *f as i64);
                        ParameterOption {
                            value: v.clone(),
                            label: format!("{v} fps"),
                            hint: None,
                        }
                    })
                    .collect();
                let default_fps = opts[0].value.clone();
                fields.push(ParameterField {
                    key: "fps".into(),
                    label: "帧率".into(),
                    control_type: ParameterControlType::Enum,
                    group: ParameterGroup::Advanced,
                    required: false,
                    default_value: Some(json!(default_fps)),
                    options: opts,
                    min: None,
                    max: None,
                    step: None,
                    unit: Some("fps".into()),
                    placeholder: None,
                    description: Some("输出帧率".into()),
                });
            }

            if bool_flag(profile, "native_audio").unwrap_or(false) {
                fields.push(ParameterField {
                    key: "generate_audio".into(),
                    label: "同步声画".into(),
                    control_type: ParameterControlType::Boolean,
                    group: ParameterGroup::Primary,
                    required: false,
                    default_value: Some(json!(true)),
                    options: Vec::new(),
                    min: None,
                    max: None,
                    step: None,
                    unit: None,
                    placeholder: None,
                    description: Some("同步生成环境音与配音音轨".into()),
                });
            }

            let supports_frames =
                bool_flag(profile, "supports_first_last_frame").unwrap_or_else(|| {
                    profile
                        .and_then(|p| p.get("input_modalities"))
                        .and_then(Value::as_array)
                        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("image")))
                });
            if supports_frames {
                fields.push(ParameterField {
                    key: "first_frame".into(),
                    label: "首帧参考图".into(),
                    control_type: ParameterControlType::MediaRef,
                    group: ParameterGroup::Reference,
                    required: false,
                    default_value: None,
                    options: Vec::new(),
                    min: None,
                    max: None,
                    step: None,
                    unit: None,
                    placeholder: Some("选择首帧图实现图生视频 (I2V)".into()),
                    description: Some("锁定首帧画面进行动态演绎".into()),
                });
                fields.push(ParameterField {
                    key: "last_frame".into(),
                    label: "尾帧参考图".into(),
                    control_type: ParameterControlType::MediaRef,
                    group: ParameterGroup::Reference,
                    required: false,
                    default_value: None,
                    options: Vec::new(),
                    min: None,
                    max: None,
                    step: None,
                    unit: None,
                    placeholder: Some("可选尾帧图实现首尾帧过渡".into()),
                    description: Some("锁定镜头终帧画面".into()),
                });
            }

            fields.push(ParameterField {
                key: "seed".into(),
                label: "随机种子".into(),
                control_type: ParameterControlType::Integer,
                group: ParameterGroup::Advanced,
                required: false,
                default_value: None,
                options: Vec::new(),
                min: Some(0.0),
                max: Some(2_147_483_647.0),
                step: Some(1.0),
                unit: None,
                placeholder: Some("留空自动随机".into()),
                description: None,
            });
        }
        MediaModality::Music => {
            fields.push(ParameterField {
                key: "instrumental".into(),
                label: "纯音乐".into(),
                control_type: ParameterControlType::Boolean,
                group: ParameterGroup::Primary,
                required: false,
                default_value: Some(json!(false)),
                options: Vec::new(),
                min: None,
                max: None,
                step: None,
                unit: None,
                placeholder: None,
                description: Some("开启后生成无人声纯器乐曲目".into()),
            });

            let styles = string_list(profile, "styles");
            fields.push(ParameterField {
                key: "style".into(),
                label: "风格 / 流派".into(),
                control_type: if styles.is_empty() {
                    ParameterControlType::Text
                } else {
                    ParameterControlType::Enum
                },
                group: ParameterGroup::Primary,
                required: false,
                default_value: styles.first().map(|s| json!(s)),
                options: option_items(&styles),
                min: None,
                max: None,
                step: None,
                unit: None,
                placeholder: Some("例如：Ambient Piano, Lo-Fi, Cinematic Orchestral".into()),
                description: Some("指定乐器编配、情绪或流派标签".into()),
            });

            let durations = number_list(profile, "durations_s");
            if !durations.is_empty() {
                let dur_opts: Vec<ParameterOption> = durations
                    .iter()
                    .map(|d| {
                        let s = format!("{}", *d as i64);
                        ParameterOption {
                            value: s.clone(),
                            label: format!("{s}s"),
                            hint: None,
                        }
                    })
                    .collect();
                let default_dur = dur_opts[0].value.clone();
                fields.push(ParameterField {
                    key: "duration_s".into(),
                    label: "时长".into(),
                    control_type: ParameterControlType::Enum,
                    group: ParameterGroup::Primary,
                    required: false,
                    default_value: Some(json!(default_dur)),
                    options: dur_opts,
                    min: durations.first().copied(),
                    max: durations.last().copied(),
                    step: Some(1.0),
                    unit: Some("s".into()),
                    placeholder: None,
                    description: None,
                });
            }

            let mut formats = string_list(profile, "audio_formats");
            if formats.is_empty() {
                formats = match adapter {
                    MediaProviderAdapter::GoogleGemini | MediaProviderAdapter::Openrouter => {
                        vec!["wav".into(), "mp3".into()]
                    }
                    _ => vec!["mp3".into(), "wav".into()],
                };
            }
            fields.push(ParameterField {
                key: "audio_format".into(),
                label: "音频格式".into(),
                control_type: ParameterControlType::Enum,
                group: ParameterGroup::Advanced,
                required: false,
                default_value: Some(json!(formats[0])),
                options: option_items(&formats),
                min: None,
                max: None,
                step: None,
                unit: None,
                placeholder: None,
                description: None,
            });

            fields.push(ParameterField {
                key: "lyrics".into(),
                label: "歌词".into(),
                control_type: ParameterControlType::Textarea,
                group: ParameterGroup::Advanced,
                required: false,
                default_value: None,
                options: Vec::new(),
                min: None,
                max: None,
                step: None,
                unit: None,
                placeholder: Some("[Verse]\n微风掠过清晨的窗台…\n[Chorus]\n…".into()),
                description: Some("非纯音乐模式下可选填完整歌词与段落标记".into()),
            });

            fields.push(ParameterField {
                key: "seed".into(),
                label: "随机种子".into(),
                control_type: ParameterControlType::Integer,
                group: ParameterGroup::Advanced,
                required: false,
                default_value: None,
                options: Vec::new(),
                min: Some(0.0),
                max: Some(2_147_483_647.0),
                step: Some(1.0),
                unit: None,
                placeholder: Some("留空自动随机".into()),
                description: None,
            });
        }
        MediaModality::Speech => {
            let mut voices = string_list(profile, "voices");
            if voices.is_empty() {
                voices = match adapter {
                    MediaProviderAdapter::Minimax => vec![
                        "male-qn-qingse".into(),
                        "female-shaonv".into(),
                        "female-yujie".into(),
                        "presenter_male".into(),
                        "presenter_female".into(),
                    ],
                    MediaProviderAdapter::GoogleGemini => {
                        vec![
                            "Kore".into(),
                            "Puck".into(),
                            "Charon".into(),
                            "Aoede".into(),
                        ]
                    }
                    MediaProviderAdapter::Dashscope => {
                        vec!["Cherry".into(), "Ethan".into(), "Chelsie".into()]
                    }
                    _ => vec![
                        "alloy".into(),
                        "coral".into(),
                        "nova".into(),
                        "onyx".into(),
                        "sage".into(),
                        "shimmer".into(),
                    ],
                };
            }
            fields.push(ParameterField {
                key: "voice".into(),
                label: "音色".into(),
                control_type: ParameterControlType::Enum,
                group: ParameterGroup::Primary,
                required: false,
                default_value: Some(json!(voices[0])),
                options: option_items(&voices),
                min: None,
                max: None,
                step: None,
                unit: None,
                placeholder: None,
                description: Some("选择配音说话人音色".into()),
            });

            fields.push(ParameterField {
                key: "speed".into(),
                label: "语速".into(),
                control_type: ParameterControlType::Number,
                group: ParameterGroup::Primary,
                required: false,
                default_value: Some(json!(1.0)),
                options: Vec::new(),
                min: Some(0.5),
                max: Some(2.0),
                step: Some(0.1),
                unit: Some("x".into()),
                placeholder: None,
                description: Some("语音播放倍率 (0.5x – 2.0x)".into()),
            });

            let mut formats = string_list(profile, "audio_formats");
            if formats.is_empty() {
                formats = vec!["mp3".into(), "wav".into(), "opus".into()];
            }
            fields.push(ParameterField {
                key: "audio_format".into(),
                label: "输出格式".into(),
                control_type: ParameterControlType::Enum,
                group: ParameterGroup::Advanced,
                required: false,
                default_value: Some(json!(formats[0])),
                options: option_items(&formats),
                min: None,
                max: None,
                step: None,
                unit: None,
                placeholder: None,
                description: None,
            });

            fields.push(ParameterField {
                key: "instructions".into(),
                label: "情绪 / 语气指令".into(),
                control_type: ParameterControlType::Text,
                group: ParameterGroup::Advanced,
                required: false,
                default_value: None,
                options: Vec::new(),
                min: None,
                max: None,
                step: None,
                unit: None,
                placeholder: Some("例如：沉稳温暖的纪录片旁白".into()),
                description: Some("可选语气与表达风格提示".into()),
            });
        }
    }
    fields
}

fn build_pricing_estimate(
    media_pricing: Option<&Map<String, Value>>,
    included_in_subscription: bool,
) -> PricingEstimate {
    if let Some(pricing) = media_pricing {
        let currency = pricing
            .get("currency")
            .and_then(Value::as_str)
            .unwrap_or("USD")
            .to_owned();
        if let Some(rates) = pricing.get("rates").and_then(Value::as_array) {
            let best = rates.iter().filter_map(Value::as_object).min_by(|a, b| {
                let pa = a.get("price").and_then(Value::as_f64).unwrap_or(f64::MAX);
                let pb = b.get("price").and_then(Value::as_f64).unwrap_or(f64::MAX);
                pa.total_cmp(&pb)
            });
            if let Some(rate) = best {
                let unit = rate
                    .get("unit")
                    .and_then(Value::as_str)
                    .unwrap_or("per_request")
                    .to_owned();
                let price = rate.get("price").and_then(Value::as_f64);
                let tier = rate.get("tier").and_then(Value::as_str).map(str::to_owned);
                let estimated = rate
                    .get("estimated")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                return PricingEstimate {
                    currency,
                    unit,
                    unit_price: price,
                    estimated_cost: if included_in_subscription {
                        Some(0.0)
                    } else {
                        price
                    },
                    tier,
                    estimated,
                    pricing_known: price.is_some(),
                    included_in_subscription,
                };
            }
        }
    }
    PricingEstimate {
        currency: "USD".into(),
        unit: if included_in_subscription {
            "included_in_plan".into()
        } else {
            "unknown".into()
        },
        unit_price: None,
        estimated_cost: if included_in_subscription {
            Some(0.0)
        } else {
            None
        },
        tier: None,
        estimated: true,
        pricing_known: included_in_subscription,
        included_in_subscription,
    }
}

/// Official creator/model pairs unlocked automatically when an owner binds a
/// verified provider or subscription credential whose `/models` endpoint may
/// omit non-chat media endpoints. Only models present in
/// `lib/model_info/media_model_facts.json` (or explicitly documented official
/// creator media APIs) are listed; prices are NEVER invented.
struct SubscriptionMediaUnlock {
    creator_id: &'static str,
    model_id: &'static str,
    wire_model_id: &'static str,
    display_name: &'static str,
    modality: MediaModality,
}

fn auto_unlocks_for_provider(
    provider_id: &str,
    base_url: &str,
) -> &'static [SubscriptionMediaUnlock] {
    let p = provider_id.to_ascii_lowercase();
    let b = base_url.to_ascii_lowercase();
    let sub = canonical_subscription_id(&p);
    let ark_token = p.split(['_', '-']).any(|t| t == "ark");

    if p == "openai" || sub == "codex" || b.contains("api.openai.com") {
        &[
            SubscriptionMediaUnlock {
                creator_id: "openai",
                model_id: "gpt-image-2",
                wire_model_id: "gpt-image-2",
                display_name: "GPT Image 2",
                modality: MediaModality::Image,
            },
            SubscriptionMediaUnlock {
                creator_id: "openai",
                model_id: "gpt-image-1.5",
                wire_model_id: "gpt-image-1.5",
                display_name: "GPT Image 1.5",
                modality: MediaModality::Image,
            },
            SubscriptionMediaUnlock {
                creator_id: "openai",
                model_id: "sora-2",
                wire_model_id: "sora-2",
                display_name: "Sora 2",
                modality: MediaModality::Video,
            },
            SubscriptionMediaUnlock {
                creator_id: "openai",
                model_id: "gpt-4o-mini-tts",
                wire_model_id: "gpt-4o-mini-tts",
                display_name: "GPT-4o Mini TTS",
                modality: MediaModality::Speech,
            },
            SubscriptionMediaUnlock {
                creator_id: "openai",
                model_id: "tts-1-hd",
                wire_model_id: "tts-1-hd",
                display_name: "OpenAI TTS-1 HD",
                modality: MediaModality::Speech,
            },
        ]
    } else if p.contains("google")
        || p.contains("gemini")
        || sub == "antigravity"
        || b.contains("googleapis.com")
    {
        &[
            SubscriptionMediaUnlock {
                creator_id: "google",
                model_id: "gemini-3.1-flash-image-preview",
                wire_model_id: "gemini-3.1-flash-image-preview",
                display_name: "Nano Banana 2 (Gemini 3.1 Flash Image)",
                modality: MediaModality::Image,
            },
            SubscriptionMediaUnlock {
                creator_id: "google",
                model_id: "gemini-3-pro-image-preview",
                wire_model_id: "gemini-3-pro-image-preview",
                display_name: "Gemini 3 Pro Image",
                modality: MediaModality::Image,
            },
            SubscriptionMediaUnlock {
                creator_id: "google",
                model_id: "imagen-4.0-generate-001",
                wire_model_id: "imagen-4.0-generate-001",
                display_name: "Imagen 4",
                modality: MediaModality::Image,
            },
            SubscriptionMediaUnlock {
                creator_id: "google",
                model_id: "veo-3.1-generate-preview",
                wire_model_id: "veo-3.1-generate-preview",
                display_name: "Veo 3.1",
                modality: MediaModality::Video,
            },
            SubscriptionMediaUnlock {
                creator_id: "google",
                model_id: "lyria-3-pro",
                wire_model_id: "lyria-3-pro",
                display_name: "Lyria 3 Pro",
                modality: MediaModality::Music,
            },
            SubscriptionMediaUnlock {
                creator_id: "google",
                model_id: "gemini-2.5-flash-preview-tts",
                wire_model_id: "gemini-2.5-flash-preview-tts",
                display_name: "Gemini 2.5 Flash TTS",
                modality: MediaModality::Speech,
            },
        ]
    } else if p.contains("minimax")
        || sub == "minimax_mplan"
        || b.contains("minimax.io")
        || b.contains("minimax.cn")
        || b.contains("minimaxi.com")
    {
        &[
            SubscriptionMediaUnlock {
                creator_id: "minimax",
                model_id: "image-01",
                wire_model_id: "image-01",
                display_name: "MiniMax Image-01",
                modality: MediaModality::Image,
            },
            SubscriptionMediaUnlock {
                creator_id: "minimax",
                model_id: "MiniMax-H3",
                wire_model_id: "MiniMax-H3",
                display_name: "MiniMax H3 Video",
                modality: MediaModality::Video,
            },
            SubscriptionMediaUnlock {
                creator_id: "minimax",
                model_id: "music-2.5",
                wire_model_id: "music-2.5",
                display_name: "MiniMax Music 2.5",
                modality: MediaModality::Music,
            },
            SubscriptionMediaUnlock {
                creator_id: "minimax",
                model_id: "speech-2.6-hd",
                wire_model_id: "speech-2.6-hd",
                display_name: "MiniMax Speech 2.6 HD",
                modality: MediaModality::Speech,
            },
        ]
    } else if p.contains("dashscope")
        || p.contains("bailian")
        || b.contains("dashscope.aliyuncs.com")
        || b.contains("maas.aliyuncs.com")
    {
        &[
            SubscriptionMediaUnlock {
                creator_id: "alibaba",
                model_id: "qwen-image",
                wire_model_id: "qwen-image",
                display_name: "Qwen Image (通义万相)",
                modality: MediaModality::Image,
            },
            SubscriptionMediaUnlock {
                creator_id: "alibaba",
                model_id: "wan2.6-t2v",
                wire_model_id: "wan2.6-t2v",
                display_name: "Wan 2.6 Video",
                modality: MediaModality::Video,
            },
            SubscriptionMediaUnlock {
                creator_id: "alibaba",
                model_id: "qwen-tts",
                wire_model_id: "qwen-tts",
                display_name: "Qwen TTS",
                modality: MediaModality::Speech,
            },
        ]
    } else if p.contains("volcengine") || ark_token || b.contains("volces.com") {
        &[
            SubscriptionMediaUnlock {
                creator_id: "bytedance",
                model_id: "doubao-seedream-5-0-260128",
                wire_model_id: "doubao-seedream-5-0-260128",
                display_name: "Seedream 5.0",
                modality: MediaModality::Image,
            },
            SubscriptionMediaUnlock {
                creator_id: "bytedance",
                model_id: "doubao-seedance-2-0-pro",
                wire_model_id: "doubao-seedance-2-0-pro",
                display_name: "Seedance 2.0 Pro",
                modality: MediaModality::Video,
            },
        ]
    } else if p.contains("kling") || b.contains("klingai.com") {
        &[
            SubscriptionMediaUnlock {
                creator_id: "kuaishou",
                model_id: "kling-3.0",
                wire_model_id: "kling-3.0",
                display_name: "Kling 3.0 Video",
                modality: MediaModality::Video,
            },
            SubscriptionMediaUnlock {
                creator_id: "kuaishou",
                model_id: "kling-image-o1",
                wire_model_id: "kling-image-o1",
                display_name: "Kling Image O1",
                modality: MediaModality::Image,
            },
        ]
    } else if p.contains("suno") || b.contains("suno") {
        &[SubscriptionMediaUnlock {
            creator_id: "suno",
            model_id: "suno-v4.5",
            wire_model_id: "suno-v4.5",
            display_name: "Suno v4.5",
            modality: MediaModality::Music,
        }]
    } else if p.contains("runway") || b.contains("runwayml.com") {
        &[SubscriptionMediaUnlock {
            creator_id: "runway",
            model_id: "gen4.5",
            wire_model_id: "gen4.5",
            display_name: "Runway Gen-4.5",
            modality: MediaModality::Video,
        }]
    } else if p.contains("xai") || b.contains("api.x.ai") {
        &[SubscriptionMediaUnlock {
            creator_id: "xai",
            model_id: "grok-imagine-video",
            wire_model_id: "grok-imagine-video",
            display_name: "Grok Imagine Video",
            modality: MediaModality::Video,
        }]
    } else {
        &[]
    }
}

fn modalities_for_offering(
    offering: &Map<String, Value>,
    model_doc: Option<&Map<String, Value>>,
    model_id: &str,
    fact: Option<&OfficialMediaFact>,
) -> Vec<MediaModality> {
    let mut found = BTreeSet::new();
    let mut collect_caps = |arr: &[Value]| {
        for item in arr {
            if let Some(cap) = item.as_str() {
                match cap.trim().to_ascii_lowercase().as_str() {
                    "image_gen" | "image_generation" => {
                        found.insert(MediaModality::Image);
                    }
                    "video_gen" | "video_generation" => {
                        found.insert(MediaModality::Video);
                    }
                    "audio_gen" | "audio_generation" | "music_gen" | "music_generation" => {
                        found.insert(MediaModality::Music);
                    }
                    "tts" | "speech" | "speech_synthesis" | "audio_speech" => {
                        found.insert(MediaModality::Speech);
                    }
                    _ => {}
                }
            }
        }
    };
    if let Some(arr) = offering.get("capabilities").and_then(Value::as_array) {
        collect_caps(arr);
    }
    if let Some(arr) = model_doc
        .and_then(|m| m.get("capabilities"))
        .and_then(Value::as_array)
    {
        collect_caps(arr);
    }
    if let Some(profile_mod) = model_doc
        .and_then(|m| {
            m.get("media_profile")
                .or_else(|| m.get("official_media_profile"))
        })
        .and_then(|p| p.get("generation_modality"))
        .and_then(Value::as_str)
        .and_then(MediaModality::parse)
    {
        found.insert(profile_mod);
    }
    if found.is_empty() {
        if let Some(f) = fact {
            if let Some(m) = modality_from_fact_kind(&f.kind) {
                found.insert(m);
            }
        }
    }
    if found.is_empty() {
        if let Some(cap) = infer_non_chat_capability(model_id) {
            if let Some(m) = MediaModality::parse(cap) {
                found.insert(m);
            }
        }
    }
    found.into_iter().collect()
}

fn input_modalities_for(
    modality: MediaModality,
    profile: Option<&Map<String, Value>>,
    supports_edit: bool,
    supports_first_last_frame: bool,
) -> Vec<MediaInputModality> {
    if let Some(arr) = profile
        .and_then(|p| p.get("input_modalities"))
        .and_then(Value::as_array)
    {
        let parsed: Vec<MediaInputModality> = arr
            .iter()
            .filter_map(Value::as_str)
            .filter_map(|s| match s {
                "text" => Some(MediaInputModality::Text),
                "image" => Some(MediaInputModality::Image),
                "audio" => Some(MediaInputModality::Audio),
                "video" => Some(MediaInputModality::Video),
                _ => None,
            })
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    match modality {
        MediaModality::Image => {
            if supports_edit {
                vec![MediaInputModality::Text, MediaInputModality::Image]
            } else {
                vec![MediaInputModality::Text]
            }
        }
        MediaModality::Video => {
            if supports_first_last_frame {
                vec![MediaInputModality::Text, MediaInputModality::Image]
            } else {
                vec![MediaInputModality::Text]
            }
        }
        MediaModality::Music | MediaModality::Speech => vec![MediaInputModality::Text],
    }
}

fn output_modalities_for(modality: MediaModality) -> Vec<MediaInputModality> {
    match modality {
        MediaModality::Image => vec![MediaInputModality::Image],
        MediaModality::Video => vec![MediaInputModality::Video],
        MediaModality::Music | MediaModality::Speech => vec![MediaInputModality::Audio],
    }
}

fn source_kind_for(
    provider_id: &str,
    cred_kind: &str,
    role: ProviderRole,
) -> SubscriptionSourceKind {
    if is_local_cli_provider(provider_id) || cred_kind == "local_identity" {
        SubscriptionSourceKind::Local
    } else if provider_id.starts_with(OAUTH_PROVIDER_PREFIX) || cred_kind == "oauth" {
        SubscriptionSourceKind::Oauth
    } else if role == ProviderRole::SubscriptionApiCredit
        || provider_id.starts_with(COMPANION_CREDIT_PREFIX)
    {
        SubscriptionSourceKind::ApiCredit
    } else if role == ProviderRole::SubscriptionPrimary || cred_kind == "subscription" {
        SubscriptionSourceKind::PlanKey
    } else {
        SubscriptionSourceKind::ApiKey
    }
}

/// Compile every authorized multimodal route + unified catalog from an owner's
/// `tofu.model-routing/v2` document.
pub fn compile_media_routes(
    doc: &Map<String, Value>,
    ctx: &MediaDiscoveryContext<'_>,
) -> (MediaCapabilitiesCatalog, Vec<CompiledMediaRoute>) {
    let facts = load_official_media_facts(ctx.extra_media_facts);
    let facts_by_pair: HashMap<(String, String), &OfficialMediaFact> = facts
        .iter()
        .map(|f| {
            (
                (
                    f.creator_id.to_ascii_lowercase(),
                    f.model_id.to_ascii_lowercase(),
                ),
                f,
            )
        })
        .collect();
    let facts_by_model: HashMap<String, &OfficialMediaFact> = facts
        .iter()
        .map(|f| (f.model_id.to_ascii_lowercase(), f))
        .collect();

    let providers_by_id: HashMap<&str, &Map<String, Value>> = doc
        .get("providers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter_map(|p| {
            let id = str_field(p, "provider_id");
            (!id.is_empty()).then_some((id, p))
        })
        .collect();

    let models_by_pair: HashMap<(String, String), &Map<String, Value>> = doc
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter_map(|m| {
            let c = str_field(m, "creator_id");
            let id = str_field(m, "model_id");
            (!c.is_empty() && !id.is_empty())
                .then_some(((c.to_ascii_lowercase(), id.to_ascii_lowercase()), m))
        })
        .collect();

    let accesses_by_id: HashMap<&str, &Map<String, Value>> = doc
        .get("provider_accesses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter_map(|a| {
            let id = str_field(a, "provider_access_id");
            (!id.is_empty()).then_some((id, a))
        })
        .collect();

    let mut connections_by_access: HashMap<&str, Vec<&Map<String, Value>>> = HashMap::new();
    let mut connections_by_id: HashMap<&str, &Map<String, Value>> = HashMap::new();
    for conn in doc
        .get("connections")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
    {
        if conn.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let cid = str_field(conn, "connection_id");
        let aid = str_field(conn, "provider_access_id");
        if !cid.is_empty() {
            connections_by_id.insert(cid, conn);
        }
        if !aid.is_empty() {
            connections_by_access.entry(aid).or_default().push(conn);
        }
    }
    for conns in connections_by_access.values_mut() {
        conns.sort_by_key(|c| c.get("priority").and_then(Value::as_i64).unwrap_or(100));
    }

    let mut credentials_by_access: HashMap<&str, Vec<&Map<String, Value>>> = HashMap::new();
    for cred in doc
        .get("credentials")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
    {
        if cred.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let aid = str_field(cred, "provider_access_id");
        if !aid.is_empty() {
            credentials_by_access.entry(aid).or_default().push(cred);
        }
    }

    let mut accounts_by_cred: HashMap<String, Vec<AccountRow>> = HashMap::new();
    let mut account_meta_by_id: HashMap<String, (String, String)> = HashMap::new();
    for row in doc
        .get("subscription_accounts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
    {
        let account_id = str_field(row, "account_id").to_owned();
        let cred_id = str_field(row, "credential_id").to_owned();
        let secret_ref = str_field(row, "secret_reference").to_owned();
        let alias = str_field(row, "alias").to_owned();
        if account_id.is_empty() || cred_id.is_empty() {
            continue;
        }
        account_meta_by_id.insert(account_id.clone(), (alias, secret_ref));
        accounts_by_cred
            .entry(cred_id)
            .or_default()
            .push(AccountRow {
                account_id,
                provider: str_field(row, "provider").to_owned(),
                subject_fingerprint: str_field(row, "subject_fingerprint").to_owned(),
                expires_at: row.get("expires_at").and_then(Value::as_f64).unwrap_or(0.0),
                is_default: row
                    .get("is_default")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            });
    }

    // Track revoked (credential_id, creator_id, model_id) rows so auto-discovery
    // never resurrects explicitly revoked models.
    let mut revoked_models: BTreeSet<(String, String, String)> = BTreeSet::new();
    for rev in doc
        .get("revocation_history")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
    {
        if rev.get("model_revoked").and_then(Value::as_bool) == Some(true) {
            revoked_models.insert((
                str_field(rev, "credential_id").to_owned(),
                str_field(rev, "creator_id").to_ascii_lowercase(),
                str_field(rev, "model_id").to_ascii_lowercase(),
            ));
        }
    }

    // Detect which subscriptions have companion `sub_credit_<id>` overflow available.
    let mut active_provider_ids: BTreeSet<String> = BTreeSet::new();
    for access in accesses_by_id.values() {
        if access.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let aid = str_field(access, "provider_access_id");
        let pid = str_field(access, "provider_id");
        if !pid.is_empty()
            && credentials_by_access.contains_key(aid)
            && connections_by_access.contains_key(aid)
        {
            active_provider_ids.insert(pid.to_owned());
        }
    }

    let mut deployments_by_offering: HashMap<&str, Vec<&Map<String, Value>>> = HashMap::new();
    for dep in doc
        .get("deployments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
    {
        if dep.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let oid = str_field(dep, "offering_id");
        if !oid.is_empty() {
            deployments_by_offering.entry(oid).or_default().push(dep);
        }
    }
    for deps in deployments_by_offering.values_mut() {
        deps.sort_by_key(|d| d.get("priority").and_then(Value::as_i64).unwrap_or(100));
    }

    let plan_ids = crate::subscriptions::known_plan_subscription_ids();

    // Helper: pick best credential + optional OAuth account for a provider_access.
    let resolve_access_auth = |access_id: &str,
                               provider_id: &str|
     -> Option<(
        &Map<String, Value>,
        SubscriptionSource,
        Option<String>,
        Option<String>,
        u8,
    )> {
        let creds = credentials_by_access.get(access_id)?;
        let provider_name = providers_by_id
            .get(provider_id)
            .map(|p| str_field(p, "name"))
            .filter(|s| !s.is_empty())
            .unwrap_or(provider_id)
            .to_owned();
        let (role, classified_sub) = classify_provider(provider_id, &plan_ids);
        let channel_tier: u8 = match role {
            ProviderRole::SubscriptionPrimary => 0,
            ProviderRole::SubscriptionApiCredit => 1,
            ProviderRole::Standalone => 2,
        };
        let canonical_sub = classified_sub
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| canonical_subscription_id(provider_id));
        let subscription_id = if role != ProviderRole::Standalone && !canonical_sub.is_empty() {
            Some(canonical_sub.clone())
        } else {
            None
        };
        let companion_id = if !canonical_sub.is_empty() {
            format!("{COMPANION_CREDIT_PREFIX}{canonical_sub}")
        } else {
            String::new()
        };

        let mut best: Option<(
            (u8, u8, u8),
            &Map<String, Value>,
            SubscriptionSource,
            Option<String>,
            Option<String>,
        )> = None;

        for cred in creds {
            let cred_id = str_field(cred, "credential_id").to_owned();
            let cred_kind = str_field(cred, "kind");
            let source_kind = source_kind_for(provider_id, cred_kind, role);
            let cred_cooldown = ctx
                .health
                .map(|h| {
                    h.target_unavailable(
                        &HealthTarget::new("credential", cred_id.as_str(), ""),
                        ctx.now,
                    )
                })
                .unwrap_or(false);

            let rows = accounts_by_cred.get(&cred_id);
            let overflow_by_accounts = rows.is_some_and(|r| r.len() > 1);
            let overflow_by_credit = role == ProviderRole::SubscriptionPrimary
                && !companion_id.is_empty()
                && active_provider_ids.contains(&companion_id);
            let overflow_available = overflow_by_accounts || overflow_by_credit;

            if let Some(account_rows) = rows.filter(|r| !r.is_empty()) {
                for acc in account_rows {
                    let expired =
                        acc.expires_at > 0.0 && ctx.now > 0.0 && acc.expires_at <= ctx.now;
                    let acc_cool = ctx
                        .health
                        .map(|h| {
                            h.target_unavailable(
                                &HealthTarget::new(
                                    "subscription_account",
                                    acc.account_id.as_str(),
                                    provider_id,
                                ),
                                ctx.now,
                            )
                        })
                        .unwrap_or(false);
                    let snap = ctx.account_quotas.and_then(|q| q.get(&acc.account_id));
                    let (exhausted, qrank) = account_quota_rank(snap, ctx.now);
                    let remaining_pct = snap
                        .and_then(|s| {
                            s.windows
                                .iter()
                                .map(|w| 100.0 - w.used_percent)
                                .reduce(f64::min)
                        })
                        .map(|v| v.clamp(0.0, 100.0));
                    let quota_status = if expired || exhausted {
                        MediaQuotaStatus::Exhausted
                    } else if acc_cool || cred_cooldown {
                        MediaQuotaStatus::Cooldown
                    } else if qrank == 1 {
                        MediaQuotaStatus::NearlySpent
                    } else if snap.is_some() {
                        MediaQuotaStatus::Ok
                    } else {
                        MediaQuotaStatus::Unknown
                    };
                    let sort_key = (
                        u8::from(expired || exhausted),
                        u8::from(acc_cool || cred_cooldown),
                        qrank + u8::from(!acc.is_default),
                    );
                    let (alias, acc_secret) = account_meta_by_id
                        .get(&acc.account_id)
                        .cloned()
                        .unwrap_or_default();
                    let sub_src = SubscriptionSource {
                        source_kind,
                        provider_id: provider_id.to_owned(),
                        provider_name: provider_name.clone(),
                        subscription_id: subscription_id.clone(),
                        credential_id: Some(cred_id.clone()),
                        account_id: Some(acc.account_id.clone()),
                        account_alias: (!alias.is_empty()).then_some(alias),
                        channel_tier,
                        quota_status,
                        quota_remaining_percent: remaining_pct,
                        overflow_available,
                        unlocked_modalities: Vec::new(),
                    };
                    let secret_opt = (!acc_secret.is_empty()).then_some(acc_secret);
                    if best.as_ref().is_none_or(|b| sort_key < b.0) {
                        best = Some((
                            sort_key,
                            cred,
                            sub_src,
                            Some(acc.account_id.clone()),
                            secret_opt,
                        ));
                    }
                }
            } else {
                let quota_status = if cred_cooldown {
                    MediaQuotaStatus::Cooldown
                } else {
                    MediaQuotaStatus::Ok
                };
                let sort_key = (0u8, u8::from(cred_cooldown), 0u8);
                let sub_src = SubscriptionSource {
                    source_kind,
                    provider_id: provider_id.to_owned(),
                    provider_name: provider_name.clone(),
                    subscription_id: subscription_id.clone(),
                    credential_id: Some(cred_id),
                    account_id: None,
                    account_alias: None,
                    channel_tier,
                    quota_status,
                    quota_remaining_percent: None,
                    overflow_available,
                    unlocked_modalities: Vec::new(),
                };
                if best.as_ref().is_none_or(|b| sort_key < b.0) {
                    best = Some((sort_key, cred, sub_src, None, None));
                }
            }
        }

        best.map(|(_, cred, sub, acc_id, acc_sec)| (cred, sub, acc_id, acc_sec, channel_tier))
    };

    let mut routes: Vec<CompiledMediaRoute> = Vec::new();
    let mut seen_keys: BTreeSet<(String, String, MediaModality)> = BTreeSet::new();

    // Pass 1: Explicit confirmed offerings in model_routing_v2.
    for offering in doc
        .get("offerings")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
    {
        if offering.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let access_id = str_field(offering, "provider_access_id");
        let Some(access) = accesses_by_id.get(access_id) else {
            continue;
        };
        if access.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let provider_id = str_field(access, "provider_id");
        if provider_id.is_empty() {
            continue;
        }
        let Some((cred, sub_source, account_id, account_secret_ref, channel_tier)) =
            resolve_access_auth(access_id, provider_id)
        else {
            continue;
        };

        let (creator_id, model_id) =
            if let Some(mref) = offering.get("model").and_then(Value::as_object) {
                (
                    str_field(mref, "creator_id").to_owned(),
                    str_field(mref, "model_id").to_owned(),
                )
            } else {
                // Skip pending_identity offerings without confirmed model identity.
                continue;
            };
        if model_id.is_empty() {
            continue;
        }
        let cred_id = str_field(cred, "credential_id").to_owned();
        if revoked_models.contains(&(
            cred_id.clone(),
            creator_id.to_ascii_lowercase(),
            model_id.to_ascii_lowercase(),
        )) {
            continue;
        }

        let model_doc = models_by_pair
            .get(&(
                creator_id.to_ascii_lowercase(),
                model_id.to_ascii_lowercase(),
            ))
            .copied();
        let fact = facts_by_pair
            .get(&(
                creator_id.to_ascii_lowercase(),
                model_id.to_ascii_lowercase(),
            ))
            .copied()
            .or_else(|| facts_by_model.get(&model_id.to_ascii_lowercase()).copied());

        let modalities = modalities_for_offering(offering, model_doc, &model_id, fact);
        if modalities.is_empty() {
            continue;
        }

        let offering_id = str_field(offering, "offering_id");
        let Some(deps) = deployments_by_offering.get(offering_id) else {
            continue;
        };
        let Some((dep, conn)) = deps.iter().find_map(|d| {
            let cid = str_field(d, "connection_id");
            connections_by_id.get(cid).map(|c| (*d, *c))
        }) else {
            continue;
        };
        let base_url = str_field(conn, "base_url").trim_end_matches('/').to_owned();
        if base_url.is_empty() {
            continue;
        }
        let wire_model_id = {
            let wm = str_field(dep, "wire_model_id");
            if wm.is_empty() {
                model_id.clone()
            } else {
                wm.to_owned()
            }
        };
        let protocol = str_field(conn, "protocol").to_ascii_lowercase();
        let display_name = model_doc
            .map(|m| str_field(m, "display_name"))
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let up = str_field(offering, "upstream_display_name");
                (!up.is_empty()).then_some(up)
            })
            .unwrap_or(&model_id)
            .to_owned();

        let media_profile = model_doc
            .and_then(|m| {
                m.get("media_profile")
                    .or_else(|| m.get("official_media_profile"))
            })
            .and_then(Value::as_object)
            .cloned()
            .or_else(|| fact.and_then(|f| f.media_profile.clone()));
        let media_pricing = model_doc
            .and_then(|m| {
                m.get("media_pricing")
                    .or_else(|| m.get("official_media_pricing"))
            })
            .and_then(Value::as_object)
            .cloned()
            .or_else(|| fact.and_then(|f| f.media_pricing.clone()));

        let mut extra_headers = Vec::new();
        for holder in [conn, dep] {
            if let Some(hdrs) = holder
                .get("extra_headers")
                .or_else(|| holder.get("headers"))
                .and_then(Value::as_object)
            {
                for (k, v) in hdrs {
                    if let Some(vs) = v.as_str() {
                        extra_headers.push((k.clone(), vs.to_owned()));
                    }
                }
            }
        }

        let adapter = detect_provider_adapter(&base_url, &wire_model_id, provider_id, &creator_id);
        let priority = offering
            .get("priority")
            .and_then(Value::as_i64)
            .unwrap_or(100);
        let provider_name = sub_source.provider_name.clone();
        let included_in_sub = channel_tier == 0;

        for modality in modalities {
            let dedup_key = (
                provider_id.to_ascii_lowercase(),
                model_id.to_ascii_lowercase(),
                modality,
            );
            if !seen_keys.insert(dedup_key) {
                continue;
            }
            let exec_proto = execution_protocol_for(modality, adapter, media_profile.as_ref());
            let supports_edit = modality == MediaModality::Image
                && bool_flag(media_profile.as_ref(), "supports_edit").unwrap_or_else(|| {
                    media_profile
                        .as_ref()
                        .and_then(|p| p.get("input_modalities"))
                        .and_then(Value::as_array)
                        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("image")))
                        || matches!(
                            adapter,
                            MediaProviderAdapter::Openai
                                | MediaProviderAdapter::GoogleGemini
                                | MediaProviderAdapter::VolcengineArk
                                | MediaProviderAdapter::Minimax
                        )
                });
            let supports_first_last_frame = modality == MediaModality::Video
                && bool_flag(media_profile.as_ref(), "supports_first_last_frame").unwrap_or_else(
                    || {
                        media_profile
                            .as_ref()
                            .and_then(|p| p.get("input_modalities"))
                            .and_then(Value::as_array)
                            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("image")))
                            || matches!(
                                adapter,
                                MediaProviderAdapter::VolcengineArk
                                    | MediaProviderAdapter::GoogleGemini
                                    | MediaProviderAdapter::Minimax
                                    | MediaProviderAdapter::Dashscope
                                    | MediaProviderAdapter::Kling
                                    | MediaProviderAdapter::Pixverse
                                    | MediaProviderAdapter::Runway
                            )
                    },
                );
            let supports_lyrics = modality == MediaModality::Music
                && bool_flag(media_profile.as_ref(), "supports_lyrics").unwrap_or(true);
            let supports_instrumental = modality == MediaModality::Music
                && bool_flag(media_profile.as_ref(), "supports_instrumental").unwrap_or(true);
            let supports_native_audio =
                bool_flag(media_profile.as_ref(), "native_audio").unwrap_or(false);

            let parameters = synthesize_parameters(modality, adapter, media_profile.as_ref());
            let pricing_estimate = build_pricing_estimate(media_pricing.as_ref(), included_in_sub);
            let input_modalities = input_modalities_for(
                modality,
                media_profile.as_ref(),
                supports_edit,
                supports_first_last_frame,
            );
            let output_modalities = output_modalities_for(modality);

            let capability = MediaModelCapability {
                creator_id: creator_id.clone(),
                model_id: model_id.clone(),
                wire_model_id: wire_model_id.clone(),
                display_name: display_name.clone(),
                provider_id: provider_id.to_owned(),
                provider_name: provider_name.clone(),
                offering_id: offering_id.to_owned(),
                deployment_id: str_field(dep, "deployment_id").to_owned(),
                modality,
                capability: modality.routing_capability().to_owned(),
                input_modalities,
                output_modalities,
                execution_protocol: exec_proto,
                provider_adapter: adapter,
                supports_edit,
                supports_first_last_frame,
                supports_lyrics,
                supports_instrumental,
                supports_native_audio,
                parameters,
                media_profile: media_profile.clone(),
                media_pricing: media_pricing.clone(),
                subscription_source: sub_source.clone(),
                pricing_estimate,
                priority,
            };
            routes.push(CompiledMediaRoute {
                capability,
                base_url: base_url.clone(),
                protocol: protocol.clone(),
                connection_id: str_field(conn, "connection_id").to_owned(),
                provider_access_id: access_id.to_owned(),
                credential_id: cred_id.clone(),
                credential_kind: str_field(cred, "kind").to_owned(),
                secret_reference: str_field(cred, "secret_reference").to_owned(),
                account_secret_reference: account_secret_ref.clone(),
                account_id: account_id.clone(),
                extra_headers: extra_headers.clone(),
            });
        }
    }

    // Pass 2: Subscription / credential automatic multimodal unlocking.
    // Whenever an owner binds an enabled provider/subscription access with an
    // active connection and credential, automatically expose the provider's
    // verified official multimodal endpoints (skipping any revoked models or
    // explicit offerings already added in Pass 1).
    for (access_id, access) in &accesses_by_id {
        if access.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let provider_id = str_field(access, "provider_id");
        if provider_id.is_empty() || is_local_cli_provider(provider_id) {
            continue;
        }
        let Some(conns) = connections_by_access.get(access_id) else {
            continue;
        };
        let Some(conn) = conns.first().copied() else {
            continue;
        };
        let base_url = str_field(conn, "base_url").trim_end_matches('/').to_owned();
        if base_url.is_empty() {
            continue;
        }
        let unlocks = auto_unlocks_for_provider(provider_id, &base_url);
        if unlocks.is_empty() {
            continue;
        }
        let Some((cred, sub_source, account_id, account_secret_ref, channel_tier)) =
            resolve_access_auth(access_id, provider_id)
        else {
            continue;
        };
        let cred_id = str_field(cred, "credential_id").to_owned();
        let protocol = str_field(conn, "protocol").to_ascii_lowercase();
        let mut extra_headers = Vec::new();
        if let Some(hdrs) = conn
            .get("extra_headers")
            .or_else(|| conn.get("headers"))
            .and_then(Value::as_object)
        {
            for (k, v) in hdrs {
                if let Some(vs) = v.as_str() {
                    extra_headers.push((k.clone(), vs.to_owned()));
                }
            }
        }
        let included_in_sub = channel_tier == 0;

        for (idx, unlock) in unlocks.iter().enumerate() {
            if revoked_models.contains(&(
                cred_id.clone(),
                unlock.creator_id.to_ascii_lowercase(),
                unlock.model_id.to_ascii_lowercase(),
            )) {
                continue;
            }
            let dedup_key = (
                provider_id.to_ascii_lowercase(),
                unlock.model_id.to_ascii_lowercase(),
                unlock.modality,
            );
            if !seen_keys.insert(dedup_key) {
                continue;
            }
            let fact = facts_by_pair
                .get(&(
                    unlock.creator_id.to_ascii_lowercase(),
                    unlock.model_id.to_ascii_lowercase(),
                ))
                .copied()
                .or_else(|| {
                    facts_by_model
                        .get(&unlock.model_id.to_ascii_lowercase())
                        .copied()
                });
            let media_profile = fact.and_then(|f| f.media_profile.clone());
            let media_pricing = fact.and_then(|f| f.media_pricing.clone());
            let adapter = detect_provider_adapter(
                &base_url,
                unlock.wire_model_id,
                provider_id,
                unlock.creator_id,
            );
            let exec_proto =
                execution_protocol_for(unlock.modality, adapter, media_profile.as_ref());
            let supports_edit = unlock.modality == MediaModality::Image;
            let supports_first_last_frame = unlock.modality == MediaModality::Video;
            let supports_lyrics = unlock.modality == MediaModality::Music;
            let supports_instrumental = unlock.modality == MediaModality::Music;
            let supports_native_audio = bool_flag(media_profile.as_ref(), "native_audio")
                .unwrap_or(unlock.modality == MediaModality::Video);
            let parameters =
                synthesize_parameters(unlock.modality, adapter, media_profile.as_ref());
            let pricing_estimate = build_pricing_estimate(media_pricing.as_ref(), included_in_sub);

            let capability = MediaModelCapability {
                creator_id: unlock.creator_id.to_owned(),
                model_id: unlock.model_id.to_owned(),
                wire_model_id: unlock.wire_model_id.to_owned(),
                display_name: unlock.display_name.to_owned(),
                provider_id: provider_id.to_owned(),
                provider_name: sub_source.provider_name.clone(),
                offering_id: format!("auto:{provider_id}:{}", unlock.model_id),
                deployment_id: format!("auto-dep:{provider_id}:{}", unlock.wire_model_id),
                modality: unlock.modality,
                capability: unlock.modality.routing_capability().to_owned(),
                input_modalities: input_modalities_for(
                    unlock.modality,
                    media_profile.as_ref(),
                    supports_edit,
                    supports_first_last_frame,
                ),
                output_modalities: output_modalities_for(unlock.modality),
                execution_protocol: exec_proto,
                provider_adapter: adapter,
                supports_edit,
                supports_first_last_frame,
                supports_lyrics,
                supports_instrumental,
                supports_native_audio,
                parameters,
                media_profile,
                media_pricing,
                subscription_source: sub_source.clone(),
                pricing_estimate,
                priority: 120 + (idx as i64),
            };
            routes.push(CompiledMediaRoute {
                capability,
                base_url: base_url.clone(),
                protocol: protocol.clone(),
                connection_id: str_field(conn, "connection_id").to_owned(),
                provider_access_id: (*access_id).to_owned(),
                credential_id: cred_id.clone(),
                credential_kind: str_field(cred, "kind").to_owned(),
                secret_reference: str_field(cred, "secret_reference").to_owned(),
                account_secret_reference: account_secret_ref.clone(),
                account_id: account_id.clone(),
                extra_headers: extra_headers.clone(),
            });
        }
    }

    // Rank deterministically: healthy non-exhausted first, then subscription
    // primary (tier 0) before API credit overflow (tier 1) before standalone
    // (tier 2), then priority, then display name.
    fn route_rank(r: &CompiledMediaRoute) -> (u8, u8, i64, &str, &str) {
        let q = match r.capability.subscription_source.quota_status {
            MediaQuotaStatus::Ok | MediaQuotaStatus::Unknown => 0u8,
            MediaQuotaStatus::NearlySpent => 1,
            MediaQuotaStatus::Cooldown => 2,
            MediaQuotaStatus::Exhausted => 3,
        };
        (
            q,
            r.capability.subscription_source.channel_tier,
            r.capability.priority,
            r.capability.provider_id.as_str(),
            r.capability.model_id.as_str(),
        )
    }
    routes.sort_by(|a, b| route_rank(a).cmp(&route_rank(b)));

    // Aggregate per-subscription unlocked modality summaries.
    let mut subs_map: BTreeMap<String, SubscriptionSource> = BTreeMap::new();
    for route in &routes {
        let src = &route.capability.subscription_source;
        let entry = subs_map
            .entry(src.provider_id.clone())
            .or_insert_with(|| src.clone());
        if !entry
            .unlocked_modalities
            .contains(&route.capability.modality)
        {
            entry.unlocked_modalities.push(route.capability.modality);
        }
    }
    let subscriptions: Vec<SubscriptionSource> = subs_map.into_values().collect();

    let modalities: Vec<ModalitySummary> = MediaModality::ALL
        .into_iter()
        .map(|modality| {
            let matching: Vec<&CompiledMediaRoute> = routes
                .iter()
                .filter(|r| r.capability.modality == modality)
                .collect();
            let first = matching.first();
            ModalitySummary {
                modality,
                capability: modality.routing_capability().to_owned(),
                unlocked: !matching.is_empty(),
                model_count: matching.len(),
                default_model_id: first.map(|r| r.capability.model_id.clone()),
                default_provider_id: first.map(|r| r.capability.provider_id.clone()),
            }
        })
        .collect();

    let models: Vec<MediaModelCapability> = routes.iter().map(|r| r.capability.clone()).collect();
    let catalog = MediaCapabilitiesCatalog {
        contract_version: CONTRACT_VERSION.to_owned(),
        modalities,
        models,
        subscriptions,
    };
    (catalog, routes)
}

/// Select ordered candidate routes for one generation request (supporting
/// explicit model/provider preference plus automatic quota/companion-credit
/// overflow fallback).
pub fn select_media_routes(
    doc: &Map<String, Value>,
    modality: MediaModality,
    requested_model: Option<&str>,
    preferred_provider: Option<&str>,
    ctx: &MediaDiscoveryContext<'_>,
) -> Vec<CompiledMediaRoute> {
    let (_, all_routes) = compile_media_routes(doc, ctx);
    let req_model = requested_model
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "__all__");
    let pref_prov = preferred_provider.map(str::trim).filter(|s| !s.is_empty());
    let req_bare = req_model.map(|m| m.rsplit('/').next().unwrap_or(m));
    let pref_canonical = pref_prov.map(canonical_subscription_id);

    let mut matched: Vec<CompiledMediaRoute> = all_routes
        .into_iter()
        .filter(|r| r.capability.modality == modality)
        .filter(|r| {
            let Some(want) = req_model else {
                return true;
            };
            let bare = req_bare.unwrap_or(want);
            r.capability.model_id.eq_ignore_ascii_case(want)
                || r.capability.wire_model_id.eq_ignore_ascii_case(want)
                || r.capability.offering_id.eq_ignore_ascii_case(want)
                || r.capability.model_id.eq_ignore_ascii_case(bare)
                || r.capability.wire_model_id.eq_ignore_ascii_case(bare)
        })
        .collect();

    if let Some(pref) = pref_prov {
        let companion = pref_canonical
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|sub| format!("{COMPANION_CREDIT_PREFIX}{sub}"));
        let exact_or_companion: Vec<CompiledMediaRoute> = matched
            .iter()
            .filter(|r| {
                r.capability.provider_id.eq_ignore_ascii_case(pref)
                    || r.capability.creator_id.eq_ignore_ascii_case(pref)
                    || companion
                        .as_deref()
                        .is_some_and(|c| r.capability.provider_id.eq_ignore_ascii_case(c))
            })
            .cloned()
            .collect();
        if !exact_or_companion.is_empty() {
            matched = exact_or_companion;
        }
        matched.sort_by_key(|r| {
            let prov_rank = if r.capability.provider_id.eq_ignore_ascii_case(pref) {
                0u8
            } else if companion
                .as_deref()
                .is_some_and(|c| r.capability.provider_id.eq_ignore_ascii_case(c))
            {
                1u8
            } else {
                2u8
            };
            let q = match r.capability.subscription_source.quota_status {
                MediaQuotaStatus::Ok | MediaQuotaStatus::Unknown => 0u8,
                MediaQuotaStatus::NearlySpent => 1,
                MediaQuotaStatus::Cooldown => 2,
                MediaQuotaStatus::Exhausted => 3,
            };
            (
                q,
                prov_rank,
                r.capability.subscription_source.channel_tier,
                r.capability.priority,
            )
        });
    }
    matched
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candidate::QuotaWindow;

    fn sample_doc_with_minimax_and_gemini() -> Map<String, Value> {
        let val = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [],
            "models": [],
            "providers": [
                {"provider_id": "minimax_mplan", "name": "MiniMax M Plan", "scope": "public"},
                {"provider_id": "sub_credit_minimax_mplan", "name": "MiniMax API", "scope": "public"},
                {"provider_id": "sub_credit_antigravity", "name": "Google Gemini API", "scope": "public"}
            ],
            "provider_accesses": [
                {"provider_access_id": "acc-mm", "provider_id": "minimax_mplan", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "acc-mm-credit", "provider_id": "sub_credit_minimax_mplan", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "acc-gem", "provider_id": "sub_credit_antigravity", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c-mm", "provider_access_id": "acc-mm", "base_url": "https://api.minimax.cn/v1", "protocol": "openai", "enabled": true, "priority": 10, "extra_headers": {}},
                {"connection_id": "c-mm-c", "provider_access_id": "acc-mm-credit", "base_url": "https://api.minimax.cn/v1", "protocol": "openai", "enabled": true, "priority": 20, "extra_headers": {}},
                {"connection_id": "c-gem", "provider_access_id": "acc-gem", "base_url": "https://generativelanguage.googleapis.com/v1beta", "protocol": "openai", "enabled": true, "priority": 10, "extra_headers": {}}
            ],
            "credentials": [
                {"credential_id": "cred-mm", "provider_access_id": "acc-mm", "kind": "subscription", "secret_reference": "sec_mm", "key_hint": "mm***", "enabled": true, "authorization": {"connection_ids": ["c-mm"], "models": []}, "quota_policy": {}},
                {"credential_id": "cred-mm-c", "provider_access_id": "acc-mm-credit", "kind": "api_key", "secret_reference": "sec_mmc", "key_hint": "mmc***", "enabled": true, "authorization": {"connection_ids": ["c-mm-c"], "models": []}, "quota_policy": {}},
                {"credential_id": "cred-gem", "provider_access_id": "acc-gem", "kind": "api_key", "secret_reference": "sec_gem", "key_hint": "AIza***", "enabled": true, "authorization": {"connection_ids": ["c-gem"], "models": []}, "quota_policy": {}}
            ],
            "offerings": [],
            "deployments": [],
            "subscription_accounts": [
                {
                    "provider": "minimax_mplan",
                    "account_id": "oa_11111111111111111111111111111111",
                    "subject_fingerprint": "0000000000000000000000000000000000000000000000000000000000000001",
                    "secret_reference": "",
                    "alias": "Main Plan",
                    "is_default": true,
                    "expires_at": 0.0,
                    "method": "api_key",
                    "credential_id": "cred-mm"
                }
            ]
        });
        val.as_object().cloned().unwrap()
    }

    #[test]
    fn single_subscription_unlocks_all_four_modalities_with_schemas() {
        let doc = sample_doc_with_minimax_and_gemini();
        let ctx = MediaDiscoveryContext::default();
        let (catalog, routes) = compile_media_routes(&doc, &ctx);

        assert_eq!(catalog.contract_version, CONTRACT_VERSION);
        assert_eq!(catalog.modalities.len(), 4);
        for summary in &catalog.modalities {
            assert!(
                summary.unlocked && summary.model_count > 0,
                "modality {:?} should be unlocked",
                summary.modality
            );
        }
        // MiniMax M Plan is tier 0 (included_in_subscription) and detects companion credit overflow.
        let mm_video = routes
            .iter()
            .find(|r| {
                r.capability.provider_id == "minimax_mplan"
                    && r.capability.modality == MediaModality::Video
            })
            .expect("minimax video route");
        assert!(
            mm_video
                .capability
                .pricing_estimate
                .included_in_subscription
        );
        assert!(mm_video.capability.subscription_source.overflow_available);
        assert!(mm_video.capability.supports_first_last_frame);
        assert!(mm_video
            .capability
            .parameters
            .iter()
            .any(|p| p.key == "first_frame"));
        assert!(mm_video
            .capability
            .parameters
            .iter()
            .any(|p| p.key == "duration_s"));

        // Google Gemini unlocks Image, Video (Veo), Music (Lyria), and Speech (TTS).
        let gem_sub = catalog
            .subscriptions
            .iter()
            .find(|s| s.provider_id == "sub_credit_antigravity")
            .expect("gemini subscription summary");
        assert_eq!(gem_sub.unlocked_modalities.len(), 4);
    }

    #[test]
    fn exhausted_subscription_overflows_to_companion_api_credit() {
        let doc = sample_doc_with_minimax_and_gemini();
        let mut quotas = HashMap::new();
        quotas.insert(
            "oa_11111111111111111111111111111111".to_owned(),
            QuotaSnapshot {
                captured_at: 990.0,
                windows: vec![QuotaWindow {
                    used_percent: 100.0,
                    resets_at: Some(9_999_999_999.0),
                    window_minutes: Some(300.0),
                }],
            },
        );
        let ctx = MediaDiscoveryContext {
            now: 1000.0,
            health: None,
            account_quotas: Some(&quotas),
            extra_media_facts: None,
        };
        let candidates = select_media_routes(
            &doc,
            MediaModality::Video,
            Some("MiniMax-H3"),
            Some("minimax_mplan"),
            &ctx,
        );
        assert!(candidates.len() >= 2);
        // Exhausted primary falls behind healthy companion API credit!
        assert_eq!(
            candidates[0].capability.provider_id,
            "sub_credit_minimax_mplan"
        );
        assert_eq!(candidates[1].capability.provider_id, "minimax_mplan");
        assert_eq!(
            candidates[1].capability.subscription_source.quota_status,
            MediaQuotaStatus::Exhausted
        );
    }

    #[test]
    fn revoked_model_is_never_auto_unlocked() {
        let mut doc = sample_doc_with_minimax_and_gemini();
        doc.insert(
            "revocation_history".into(),
            json!([{
                "credential_id": "cred-mm",
                "creator_id": "minimax",
                "model_id": "music-2.5",
                "model_revoked": true,
                "excluded_wire_model_ids": []
            }]),
        );
        let ctx = MediaDiscoveryContext::default();
        let (_, routes) = compile_media_routes(&doc, &ctx);
        assert!(!routes
            .iter()
            .any(|r| r.capability.provider_id == "minimax_mplan"
                && r.capability.model_id == "music-2.5"));
    }
}
