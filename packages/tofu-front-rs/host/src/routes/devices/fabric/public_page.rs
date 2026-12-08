//! Runtime execution of an authorized Resource Fabric webpage export.

use super::{
    ceiling_tiers, inventory, list_node_records, load_config, now_millis, read_device_policy,
    read_node_row, read_observation, registered, NativeRoutes, NodeId, NodeManifest,
    RouteStorageError,
};
use crate::auth::AuthContext;
use crate::routes::{
    devices::{dispatch::CommandBinding, BRIDGE_SCOPE},
    json_bytes_response, require_owner_id, tenant_id_str, v4_bad_request, v4_conflict,
    v4_forbidden, v4_not_found, v4_storage_problem, v4_unauthorized,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use tofu_resource_fabric::network::{
    http_service::{self, ForwardProtocol, HttpService, PROTOCOL_MEDIA_TYPE},
    public_page::{
        public_web_shares, PeerPageRequest, PublicPage, PublicPageReply, PublicWebPlacement,
        PublicWebScope, DELEGATION_FEATURE, PEER_PAGE_PATH, STREAM_MEDIA_TYPE,
    },
    tcp_service::{self, TcpService},
    NetworkServiceExport,
};
use tofu_resource_fabric::{
    changes, command_services::CommandServices, domain::Inventory, ServiceId,
};
#[cfg(target_os = "linux")]
use tofu_resource_fabric::{
    changes::{
        public_web_approval, DelegatedPublicWebGrant, PublicWebApproval, PublicWebReview,
        PublicWebReviewReason,
    },
    error::{codes, FabricError},
    network::public_page::{place_public_page_for, PublicWebRead, PublicWebShare},
    network::{NetworkTopology, ReachabilityState},
    workspace_execution::{CommandServiceReviews, NamedServiceReview},
};

pub(super) type LiveBindings = BTreeMap<NodeId, (CommandBinding, String)>;

type LiveProvider = (CommandBinding, NodeManifest, String);

/// Pairing credentials, device ceilings and observations captured together for
/// one owner's read-only placement request.
pub(super) struct EgressEvidence {
    owner: i64,
    nodes: BTreeMap<NodeId, EgressNode>,
}

struct EgressNode {
    credential: String,
    allowed: bool,
    manifest: Option<NodeManifest>,
}

impl EgressEvidence {
    pub(super) fn new(owner: i64) -> Self {
        Self {
            owner,
            nodes: BTreeMap::new(),
        }
    }

    pub(super) fn record(
        &mut self,
        node: NodeId,
        credential: &str,
        allowed: bool,
        manifest: Option<&NodeManifest>,
    ) {
        self.nodes.insert(
            node,
            EgressNode {
                credential: credential.to_owned(),
                allowed,
                manifest: manifest.cloned(),
            },
        );
    }

    fn matches(&self, owner: i64, tenant: &str) -> bool {
        self.owner == owner && tenant.is_empty()
    }

    pub(super) fn belongs_to(&self, node: &NodeId, credential: &str) -> bool {
        self.nodes
            .get(node)
            .is_some_and(|entry| entry.credential == credential)
    }

    fn provider(&self, routes: &NativeRoutes, node: &NodeId) -> Option<LiveProvider> {
        let entry = self.nodes.get(node)?;
        if !entry.allowed {
            return None;
        }
        let manifest = entry.manifest.as_ref()?;
        let binding =
            connected_egress_binding(routes, self.owner, "", node.as_str(), &entry.credential)?;
        Some((binding, manifest.clone(), entry.credential.clone()))
    }
}

#[derive(Clone, Copy)]
struct EgressTargets<'a> {
    pages: &'a [PublicPage],
    named_http: &'a BTreeSet<ServiceId>,
    named_tcp: &'a BTreeSet<ServiceId>,
}

#[derive(Clone, Copy)]
struct WebRead {
    prefers_stream: bool,
    shared_export: bool,
    owner_review: bool,
}

impl WebRead {
    #[cfg(target_os = "linux")]
    fn command(shared_export: bool) -> Self {
        Self {
            prefers_stream: true,
            shared_export,
            owner_review: false,
        }
    }
}

struct SelectedWebProvider {
    binding: CommandBinding,
    node: NodeId,
    credential: String,
    scope: PublicWebScope,
    stream: bool,
    delegated: bool,
}

enum WebReply {
    Buffered(PublicPageReply),
    #[cfg(unix)]
    Stream(BoxBody),
    #[cfg(target_os = "linux")]
    ApprovalRequired(PublicWebReview),
}

