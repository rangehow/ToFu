//! Curated 314-glyph 24x24 flat-vector duotone icon catalog shared across
//! academic paper figures and slide decks.
//!
//! Supports both named editorial tones (`neutral|cobalt|teal|crimson|amber|violet`),
//! explicit theme hex colors (for light AND dark slide themes), and legacy
//! FontAwesome `fas:*` aliases so slides seamlessly upgrade from 15 monochrome
//! paths to the full 314-icon duotone catalog.

#![forbid(unsafe_code)]

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

/// One curated 24x24 flat-vector duotone icon.
#[derive(Debug, Clone, Copy)]
pub struct FlatIcon {
    pub id: &'static str,
    pub category: &'static str,
    pub aliases: &'static [&'static str],
    pub tags: &'static [&'static str],
    /// SVG inner elements authored on `viewBox="0 0 24 24"`, using `{{STROKE}}` and `{{FILL}}`.
    pub svg_inner: &'static str,
}

/// Semantic editorial tone (harmonized with ICML/NeurIPS/ACL Best Paper and editorial slide palettes).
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

/// Curated 44-glyph core 24x24 flat-vector duotone icon catalog.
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
        aliases: &["reasoning", "think", "lightbulb", "fas:lightbulb"],
        tags: &["brain", "reasoning", "cognition", "intelligence", "idea"],
        svg_inner: r#"<path d="M9.5 4a3.5 3.5 0 0 0-3.2 4.9A3.5 3.5 0 0 0 6 15.5 3.5 3.5 0 0 0 11 19V5.5A2 2 0 0 0 9.5 4z" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6" stroke-linejoin="round"/><path d="M14.5 4a3.5 3.5 0 0 1 3.2 4.9A3.5 3.5 0 0 1 18 15.5 3.5 3.5 0 0 1 13 19V5.5A2 2 0 0 1 14.5 4z" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6" stroke-linejoin="round"/>"#,
    },
    FlatIcon {
        id: "network",
        category: "agents",
        aliases: &["mlp", "neural", "nodes", "globe", "fas:globe"],
        tags: &["neural", "mlp", "network", "layers", "weights", "globe"],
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
        aliases: &["team", "multiagent", "swarm", "users", "fas:users"],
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
        aliases: &["frozen", "stop_grad", "padlock", "fas:lock"],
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
        aliases: &[
            "gate",
            "verify",
            "guard",
            "commit_gate",
            "shield",
            "fas:shield",
        ],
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
        aliases: &[
            "branch",
            "fork",
            "switch",
            "split",
            "arrow_right",
            "fas:arrow-right",
        ],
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
        aliases: &["check", "accept", "ok", "fas:check"],
        tags: &["pass", "check", "verified", "accept", "success"],
        svg_inner: r#"<circle cx="12" cy="12" r="8.8" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.7"/><path d="M8.5 12.3l2.4 2.4 4.8-4.8" fill="none" stroke="{{STROKE}}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
    },
    FlatIcon {
        id: "repair",
        category: "control",
        aliases: &["wrench", "heal", "fix", "gear", "fas:gear"],
        tags: &["repair", "heal", "self-heal", "retry", "fix", "gear"],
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
        aliases: &["retrieve", "lens", "lookup", "fas:search"],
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
        aliases: &["survey", "literature", "wiki", "fas:book"],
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
        aliases: &["optimal", "goal", "pareto", "flag", "fas:flag"],
        tags: &["target", "optimal", "pareto", "accuracy", "precision"],
        svg_inner: r##"<circle cx="12" cy="12" r="8.5" fill="{{FILL}}" stroke="{{STROKE}}" stroke-width="1.6"/><circle cx="12" cy="12" r="4.8" fill="#FFFFFF" stroke="{{STROKE}}" stroke-width="1.5"/><circle cx="12" cy="12" r="1.8" fill="{{STROKE}}"/>"##,
    },
    FlatIcon {
        id: "lightning",
        category: "metrics",
        aliases: &["fast", "speed", "throughput", "rocket", "fas:rocket"],
        tags: &["speed", "fast", "speedup", "efficient", "latency", "rocket"],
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
        aliases: &[
            "curve",
            "trajectory",
            "scaling",
            "chart_line",
            "fas:chart-line",
        ],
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
        aliases: &["novel", "ours", "star", "fas:star", "heart", "fas:heart"],
        tags: &["novel", "ours", "highlight", "method", "star"],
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

/// Total curated flat-vector icons across core (`FLAT_ICONS`) and extended (`EXTENDED_FLAT_ICONS`).
pub fn total_icon_count() -> usize {
    FLAT_ICONS.len() + crate::icons_extended::EXTENDED_FLAT_ICONS.len()
}

/// Iterator over all curated flat-vector icons (304+ glyphs across 12 ML/NLP/Systems domains).
pub fn all_icons() -> impl Iterator<Item = &'static FlatIcon> {
    FLAT_ICONS
        .iter()
        .chain(crate::icons_extended::EXTENDED_FLAT_ICONS.iter())
}

