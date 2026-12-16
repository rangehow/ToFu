/* ===== migrated source: api.js ===== */
/* Endpoint names and domain projections live in api/endpoint-registry/.
 * This temporary compatibility binding is deleted with the final retained
 * Api caller. HTTP, affinity and ApiError retain one typed transport owner. */
runtimeScope.Api = createEndpointRegistry(requiredApiTransport, () =>
  typeof _i18nLang !== 'undefined' ? _i18nLang : 'zh');
const Api = runtimeScope.Api;
// Collapse the cold-boot waterfall (identity, language, config, routing,
// folders, conversation catalog, pending resume) into one round-trip before
// retained runtime sections fire their initial reads.
if (typeof startWorkspaceBootstrap === 'function' && Api.bootstrap && typeof Api.bootstrap.get === 'function') {
  runtimeScope._workspaceBootstrapPromise = startWorkspaceBootstrap(() => Api.bootstrap.get({ onError: 'null', timeout: 15000 }));
}
