//! Headless High-Performance Flat-Vector Scientific Icon & Diagram Composition Platform.
//!
//! Eliminates both blurry AI-generated clipart AND tedious manual SVG boilerplate by providing:
//! 1. A curated, zero-dependency, 44-glyph 24x24 duotone flat-vector icon library
//!    (Flaticon/Lucide/BioRender editorial aesthetic, recolorable via semantic tones).
//! 2. Sub-millisecond `{{ICON:name[:tone][:size_px]}}` template expansion for `render_html`/`render_svg`.
//! 3. A typed declarative multi-panel `DiagramSpec` scene-graph compiler (`compile_diagram_html`)
//!    supporting icon cards, horizontal flow chains, decision branch routers, hardware/byte
//!    bit registers, LaTeX-styled equation cards, KPI pills, and embedded pure-vector SVG
//!    mini bar/curve charts — ready for deterministic Headless Chromium -> vector PDF export.

#![forbid(unsafe_code)]

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

/// One curated 24x24 flat-vector duotone scientific/ML icon.
#[derive(Debug, Clone, Copy)]
pub struct FlatIcon {
    pub id: &'static str,
    pub category: &'static str,
    pub aliases: &'static [&'static str],
    pub tags: &'static [&'static str],
    /// SVG inner elements authored on `viewBox="0 0 24 24"`, using `{{STROKE}}` and `{{FILL}}`.
    pub svg_inner: &'static str,
}

/// Semantic editorial tone (harmonized with ICML/NeurIPS/ACL Best Paper palettes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagramTone {
    #[default]
    Neutral,
    Cobalt,
    Teal,
    Crimson,
    Amber,
    Violet,
}

impl DiagramTone {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cobalt" | "blue" | "info" | "primary" => Self::Cobalt,
            "teal" | "green" | "ours" | "success" | "emerald" => Self::Teal,
            "crimson" | "red" | "fail" | "error" | "danger" => Self::Crimson,
            "amber" | "orange" | "warn" | "warning" | "gate" => Self::Amber,
            "violet" | "purple" | "accent" => Self::Violet,
            _ => Self::Neutral,
        }
    }

    /// `(stroke_hex, duotone_fill_hex, card_bg_hex, card_border_hex, header_text_hex, badge_bg_hex)`
    /// Restrained top-venue scholarly editorial palette (Nature / Distill / ICML Best Paper style):
    /// crisp pure-white `#FFFFFF` node surfaces with neutral hairlines and thin accent rules —
    /// NEVER Tailwind pastel-tinted card mosaics (`#EFF6FF`/`#FEF2F2`/`#FFFBEB`).
    pub const fn palette(
        self,
    ) -> (
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
    ) {
        match self {
            Self::Neutral => (
                "#334155", "#E2E8F0", "#FFFFFF", "#CBD5E1", "#181C24", "#F1F5F9",
            ),
            Self::Cobalt => (
                "#1D4E6E", "#DCE8F0", "#FFFFFF", "#1D4E6E", "#163A52", "#FFFFFF",
            ),
            Self::Teal => (
                "#1B655E", "#D7EAE7", "#FFFFFF", "#1B655E", "#144B46", "#FFFFFF",
            ),
            Self::Crimson => (
                "#A83E30", "#F0DDD9", "#FFFFFF", "#A83E30", "#7F2D22", "#FFFFFF",
            ),
            Self::Amber => (
                "#8A6520", "#EFE6D2", "#FFFFFF", "#8A6520", "#634815", "#FFFFFF",
            ),
            Self::Violet => (
                "#584E7A", "#E3E0EC", "#FFFFFF", "#584E7A", "#3F3759", "#FFFFFF",
            ),
        }
    }

    pub const fn badge_text(self) -> &'static str {
        match self {
            Self::Neutral => "#334155",
            Self::Cobalt => "#1D4E6E",
            Self::Teal => "#1B655E",
            Self::Crimson => "#A83E30",
            Self::Amber => "#8A6520",
            Self::Violet => "#584E7A",
        }
    }
}

