//! First-party model-routing: candidate compilation, authorization, catalog
//! reconciliation, template supply and migration.

pub mod aa_index;
pub mod auto_discovery;
pub mod candidate;
pub mod capability_rank;
pub mod catalog;
pub mod catalog_overlay;
pub mod cli_catalog;
pub mod controls;
pub mod creator_identity;
mod curated_offering_profiles;
pub mod display_names;
pub mod domain;
pub mod envelope;
pub mod error;
pub mod headers;
pub mod health;
pub use health::{extract_provider_error_envelope, ProviderErrorEnvelope};
pub mod inference;
pub mod json_util;
pub mod locality;
pub mod media_capabilities;
pub mod migration;
pub mod model_defaults;
pub mod model_info;
pub mod native_route;
pub mod offering;
pub mod provider_capabilities;
pub mod providers;
pub mod rate_limit;
pub mod registration;
pub mod resilience;
pub mod revocation;
pub mod selection;
pub mod subscriptions;
pub mod traversal;
pub mod upstream_metadata;
