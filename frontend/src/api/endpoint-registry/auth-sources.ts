/** authSources endpoint facade. Owns wire paths and projections; transport/retry policy arrives through explicit ports. */
import type { EndpointPorts, JsonObject } from './contracts';
export function createAuthSourcesEndpoints(ports: EndpointPorts) {
  const { get, post, del } = ports;
  const authSources = {
    list:   ()              => get('/api/v4/auth-sources', { onError: 'null' }),
    upsert: (body: JsonObject)          => post('/api/v4/auth-sources', body),
    toggle: (domain: string, on: boolean)    => post(`/api/v4/auth-sources/${encodeURIComponent(domain)}/toggle`, { enabled: !!on }, { onError: 'null' }),
    remove: (domain: string)        => del<Response | null>(`/api/v4/auth-sources/${encodeURIComponent(domain)}`, { parse: 'response', onError: 'null' }),
    // Interactive headful login — long-running; no client timeout.
    login:  (domain: string, timeout: number) => post(`/api/v4/auth-sources/${encodeURIComponent(domain)}/login`, { timeout: timeout || 180 }, { timeout: 0 }),
    // Probe cookie presence in the owner's browser without transferring cookie values.
    liveSession: (domain: string, refresh?: boolean, clientId?: string) => {
      const query = new URLSearchParams();
      if (refresh) query.set('refresh', '1');
      if (clientId) query.set('clientId', clientId);
      const path = `/api/v4/auth-sources/${encodeURIComponent(domain)}/live-session`;
      return get(query.size ? `${path}?${query}` : path, { onError: 'null' });
    },
  };
  return authSources;
}
