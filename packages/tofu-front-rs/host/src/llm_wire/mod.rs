//! Provider SSE framing and OpenAI Responses API outbound/inbound wire translation.

pub mod responses_inbound;
pub mod responses_outbound;
mod responses_replay;
pub mod sse_framer;
mod support;
