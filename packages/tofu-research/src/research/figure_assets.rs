//! Pure-domain visual asset contracts for hybrid paper figures.
//!
//! Top-venue figures pair crisp vector typography / math / connectors with real
//! visual material (domain photos, UI captures, expressive icons, custom
//! illustrations). This module owns the provenance manifest, deterministic
//! search-query planning, prompt catalog formatting, and placeholder validation.
//! Network fetching, decoding, and base64 inlining live in `tofu-core-rs`.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};

pub const FIGURE_VISUAL_ASSET_MANIFEST_SCHEMA: &str = "tofu.paper.figure-assets/v1";

/// One validated visual asset available for embedding in a figure.
///
/// Figures reference the asset through `{{ASSET:<path>}}` (the path is the
/// workspace-relative `path` below). The renderer inlines the bytes as a
/// self-contained `data:` URI only when the token is present in the source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FigureVisualAsset {
    /// Stable short id within one asset manifest (`a1`, `a2`, ...).
    pub id: String,
    /// Workspace-relative path of the stored asset (safe ASCII, no spaces).
    pub path: String,
    /// `"icon_svg" | "web_image" | "generated_illustration" | "local_image"`
    pub kind: String,
    /// `"image/svg+xml" | "image/png" | "image/jpeg"`
    pub mime: String,
    /// `"iconify" | "openverse" | "t2i" | "local" | "url"`
    pub source: String,
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub width_px: Option<u32>,
    #[serde(default)]
    pub height_px: Option<u32>,
    /// Lowercase hex SHA-256 of the exact stored bytes.
    pub sha256: String,
    /// Short human description used by vision/text designers as alt intent.
    pub alt: String,
}

impl FigureVisualAsset {
    pub fn placeholder(&self) -> String {
        asset_placeholder_for_path(&self.path)
    }
}

/// Manifest persisted beside the asset files (`manifest.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FigureVisualAssetManifest {
    pub schema: String,
    #[serde(default)]
    pub queries: Vec<String>,
    #[serde(default)]
    pub assets: Vec<FigureVisualAsset>,
    #[serde(default)]
    pub notes: Vec<String>,
}

impl Default for FigureVisualAssetManifest {
    fn default() -> Self {
        Self {
            schema: FIGURE_VISUAL_ASSET_MANIFEST_SCHEMA.to_string(),
            queries: Vec::new(),
            assets: Vec::new(),
            notes: Vec::new(),
        }
    }
}

/// Format the exact placeholder syntax used by the renderer.
pub fn asset_placeholder_for_path(path: &str) -> String {
    format!("{{{{ASSET:{path}}}}}")
}

const FACTOR_STOPWORDS: &[&str] = &[
    "about",
    "above",
    "across",
    "after",
    "again",
    "against",
    "all",
    "also",
    "among",
    "and",
    "any",
    "are",
    "because",
    "been",
    "before",
    "being",
    "below",
    "between",
    "both",
    "but",
    "can",
    "could",
    "did",
    "does",
    "doing",
    "down",
    "during",
    "each",
    "few",
    "for",
    "from",
    "further",
    "had",
    "has",
    "have",
    "having",
    "here",
    "how",
    "into",
    "its",
    "itself",
    "just",
    "more",
    "most",
    "must",
    "not",
    "now",
    "off",
    "once",
    "only",
    "other",
    "our",
    "ours",
    "out",
    "over",
    "own",
    "paper",
    "same",
    "should",
    "some",
    "such",
    "than",
    "that",
    "the",
    "their",
    "theirs",
    "them",
    "then",
    "there",
    "these",
    "they",
    "this",
    "those",
    "through",
    "too",
    "under",
    "until",
    "very",
    "was",
    "were",
    "what",
    "when",
    "where",
    "which",
    "while",
    "who",
    "will",
    "with",
    "would",
    "your",
    "yours",
    "figure",
    "figures",
    "fig",
    "method",
    "methods",
    "approach",
    "approaches",
    "model",
    "models",
    "result",
    "results",
    "using",
    "used",
    "use",
    "propose",
    "proposed",
    "proposes",
    "based",
    "section",
    "table",
    "data",
    "example",
    "examples",
    "work",
    "works",
    "show",
    "shows",
    "given",
    "within",
    "without",
    "ours",
];

fn category_seed_queries(category: &str) -> &'static [&'static str] {
    match category {
        "problem_story" => &["science", "research", "puzzle", "human"],
        "method_architecture" => &["neural network", "database", "server", "layers"],
        "mechanism_explainer" => &["gears", "checklist", "magnifying glass", "diagram"],
        "result_chart" => &["chart", "graph", "analytics"],
        "teaser" => &["technology", "innovation", "research"],
        "taxonomy" => &["tree", "hierarchy", "categories"],
        "case_study" => &["document", "analysis", "example"],
        "data_pipeline" => &["data pipeline", "database", "workflow", "server"],
        _ => &["research", "science", "technology"],
    }
}

