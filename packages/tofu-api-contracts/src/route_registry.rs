//! Hand-authored route registration table, organized by API domain under
//! `packages/tofu-api-contracts/src/route_registry/`.
//!
//! This is the single source for the generated `OPERATIONS` table and the
//! endpoint index; `contracts/api_v1.yaml` keeps the OpenAPI schemas and is
//! checked against this table. Regenerate consumers with `make contracts`.

use crate::generated_api_v1::Transport;

mod channels_and_router;
mod conversations;
mod devices_and_mcp;
mod media_and_knowledge;
mod pages_and_auth;
mod paper_and_research;
mod projects;
mod providers_and_billing;
mod tasks_and_ops;

#[derive(Clone, Copy, Debug)]
pub struct RouteRegistration {
    pub method: &'static str,
    pub path: Option<&'static str>,
    pub rule: &'static str,
    pub operation_id: Option<&'static str>,
    pub transport: Transport,
    pub response_contract: Option<&'static str>,
    pub raw_success: bool,
    pub summary: &'static str,
    pub tags: &'static [&'static str],
    pub scope: Option<&'static str>,
    pub public: Option<bool>,
    pub required_scopes: Option<&'static [&'static str]>,
    pub bridge: bool,
    pub documented: bool,
    pub owner: &'static str,
    pub handler: &'static str,
    pub native_owner: &'static [&'static str],
}

const DOMAIN_SLICES: &[&[RouteRegistration]] = &[
    pages_and_auth::ROUTES,
    conversations::ROUTES,
    projects::ROUTES,
    providers_and_billing::ROUTES,
    channels_and_router::ROUTES,
    paper_and_research::ROUTES,
    devices_and_mcp::ROUTES,
    media_and_knowledge::ROUTES,
    tasks_and_ops::ROUTES,
];

const TOTAL_ROUTES: usize = pages_and_auth::ROUTES.len()
    + conversations::ROUTES.len()
    + projects::ROUTES.len()
    + providers_and_billing::ROUTES.len()
    + channels_and_router::ROUTES.len()
    + paper_and_research::ROUTES.len()
    + devices_and_mcp::ROUTES.len()
    + media_and_knowledge::ROUTES.len()
    + tasks_and_ops::ROUTES.len();

const EMPTY_ROUTE: RouteRegistration = RouteRegistration {
    method: "",
    path: None,
    rule: "",
    operation_id: None,
    transport: Transport::Http,
    response_contract: None,
    raw_success: false,
    summary: "",
    tags: &[],
    scope: None,
    public: None,
    required_scopes: None,
    bridge: false,
    documented: false,
    owner: "",
    handler: "",
    native_owner: &[],
};

const fn concat_domain_routes() -> [RouteRegistration; TOTAL_ROUTES] {
    let mut out = [EMPTY_ROUTE; TOTAL_ROUTES];
    let mut dst = 0;
    let mut s = 0;
    while s < DOMAIN_SLICES.len() {
        let slice = DOMAIN_SLICES[s];
        let mut i = 0;
        while i < slice.len() {
            out[dst] = slice[i];
            dst += 1;
            i += 1;
        }
        s += 1;
    }
    out
}

static ALL_ROUTES: [RouteRegistration; TOTAL_ROUTES] = concat_domain_routes();

pub static ROUTES: &[RouteRegistration] = &ALL_ROUTES;
