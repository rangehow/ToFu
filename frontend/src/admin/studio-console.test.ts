// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import {
  buildCsvExport,
  buildSalesCsv,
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
      expect(root.textContent).toContain('TOFU_DISTRIBUTION_PUBLIC_KEYS=PUBKEY_B64');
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
    expect(root.textContent).toContain('普通赞助');
    expect(root.textContent).not.toContain('发出 3 份');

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

describe('merchant fulfillment', () => {
  async function form() {
    const root = document.createElement('div');
    document.body.replaceChildren(root);
    const mint = vi.fn().mockResolvedValue({ minted: [sampleRecord()] });
    const overview = vi.fn(async () => sampleOverview(true));
    const ctrl = mountStudioAdminConsole(root, { overview, mint, initKey: vi.fn(), revoke: vi.fn(), unrevoke: vi.fn() });
    await ctrl.refresh();
    return { root, mint, overview, ctrl };
  }

  it('sends only an order number for Afdian, never browser-selected entitlements', async () => {
    const { root, mint } = await form();
    root.querySelector<HTMLInputElement>('[name="afdian_order"]')!.value = '20261217999999999999';
    root.querySelector<HTMLButtonElement>('[data-verify-afdian]')!.click();
    await vi.waitFor(() => expect(mint).toHaveBeenCalledWith({ afdian_order: '20261217999999999999' }));
  });

  it('records exact minor units, retains failed entries and keeps delivery separate from refresh', async () => {
    const { root, mint, overview } = await form();
    const input = (name: string) => root.querySelector<HTMLInputElement>(`[name="${name}"]`)!;
    const submit = () => root.querySelector<HTMLButtonElement>('[data-studio-mint-submit]')!.click();
    input('order_ref').value = 'PO-1';
    input('currency').value = 'CNY';
    input('amount').value = '199.09';
    input('cost').value = '0.29';
    mint.mockRejectedValueOnce(new Error('offline'));
    submit();
    await vi.waitFor(() => expect(root.textContent).toContain('offline'));
    expect(input('order_ref').value).toBe('PO-1');
    expect(mint).toHaveBeenCalledWith(expect.objectContaining({
      payment: { currency: 'CNY', amount_minor: 19909, cost_minor: 29 },
    }));
    overview.mockRejectedValueOnce(new Error('stale'));
    submit();
    await vi.waitFor(() => expect(root.querySelector('.sc-token-preview')).not.toBeNull());
    expect(root.textContent).toContain('已签发');
    expect(root.textContent).toContain('刷新');
  });

  it('exports reconciliation data without customer contact, activation keys or unpaid inventory', () => {
    const csv = buildSalesCsv([sampleRecord(), {
      ...sampleRecord(), order_ref: '=1+2', payment_source: 'manual',
      payment: { currency: 'CNY', amount_minor: 19900 },
    }]);
    expect(csv.split('\n')).toHaveLength(2);
    expect(csv).toContain("'=1+2");
    expect(csv).toContain('19900');
    expect(csv).not.toContain('tofu.license');
    expect(csv).not.toContain('alice@');
  });

  it('separates gross by currency and excludes unpriced inventory from sales', async () => {
    const { root, overview, ctrl } = await form();
    overview.mockResolvedValue(sampleOverview(true, [
      sampleRecord(),
      { ...sampleRecord(), payment: { currency: 'CNY', amount_minor: 19900, cost_minor: 900 } },
      { ...sampleRecord(true), payment: { currency: 'USD', amount_minor: 9900 } },
    ]));
    await ctrl.refresh();
    const kpis = root.querySelector('.sc-kpi-grid')!.textContent;
    expect(kpis).toContain('¥199.00');
    expect(kpis).toContain('¥190.00');
    expect(kpis).toContain('3 / 1');
    expect(kpis).toContain('$99.00');
    expect(kpis).not.toContain('ARR');
  });
});