/// Curated 44-glyph 24x24 flat-vector duotone icon catalog for top-venue ML/NLP/Systems diagrams.
pub const FLAT_ICONS: &[FlatIcon] = &[
    // --- Agents & Models ---
    FlatIcon {
        id: "agent",
        category: "agents",
        aliases: &["robot", "bot", "policy"],
        tags: &["agent", "robot", "llm", "policy", "autonomous"],
        svg_inner: r#"<rect x="4" y="7" width="16" height="12" rx="3" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7"/><line x1="12" y1="3" x2="12" y2="7" stroke="{{STROKE}}" stroke-width="1.7" stroke-linecap="round"/><circle cx="12" cy="2.5" r="1.2" fill="{{STROKE}}"/><circle cx="9.2" cy="12.5" r="1.3" fill="{{STROKE}}"/><circle cx="14.8" cy="12.5" r="1.3" fill="{{STROKE}}"/><path d="M9.5 16h5" stroke="{{STROKE}}" stroke-width="1.6" stroke-linecap="round"/>"#,
    },
    FlatIcon {
        id: "llm",
        category: "agents",
        aliases: &["model", "transformer", "cube"],
        tags: &["llm", "model", "transformer", "weights", "neural"],
        svg_inner: r#"<path d="M12 3l8 4.5v9L12 21l-8-4.5v-9L12 3z" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7" stroke-linejoin="round"/><path d="M12 12l8-4.5M12 12v9M12 12L4 7.5" stroke="{{STROKE}}" stroke-width="1.6" stroke-linejoin="round"/>"#,
    },
    FlatIcon {
        id: "brain",
        category: "agents",
        aliases: &["reasoning", "think"],
        tags: &["brain", "reasoning", "cognition", "intelligence"],
        svg_inner: r#"<path d="M9.5 4a3.5 3.5 0 0 0-3.2 4.9A3.5 3.5 0 0 0 6 15.5 3.5 3.5 0 0 0 11 19V5.5A2 2 0 0 0 9.5 4z" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6" stroke-linejoin="round"/><path d="M14.5 4a3.5 3.5 0 0 1 3.2 4.9A3.5 3.5 0 0 1 18 15.5 3.5 3.5 0 0 1 13 19V5.5A2 2 0 0 1 14.5 4z" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6" stroke-linejoin="round"/>"#,
    },
    FlatIcon {
        id: "network",
        category: "agents",
        aliases: &["mlp", "neural", "nodes"],
        tags: &["neural", "mlp", "network", "layers", "weights"],
        svg_inner: r#"<path d="M6.5 7l11 0M6.5 7l11 10M6.5 17l11-10M6.5 17l11 0" stroke="{{STROKE}}" stroke-width="1.4"/><circle cx="5.5" cy="7" r="2.3" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6"/><circle cx="5.5" cy="17" r="2.3" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6"/><circle cx="18.5" cy="7" r="2.3" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6"/><circle cx="18.5" cy="17" r="2.3" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6"/>"#,
    },
    FlatIcon {
        id: "user",
        category: "agents",
        aliases: &["human", "reviewer", "query"],
        tags: &["user", "human", "person", "prompt"],
        svg_inner: r#"<circle cx="12" cy="8" r="3.6" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7"/><path d="M5 19.5c0-3.3 3.1-5.5 7-5.5s7 2.2 7 5.5" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7" stroke-linecap="round"/>"#,
    },
    FlatIcon {
        id: "workers",
        category: "agents",
        aliases: &["team", "multiagent", "swarm"],
        tags: &["workers", "multi-agent", "delegation", "parallel", "team"],
        svg_inner: r#"<circle cx="9" cy="8.5" r="2.8" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6"/><path d="M3.8 18.5c0-2.6 2.3-4.3 5.2-4.3s5.2 1.7 5.2 4.3" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6" stroke-linecap="round"/><circle cx="16.5" cy="9.5" r="2.2" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.5"/><path d="M14.5 18.5h5.8c0-2.1-1.6-3.6-3.8-3.6-.8 0-1.5.2-2 .5" stroke="{{STROKE}}" stroke-width="1.5" stroke-linecap="round"/>"#,
    },
    FlatIcon {
        id: "referee",
        category: "agents",
        aliases: &["judge", "evaluator", "scale_judge"],
        tags: &["referee", "judge", "counterfactual", "eval", "reward"],
        svg_inner: r#"<line x1="12" y1="4" x2="12" y2="20" stroke="{{STROKE}}" stroke-width="1.7" stroke-linecap="round"/><line x1="5" y1="7" x2="19" y2="7" stroke="{{STROKE}}" stroke-width="1.7" stroke-linecap="round"/><path d="M5 7l-2.2 6h4.4L5 7zM19 7l-2.2 6h4.4L19 7z" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.5" stroke-linejoin="round"/><line x1="8" y1="20" x2="16" y2="20" stroke="{{STROKE}}" stroke-width="1.7" stroke-linecap="round"/>"#,
    },
    // --- Control, Gates & Safety ---
    FlatIcon {
        id: "lock",
        category: "control",
        aliases: &["frozen", "stop_grad", "padlock"],
        tags: &["lock", "frozen", "immutable", "stop-gradient", "referee"],
        svg_inner: r#"<rect x="5" y="10.5" width="14" height="10" rx="2.5" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7"/><path d="M8 10.5V7.5a4 4 0 0 1 8 0v3" fill="none" stroke="{{STROKE}}" stroke-width="1.7" stroke-linecap="round"/><circle cx="12" cy="15.5" r="1.4" fill="{{STROKE}}"/>"#,
    },
    FlatIcon {
        id: "unlock",
        category: "control",
        aliases: &["drift", "mutable"],
        tags: &["unlock", "drift", "unfrozen", "mutable"],
        svg_inner: r#"<rect x="5" y="10.5" width="14" height="10" rx="2.5" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7"/><path d="M8 10.5V7.5a4 4 0 0 1 7.6-1.6" fill="none" stroke="{{STROKE}}" stroke-width="1.7" stroke-linecap="round"/><circle cx="12" cy="15.5" r="1.4" fill="{{STROKE}}"/>"#,
    },
    FlatIcon {
        id: "shield_check",
        category: "control",
        aliases: &["gate", "verify", "guard", "commit_gate"],
        tags: &["shield", "gate", "verify", "commit", "safety", "check"],
        svg_inner: r#"<path d="M12 3l7 3v5.5c0 4.5-3 7.8-7 9.5-4-1.7-7-5-7-9.5V6l7-3z" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7" stroke-linejoin="round"/><path d="M8.8 12.2l2.2 2.2 4.4-4.4" fill="none" stroke="{{STROKE}}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
    },
    FlatIcon {
        id: "filter_gate",
        category: "control",
        aliases: &["filter", "prune", "ceiling"],
        tags: &["filter", "prune", "threshold", "gate", "zipf"],
        svg_inner: r#"<path d="M3.5 5h17l-6.5 7.4V19l-4-2v-4.6L3.5 5z" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7" stroke-linejoin="round"/>"#,
    },
    FlatIcon {
        id: "router",
        category: "control",
        aliases: &["branch", "fork", "switch", "split"],
        tags: &["router", "branch", "adaptive", "conditional", "fork"],
        svg_inner: r#"<path d="M4 12h6m0 0l4.5-5.5H19m-9 5.5l4.5 5.5H19" fill="none" stroke="{{STROKE}}" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/><path d="M16.5 4.2L19.5 6.5l-3 2.3M16.5 15.2l3 2.3-3 2.3" fill="none" stroke="{{STROKE}}" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/><circle cx="9.5" cy="12" r="2.2" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6"/>"#,
    },
    FlatIcon {
        id: "halt",
        category: "control",
        aliases: &["stop", "abstain", "pause"],
        tags: &["halt", "stop", "abstain", "early-exit", "sufficiency"],
        svg_inner: r#"<polygon points="8,3 16,3 21,8 21,16 16,21 8,21 3,16 3,8" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7" stroke-linejoin="round"/><line x1="9.5" y1="8.5" x2="9.5" y2="15.5" stroke="{{STROKE}}" stroke-width="2.0" stroke-linecap="round"/><line x1="14.5" y1="8.5" x2="14.5" y2="15.5" stroke="{{STROKE}}" stroke-width="2.0" stroke-linecap="round"/>"#,
    },
    FlatIcon {
        id: "warn",
        category: "control",
        aliases: &["alert", "hazard", "collapse"],
        tags: &["warning", "alert", "collapse", "failure", "risk"],
        svg_inner: r#"<path d="M12 3.5L21 19.5H3L12 3.5z" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7" stroke-linejoin="round"/><line x1="12" y1="9.5" x2="12" y2="14" stroke="{{STROKE}}" stroke-width="1.9" stroke-linecap="round"/><circle cx="12" cy="17" r="1.1" fill="{{STROKE}}"/>"#,
    },
    FlatIcon {
        id: "fail",
        category: "control",
        aliases: &["x_fail", "reject", "error"],
        tags: &["fail", "error", "reject", "wrong", "miss"],
        svg_inner: r#"<circle cx="12" cy="12" r="8.8" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7"/><path d="M9 9l6 6M15 9l-6 6" stroke="{{STROKE}}" stroke-width="1.8" stroke-linecap="round"/>"#,
    },
    FlatIcon {
        id: "pass",
        category: "control",
        aliases: &["check", "accept", "ok"],
        tags: &["pass", "check", "verified", "accept", "success"],
        svg_inner: r#"<circle cx="12" cy="12" r="8.8" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7"/><path d="M8.5 12.3l2.4 2.4 4.8-4.8" fill="none" stroke="{{STROKE}}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
    },
    FlatIcon {
        id: "repair",
        category: "control",
        aliases: &["wrench", "heal", "fix"],
        tags: &["repair", "heal", "self-heal", "retry", "fix"],
        svg_inner: r#"<path d="M14.7 6.3a4 4 0 0 0-5.4 5.4l-5.3 5.3a1.8 1.8 0 0 0 2.6 2.6l5.3-5.3a4 4 0 0 0 5.4-5.4l-2.3 2.3-2.6-2.6 2.3-2.3z" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6" stroke-linejoin="round"/>"#,
    },
    // --- Data, Memory & Hardware ---
    FlatIcon {
        id: "database",
        category: "data",
        aliases: &["cold_store", "store", "index"],
        tags: &["database", "storage", "index", "cold-store", "corpus"],
        svg_inner: r#"<ellipse cx="12" cy="6" rx="7.5" ry="2.8" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7"/><path d="M4.5 6v12c0 1.5 3.4 2.8 7.5 2.8s7.5-1.3 7.5-2.8V6" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7"/><path d="M4.5 12c0 1.5 3.4 2.8 7.5 2.8s7.5-1.3 7.5-2.8" fill="none" stroke="{{STROKE}}" stroke-width="1.5"/>"#,
    },
    FlatIcon {
        id: "document",
        category: "data",
        aliases: &["doc", "file", "page"],
        tags: &["document", "article", "wiki", "text", "page"],
        svg_inner: r#"<path d="M6 3.5h8l4.5 4.5v12.5a1 1 0 0 1-1 1H6a1 1 0 0 1-1-1v-16a1 1 0 0 1 1-1z" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7" stroke-linejoin="round"/><path d="M14 3.5V8h4.5M8.5 12h7M8.5 15.5h5" fill="none" stroke="{{STROKE}}" stroke-width="1.5" stroke-linecap="round"/>"#,
    },
    FlatIcon {
        id: "corpus",
        category: "data",
        aliases: &["docs", "library", "dataset"],
        tags: &["corpus", "documents", "dataset", "multi-domain", "pool"],
        svg_inner: r#"<rect x="4" y="6" width="11" height="14" rx="1.8" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6"/><path d="M8.5 6V4.5A1.5 1.5 0 0 1 10 3h8.5A1.5 1.5 0 0 1 20 4.5v12A1.5 1.5 0 0 1 18.5 18H15" fill="none" stroke="{{STROKE}}" stroke-width="1.6"/><line x1="7" y1="11" x2="12" y2="11" stroke="{{STROKE}}" stroke-width="1.5" stroke-linecap="round"/><line x1="7" y1="14.5" x2="11" y2="14.5" stroke="{{STROKE}}" stroke-width="1.5" stroke-linecap="round"/>"#,
    },
    FlatIcon {
        id: "search",
        category: "data",
        aliases: &["retrieve", "lens", "lookup"],
        tags: &["search", "retrieval", "lookup", "query", "rag"],
        svg_inner: r#"<circle cx="10.5" cy="10.5" r="6" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.8"/><line x1="15" y1="15" x2="20" y2="20" stroke="{{STROKE}}" stroke-width="2.0" stroke-linecap="round"/>"#,
    },
    FlatIcon {
        id: "memory",
        category: "hardware",
        aliases: &["ram", "cache", "bytes"],
        tags: &["memory", "ram", "bytes", "sub-kb", "cache"],
        svg_inner: r#"<rect x="3.5" y="7" width="17" height="10" rx="2" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7"/><rect x="7" y="10" width="3" height="4" rx="0.6" fill="{{STROKE}}"/><rect x="14" y="10" width="3" height="4" rx="0.6" fill="{{STROKE}}"/><path d="M7 17v2.5M12 17v2.5M17 17v2.5M7 4.5V7M12 4.5V7M17 4.5V7" stroke="{{STROKE}}" stroke-width="1.5" stroke-linecap="round"/>"#,
    },
    FlatIcon {
        id: "cpu",
        category: "hardware",
        aliases: &["chip", "gpu", "hardware"],
        tags: &["cpu", "gpu", "chip", "bf16", "hardware", "precision"],
        svg_inner: r#"<rect x="6" y="6" width="12" height="12" rx="2" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7"/><rect x="9.5" y="9.5" width="5" height="5" rx="0.8" fill="{{STROKE}}"/><path d="M9 3v3M15 3v3M9 18v3M15 18v3M3 9h3M3 15h3M18 9h3M18 15h3" stroke="{{STROKE}}" stroke-width="1.5" stroke-linecap="round"/>"#,
    },
    FlatIcon {
        id: "bits",
        category: "hardware",
        aliases: &["register", "binary", "ulp", "bf16"],
        tags: &["bits", "bf16", "fp32", "ulp", "mantissa", "quantization"],
        svg_inner: r#"<rect x="3" y="6.5" width="18" height="11" rx="2" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7"/><line x1="9" y1="6.5" x2="9" y2="17.5" stroke="{{STROKE}}" stroke-width="1.4"/><line x1="15" y1="6.5" x2="15" y2="17.5" stroke="{{STROKE}}" stroke-width="1.4"/><circle cx="6" cy="12" r="1.2" fill="{{STROKE}}"/><line x1="12" y1="10.2" x2="12" y2="13.8" stroke="{{STROKE}}" stroke-width="1.6" stroke-linecap="round"/><circle cx="18" cy="12" r="1.2" fill="{{STROKE}}"/>"#,
    },
    FlatIcon {
        id: "compress",
        category: "data",
        aliases: &["compact", "shrink"],
        tags: &["compress", "compact", "sub-kb", "pruning"],
        svg_inner: r#"<path d="M4 12h6m0 0l-2.5-2.5M10 12l-2.5 2.5M20 12h-6m0 0l2.5-2.5M14 12l2.5 2.5" fill="none" stroke="{{STROKE}}" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/><rect x="10.5" y="5" width="3" height="14" rx="1" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.5"/>"#,
    },
    FlatIcon {
        id: "book",
        category: "data",
        aliases: &["survey", "literature", "wiki"],
        tags: &["book", "wikipedia", "knowledge", "survey"],
        svg_inner: r#"<path d="M3.5 5.5A2.5 2.5 0 0 1 6 4h5.5v15.5H6a2.5 2.5 0 0 0-2.5 1.5V5.5zM20.5 5.5A2.5 2.5 0 0 0 18 4h-5.5v15.5H18a2.5 2.5 0 0 1 2.5 1.5V5.5z" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6" stroke-linejoin="round"/>"#,
    },
    // --- Graphs, Math & Optimization ---
    FlatIcon {
        id: "dag",
        category: "graphs",
        aliases: &["graph", "foata", "dependency"],
        tags: &["dag", "graph", "dependency", "foata", "schedule", "layers"],
        svg_inner: r#"<path d="M7.5 7l8.5 4.5M7.5 17l8.5-4.5" stroke="{{STROKE}}" stroke-width="1.6"/><circle cx="5.5" cy="6.5" r="2.5" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6"/><circle cx="5.5" cy="17.5" r="2.5" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6"/><circle cx="18.5" cy="12" r="2.8" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7"/>"#,
    },
    FlatIcon {
        id: "code_ast",
        category: "graphs",
        aliases: &["ast", "code", "modules"],
        tags: &["code", "ast", "coupling", "modules", "program"],
        svg_inner: r#"<path d="M8.5 8L4 12l4.5 4M15.5 8L20 12l-4.5 4M13.5 5.5l-3 13" fill="none" stroke="{{STROKE}}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
    },
    FlatIcon {
        id: "gradient",
        category: "math",
        aliases: &["vector", "arrow_ne", "nabla"],
        tags: &["gradient", "vector", "cosine", "optimization", "mirror"],
        svg_inner: r#"<path d="M4.5 19.5h15M4.5 19.5V4.5" stroke="{{STROKE}}" stroke-width="1.6" stroke-linecap="round"/><path d="M4.5 19.5L16.5 7.5M11.5 7.5h5v5" fill="none" stroke="{{STROKE}}" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/><path d="M4.5 19.5L14 16.5" stroke="{{STROKE}}" stroke-width="1.5" stroke-dasharray="2 2"/>"#,
    },
    FlatIcon {
        id: "loop",
        category: "math",
        aliases: &["cycle", "ema", "iterate", "retry"],
        tags: &["loop", "ema", "mirror", "retry", "feedback", "online"],
        svg_inner: r#"<path d="M18.5 9A7 7 0 0 0 6.2 7.2L4.5 9M4.5 5v4h4M5.5 15a7 7 0 0 0 12.3 1.8l1.7-1.8M19.5 19v-4h-4" fill="none" stroke="{{STROKE}}" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/>"#,
    },
    FlatIcon {
        id: "sliders",
        category: "math",
        aliases: &["mix", "weights", "simplex", "allocate"],
        tags: &[
            "weights",
            "mixing",
            "allocation",
            "simplex",
            "hyperparameter",
        ],
        svg_inner: r#"<line x1="4" y1="7" x2="20" y2="7" stroke="{{STROKE}}" stroke-width="1.6" stroke-linecap="round"/><circle cx="9" cy="7" r="2.2" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6"/><line x1="4" y1="12" x2="20" y2="12" stroke="{{STROKE}}" stroke-width="1.6" stroke-linecap="round"/><circle cx="15.5" cy="12" r="2.2" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6"/><line x1="4" y1="17" x2="20" y2="17" stroke="{{STROKE}}" stroke-width="1.6" stroke-linecap="round"/><circle cx="11" cy="17" r="2.2" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6"/>"#,
    },
    FlatIcon {
        id: "target",
        category: "math",
        aliases: &["optimal", "goal", "pareto"],
        tags: &["target", "optimal", "pareto", "accuracy", "precision"],
        svg_inner: r##"<circle cx="12" cy="12" r="8.5" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6"/><circle cx="12" cy="12" r="4.8" fill="#FFFFFF" stroke="{{STROKE}}" stroke-width="1.5"/><circle cx="12" cy="12" r="1.8" fill="{{STROKE}}"/>"##,
    },
    FlatIcon {
        id: "lightning",
        category: "metrics",
        aliases: &["fast", "speed", "throughput"],
        tags: &["speed", "fast", "speedup", "efficient", "latency"],
        svg_inner: r#"<path d="M13 3L5.5 13.5h5.5L10.5 21l8-10.5H13V3z" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7" stroke-linejoin="round"/>"#,
    },
    FlatIcon {
        id: "clock",
        category: "metrics",
        aliases: &["latency", "time", "rounds"],
        tags: &["clock", "latency", "wall-clock", "rounds", "time"],
        svg_inner: r#"<circle cx="12" cy="12" r="8.5" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7"/><path d="M12 7.5V12l3.2 2" fill="none" stroke="{{STROKE}}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
    },
    FlatIcon {
        id: "bar_chart",
        category: "metrics",
        aliases: &["chart", "results", "benchmark"],
        tags: &["bar", "chart", "benchmark", "empirical", "payoff"],
        svg_inner: r#"<rect x="4" y="12" width="4" height="8" rx="1" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6"/><rect x="10" y="8" width="4" height="12" rx="1" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6"/><rect x="16" y="4" width="4" height="16" rx="1" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6"/>"#,
    },
    FlatIcon {
        id: "line_chart",
        category: "metrics",
        aliases: &["curve", "trajectory", "scaling"],
        tags: &["curve", "line", "scaling", "trajectory", "trend"],
        svg_inner: r#"<path d="M4 19.5h16M4 4.5v15" stroke="{{STROKE}}" stroke-width="1.6" stroke-linecap="round"/><path d="M6 16l4-4 3.5 2.5L19 7" fill="none" stroke="{{STROKE}}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/><circle cx="19" cy="7" r="1.6" fill="{{STROKE}}"/>"#,
    },
    FlatIcon {
        id: "layers",
        category: "graphs",
        aliases: &["stack", "foata_layers", "tiers"],
        tags: &["layers", "stack", "foata", "depth", "hierarchy"],
        svg_inner: r#"<path d="M12 4l8.5 4.5L12 13 3.5 8.5 12 4z" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6" stroke-linejoin="round"/><path d="M3.5 12.8L12 17.3l8.5-4.5M3.5 16.5L12 21l8.5-4.5" fill="none" stroke="{{STROKE}}" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>"#,
    },
    FlatIcon {
        id: "sparkle",
        category: "metrics",
        aliases: &["novel", "ours", "star"],
        tags: &["novel", "ours", "highlight", "method"],
        svg_inner: r#"<path d="M12 3l2.2 6.8L21 12l-6.8 2.2L12 21l-2.2-6.8L3 12l6.8-2.2L12 3z" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6" stroke-linejoin="round"/>"#,
    },
    FlatIcon {
        id: "trophy",
        category: "metrics",
        aliases: &["rank1", "best", "winner"],
        tags: &["trophy", "winner", "best", "sota", "rank"],
        svg_inner: r#"<path d="M7 4h10v6a5 5 0 0 1-10 0V4z" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6"/><path d="M7 6H4.5a2 2 0 0 0 0 4H7M17 6h2.5a2 2 0 0 1 0 4H17M12 15v4M8.5 19h7" fill="none" stroke="{{STROKE}}" stroke-width="1.6" stroke-linecap="round"/>"#,
    },
    FlatIcon {
        id: "beaker",
        category: "metrics",
        aliases: &["ablation", "experiment", "lab"],
        tags: &["experiment", "ablation", "science", "controlled"],
        svg_inner: r#"<path d="M9 3h6M10 3v5.5L5 18a1.8 1.8 0 0 0 1.6 2.5h10.8A1.8 1.8 0 0 0 19 18l-5-9.5V3" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/><line x1="7.5" y1="14.5" x2="16.5" y2="14.5" stroke="{{STROKE}}" stroke-width="1.4"/>"#,
    },
    FlatIcon {
        id: "terminal",
        category: "data",
        aliases: &["test", "runtime", "exec"],
        tags: &["terminal", "runtime", "tests", "execution", "verifier"],
        svg_inner: r#"<rect x="3.5" y="4.5" width="17" height="15" rx="2.5" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7"/><path d="M7.5 10l3 2.5-3 2.5M12.5 15h4" fill="none" stroke="{{STROKE}}" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/>"#,
    },
    FlatIcon {
        id: "key_token",
        category: "data",
        aliases: &["key", "hash", "token"],
        tags: &["key", "addressing", "hash", "token", "signature"],
        svg_inner: r#"<circle cx="8" cy="12" r="4" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7"/><path d="M12 12h8.5M17.5 12v3M20 12v2.2" fill="none" stroke="{{STROKE}}" stroke-width="1.7" stroke-linecap="round"/>"#,
    },
    FlatIcon {
        id: "checklist",
        category: "control",
        aliases: &["audit", "verify_list", "spec"],
        tags: &["checklist", "audit", "contract", "spec", "unit-test"],
        svg_inner: r#"<rect x="4.5" y="3.5" width="15" height="17" rx="2" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6"/><path d="M8 9l1.2 1.2L11.5 8M13.5 9.2h3M8 14.5l1.2 1.2 2.3-2.2M13.5 14.7h3" fill="none" stroke="{{STROKE}}" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>"#,
    },
    FlatIcon {
        id: "scale",
        category: "math",
        aliases: &["balance", "tradeoff"],
        tags: &["balance", "tradeoff", "allocation", "pareto"],
        svg_inner: r#"<path d="M12 4v16M6 20h12M4.5 9.5l15-3" stroke="{{STROKE}}" stroke-width="1.7" stroke-linecap="round"/><circle cx="6.5" cy="13.5" r="2.5" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.5"/><circle cx="17.5" cy="10.5" r="2.5" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.5"/>"#,
    },
];

