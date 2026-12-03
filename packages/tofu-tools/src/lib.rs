//! Pure-Rust tool schema normalization, MFJS wire projection, contracts
//! validation, local Tool Search gateway, result envelopes, surfaces, UI
//! metadata, todo snapshots, PTC contracts, and CLI daemon engine for Tofu
//! (Phase 5, zero `libpython` / CPython linkage).

pub mod background_guidance;
pub mod code_api;
pub mod contracts;
pub mod deep_tools_part2;
pub mod discovery;
pub mod effect_interruption;
pub mod error;
pub mod gateway_schema;
pub mod gateway_search;
pub mod hope_queue;
pub mod javascript_cache;
pub mod json_exact;
pub mod mcp_and_direct;
pub mod meta;
pub mod moonshot_schema;
pub mod process_and_restart;
pub mod programmatic;
pub mod registry_core;
pub mod registry_specs_data;
pub mod retained_agents;
pub mod result_envelope;
pub mod result_projections;
pub mod result_surfaces;
pub mod rpc;
pub mod todo;
pub mod tool_catalog;
pub mod tool_catalog_data;
pub mod tool_lifecycle;
pub mod wire_schema;
