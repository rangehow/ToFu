/** Signed outbound event webhooks endpoint facade (`/api/v4/webhooks`). */
import type { EndpointPorts, JsonObject } from './contracts';

export interface WebhookSubscription {
  id: string;
  url: string;
  channel: string;
  task_id: string;
  event_types: string[];
  created_at: number;
  created_by?: string;
  disabled: boolean;
  updated_at?: number;
  secret?: string;
}

export interface WebhookDeliveryReceipt {
  id: string;
  subscription_id: string;
  url: string;
  channel: string;
  task_id: string;
  event_type: string;
  test: boolean;
  ok: boolean;
  status_code: number | null;
  error: string | null;
  duration_ms: number;
  delivered_at: number;
}

export interface CreateWebhookPayload {
  url: string;
  channel?: string;
  task_id?: string;
  event_types?: string[];
}

export interface UpdateWebhookPayload {
  url?: string;
  channel?: string;
  task_id?: string;
  event_types?: string[];
  disabled?: boolean;
  rotate_secret?: boolean;
}

export function createWebhooksEndpoints(ports: EndpointPorts) {
  const { get, post, patch, del } = ports;
  return {
    list: () => get<{ subs: WebhookSubscription[] }>('/api/v4/webhooks'),
    create: (body: CreateWebhookPayload) =>
      post<{ subscription: WebhookSubscription }>('/api/v4/webhooks', body as unknown as JsonObject),
    update: (subId: string, body: UpdateWebhookPayload) =>
      patch<{ subscription: WebhookSubscription }>(
        `/api/v4/webhooks/${encodeURIComponent(subId)}`,
        body as unknown as JsonObject,
      ),
    remove: (subId: string) =>
      del<{ deleted: string }>(`/api/v4/webhooks/${encodeURIComponent(subId)}`),
    test: (subId: string) =>
      post<{ delivery: WebhookDeliveryReceipt }>(
        `/api/v4/webhooks/${encodeURIComponent(subId)}/test`,
        {},
      ),
    deliveries: (subId: string, limit?: number) =>
      get<{ subscription_id: string; deliveries: WebhookDeliveryReceipt[] }>(
        `/api/v4/webhooks/${encodeURIComponent(subId)}/deliveries`,
        limit ? { query: { limit } } : undefined,
      ),
  };
}

export type WebhooksEndpoints = ReturnType<typeof createWebhooksEndpoints>;
