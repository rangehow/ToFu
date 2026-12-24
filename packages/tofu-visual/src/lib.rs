//! Unified pure-Rust visual production substrate shared by Tofu's slide-deck
//! (`tofu-media-studio`) and academic paper figure (`tofu-research`, `tofu-paper`)
//! pipelines.
//!
//! Single authority for:
//! - Authentic Computer Modern LaTeX math SVG expansion (`math`)
//! - 314 curated 24x24 flat-vector duotone icons & theme-aware recoloring (`icons`)
//! - Unified editable `VisualScene` IR with native tables, regions & palette tokens (`scene`)
//! - Single-pass Chromium DOM layout, contrast, arrow-geometry & aesthetic QA (`dom_qa`)
//! - `ExactDecimal` numeric provenance & anti-number-drop verification (`grounding`)
//! - Targeted `data-region` HTML/SVG patching & deterministic CSS micro-repairs (`region_patch`)
//! - Slide & visual exemplar pack contracts (`exemplars`)
//! - Domain-parametric Dual-Channel Visual Jury & monotonic convergence (`jury`)

#![forbid(unsafe_code)]

pub mod dom_qa;
pub mod exemplars;
pub mod grounding;
pub mod icons;
pub mod icons_extended;
pub mod jury;
pub mod math;
pub mod region_patch;
pub mod scene;
pub mod session;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Expand both `{{MATH:<latex>[|<pt>][|<hex>]}}` (authentic Computer Modern vector SVG)
/// and `{{ICON:<name>[:<tone|#stroke>][:<size_px>]}}` macros in HTML or SVG source.
pub fn expand_all_visual_macros(source: &str) -> String {
    let with_math = math::expand_math_macros(source);
    icons::expand_icon_macros(&with_math)
}
