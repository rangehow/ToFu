// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import {
  buildCsvExport,
  buildCustomerDeliveryMessage,
  mountStudioAdminConsole,
  type AdminOverview,
  type IssuedLicenseRecord,
  type StudioConsolePorts,
} from './studio-console';

function sampleRecord(revoked = false): IssuedLicenseRecord {
  return {
    license_id: 'lic_pro_1',
    key_id: 'abcd1234',
    tier: 'pro',
    owner_user_id: 'alice',
    display_name: 'Alice',
    billing_email: 'alice@uni.edu',
    seats: 1,
    max_devices: 5,
    issued_at: 1_700_000_000,
    expires_at: 1_731_536_000,
    order_ref: 'AFD-001',
    note: 'Early bird',
    token: 'tofu.license.v1.eyJ0ZXN0IjoxfQ.c2ln',
    revoked,
  };
}

function sampleOverview(withKey: boolean, issued: IssuedLicenseRecord[] = []): AdminOverview {
  return {
    issuer: withKey
      ? { key_id: 'abcd1234', public_key_b64: 'PUBKEY_B64', created_at: 1_700_000_000 }
      : null,
    trusted_public_keys: withKey ? ['PUBKEY_B64'] : [],
    revoked_ids: issued.filter(i => i.revoked).map(i => i.license_id),
    stats: {
      total_issued: issued.length,
      active_pro: issued.filter(i => !i.revoked && i.tier === 'pro').length,
      active_lab: issued.filter(i => !i.revoked && i.tier === 'lab').length,
      active_enterprise: 0,
      revoked_count: issued.filter(i => i.revoked).length,
      estimated_arr_usd: issued.filter(i => !i.revoked).length * 199,
      estimated_arr_cny: issued.filter(i => !i.revoked).length * 799,
    },
    issued,
  };
}

describe('studio commercial admin console', () => {
  it('initializes Ed25519 key, mints a license, revokes it, and switches to deploy checklist', async () => {
    const root = document.createElement('div');
    document.body.append(root);

    let currentOverview = sampleOverview(false, []);
    const ports: StudioConsolePorts = {
      overview: vi.fn(async () => currentOverview),
      initKey: vi.fn(async () => {
        currentOverview = sampleOverview(true, []);
        return currentOverview.issuer!;
      }),
      mint: vi.fn(async () => {
        const rec = sampleRecord(false);
        currentOverview = sampleOverview(true, [rec]);
        return { key_id: 'abcd1234', public_key_b64: 'PUBKEY_B64', minted: [rec] };
      }),
      revoke: vi.fn(async () => {
        currentOverview = sampleOverview(true, [sampleRecord(true)]);
        return currentOverview;
      }),
      unrevoke: vi.fn(async () => {
        currentOverview = sampleOverview(true, [sampleRecord(false)]);
        return currentOverview;
      }),
    };

    const ctrl = mountStudioAdminConsole(root, ports);
    expect(await ctrl.refresh()).toBe(true);

    // 1. Initialize signing key
    root.querySelector<HTMLButtonElement>('[data-studio-init-key]')?.click();
    await vi.waitFor(() => {
      expect(ports.initKey).toHaveBeenCalledTimes(1);
      expect(root.textContent).toContain('TOFU_LICENSE_PUBLIC_KEYS=PUBKEY_B64');
    });

    // 2. Mint Pro license
    root.querySelector<HTMLButtonElement>('[data-studio-mint-submit]')?.click();
    await vi.waitFor(() => {
      expect(ports.mint).toHaveBeenCalledTimes(1);
      expect(root.querySelector('.sc-token-preview')).not.toBeNull();
    });

    // 3. Revoke license in 1 click
    root.querySelector<HTMLButtonElement>('[data-studio-revoke-id="lic_pro_1"]')?.click();
    await vi.waitFor(() => {
      expect(ports.revoke).toHaveBeenCalledWith('lic_pro_1');
      expect(root.textContent).toContain('已吊销');
    });

    // 4. Switch to deploy hub tab
    root.querySelector<HTMLButtonElement>('[data-studio-subtab="deploy"]')?.click();
    expect(root.textContent).toContain('docker-compose.commercial.yml');

    root.remove();
  });

  it('formats bilingual delivery scripts and valid CSV export', () => {
    const rec = sampleRecord(false);
    expect(buildCustomerDeliveryMessage(rec, 'zh')).toContain(rec.token);
    expect(buildCustomerDeliveryMessage(rec, 'en')).toContain(rec.token);
    const csv = buildCsvExport([rec]);
    expect(csv).toContain('license_id,tier,seats');
    expect(csv).toContain('lic_pro_1');
  });
});
