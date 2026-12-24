//! Runtime port for a reviewed, digest-pinned stateless service on Home.

use std::{future::Future, pin::Pin};
pub use tofu_resource_fabric::{
    changes::valid_change_id,
    oci_service::{OciService, OciServiceSpec},
};

#[derive(Debug)]
pub enum OciRuntimeFailure {
    Unavailable,
    UnsupportedEngine,
    ImageUnavailable,
    ImageDeclaresVolumes,
    ContainerConflict,
    ContainerExited,
}

pub trait OciRuntime: Send + Sync {
    fn ensure<'a>(
        &'a self,
        owner: u64,
        change: &'a str,
        spec: &'a OciServiceSpec,
    ) -> Pin<Box<dyn Future<Output = Result<OciService, OciRuntimeFailure>> + Send + 'a>>;
}
