/** memory endpoint facade. Owns wire paths and projections; transport/retry policy arrives through explicit ports. */
import type { EndpointPorts, JsonObject } from './contracts';

export interface MemorySearchParams {
  q: string;
  scope?: string;
  tag?: string;
  limit?: number;
}

export interface MemoryPromotePayload {
  target: 'skill' | 'work_rule' | 'project_rule';
  scope?: 'global' | 'project';
  project_path?: string;
  force?: boolean;
  name?: string;
  condition?: string;
  action?: string;
}

export function createMemoryEndpoints(ports: EndpointPorts) {
  const { get, post, del } = ports;
  const memory = {
    // summary=1 keeps bodies out of the list payload (megabytes once a
    // project accumulates memories); cards fetch their body lazily on expand.
    list:           (scope: string)     => get('/api/v4/memory', { query: { scope: scope || 'all', summary: 1 } }),
    search:         (params: MemorySearchParams, opts?: { signal?: AbortSignal }) =>
      get('/api/v4/memory/search', {
        query: {
          q: params.q,
          ...(params.scope && params.scope !== 'all' ? { scope: params.scope } : {}),
          ...(params.tag ? { tag: params.tag } : {}),
          ...(typeof params.limit === 'number' ? { limit: params.limit } : {}),
        },
        signal: opts?.signal,
      }),
    get:            (id: string)        => get(`/api/v4/memory/${encodeURIComponent(id)}`),
    create:         (entry: JsonObject) => post<Response | null>('/api/v4/memory', entry, { parse: 'response' }),
    remove:         (id: string)        => del<Response | null>(`/api/v4/memory/${encodeURIComponent(id)}`, { parse: 'response' }),
    toggle:         (id: string)        => post<Response | null>(`/api/v4/memory/${encodeURIComponent(id)}/toggle`, undefined, { parse: 'response' }),
    promote:        (id: string, body: MemoryPromotePayload) =>
      post<Response | null>(`/api/v4/memory/${encodeURIComponent(id)}/promote`, body as unknown as JsonObject, { parse: 'response' }),
    clearPreview:   ()                  => get('/api/v4/memory/actions/clear'),
    clearAll:       ()                  => post('/api/v4/memory/actions/clear', { confirm: true }),
  };
  return memory;
}
