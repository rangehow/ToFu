/** Typed API v4 client for the Rust `tofu-front-host` commercial licensing routes.
 * Kept out of the eager endpoint-registry barrel so it stays inside the lazy
 * `settings` Vite chunk with zero first-paint startup cost. */

import type { createEndpointPorts } from './ports';

export type EndpointPorts = ReturnType<typeof createEndpointPorts>;

export type CommercialTier = 'community' | 'pro' | 'lab' | 'enterprise';

export type LicenseStatus =
  | 'community_default'
  | 'active'
  | 'grace_period'
  | 'expired'
  | 'invalid_signature'
  | 'malformed'
  | 'revoked';

export type CommercialFeatureId =
  | 'office_world_full'
  | 'paper_studio_clean_export'
  | 'pdf_relayout_full_export'
  | 'slides_morph_clean_export'
  | 'motion_video_hd_export'
  | 'cloud_channel_relay'
  | 'multi_subscription_overflow'
  | 'resource_fabric_cluster'
  | 'team_private_overlay'
  | 'priority_support';

export type AccessDecision =
  | { verdict: 'allowed' }
  | { verdict: 'preview_only'; preview_limit: string; upgrade_tier: CommercialTier; reason: string }
  | { verdict: 'requires_upgrade'; required_tier: CommercialTier; reason: string };

export interface PlanCatalogEntry {
  tier: CommercialTier;
  priceUsdMonthly: number | null;
  priceUsdYearly: number;
  priceCnyMonthly: number | null;
  priceCnyYearly: number;
  earlyBirdUsd?: number;
  earlyBirdCny?: number;
  maxDevices: number | null;
  seats: number;
  recommended: boolean;
}

export interface LicensingStatusResponse {
  schema: string;
  tier: CommercialTier;
  status: LicenseStatus;
  subject: {
    owner_user_id: string;
    tenant_id?: string | null;
    display_name?: string | null;
    billing_email?: string | null;
  };
  license_id?: string | null;
  key_id?: string | null;
  issued_at?: number | null;
  expires_at?: number | null;
  grace_until?: number | null;
  seats: number;
  max_devices?: number | null;
  features: Partial<Record<CommercialFeatureId, AccessDecision>>;
  has_stored_license?: boolean;
  trusted_keys_configured?: number;
  plans?: PlanCatalogEntry[];
}

export interface LicensingCheckResponse {
  feature: CommercialFeatureId;
  tier: CommercialTier;
  status: LicenseStatus;
  allowed: boolean;
  decision: AccessDecision;
}

export function createLicensingEndpoints(ports: EndpointPorts) {
  return {
    status(options?: { signal?: AbortSignal }) {
      return ports.get<LicensingStatusResponse>('/api/v4/licensing/status', {
        signal: options?.signal,
        onError: 'throw',
      });
    },
    check(feature: CommercialFeatureId, options?: { signal?: AbortSignal }) {
      return ports.get<LicensingCheckResponse>('/api/v4/licensing/check', {
        query: { feature },
        signal: options?.signal,
        onError: 'throw',
      });
    },
    activate(token: string) {
      return ports.post<LicensingStatusResponse>('/api/v4/licensing/activate', { token }, {
        onError: 'throw',
      });
    },
    deactivate() {
      return ports.del<LicensingStatusResponse>('/api/v4/licensing/activate', {
        onError: 'throw',
      });
    },
  };
}
