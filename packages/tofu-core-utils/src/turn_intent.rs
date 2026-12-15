//! Authoritative server-side catalog and prompt synthesizer for strongly-typed
//! `turnIntent` submissions (`TurnIntentPayload` in `conversation_sync_v3.yaml`).
//!
//! Frontends submit structured `{ intent, params, displayLabel }` over
//! Conversation Sync v3 `createTurn` instead of hijacking DOM `#userInput` with
//! hardcoded natural-language instructions or internal tool names. This module
//! validates the closed intent catalog, builds safe user-facing display labels,
//! and synthesizes the authoritative model-facing prompt inside the Rust core.

#![forbid(unsafe_code)]

use serde_json::{json, Map, Value};

const MAX_INTENT_CHARS: usize = 128;
const MAX_DISPLAY_LABEL_CHARS: usize = 500;
const MAX_PARAM_STR_CHARS: usize = 4096;

/// Closed list of supported structured Turn intents.
pub const ALLOWED_TURN_INTENTS: &[&str] = &[
    "browser.site_pack.capture",
    "cinema.action",
    "cinema.mux_av",
    "cinema.quote.approve",
    "cinema.quote.cheaper",
    "cinema.retime_clip",
    "cinema.starter",
    "cinema.taste.submit",
    "deliverables.start",
    "devices.colab.use",
    "devices.gdrive.use",
    "devices.resource.use",
    "paper.chat.ask",
    "paper.source.action",
    "slides.from_media",
    "slides.from_plan",
    "slides.from_report",
    "slides.rewrite_page",
    "slides.to_video",
    "video.from_media",
];

fn clean_str(map: &Map<String, Value>, key: &str) -> String {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(MAX_PARAM_STR_CHARS).collect())
        .unwrap_or_default()
}

fn clean_str_list(map: &Map<String, Value>, key: &str) -> Vec<String> {
    map.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(256).collect())
                .collect()
        })
        .unwrap_or_default()
}

fn clean_f64(map: &Map<String, Value>, key: &str) -> Option<f64> {
    map.get(key).and_then(|v| {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
            .filter(|n| n.is_finite())
    })
}

fn clean_i64(map: &Map<String, Value>, key: &str) -> Option<i64> {
    map.get(key).and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    })
}

pub fn is_allowed_intent(intent: &str) -> bool {
    ALLOWED_TURN_INTENTS.binary_search(&intent).is_ok()
}

fn valid_intent_syntax(intent: &str) -> bool {
    let mut chars = intent.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() || intent.len() > MAX_INTENT_CHARS {
        return false;
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

/// Validate and normalize a client-submitted `TurnIntentPayload`.
pub fn normalize_turn_intent(value: &Value) -> Result<Value, String> {
    let Some(obj) = value.as_object() else {
        return Err("turnIntent must be a JSON object".to_owned());
    };
    for key in obj.keys() {
        if !matches!(key.as_str(), "intent" | "params" | "displayLabel") {
            return Err(format!("Unsupported turnIntent field `{key}`"));
        }
    }
    let intent = obj
        .get("intent")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !valid_intent_syntax(intent) || !is_allowed_intent(intent) {
        return Err(format!("Unknown or invalid turnIntent `{intent}`"));
    }
    let params = match obj.get("params") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return Err("turnIntent.params must be an object".to_owned()),
    };
    let explicit_label = match obj.get("displayLabel") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(
                    trimmed
                        .chars()
                        .take(MAX_DISPLAY_LABEL_CHARS)
                        .collect::<String>(),
                )
            }
        }
        Some(_) => return Err("turnIntent.displayLabel must be a string".to_owned()),
    };

    let mut normalized = Map::new();
    normalized.insert("intent".to_owned(), Value::String(intent.to_owned()));
    if !params.is_empty() {
        normalized.insert("params".to_owned(), Value::Object(params));
    }
    let label =
        explicit_label.unwrap_or_else(|| default_display_label(&Value::Object(normalized.clone())));
    if !label.is_empty() {
        normalized.insert("displayLabel".to_owned(), Value::String(label));
    }
    Ok(Value::Object(normalized))
}