/// Plan deterministic, de-duplicated visual-asset search queries.
///
/// Explicit caller queries (`args.asset_queries`) win. Otherwise significant
/// terms are ranked by frequency (brief weighted above manuscript excerpt) and
/// combined with category seed queries so asset discovery never depends on a
/// second LLM call.
pub fn plan_visual_asset_queries(
    brief: &str,
    category: &str,
    manuscript_excerpt: &str,
    explicit: &[String],
) -> Vec<String> {
    let cleaned_explicit: Vec<String> = explicit
        .iter()
        .map(|q| q.trim().to_string())
        .filter(|q| !q.is_empty())
        .collect();
    if !cleaned_explicit.is_empty() {
        return dedupe_queries(cleaned_explicit);
    }

    let mut scores: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    let mut add_tokens = |text: &str, weight: u32| {
        for raw in text.split(|c: char| !c.is_ascii_alphanumeric()) {
            let token = raw.trim().to_ascii_lowercase();
            if token.len() < 3 || token.len() > 24 {
                continue;
            }
            if token.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            if FACTOR_STOPWORDS.contains(&token.as_str()) {
                continue;
            }
            *scores.entry(token).or_insert(0) += weight;
        }
    };
    add_tokens(brief, 3);
    let excerpt_tail: String = manuscript_excerpt.chars().take(6000).collect();
    add_tokens(&excerpt_tail, 1);

    let mut ranked: Vec<(String, u32)> = scores.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut out = Vec::new();
    for (term, _) in ranked.into_iter().take(5) {
        out.push(term);
    }
    for seed in category_seed_queries(&normalize_asset_category(category)) {
        out.push((*seed).to_string());
    }
    dedupe_queries(out)
}

fn normalize_asset_category(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace(['-', ' '], "_")
}

fn dedupe_queries(items: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for item in items {
        let normalized = item.split_whitespace().collect::<Vec<_>>().join(" ");
        let key = normalized.to_ascii_lowercase();
        if key.is_empty() || !seen.insert(key) {
            continue;
        }
        out.push(normalized);
        if out.len() >= 8 {
            break;
        }
    }
    out
}

/// Shared prompt contract describing how a designer embeds pre-fetched assets.
pub const VISUAL_ASSET_PROMPT_CONTRACT: &str = "\
VISUAL ASSETS (stored in this workspace; check required attribution and rights in the manifest):\n\
- Embed an asset with the exact placeholder `{{ASSET:<path>}}` inside an HTML `<img>` or SVG `<image>`: \
`<img src=\"{{ASSET:path}}\" style=\"width:34px;height:34px;object-fit:contain\" alt=\"...\">` \
or `<image href=\"{{ASSET:path}}\" width=\"34\" height=\"34\"/>`. Avoid CSS backgrounds: they cannot be exported as editable pictures.\n\
- The renderer replaces every valid placeholder with a self-contained inline image; you MUST NOT copy absolute paths, \
invent other paths, or use `http://`/`https://` URLs. Unknown `{{ASSET:...}}` placeholders fail deterministic QA.\n\
- Use assets intentionally as visual material where they sharpen comprehension (anchoring a concrete domain object, \
illustrative icon, worked-example thumbnail, or concept plate) — top CCF-A figures mix crisp vector labels/arrows \
with real visual material instead of filling every panel with featureless boxes. Do NOT turn the figure into a photo \
collage and do NOT place text inside raster images: all labels, math, and numbers remain live vector text.\n\
- A labeled Visual Asset Contact Sheet image (when attached) shows thumbnails a1..aN matching the catalog ids; pick \
only assets whose thumbnail genuinely matches the paper concept, and embed their exact `{{ASSET:<path>}}` path — \
never embed the contact sheet itself.\n";

/// Format the text catalog of available assets injected into Stage 1–3 prompts.
pub fn format_visual_asset_catalog(assets: &[FigureVisualAsset]) -> String {
    if assets.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    out.push_str(VISUAL_ASSET_PROMPT_CONTRACT);
    out.push_str("\nAvailable assets:\n");
    for asset in assets {
        let dims = match (asset.width_px, asset.height_px) {
            (Some(w), Some(h)) => format!("{w}x{h}"),
            _ => "size-flexible".to_string(),
        };
        let title = asset
            .title
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(asset.alt.as_str());
        let license = asset
            .license
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| format!(", {s}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "- {}: `{}` — [{}, {}] \"{}\" (source: {}{})\n",
            asset.id,
            asset.placeholder(),
            asset.kind,
            dims,
            title,
            asset.source,
            license,
        ));
    }
    out
}

