//! Readiness check port for an owner-confirmed registered service endpoint.
//! The server composes it with the shared owner-bound outbound route authority.

use http::StatusCode;
use std::{future::Future, pin::Pin};

#[derive(Debug)]
pub struct ResourceEndpointNetworkError;

pub struct ModelCatalogProbe<'a> {
    pub owner: u64,
    pub url: &'a str,
    pub wire_models: &'a [&'a str],
    pub bearer: Option<&'a str>,
    pub headers: &'a [(String, String)],
}

pub trait ResourceEndpointProbe: Send + Sync {
    fn status<'a>(
        &'a self,
        owner: u64,
        url: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<StatusCode, ResourceEndpointNetworkError>> + Send + 'a>>;

    fn has_model<'a>(
        &'a self,
        probe: ModelCatalogProbe<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<bool, ResourceEndpointNetworkError>> + Send + 'a>> {
        let _ = probe;
        Box::pin(async { Err(ResourceEndpointNetworkError) })
    }
}
