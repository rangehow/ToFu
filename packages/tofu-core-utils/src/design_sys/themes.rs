//! Per-scenario themes, WCAG contrast math, scenario classification,
//! design bible loading/excerpting, and author prompt blocks (pure Rust).

use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::fs;
use std::path::Path;

use crate::design_sys::fonts;
use crate::error::{CoreUtilsError, CoreUtilsResult};

pub struct ScenarioDef {
    pub id: &'static str,
    pub label: &'static str,
    pub reader_task: &'static str,
    pub bible: &'static str,
}

pub struct ThemeColorsDef {
    pub bg: &'static str,
    pub ink: &'static str,
    pub primary: &'static str,
    pub accent: &'static str,
    pub muted: &'static str,
    pub hairline: &'static str,
}

pub struct ThemeFontsDef {
    pub display: &'static str,
    pub body: &'static str,
    pub latin: &'static str,
}

pub struct ThemeDef {
    pub id: &'static str,
    pub scenario: &'static str,
    pub label: &'static str,
    pub colors: ThemeColorsDef,
    pub fonts: ThemeFontsDef,
    pub mood: &'static str,
    pub dark: bool,
}

pub const SCENARIOS: &[ScenarioDef] = &[
    ScenarioDef {
        id: "tech-engineering",
        label: "科技/工程",
        reader_task: "看清结构、依赖、指标与取舍",
        bible: "tech-engineering.md",
    },
    ScenarioDef {
        id: "analysis-decision",
        label: "分析/决策",
        reader_task: "比较选项、形成判断、支撑决策",
        bible: "analysis-decision.md",
    },
    ScenarioDef {
        id: "business-plan",
        label: "商业提案",
        reader_task: "理解价值、相信方案、采取行动",
        bible: "business-plan.md",
    },
    ScenarioDef {
        id: "management-report",
        label: "管理汇报",
        reader_task: "掌握现状、暴露问题、确认行动",
        bible: "management-report.md",
    },
    ScenarioDef {
        id: "academic-research",
        label: "学术研究",
        reader_task: "评审问题、方法、证据与贡献",
        bible: "academic-research.md",
    },
    ScenarioDef {
        id: "career-interview",
        label: "面试/工作整理",
        reader_task: "核实个人贡献、关键决策、结果与岗位匹配",
        bible: "career-interview.md",
    },
    ScenarioDef {
        id: "education-training",
        label: "教育培训",
        reader_task: "理解、记住、能复述、会操作",
        bible: "education-training.md",
    },
    ScenarioDef {
        id: "brand-creative",
        label: "品牌/创意",
        reader_task: "建立感知、留下记忆、形成认同",
        bible: "brand-creative.md",
    },
];

