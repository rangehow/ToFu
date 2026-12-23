// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { createProviderTemplatePicker, type ProviderTemplate } from './provider-template-picker';

async function settle(): Promise<void> {
  for (let i = 0; i < 6; i += 1) {
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
}

describe('Provider template picker hot-data refresh', () => {
  afterEach(() => {
    document.body.innerHTML = '';
    vi.restoreAllMocks();
  });

  it('syncs templates in place from header button and refreshes live via refreshIfOpen', async () => {
    const templates: ProviderTemplate[] = [
      {
        key: 'openai',
        name: 'OpenAI',
        category: 'official',
        base_url: 'https://api.openai.com/v1',
        offering_recipes: [{ model_id: 'gpt-6.3-astra' }],
      },
    ];
    const load = vi.fn(async () => templates.slice());
    const syncTemplates = vi.fn(async () => {
      templates.push({
        key: 'hot_vendor',
        name: 'Hot Vendor Cloud',
        category: 'official',
        base_url: 'https://api.hotvendor.example/v1',
        offering_recipes: [{ model_id: 'hot-1' }],
      });
    });

    const trigger = document.createElement('button');
    document.body.appendChild(trigger);

    const picker = createProviderTemplatePicker({
      document,
      translate: (key) => key,
      load,
      select: vi.fn(),
      syncTemplates,
    });

    picker.toggle(trigger);
    await settle();

    expect(document.querySelector('[data-tpl-key="openai"]')).toBeTruthy();
    expect(document.querySelector('[data-tpl-key="hot_vendor"]')).toBeNull();

    // Clicking the header sync button runs syncTemplates() and reloads newly added templates live.
    const syncBtn = document.querySelector<HTMLButtonElement>('.stg-provider-catalog-sync-btn')!;
    expect(syncBtn).toBeTruthy();
    syncBtn.click();
    await settle();

    expect(syncTemplates).toHaveBeenCalledTimes(1);
    expect(document.querySelector('[data-tpl-key="hot_vendor"]')).toBeTruthy();

    // PushHub refreshIfOpen() pulls further hot updates without closing the dialog.
    templates.push({
      key: 'push_vendor',
      name: 'Push Vendor AI',
      category: 'relay',
      base_url: 'https://api.pushvendor.example/v1',
      offering_recipes: [{ model_id: 'push-1' }],
    });
    picker.refreshIfOpen();
    await settle();

    expect(document.querySelector('[data-tpl-key="push_vendor"]')).toBeTruthy();
    picker.destroy();
  });
});
