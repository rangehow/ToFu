//! HTTP/OpenAPI v1 route registry, OpenAPI components, and generated API DTOs.
//!
//! Isolated as a dedicated leaf crate from `tofu-contracts` so modifying HTTP
//! routes or OpenAPI schemas never triggers recompilation of storage, engine,
//! project, or domain crates that do not serve HTTP.

pub mod generated_api_v1;
pub mod openapi_components;
pub mod route_registry;
pub mod wire;
