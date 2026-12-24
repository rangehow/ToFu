//! Native Rust LaTeX Computer Modern -> Inline Pure-Vector SVG Math Engine.
//!
//! Consolidated onto Tofu's single visual substrate (`tofu_visual::math`) so
//! academic paper figures and slide decks share one batched `latex` + `dvisvgm`
//! compiler and cache.

#![forbid(unsafe_code)]

pub use tofu_visual::math::{
    dvisvgm_available, expand_math_macros, expand_math_macros_with_default_pt, is_safe_math_expr,
    render_math_to_standalone_svg,
};
