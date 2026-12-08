//! First-party tool engine: schema normalization, wire projection, contract
//! validation, Tool Search gateway, result envelopes/surfaces and UI metadata.

#![forbid(unsafe_code)]

pub mod background_guidance;
pub mod contracts;
pub mod deep_tools_part2;
pub mod discovery;
pub mod error;
pub mod gateway_schema;
pub mod gateway_search;
pub mod json_exact;
pub mod moonshot_schema;
pub mod process_and_restart;
pub mod retained_agents;
pub mod todo;
pub mod tool_catalog;
pub mod tool_catalog_data;
pub mod tool_lifecycle;
pub mod wire_schema;
