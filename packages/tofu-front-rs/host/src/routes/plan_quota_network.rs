//! Read-only first-party quota requests through the shared owner network.

use http::StatusCode;
use serde_json::Value;
use std::{future::Future, pin::Pin};

pub enum PlanQuotaEndpoint<'a> {
    OpenCodeGo,
    CommandCodeIdentity,
    CommandCodeCredits { organization: Option<&'a str> },
    CodexUsage { account_id: Option<&'a str> },
    ClaudeUsage,
    KimiUsage,
    GlmCodingUsage,
}

#[derive(Debug)]
pub enum PlanQuotaFailure {
    CredentialUnavailable,
    NetworkFailed,
    ResponseTooLarge,
    InvalidResponse,
    Http(StatusCode),
}

pub type PlanQuotaKey<'a> = Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>>;
pub type ReadPlanKey<'a> = dyn Fn() -> PlanQuotaKey<'a> + Send + Sync + 'a;

pub type PlanQuotaResult<'a> =
    Pin<Box<dyn Future<Output = Result<Value, PlanQuotaFailure>> + Send + 'a>>;

pub trait PlanQuotaNetwork: Send + Sync {
    fn fetch<'a, 'key: 'a>(
        &'a self,
        owner: u64,
        endpoint: PlanQuotaEndpoint<'a>,
        authorize: &'a ReadPlanKey<'key>,
    ) -> PlanQuotaResult<'a>;
}