pub const THEMES: &[ThemeDef] = &[
    // ── tech-engineering ──
    ThemeDef {
        id: "paper-engineer",
        scenario: "tech-engineering",
        label: "纸面工程(浅)",
        colors: ThemeColorsDef {
            bg: "#F7F7F5",
            ink: "#1B2430",
            primary: "#16283C",
            accent: "#C0652B",
            muted: "#6B7280",
            hairline: "#D8D5CE",
        },
        fonts: ThemeFontsDef {
            display: "misans",
            body: "misans",
            latin: "liter",
        },
        mood: "白底黑字,暖色担标题与关键路径,冷色担结构;适合评审与打印。",
        dark: false,
    },
    ThemeDef {
        id: "deep-console",
        scenario: "tech-engineering",
        label: "深空控制台(深)",
        colors: ThemeColorsDef {
            bg: "#101418",
            ink: "#F4F7F6",
            primary: "#3FA68C",
            accent: "#F5B700",
            muted: "#8A93A3",
            hairline: "#26303A",
        },
        fonts: ThemeFontsDef {
            display: "misans",
            body: "misans",
            latin: "liter",
        },
        mood: "墨黑底+青瓷绿结构+信号黄点缀;发布会/暗厅演示。",
        dark: true,
    },
    // ── analysis-decision ──
    ThemeDef {
        id: "ink-green-ledger",
        scenario: "analysis-decision",
        label: "墨绿账簿(浅)",
        colors: ThemeColorsDef {
            bg: "#F7F3E8",
            ink: "#1A1A1A",
            primary: "#123B2F",
            accent: "#B08D3E",
            muted: "#746F63",
            hairline: "#DDD5C3",
        },
        fonts: ThemeFontsDef {
            display: "noto-serif-sc",
            body: "noto-sans-sc",
            latin: "liter",
        },
        mood: "咨询/研报骨架:宋体判断句标题+黑体证据,单一墨绿贯穿。",
        dark: false,
    },
    ThemeDef {
        id: "midnight-navy",
        scenario: "analysis-decision",
        label: "子夜藏青(深)",
        colors: ThemeColorsDef {
            bg: "#101D42",
            ink: "#F2F4F7",
            primary: "#D9DDE3",
            accent: "#F5B700",
            muted: "#868E96",
            hairline: "#2A3A66",
        },
        fonts: ThemeFontsDef {
            display: "misans",
            body: "noto-sans-sc",
            latin: "liter",
        },
        mood: "深藏青底+信号黄关键值;夜间投屏的数据决策页。",
        dark: true,
    },
    // ── business-plan ──
    ThemeDef {
        id: "ink-lime-launch",
        scenario: "business-plan",
        label: "墨黑荧光(深)",
        colors: ThemeColorsDef {
            bg: "#141414",
            ink: "#F5F5F2",
            primary: "#C6F24E",
            accent: "#C6F24E",
            muted: "#9AA0A6",
            hairline: "#2E2E2E",
        },
        fonts: ThemeFontsDef {
            display: "alimama-shuheiti",
            body: "misans",
            latin: "liter",
        },
        mood: "发布会撞色:墨黑底+荧光黄绿,单一强调色制造记忆点。",
        dark: true,
    },
    ThemeDef {
        id: "cream-terracotta",
        scenario: "business-plan",
        label: "奶油陶土(浅)",
        colors: ThemeColorsDef {
            bg: "#F6EFE2",
            ink: "#2B2118",
            primary: "#1E3B33",
            accent: "#C15F3C",
            muted: "#7A6B5A",
            hairline: "#E0D5C0",
        },
        fonts: ThemeFontsDef {
            display: "alimama-shuheiti",
            body: "misans",
            latin: "liter",
        },
        mood: "米白+墨绿+陶土;消费/餐饮/加盟等生活商业题材。",
        dark: false,
    },
    // ── management-report ──
    ThemeDef {
        id: "board-brass",
        scenario: "management-report",
        label: "董事会黄铜(浅)",
        colors: ThemeColorsDef {
            bg: "#F7F3E8",
            ink: "#1A1A2E",
            primary: "#123B2F",
            accent: "#B08D3E",
            muted: "#746F64",
            hairline: "#DDD5C3",
        },
        fonts: ThemeFontsDef {
            display: "alimama-shuheiti",
            body: "noto-sans-sc",
            latin: "liter",
        },
        mood: "米白+墨绿+黄铜,克制稳定;经营/财务/董事会汇报。",
        dark: false,
    },
    ThemeDef {
        id: "graphite-pine",
        scenario: "management-report",
        label: "石墨松绿(浅)",
        colors: ThemeColorsDef {
            bg: "#F4F7F6",
            ink: "#2B2D42",
            primary: "#2B2D42",
            accent: "#4C7A5A",
            muted: "#6A7183",
            hairline: "#DDE4E2",
        },
        fonts: ThemeFontsDef {
            display: "alimama-shuheiti",
            body: "noto-sans-sc",
            latin: "liter",
        },
        mood: "冷白+石墨+松绿;互联网/增长/月度经营复盘。",
        dark: false,
    },
    // ── academic-research ──
    ThemeDef {
        id: "archive-paper",
        scenario: "academic-research",
        label: "档案纸(浅)",
        colors: ThemeColorsDef {
            bg: "#F1E9DA",
            ink: "#27231F",
            primary: "#355C52",
            accent: "#8C3B36",
            muted: "#6F6960",
            hairline: "#D8CDB8",
        },
        fonts: ThemeFontsDef {
            display: "noto-serif-sc",
            body: "noto-serif-sc",
            latin: "oranienbaum",
        },
        mood: "档案纸+装订墨绿+批注朱红;人文社科的特辑式学术版面。",
        dark: false,
    },
    ThemeDef {
        id: "swiss-lab",
        scenario: "academic-research",
        label: "瑞士实验室(浅)",
        colors: ThemeColorsDef {
            bg: "#E7E8E5",
            ink: "#14171A",
            primary: "#1D3557",
            accent: "#A63D2F",
            muted: "#64696E",
            hairline: "#C9CCC6",
        },
        fonts: ThemeFontsDef {
            display: "noto-serif-sc",
            body: "noto-sans-sc",
            latin: "liter",
        },
        mood: "钛灰底+严格网格+大色块;理工答辩/海报式研究结果页。",
        dark: false,
    },
    // ── career-interview ──
    ThemeDef {
        id: "portfolio-slate",
        scenario: "career-interview",
        label: "项目档案(浅)",
        colors: ThemeColorsDef {
            bg: "#F5F4F0",
            ink: "#202A35",
            primary: "#34495E",
            accent: "#A65332",
            muted: "#66717C",
            hairline: "#D5D9DC",
        },
        fonts: ThemeFontsDef {
            display: "misans",
            body: "noto-sans-sc",
            latin: "liter",
        },
        mood: "暖灰纸面+石板色+铜色重点;以项目证据和个人贡献组织面试陈述。",
        dark: false,
    },
    ThemeDef {
        id: "portfolio-midnight",
        scenario: "career-interview",
        label: "项目陈述(深)",
        colors: ThemeColorsDef {
            bg: "#172126",
            ink: "#F3F3EC",
            primary: "#CFDAD4",
            accent: "#D5AA6D",
            muted: "#A2B1B5",
            hairline: "#34434A",
        },
        fonts: ThemeFontsDef {
            display: "misans",
            body: "noto-sans-sc",
            latin: "liter",
        },
        mood: "深石板底+暖金单点强调;适合面试投屏和技术项目复盘。",
        dark: true,
    },
    // ── education-training ──
    ThemeDef {
        id: "warm-classroom",
        scenario: "education-training",
        label: "暖白课堂(浅)",
        colors: ThemeColorsDef {
            bg: "#FAF6EE",
            ink: "#2B2622",
            primary: "#3D2C4F",
            accent: "#F2C14E",
            muted: "#797066",
            hairline: "#E4DCCB",
        },
        fonts: ThemeFontsDef {
            display: "lxgw-wenkai",
            body: "lxgw-wenkai",
            latin: "liter",
        },
        mood: "暖白+墨紫+奶油黄;知识付费/课程的温润学习感。",
        dark: false,
    },
    ThemeDef {
        id: "pine-study",
        scenario: "education-training",
        label: "松绿自习(浅)",
        colors: ThemeColorsDef {
            bg: "#F7F3E8",
            ink: "#23301F",
            primary: "#2F5233",
            accent: "#E8B54A",
            muted: "#6B7262",
            hairline: "#DED7C2",
        },
        fonts: ThemeFontsDef {
            display: "lxgw-wenkai",
            body: "lxgw-wenkai",
            latin: "liter",
        },
        mood: "纸白+松绿+杏黄;科普/培训的安静纸面。",
        dark: false,
    },
    // ── brand-creative ──
    ThemeDef {
        id: "klein-poster",
        scenario: "brand-creative",
        label: "克莱因蓝海报(浅)",
        colors: ThemeColorsDef {
            bg: "#F7F5EF",
            ink: "#101010",
            primary: "#0038B8",
            accent: "#0038B8",
            muted: "#71706D",
            hairline: "#D8D7D2",
        },
        fonts: ThemeFontsDef {
            display: "smiley-sans",
            body: "zcool-wenyiti",
            latin: "oranienbaum",
        },
        mood: "纸白+近黑+克莱因蓝单色;瑞士海报式严格左对齐与极端字号差。",
        dark: false,
    },
    ThemeDef {
        id: "editorial-ink",
        scenario: "brand-creative",
        label: "墨黑编辑部(深)",
        colors: ThemeColorsDef {
            bg: "#0D0D0D",
            ink: "#F5F0E6",
            primary: "#F5F0E6",
            accent: "#6D1F2C",
            muted: "#8A8578",
            hairline: "#2A2A2A",
        },
        fonts: ThemeFontsDef {
            display: "smiley-sans",
            body: "zcool-wenyiti",
            latin: "oranienbaum",
        },
        mood: "墨黑+象牙白+勃艮第红;奢侈/时尚/品牌年鉴的编辑部版面。",
        dark: true,
    },
];