impl NativeRoutes {
    #[cfg(target_os = "linux")]
    pub(crate) async fn admit_home_command_network(
        &self,
        owner: i64,
        services: &tofu_resource_fabric::network::relay_socket::CommandNetworkRequest,
    ) -> std::io::Result<BTreeSet<ServiceId>> {
        if services.ids.is_empty() && services.pages.is_empty() {
            return Ok(BTreeSet::new());
        }
        let home = NodeId::parse("home").expect("stable Home identity");
        let (config, _) = load_config(self, owner)
            .await
            .map_err(|_| std::io::Error::other("Home service permissions are unavailable."))?;
        let admission = self
            .command_network_admission(owner, &config, &home, None, services, None, false, None)
            .await?;
        if !admission.reviews.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                CommandServiceReviews(admission.reviews),
            ));
        }
        Ok(admission.http)
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn command_service_reviews(
        &self,
        owner: i64,
        source: Option<(&NodeId, &str)>,
        pages: Vec<PublicPage>,
        named_http: &BTreeSet<ServiceId>,
        named_tcp: &BTreeSet<ServiceId>,
        config: &Map<String, Value>,
        inventory: Option<&Inventory>,
        evidence: Option<&EgressEvidence>,
    ) -> std::io::Result<Vec<PublicWebReview>> {
        let pages: BTreeMap<_, _> = pages
            .into_iter()
            .map(|page| (page.target().to_owned(), page))
            .collect();
        let pages: Vec<_> = pages.into_values().collect();
        let targets = EgressTargets {
            pages: &pages,
            named_http,
            named_tcp,
        };
        let (missing, tcp_error) = self
            .check_command_routes(owner, source, targets, config, evidence)
            .await?;
        let reviews = if missing.is_empty() {
            Vec::new()
        } else {
            let current;
            let inventory = match inventory {
                Some(inventory) => inventory,
                None => {
                    current = super::build_inventory(self, owner, config)
                        .await
                        .map_err(|_| {
                            std::io::Error::other("The shared webpage inventory is unavailable.")
                        })?
                        .map_err(std::io::Error::other)?;
                    &current
                }
            };
            let home = &inventory.home.node_id;
            let consumer = source.map_or(home, |(node, _)| node);
            let now = now_millis() as f64 / 1000.0;
            let topology = NetworkTopology::build(inventory, now).map_err(std::io::Error::other)?;
            missing
                .into_iter()
                .map(|page| {
                    public_route_requirement(config, home, consumer, page, &topology, now)
                        .map_err(std::io::Error::other)
                })
                .collect::<std::io::Result<_>>()?
        };
        if let Some(error) = tcp_error {
            return Err(std::io::Error::other(error));
        }
        Ok(reviews)
    }

    /// Execute a request from the authenticated Home runtime. Read the live
    /// grant, device ceiling, and credential-bound observation before dispatch.
    #[cfg(target_os = "linux")]
    pub(crate) async fn read_shared_public_page(
        &self,
        owner: i64,
        page: &PublicPage,
    ) -> Result<PublicWebRead<PublicPageReply>, RouteStorageError> {
        match self
            .read_public_web_for(
                owner,
                "",
                None,
                page,
                WebRead {
                    prefers_stream: false,
                    shared_export: false,
                    owner_review: true,
                },
            )
            .await?
        {
            Some(WebReply::Buffered(reply)) => Ok(PublicWebRead::Response(reply)),
            Some(WebReply::ApprovalRequired(review)) => {
                Ok(PublicWebRead::ApprovalRequired { review })
            }
            _ => Ok(PublicWebRead::Unavailable),
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn open_shared_public_page(
        &self,
        owner: i64,
        page: &PublicPage,
    ) -> std::io::Result<PublicWebRead<BoxBody>> {
        let reply = self
            .read_public_web_for(
                owner,
                "",
                None,
                page,
                WebRead {
                    prefers_stream: true,
                    shared_export: false,
                    owner_review: true,
                },
            )
            .await
            .map_err(|_| std::io::Error::other("The shared webpage inventory is unavailable."))?;
        let reply = match reply {
            Some(WebReply::Stream(body)) => return Ok(PublicWebRead::Response(body)),
            Some(WebReply::ApprovalRequired(review)) => {
                return Ok(PublicWebRead::ApprovalRequired { review })
            }
            Some(WebReply::Buffered(reply)) => reply,
            None => return Ok(PublicWebRead::Unavailable),
        };
        let Some((head, body)) = reply.into_complete_body()? else {
            return Ok(PublicWebRead::Unavailable);
        };
        let mut bytes = head.encode()?;
        bytes.extend(body);
        Ok(PublicWebRead::Response(crate::full_body(
            bytes::Bytes::from(bytes),
        )))
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn check_command_web(
        &self,
        owner: i64,
        source: Option<(&NodeId, &str)>,
        pages: Vec<PublicPage>,
    ) -> std::io::Result<()> {
        if pages.is_empty() {
            return Ok(());
        }
        let (config, _) = load_config(self, owner)
            .await
            .map_err(|_| std::io::Error::other("The shared webpage inventory is unavailable."))?;
        let targets = EgressTargets {
            pages: &pages,
            named_http: &BTreeSet::new(),
            named_tcp: &BTreeSet::new(),
        };
        let (missing, _) = self
            .check_command_routes(owner, source, targets, &config, None)
            .await?;
        if let Some(page) = missing.first() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "No authorized webpage route is available to the command for {}.",
                    page.target()
                ),
            ));
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    async fn check_command_routes<'a>(
        &self,
        owner: i64,
        source: Option<(&NodeId, &str)>,
        targets: EgressTargets<'a>,
        config: &Map<String, Value>,
        evidence: Option<&EgressEvidence>,
    ) -> std::io::Result<(Vec<&'a PublicPage>, Option<FabricError>)> {
        let EgressTargets {
            pages,
            named_http,
            named_tcp,
        } = targets;
        if pages.is_empty() && named_http.is_empty() && named_tcp.is_empty() {
            return Ok((Vec::new(), None));
        }
        let home = NodeId::parse("home").expect("stable Home identity");
        let consumer = source.map_or(&home, |(id, _)| id);
        let no_routes = || {
            if let Some(id) = named_http.first() {
                return Err(command_http_unavailable(id));
            }
            Ok((
                pages.iter().collect(),
                named_tcp
                    .first()
                    .map(|id| super::tcp::missing_tcp_route(consumer, id)),
            ))
        };
        let read = WebRead::command(source.is_some());
        let Some((inventory, bindings)) = self
            .web_service_inventory(
                owner,
                "",
                source,
                targets,
                read.shared_export,
                &BTreeSet::new(),
                config,
                evidence,
            )
            .await
            .map_err(|_| {
                if !named_http.is_empty() {
                    std::io::Error::other("The shared HTTP service inventory is unavailable.")
                } else if !pages.is_empty() {
                    std::io::Error::other("The shared webpage inventory is unavailable.")
                } else {
                    std::io::Error::other(FabricError::new(
                        codes::NETWORK_UNAVAILABLE,
                        "The TCP service inventory is unavailable.",
                    ))
                }
            })?
        else {
            return no_routes();
        };
        let now = now_millis() as f64 / 1000.0;
        let web = (!pages.is_empty())
            .then(|| PublicWebPlacement::new(&inventory, now))
            .transpose();
        let Ok(web) = web else {
            return no_routes();
        };
        let topology;
        let routes = if let Some(web) = &web {
            web.topology()
        } else {
            let Ok(index) = NetworkTopology::build(&inventory, now) else {
                return no_routes();
            };
            topology = index;
            &topology
        };
        if !named_http.is_empty() {
            let http = http_service::HttpServicePlacement::new(&inventory, routes, now);
            for id in named_http {
                let route = http.place_for(consumer, id, read.shared_export, |provider| {
                    bindings
                        .get(provider)
                        .is_some_and(|(binding, _)| self.supports_named_http(binding))
                });
                if route.is_none() {
                    return Err(command_http_unavailable(id));
                }
            }
        }
        let tcp_error = named_tcp.iter().find_map(|id| {
            tcp_service::place_tcp_service_with_topology(
                &inventory,
                routes,
                consumer,
                id,
                now,
                |provider| {
                    bindings.get(provider).is_some_and(|(binding, _)| {
                        self.desktop_commands
                            .web_feature_available(binding, tcp_service::FEATURE)
                    })
                },
            )
            .is_none()
            .then(|| super::tcp::missing_tcp_route(consumer, id))
        });
        let missing = web.map_or_else(Vec::new, |placement| {
            let mut checked = BTreeSet::new();
            pages
                .iter()
                .filter(|page| {
                    checked.insert(page.target().to_owned())
                        && self
                            .select_public_web_route(&placement, &bindings, consumer, page, read)
                            .is_none()
                })
                .collect()
        });
        Ok((missing, tcp_error))
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn command_web_provider_in_config(
        &self,
        owner: i64,
        source: Option<(&NodeId, &str)>,
        page: &PublicPage,
        config: &Map<String, Value>,
        evidence: &EgressEvidence,
    ) -> Result<Option<NodeId>, RouteStorageError> {
        self.select_public_web_provider(
            owner,
            "",
            source,
            page,
            WebRead::command(source.is_some()),
            &BTreeSet::new(),
            config,
            Some(evidence),
        )
        .await
        .map(|provider| provider.map(|provider| provider.node))
    }

    async fn read_public_web_for(
        &self,
        owner: i64,
        tenant: &str,
        source: Option<(&NodeId, &str)>,
        page: &PublicPage,
        read: WebRead,
    ) -> Result<Option<WebReply>, RouteStorageError> {
        if owner <= 0 {
            return Ok(None);
        }
        let mut failed = BTreeSet::new();
        loop {
            if !failed.is_empty() && !paired_reader_is_current(self, owner, tenant, source).await? {
                return Ok(None);
            }
            let (config, _) = load_config(self, owner).await?;
            let Some(provider) = self
                .select_public_web_provider(
                    owner, tenant, source, page, read, &failed, &config, None,
                )
                .await?
            else {
                #[cfg(target_os = "linux")]
                if read.owner_review && failed.is_empty() {
                    return self
                        .home_public_read_review(owner, page, &config)
                        .await
                        .map(|review| review.map(WebReply::ApprovalRequired));
                }
                return Ok(None);
            };
            #[cfg(unix)]
            if provider.stream {
                let link = crate::routes::desktop_workspace::Link {
                    owner,
                    tenant: tenant.into(),
                    node: provider.node.to_string(),
                    credential: provider.credential,
                };
                match self
                    .workspace_bridge
                    .open_web_read(
                        self.desktop_commands.clone(),
                        link,
                        provider.scope.feature(),
                        page.target(),
                        provider.delegated,
                    )
                    .await
                {
                    Ok(Some(body)) => return Ok(Some(WebReply::Stream(body))),
                    Ok(None) => {
                        failed.insert(provider.node);
                        continue;
                    }
                    Err(_) => return Ok(None),
                }
            }
            match self
                .desktop_commands
                .read_public_page(provider.binding, page, provider.scope, provider.delegated)
                .await
            {
                Ok(Some(reply)) => return Ok(Some(WebReply::Buffered(reply))),
                Ok(None) => {
                    failed.insert(provider.node);
                }
                Err(_) => return Ok(None),
            }
        }
    }

    #[cfg(target_os = "linux")]
    async fn home_public_read_review(
        &self,
        owner: i64,
        page: &PublicPage,
        config: &Map<String, Value>,
    ) -> Result<Option<PublicWebReview>, RouteStorageError> {
        let home = NodeId::parse("home").expect("stable Home identity");
        let now = now_millis() as f64 / 1000.0;
        if public_web_approval(config, &home, &home, page, now).map_err(super::integrity_err)?
            != PublicWebApproval::Missing
        {
            return Ok(None);
        }
        let share = PublicWebShare::parse(page.target(), PublicWebScope::Page)
            .expect("parsed exact public page");
        let grant = DelegatedPublicWebGrant {
            target: share.target().into(),
            paired_nodes: false,
            from_site: false,
        };
        let mut exports = Vec::new();
        let mut providers = available_web_providers(self, owner, "", None).await?;
        providers.retain(|(binding, manifest, _)| {
            if !self
                .desktop_commands
                .web_feature_available(binding, DELEGATION_FEATURE)
                || !self
                    .desktop_commands
                    .public_web_scope_available(binding, share.scope())
            {
                return false;
            }
            grant.project_provider(&share, &home, manifest.node.id.clone(), &mut exports);
            true
        });
        let Some((inventory, _)) = self
            .egress_inventory_from_live(owner, None, exports, providers, None)
            .await?
        else {
            return Ok(None);
        };
        // Check what the exact grant would unlock without persisting it or
        // sending a request to an unapproved provider.
        Ok(
            place_public_page_for(&inventory, &home, page, |_, _, _| true, false, now)
                .ok()
                .map(|_| {
                    PublicWebReview::new(page, &home, &home, PublicWebReviewReason::ShareMissing)
                }),
        )
    }

    async fn select_public_web_provider(
        &self,
        owner: i64,
        tenant: &str,
        source: Option<(&NodeId, &str)>,
        page: &PublicPage,
        read: WebRead,
        failed: &BTreeSet<NodeId>,
        config: &Map<String, Value>,
        evidence: Option<&EgressEvidence>,
    ) -> Result<Option<SelectedWebProvider>, RouteStorageError> {
        let targets = EgressTargets {
            pages: std::slice::from_ref(page),
            named_http: &BTreeSet::new(),
            named_tcp: &BTreeSet::new(),
        };
        let Some((inventory, mut bindings)) = self
            .web_service_inventory(
                owner,
                tenant,
                source,
                targets,
                read.shared_export,
                failed,
                config,
                evidence,
            )
            .await?
        else {
            return Ok(None);
        };
        let now = now_millis() as f64 / 1000.0;
        let Ok(placement) = PublicWebPlacement::new(&inventory, now) else {
            return Ok(None);
        };
        let consumer = source.map_or(&inventory.home.node_id, |(id, _)| id);
        let Some((node, scope, delegated)) =
            self.select_public_web_route(&placement, &bindings, consumer, page, read)
        else {
            return Ok(None);
        };
        let Some((binding, credential)) = bindings.remove(&node) else {
            return Ok(None);
        };
        let stream =
            read.prefers_stream && self.desktop_commands.public_web_stream_available(&binding);
        Ok(Some(SelectedWebProvider {
            binding,
            node,
            credential,
            scope,
            stream,
            delegated,
        }))
    }

    fn select_public_web_route(
        &self,
        placement: &PublicWebPlacement<'_>,
        bindings: &LiveBindings,
        consumer: &NodeId,
        page: &PublicPage,
        read: WebRead,
    ) -> Option<(NodeId, PublicWebScope, bool)> {
        let select = |stream: bool| {
            placement
                .place_for(
                    consumer,
                    page,
                    |provider, scope, delegated| {
                        bindings.get(provider).is_some_and(|(binding, _)| {
                            self.desktop_commands
                                .public_web_scope_available(binding, scope)
                                && (!delegated
                                    || self
                                        .desktop_commands
                                        .web_feature_available(binding, DELEGATION_FEATURE))
                                && (!stream
                                    || self.desktop_commands.public_web_stream_available(binding))
                        })
                    },
                    read.shared_export,
                )
                .ok()
        };
        let (decision, scope, delegated) = read
            .prefers_stream
            .then(|| select(true))
            .flatten()
            .or_else(|| select(false))?;
        Some((decision.provider_node_id, scope, delegated))
    }

    /// Project only the web services requested by this read or admission.
    /// Public pages covered by one site share reuse its provider declarations.
    async fn web_service_inventory(
        &self,
        owner: i64,
        tenant: &str,
        source: Option<(&NodeId, &str)>,
        targets: EgressTargets<'_>,
        shared_export: bool,
        failed: &BTreeSet<NodeId>,
        config: &Map<String, Value>,
        evidence: Option<&EgressEvidence>,
    ) -> Result<Option<(Inventory, LiveBindings)>, RouteStorageError> {
        if owner <= 0 {
            return Ok(None);
        }
        let evidence = evidence.filter(|view| view.matches(owner, tenant));
        let exports: Vec<NetworkServiceExport> =
            registered::config_list(config, "network_exports").map_err(super::integrity_err)?;
        let scopes: BTreeMap<_, _> = targets
            .pages
            .iter()
            .flat_map(public_web_shares)
            .map(|scope| (scope.target().to_owned(), scope))
            .collect();
        let tcp_home = (!targets.named_tcp.is_empty())
            .then(|| NodeId::parse("home").expect("stable Home identity"));
        let mut exports: Vec<_> = exports
            .into_iter()
            .filter(|export| {
                if failed.contains(&export.provider_node_id) {
                    return false;
                }
                if let Some(home) = &tcp_home {
                    if TcpService::from_export(export)
                        .is_some_and(|service| targets.named_tcp.contains(service.id()))
                    {
                        return tcp_service::allows_consumer(
                            export,
                            source.map_or(home, |(id, _)| id),
                            home,
                        );
                    }
                }
                (scopes
                    .get(&export.target)
                    .is_some_and(|scope| scope.matches_export(export))
                    || (!targets.named_http.is_empty()
                        && HttpService::from_export(export)
                            .is_some_and(|service| targets.named_http.contains(service.id()))))
                    && source.is_none_or(|(id, _)| {
                        export.allows_consumer(id)
                            && (shared_export || export.provider_node_id != *id)
                    })
            })
            .collect();
        let grants = if scopes.is_empty() {
            Vec::new()
        } else {
            changes::delegated_public_web(config).map_err(super::integrity_err)?
        };
        let scopes_following_delegation: Vec<_> = grants
            .iter()
            .filter_map(|grant| {
                if !tenant.is_empty() || (source.is_some() && !grant.paired_nodes) {
                    return None;
                }
                scopes.get(&grant.target).map(|scope| (grant, scope))
            })
            .collect();
        if scopes_following_delegation.is_empty() {
            if exports.is_empty() {
                return Ok(None);
            }
            self.egress_provider_inventory(owner, tenant, source, exports, evidence)
                .await
        } else {
            let home = NodeId::parse("home").expect("stable Home identity");
            let pinned_nodes: BTreeSet<_> = exports
                .iter()
                .map(|export| export.provider_node_id.clone())
                .collect();
            let mut providers = Vec::new();
            for (binding, manifest, credential) in
                available_web_providers(self, owner, tenant, evidence).await?
            {
                let node = &manifest.node.id;
                if failed.contains(node)
                    || (!shared_export && source.is_some_and(|(consumer, _)| consumer == node))
                {
                    continue;
                }
                let before = exports.len();
                if self
                    .desktop_commands
                    .web_feature_available(&binding, DELEGATION_FEATURE)
                {
                    for (grant, scope) in &scopes_following_delegation {
                        if self
                            .desktop_commands
                            .public_web_scope_available(&binding, grant.provider_scope(scope))
                        {
                            grant.project_provider(scope, &home, node.clone(), &mut exports);
                        }
                    }
                }
                if pinned_nodes.contains(node) || exports.len() > before {
                    providers.push((binding, manifest, credential));
                }
            }
            self.egress_inventory_from_live(owner, source, exports, providers, evidence)
                .await
        }
    }

    pub(super) async fn egress_provider_inventory(
        &self,
        owner: i64,
        tenant: &str,
        source: Option<(&NodeId, &str)>,
        exports: Vec<NetworkServiceExport>,
        evidence: Option<&EgressEvidence>,
    ) -> Result<Option<(Inventory, LiveBindings)>, RouteStorageError> {
        let providers: BTreeSet<_> = exports
            .iter()
            .map(|export| &export.provider_node_id)
            .collect();
        if let Some(evidence) = evidence.filter(|view| view.matches(owner, tenant)) {
            let live = providers
                .into_iter()
                .filter_map(|id| evidence.provider(self, id))
                .collect();
            return self
                .egress_inventory_from_live(owner, source, exports, live, Some(evidence))
                .await;
        }
        let (policy, _) = read_device_policy(self, owner).await?;
        let mut live = Vec::new();
        for node_id in providers {
            let id = node_id.as_str();
            let Some((node, _)) = read_node_row(self, owner, id).await? else {
                continue;
            };
            if let Some(provider) = live_provider(self, owner, tenant, id, &node, &policy).await? {
                live.push(provider);
            }
        }
        self.egress_inventory_from_live(owner, source, exports, live, None)
            .await
    }

    async fn egress_inventory_from_live(
        &self,
        owner: i64,
        source: Option<(&NodeId, &str)>,
        exports: Vec<NetworkServiceExport>,
        providers: Vec<LiveProvider>,
        evidence: Option<&EgressEvidence>,
    ) -> Result<Option<(Inventory, LiveBindings)>, RouteStorageError> {
        let mut bindings = BTreeMap::new();
        let mut native_nodes = Vec::new();
        let mut manifests = Vec::new();
        for (binding, manifest, credential) in providers {
            let node_id = manifest.node.id.clone();
            manifests.push(manifest);
            native_nodes.push(project_live_node(
                &node_id,
                BTreeSet::from(["egress".into()]),
            ));
            bindings.insert(node_id, (binding, credential));
        }
        if let Some((id, credential)) = source {
            if evidence.is_some_and(|view| !view.belongs_to(id, credential)) {
                return Ok(None);
            }
            if let Some((_, current)) = bindings.get(id) {
                if current != credential {
                    return Ok(None);
                }
            } else {
                if let Some(view) = evidence {
                    manifests.extend(view.nodes.get(id).and_then(|node| node.manifest.clone()));
                } else if let Some((observation, _)) =
                    read_observation(self, owner, id.as_str()).await?
                {
                    if observation.credential_id == credential {
                        manifests.push(observation.manifest);
                    }
                }
                native_nodes.push(project_live_node(id, BTreeSet::new()));
            }
        }
        if bindings.is_empty() {
            return Ok(None);
        }
        let now = now_millis() as f64 / 1000.0;
        let network_config = Map::from_iter([("network_exports".into(), json!(exports))]);
        let inventory = registered::project(&network_config, native_nodes, manifests, now)
            .map_err(super::integrity_err)?;
        Ok(Some((inventory, bindings)))
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn open_shared_http_service(
        &self,
        owner: i64,
        id: &ServiceId,
    ) -> std::io::Result<PublicWebRead<BoxBody, NamedServiceReview>> {
        let (config, _) = load_config(self, owner).await.map_err(|_| {
            std::io::Error::other("The shared HTTP service inventory is unavailable.")
        })?;
        let response = self
            .open_http_service_for(owner, "", None, id, false, Some(&config))
            .await
            .map_err(|_| {
                std::io::Error::other("The shared HTTP service inventory is unavailable.")
            })?;
        if let Some(body) = response {
            return Ok(PublicWebRead::Response(body));
        }
        Ok(
            match self.named_http_read_review(owner, id, &config).await {
                Some(review) => PublicWebRead::ApprovalRequired { review },
                None => PublicWebRead::Unavailable,
            },
        )
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn command_http_provider(
        &self,
        owner: i64,
        source: Option<(&NodeId, &str)>,
        id: &ServiceId,
        config: &Map<String, Value>,
        evidence: &EgressEvidence,
    ) -> std::io::Result<(NodeId, HttpService)> {
        self.select_http_service_in_config(
            owner,
            "",
            source,
            id,
            source.is_some(),
            &BTreeSet::new(),
            config,
            Some(evidence),
        )
        .await
        .map_err(|_| std::io::Error::other("The shared HTTP service inventory is unavailable."))?
        .map(|(provider, service, _)| (provider, service))
        .ok_or_else(|| command_http_unavailable(id))
    }

    #[cfg(unix)]
    fn supports_named_http(&self, binding: &CommandBinding) -> bool {
        self.desktop_commands.public_web_stream_available(binding)
            && self
                .desktop_commands
                .web_feature_available(binding, http_service::FEATURE)
    }

    #[cfg(unix)]
    async fn open_http_service_for(
        &self,
        owner: i64,
        tenant: &str,
        source: Option<(&NodeId, &str)>,
        id: &ServiceId,
        shared_export: bool,
        mut initial_config: Option<&Map<String, Value>>,
    ) -> Result<Option<BoxBody>, RouteStorageError> {
        let mut failed = BTreeSet::new();
        loop {
            if !failed.is_empty() && !paired_reader_is_current(self, owner, tenant, source).await? {
                return Ok(None);
            }
            let config;
            let current = match initial_config.take() {
                Some(config) => config,
                None => {
                    config = load_config(self, owner).await?.0;
                    &config
                }
            };
            let Some((node, service, link)) = self
                .select_http_service_in_config(
                    owner,
                    tenant,
                    source,
                    id,
                    shared_export,
                    &failed,
                    current,
                    None,
                )
                .await?
            else {
                return Ok(None);
            };
            match self
                .workspace_bridge
                .open_web_read(
                    self.desktop_commands.clone(),
                    link,
                    http_service::FEATURE,
                    service.target(),
                    false,
                )
                .await
            {
                Ok(Some(body)) => return Ok(Some(body)),
                Ok(None) => {
                    failed.insert(node);
                }
                Err(_) => return Ok(None),
            }
        }
    }

    #[cfg(unix)]
    pub(super) async fn select_http_service_in_config(
        &self,
        owner: i64,
        tenant: &str,
        source: Option<(&NodeId, &str)>,
        id: &ServiceId,
        shared_export: bool,
        failed: &BTreeSet<NodeId>,
        config: &Map<String, Value>,
        evidence: Option<&EgressEvidence>,
    ) -> Result<
        Option<(NodeId, HttpService, crate::routes::desktop_workspace::Link)>,
        RouteStorageError,
    > {
        let targets = EgressTargets {
            pages: &[],
            named_http: &[id.clone()].into(),
            named_tcp: &BTreeSet::new(),
        };
        let Some((mut inventory, mut bindings)) = self
            .web_service_inventory(
                owner,
                tenant,
                source,
                targets,
                shared_export,
                failed,
                config,
                evidence,
            )
            .await?
        else {
            return Ok(None);
        };
        bindings.retain(|_, (binding, _)| self.supports_named_http(binding));
        inventory
            .network_exports
            .retain(|export| bindings.contains_key(&export.provider_node_id));
        let consumer = source.map_or(&inventory.home.node_id, |(node, _)| node);
        let now = now_millis() as f64 / 1000.0;
        let Some((node, service)) =
            http_service::place_http_service(&inventory, consumer, id, shared_export, now)
        else {
            return Ok(None);
        };
        Ok(bindings.remove(&node).map(|(_, credential)| {
            let link = crate::routes::desktop_workspace::Link {
                owner,
                tenant: tenant.into(),
                node: node.to_string(),
                credential,
            };
            (node, service, link)
        }))
    }
}

#[cfg(target_os = "linux")]
fn command_http_unavailable(id: &ServiceId) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        format!(
            "No authorized HTTP route is available to the command for {}.",
            http_service::address(id)
        ),
    )
}

