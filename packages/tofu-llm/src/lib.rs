//! Pure-Rust LLM protocol, SSE framing/translation/accumulation, error
//! classification, request repair, reasoning compilation, prompt caching,
//! and wire normalization library (zero Python / `libpython`).

#![forbid(unsafe_code)]

pub mod anthropic_inbound;
pub mod anthropic_outbound;
pub mod anthropic_sse;
pub mod cache;
pub mod conversion;
pub mod diagnostic_timing;
pub mod diagnostics;
pub mod errors;
pub mod images;
pub mod json_extract;
pub mod nonstream;
pub mod reasoning;
pub mod reasoning_legacy;
pub mod request_repair;
pub mod responses_inbound;
pub mod responses_outbound;
pub mod responses_reasoning;
pub mod responses_replay;
pub mod responses_sse;
pub mod responses_ws;
pub mod rpc;
pub mod sse_core;
pub mod sse_framer;
pub mod stream_result;
pub mod tool_call_ids;
pub mod tool_wire;
pub mod transport_state;
pub mod wire_utils;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