const INTERVIEW_PRIORITY_WORDS: &[&str] = &[
    "面试",
    "求职",
    "应聘",
    "简历",
    "工作整理",
    "job interview",
    "technical interview",
    "engineering interview",
    "job application",
];

const CLASSIFY_KEYWORDS: &[(&str, &[&str])] = &[
    (
        "tech-engineering",
        &[
            "架构",
            "系统",
            "工程",
            "算法",
            "模型",
            "代码",
            "api",
            "sdk",
            "运维",
            "安全",
            "数据库",
            "分布式",
            "微服务",
            "architecture",
            "engineering",
            "infrastructure",
            "protocol",
            "compiler",
            "kernel",
            "部署",
            "性能优化",
        ],
    ),
    (
        "analysis-decision",
        &[
            "研报",
            "行研",
            "投资",
            "咨询",
            "战略",
            "市场分析",
            "竞品",
            "趋势",
            "forecast",
            "valuation",
            "市场规模",
            "决策",
            "可行性",
            "roi",
            "调研报告",
        ],
    ),
    (
        "business-plan",
        &[
            "商业计划",
            "路演",
            "融资",
            "招商",
            "加盟",
            "营销方案",
            "销售",
            "提案",
            "pitch",
            "roadshow",
            "bp",
            "产品发布",
            "品牌发布",
            "推广方案",
        ],
    ),
    (
        "management-report",
        &[
            "汇报",
            "总结",
            "复盘",
            "周报",
            "月报",
            "季报",
            "年报",
            "okr",
            "kpi",
            "述职",
            "经营分析",
            "q1",
            "q2",
            "q3",
            "q4",
            "回顾",
        ],
    ),
    (
        "academic-research",
        &[
            "论文",
            "答辩",
            "课题",
            "开题",
            "中期",
            "结题",
            "实验",
            "文献",
            "thesis",
            "paper",
            "research",
            "实验结果",
            "学术",
            "研究生",
            "博士",
            "硕士",
        ],
    ),
    (
        "career-interview",
        &[
            "面试",
            "求职",
            "应聘",
            "简历",
            "个人贡献",
            "工作整理",
            "项目经历",
            "项目复盘",
            "岗位匹配",
            "interview",
            "resume",
            "résumé",
            "career",
            "job application",
            "project retrospective",
        ],
    ),
    (
        "education-training",
        &[
            "教程",
            "课程",
            "培训",
            "教学",
            "课件",
            "科普",
            "入门",
            "学习",
            "training",
            "course",
            "指南",
            "手册",
            "新手指南",
            "知识",
        ],
    ),
    (
        "brand-creative",
        &[
            "品牌",
            "创意",
            "设计",
            "作品集",
            "艺术",
            "时尚",
            "发布会",
            "portfolio",
            "brand",
            "creative",
            "国潮",
            "文化",
            "展览",
            "活动",
        ],
    ),
];

