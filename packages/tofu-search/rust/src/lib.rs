//! Native search kernels and runtime for Tofu.
//!
//! Modules: `lexical` (tokens, matching text, query subjects), `passages`
//! (query-focused excerpts), `dedup` (snippet groups and full-content mirrors),
//! `bm25` (lexical rerank scores), `urlkey` (canonical URL keys), `authority`
//! (URL source hints), `citations` (BibTeX/reference parsing and identifiers),
//! `html` (document tree and extractor assembly), `rerank` (text representation
//! and entity/domain diversity), `evidence` (passages, coverage, gaps and
//! conservative value conflicts) and `fusion` (hybrid result merge).
//! Kernels are single-threaded; callers own concurrency.

#![forbid(unsafe_code)]

pub mod authority;
pub mod bm25;
pub mod chars;
pub mod citations;
pub mod core;
pub mod dedup;
pub mod engine_ops;
pub mod evidence;
pub mod fetch_ops;
pub mod formatting;
#[cfg(feature = "http-runtime")]
mod free_references;
pub mod fusion;
pub mod host_search;
pub mod html;
#[cfg(feature = "http-runtime")]
pub mod http_fetch;
pub mod json_lite;
pub mod lexical;
#[cfg(feature = "http-runtime")]
pub mod mcp_server;
pub mod passages;
pub mod providers_api;
pub mod public_job_boards;
#[rustfmt::skip]
pub mod unicode_re_tables;
pub mod pyre;
pub mod pyurl;
pub mod quality;
pub mod query_plan;
pub mod readability;
pub mod readers;
pub mod rerank;
pub mod safety;
pub mod search_ops;
pub mod structured;
pub mod travel;
#[rustfmt::skip]
pub mod unicode_tables;
pub mod urlkey;
pub mod vertical_parsers;
