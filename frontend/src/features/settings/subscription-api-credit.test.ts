// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { beginSettingsReadSession, retireSettingsReads } from './panel-read-session';
import { hostFromBaseUrl, mountSubscriptionApiCredit } from './subscription-api-credit';

describe('subscription companion API credit panel', () => {
  beforeEach(() => {
    document.body.innerHTML = '<div id="creditHost"></div>';
    beginSettingsReadSession();
  });

  afterEach(() => {
    retireSettingsReads();
    vi.restoreAllMocks();
  });

  it('extracts clean host labels from base URLs', () => {
    expect(hostFromBaseUrl('https://api.openai.com/v1')).toBe('api.openai.com');
    expect(hostFromBaseUrl('https://dashscope-intl.aliyuncs.com/compatible-mode/v1')).toBe(
      'dashscope-intl.aliyuncs.com',
    );
    expect(hostFromBaseUrl('')).toBe('');
  });

  it('mounts collapsed in shared-inventory mode without issuing a duplicate GET and submits api_credit add', async () => {
    const fetchMock = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (url.includes('/api/v4/oauth/accounts/commands')) {
        const body = JSON.parse(String(init?.body ?? '{}'));
        expect(body.action).toBe('add');
        expect(body.method).toBe('api_credit');
        expect(body.provider).toBe('codex');
        expect(body.api_key).toBe('sk-bonus-credit');
        expect(body.base_url).toBe('https://custom.openai.example/v1');
        expect(body.expected_revision).toBe(4);
        return new Response(JSON.stringify({ data: { account_id: 'oa_credit1', revision: 5 }, meta: {} }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }
      throw new Error(`Unexpected fetch: ${url}`);
    });

    const host = document.getElementById('creditHost')!;
    const refresh = vi.fn(async () => {
      handle?.syncSnapshot({
        revision: 5,
        accounts: [{
          account_id: 'oa_credit1',
          alias: 'Bonus',
          status: 'authorized',
          method: 'api_credit',
          credential_id: 'cred_1',
          is_default: true,
          key_hint: 'sk-b…edit',
          expires_at: 0,
          base_url: 'https://custom.openai.example/v1',
        }],
        refresh,
      });
    });

    const handle = mountSubscriptionApiCredit(host, {
      provider: 'codex',
      sharedInventory: true,
    });
    expect(handle).not.toBeNull();
    // Shared inventory mode performs zero fetches on mount.
    expect(fetchMock).not.toHaveBeenCalled();
    expect(host.querySelector('input[type="password"]')).toBeNull();

    handle!.syncSnapshot({ revision: 4, accounts: [], refresh });

    // Open inline form.
    host.querySelector<HTMLButtonElement>('.oauth-credit-add-btn')!.click();
    const keyInput = host.querySelector<HTMLInputElement>('input[type="password"]')!;
    const urlInput = host.querySelector<HTMLInputElement>('input[type="url"]')!;
    expect(keyInput).not.toBeNull();
    expect(urlInput).not.toBeNull();

    keyInput.value = 'sk-bonus-credit';
    urlInput.value = 'https://custom.openai.example/v1';
    host.querySelector<HTMLFormElement>('.oauth-credit-form')!.dispatchEvent(
      new Event('submit', { bubbles: true, cancelable: true }),
    );

    await vi.waitFor(() => expect(refresh).toHaveBeenCalledTimes(1));
    expect(host.querySelectorAll('.oauth-credit-row')).toHaveLength(1);
    expect(host.textContent).toContain('custom.openai.example');
    expect(host.textContent).toContain('sk-b…edit');
    // Uses dedicated badge class so primary .oauth-status-badge strict locators never collide.
    expect(host.querySelector('.oauth-status-badge')).toBeNull();
    handle!.destroy();
  });
});