#[cfg(target_os = "linux")]
pub(super) fn public_route_requirement(
    config: &Map<String, Value>,
    home: &NodeId,
    consumer: &NodeId,
    page: &PublicPage,
    topology: &NetworkTopology,
    now: f64,
) -> tofu_resource_fabric::error::Result<PublicWebReview> {
    let target = page.target();
    match topology.state(consumer, target, now) {
        ReachabilityState::PolicyDenied => {
            return Err(FabricError::new(
                codes::POLICY_DENIED,
                format!("Network policy denies {target} from {consumer}."),
            ))
        }
        ReachabilityState::AuthRequired => {
            return Err(FabricError::new(
                codes::AUTH_REQUIRED,
                format!("The site requires authentication for {target} from {consumer}."),
            ))
        }
        _ => {}
    }
    let reason = match public_web_approval(config, home, consumer, page, now).map_err(|_| {
        FabricError::new(codes::NETWORK_UNAVAILABLE, "The shared webpage permissions are unavailable.")
    })? {
        PublicWebApproval::Approved => return Err(FabricError::new(codes::NETWORK_UNAVAILABLE, format!(
            "The public webpage is approved for {consumer}, but no provider is currently eligible for {target}."
        ))),
        PublicWebApproval::Restricted => return Err(FabricError::new(
            codes::POLICY_DENIED, format!("The configured public webpage export policy denies {target} from {consumer}."),
        )),
        PublicWebApproval::Missing => PublicWebReviewReason::ShareMissing,
        PublicWebApproval::HomeOnlySite { follows_delegation } => {
            return Ok(PublicWebReview::page_from_site(page, home, consumer, follows_delegation));
        }
        PublicWebApproval::HomeOnlyPage => {
            return Ok(PublicWebReview::audience_for_existing_page(page, home, consumer));
        }
    };
    Ok(PublicWebReview::new(page, home, consumer, reason))
}

