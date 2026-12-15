/** API-key and webhook routes. Request authority and transport belong to the client. */
import type { Tofu } from './client.js';
import type { ApiKey } from './types.js';

export class KeysAPI {
  constructor(private c: Tofu) {}

  whoami(): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/keys/whoami');
  }
  list(): Promise<{ keys: ApiKey[] }> {
    return this.c._json('GET', '/api/v4/keys');
  }
  create(params: { name: string; scopes: string[]; rate_limit_rpm?: number; rate_limit_tpd?: number; expires_in_days?: number; admin?: boolean }): Promise<{ key: ApiKey; token: string }> {
    return this.c._json('POST', '/api/v4/keys', { json: params });
  }
  update(keyId: string, patch: { name?: string; scopes?: string[]; rate_limit_rpm?: number; rate_limit_tpd?: number; disabled?: boolean }): Promise<{ key: ApiKey }> {
    return this.c._json('PATCH', `/api/v4/keys/${encodeURIComponent(keyId)}`, { json: patch });
  }
  revoke(keyId: string): Promise<{ revoked: string }> {
    return this.c._json('DELETE', `/api/v4/keys/${encodeURIComponent(keyId)}`);
  }
}

export class WebhooksAPI {
  constructor(private c: Tofu) {}

  list(): Promise<{ subs: unknown[] }> {
    return this.c._json('GET', '/api/v4/webhooks');
  }
  subscribe(params: { url: string; channel?: string; event_types?: string[]; task_id?: string }): Promise<{ subscription: { id: string; secret: string; url: string } }> {
    return this.c._json('POST', '/api/v4/webhooks', {
      json: { task_id: '*', ...params },
    });
  }
  update(subId: string, patch: { url?: string; channel?: string; task_id?: string; event_types?: string[]; disabled?: boolean; rotate_secret?: boolean }): Promise<{ subscription: Record<string, unknown> }> {
    return this.c._json('PATCH', `/api/v4/webhooks/${encodeURIComponent(subId)}`, { json: patch });
  }
  test(subId: string): Promise<{ delivery: Record<string, unknown> }> {
    return this.c._json('POST', `/api/v4/webhooks/${encodeURIComponent(subId)}/test`, { json: {} });
  }
  deliveries(subId: string, opts?: { limit?: number }): Promise<{ subscription_id: string; deliveries: Array<Record<string, unknown>> }> {
    const qs = opts?.limit ? `?limit=${encodeURIComponent(String(opts.limit))}` : '';
    return this.c._json('GET', `/api/v4/webhooks/${encodeURIComponent(subId)}/deliveries${qs}`);
  }
  unsubscribe(subId: string): Promise<{ deleted: string }> {
    return this.c._json('DELETE', `/api/v4/webhooks/${encodeURIComponent(subId)}`);
  }
}