/// Deterministically validate all `{{ASSET:...}}` placeholders against the manifest.
pub fn validate_visual_asset_references(source: &str, assets: &[FigureVisualAsset]) -> Vec<String> {
    if !source.contains("{{ASSET:") {
        return Vec::new();
    }
    let known: std::collections::BTreeSet<&str> = assets.iter().map(|a| a.path.as_str()).collect();
    let mut issues = Vec::new();
    let mut rest = source;
    while let Some(start) = rest.find("{{ASSET:") {
        let after = &rest[start + "{{ASSET:".len()..];
        let Some(end) = after.find("}}") else {
            issues.push("unterminated {{ASSET:...}} placeholder".to_string());
            break;
        };
        let raw_path = after[..end].trim();
        if raw_path.is_empty() {
            issues.push("empty {{ASSET:}} placeholder".to_string());
        } else if raw_path.contains("..") || raw_path.starts_with('/') || raw_path.contains('\\') {
            issues.push(format!("unsafe {{ASSET:{raw_path}}} path"));
        } else if !known.contains(raw_path) {
            issues.push(format!(
                "unknown visual asset placeholder {{{{ASSET:{raw_path}}}}} (not in asset manifest)"
            ));
        }
        rest = &after[end + 2..];
    }
    issues
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_asset() -> FigureVisualAsset {
        FigureVisualAsset {
            id: "a1".into(),
            path: ".tofu/figure_assets/fig_a/a1.svg".into(),
            kind: "icon_svg".into(),
            mime: "image/svg+xml".into(),
            source: "iconify".into(),
            source_url: None,
            title: Some("robot".into()),
            author: None,
            license: Some("iconify:noto".into()),
            query: Some("robot".into()),
            width_px: Some(128),
            height_px: Some(128),
            sha256: "abc".into(),
            alt: "robot icon".into(),
        }
    }

    #[test]
    fn query_plan_uses_explicit_queries_and_dedupes() {
        let q = plan_visual_asset_queries(
            "retrieval augmented generation",
            "method_architecture",
            "",
            &[
                "  robot arm ".to_string(),
                "robot arm".to_string(),
                "database".to_string(),
            ],
        );
        assert_eq!(q, vec!["robot arm".to_string(), "database".to_string()]);
    }

    #[test]
    fn query_plan_extracts_frequent_terms_and_category_seeds() {
        let q = plan_visual_asset_queries(
            "A retrieval system matches retrieved evidence against calibrated retrieval scores",
            "method_architecture",
            "The retrieval evidence verifier compares boundary estimates.",
            &[],
        );
        assert!(q.contains(&"retrieval".to_string()), "{q:?}");
        assert!(q.contains(&"evidence".to_string()), "{q:?}");
        assert!(q.iter().any(|s| s.contains("database")), "{q:?}");
        assert!(q.len() <= 8);
        let unique: std::collections::BTreeSet<_> =
            q.iter().map(|s| s.to_ascii_lowercase()).collect();
        assert_eq!(unique.len(), q.len());
    }

    #[test]
    fn catalog_contains_placeholder_contract_and_asset_line() {
        let catalog = format_visual_asset_catalog(&[sample_asset()]);
        assert!(catalog.contains("{{ASSET:.tofu/figure_assets/fig_a/a1.svg}}"));
        assert!(catalog.contains("a1: `{{ASSET:"));
        assert!(catalog.contains("icon_svg"));
        assert!(catalog.contains("iconify"));
        assert!(catalog.contains("do NOT place text inside raster images"));
        assert!(format_visual_asset_catalog(&[]).is_empty());
    }

    #[test]
    fn reference_validation_flags_unknown_and_unsafe_paths() {
        let assets = vec![sample_asset()];
        assert!(validate_visual_asset_references(
            "<img src=\"{{ASSET:.tofu/figure_assets/fig_a/a1.svg}}\">",
            &assets
        )
        .is_empty());
        let issues = validate_visual_asset_references(
            "{{ASSET:missing.png}} {{ASSET:../secret.png}}",
            &assets,
        );
        assert_eq!(issues.len(), 2, "{issues:?}");
        assert!(issues[0].contains("unknown visual asset"));
        assert!(issues[1].contains("unsafe"));
    }

    #[test]
    fn manifest_roundtrips_json() {
        let manifest = FigureVisualAssetManifest {
            schema: FIGURE_VISUAL_ASSET_MANIFEST_SCHEMA.to_string(),
            queries: vec!["robot".into()],
            assets: vec![sample_asset()],
            notes: vec![],
        };
        let value = serde_json::to_value(&manifest).unwrap();
        let back: FigureVisualAssetManifest = serde_json::from_value(value).unwrap();
        assert_eq!(back, manifest);
    }
}
