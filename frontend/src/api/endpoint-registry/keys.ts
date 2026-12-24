/** Personal Access Token (PAT) / API Keys endpoint facade (`/api/v4/keys`). */
import type { EndpointPorts, JsonObject } from './contracts';

export interface ApiKeyRow {
  id: string;
  name: string;
  prefix?: string;
  scopes: string[];
  disabled?: boolean;
  rate_limit_rpm?: number;
  rate_limit_tpd?: number;
  created_at?: number;
  expires_at?: number | null;
  last_used_at?: number | null;
  metadata?: Record<string, unknown>;
}

export interface CreateApiKeyPayload {
  name: string;
  scopes?: string[];
  admin?: boolean;
  rate_limit_rpm?: number;
  rate_limit_tpd?: number;
  expires_at?: number | null;
  metadata?: JsonObject;
}

export interface CreateApiKeyResponse {
  key: ApiKeyRow;
  token: string;
}

export function createKeysEndpoints(ports: EndpointPorts) {
  const { get, post, patch, del } = ports;
  return {
    whoami: () => get<Record<string, unknown>>('/api/v4/keys/whoami'),
    list: () => get<{ keys: ApiKeyRow[] }>('/api/v4/keys'),
    get: (id: string) => get<{ key: ApiKeyRow }>(`/api/v4/keys/${encodeURIComponent(id)}`),
    create: (body: CreateApiKeyPayload) =>
      post<CreateApiKeyResponse>('/api/v4/keys', body as unknown as JsonObject),
    update: (id: string, body: JsonObject) =>
      patch<{ key: ApiKeyRow }>(`/api/v4/keys/${encodeURIComponent(id)}`, body),
    revoke: (id: string) =>
      del<{ revoked: string }>(`/api/v4/keys/${encodeURIComponent(id)}`),
  };
}

export type KeysEndpoints = ReturnType<typeof createKeysEndpoints>;