fn project_live_node(id: &NodeId, tiers: BTreeSet<String>) -> inventory::NativeNodeProjection {
    inventory::NativeNodeProjection {
        node_id: id.clone(),
        name: id.to_string(),
        online: true,
        labels: BTreeSet::new(),
        roots: Vec::new(),
        model_services: Vec::new(),
        compute: Vec::new(),
        tiers,
        read_write: false,
    }
}

/// Borrow an authorized public page route as a current paired node. Pairing
/// metadata and consumer policy are loaded separately from the provider's poll.
pub(in crate::routes::devices) async fn peer_public_page(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let path = PEER_PAGE_PATH;
    let Some((principal, owner)) =
        principal.and_then(|value| require_owner_id(Some(value)).map(|owner| (value, owner)))
    else {
        return v4_unauthorized(method, path, request_id);
    };
    let tenant = tenant_id_str(Some(principal));
    let forbidden = || {
        v4_forbidden(
            method,
            "An active pairing with this Home is required.",
            path,
            request_id,
        )
    };
    if !principal.scopes.contains(BRIDGE_SCOPE) || !tenant.is_empty() || !cfg!(target_os = "linux")
    {
        return forbidden();
    }
    let bad_page = || {
        v4_bad_request(
            method,
            "Provide the requesting node and a public HTTP(S) URL or a tofu://service address.",
            path,
            request_id,
        )
    };
    let Ok(request) = serde_json::from_slice::<PeerPageRequest>(body) else {
        return bad_page();
    };
    if request.node_id.as_str() == "home" {
        return forbidden();
    }
    let storage = |error| v4_storage_problem(method, error, path, request_id, false);
    let source = Some((&request.node_id, principal.key_id.as_str()));
    match paired_reader_is_current(routes, owner, &tenant, source).await {
        Ok(true) => {}
        Ok(false) => return forbidden(),
        Err(error) => return storage(&error),
    }
    let unavailable = || {
        v4_not_found(
            method,
            "No authorized paired node can read this public page.",
            path,
            request_id,
        )
    };
    let accept = headers
        .get(http::header::ACCEPT)
        .and_then(|value| value.to_str().ok());
    let accepts = |media_type| {
        accept.is_some_and(|value| value.split(',').any(|entry| entry.trim() == media_type))
    };
    if accepts(PROTOCOL_MEDIA_TYPE) {
        let Some(id) = http_service::parse_address(&request.url) else {
            return bad_page();
        };
        let (config, _) = match load_config(routes, owner).await {
            Ok(config) => config,
            Err(error) => return storage(&error),
        };
        let exports = match registered::config_list(&config, "network_exports") {
            Ok(exports) => exports,
            Err(error) => return storage(&super::integrity_err(error)),
        };
        let home = NodeId::parse("home").expect("stable Home identity");
        let now = now_millis() as f64 / 1000.0;
        let protocol = match CommandServices::approved_named_protocols(
            &[id].into(),
            &exports,
            &home,
            &request.node_id,
            now,
        ) {
            Ok((http, _)) if !http.is_empty() => Some(ForwardProtocol::Http),
            Ok((_, tcp)) if !tcp.is_empty() => Some(ForwardProtocol::Tcp),
            Ok(_) => None,
            Err(_) => {
                return v4_conflict(
                    method,
                    "Use distinct IDs for HTTP and TCP services approved for this node.",
                    path,
                    request_id,
                );
            }
        };
        return json_bytes_response(
            method,
            StatusCode::OK,
            serde_json::to_vec(&protocol).expect("forward protocol serializes"),
            Some("no-store"),
            &[(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static(PROTOCOL_MEDIA_TYPE),
            )],
        );
    }
    let prefers_stream = accepts(STREAM_MEDIA_TYPE);
    #[cfg(unix)]
    if let Some(id) = http_service::parse_address(&request.url) {
        if !prefers_stream {
            return v4_bad_request(
                method,
                "Named HTTP services require a streaming response.",
                path,
                request_id,
            );
        }
        return match routes
            .open_http_service_for(owner, &tenant, source, &id, request.shared_export, None)
            .await
        {
            Ok(Some(body)) => web_stream_response(body),
            Ok(None) => v4_not_found(
                method,
                "No authorized paired node can read this HTTP service.",
                path,
                request_id,
            ),
            Err(error) => storage(&error),
        };
    }
    let Some(page) = PublicPage::parse(&request.url) else {
        return bad_page();
    };
    let reply = match routes
        .read_public_web_for(
            owner,
            &tenant,
            source,
            &page,
            WebRead {
                prefers_stream,
                shared_export: request.shared_export,
                owner_review: false,
            },
        )
        .await
    {
        Ok(Some(reply)) => reply,
        Ok(None) => return unavailable(),
        Err(error) => return storage(&error),
    };
    match reply {
        #[cfg(target_os = "linux")]
        WebReply::ApprovalRequired(_) => unavailable(),
        #[cfg(unix)]
        WebReply::Stream(body) => web_stream_response(body),
        WebReply::Buffered(reply) => {
            let body = serde_json::to_vec(&reply).expect("public page reply serializes");
            json_bytes_response(method, StatusCode::OK, body, Some("no-store"), &[])
        }
    }
}

