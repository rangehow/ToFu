/**
 * Frictionless Busy-Turn Delivery Mode (`queue` vs `steer`) & Permission Tier
 * (`supervised` | `auto_edit` | `full_access`) policies.
 *
 * Eliminates modal confirmation friction when sending messages while a turn is
 * streaming:
 * - Default Enter sends with the user's preferred busy mode (`queue` by default,
 *   or `steer` if toggled).
 * - Mod+Enter (Cmd+Enter / Ctrl+Enter) sends immediately with the OPPOSITE mode.
 *
 * Also defines the 3-tier visible workspace permission posture mapped cleanly
 * onto ToFu's existing `autoApply` & approval authority without duplicating
 * backend enforcement.
 */

export type BusyDeliveryMode = 'queue' | 'steer';

export const BUSY_DELIVERY_STORAGE_KEY = 'tofu_busy_delivery_mode';

export function readBusyDeliveryMode(
  storage: Pick<Storage, 'getItem'> | null | undefined = typeof localStorage !== 'undefined' ? localStorage : null,
): BusyDeliveryMode {
  try {
    const raw = storage?.getItem(BUSY_DELIVERY_STORAGE_KEY);
    if (raw === 'steer' || raw === 'queue') return raw;
  } catch { /* ignore */ }
  return 'queue';
}

export function writeBusyDeliveryMode(
  mode: BusyDeliveryMode,
  storage: Pick<Storage, 'setItem'> | null | undefined = typeof localStorage !== 'undefined' ? localStorage : null,
): BusyDeliveryMode {
  const normalized: BusyDeliveryMode = mode === 'steer' ? 'steer' : 'queue';
  try {
    storage?.setItem(BUSY_DELIVERY_STORAGE_KEY, normalized);
  } catch { /* ignore */ }
  return normalized;
}

export function oppositeBusyDeliveryMode(mode: BusyDeliveryMode): BusyDeliveryMode {
  return mode === 'queue' ? 'steer' : 'queue';
}

export function resolveBusyDeliveryForSend(
  opts: {
    readonly isCoordinator?: boolean;
    readonly explicitOverride?: BusyDeliveryMode | null;
    readonly invertDefault?: boolean;
    readonly storage?: Pick<Storage, 'getItem'> | null;
  } = {},
): BusyDeliveryMode {
  if (opts.explicitOverride === 'steer' || opts.explicitOverride === 'queue') {
    return opts.explicitOverride;
  }
  if (opts.isCoordinator) {
    return opts.invertDefault ? 'queue' : 'steer';
  }
  const preferred = readBusyDeliveryMode(opts.storage);
  return opts.invertDefault ? oppositeBusyDeliveryMode(preferred) : preferred;
}

export type WorkspacePermissionTier = 'supervised' | 'auto_edit' | 'full_access';

export const PERMISSION_TIER_STORAGE_KEY = 'tofu_workspace_permission_tier';

export function readWorkspacePermissionTier(
  autoApplyEnabled: boolean,
  storage: Pick<Storage, 'getItem'> | null | undefined = typeof localStorage !== 'undefined' ? localStorage : null,
): WorkspacePermissionTier {
  if (!autoApplyEnabled) return 'supervised';
  try {
    const raw = storage?.getItem(PERMISSION_TIER_STORAGE_KEY);
    if (raw === 'full_access') return 'full_access';
    if (raw === 'auto_edit') return 'auto_edit';
  } catch { /* ignore */ }
  return 'auto_edit';
}

export function nextWorkspacePermissionTier(current: WorkspacePermissionTier): WorkspacePermissionTier {
  if (current === 'supervised') return 'auto_edit';
  if (current === 'auto_edit') return 'full_access';
  return 'supervised';
}

export function permissionTierToAutoApply(tier: WorkspacePermissionTier): boolean {
  return tier !== 'supervised';
}

export function writeWorkspacePermissionTier(
  tier: WorkspacePermissionTier,
  storage: Pick<Storage, 'setItem'> | null | undefined = typeof localStorage !== 'undefined' ? localStorage : null,
): WorkspacePermissionTier {
  try {
    storage?.setItem(PERMISSION_TIER_STORAGE_KEY, tier);
  } catch { /* ignore */ }
  return tier;
}
