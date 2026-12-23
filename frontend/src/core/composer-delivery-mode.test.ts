import { describe, expect, it } from 'vitest';
import {
  nextWorkspacePermissionTier,
  oppositeBusyDeliveryMode,
  permissionTierToAutoApply,
  readBusyDeliveryMode,
  readWorkspacePermissionTier,
  resolveBusyDeliveryForSend,
  writeBusyDeliveryMode,
  writeWorkspacePermissionTier,
} from './composer-delivery-mode';

function createMemoryStorage(): Storage {
  const map = new Map<string, string>();
  return {
    get length() { return map.size; },
    clear() { map.clear(); },
    getItem(k: string) { return map.get(k) ?? null; },
    key(i: number) { return Array.from(map.keys())[i] ?? null; },
    removeItem(k: string) { map.delete(k); },
    setItem(k: string, v: string) { map.set(k, v); },
  };
}

describe('composer delivery & permission policies', () => {
  it('defaults to queue and supports Mod+Enter opposite inversion without modal prompts', () => {
    const storage = createMemoryStorage();
    expect(readBusyDeliveryMode(storage)).toBe('queue');
    expect(resolveBusyDeliveryForSend({ storage })).toBe('queue');
    expect(resolveBusyDeliveryForSend({ storage, invertDefault: true })).toBe('steer');

    writeBusyDeliveryMode('steer', storage);
    expect(resolveBusyDeliveryForSend({ storage })).toBe('steer');
    expect(resolveBusyDeliveryForSend({ storage, invertDefault: true })).toBe('queue');
    expect(oppositeBusyDeliveryMode('queue')).toBe('steer');
  });

  it('cycles 3-tier workspace permission mode cleanly', () => {
    const storage = createMemoryStorage();
    expect(readWorkspacePermissionTier(false, storage)).toBe('supervised');
    expect(readWorkspacePermissionTier(true, storage)).toBe('auto_edit');
    writeWorkspacePermissionTier('full_access', storage);
    expect(readWorkspacePermissionTier(true, storage)).toBe('full_access');
    expect(nextWorkspacePermissionTier('supervised')).toBe('auto_edit');
    expect(nextWorkspacePermissionTier('auto_edit')).toBe('full_access');
    expect(nextWorkspacePermissionTier('full_access')).toBe('supervised');
    expect(permissionTierToAutoApply('supervised')).toBe(false);
    expect(permissionTierToAutoApply('auto_edit')).toBe(true);
    expect(permissionTierToAutoApply('full_access')).toBe(true);
  });
});