pub fn parse_hex_rgb(hex: &str) -> CoreUtilsResult<(u8, u8, u8)> {
    let s = hex.trim().strip_prefix('#').unwrap_or(hex.trim());
    match s.len() {
        3 => {
            let r = u8::from_str_radix(&s[0..1], 16)
                .map_err(|_| CoreUtilsError::value_error(format!("invalid hex color: {hex}")))?;
            let g = u8::from_str_radix(&s[1..2], 16)
                .map_err(|_| CoreUtilsError::value_error(format!("invalid hex color: {hex}")))?;
            let b = u8::from_str_radix(&s[2..3], 16)
                .map_err(|_| CoreUtilsError::value_error(format!("invalid hex color: {hex}")))?;
            Ok((r * 17, g * 17, b * 17))
        }
        6 | 8 => {
            let r = u8::from_str_radix(&s[0..2], 16)
                .map_err(|_| CoreUtilsError::value_error(format!("invalid hex color: {hex}")))?;
            let g = u8::from_str_radix(&s[2..4], 16)
                .map_err(|_| CoreUtilsError::value_error(format!("invalid hex color: {hex}")))?;
            let b = u8::from_str_radix(&s[4..6], 16)
                .map_err(|_| CoreUtilsError::value_error(format!("invalid hex color: {hex}")))?;
            Ok((r, g, b))
        }
        _ => Err(CoreUtilsError::value_error(format!(
            "invalid hex color: {hex}"
        ))),
    }
}

