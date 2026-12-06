//! First-party academic paper engine: parsing, citations, LaTeX/SyncTeX/build
//! diagnostics, PDF fidelity, review/report/podcast/terminology/QA.

pub mod bib_citations;
pub mod build_ops;
pub mod error;
pub mod harvest_pipeline;
pub mod insight_recommend;
pub mod overleaf_build;
pub mod overleaf_ops;
pub mod paper_build;
pub mod paper_tools;
pub mod pdf_fidelity;
pub mod podcast;
pub mod prompts_and_report;
pub mod repositories;
pub mod research_pipeline;
pub mod review;
pub mod rpc;
pub mod security_qa;
pub mod terminology;
pub mod tex_diagnostics;