/// User-facing label displayed on the Turn bubble when the user triggers a
/// typed intent without additional free-text prose.
pub fn turn_intent_display_label(intent_doc: &Value) -> String {
    if let Some(explicit) = intent_doc
        .get("displayLabel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return explicit.chars().take(MAX_DISPLAY_LABEL_CHARS).collect();
    }
    default_display_label(intent_doc)
}

fn default_display_label(intent_doc: &Value) -> String {
    let intent = intent_doc
        .get("intent")
        .and_then(Value::as_str)
        .unwrap_or("");
    let empty = Map::new();
    let params = intent_doc
        .get("params")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    match intent {
        "cinema.starter" => match clean_str(params, "mode").as_str() {
            "forensics" => "拉片拆解参考短片并规划分镜方案".to_owned(),
            "score" => "为现有视频规划分轨卡点配乐并报价".to_owned(),
            _ => "策划并制作 15 秒电影级短片（先出分镜与预算报价）".to_owned(),
        },
        "cinema.quote.approve" => {
            let max_usd = clean_f64(params, "maxUsd").unwrap_or(0.0);
            format!("已批准预算报价（上限 ${max_usd:.2} USD），继续执行生成")
        }
        "cinema.quote.cheaper" => "切换为更经济的认证模型档位并重新报价".to_owned(),
        "cinema.taste.submit" => {
            let liked = clean_str_list(params, "liked");
            let rejected = clean_str_list(params, "rejected");
            let parts: Vec<String> = [
                (!liked.is_empty()).then(|| format!("留用：{}", liked.join("、"))),
                (!rejected.is_empty()).then(|| format!("淘汰：{}", rejected.join("、"))),
            ]
            .into_iter()
            .flatten()
            .collect();
            if parts.is_empty() {
                "已提交候选画面品鉴，按偏好锁定锚点或重绘镜头".to_owned()
            } else {
                format!("已提交画面品鉴（{}）", parts.join("；"))
            }
        }
        "cinema.retime_clip" => "修复视频片段帧率与节奏问题并复检".to_owned(),
        "cinema.mux_av" => "调整背景音乐音量与人声闪避深度并复检音画同步".to_owned(),
        "cinema.action" => {
            let action = clean_str(params, "action");
            if action.is_empty() {
                "执行导演工作流操作".to_owned()
            } else {
                format!("执行制作操作：{action}")
            }
        }
        "slides.from_report" => {
            let path = clean_str(params, "path");
            if path.is_empty() {
                "将报告核心结论提炼为可编辑演示稿".to_owned()
            } else {
                format!("将报告 {path} 提炼为可编辑演示稿")
            }
        }
        "slides.from_plan" => {
            let preset = clean_str(params, "themePreset");
            if preset.is_empty() {
                "按大纲生成可编辑演示稿".to_owned()
            } else {
                format!("使用主题 {preset} 生成可编辑演示稿")
            }
        }
        "slides.from_media" => "将已生成素材融入演示幻灯片".to_owned(),
        "slides.rewrite_page" => {
            let page = clean_i64(params, "page").unwrap_or(1);
            let title = clean_str(params, "pageTitle");
            if title.is_empty() {
                format!("AI 优化演示稿第 {page} 页并验证导出")
            } else {
                format!("AI 优化演示稿第 {page} 页（{title}）并验证导出")
            }
        }
        "slides.to_video" => {
            let deck = clean_str(params, "deckPath");
            if deck.is_empty() {
                "将演示稿导出为带字幕与配乐的讲解视频".to_owned()
            } else {
                format!("将演示稿 {deck} 导出为带字幕与配乐的讲解视频")
            }
        }
        "deliverables.start" => "策划并制作可交付演示稿或视频作品".to_owned(),
        "video.from_media" => "将已生成素材导入解说视频制作流程".to_owned(),
        "browser.site_pack.capture" => {
            let name = clean_str(params, "packName");
            let id = clean_str(params, "packId");
            let target = if !name.is_empty() { name } else { id };
            if target.is_empty() {
                "使用浏览器站点包抓取实时页面证据摘要".to_owned()
            } else {
                format!("使用站点包「{target}」抓取实时页面证据摘要")
            }
        }
        "paper.chat.ask" => {
            let q = clean_str(params, "question");
            if !q.is_empty() {
                q.chars().take(MAX_DISPLAY_LABEL_CHARS).collect()
            } else {
                let title = clean_str(params, "title");
                if title.is_empty() {
                    "就当前论文发起对话".to_owned()
                } else {
                    format!("讨论论文：{title}")
                }
            }
        }
        "paper.source.action" => {
            let file = clean_str(params, "file");
            if file.is_empty() {
                "检查并优化论文源文件".to_owned()
            } else {
                format!("处理论文源文件 {file}")
            }
        }
        "devices.colab.use" => {
            let alloc = clean_str(params, "allocationId");
            if alloc.is_empty() {
                "使用已连接的 Colab 计算环境执行任务".to_owned()
            } else {
                format!("使用 Colab 计算资源（{alloc}）执行任务")
            }
        }
        "devices.gdrive.use" => "使用已连接的 Google Drive 处理云端文件".to_owned(),
        "devices.resource.use" => {
            let name = clean_str(params, "name");
            let path = clean_str(params, "path");
            match (!name.is_empty(), !path.is_empty()) {
                (true, true) => format!("读取并分析「{name}」中的文件 {path}"),
                (true, false) => format!("使用已连接资源「{name}」"),
                _ => "使用已连接存储/计算资源".to_owned(),
            }
        }
        _ => intent.to_owned(),
    }
}