pub fn relative_luminance(hex: &str) -> CoreUtilsResult<f64> {
    let (r8, g8, b8) = parse_hex_rgb(hex)?;
    let lin = |u: u8| -> f64 {
        let c = f64::from(u) / 255.0;
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    Ok(0.2126 * lin(r8) + 0.7152 * lin(g8) + 0.0722 * lin(b8))
}

pub fn contrast_ratio(hex_a: &str, hex_b: &str) -> CoreUtilsResult<f64> {
    let la = relative_luminance(hex_a)?;
    let lb = relative_luminance(hex_b)?;
    let (high, low) = if la >= lb { (la, lb) } else { (lb, la) };
    Ok((high + 0.05) / (low + 0.05))
}

pub fn default_theme_id(scenario: &str) -> &'static str {
    THEMES
        .iter()
        .find(|t| t.scenario == scenario)
        .map(|t| t.id)
        .unwrap_or("paper-engineer")
}

pub fn classify_scenario(text: &str) -> &'static str {
    let low = text.to_lowercase();
    if INTERVIEW_PRIORITY_WORDS.iter().any(|&w| low.contains(w)) {
        return "career-interview";
    }
    let mut best_sid = "tech-engineering";
    let mut best_score = 0usize;
    for &(sid, words) in CLASSIFY_KEYWORDS {
        let score = words.iter().copied().filter(|&w| low.contains(w)).count();
        if score > best_score {
            best_score = score;
            best_sid = sid;
        }
    }
    best_sid
}

fn bible_excerpt(text: &str, budget: usize) -> String {
    let char_count = text.chars().count();
    if char_count <= budget {
        return text.to_string();
    }
    if budget < 3 {
        return text.chars().take(budget).collect();
    }
    let mut head: String = text.chars().take(budget - 2).collect();
    for sep in ["\n\n", "\n", " "] {
        if let Some(byte_pos) = head.rfind(sep) {
            let char_boundary = head[..byte_pos].chars().count();
            if char_boundary >= budget / 2 {
                head.truncate(byte_pos);
                break;
            }
        }
    }
    format!("{}\n…", head.trim_end())
}

