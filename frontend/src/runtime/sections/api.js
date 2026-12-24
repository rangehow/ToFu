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
  const _setupRequested = typeof location === 'object' && typeof location.search === 'string'
    && new URLSearchParams(location.search).get('setup') === '1';
  const _bootstrapExclude = !_setupRequested
    && typeof _worldHidesClassicChrome === 'function' && _worldHidesClassicChrome()
    ? ['modelRouting']
    : undefined;
  runtimeScope._workspaceBootstrapPromise = startWorkspaceBootstrap(
    () => Api.bootstrap.get(_bootstrapExclude
      ? { onError: 'null', timeout: 15000, exclude: _bootstrapExclude }
      : { onError: 'null', timeout: 15000 }),
    _bootstrapExclude ? { exclude: _bootstrapExclude } : undefined,
  );
}