/// Total curated flat-vector icons across core (`FLAT_ICONS`) and extended (`EXTENDED_FLAT_ICONS`) catalogs.
pub fn total_icon_count() -> usize {
    FLAT_ICONS.len() + crate::research::figure_icons_extended::EXTENDED_FLAT_ICONS.len()
}

/// Iterator over all curated flat-vector icons (314 glyphs across 12 ML/NLP/Systems domains).
pub fn all_icons() -> impl Iterator<Item = &'static FlatIcon> {
    FLAT_ICONS
        .iter()
        .chain(crate::research::figure_icons_extended::EXTENDED_FLAT_ICONS.iter())
}

/// Look up an icon by exact ID or alias (case-insensitive).
pub fn find_icon(name: &str) -> Option<&'static FlatIcon> {
    let key = name.trim().to_ascii_lowercase().replace('-', "_");
    all_icons().find(|icon| icon.id == key || icon.aliases.contains(&key.as_str()))
}

/// Search available icons by optional keyword query across id, category, aliases, and tags.
pub fn search_icons(query: Option<&str>) -> Vec<&'static FlatIcon> {
    let q = query.unwrap_or("").trim().to_ascii_lowercase();
    if q.is_empty() {
        return all_icons().collect();
    }
    all_icons()
        .filter(|icon| {
            icon.id.contains(&q)
                || icon.category.contains(&q)
                || icon.aliases.iter().any(|a| a.contains(&q))
                || icon.tags.iter().any(|t| t.contains(&q))
        })
        .collect()
}

