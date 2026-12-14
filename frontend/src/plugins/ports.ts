/** Public v1 browser host ports; plugin pages own their views and lifecycles.
 * API behavior comes from the same endpoint registry as the main application.
 *
 * The Markdown-capable host factory lives in `./markdown-host` so API-only
 * consumers (the trading replay entry) do not pull the parser/sanitizer
 * into their startup graph.
 */
import { createEndpointRegistry } from '../api/endpoint-registry';
import { createTradingEndpoints } from '../api/endpoint-registry/trading';
import { apiTransport } from '../api/transport';

type PluginEndpointRegistry = ReturnType<typeof createEndpointRegistry> & {
  trading: ReturnType<typeof createTradingEndpoints>;
};

export interface PluginHostV1 {
  readonly version: 1;
  readonly api: PluginEndpointRegistry;
  readonly markdown: {
    parse(source: string): string;
    sanitize(html: string): string;
  };
}

/** The host surface the trading replay entry needs: API only, no Markdown. */
export type PluginApiHostV1 = Omit<PluginHostV1, 'markdown'>;

export interface PluginPageModule {
  mount(host: PluginHostV1): void | Promise<void>;
}

export function createPluginApiHost(document: Document): PluginApiHostV1 {
  const base = createEndpointRegistry(apiTransport, () => document.documentElement.lang || 'zh');
  const api: PluginEndpointRegistry = Object.assign(base, {
    trading: createTradingEndpoints(base._ports),
  });
  return Object.freeze({
    version: 1,
    api,
  });
}
