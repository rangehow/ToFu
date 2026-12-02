//! Curated catalog of pinned, content-sealed skill packages.

use crate::error::StudioResult;
use crate::util::opt_str;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

pub const CAT_DOCS: &str = "Documents";
pub const CAT_CODE: &str = "Coding";
pub const CAT_CREATIVE: &str = "Creative";
pub const CAT_INFRA: &str = "Infrastructure";
pub const CAT_PRODUCTIVITY: &str = "Productivity";
pub const CAT_RESEARCH: &str = "Research";
pub const CAT_OTHER: &str = "Other";

pub const CATEGORIES: &[&str] = &[
    CAT_DOCS,
    CAT_CODE,
    CAT_CREATIVE,
    CAT_INFRA,
    CAT_PRODUCTIVITY,
    CAT_RESEARCH,
    CAT_OTHER,
];

const ANTHROPIC_REVISION: &str = "3b3fad96af16a10759d930941b4520ba0c40edae";
const ANTHROPIC_ZIP: &str =
    "https://codeload.github.com/anthropics/skills/zip/3b3fad96af16a10759d930941b4520ba0c40edae";
const OPENCLAW_REVISION: &str = "73dab669ba7e293d162fad30620b05393ea9fc06";
const OPENCLAW_ZIP: &str =
    "https://codeload.github.com/win4r/OpenClaw-Skill/zip/73dab669ba7e293d162fad30620b05393ea9fc06";
const FLYAI_REVISION: &str = "f89974d2bd4822e79cf16d1906c9c2a7c900f979";
const FLYAI_ZIP: &str =
    "https://codeload.github.com/alibaba-flyai/flyai-skill/zip/f89974d2bd4822e79cf16d1906c9c2a7c900f979";
const HYPERFRAMES_REVISION: &str = "17ead629d010f7e5495f645d46fafd6876482c32";
pub const HYPERFRAMES_ZIP: &str =
    "https://codeload.github.com/vibe-motion/auto-motion/zip/17ead629d010f7e5495f645d46fafd6876482c32";
pub const HYPERFRAMES_SKILLS_PREFIX: &str = "exampleFolder/.claude/skills";

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn revision_for_url(url: &str) -> &'static str {
    match url {
        ANTHROPIC_ZIP => ANTHROPIC_REVISION,
        OPENCLAW_ZIP => OPENCLAW_REVISION,
        FLYAI_ZIP => FLYAI_REVISION,
        HYPERFRAMES_ZIP => HYPERFRAMES_REVISION,
        _ => "",
    }
}

fn content_sha256_for_id(id: &str) -> &'static str {
    match id {
        "skill-creator" => "c6ba7c16cc662ffd7cfe81a66079cf7376e88f7f0f51094da214fae30d3af032",
        "docx-skill" => "b863c828a5272ffd5b2fd9fc6cbd8004217fdc42cb050c5015c0881e9d3023af",
        "xlsx-skill" => "263d3e7635ea8c1b4133acd5fd1add8b9f8897f1f75ea9592953d3fe6045ac37",
        "pdf-skill" => "d9a070202fe59ea9c65c4ae5a5fc0839028c73bea0dd0826baa5ae570e2fc597",
        "pptx-skill" => "7d0814e808b46791436f59865f4b6fcba044562619e93b71fb2e32618080af8c",
        "artifacts-builder" => "aba441b53ea102937082c912ef572d4d2a18441d56fdae6fbbcb90a35ef56a3f",
        "webapp-testing" => "33030bf51f9747af04995b9bcc22387b77d229bd341514cd9cfbb91cf1ce64d1",
        "openclaw-skill-starter" => {
            "b4d0d841ecb1fc559a61eba3c40215a3a38fa98d40ca35416ab96ffb8a5ff09e"
        }
        "flyai" => "baa0ed6a37044afe73db0466ce18933628a6a581cc1f0cd4384ef86c18f09c9e",
        "hyperframes" => "b27ac4a7c4ca7aeca6c99c04b1a83d2ef5b458ae3535c76a070834a9aff0784b",
        "hyperframes-motion" => "331b487d39fcbc3de2432b8c5fad780d2abaf2a99b268f0d733bedc47cad7b48",
        "hyperframes-design" => "5bf3229d59cb75df79587d7e6764bd9b953242f962afc5b2cf45a725f35606dc",
        "motion-graphics" => "322d75b3c4336ce232253bb0ab82ab7828466e69ea57bed7a2cd11e509ec9914",
        "general-video" => "c107cf7cb9d99db68c6cfeeb8be99c335b499a6b00db3077bb0541ce3bcf92ba",
        "vibe-image-gen" => "e9af29a0a2643d951cb67d32f4fb9a74e6891f917098d54fda6bfe8faae4deba",
        _ => "",
    }
}