pub fn op_catalog() -> CoreUtilsResult<Value> {
    let mut scenarios = Map::new();
    for s in SCENARIOS {
        scenarios.insert(
            s.id.to_string(),
            json!({
                "label": s.label,
                "reader_task": s.reader_task,
                "bible": s.bible,
            }),
        );
    }

    let themes: Vec<Value> = THEMES
        .iter()
        .map(|t| {
            json!({
                "id": t.id,
                "scenario": t.scenario,
                "label": t.label,
                "colors": {
                    "bg": t.colors.bg,
                    "ink": t.colors.ink,
                    "primary": t.colors.primary,
                    "accent": t.colors.accent,
                    "muted": t.colors.muted,
                    "hairline": t.colors.hairline,
                },
                "fonts": {
                    "display": t.fonts.display,
                    "body": t.fonts.body,
                    "latin": t.fonts.latin,
                },
                "mood": t.mood,
                "dark": t.dark,
            })
        })
        .collect();

    let mut defaults = Map::new();
    for t in THEMES {
        defaults
            .entry(t.scenario.to_string())
            .or_insert_with(|| Value::String(t.id.to_string()));
    }

    Ok(json!({
        "scenarios": Value::Object(scenarios),
        "themes": themes,
        "default_by_scenario": Value::Object(defaults),
    }))
}

pub fn op_classify_scenario(payload: &Value) -> CoreUtilsResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    Ok(Value::String(classify_scenario(text).to_string()))
}

pub fn op_default_id(payload: &Value) -> CoreUtilsResult<Value> {
    let scenario = payload
        .get("scenario")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(Value::String(default_theme_id(scenario).to_string()))
}

pub fn op_list(payload: &Value) -> CoreUtilsResult<Value> {
    let scenario = payload
        .get("scenario")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ids: Vec<&str> = THEMES
        .iter()
        .filter(|t| scenario.is_empty() || t.scenario == scenario)
        .map(|t| t.id)
        .collect();
    Ok(json!(ids))
}

