/**
 * Demand-attach lazy endpoint facades onto the shared `Api` registry.
 * Keeps feature-scoped endpoint definitions (paper, settings/oauth/mcp/channels/
 * databasePanel, skills, memory, daily, update, slides, research) out of the
 * startup bundle while preserving the existing `Api.<domain>` call sites.
 */
import { apiTransport } from '../transport';
import type { EndpointPorts } from './contracts';
import { createEndpointPorts } from './ports';

type RegistryWithPorts = Record<string, unknown> & { _ports?: EndpointPorts };

export function attachLazyEndpoints<K extends string, T>(
  api: unknown,
  key: K,
  factory: (ports: EndpointPorts) => T,
): T {
  const target = api as RegistryWithPorts | null | undefined;
  if (target && typeof target === 'object' && target[key]) {
    return target[key] as T;
  }
  const ports = target?._ports ?? createEndpointPorts(
    apiTransport,
    () => (typeof document !== 'undefined' ? document.documentElement.lang : '') || 'zh',
  );
  const created = factory(ports);
  if (target && typeof target === 'object') {
    target[key] = created;
  }
  return created;
}
