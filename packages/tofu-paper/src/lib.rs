//! First-party academic paper engine: parsing, citations, LaTeX/SyncTeX/build
//! diagnostics, PDF fidelity, review/report/podcast/terminology/QA.

pub mod bib_citations;
pub mod build_ops;
pub mod build_runner;
pub mod document_engine;
pub mod error;
pub mod figure_audit_receipt;
pub mod figure_measurements;
pub mod figure_visual_audit_receipt;
pub mod novelty_engine;
pub mod overleaf_build;
pub mod overleaf_ops;
pub mod paper_build;
pub mod paper_tools;
pub mod pdf_layout_physics;
pub mod pdf_text;
pub mod podcast;
pub mod project_overview;
pub mod prompts_and_report;
pub mod research_pipeline;
pub mod review;
pub mod security_qa;
pub mod submission_bundle;
mod svg_geometry;
mod table_readability;
pub mod tex_diagnostics;
