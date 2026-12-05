//! Native kernels of `tofu-search`.
//!
//! Each module ports one Python owner bit-for-bit and is checked against it by
//! `tests/test_native_parity.py` / `tests/test_native_layers_parity.py`:
//! `lexical` (tokens, matching text, query subjects), `passages` (query-focused
//! excerpts), `dedup` (snippet groups and full-content mirrors), `bm25`
//! (lexical rerank scores), `urlkey` (canonical URL keys), `authority` (URL
//! source hints), `citations` (BibTeX/reference parsing and identifiers) and
//! `html` (`html.parser`/BeautifulSoup tree and the extractor's document
//! assembly), and `rerank` (the pure text-representation and entity/domain
//! diversity helpers after BM25). `pyurl`/`pyre` reproduce the CPython library
//! behaviour those owners depend on. `evidence` is a native-only coverage
//! owner (no Python oracle): it turns extracted text into exact passages,
//! per-facet coverage, gaps and conservative value conflicts. Kernels are
//! single-threaded; callers own concurrency.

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
pub mod fusion;
pub mod host_search;
pub mod html;
#[cfg(feature = "http-runtime")]
mod free_references;
pub mod public_job_boards;
#[cfg(feature = "http-runtime")]
pub mod http_fetch;
pub mod json_lite;
pub mod lexical;
#[cfg(feature = "http-runtime")]
pub mod mcp_server;
pub mod passages;
pub mod providers_api;
#[rustfmt::skip]
pub mod py_tables;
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

