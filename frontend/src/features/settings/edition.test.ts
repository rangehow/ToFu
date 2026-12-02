// @vitest-environment jsdom
import { beforeEach, describe, expect, it, vi } from 'vitest';
import editionMarkup from '../../settings-panels/edition.html?raw';
import type { LicensingStatusResponse } from '../../api/endpoint-registry/licensing';
import { createEditionPanelController } from './edition';

function sampleStatus(tier: 'community' | 'pro', hasStored = false): LicensingStatusResponse {
  return {
    schema: 'tofu.commercial-entitlements/v1',
    tier,
    status: tier === 'pro' ? 'active' : 'community_default',
    subject: { owner_user_id: '1' },
    license_id: tier === 'pro' ? 'lic_pro_1' : null,
    key_id: tier === 'pro' ? '9f8e7d6c' : null,
    issued_at: tier === 'pro' ? 1_700_000_000 : null,
    expires_at: tier === 'pro' ? 1_900_000_000 : null,
    seats: 1,
    max_devices: tier === 'pro' ? 5 : 1,
    has_stored_license: hasStored,
    trusted_keys_configured: 1,
    features: {
      paper_studio_clean_export:
        tier === 'pro'
          ? { verdict: 'allowed' }
          : {
              verdict: 'preview_only',
              preview_limit: 'First 3 pages preview',
              upgrade_tier: 'pro',
              reason: 'Upgrade to Pro',
            },
      cloud_channel_relay:
        tier === 'pro'
          ? { verdict: 'allowed' }
          : { verdict: 'requires_upgrade', required_tier: 'pro', reason: 'Pro required' },
    },
  };
}

describe('settings/edition controller', () => {
  beforeEach(() => {
    document.body.innerHTML = editionMarkup;
  });

  it('renders live status, toggles currency, activates Pro offline token, and deactivates cleanly', async () => {
    const status = vi.fn(async () => sampleStatus('community', false));
    const activate = vi.fn(async () => sampleStatus('pro', true));
    const deactivate = vi.fn(async () => sampleStatus('community', false));
    const ctrl = createEditionPanelController({ status, activate, deactivate }, document);

    await ctrl.refresh();
    expect(status).toHaveBeenCalledTimes(1);
    expect(document.getElementById('edHeroCard')?.dataset.tier).toBe('community');
    expect(document.querySelectorAll('.ed-plan-card').length).toBe(3);
    expect(document.querySelectorAll('.ed-feature-row').length).toBe(10);

    // Switch currency to USD
    document.querySelector<HTMLButtonElement>('[data-currency="usd"]')?.click();
    expect(document.querySelector('.ed-plan-card[data-tier="pro"] .ed-plan-price')?.textContent).toBe('$29');

    // Paste token and activate
    const input = document.getElementById('edTokenInput') as HTMLTextAreaElement;
    input.value = 'tofu.license.v1.eyJ0ZXN0IjoxfQ.c2lnbmF0dXJl';
    input.dispatchEvent(new Event('input', { bubbles: true }));
    expect(document.getElementById('edTokenHint')?.dataset.valid).toBe('true');

    document.querySelector<HTMLButtonElement>('[data-edition-activate]')?.click();
    await vi.waitFor(() => expect(activate).toHaveBeenCalledTimes(1));
    expect(document.getElementById('edHeroCard')?.dataset.tier).toBe('pro');
    expect(document.querySelector('[data-feature="paper_studio_clean_export"] .ed-verdict')?.getAttribute('data-verdict')).toBe('allowed');

    // Deactivate back to Community
    document.querySelector<HTMLButtonElement>('[data-edition-deactivate]')?.click();
    await vi.waitFor(() => expect(deactivate).toHaveBeenCalledTimes(1));
    expect(document.getElementById('edHeroCard')?.dataset.tier).toBe('community');

    ctrl.destroy();
  });
});
