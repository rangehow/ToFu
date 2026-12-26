/** API-key and webhook routes. Request authority and transport belong to the client. */
import type { Tofu } from './client.js';
import type { ApiKey, RequestSignalOptions } from './types.js';

function normalizeExpiresAt(
  expiresAt?: number | string | Date | null,
  expiresInDays?: number,
): number | null | undefined {
  if (expiresAt !== undefined) {
    if (expiresAt === null) return null;
    if (expiresAt instanceof Date) {
      const ms = expiresAt.getTime();
      if (!Number.isFinite(ms)) throw new TypeError('expires_at Date must be valid');
      return Math.floor(ms / 1000);
    }
    if (typeof expiresAt === 'number') {
      if (!Number.isFinite(expiresAt)) throw new TypeError('expires_at must be a finite Unix timestamp');
      return expiresAt;
    }
    const trimmed = String(expiresAt).trim();
    if (!trimmed) return null;
    if (/^[+-]?\d+(?:\.\d+)?$/.test(trimmed)) {
      return Number(trimmed);
    }
    const parsedMs = Date.parse(trimmed);
    if (!Number.isFinite(parsedMs)) {
      throw new TypeError(`Invalid expires_at value: ${expiresAt}`);
    }
    return Math.floor(parsedMs / 1000);
  }
  if (expiresInDays !== undefined) {
    if (!Number.isFinite(expiresInDays) || expiresInDays <= 0) {
      throw new RangeError('expires_in_days must be a positive finite number');
    }
    return Math.floor(Date.now() / 1000 + expiresInDays * 86_400);
  }
  return undefined;
}

export class KeysAPI {
  constructor(private c: Tofu) {}

  whoami(opts?: RequestSignalOptions): Promise<Record<string, unknown>> {
    return this.c._json('GET', '/api/v4/keys/whoami', { signal: opts?.signal });
  }
  list(opts?: RequestSignalOptions): Promise<{ keys: ApiKey[] }> {
    return this.c._json('GET', '/api/v4/keys', { signal: opts?.signal });
  }
  create(
    params: {
      name: string;
      scopes: string[];
      rate_limit_rpm?: number;
      rate_limit_tpd?: number;
      /** Unix timestamp in seconds, Date, or ISO-8601 string (converted to Unix seconds). */
      expires_at?: number | string | Date | null;
      /** Convenience option converted to `expires_at` before sending (omitted from wire body). */
      expires_in_days?: number;
      metadata?: Record<string, unknown>;
      admin?: boolean;
    },
    opts?: RequestSignalOptions,
  ): Promise<{ key: ApiKey; token: string }> {
    const { expires_in_days, expires_at, ...rest } = params;
    const wire: Record<string, unknown> = { ...rest };
    const normalizedExpiry = normalizeExpiresAt(expires_at, expires_in_days);
    if (normalizedExpiry !== undefined) wire.expires_at = normalizedExpiry;
    return this.c._json('POST', '/api/v4/keys', { json: wire, signal: opts?.signal });
  }
  update(
    keyId: string,
    patch: {
      name?: string;
      scopes?: string[];
      rate_limit_rpm?: number;
      rate_limit_tpd?: number;
      expires_at?: number | string | Date | null;
      metadata?: Record<string, unknown>;
      disabled?: boolean;
    },
    opts?: RequestSignalOptions,
  ): Promise<{ key: ApiKey }> {
    const { expires_at, ...rest } = patch;
    const wire: Record<string, unknown> = { ...rest };
    if (expires_at !== undefined) {
      wire.expires_at = normalizeExpiresAt(expires_at);
    }
    return this.c._json('PATCH', `/api/v4/keys/${encodeURIComponent(keyId)}`, {
      json: wire,
      signal: opts?.signal,
    });
  }
  revoke(keyId: string, opts?: RequestSignalOptions): Promise<{ revoked: string }> {
    return this.c._json('DELETE', `/api/v4/keys/${encodeURIComponent(keyId)}`, {
      signal: opts?.signal,
    });
  }
}

export class WebhooksAPI {
  constructor(private c: Tofu) {}

  list(opts?: RequestSignalOptions): Promise<{ subs: unknown[] }> {
    return this.c._json('GET', '/api/v4/webhooks', { signal: opts?.signal });
  }
  subscribe(
    params: { url: string; channel?: string; event_types?: string[]; task_id?: string },
    opts?: RequestSignalOptions,
  ): Promise<{ subscription: { id: string; secret: string; url: string } }> {
    return this.c._json('POST', '/api/v4/webhooks', {
      json: { task_id: '*', ...params },
      signal: opts?.signal,
    });
  }
  update(
    subId: string,
    patch: { url?: string; channel?: string; task_id?: string; event_types?: string[]; disabled?: boolean; rotate_secret?: boolean },
    opts?: RequestSignalOptions,
  ): Promise<{ subscription: Record<string, unknown> }> {
    return this.c._json('PATCH', `/api/v4/webhooks/${encodeURIComponent(subId)}`, {
      json: patch,
      signal: opts?.signal,
    });
  }
  test(subId: string, opts?: RequestSignalOptions): Promise<{ delivery: Record<string, unknown> }> {
    return this.c._json('POST', `/api/v4/webhooks/${encodeURIComponent(subId)}/test`, {
      json: {},
      signal: opts?.signal,
    });
  }
  deliveries(
    subId: string,
    opts?: { limit?: number; signal?: AbortSignal },
  ): Promise<{ subscription_id: string; deliveries: Array<Record<string, unknown>> }> {
    const qs = opts?.limit ? `?limit=${encodeURIComponent(String(opts.limit))}` : '';
    return this.c._json('GET', `/api/v4/webhooks/${encodeURIComponent(subId)}/deliveries${qs}`, {
      signal: opts?.signal,
    });
  }
  unsubscribe(subId: string, opts?: RequestSignalOptions): Promise<{ deleted: string }> {
    return this.c._json('DELETE', `/api/v4/webhooks/${encodeURIComponent(subId)}`, {
      signal: opts?.signal,
    });
  }
}
