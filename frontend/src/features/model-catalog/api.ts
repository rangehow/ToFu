/** Typed transport for Model-owned Artificial Analysis enrichment and Cloud Model Catalog Hot-Update. */

import type {
  CatalogSyncResult,
  CatalogSyncStatus,
} from '../../api/model-catalog-bundle.generated';
import { request } from '../../api/transport';
import type { AaBlock } from './types';

const AA_PATH = '/api/v4/model-intelligence/aa';
const CATALOG_STATUS_PATH = '/api/v4/model-routing/catalog/status';
const CATALOG_SYNC_PATH = '/api/v4/model-routing/catalog/sync';

export function fetchAaScores(): Promise<{ ok: boolean; aa?: AaBlock }> {
  return request<{ ok: boolean; aa?: AaBlock }>(AA_PATH);
}

export function refreshAaScores(): Promise<{ ok: boolean; aa?: AaBlock }> {
  return request<{ ok: boolean; aa?: AaBlock }>(`${AA_PATH}/refresh`, {
    method: 'POST',
  });
}

export function saveAaKey(apiKey: string): Promise<{ ok: boolean; aa?: AaBlock }> {
  return request<{ ok: boolean; aa?: AaBlock }>(`${AA_PATH}/key`, {
    method: 'PUT',
    json: { api_key: apiKey },
  });
}

export function fetchCatalogSyncStatus(): Promise<CatalogSyncStatus> {
  return request<CatalogSyncStatus>(CATALOG_STATUS_PATH);
}

export function syncCloudCatalog(
  options: {
    force?: boolean;
    feed_url?: string;
    discover_providers?: boolean;
    bundle_json?: unknown;
  } = {},
): Promise<CatalogSyncResult> {
  return request<CatalogSyncResult>(CATALOG_SYNC_PATH, {
    method: 'POST',
    json: options,
  });
}