async fn paired_reader_is_current(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    source: Option<(&NodeId, &str)>,
) -> Result<bool, RouteStorageError> {
    let Some((id, credential)) = source else {
        return Ok(true);
    };
    Ok(read_node_row(routes, owner, id.as_str())
        .await?
        .is_some_and(|(record, _)| {
            record.get("state").and_then(Value::as_str) == Some("active")
                && record.get("nodeId").and_then(Value::as_str) == Some(id.as_str())
                && record.get("credentialId").and_then(Value::as_str) == Some(credential)
                && record
                    .get("tenantId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    == tenant
        }))
}

#[cfg(unix)]
fn web_stream_response(body: BoxBody) -> Response<BoxBody> {
    Response::builder()
        .status(StatusCode::OK)
        .header(http::header::CACHE_CONTROL, "no-store")
        .header(http::header::CONTENT_TYPE, STREAM_MEDIA_TYPE)
        .header(http::header::VARY, "Accept")
        .body(body)
        .expect("paired HTTP stream response")
}

async fn live_provider(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    id: &str,
    node: &Map<String, Value>,
    policy: &Map<String, Value>,
) -> Result<Option<LiveProvider>, RouteStorageError> {
    if node["state"] != "active"
        || node["nodeId"] != id
        || node
            .get("tenantId")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            != tenant
        || ceiling_tiers(policy, id)["egress"] != true
    {
        return Ok(None);
    }
    let Some(credential) = node["credentialId"].as_str() else {
        return Ok(None);
    };
    let Some(binding) = connected_egress_binding(routes, owner, tenant, id, credential) else {
        return Ok(None);
    };
    Ok(read_observation(routes, owner, id)
        .await?
        .filter(|(observation, _)| observation.credential_id == credential)
        .map(|(observation, _)| (binding, observation.manifest, credential.to_owned())))
}

fn connected_egress_binding(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    id: &str,
    credential: &str,
) -> Option<CommandBinding> {
    let binding = CommandBinding::new(owner, tenant, id, credential);
    (routes
        .desktop_commands
        .public_web_scope_available(&binding, PublicWebScope::Page)
        || routes.desktop_commands.web_feature_available(
            &binding,
            tofu_resource_fabric::network::tcp_service::FEATURE,
        ))
    .then_some(binding)
}

/// Settle an exact public scope against named providers or current and future
/// providers that affirmatively delegate public web access to this Home.
pub(super) async fn approve_web_share(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    config: Map<String, Value>,
    intent: &changes::ChangeIntent,
) -> Result<Result<Map<String, Value>, String>, RouteStorageError> {
    if !cfg!(target_os = "linux") || !tenant.is_empty() {
        return Ok(Err(
            "Shared page reading requires a personal Home on Linux.".into(),
        ));
    }
    let Some((scope, endpoint, true)) = intent.public_web_request() else {
        return Ok(Err("Choose a public page or site to share.".into()));
    };
    let paired_nodes = intent.shares_with_paired_nodes();
    let follow_delegated_providers = intent.follows_public_web_delegation();
    let share = match changes::parse_public_web_share(endpoint, scope) {
        Ok(share) => share,
        Err(message) => return Ok(Err(message)),
    };
    let mut providers = Vec::new();
    let mut delegated = Vec::new();
    let mut probes = tokio::task::JoinSet::new();
    let now = now_millis() as f64 / 1000.0;
    for (binding, manifest, _) in available_web_providers(routes, owner, tenant, None).await? {
        if !routes
            .desktop_commands
            .public_web_scope_available(&binding, scope)
        {
            continue;
        }
        if share.is_declared_by(&manifest, now)
            && observed_route_is_usable(&manifest, share.target(), share.page().protocol(), now)
        {
            providers.push(manifest.node.id);
        } else if !follow_delegated_providers
            && routes
                .desktop_commands
                .web_feature_available(&binding, DELEGATION_FEATURE)
        {
            let commands = routes.desktop_commands.clone();
            let node = manifest.node.id;
            let target = share.target().to_owned();
            probes.spawn(async move {
                let status = commands.probe_delegated_public_web(binding, target).await?;
                tofu_resource_fabric::network::classify_http_status(status)
                    .is_usable()
                    .then_some(node)
            });
        }
    }
    while let Some(probe) = probes.join_next().await {
        if let Ok(Some(node)) = probe {
            delegated.push(node);
        }
    }
    let home = NodeId::parse("home").expect("stable Home identity");
    if follow_delegated_providers {
        return Ok(changes::share_public_web_following_delegation(
            config,
            &share,
            &home,
            providers,
            paired_nodes,
        ));
    }
    if providers.is_empty() && delegated.is_empty() {
        return Ok(Err("No connected paired node can serve this address. An egress-enabled node can declare this exact share or delegate public web reads to this Home.".into()));
    }
    Ok(changes::share_public_web_with_delegation(
        config,
        &share,
        &home,
        providers,
        delegated,
        paired_nodes,
    ))
}

pub(super) async fn approve_http_service(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    config: Map<String, Value>,
    service_id: &ServiceId,
    endpoint: &str,
    paired_nodes: bool,
) -> Result<Result<Map<String, Value>, String>, RouteStorageError> {
    if !cfg!(target_os = "linux") || !tenant.is_empty() {
        return Ok(Err(
            "Named HTTP services require a personal Home on Linux.".into()
        ));
    }
    let service = match changes::parse_http_service(service_id, endpoint) {
        Ok(service) => service,
        Err(message) => return Ok(Err(message)),
    };
    let providers = offered_providers(
        routes,
        owner,
        tenant,
        service.target(),
        service.protocol(),
        |commands, binding, manifest, now| {
            commands.public_web_stream_available(binding)
                && commands.web_feature_available(binding, http_service::FEATURE)
                && service.is_declared_by(manifest, now)
        },
    )
    .await?;
    if providers.is_empty() {
        return Ok(Err(
            "No connected paired node offers this service ID and endpoint with egress enabled."
                .into(),
        ));
    }
    let home = NodeId::parse("home").expect("stable Home identity");
    Ok(changes::share_http_service(
        config,
        &service,
        &home,
        providers,
        paired_nodes,
    ))
}

pub(super) async fn offered_providers(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    target: &str,
    protocol: &str,
    supports: impl Fn(
        &crate::routes::devices::dispatch::DesktopCommands,
        &CommandBinding,
        &NodeManifest,
        f64,
    ) -> bool,
) -> Result<Vec<NodeId>, RouteStorageError> {
    let now = now_millis() as f64 / 1000.0;
    Ok(available_web_providers(routes, owner, tenant, None)
        .await?
        .into_iter()
        .filter_map(|(binding, manifest, _)| {
            (supports(&routes.desktop_commands, &binding, &manifest, now)
                && observed_route_is_usable(&manifest, target, protocol, now))
            .then_some(manifest.node.id)
        })
        .collect())
}

pub(super) async fn verify_named_service_move(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    plan: &changes::NamedServiceMove,
) -> Result<Result<f64, String>, RouteStorageError> {
    let (target, protocol) = match plan.destination() {
        Ok(destination) => destination,
        Err(error) => return Ok(Err(error)),
    };
    use tofu_resource_fabric::network::tcp_service;
    if !tenant.is_empty()
        || !cfg!(unix)
        || (protocol != tcp_service::PROTOCOL && !cfg!(target_os = "linux"))
    {
        return Ok(Err(
            "This Home does not support the reviewed service transport.".into(),
        ));
    }
    let id = plan.provider().as_str();
    let unavailable = || {
        Err("The reviewed destination must still offer the exact service through its current authorized pairing.".into())
    };
    let (node, (policy, _)) = tokio::try_join!(
        read_node_row(routes, owner, id),
        read_device_policy(routes, owner),
    )?;
    let Some((node, _)) = node else {
        return Ok(unavailable());
    };
    let Some((binding, manifest, credential)) =
        live_provider(routes, owner, tenant, id, &node, &policy).await?
    else {
        return Ok(unavailable());
    };
    let commands = &routes.desktop_commands;
    let supports_transport = if protocol == tcp_service::PROTOCOL {
        commands.web_feature_available(&binding, tcp_service::FEATURE)
    } else {
        commands.public_web_stream_available(&binding)
            && commands.web_feature_available(&binding, http_service::FEATURE)
    };
    let now = now_millis() as f64 / 1000.0;
    if supports_transport
        && plan.matches_provider(id, &credential, &manifest, now)
        && observed_route_is_usable(&manifest, &target, &protocol, now)
    {
        Ok(Ok(now))
    } else {
        Ok(unavailable())
    }
}

pub(super) async fn available_web_providers(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    evidence: Option<&EgressEvidence>,
) -> Result<Vec<LiveProvider>, RouteStorageError> {
    if let Some(evidence) = evidence.filter(|view| view.matches(owner, tenant)) {
        return Ok(evidence
            .nodes
            .keys()
            .filter_map(|node| evidence.provider(routes, node))
            .collect());
    }
    let (records, (policy, _)) = tokio::try_join!(
        list_node_records(routes, owner),
        read_device_policy(routes, owner),
    )?;
    let mut providers = Vec::new();
    for node in records {
        let Some(id) = node["nodeId"].as_str() else {
            continue;
        };
        if let Some(provider) = live_provider(routes, owner, tenant, id, &node, &policy).await? {
            providers.push(provider);
        }
    }
    Ok(providers)
}

pub(super) fn observed_route_is_usable(
    manifest: &NodeManifest,
    target: &str,
    protocol: &str,
    now: f64,
) -> bool {
    manifest.network.as_ref().is_some_and(|network| {
        network.reachability.iter().any(|observation| {
            observation.target == target
                && observation.protocol == protocol
                && observation.effective_state(now, true).is_usable()
        })
    })
}

/// Resolve the same service offer at command placement and when the owner
/// opens its review. Protocol support and reachability belong to the offer.
pub(super) fn live_named_offer_filter<'a>(
    routes: &'a NativeRoutes,
    providers: &'a [LiveProvider],
    now: f64,
) -> impl Fn(
    &tofu_resource_fabric::NodeManifest,
    &tofu_resource_fabric::discovery::ExportedServiceDecl,
) -> bool
       + 'a {
    let bindings: BTreeMap<_, _> = providers
        .iter()
        .map(|(binding, manifest, _)| (&manifest.node.id, binding))
        .collect();
    move |manifest, offer| {
        bindings.get(&manifest.node.id).is_some_and(|binding| {
            let commands = &routes.desktop_commands;
            let supported = if offer.protocol == tcp_service::PROTOCOL {
                commands.web_feature_available(binding, tcp_service::FEATURE)
            } else {
                commands.web_feature_available(binding, http_service::FEATURE)
                    && commands.public_web_stream_available(binding)
            };
            supported && observed_route_is_usable(manifest, &offer.target, &offer.protocol, now)
        })
    }
}

pub(super) fn resolve_named_service_review(
    routes: &NativeRoutes,
    request: &changes::NamedServiceRequest,
    providers: &[LiveProvider],
    now: f64,
) -> Result<changes::ChangeIntent, String> {
    if request.offer_digest.is_some() {
        request.resolve_with(
            providers.iter().map(|(_, manifest, _)| manifest),
            now,
            live_named_offer_filter(routes, providers, now),
        )
    } else {
        request.resolve(providers.iter().map(|(_, manifest, _)| manifest), now)
    }
}