/// Render a curated flat-vector duotone icon as a self-contained inline `<svg>` snippet.
pub fn render_icon_svg(name: &str, tone: DiagramTone, size_px: f64) -> Option<String> {
    let icon = find_icon(name)?;
    let (stroke, fill, _, _, _, _) = tone.palette();
    let sz = size_px.clamp(8.0, 64.0);
    let inner = icon
        .svg_inner
        .replace("{{STROKE}}", stroke)
        .replace("{{FILL}}", fill);
    Some(format!(
        r#"<svg class="fs-ico" viewBox="0 0 24 24" width="{sz:.1}" height="{sz:.1}" style="display:inline-block;vertical-align:middle;flex-shrink:0;" xmlns="http://www.w3.org/2000/svg">{inner}</svg>"#
    ))
}

/// Expand both `{{MATH:<latex>[|<pt>][|<hex>]}}` (authentic Computer Modern vector SVG)
/// and `{{ICON:<name>[:<tone>][:<size_px>]}}` macros in HTML or SVG figure source.
pub fn expand_all_figure_macros(source: &str) -> String {
    let with_math = crate::research::figure_math::expand_math_macros(source);
    expand_icon_macros(&with_math)
}

/// Expand all `{{ICON:name[:tone][:size_px]}}` macros inside HTML or SVG source into
/// crisp inline pure-vector duotone `<svg>` glyphs. Unknown icon names are left untouched.
pub fn expand_icon_macros(source: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"\{\{ICON:([a-zA-Z0-9_-]+)(?::([a-zA-Z0-9_-]+))?(?::([0-9]+(?:\.[0-9]+)?))?\}\}",
        )
        .expect("icon macro regex")
    });
    re.replace_all(source, |caps: &regex::Captures<'_>| {
        let name = &caps[1];
        let tone = caps
            .get(2)
            .map(|m| DiagramTone::parse(m.as_str()))
            .unwrap_or(DiagramTone::Neutral);
        let size = caps
            .get(3)
            .and_then(|m| m.as_str().parse::<f64>().ok())
            .unwrap_or(14.0);
        render_icon_svg(name, tone, size).unwrap_or_else(|| caps[0].to_string())
    })
    .into_owned()
}

