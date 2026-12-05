//! Pure-Rust model-routing domain, candidate compiler, migration, authorization,
//! catalog reconciliation, and template-supply engine.
//!
//! Built as both an embeddable `rlib` (zero `libpython` linkage when compiled
//! with `--no-default-features`) and the `tofu-model-routing-cli` binary +
//! persistent JSON-lines RPC daemon.

pub mod authorization;
pub mod bootstrap;
pub mod candidate;
pub mod catalog;
pub mod codex_grants;
pub mod controls;
pub mod creator_identity;
pub mod display_names;
pub mod domain;
pub mod envelope;
pub mod headers;
pub mod health;
pub mod inference;
pub mod json_util;
pub mod locality;
pub mod metadata_migration;
pub mod migration;
pub mod model_defaults;
pub mod native_route;
pub mod offering;
pub mod probe;
pub mod providers;
pub mod registration;
pub mod revocation;
pub mod rpc;
pub mod selection;
pub mod snapshot;
pub mod subscriptions;
pub mod template_supply;
pub mod traversal;
pub mod wire;
pub mod world_catalog;