pub fn op_bible_index(payload: &Value) -> CoreUtilsResult<Value> {
    let bible_dir = payload
        .get("bible_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut out = Map::new();
    for s in SCENARIOS {
        let path = Path::new(bible_dir).join(s.bible);
        let val = if path.is_file() {
            path.to_string_lossy().into_owned()
        } else {
            String::new()
        };
        out.insert(s.id.to_string(), Value::String(val));
    }
    Ok(Value::Object(out))
}

fn read_bible_file(bible_dir: &str, name: &str, warnings: &mut Vec<String>) -> String {
    if name.is_empty() {
        return String::new();
    }
    let path = Path::new(bible_dir).join(name);
    match fs::read_to_string(&path) {
        Ok(content) => content.trim().to_string(),
        Err(e) => {
            warnings.push(format!("bible {name} unreadable: {e}"));
            String::new()
        }
    }
}

pub fn op_design_bible_text(payload: &Value) -> CoreUtilsResult<Value> {
    let scenario = payload
        .get("scenario")
        .and_then(Value::as_str)
        .unwrap_or("");
    let bible_dir = payload
        .get("bible_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let include_general = payload
        .get("include_general")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let limit = payload
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0) as usize;

    let mut warnings: Vec<String> = Vec::new();
    let mut parts: Vec<String> = Vec::new();
    if include_general {
        let gen_text = read_bible_file(bible_dir, "_general.md", &mut warnings);
        if !gen_text.is_empty() {
            parts.push(gen_text);
        }
    }
    if let Some(meta) = SCENARIOS.iter().find(|s| s.id == scenario) {
        let sc_text = read_bible_file(bible_dir, meta.bible, &mut warnings);
        if !sc_text.is_empty() {
            parts.push(sc_text);
        }
    }

    let text = parts.join("\n\n");
    let final_text = if limit == 0 || text.chars().count() <= limit {
        text
    } else {
        let part_lens: Vec<usize> = parts.iter().map(|p| p.chars().count()).collect();
        let sep_cost = 2 * parts.len().saturating_sub(1);
        let available = limit.saturating_sub(sep_cost);
        let per = available / parts.len();
        let mut budgets: Vec<usize> = part_lens.iter().map(|&l| l.min(per)).collect();
        let mut remaining = available.saturating_sub(budgets.iter().sum::<usize>());
        for (idx, &plen) in part_lens.iter().enumerate() {
            let extra = (plen - budgets[idx]).min(remaining);
            budgets[idx] += extra;
            remaining -= extra;
        }
        let joined: String = parts
            .iter()
            .zip(budgets.iter())
            .map(|(p, &b)| bible_excerpt(p, b))
            .collect::<Vec<_>>()
            .join("\n\n");
        joined.chars().take(limit).collect()
    };

    Ok(json!({
        "text": final_text,
        "warnings": warnings,
    }))
}

pub fn op_prompt_block(payload: &Value) -> CoreUtilsResult<Value> {
    let theme = payload
        .get("theme")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::value_error("missing theme object"))?;
    let for_video = payload
        .get("for_video")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let staged_opt: Option<HashSet<String>> = match payload.get("staged_font_ids") {
        None | Some(Value::Null) => None,
        Some(Value::Array(arr)) => Some(
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect(),
        ),
        _ => None,
    };

    let id = theme.get("id").and_then(Value::as_str).unwrap_or("");
    let label = theme.get("label").and_then(Value::as_str).unwrap_or("");
    let mood = theme.get("mood").and_then(Value::as_str).unwrap_or("");
    let colors = theme
        .get("colors")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::value_error("theme missing colors"))?;
    let theme_fonts = theme
        .get("fonts")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::value_error("theme missing fonts"))?;

    let color_str = |k: &str| -> &str { colors.get(k).and_then(Value::as_str).unwrap_or("") };
    let font_id_str =
        |role: &str| -> &str { theme_fonts.get(role).and_then(Value::as_str).unwrap_or("") };

    let resolve_role = |role: &str| -> String {
        let mut fid = font_id_str(role);
        if let Some(staged) = staged_opt.as_ref().filter(|s| !s.contains(fid)) {
            fid = "";
            for alt in ["display", "body", "latin"] {
                let alt_fid = font_id_str(alt);
                if !alt_fid.is_empty() && staged.contains(alt_fid) {
                    fid = alt_fid;
                    break;
                }
            }
        }
        if fid.is_empty() {
            return String::new();
        }
        match fonts::get_font(fid) {
            Some(face) => face.family.to_string(),
            None => fid.to_string(),
        }
    };

    let fam_display = resolve_role("display");
    let fam_body = resolve_role("body");
    let fam_latin = resolve_role("latin");

    let typeface_line = if fam_display.is_empty() && fam_body.is_empty() && fam_latin.is_empty() {
        "- typefaces: the scene-staged CJK face only (see the @font-face rule); never name an unstaged font".to_string()
    } else {
        format!(
            "- typefaces: display={fam_display}, body={fam_body}, latin/digits={fam_latin} (already staged via @font-face — use these family names exactly; never name an unstaged font)"
        )
    };

    let mut lines = vec![
        format!("## BINDING THEME — \"{label}\" ({id})"),
        "This artefact has ONE visual system, already decided. Do not improvise colors or fonts outside it.".to_string(),
        format!("- mood: {mood}"),
        format!("- background: {}   text/ink: {}", color_str("bg"), color_str("ink")),
        format!("- structural color (titles, rules, key series): {}", color_str("primary")),
        format!("- THE one accent (use it at most once per page — a number, a bar, a word): {}", color_str("accent")),
        format!("- secondary text: {}   hairlines: {}", color_str("muted"), color_str("hairline")),
        typeface_line,
        "- hard prohibitions: no rounded-rectangle card walls to build hierarchy (use whitespace, thin rules, size contrast); no blue-purple gradients; no cyan-purple neon; no glassmorphism; no glow; no 2x2-matrix / three-even-columns default layouts; no second accent color.".to_string(),
    ];
    if for_video {
        lines.push("- motion: entrances staggered 0.08-0.15s; the accent color may be the thing that MOVES (a drawing rule, a counting number).".to_string());
    }
    Ok(Value::String(lines.join("\n")))
}