// ── Declarative Multi-Panel Headless Diagram Composer ────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagramSpec {
    #[serde(default = "default_width_mm")]
    pub width_mm: f64,
    #[serde(default = "default_height_mm")]
    pub height_mm: f64,
    pub panels: Vec<DiagramPanel>,
}

fn default_width_mm() -> f64 {
    165.0
}
fn default_height_mm() -> f64 {
    78.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagramPanel {
    pub tag: String,
    pub title: String,
    #[serde(default)]
    pub tone: DiagramTone,
    #[serde(default)]
    pub icon: Option<String>,
    /// Relative column width weight (default 1.0).
    #[serde(default = "default_weight")]
    pub width_weight: f64,
    #[serde(default)]
    pub blocks: Vec<DiagramBlock>,
    #[serde(default)]
    pub footer: Option<String>,
}

fn default_weight() -> f64 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DiagramBlock {
    IconCard {
        title: String,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default)]
        badge: Option<String>,
        #[serde(default)]
        tone: DiagramTone,
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        bullets: Vec<String>,
    },
    EquationCard {
        title: String,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default)]
        badge: Option<String>,
        #[serde(default)]
        tone: DiagramTone,
        equation: String,
        #[serde(default)]
        note: Option<String>,
    },
    FlowChain {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        badge: Option<String>,
        #[serde(default)]
        tone: DiagramTone,
        nodes: Vec<FlowNode>,
        #[serde(default)]
        edge_labels: Vec<String>,
    },
    BranchRouter {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        badge: Option<String>,
        #[serde(default)]
        tone: DiagramTone,
        decision: String,
        #[serde(default)]
        decision_icon: Option<String>,
        branches: Vec<RouterBranch>,
    },
    BitRegister {
        title: String,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default)]
        badge: Option<String>,
        #[serde(default)]
        tone: DiagramTone,
        segments: Vec<RegisterSegment>,
        #[serde(default)]
        callout: Option<String>,
    },
    MiniBars {
        #[serde(default)]
        legend: Vec<BarLegendItem>,
        groups: Vec<BarGroup>,
    },
    MetricPills {
        pills: Vec<MetricPill>,
    },
    ConnectorArrow {
        #[serde(default)]
        tone: DiagramTone,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowNode {
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub tone: DiagramTone,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouterBranch {
    pub edge_label: String,
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub tone: DiagramTone,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterSegment {
    pub label: String,
    #[serde(default)]
    pub sublabel: Option<String>,
    #[serde(default = "default_weight")]
    pub width_weight: f64,
    #[serde(default)]
    pub tone: DiagramTone,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BarLegendItem {
    pub label: String,
    pub color: String,
    #[serde(default)]
    pub bold: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BarGroup {
    pub title: String,
    #[serde(default)]
    pub delta: Option<String>,
    pub bars: Vec<BarItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BarItem {
    /// Value normalized in `[0.0, 1.0]` for bar length.
    pub fraction: f64,
    pub value_label: String,
    pub color: String,
    #[serde(default)]
    pub bold: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricPill {
    pub value: String,
    pub label: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub tone: DiagramTone,
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn safe_color(raw: &str) -> String {
    let t = raw.trim();
    if t.starts_with('#')
        && (t.len() == 4 || t.len() == 7)
        && t[1..].chars().all(|c| c.is_ascii_hexdigit())
    {
        t.to_string()
    } else {
        "#0F766E".to_string()
    }
}

fn icon_or_empty(name: Option<&str>, tone: DiagramTone, size_px: f64) -> String {
    name.and_then(|n| render_icon_svg(n, tone, size_px))
        .unwrap_or_default()
}

fn render_block(block: &DiagramBlock) -> String {
    match block {
        DiagramBlock::ConnectorArrow { tone } => {
            let (stroke, _, _, _, _, _) = tone.palette();
            format!(
                r#"<div class="fs-arrow"><svg viewBox="0 0 20 10" width="12" height="7"><path d="M10,0 L10,7 M6,4 L10,9 L14,4" fill="none" stroke="{stroke}" stroke-width="1.5"/></svg></div>"#
            )
        }
        DiagramBlock::IconCard {
            title,
            icon,
            badge,
            tone,
            body,
            bullets,
        } => {
            let (_, _, bg, border, hdr_fg, badge_bg) = tone.palette();
            let badge_fg = tone.badge_text();
            let ico = icon_or_empty(icon.as_deref(), *tone, 13.0);
            let badge_html = badge
                .as_deref()
                .map(|b| format!(r#"<span class="fs-badge" style="background:{badge_bg};color:{badge_fg};">{}</span>"#, esc(b)))
                .unwrap_or_default();
            let body_html = body
                .as_deref()
                .map(|b| format!(r#"<div class="fs-desc">{}</div>"#, esc(b)))
                .unwrap_or_default();
            let bullets_html = if bullets.is_empty() {
                String::new()
            } else {
                let items: String = bullets
                    .iter()
                    .map(|item| format!(r#"<div class="fs-desc">• {}</div>"#, esc(item)))
                    .collect();
                format!(r#"<div style="margin-top:0.6mm;">{items}</div>"#)
            };
            format!(
                r#"<div class="fs-card" style="background:{bg};border-color:{border};"><div class="fs-hdr" style="color:{hdr_fg};"><span class="fs-hdr-l">{ico}<span>{}</span></span>{badge_html}</div>{body_html}{bullets_html}</div>"#,
                esc(title)
            )
        }
        DiagramBlock::EquationCard {
            title,
            icon,
            badge,
            tone,
            equation,
            note,
        } => {
            let (_, _, bg, border, hdr_fg, badge_bg) = tone.palette();
            let badge_fg = tone.badge_text();
            let ico = icon_or_empty(icon.as_deref(), *tone, 13.0);
            let badge_html = badge
                .as_deref()
                .map(|b| format!(r#"<span class="fs-badge" style="background:{badge_bg};color:{badge_fg};">{}</span>"#, esc(b)))
                .unwrap_or_default();
            let note_html = note
                .as_deref()
                .map(|n| {
                    format!(
                        r#"<div class="fs-desc" style="margin-top:0.7mm;">{}</div>"#,
                        esc(n)
                    )
                })
                .unwrap_or_default();
            format!(
                r#"<div class="fs-card" style="background:{bg};border-color:{border};"><div class="fs-hdr" style="color:{hdr_fg};"><span class="fs-hdr-l">{ico}<span>{}</span></span>{badge_html}</div><div class="fs-eq" style="border-color:{border};">{}</div>{note_html}</div>"#,
                esc(title),
                esc(equation)
            )
        }
        DiagramBlock::FlowChain {
            title,
            badge,
            tone,
            nodes,
            edge_labels,
        } => {
            let (stroke, _, bg, border, hdr_fg, badge_bg) = tone.palette();
            let badge_fg = tone.badge_text();
            let hdr = if let Some(t) = title.as_deref() {
                let b_html = badge
                    .as_deref()
                    .map(|b| format!(r#"<span class="fs-badge" style="background:{badge_bg};color:{badge_fg};">{}</span>"#, esc(b)))
                    .unwrap_or_default();
                format!(
                    r#"<div class="fs-hdr" style="color:{hdr_fg};"><span>{}</span>{b_html}</div>"#,
                    esc(t)
                )
            } else {
                String::new()
            };
            let mut row = String::new();
            for (idx, n) in nodes.iter().enumerate() {
                if idx > 0 {
                    let lbl = edge_labels.get(idx - 1).map(|s| esc(s)).unwrap_or_default();
                    row.push_str(&format!(
                        r#"<div class="fs-flow-edge"><span class="fs-edge-lbl">{lbl}</span><svg viewBox="0 0 18 10" width="14" height="8"><path d="M1,5 H14 M11,2 L16,5 L11,8" fill="none" stroke="{stroke}" stroke-width="1.4"/></svg></div>"#
                    ));
                }
                let (_, _, nbg, nbd, nfg, _) = n.tone.palette();
                let nico = icon_or_empty(n.icon.as_deref(), n.tone, 12.0);
                let sub = n
                    .subtitle
                    .as_deref()
                    .map(|s| format!(r#"<div class="fs-node-sub">{}</div>"#, esc(s)))
                    .unwrap_or_default();
                row.push_str(&format!(
                    r#"<div class="fs-node" style="background:{nbg};border-color:{nbd};"><div class="fs-node-top" style="color:{nfg};">{nico}<span>{}</span></div>{sub}</div>"#,
                    esc(&n.title)
                ));
            }
            format!(
                r#"<div class="fs-card" style="background:{bg};border-color:{border};">{hdr}<div class="fs-flow">{row}</div></div>"#
            )
        }
        DiagramBlock::BranchRouter {
            title,
            badge,
            tone,
            decision,
            decision_icon,
            branches,
        } => {
            let (stroke, _, bg, border, hdr_fg, badge_bg) = tone.palette();
            let badge_fg = tone.badge_text();
            let hdr = if let Some(t) = title.as_deref() {
                let b_html = badge
                    .as_deref()
                    .map(|b| format!(r#"<span class="fs-badge" style="background:{badge_bg};color:{badge_fg};">{}</span>"#, esc(b)))
                    .unwrap_or_default();
                format!(
                    r#"<div class="fs-hdr" style="color:{hdr_fg};"><span>{}</span>{b_html}</div>"#,
                    esc(t)
                )
            } else {
                String::new()
            };
            let dico = icon_or_empty(decision_icon.as_deref(), *tone, 12.0);
            let mut b_rows = String::new();
            for br in branches {
                let (bst, _, bbg, bbd, bfg, _) = br.tone.palette();
                let bico = icon_or_empty(br.icon.as_deref(), br.tone, 12.0);
                let sub = br
                    .subtitle
                    .as_deref()
                    .map(|s| format!(r#"<div class="fs-node-sub">{}</div>"#, esc(s)))
                    .unwrap_or_default();
                b_rows.push_str(&format!(
                    r#"<div class="fs-br-row"><span class="fs-br-lbl" style="color:{bst};">{} →</span><div class="fs-br-box" style="background:{bbg};border-color:{bbd};"><div class="fs-node-top" style="color:{bfg};">{bico}<span>{}</span></div>{sub}</div></div>"#,
                    esc(&br.edge_label),
                    esc(&br.title)
                ));
            }
            format!(
                r#"<div class="fs-card" style="background:{bg};border-color:{border};">{hdr}<div class="fs-router"><div class="fs-decision" style="border-color:{stroke};color:{hdr_fg};">{dico}<span>{}</span></div><div class="fs-branches">{b_rows}</div></div></div>"#,
                esc(decision)
            )
        }
        DiagramBlock::BitRegister {
            title,
            icon,
            badge,
            tone,
            segments,
            callout,
        } => {
            let (_, _, bg, border, hdr_fg, badge_bg) = tone.palette();
            let badge_fg = tone.badge_text();
            let ico = icon_or_empty(icon.as_deref(), *tone, 13.0);
            let badge_html = badge
                .as_deref()
                .map(|b| format!(r#"<span class="fs-badge" style="background:{badge_bg};color:{badge_fg};">{}</span>"#, esc(b)))
                .unwrap_or_default();
            let segs: String = segments
                .iter()
                .map(|seg| {
                    let (_, _, sbg, sbd, sfg, _) = seg.tone.palette();
                    let w = seg.width_weight.max(0.2);
                    let sub = seg
                        .sublabel
                        .as_deref()
                        .map(|s| format!(r#"<div class="fs-seg-sub">{}</div>"#, esc(s)))
                        .unwrap_or_default();
                    format!(
                        r#"<div class="fs-seg" style="flex:{w};background:{sbg};border-color:{sbd};color:{sfg};"><div class="fs-seg-lbl">{}</div>{sub}</div>"#,
                        esc(&seg.label)
                    )
                })
                .collect();
            let call = callout
                .as_deref()
                .map(|c| format!(r#"<div class="fs-eq" style="margin-top:1.1mm;border-color:{border};color:{hdr_fg};font-weight:700;">{}</div>"#, esc(c)))
                .unwrap_or_default();
            format!(
                r#"<div class="fs-card" style="background:{bg};border-color:{border};"><div class="fs-hdr" style="color:{hdr_fg};"><span class="fs-hdr-l">{ico}<span>{}</span></span>{badge_html}</div><div class="fs-reg">{segs}</div>{call}</div>"#,
                esc(title)
            )
        }
        DiagramBlock::MiniBars { legend, groups } => {
            let leg_html = if legend.is_empty() {
                String::new()
            } else {
                let items: String = legend
                    .iter()
                    .map(|l| {
                        let c = safe_color(&l.color);
                        let fw = if l.bold { "700" } else { "500" };
                        format!(
                            r#"<span><span class="fs-sw" style="background:{c};"></span><span style="font-weight:{fw};">{}</span></span>"#,
                            esc(&l.label)
                        )
                    })
                    .collect();
                format!(r#"<div class="fs-legend">{items}</div>"#)
            };
            let mut g_html = String::new();
            for g in groups {
                let delta = g
                    .delta
                    .as_deref()
                    .map(|d| format!(r#"<span class="fs-delta">{}</span>"#, esc(d)))
                    .unwrap_or_default();
                let mut b_html = String::new();
                for b in &g.bars {
                    let pct = (b.fraction.clamp(0.03, 0.72) * 100.0).round();
                    let c = safe_color(&b.color);
                    let fw = if b.bold { "700" } else { "500" };
                    let vfg = if b.bold { c.as_str() } else { "#475569" };
                    b_html.push_str(&format!(
                        r#"<div class="fs-bar-row"><div class="fs-bar" style="width:{pct}%;background:{c};"></div><span class="fs-bar-val" style="color:{vfg};font-weight:{fw};">{}</span></div>"#,
                        esc(&b.value_label)
                    ));
                }
                g_html.push_str(&format!(
                    r#"<div class="fs-bar-grp"><div class="fs-bar-hdr"><span>{}</span>{delta}</div>{b_html}</div>"#,
                    esc(&g.title)
                ));
            }
            format!(r#"<div class="fs-bars-wrap">{leg_html}{g_html}</div>"#)
        }
        DiagramBlock::MetricPills { pills } => {
            let items: String = pills
                .iter()
                .map(|p| {
                    let (_, _, bg, border, fg, _) = p.tone.palette();
                    let ico = icon_or_empty(p.icon.as_deref(), p.tone, 11.0);
                    format!(
                        r#"<div class="fs-pill" style="background:{bg};border-color:{border};color:{fg};"><div class="fs-pill-v">{ico}<span>{}</span></div><div class="fs-pill-l">{}</div></div>"#,
                        esc(&p.value),
                        esc(&p.label)
                    )
                })
                .collect();
            format!(r#"<div class="fs-pills">{items}</div>"#)
        }
    }
}

/// Compile a declarative `DiagramSpec` into a self-contained HTML+CSS+SVG document
/// ready for deterministic Chromium vector PDF export.
pub fn compile_diagram_html(spec: &DiagramSpec) -> Result<String, String> {
    if spec.panels.is_empty() || spec.panels.len() > 4 {
        return Err(format!(
            "DiagramSpec requires 1..=4 panels, got {}",
            spec.panels.len()
        ));
    }
    let w = spec.width_mm.clamp(70.0, 260.0);
    let h = spec.height_mm.clamp(35.0, 180.0);
    let total_weight: f64 = spec.panels.iter().map(|p| p.width_weight.max(0.2)).sum();
    let cols: String = spec
        .panels
        .iter()
        .map(|p| format!("{:.3}fr", p.width_weight.max(0.2) / total_weight))
        .collect::<Vec<_>>()
        .join(" ");

    let mut panels_html = String::new();
    for panel in &spec.panels {
        let (_, _, _, _, hdr_fg, _) = panel.tone.palette();
        let pico = icon_or_empty(panel.icon.as_deref(), panel.tone, 12.5);
        let blocks: String = panel.blocks.iter().map(render_block).collect();
        let footer = panel
            .footer
            .as_deref()
            .map(|f| format!(r#"<div class="fs-foot">{}</div>"#, esc(f)))
            .unwrap_or_default();
        panels_html.push_str(&format!(
            r#"<div class="fs-panel"><div class="fs-phead"><span class="fs-ptag">{}</span>{pico}<span class="fs-ptitle" style="color:{hdr_fg};">{}</span></div><div class="fs-stack">{blocks}</div>{footer}</div>"#,
            esc(&panel.tag),
            esc(&panel.title)
        ));
    }

    Ok(format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<style>
  @page {{ size: {w:.1}mm {h:.1}mm; margin: 0; }}
  * {{ box-sizing: border-box; margin: 0; padding: 0; }}
  html, body {{
    width: {w:.1}mm; height: {h:.1}mm; background: #FFFFFF;
    font-family: "Inter", "Liberation Sans", "DejaVu Sans", sans-serif;
    color: #0F172A; overflow: hidden;
    -webkit-print-color-adjust: exact; print-color-adjust: exact;
  }}
  .fs-canvas {{
    width: {w:.1}mm; height: {h:.1}mm;
    padding: 2.0mm 2.2mm;
    display: grid; grid-template-columns: {cols};
  }}
  .fs-panel {{ display: flex; flex-direction: column; padding: 0 2.1mm; height: 100%; min-width: 0; }}
  .fs-panel:first-child {{ padding-left: 0; }}
  .fs-panel:last-child {{ padding-right: 0; }}
  .fs-panel + .fs-panel {{ border-left: 0.75pt solid #E2E8F0; }}
  .fs-phead {{
    display: flex; align-items: center; gap: 1.1mm;
    margin-bottom: 1.4mm; padding-bottom: 0.9mm;
    border-bottom: 0.7pt solid #E2E8F0; white-space: nowrap;
  }}
  .fs-ptag {{ font-size: 8.1pt; font-weight: 700; color: #0F172A; }}
  .fs-ptitle {{ font-size: 7.4pt; font-weight: 700; letter-spacing: -0.015em; overflow: hidden; text-overflow: ellipsis; }}
  .fs-stack {{ display: flex; flex-direction: column; justify-content: space-between; flex: 1; gap: 1.2mm; min-height: 0; }}
  .fs-card {{ border-radius: 0.65mm; padding: 1.25mm 1.55mm; background: #FFFFFF; border: 0.6pt solid #D4DAE3; border-left-width: 1.8pt; overflow: hidden; }}
  .fs-hdr {{ display: flex; justify-content: space-between; align-items: center; gap: 1mm; font-size: 6.8pt; font-weight: 700; margin-bottom: 0.6mm; white-space: nowrap; }}
  .fs-hdr-l {{ display: inline-flex; align-items: center; gap: 1.0mm; min-width: 0; }}
  .fs-badge {{ font-size: 6.0pt; font-weight: 600; padding: 0.2mm 0.95mm; border-radius: 0.45mm; border: 0.5pt solid #CBD5E1; white-space: nowrap; flex-shrink: 0; }}
  .fs-desc {{ font-size: 6.3pt; color: #334155; line-height: 1.26; }}
  .fs-eq {{
    background: #F7F8FA; border: 0.55pt solid #D4DAE3; border-radius: 0.5mm;
    padding: 0.8mm 1.0mm; margin-top: 0.5mm; font-size: 6.8pt; text-align: center;
    font-family: "Latin Modern Roman", "DejaVu Serif", serif; color: #181C24;
  }}
  .fs-arrow {{ display: flex; justify-content: center; align-items: center; height: 2.0mm; margin: -0.5mm 0; }}
  .fs-flow {{ display: flex; align-items: stretch; justify-content: space-between; gap: 0.8mm; }}
  .fs-node {{ flex: 1; border-radius: 0.55mm; background: #FFFFFF; border: 0.65pt solid #CBD5E1; padding: 0.9mm 1.0mm; text-align: center; min-width: 0; }}
  .fs-node-top {{ display: inline-flex; align-items: center; justify-content: center; gap: 0.7mm; font-size: 6.5pt; font-weight: 700; }}
  .fs-node-sub {{ font-size: 6.1pt; color: #475569; margin-top: 0.3mm; }}
  .fs-flow-edge {{ display: flex; flex-direction: column; align-items: center; justify-content: center; flex-shrink: 0; }}
  .fs-edge-lbl {{ font-size: 6.0pt; color: #64748B; font-weight: 600; }}
  .fs-router {{ display: flex; align-items: center; gap: 1.4mm; }}
  .fs-decision {{ display: inline-flex; align-items: center; gap: 0.7mm; padding: 1.0mm 1.5mm; border-radius: 0.65mm; background: #FFFFFF; border: 0.8pt solid #1D4E6E; font-size: 6.4pt; font-weight: 700; white-space: nowrap; flex-shrink: 0; }}
  .fs-branches {{ flex: 1; display: flex; flex-direction: column; gap: 0.9mm; min-width: 0; }}
  .fs-br-row {{ display: flex; align-items: center; gap: 1.0mm; }}
  .fs-br-lbl {{ font-size: 6.1pt; font-weight: 700; white-space: nowrap; }}
  .fs-br-box {{ flex: 1; border-radius: 0.55mm; background: #FFFFFF; border: 0.65pt solid #CBD5E1; padding: 0.7mm 1.0mm; }}
  .fs-reg {{ display: flex; gap: 0.6mm; margin-top: 0.6mm; }}
  .fs-seg {{ border-radius: 0.45mm; background: #FFFFFF; border: 0.65pt solid #CBD5E1; border-top-width: 1.6pt; padding: 0.85mm 0.55mm; text-align: center; }}
  .fs-seg-lbl {{ font-size: 6.3pt; font-weight: 700; }}
  .fs-seg-sub {{ font-size: 6.0pt; opacity: 0.85; margin-top: 0.2mm; }}
  .fs-bars-wrap {{ display: flex; flex-direction: column; gap: 1.4mm; flex: 1; }}
  .fs-legend {{ display: flex; gap: 2.0mm; font-size: 6.0pt; color: #334155; white-space: nowrap; }}
  .fs-sw {{ display: inline-block; width: 2.2mm; height: 1.8mm; border-radius: 0.4mm; vertical-align: middle; margin-right: 0.5mm; }}
  .fs-bar-grp {{ display: flex; flex-direction: column; gap: 0.6mm; padding-bottom: 1.0mm; border-bottom: 0.5pt solid #F1F5F9; }}
  .fs-bar-hdr {{ display: flex; justify-content: space-between; font-size: 6.7pt; font-weight: 700; color: #1E293B; }}
  .fs-delta {{ font-size: 6.2pt; color: #0F766E; font-weight: 700; }}
  .fs-bar-row {{ display: flex; align-items: center; gap: 1.2mm; }}
  .fs-bar {{ height: 2.5mm; border-radius: 0.6mm; }}
  .fs-bar-val {{ font-size: 6.3pt; white-space: nowrap; }}
  .fs-pills {{ display: flex; gap: 1.1mm; }}
  .fs-pill {{ flex: 1; border-radius: 1.2mm; border: 0.6pt solid #CBD5E1; padding: 0.9mm 0.7mm; text-align: center; }}
  .fs-pill-v {{ display: inline-flex; align-items: center; justify-content: center; gap: 0.6mm; font-size: 7.2pt; font-weight: 700; }}
  .fs-pill-l {{ font-size: 6.1pt; margin-top: 0.2mm; opacity: 0.9; }}
  .fs-foot {{ margin-top: 1.0mm; padding-top: 0.9mm; border-top: 0.5pt solid #E2E8F0; font-size: 6.1pt; color: #475569; text-align: center; }}
</style>
</head>
<body>
<div class="fs-canvas">{panels_html}</div>
</body>
</html>"#
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_icon_catalog_has_unique_ids_and_valid_svg() {
        assert!(FLAT_ICONS.len() >= 40);
        let mut ids = std::collections::HashSet::new();
        for icon in FLAT_ICONS {
            assert!(ids.insert(icon.id), "duplicate icon id: {}", icon.id);
            let svg = render_icon_svg(icon.id, DiagramTone::Teal, 16.0).expect("render");
            assert!(svg.starts_with("<svg ") && svg.ends_with("</svg>"));
            assert!(!svg.contains("{{STROKE}}") && !svg.contains("{{FILL}}"));
        }
        assert_eq!(find_icon("frozen").map(|i| i.id), Some("lock"));
        assert_eq!(find_icon("robot").map(|i| i.id), Some("agent"));
        assert!(!search_icons(Some("gate")).is_empty());
    }

    #[test]
    fn expand_icon_macros_replaces_known_and_preserves_unknown() {
        let src =
            "<div>{{ICON:lock:cobalt:16}} {{ICON:shield_check:teal}} {{ICON:nonexistent}}</div>";
        let out = expand_icon_macros(src);
        assert!(out.contains(r##"stroke="#1D4E6E""##));
        assert!(out.contains(r##"stroke="#1B655E""##));
        assert!(out.contains("{{ICON:nonexistent}}"));
    }

    #[test]
    fn compile_diagram_html_produces_pure_vector_html_with_all_primitives() {
        let spec = DiagramSpec {
            width_mm: 165.0,
            height_mm: 78.0,
            panels: vec![
                DiagramPanel {
                    tag: "(a)".into(),
                    title: "BF16 Register Trap".into(),
                    tone: DiagramTone::Crimson,
                    icon: Some("bits".into()),
                    width_weight: 1.0,
                    blocks: vec![
                        DiagramBlock::BitRegister {
                            title: "IEEE-754 BF16".into(),
                            icon: Some("cpu".into()),
                            badge: Some("16-bit".into()),
                            tone: DiagramTone::Crimson,
                            segments: vec![
                                RegisterSegment {
                                    label: "S".into(),
                                    sublabel: Some("1b".into()),
                                    width_weight: 1.0,
                                    tone: DiagramTone::Crimson,
                                },
                                RegisterSegment {
                                    label: "Exponent".into(),
                                    sublabel: Some("8b".into()),
                                    width_weight: 4.0,
                                    tone: DiagramTone::Cobalt,
                                },
                                RegisterSegment {
                                    label: "Mantissa".into(),
                                    sublabel: Some("7b".into()),
                                    width_weight: 3.5,
                                    tone: DiagramTone::Amber,
                                },
                            ],
                            callout: Some("|u| < 0.5 ULP ⇒ swallowed".into()),
                        },
                        DiagramBlock::MetricPills {
                            pills: vec![
                                MetricPill {
                                    value: "0.000".into(),
                                    label: "BF16 EM".into(),
                                    icon: Some("fail".into()),
                                    tone: DiagramTone::Crimson,
                                },
                                MetricPill {
                                    value: "0.819".into(),
                                    label: "ULP-Scope".into(),
                                    icon: Some("pass".into()),
                                    tone: DiagramTone::Teal,
                                },
                            ],
                        },
                    ],
                    footer: None,
                },
                DiagramPanel {
                    tag: "(b)".into(),
                    title: "Gated Control".into(),
                    tone: DiagramTone::Teal,
                    icon: Some("shield_check".into()),
                    width_weight: 1.35,
                    blocks: vec![
                        DiagramBlock::FlowChain {
                            title: Some("Pipeline".into()),
                            badge: Some("O(1)".into()),
                            tone: DiagramTone::Cobalt,
                            nodes: vec![
                                FlowNode {
                                    title: "Sense".into(),
                                    subtitle: Some("ρ".into()),
                                    icon: Some("search".into()),
                                    tone: DiagramTone::Cobalt,
                                },
                                FlowNode {
                                    title: "Gate".into(),
                                    subtitle: Some("2D MLP".into()),
                                    icon: Some("shield_check".into()),
                                    tone: DiagramTone::Teal,
                                },
                            ],
                            edge_labels: vec!["live".into()],
                        },
                        DiagramBlock::ConnectorArrow {
                            tone: DiagramTone::Teal,
                        },
                        DiagramBlock::BranchRouter {
                            title: Some("Scope Router".into()),
                            badge: Some("0 B/p".into()),
                            tone: DiagramTone::Teal,
                            decision: "1D Norm?".into(),
                            decision_icon: Some("router".into()),
                            branches: vec![
                                RouterBranch {
                                    edge_label: "Yes".into(),
                                    title: "Skip 100%".into(),
                                    subtitle: None,
                                    icon: Some("lock".into()),
                                    tone: DiagramTone::Neutral,
                                },
                                RouterBranch {
                                    edge_label: "No".into(),
                                    title: "Active SR".into(),
                                    subtitle: None,
                                    icon: Some("lightning".into()),
                                    tone: DiagramTone::Teal,
                                },
                            ],
                        },
                    ],
                    footer: None,
                },
                DiagramPanel {
                    tag: "(c)".into(),
                    title: "Payoff".into(),
                    tone: DiagramTone::Neutral,
                    icon: Some("bar_chart".into()),
                    width_weight: 0.9,
                    blocks: vec![DiagramBlock::MiniBars {
                        legend: vec![
                            BarLegendItem {
                                label: "Base".into(),
                                color: "#CBD5E1".into(),
                                bold: false,
                            },
                            BarLegendItem {
                                label: "Ours".into(),
                                color: "#0F766E".into(),
                                bold: true,
                            },
                        ],
                        groups: vec![BarGroup {
                            title: "Held-Out EM".into(),
                            delta: Some("+81 pts".into()),
                            bars: vec![
                                BarItem {
                                    fraction: 0.05,
                                    value_label: "0.006".into(),
                                    color: "#DC2626".into(),
                                    bold: false,
                                },
                                BarItem {
                                    fraction: 0.65,
                                    value_label: "0.819".into(),
                                    color: "#0F766E".into(),
                                    bold: true,
                                },
                            ],
                        }],
                    }],
                    footer: Some("3 model families".into()),
                },
            ],
        };
        let html = compile_diagram_html(&spec).expect("compile");
        assert!(html.contains("@page { size: 165.0mm 78.0mm; margin: 0; }"));
        assert!(html.contains("<svg class=\"fs-ico\""));
        assert!(html.contains("IEEE-754 BF16"));
        assert!(!html.contains("<script"));
    }

    #[test]
    fn expanded_icon_catalog_has_300_plus_unique_valid_duotone_icons() {
        use std::collections::HashSet;
        assert!(
            total_icon_count() >= 300,
            "expected >= 300 curated icons, got {}",
            total_icon_count()
        );
        let mut seen = HashSet::new();
        for icon in all_icons() {
            assert!(
                seen.insert(icon.id),
                "duplicate icon id '{}' in catalog",
                icon.id
            );
            assert!(
                icon.svg_inner.contains("{{STROKE}}"),
                "icon '{}' missing {{{{STROKE}}}} token",
                icon.id
            );
        }
        let expanded = expand_icon_macros("{{ICON:rmsnorm:cobalt:16}} {{ICON:foata_wave:teal:14}}");
        assert_eq!(expanded.matches("<svg class=\"fs-ico\"").count(), 2);
        assert!(!expanded.contains("{{ICON:"));
    }
}
