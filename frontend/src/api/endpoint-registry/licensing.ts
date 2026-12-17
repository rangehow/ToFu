/** Typed API v4 client for the Rust `tofu-front-host` commercial licensing routes.
 * Kept out of the eager endpoint-registry barrel so it stays strictly inside
 * lazy chunks (`settings`, `licensing`, `paper`, `slides`, `world`) with zero
 * first-paint startup cost. */

import type { createEndpointPorts } from './ports';

export type EndpointPorts = ReturnType<typeof createEndpointPorts>;

export type CommercialTier = 'self_hosted' | 'community' | 'pro' | 'lab' | 'enterprise';

export type LicenseStatus =
  | 'self_hosted'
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

export type DeliverableKind =
  | 'paper_pdf'
  | 'pdf_translation'
  | 'slides_pptx'
  | 'motion_video'
  | 'report_bundle';

export type ExportMode = 'clean_export' | 'preview_only' | 'requires_upgrade';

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
  /** Release verification source and a digest of its public key set. */
  verification?: string;
  commercial_enforced?: boolean;
  plans?: PlanCatalogEntry[];
}

export interface LicensingCheckResponse {
  feature: CommercialFeatureId;
  tier: CommercialTier;
  status: LicenseStatus;
  allowed: boolean;
  decision: AccessDecision;
}

export interface DeviceSeat {
  device_id: string;
  label: string;
  platform: string;
  first_seen_at: number;
  last_seen_at: number;
}

export interface DeviceSeatSummary {
  owner_user_id: string;
  tier: CommercialTier;
  max_devices: number | null;
  used_devices: number;
  remaining_devices: number | null;
  devices: DeviceSeat[];
}

export interface DeliverableReceipt {
  receipt_id: string;
  owner_user_id: string;
  feature: CommercialFeatureId;
  kind: DeliverableKind;
  title: string;
  mode: ExportMode;
  tier: CommercialTier;
  pages?: number | null;
  created_at: number;
  receipt_sha256: string;
}

export interface DeliverableLedgerSummary {
  owner_user_id: string;
  total_exports: number;
  clean_exports: number;
  preview_exports: number;
  upgrade_prompts: number;
  by_kind: Record<string, number>;
  recent: DeliverableReceipt[];
}

export interface ExportGateEvaluation {
  feature: CommercialFeatureId;
  kind: DeliverableKind;
  tier: CommercialTier;
  status: LicenseStatus;
  allowed: boolean;
  mode: ExportMode;
  preview_limit?: string | null;
  watermark_text?: string | null;
  upgrade_tier?: CommercialTier | null;
  reason?: string | null;
  receipt: DeliverableReceipt;
  ledger: DeliverableLedgerSummary;
}

export interface StudioCertificate {
  schema: string;
  issued_at: number;
  owner_user_id: string;
  tenant_id?: string | null;
  tier: CommercialTier;
  status: LicenseStatus;
  license_id?: string | null;
  key_id?: string | null;
  seats: number;
  max_devices?: number | null;
  used_devices: number;
  total_verified_deliverables: number;
  clean_exports: number;
  preview_exports: number;
  certificate_sha256: string;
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
    devices(options?: { signal?: AbortSignal }) {
      return ports.get<DeviceSeatSummary>('/api/v4/licensing/devices', {
        signal: options?.signal,
        onError: 'throw',
      });
    },
    registerDevice(payload: { device_id: string; label?: string; platform?: string }) {
      return ports.post<DeviceSeatSummary>('/api/v4/licensing/devices', payload, {
        onError: 'throw',
      });
    },
    revokeDevice(deviceId: string) {
      return ports.del<DeviceSeatSummary>('/api/v4/licensing/devices', {
        query: { device_id: deviceId },
        onError: 'throw',
      });
    },
    exportGate(payload: {
      kind: DeliverableKind;
      feature?: CommercialFeatureId;
      title?: string;
      pages?: number;
    }) {
      return ports.post<ExportGateEvaluation>('/api/v4/licensing/export-gate', payload, {
        onError: 'throw',
      });
    },
    ledger(options?: { signal?: AbortSignal }) {
      return ports.get<DeliverableLedgerSummary>('/api/v4/licensing/ledger', {
        signal: options?.signal,
        onError: 'throw',
      });
    },
    certificate(options?: { signal?: AbortSignal }) {
      return ports.get<StudioCertificate>('/api/v4/licensing/certificate', {
        signal: options?.signal,
        onError: 'throw',
      });
    },
  };
}
