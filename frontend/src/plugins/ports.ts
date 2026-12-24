/** Public v1 browser host ports; plugin pages own their views and lifecycles.
 * API behavior comes from the same endpoint registry as the main application,
 * and plugin-specific extensions attach via generic host slots rather than
 * hardcoded domain properties.
 *
 * The Markdown-capable host factory lives in `./markdown-host` so API-only
 * consumers do not pull the parser/sanitizer into their startup graph.
 */
import { createEndpointRegistry } from '../api/endpoint-registry';
import type { EndpointOptions, EndpointPorts, JsonObject } from '../api/endpoint-registry/contracts';
import { apiTransport } from '../api/transport';

export type PluginEndpointRegistry = ReturnType<typeof createEndpointRegistry>;

export interface PluginNamespaceClient {
  base(): string;
  call<T = JsonObject>(path: string, opts?: EndpointOptions): Promise<T>;
  raw(path: string, opts?: EndpointOptions): Promise<Response | null>;
}

export interface PluginSlotHost {
  /** Create a transport-bound client for `/api/v4/<namespace>/*` (or an explicit `/api/...` prefix). */
  client(namespace: string): PluginNamespaceClient;
  /** Register a typed plugin slot extension by slot ID. */
  register<T>(slotId: string, extension: T): void;
  /** Resolve a registered plugin slot extension by slot ID. */
  get<T = unknown>(slotId: string): T | undefined;
  /** Check whether a slot ID has been registered on this host. */
  has(slotId: string): boolean;
  /** List all registered slot IDs on this host. */
  list(): readonly string[];
}

export interface PluginHostV1 {
  readonly version: 1;
  readonly api: PluginEndpointRegistry;
  readonly slots: PluginSlotHost;
  readonly markdown: {
    parse(source: string): string;
    sanitize(html: string): string;
  };
}

/** API-only plugin host surface (no Markdown parser/sanitizer dependency). */
export type PluginApiHostV1 = Omit<PluginHostV1, 'markdown'>;

export interface PluginPageModule {
  mount(host: PluginHostV1): void | Promise<void>;
}

function normalizeNamespaceBase(namespace: string): string {
  const trimmed = namespace.trim().replace(/\/+$/, '');
  if (!trimmed) {
    throw new TypeError('Plugin namespace must be a non-empty string');
  }
  if (trimmed.startsWith('/')) {
    return trimmed;
  }
  return `/api/v4/${encodeURIComponent(trimmed)}`;
}

export function createPluginNamespaceClient(
  ports: EndpointPorts,
  namespace: string,
): PluginNamespaceClient {
  const { request, _resolve } = ports;
  const basePath = normalizeNamespaceBase(namespace);
  return Object.freeze({
    base: () => _resolve(basePath),
    call: <T = JsonObject>(path: string, opts: EndpointOptions = {}) =>
      request<T>(basePath + path, {
        method: opts.method || 'GET',
        headers: Object.assign({ 'Content-Type': 'application/json' }, opts.headers || {}),
        body: opts.body,
        timeout: opts.timeout,
        signal: opts.signal,
        parse: 'json',
      }),
    raw: (path: string, opts?: EndpointOptions) => {
      const resolved = opts || {};
      return request<Response | null>(basePath + path, {
        method: resolved.method || 'GET',
        headers: Object.assign({ 'Content-Type': 'application/json' }, resolved.headers || {}),
        body: resolved.body,
        timeout: resolved.timeout === undefined ? 0 : resolved.timeout,
        signal: resolved.signal,
        parse: 'response',
      });
    },
  });
}

export function createPluginApiHost(document: Document): PluginApiHostV1 {
  const api: PluginEndpointRegistry = createEndpointRegistry(
    apiTransport,
    () => document.documentElement.lang || 'zh',
  );
  const registry = new Map<string, unknown>();
  const slots: PluginSlotHost = Object.freeze({
    client: (namespace: string) => createPluginNamespaceClient(api._ports, namespace),
    register: <T>(slotId: string, extension: T) => {
      const key = slotId.trim();
      if (!key) throw new TypeError('Plugin slot ID must be non-empty');
      registry.set(key, extension);
    },
    get: <T = unknown>(slotId: string) => registry.get(slotId) as T | undefined,
    has: (slotId: string) => registry.has(slotId),
    list: () => Object.freeze(Array.from(registry.keys())),
  });
  return Object.freeze({
    version: 1,
    api,
    slots,
  });
}
