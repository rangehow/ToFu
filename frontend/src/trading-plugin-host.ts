/** Trading plugin host adapter built on the generic plugin host slot boundary.
 *
 * Keeps trading-specific endpoint bindings inside the trading feature instead
 * of hardcoding `api.trading` in `frontend/src/plugins/ports.ts`.
 */
import { createTradingEndpoints } from './api/endpoint-registry/trading';
import {
  createPluginApiHost,
  type PluginApiHostV1,
  type PluginEndpointRegistry,
} from './plugins/ports';

export type TradingEndpoints = ReturnType<typeof createTradingEndpoints>;

export interface TradingPluginApiHostV1 extends Omit<PluginApiHostV1, 'api'> {
  readonly api: PluginEndpointRegistry & { readonly trading: TradingEndpoints };
}

export function createTradingPluginHost(document: Document): TradingPluginApiHostV1 {
  const host = createPluginApiHost(document);
  const trading = createTradingEndpoints(host.api._ports);
  host.slots.register('trading', trading);
  const api = Object.assign(Object.create(null), host.api, { trading }) as PluginEndpointRegistry & {
    readonly trading: TradingEndpoints;
  };
  return Object.freeze({
    version: host.version,
    api,
    slots: host.slots,
  });
}