fn build_sealed_catalog() -> (Vec<Value>, HashMap<String, Value>) {
    let mut entries: Vec<Value> = vec![
        json!({
            "id": "skill-creator",
            "name": "Skill Creator",
            "description": "Anthropic\u{2019}s scaffolding skill \u{2014} lets the agent write new SKILL.md packages following best practices.",
            "icon": "\u{1f9ea}",
            "category": CAT_CODE,
            "download_url": ANTHROPIC_ZIP,
            "homepage": "https://github.com/anthropics/skills/tree/main/skills/skill-creator",
            "subdir": "skills/skill-creator",
            "author": "Anthropic",
            "tags": ["anthropic", "meta", "authoring"],
        }),
        json!({
            "id": "docx-skill",
            "name": "Word (docx)",
            "description": "Create, read, and edit Word documents with full formatting \u{2014} styles, tables, images.",
            "icon": "\u{1f4dd}",
            "category": CAT_DOCS,
            "download_url": ANTHROPIC_ZIP,
            "homepage": "https://github.com/anthropics/skills/tree/main/skills/docx",
            "subdir": "skills/docx",
            "author": "Anthropic",
            "tags": ["word", "docx", "document", "office"],
            "featured": true,
            "requires": {"bins": ["python3"]},
        }),
        json!({
            "id": "xlsx-skill",
            "name": "Excel (xlsx)",
            "description": "Read and write Excel workbooks with formulas, charts, and conditional formatting.",
            "icon": "\u{1f4ca}",
            "category": CAT_DOCS,
            "download_url": ANTHROPIC_ZIP,
            "homepage": "https://github.com/anthropics/skills/tree/main/skills/xlsx",
            "subdir": "skills/xlsx",
            "author": "Anthropic",
            "tags": ["excel", "xlsx", "spreadsheet", "office"],
            "featured": true,
            "requires": {"bins": ["python3"]},
        }),
        json!({
            "id": "pdf-skill",
            "name": "PDF",
            "description": "Extract, annotate, and generate PDFs with forms and tables preserved.",
            "icon": "\u{1f4c4}",
            "category": CAT_DOCS,
            "download_url": ANTHROPIC_ZIP,
            "homepage": "https://github.com/anthropics/skills/tree/main/skills/pdf",
            "subdir": "skills/pdf",
            "author": "Anthropic",
            "tags": ["pdf", "document", "extract"],
        }),
        json!({
            "id": "pptx-skill",
            "name": "PowerPoint (pptx)",
            "description": "Build, edit, and read PowerPoint decks \u{2014} create from scratch (pptxgenjs) or from a template, with design-quality guidance and visual QA.",
            "icon": "\u{1f3a5}",
            "category": CAT_DOCS,
            "download_url": ANTHROPIC_ZIP,
            "homepage": "https://github.com/anthropics/skills/tree/main/skills/pptx",
            "subdir": "skills/pptx",
            "author": "Anthropic",
            "tags": ["pptx", "powerpoint", "slides", "deck", "presentation", "office"],
            "featured": true,
            "requires": {"bins": ["python3"]},
            "install_note": "Full features also use `pptxgenjs` (npm), `markitdown[pptx]` (pip) and LibreOffice for rendering.",
        }),
        json!({
            "id": "artifacts-builder",
            "name": "Artifacts Builder",
            "description": "Build polished Claude artifacts (HTML/React/SVG) with Anthropic\u{2019}s recommended layout patterns.",
            "icon": "\u{1f3a8}",
            "category": CAT_CREATIVE,
            "download_url": ANTHROPIC_ZIP,
            "homepage": "https://github.com/anthropics/skills/tree/main/skills/web-artifacts-builder",
            "subdir": "skills/web-artifacts-builder",
            "author": "Anthropic",
            "tags": ["artifacts", "html", "react", "svg"],
        }),
        json!({
            "id": "webapp-testing",
            "name": "Web-app Testing",
            "description": "Write end-to-end browser tests with Playwright inside a skill-driven workflow.",
            "icon": "\u{1f9ea}",
            "category": CAT_CODE,
            "download_url": ANTHROPIC_ZIP,
            "homepage": "https://github.com/anthropics/skills/tree/main/skills/webapp-testing",
            "subdir": "skills/webapp-testing",
            "author": "Anthropic",
            "tags": ["playwright", "testing", "browser"],
            "requires": {"bins": ["node"], "env": []},
        }),
        json!({
            "id": "openclaw-skill-starter",
            "name": "OpenClaw Skill Starter",
            "description": "Reference skill package demonstrating OpenClaw AgentSkills format (metadata gating, installer specs).",
            "icon": "\u{1f43e}",
            "category": CAT_CODE,
            "download_url": OPENCLAW_ZIP,
            "homepage": "https://github.com/win4r/OpenClaw-Skill",
            "author": "win4r (community)",
            "tags": ["openclaw", "template", "agentskills"],
        }),
        json!({
            "id": "flyai",
            "name": "飞猪 FlyAI（出行旅游）",
            "description": "阿里飞猪官方出行 skill：机票/火车/酒店/景点/演出的自然语言搜索，直连飞猪实时库存，结果自带可预订链接。零配置可用，填 API Key 后结果更完整。",
            "icon": "🐷",
            "category": CAT_PRODUCTIVITY,
            "download_url": FLYAI_ZIP,
            "homepage": "https://github.com/alibaba-flyai/flyai-skill",
            "subdir": "skills/flyai",
            "author": "Alibaba Fliggy",
            "tags": ["travel", "china", "flight", "hotel", "train", "机票", "酒店", "火车票", "门票", "飞猪", "出行"],
            "featured": true,
            "requires": {"bins": ["node"], "env": ["FLYAI_API_KEY"]},
            "install_note": "八个搜索命令零配置即可用；如需更完整结果，在飞猪 AI 开放平台登录后自助领取 API Key(个人可申请，无需企业认证)，安装后在卡片上点「配置」填入。",
        }),
        json!({
            "id": "hyperframes",
            "name": "HyperFrames (router)",
            "description": "HTML→video entry skill — the HyperFrames composition contract, CLI dev loop, and workflow intent router. Read-first for any video/animation task.",
            "icon": "🎬",
            "category": CAT_CREATIVE,
            "download_url": HYPERFRAMES_ZIP,
            "homepage": "https://github.com/vibe-motion/auto-motion",
            "subdir": format!("{HYPERFRAMES_SKILLS_PREFIX}/hyperframes"),
            "author": "vibe-motion",
            "tags": ["video", "animation", "hyperframes", "motion"],
            "featured": true,
            "requires": {"bins": ["node", "ffmpeg"]},
            "install_note": "Render toolchain is bootstrapped separately by the motion_video_env_check tool.",
        }),
        json!({
            "id": "hyperframes-motion",
            "name": "HyperFrames Motion",
            "description": "The motion knowledge pack: 29 atomic motion rules, 13 multi-phase scene blueprints with runnable examples, transitions, and per-runtime adapters (GSAP / Lottie / Three.js / WAAPI).",
            "icon": "✨",
            "category": CAT_CREATIVE,
            "download_url": HYPERFRAMES_ZIP,
            "homepage": "https://github.com/vibe-motion/auto-motion",
            "subdir": format!("{HYPERFRAMES_SKILLS_PREFIX}/hyperframes-motion"),
            "author": "vibe-motion",
            "tags": ["video", "animation", "motion", "gsap", "choreography"],
            "featured": true,
        }),
        json!({
            "id": "hyperframes-design",
            "name": "HyperFrames Design",
            "description": "Design direction for video scenes: 20+ frame presets, palettes, typography, beat planning and brand/style decisions.",
            "icon": "🎨",
            "category": CAT_CREATIVE,
            "download_url": HYPERFRAMES_ZIP,
            "homepage": "https://github.com/vibe-motion/auto-motion",
            "subdir": format!("{HYPERFRAMES_SKILLS_PREFIX}/hyperframes-design"),
            "author": "vibe-motion",
            "tags": ["video", "design", "palette", "typography", "brand"],
        }),
        json!({
            "id": "motion-graphics",
            "name": "Motion Graphics (workflow)",
            "description": "Director→Builder→Finalize subagent pipeline for short design-led motion graphics (kinetic type, stat count-ups, charts, logo stings, lower-thirds).",
            "icon": "📊",
            "category": CAT_CREATIVE,
            "download_url": HYPERFRAMES_ZIP,
            "homepage": "https://github.com/vibe-motion/auto-motion",
            "subdir": format!("{HYPERFRAMES_SKILLS_PREFIX}/motion-graphics"),
            "author": "vibe-motion",
            "tags": ["video", "motion-graphics", "kinetic-type", "workflow"],
        }),
        json!({
            "id": "general-video",
            "name": "General Video (workflow)",
            "description": "Longer / multi-scene video workflow: design system → prompt expansion → plan → layout-before-animation → build → validate.",
            "icon": "📹",
            "category": CAT_CREATIVE,
            "download_url": HYPERFRAMES_ZIP,
            "homepage": "https://github.com/vibe-motion/auto-motion",
            "subdir": format!("{HYPERFRAMES_SKILLS_PREFIX}/general-video"),
            "author": "vibe-motion",
            "tags": ["video", "workflow", "multi-scene"],
        }),
        json!({
            "id": "vibe-image-gen",
            "name": "Image Gen (MiniMax)",
            "description": "Single-image generation from a text prompt via the MiniMax image-01 API (script + prompt-writing guide). Requires a MINIMAX_API_KEY; tofu deployments usually prefer the built-in generate_image tool.",
            "icon": "🖼️",
            "category": CAT_CREATIVE,
            "download_url": HYPERFRAMES_ZIP,
            "homepage": "https://github.com/vibe-motion/auto-motion",
            "subdir": format!("{HYPERFRAMES_SKILLS_PREFIX}/image-gen"),
            "author": "vibe-motion",
            "tags": ["image", "generation", "minimax", "assets"],
            "requires": {"env": ["MINIMAX_API_KEY"]},
            "install_note": "The SKILL.md-derived install id is \"image-gen\" (upstream name); this catalog entry tracks it via the .catalog_id marker.",
        }),
    ];

    let mut seen: HashSet<String> = HashSet::new();
    for entry in &mut entries {
        let obj: &mut Map<String, Value> = entry.as_object_mut().expect("catalog entry object");
        let skill_id = obj
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        assert!(
            !skill_id.is_empty() && seen.insert(skill_id.clone()),
            "invalid or duplicate skill catalog id: {skill_id:?}"
        );
        let url = obj
            .get("download_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let revision = revision_for_url(&url);
        let digest = content_sha256_for_id(&skill_id);
        assert!(
            is_lower_hex(revision, 40) && url.contains(revision) && is_lower_hex(digest, 64),
            "unsealed skill catalog entry: {skill_id}"
        );
        obj.insert("source_revision".into(), Value::String(revision.into()));
        obj.insert("content_sha256".into(), Value::String(digest.into()));
        obj.entry("installable".to_string())
            .or_insert(Value::Bool(true));
        if skill_id == "hyperframes-motion" {
            obj.insert("installable".into(), Value::Bool(false));
            obj.insert(
                "unavailable_reason".into(),
                Value::String("Selected package exceeds the 25 MiB installed-skill budget.".into()),
            );
        }
    }

    let mut index = HashMap::with_capacity(entries.len());
    for entry in &entries {
        let id = entry["id"].as_str().unwrap_or("").to_string();
        index.insert(id, entry.clone());
    }
    (entries, index)
}

static SEALED_CATALOG: LazyLock<(Vec<Value>, HashMap<String, Value>)> =
    LazyLock::new(build_sealed_catalog);

pub fn get_catalog() -> Vec<Value> {
    SEALED_CATALOG.0.clone()
}

pub fn get_catalog_entry(skill_id: &str) -> Option<Value> {
    SEALED_CATALOG.1.get(skill_id).cloned()
}

pub fn op_catalog_meta(_payload: &Value) -> StudioResult<Value> {
    Ok(json!({
        "CAT_DOCS": CAT_DOCS,
        "CAT_CODE": CAT_CODE,
        "CAT_CREATIVE": CAT_CREATIVE,
        "CAT_INFRA": CAT_INFRA,
        "CAT_PRODUCTIVITY": CAT_PRODUCTIVITY,
        "CAT_RESEARCH": CAT_RESEARCH,
        "CAT_OTHER": CAT_OTHER,
        "CATEGORIES": CATEGORIES,
        "_HYPERFRAMES_SKILLS_PREFIX": HYPERFRAMES_SKILLS_PREFIX,
        "_HYPERFRAMES_ZIP": HYPERFRAMES_ZIP,
        "CATALOG": get_catalog(),
    }))
}

pub fn op_catalog_list(_payload: &Value) -> StudioResult<Value> {
    Ok(Value::Array(get_catalog()))
}

pub fn op_catalog_get(payload: &Value) -> StudioResult<Value> {
    let skill_id = opt_str(payload, "skill_id").unwrap_or("");
    Ok(get_catalog_entry(skill_id).unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_catalog_sealed_entries() {
        let entries = get_catalog();
        assert_eq!(entries.len(), 15);
        for entry in &entries {
            let rev = entry["source_revision"].as_str().unwrap();
            let url = entry["download_url"].as_str().unwrap();
            let sha = entry["content_sha256"].as_str().unwrap();
            assert!(url.contains(rev));
            assert_eq!(sha.len(), 64);
        }
        let motion = get_catalog_entry("hyperframes-motion").unwrap();
        assert_eq!(motion["installable"], Value::Bool(false));
        assert!(motion["unavailable_reason"]
            .as_str()
            .unwrap()
            .contains("25 MiB"));
        assert!(get_catalog_entry("flyai").is_some());
        assert!(get_catalog_entry("missing").is_none());
    }
}