/// Look up an icon by exact ID or alias (case-insensitive, supporting `fas:` prefixes and `-`/`_`).
pub fn find_icon(name: &str) -> Option<&'static FlatIcon> {
    let raw = name.trim().to_ascii_lowercase();
    let normalized = raw.replace('-', "_");
    let stripped = raw
        .strip_prefix("fas:")
        .or_else(|| raw.strip_prefix("fa:"))
        .map(|s| s.replace('-', "_"));
    all_icons().find(|icon| {
        icon.id == normalized
            || icon.aliases.contains(&raw.as_str())
            || icon.aliases.contains(&normalized.as_str())
            || stripped
                .as_deref()
                .is_some_and(|s| icon.id == s || icon.aliases.contains(&s))
    })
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

/// Render a curated flat-vector duotone icon as a self-contained inline `<svg>` snippet
/// using a named [`DiagramTone`].
pub fn render_icon_svg(name: &str, tone: DiagramTone, size_px: f64) -> Option<String> {
    let (stroke, fill, _, _, _, _) = tone.palette();
    render_icon_svg_colored(name, stroke, fill, size_px)
}

fn is_valid_hex_color(s: &str) -> bool {
    s.starts_with('#')
        && matches!(s.len(), 4 | 5 | 7 | 9)
        && s.is_ascii()
        && s[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_valid_functional_svg_color(s: &str) -> bool {
    static RE_RGB: OnceLock<Option<Regex>> = OnceLock::new();
    static RE_HSL: OnceLock<Option<Regex>> = OnceLock::new();
    let rgb_ok = RE_RGB
        .get_or_init(|| {
            Regex::new(
                r"(?i)^rgba?\(\s*\d{1,3}(?:\.\d+)?%?\s*[,\s]\s*\d{1,3}(?:\.\d+)?%?\s*[,\s]\s*\d{1,3}(?:\.\d+)?%?(?:\s*[,/]\s*(?:0?\.\d+|1(?:\.0+)?|0|\d{1,3}(?:\.\d+)?%))?\s*\)$",
            )
            .ok()
        })
        .as_ref()
        .is_some_and(|re| re.is_match(s));
    if rgb_ok {
        return true;
    }
    RE_HSL
        .get_or_init(|| {
            Regex::new(
                r"(?i)^hsla?\(\s*\d{1,3}(?:\.\d+)?(?:deg|rad|grad|turn)?\s*[,\s]\s*\d{1,3}(?:\.\d+)?%\s*[,\s]\s*\d{1,3}(?:\.\d+)?%(?:\s*[,/]\s*(?:0?\.\d+|1(?:\.0+)?|0|\d{1,3}(?:\.\d+)?%))?\s*\)$",
            )
            .ok()
        })
        .as_ref()
        .is_some_and(|re| re.is_match(s))
}

fn sanitize_svg_paint(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed.is_ascii()
        || trimmed.bytes().any(|b| {
            b.is_ascii_control() || matches!(b, b'"' | b'\'' | b'<' | b'>' | b'&' | b';' | b'\\')
        })
    {
        return fallback.to_string();
    }
    if trimmed.eq_ignore_ascii_case("none") {
        return "none".to_string();
    }
    if trimmed.eq_ignore_ascii_case("transparent") {
        return "transparent".to_string();
    }
    if trimmed.eq_ignore_ascii_case("currentcolor") {
        return "currentColor".to_string();
    }
    if is_valid_hex_color(trimmed) || is_valid_functional_svg_color(trimmed) {
        return trimmed.to_string();
    }
    if (1..=32).contains(&trimmed.len()) && trimmed.bytes().all(|b| b.is_ascii_alphabetic()) {
        return trimmed.to_ascii_lowercase();
    }
    fallback.to_string()
}

/// Render a curated flat-vector duotone icon using explicit stroke/fill CSS colors
/// (enabling light and dark slide themes to recolor any of the 304+ icons natively).
///
/// Validates `stroke`, `fill`, and `size_px` so untrusted icon props can never inject
/// SVG attributes or markup.
pub fn render_icon_svg_colored(
    name: &str,
    stroke: &str,
    fill: &str,
    size_px: f64,
) -> Option<String> {
    let icon = find_icon(name)?;
    let sz = if size_px.is_finite() {
        size_px.clamp(8.0, 256.0)
    } else {
        14.0
    };
    let safe_stroke = sanitize_svg_paint(stroke, "#334155");
    let safe_fill = sanitize_svg_paint(fill, "rgba(100,116,139,0.16)");
    let inner = icon
        .svg_inner
        .replace("{{STROKE}}", &safe_stroke)
        .replace("{{FILL}}", &safe_fill);
    Some(format!(
        r#"<svg class="fs-ico" viewBox="0 0 24 24" width="{sz:.1}" height="{sz:.1}" style="display:inline-block;vertical-align:middle;flex-shrink:0;" xmlns="http://www.w3.org/2000/svg">{inner}</svg>"#
    ))
}

/// Derive a soft translucent duotone fill from a stroke hex color (`rgba(r,g,b,0.16)`),
/// working cleanly on both light and dark canvases.
pub fn soft_duotone_fill(stroke_hex: &str) -> String {
    if let Some([r, g, b]) = crate::scene::parse_hex_rgb(stroke_hex) {
        format!("rgba({r},{g},{b},0.16)")
    } else {
        "rgba(100,116,139,0.16)".to_string()
    }
}

/// Expand all `{{ICON:name[:tone|#hex][:size_px]}}` macros inside HTML or SVG source into
/// crisp inline pure-vector duotone `<svg>` glyphs. Unknown icon names are left untouched.
pub fn expand_icon_macros(source: &str) -> String {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(re) = RE
        .get_or_init(|| {
            Regex::new(
                r"\{\{ICON:([a-zA-Z0-9_:-]+?)(?::(#[0-9a-fA-F]{3,8}|[a-zA-Z0-9_-]+))?(?::([0-9]+(?:\.[0-9]+)?))?\}\}",
            )
            .ok()
        })
        .as_ref()
    else {
        return source.to_string();
    };
    re.replace_all(source, |caps: &regex::Captures<'_>| {
        let name = &caps[1];
        let tone_or_hex = caps.get(2).map(|m| m.as_str()).unwrap_or("neutral");
        let size = caps
            .get(3)
            .and_then(|m| m.as_str().parse::<f64>().ok())
            .unwrap_or(14.0);
        if is_valid_hex_color(tone_or_hex) {
            let fill = soft_duotone_fill(tone_or_hex);
            render_icon_svg_colored(name, tone_or_hex, &fill, size)
                .unwrap_or_else(|| caps[0].to_string())
        } else {
            let tone = DiagramTone::parse(tone_or_hex);
            render_icon_svg(name, tone, size).unwrap_or_else(|| caps[0].to_string())
        }
    })
    .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_exposes_300_plus_icons_and_legacy_fas_aliases() {
        assert!(total_icon_count() >= 300, "count={}", total_icon_count());
        assert!(find_icon("attention").is_some());
        assert!(find_icon("fas:lightbulb").is_some());
        assert!(find_icon("fas:rocket").is_some());
        assert!(find_icon("fas:shield").is_some());
        assert!(find_icon("fas:chart-line").is_some());
    }

    #[test]
    fn expands_named_tones_and_theme_hex_colors() {
        let s = "A {{ICON:shield_check:teal:18}} B {{ICON:cpu:#38BDF8:24}}";
        let out = expand_icon_macros(s);
        assert!(out.contains(r##"stroke="#1B655E""##), "{out}");
        assert!(out.contains(r##"stroke="#38BDF8""##), "{out}");
        assert!(out.contains("rgba(56,189,248,0.16)"), "{out}");
    }

    #[test]
    fn render_icon_svg_colored_blocks_attribute_and_markup_injection() {
        let injected = render_icon_svg_colored(
            "cpu",
            r##"#000" onload="alert(1)"##,
            r##"red"/><script>alert(1)</script><rect x=""##,
            f64::NAN,
        )
        .expect("icon exists");
        assert!(!injected.contains("onload"), "{injected}");
        assert!(!injected.contains("<script"), "{injected}");
        assert!(!injected.contains("NaN"), "{injected}");
        assert!(injected.contains(r#"width="14.0""#), "{injected}");
        assert!(injected.contains(r##"stroke="#334155""##), "{injected}");
        assert!(
            injected.contains(r#"fill="rgba(100,116,139,0.16)""#),
            "{injected}"
        );

        let url_inject = render_icon_svg_colored("cpu", "url(javascript:alert(1))", "none", 20.0)
            .expect("icon exists");
        assert!(!url_inject.contains("javascript:"), "{url_inject}");
        assert!(url_inject.contains(r##"stroke="#334155""##), "{url_inject}");
        assert!(url_inject.contains(r#"fill="none""#), "{url_inject}");

        let valid = render_icon_svg_colored("cpu", "rgb(30, 64, 175)", "hsl(210, 50%, 90%)", 24.0)
            .expect("icon exists");
        assert!(valid.contains(r#"stroke="rgb(30, 64, 175)""#), "{valid}");
        assert!(valid.contains(r#"fill="hsl(210, 50%, 90%)""#), "{valid}");
    }
}
