//! Hand-authored route registration table, organized by API domain under
//! `packages/tofu-api-contracts/src/route_registry/`.
//!
//! This is the single source for the generated `OPERATIONS` table and the
//! endpoint index; `contracts/api_v1.yaml` keeps the OpenAPI schemas and is
//! checked against this table. Regenerate consumers with `make contracts`.

use crate::generated_api_v1::Transport;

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

// The first module normally owns the handler. Keep the native module order
// independent of that choice for handlers shared across domains.
struct Owner {
    primary: &'static str,
    modules: &'static [&'static str],
}

impl Owner {
    const fn primary(self, index: usize) -> Self {
        Self {
            primary: self.modules[index],
            ..self
        }
    }
}

macro_rules! owner {
    ($($module:literal),+ $(,)?) => {{
        const MODULES: &[&str] = &[$(concat!("packages/tofu-front-rs/host/src/", $module, ".rs")),+];
        Owner { primary: MODULES[0], modules: MODULES }
    }};
}

enum Access {
    Public,
    Require(&'static [&'static str]),
}

const fn route(method: &'static str, rule: &'static str, access: Access) -> RouteRegistration {
    let (public, required_scopes) = match access {
        Access::Public => (true, None),
        Access::Require(scopes) => (false, Some(scopes)),
    };
    // The documentation label is never used to authorize a request.
    let scope = match required_scopes {
        Some([first, ..]) => *first,
        _ => "",
    };
    RouteRegistration {
        method,
        rule,
        public: Some(public),
        required_scopes,
        scope: Some(scope),
        path: None,
        operation_id: None,
        transport: Transport::Http,
        response_contract: None,
        raw_success: false,
        summary: "",
        tags: &[],
        bridge: false,
        documented: true,
        owner: "",
        handler: "",
        native_owner: &[],
    }
}

const fn v4(method: &'static str, rule: &'static str, access: Access) -> RouteRegistration {
    route(method, rule, access).contract("tofu.api/v4")
}

impl RouteRegistration {
    const fn operation(self, id: &'static str) -> Self {
        Self {
            path: Some(self.rule),
            operation_id: Some(id),
            ..self
        }
    }

    const fn openapi_path(self, path: &'static str) -> Self {
        Self {
            path: Some(path),
            ..self
        }
    }

    const fn describe(self, tags: &'static [&'static str], summary: &'static str) -> Self {
        Self {
            tags,
            summary,
            ..self
        }
    }

    const fn contract(self, name: &'static str) -> Self {
        Self {
            response_contract: Some(name),
            ..self
        }
    }

    const fn raw_success(self) -> Self {
        Self {
            raw_success: true,
            ..self
        }
    }

    const fn websocket(self) -> Self {
        Self {
            transport: Transport::Websocket,
            ..self
        }
    }

    const fn scope(self, scope: Option<&'static str>) -> Self {
        Self { scope, ..self }
    }

    const fn undocumented(self) -> Self {
        Self {
            documented: false,
            scope: None,
            ..self
        }
    }

    const fn bridge(self) -> Self {
        Self {
            bridge: true,
            ..self
        }
    }

    const fn handler(self, owner: Owner, handler: &'static str) -> Self {
        Self {
            owner: owner.primary,
            native_owner: owner.modules,
            handler,
            ..self
        }
    }
}

mod channels_and_router;
mod conversations;
mod devices_and_mcp;
mod media_and_knowledge;
mod pages_and_auth;
mod paper_and_research;
mod projects;
mod providers_and_billing;
mod tasks_and_ops;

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

const TOTAL_ROUTES: usize = {
    let mut total = 0;
    let mut i = 0;
    while i < DOMAIN_SLICES.len() {
        total += DOMAIN_SLICES[i].len();
        i += 1;
    }
    total
};

const fn concat_domain_routes() -> [RouteRegistration; TOTAL_ROUTES] {
    let mut out = [DOMAIN_SLICES[0][0]; TOTAL_ROUTES];
    let mut dst = 0;
    let mut s = 0;
    while s < DOMAIN_SLICES.len() {
        let slice = DOMAIN_SLICES[s];
        let mut i = 0;
        while i < slice.len() {
            assert!(!slice[i].handler.is_empty(), "route missing handler");
            assert!(slice[i].path.is_some() == slice[i].operation_id.is_some());
            assert!(
                matches!(slice[i].public, Some(true))
                    || matches!(slice[i].required_scopes, Some(scopes) if !scopes.is_empty()),
                "non-public route must declare non-empty required_scopes"
            );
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
