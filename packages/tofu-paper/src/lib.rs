//! Pure-Rust academic paper domain engine (`tofu-paper`, Phase 5).
//!
//! Zero CPython / `libpython` linkage; zero unsafe code (`unsafe_code = "forbid"`).
//! Exposed both as a clean pure-Rust `rlib` (directly embeddable by `tofu-front-host`
//! and `tofu-engine`) and via the persistent `tofu-paper-cli jsonl` RPC daemon.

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