pub fn op_wcag_contrast(payload: &Value) -> CoreUtilsResult<Value> {
    let fg = payload
        .get("fg")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("missing fg hex color"))?;
    let bg = payload
        .get("bg")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("missing bg hex color"))?;
    let ratio = contrast_ratio(fg, bg)?;
    Ok(json!({
        "ratio": ratio,
        "aa_normal": ratio >= 4.5,
        "aa_large": ratio >= 3.0,
        "aaa_normal": ratio >= 7.0,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_all_themes_meet_wcag_aa_and_valid_fonts() {
        for t in THEMES {
            assert!(SCENARIOS.iter().any(|s| s.id == t.scenario), "{}", t.id);
            assert!(fonts::get_font(t.fonts.display).is_some(), "{}", t.id);
            assert!(fonts::get_font(t.fonts.body).is_some(), "{}", t.id);
            assert!(fonts::get_font(t.fonts.latin).is_some(), "{}", t.id);
            let ink_ratio = contrast_ratio(t.colors.ink, t.colors.bg).unwrap();
            let muted_ratio = contrast_ratio(t.colors.muted, t.colors.bg).unwrap();
            assert!(
                ink_ratio >= 4.5,
                "{} ink contrast {ink_ratio:.2} < 4.5",
                t.id
            );
            assert!(
                muted_ratio >= 4.5,
                "{} muted contrast {muted_ratio:.2} < 4.5",
                t.id
            );
        }
    }

    #[test]
    fn test_classify_scenario() {
        assert_eq!(classify_scenario("分布式系统架构评审"), "tech-engineering");
        assert_eq!(classify_scenario("新能源汽车融资路演"), "business-plan");
        assert_eq!(classify_scenario("硕士学位论文答辩"), "academic-research");
        assert_eq!(classify_scenario("Q3 经营业绩汇报"), "management-report");
        assert_eq!(classify_scenario("少儿编程入门课件"), "education-training");
        assert_eq!(classify_scenario("品牌创意作品集"), "brand-creative");
        assert_eq!(classify_scenario("行业研究投资分析"), "analysis-decision");
        assert_eq!(
            classify_scenario("分布式系统架构工程师面试"),
            "career-interview"
        );
        assert_eq!(classify_scenario("xyzzy foobar"), "tech-engineering");
    }

    #[test]
    fn test_bible_excerpt_respects_char_budget() {
        let text = "第一段内容。\n\n第二段内容非常长，需要截断处理以确保预算不超过限制。";
        let ex = bible_excerpt(text, 20);
        assert!(ex.chars().count() <= 20);
        assert!(ex.ends_with("\n…"));
    }

    #[test]
    fn test_prompt_block_remaps_unstaged() {
        let t = &THEMES[0];
        let theme_val = json!({
            "id": t.id, "label": t.label, "mood": t.mood,
            "colors": {
                "bg": t.colors.bg, "ink": t.colors.ink,
                "primary": t.colors.primary, "accent": t.colors.accent,
                "muted": t.colors.muted, "hairline": t.colors.hairline,
            },
            "fonts": {
                "display": t.fonts.display, "body": t.fonts.body, "latin": t.fonts.latin,
            },
        });
        let block = op_prompt_block(&json!({
            "theme": theme_val,
            "for_video": true,
            "staged_font_ids": ["misans"],
        }))
        .unwrap();
        let s = block.as_str().unwrap();
        assert!(s.contains("MiSans"));
        assert!(!s.contains("Liter"));
        assert!(s.contains("staggered"));

        let block_empty = op_prompt_block(&json!({
            "theme": theme_val,
            "for_video": false,
            "staged_font_ids": [],
        }))
        .unwrap();
        let s2 = block_empty.as_str().unwrap();
        assert!(!s2.contains("MiSans"));
        assert!(!s2.contains("staggered"));
    }
}