/// Authoritative server-side prompt synthesis for model execution.
///
/// Owns every internal tool name (`motion_video_env_check`, `cinema_cost_quote`,
/// `produce_slides`, `patch_slides`, `slides_to_video`, `cinema_retime_clip`,
/// `cinema_mux_av`, `resource_storage`, etc.) so frontend TS never embeds raw
/// prompt walls or internal tool identifiers.
pub fn turn_intent_model_prompt(intent_doc: &Value, user_text: &str) -> Result<String, String> {
    let normalized = normalize_turn_intent(intent_doc)?;
    let intent = normalized["intent"].as_str().unwrap_or("");
    let empty = Map::new();
    let params = normalized
        .get("params")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let display_label = normalized
        .get("displayLabel")
        .and_then(Value::as_str)
        .unwrap_or("");

    let directive = match intent {
        "cinema.starter" => match clean_str(params, "mode").as_str() {
            "forensics" => "请先检查本机视频制作环境（motion_video_env_check），我想先拉片拆解一条参考短片并制定电影级分镜方案。请告诉我需要提供什么素材或参考视频链接/路径。".to_owned(),
            "score" => "请检查工作区里已有的视频剪辑与音频分轨，规划单乐器分轨卡点配乐方案，先通过 cinema_cost_quote 报价，等待批准后再生成分轨并渲染 motion-audio-v2 卡点母带。".to_owned(),
            _ => "我想从零策划并制作一条 15 秒电影级短片。请先调用 motion_video_env_check 检查环境，给出一版 6 镜头的分镜与视觉锚点设计方案，并通过 cinema_cost_quote 给出分项预算报价，等我在卡片上点击批准后再开始生成素材。".to_owned(),
        },
        "cinema.quote.approve" => {
            let quote_hash = clean_str(params, "quoteHash");
            let max_usd = clean_f64(params, "maxUsd").unwrap_or(0.0);
            format!(
                "我已在界面点击批准本次预算报价（quote_hash: {quote_hash}，批准上限 ${max_usd:.2} USD）。请直接使用该 quote_hash 继续执行生成步骤。"
            )
        }
        "cinema.quote.cheaper" => {
            let quote_hash = clean_str(params, "quoteHash");
            let short_hash: String = quote_hash.chars().take(12).collect();
            format!(
                "请将刚才报价（{short_hash}）切换为更便宜的官方认证模型档位，重新调用 cinema_cost_quote 给出新报价后再等我批准。"
            )
        }
        "cinema.taste.submit" => {
            let liked = clean_str_list(params, "liked");
            let rejected = clean_str_list(params, "rejected");
            let count = clean_i64(params, "count").unwrap_or((liked.len() + rejected.len()) as i64);
            let parts: Vec<String> = [
                (!liked.is_empty()).then(|| format!("留用：{}", liked.join("、"))),
                (!rejected.is_empty()).then(|| format!("淘汰：{}", rejected.join("、"))),
            ]
            .into_iter()
            .flatten()
            .collect();
            let summary = if parts.is_empty() {
                format!("共 {count} 项评分")
            } else {
                parts.join("；")
            };
            format!(
                "我已完成候选画面品鉴并写入 taste_summary.json（{summary}）。请读取 taste_summary.json，按我的审美偏好锁定最终锚点或重绘淘汰镜头。"
            )
        }
        "cinema.retime_clip" => {
            let mode = clean_str(params, "mode");
            let clip_path = clean_str(params, "clipPath");
            let mod4 = clean_i64(params, "jumpFrameMod4");
            let mod4_clause = mod4.map(|n| format!(", jump_frame_mod4={n}")).unwrap_or_default();
            let clip_clause = if clip_path.is_empty() {
                String::new()
            } else {
                format!("（{clip_path}）")
            };
            format!(
                "请立即使用 cinema_retime_clip（mode=\"{mode}\"{mod4_clause}）修复刚才检测到节奏问题的片段{clip_clause}，并复检确认帧率均匀。"
            )
        }
        "cinema.mux_av" => {
            let video_path = clean_str(params, "videoPath");
            let target = if video_path.is_empty() {
                "当前剪辑".to_owned()
            } else {
                video_path
            };
            format!("请使用 cinema_mux_av 微调 {target} 的背景音乐音量与人声闪避深度，并复检音画同步。")
        }
        "cinema.action" => {
            let action = clean_str(params, "action");
            let target = clean_str(params, "targetPath");
            let detail = clean_str(params, "detail");
            match action.as_str() {
                "add_voiceover" => format!(
                    "视频 {target} 当前没有音轨。请先通过 cinema_cost_quote 报一次 TTS 旁白配音 + 背景音乐预算（等待批准），批准后用 generate_speech 生成分段旁白与字幕，再用 cinema_mux_av 合成为带音轨和字幕的成片。"
                ),
                "compare_versions" => format!(
                    "请调用 cinema_compare_versions 将 {detail} 合成为上下分屏的 A/B 对比视频（目标：{target}），并总结两版画质与节奏改进点。"
                ),
                "narrate_cutlist" => {
                    let sub_clause = if detail.is_empty() {
                        String::new()
                    } else {
                        format!(" 与字幕 {detail}")
                    };
                    format!(
                        "请基于刚生成的旁白 {target}{sub_clause}（严格对齐 timeline_cues 帧数），调用 cinema_render_cutlist 或 cinema_mux_av 合成带音频与字幕的成片 MP4，并检查 av_qa 与 inspect_video。"
                    )
                }
                "mix_bgm" => format!(
                    "请为旁白 {target} 搭配轻柔背景音乐，并在 cinema_score_render / cinema_mux_av 中启用人声侧链闪避（duck_bgm_db=-10）使人声清晰突出。"
                ),
                "check_clip" => format!(
                    "请对视频片段 {target} 运行 cinema_check_clip 检查是否存在掉帧卡顿或锚点漂移。"
                ),
                "restyle_slides" => format!(
                    "请调用 restyle_slides 给演示稿 {target} 换一套更高级克制的主题风格（如 executive_navy 或 warm_studio）并重新导出 PPTX。"
                ),
                "trim_slides" => format!(
                    "请使用 patch_slides 精简演示稿 {target} 每页的文字密度，突出核心观点与数据指标后重新导出 PPTX。"
                ),
                "translate_slides" => format!(
                    "请将演示稿 {target} 完整翻译为地道英文商务版，保持排版不溢出并另存一份英文 PPTX。"
                ),
                "fix_slides_qa" => format!(
                    "请根据刚才 slides_qa 报告的排版问题使用 patch_slides 自动修复 {} 并重新导出 PPTX，复检通过后提供下载。",
                    if target.is_empty() { "对应演示稿" } else { &target }
                ),
                "trim_slides_plan" => {
                    "请将这份 PPT 规划精简到更紧凑的页数，每页只保留一个核心结论后再调用 produce_slides 生成 PPTX。".to_owned()
                }
                "report_to_promo_video" => format!(
                    "请基于 {} 的核心亮点策划一条带旁白配音、字幕与卡点配乐的 15 秒宣传短片，先给出分镜脚本与 cinema_cost_quote 预算报价，等批准后再生成。",
                    if target.is_empty() { "刚才的报告" } else { &target }
                ),
                _ => {
                    let payload = json!({
                        "action": action,
                        "targetPath": target,
                        "detail": detail,
                    });
                    format!("请根据以下结构化导演操作指令执行并验证输出：{payload}")
                }
            }
        }
        "slides.from_report" => {
            let path = clean_str(params, "path");
            let max_pages = clean_i64(params, "maxPages").filter(|&n| n > 0).unwrap_or(8);
            format!(
                "请将报告 {path} 的核心结论提炼成一份 {max_pages} 页以内的可编辑 PPTX 演示稿（先调用 slides_plan 规划结构，再调用 produce_slides 导出并附带 pptx_qa 质检）。"
            )
        }
        "slides.from_plan" => {
            let preset = clean_str(params, "themePreset");
            let preset_clause = if preset.is_empty() {
                String::new()
            } else {
                format!("使用主题预设 theme_preset=\"{preset}\" ")
            };
            format!(
                "请严格按照刚才的 slides_plan 规划，{preset_clause}调用 produce_slides 生成可编辑 PPTX 演示稿，为每页撰写简洁演讲备注，并附带 pptx_qa 质检结果。"
            )
        }
        "slides.from_media" => {
            let asset_url = clean_str(params, "assetUrl");
            let asset_id = clean_str(params, "assetId");
            let prompt = clean_str(params, "prompt");
            let ref_str = if !asset_url.is_empty() {
                asset_url
            } else {
                asset_id
            };
            let desc = if prompt.is_empty() { "配图".to_owned() } else { prompt };
            format!(
                "请使用这张已生成的视觉素材（{ref_str}，原描述：{desc}）制作或更新演示幻灯片（produce_slides），将其融入核心页面并保持版式简洁清晰。"
            )
        }
        "slides.rewrite_page" => {
            let deck_path = clean_str(params, "deckPath");
            let page = clean_i64(params, "page").unwrap_or(1);
            let page_title = clean_str(params, "pageTitle");
            let instruction = clean_str(params, "instruction");
            let title_clause = if page_title.is_empty() {
                String::new()
            } else {
                format!("（{page_title}）")
            };
            let extra = if instruction.is_empty() {
                String::new()
            } else {
                format!("额外要求：{instruction}。")
            };
            format!(
                "请使用 patch_slides 优化可编辑演示稿 {deck_path} 的第 {page} 页{title_clause}：提升视觉层次、精简文案并确保无溢出，然后重新导出 PPTX 并验证 pptx_qa。{extra}"
            )
        }
        "slides.to_video" => {
            let deck_path = clean_str(params, "deckPath");
            format!(
                "请调用 slides_to_video 将可编辑演示稿 {deck_path} 一键生成带中英字幕与自动闪避背景音乐的讲解视频 MP4，并在完成后通过 av_qa 与视觉 contact sheet 验收。"
            )
        }
        "deliverables.start" => {
            let kind = clean_str(params, "kind");
            let topic = clean_str(params, "topic");
            if topic.is_empty() {
                format!(
                    "我想创建一份高质量可交付作品{}。请先明确目标受众、篇幅与风格，再制定分步方案并生成可编辑成果。",
                    if kind.is_empty() {
                        "（PPT 演示稿 / 讲解视频 / 研究报告）".to_owned()
                    } else {
                        format!("（类型：{kind}）")
                    }
                )
            } else {
                format!("请围绕主题「{topic}」规划并生成高质量可交付作品，先给出结构方案与视觉设计。")
            }
        }
        "video.from_media" => {
            let asset_url = clean_str(params, "assetUrl");
            let asset_id = clean_str(params, "assetId");
            let modality = clean_str(params, "modality");
            let prompt = clean_str(params, "prompt");
            let kind_desc = match modality.as_str() {
                "music" => "背景配乐",
                "speech" => "旁白配音",
                "video" => "视频镜头",
                _ => "视觉画面素材",
            };
            let ref_str = if !asset_url.is_empty() {
                asset_url
            } else {
                asset_id
            };
            let desc = if prompt.is_empty() {
                kind_desc.to_owned()
            } else {
                prompt
            };
            format!(
                "请将这段已生成的{kind_desc}（{ref_str}，原描述：{desc}）导入解说视频 / Cinema Director 制作流程中，与画面、旁白字幕和音频总线自动对齐合成。"
            )
        }
        "browser.site_pack.capture" => {
            let pack_id = clean_str(params, "packId");
            let pack_name = clean_str(params, "packName");
            let domains = clean_str_list(params, "domains");
            let instruction = clean_str(params, "instruction");
            let name = if !pack_name.is_empty() {
                pack_name
            } else {
                pack_id.clone()
            };
            let domain_str = if domains.is_empty() {
                pack_id
            } else {
                domains.join(", ")
            };
            let extra = if instruction.is_empty() {
                String::new()
            } else {
                format!("\nUser goal: {instruction}")
            };
            format!(
                "Use the authenticated browser with Site Pack \"{name}\" ({domain_str}) to inspect the live logged-in page and capture a structured evidence summary with citations.{extra}"
            )
        }
        "paper.chat.ask" => {
            let paper_hash = clean_str(params, "paperHash");
            let paper_id = clean_str(params, "paperId");
            let title = clean_str(params, "title");
            let section = clean_str(params, "section");
            let question = clean_str(params, "question");
            let mut ctx_bits = Vec::new();
            if !title.is_empty() {
                ctx_bits.push(format!("title={title}"));
            }
            if !paper_hash.is_empty() {
                ctx_bits.push(format!("paper_hash={paper_hash}"));
            }
            if !paper_id.is_empty() {
                ctx_bits.push(format!("paper_id={paper_id}"));
            }
            if !section.is_empty() {
                ctx_bits.push(format!("section={section}"));
            }
            let ctx = if ctx_bits.is_empty() {
                String::new()
            } else {
                format!("[Paper context: {}]\n", ctx_bits.join(", "))
            };
            if question.is_empty() {
                format!("{ctx}Please analyze this paper and answer the user's request grounded in its parsed text, report, and figures.")
            } else {
                format!("{ctx}{question}")
            }
        }
        "paper.source.action" => {
            let project_id = clean_str(params, "projectId");
            let file = clean_str(params, "file");
            let action = clean_str(params, "action");
            let instruction = clean_str(params, "instruction");
            format!(
                "Paper LaTeX source action `{action}` (project_id={project_id}, file={file}): {instruction}"
            )
        }
        "devices.colab.use" => {
            let alloc = clean_str(params, "allocationId");
            let instruction = clean_str(params, "instruction");
            let target = if alloc.is_empty() {
                "the available remote Colab compute allocation".to_owned()
            } else {
                format!("remote Colab allocation `{alloc}`")
            };
            if instruction.is_empty() {
                format!("Use {target} for compute execution when running workloads in this conversation.")
            } else {
                format!("Use {target} to complete the following request:\n{instruction}")
            }
        }
        "devices.gdrive.use" => {
            let instruction = clean_str(params, "instruction");
            if instruction.is_empty() {
                "Use `resource_storage` with `resource_id=\"google_drive\"` to list, search, read, or write the user's Google Drive files.".to_owned()
            } else {
                format!("Use `resource_storage` with `resource_id=\"google_drive\"` for the following request:\n{instruction}")
            }
        }
        "devices.resource.use" => {
            let resource_id = clean_str(params, "resourceId");
            let name = clean_str(params, "name");
            let path = clean_str(params, "path");
            let action = clean_str(params, "action");
            let instruction = clean_str(params, "instruction");
            let action_clause = if action.is_empty() {
                "inspect/read".to_owned()
            } else {
                format!("action=\"{action}\"")
            };
            let path_clause = if path.is_empty() {
                String::new()
            } else {
                format!(", path=\"{path}\"")
            };
            let name_clause = if name.is_empty() {
                String::new()
            } else {
                format!(" ({name})")
            };
            let base = format!(
                "Use `resource_storage(resource_id=\"{resource_id}\", {action_clause}{path_clause})`{name_clause}."
            );
            if instruction.is_empty() {
                base
            } else {
                format!("{base}\n{instruction}")
            }
        }
        _ => return Err(format!("Unknown turnIntent `{intent}`")),
    };

    let trimmed_user = user_text.trim();
    if trimmed_user.is_empty() || trimmed_user == display_label {
        Ok(directive)
    } else {
        Ok(format!("{directive}\n\n{trimmed_user}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowed_turn_intents_is_sorted_for_binary_search() {
        for pair in ALLOWED_TURN_INTENTS.windows(2) {
            assert!(
                pair[0] < pair[1],
                "ALLOWED_TURN_INTENTS must stay sorted: {:?} >= {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn normalizes_and_synthesizes_cinema_quote_approve_prompt() {
        let raw = json!({
            "intent": "cinema.quote.approve",
            "params": { "quoteHash": "abc123def456", "maxUsd": 1.25 }
        });
        let norm = normalize_turn_intent(&raw).unwrap();
        assert_eq!(norm["intent"], "cinema.quote.approve");
        assert!(norm["displayLabel"].as_str().unwrap().contains("$1.25"));

        let prompt =
            turn_intent_model_prompt(&norm, norm["displayLabel"].as_str().unwrap()).unwrap();
        assert!(prompt.contains("abc123def456"));
        assert!(prompt.contains("$1.25"));
    }

    #[test]
    fn synthesizes_internal_tool_names_server_side_only() {
        let raw = json!({
            "intent": "slides.rewrite_page",
            "params": { "deckPath": "decks/q4.pptx", "page": 3, "pageTitle": "Summary" }
        });
        let norm = normalize_turn_intent(&raw).unwrap();
        assert!(!norm["displayLabel"]
            .as_str()
            .unwrap()
            .contains("patch_slides"));

        let prompt = turn_intent_model_prompt(&norm, "Make bullets shorter").unwrap();
        assert!(prompt.contains("patch_slides"));
        assert!(prompt.contains("decks/q4.pptx"));
        assert!(prompt.contains("Make bullets shorter"));
    }

    #[test]
    fn rejects_unknown_intent_and_extra_fields() {
        assert!(normalize_turn_intent(&json!({"intent": "evil.inject"})).is_err());
        assert!(normalize_turn_intent(&json!({"intent": "cinema.starter", "extra": 1})).is_err());
    }
}
