//! Readiness check port for an owner-confirmed registered service endpoint.
//! The server composes it with the shared owner-bound outbound route authority.

use http::StatusCode;
use std::{future::Future, pin::Pin};

#[derive(Debug)]
pub struct ResourceEndpointNetworkError;

pub trait ResourceEndpointProbe: Send + Sync {
    fn status<'a>(
        &'a self,
        owner: u64,
        url: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<StatusCode, ResourceEndpointNetworkError>> + Send + 'a>>;
}
