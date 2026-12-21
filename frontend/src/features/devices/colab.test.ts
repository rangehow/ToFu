// @vitest-environment jsdom
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import { t } from '../../i18n';
import type { DevicesClient } from './client';
import { openColab, type ColabInventory } from './colab';

beforeAll(() => {
  HTMLDialogElement.prototype.showModal = function showModal(this: HTMLDialogElement) { this.open = true; };
  HTMLDialogElement.prototype.close = function close(this: HTMLDialogElement, result?: string) {
    if (!this.open) return;
    this.open = false;
    this.returnValue = result ?? '';
    this.dispatchEvent(new Event('close'));
  };
});

afterEach(() => {
  document.body.replaceChildren();
  vi.restoreAllMocks();
});

describe('openColab graphical setup & zero-approval direct allocation', () => {
  it('loads the linked account on demand and lists only provider-eligible specifications', async () => {
    const gpu = { variant: 'VARIANT_GPU', accelerator: 'T4', shape: 'SHAPE_STANDARD' };
    const colabInventory = vi.fn().mockResolvedValue({
      configured: true,
      connected: true,
      runtimes: [{ name: 'runtimes/assigned', runtimeSpec: gpu, version: 'v1' }],
      runtime_specs: [{ eligible: true, key: gpu },
        { eligible: false, key: { ...gpu, accelerator: 'hidden-ineligible-spec' } }],
    });
    const disconnectColab = vi.fn().mockResolvedValue({ connected: false });
    const close = openColab({ colabInventory, disconnectColab } as unknown as DevicesClient, false, vi.fn());
    try {
      await vi.waitFor(() => expect(document.body.textContent).toContain('assigned'));
      expect(document.body.textContent).toContain(t('devicesPage.colab.specs'));
      expect(document.body.textContent).not.toContain('hidden-ineligible-spec');
      expect(colabInventory).toHaveBeenCalledOnce();
      const disconnect = Array.from(document.querySelectorAll('button'))
        .find(button => button.textContent === t('devicesPage.colab.disconnect'))!;
      disconnect.click();
      await vi.waitFor(() => expect(document.body.textContent).toContain(t('devicesPage.colab.connect')));
      expect(disconnectColab).toHaveBeenCalledOnce();
      expect(document.body.textContent).not.toContain('assigned');
    } finally {
      close();
    }
  });

  it('saves Google Cloud Console JSON via GUI and launches GPU directly without approval modal', async () => {
    let inventory: ColabInventory = {
      configured: false,
      connected: false,
      suggested_redirect_uri: 'http://localhost:8000/api/v4/resources/colab/oauth/callback',
    };
    const configureColab = vi.fn(async () => {
      inventory = {
        configured: true,
        connected: true,
        client_id_preview: '1234567890…content.com',
        redirect_uri: 'http://localhost:8000/api/v4/resources/colab/oauth/callback',
        runtimes: [],
        runtime_specs: [
          { eligible: true, key: { variant: 'VARIANT_GPU', accelerator: 'T4', shape: 'SHAPE_STANDARD' } },
        ],
        active_allocations: [],
      };
      return {
        configured: true,
        redirect_uri: 'http://localhost:8000/api/v4/resources/colab/oauth/callback',
        client_id_preview: '1234567890…content.com',
      };
    });
    const allocateColab = vi.fn(async () => ({
      allocation_id: 'rch-0123456789abcdef0123456789abcdef',
      state: 'ready' as const,
      outcome: 'created',
      runtime: {
        name: 'runtimes/gpu-t4-direct',
        version: 'v1',
        runtimeSpec: { variant: 'VARIANT_GPU', accelerator: 'T4', shape: 'SHAPE_STANDARD' },
      },
    }));
    const createResourceChange = vi.fn();
    const client = {
      colabInventory: vi.fn(async () => inventory),
      configureColab,
      allocateColab,
      createResourceChange,
    } as unknown as DevicesClient;

    const close = openColab(client, false, vi.fn(), vi.fn(), vi.fn());
    try {
      await vi.waitFor(() => expect(document.querySelector('.rh-colab__uri')?.textContent)
        .toBe('http://localhost:8000/api/v4/resources/colab/oauth/callback'));

      const textarea = document.querySelector<HTMLTextAreaElement>('.rh-colab__textarea')!;
      textarea.value = JSON.stringify({
        web: { client_id: 'cid', client_secret: 'csec' },
      });
      textarea.dispatchEvent(new Event('input'));

      const saveBtn = [...document.querySelectorAll<HTMLButtonElement>('dialog button')]
        .find(b => b.textContent === t('devicesPage.colab.saveConfig'))!;
      saveBtn.click();

      await vi.waitFor(() => expect(configureColab).toHaveBeenCalledOnce());
      await vi.waitFor(() => expect(document.querySelector('.rh-colab__connected-banner')).not.toBeNull());

      const launchBtn = [...document.querySelectorAll<HTMLButtonElement>('dialog button')]
        .find(b => b.textContent === t('devicesPage.colab.launchDirect'))!;
      launchBtn.click();

      await vi.waitFor(() => expect(allocateColab).toHaveBeenCalledOnce());
      expect(createResourceChange).not.toHaveBeenCalled();
    } finally {
      close();
    }
  });
});

describe('Colab OAuth', () => {
  it('uses builtin by default, keeps BYO folded and previews installed credentials without exposing the secret', async () => {
    const client = { colabInventory: async () => ({
      configured: true, connected: false, builtin_available: true, mode: 'builtin',
      suggested_redirect_uri: 'http://localhost:15000/api/v4/resources/colab/oauth/callback',
    }) };
    const close = openColab(client as unknown as DevicesClient, false, vi.fn());
    try {
      await vi.waitFor(() => expect(document.body.textContent).toContain(t('devicesPage.colab.builtinConnect')));
      expect(document.querySelector('textarea')).toBeNull();
      document.querySelector<HTMLButtonElement>('.rh-colab__advanced')!.click();
      const textarea = document.querySelector('textarea')!;
      textarea.value = JSON.stringify({ installed: { client_id: '1234567890-long-name.apps.googleusercontent.com',
        client_secret: 'GOCSPX-do-not-render', project_id: 'my-project', redirect_uris: ['http://localhost'] } });
      textarea.dispatchEvent(new Event('input'));
      expect(document.body.textContent).toContain('my-project');
      expect(document.body.textContent).not.toContain('do-not-render');
      expect(document.body.textContent).toContain(t('devicesPage.colab.uriWarning'));
      textarea.value = '{"web":{"client_id":"id"}}';
      textarea.dispatchEvent(new Event('input'));
      expect(document.body.textContent).toContain(t('devicesPage.colab.missingSecret'));
    } finally { close(); }
  });

  it('uses status only for the correlated callback and reloads inventory once', async () => {
    const popup = { location: { replace: vi.fn() }, close: vi.fn(), opener: window };
    vi.spyOn(window, 'open').mockReturnValue(popup as unknown as Window);
    const flow_id = 'a'.repeat(64);
    const colabInventory = vi.fn().mockResolvedValueOnce({ configured: true, connected: false, builtin_available: true })
      .mockResolvedValue({ connected: true, configured: true });
    const authorizeColab = vi.fn(async () => ({ authorization_url: 'https://accounts.google.com/o/oauth2/v2/auth', flow_id }));
    const colabStatus = vi.fn(async () => ({ flow_id, pending: false, connected: true }));
    const close = openColab({ colabInventory, authorizeColab, colabStatus } as unknown as DevicesClient, false, vi.fn());
    try {
      await vi.waitFor(() => expect(document.body.textContent).toContain(t('devicesPage.colab.builtinConnect')));
      Array.from(document.querySelectorAll('button')).find(b => b.textContent === t('devicesPage.colab.builtinConnect'))!.click();
      await vi.waitFor(() => expect(popup.location.replace).toHaveBeenCalledOnce());
      expect(authorizeColab).toHaveBeenCalledWith('builtin', true);
      window.dispatchEvent(new Event('focus'));
      await vi.waitFor(() => expect(document.querySelector('.rh-colab__connected-banner')).not.toBeNull());
      expect(colabInventory).toHaveBeenCalledTimes(2);
      window.dispatchEvent(new Event('focus'));
      expect(colabStatus).toHaveBeenCalledOnce();
    } finally { close(); }
  });

  it('offers project-specific recovery and retries inventory without reauthorizing', async () => {
    const action_url = 'https://console.cloud.google.com/apis/library/colaboratory.googleapis.com?project=demo-id';
    const colabInventory = vi.fn().mockRejectedValueOnce({ code: 'COLAB_API_DISABLED', action_url })
      .mockResolvedValue({ connected: true, configured: true });
    const close = openColab({ colabInventory } as unknown as DevicesClient, false, vi.fn());
    try {
      await vi.waitFor(() => expect(document.querySelector('dialog a')?.getAttribute('href')).toBe(action_url));
      Array.from(document.querySelectorAll('button')).find(b => b.textContent === t('devicesPage.colab.enabledRetry'))!.click();
      await vi.waitFor(() => expect(document.querySelector('.rh-colab__connected-banner')).not.toBeNull());
    } finally { close(); }
  });
});

describe('Colab runtime cards: release and background wait', () => {
  const gpu = { variant: 'VARIANT_GPU', accelerator: 'A100', shape: 'SHAPE_STANDARD' };

  beforeEach(() => {
    vi.stubGlobal('confirm', vi.fn(() => true));
  });

  it('shows a release button on copied runtimes and deletes at Google via the client', async () => {
    const releaseColab = vi.fn(async () => ({ released: 'runtimes/tofu-a100' }));
    const colabInventory = vi.fn().mockResolvedValue({
      configured: true,
      connected: true,
      runtimes: [{ name: 'runtimes/tofu-a100', runtimeSpec: gpu, version: 'v3' }],
      runtime_specs: [],
      active_allocations: [],
    });
    const close = openColab(
      { colabInventory, releaseColab } as unknown as DevicesClient,
      false, vi.fn(),
    );
    try {
      const releaseBtn = await vi.waitFor(() => {
        const b = Array.from(document.querySelectorAll<HTMLButtonElement>('button'))
          .find(x => x.textContent === t('devicesPage.colab.release'));
        if (!b) throw new Error('release button not rendered');
        return b;
      });
      expect(document.body.textContent).toContain('A100');
      releaseBtn.click();
      await vi.waitFor(() => expect(releaseColab).toHaveBeenCalledWith('runtimes/tofu-a100'));
      // After a confirmed release the runtime leaves the card list.
      await vi.waitFor(() => expect(document.body.textContent).not.toContain('tofu-a100'));
    } finally { close(); }
  });

  it('renders a waiting card with a cancel button and settles it locally', async () => {
    const cancelColabWait = vi.fn(async () => ({ cancelled: 'rch-0123456789abcdef0123456789abcdef' }));
    const colabInventory = vi.fn().mockResolvedValue({
      configured: true,
      connected: true,
      runtimes: [],
      runtime_specs: [],
      active_allocations: [],
      waiting_allocations: [
        { id: 'rch-0123456789abcdef0123456789abcdef', spec: gpu },
      ],
    });
    const close = openColab(
      { colabInventory, cancelColabWait } as unknown as DevicesClient,
      false, vi.fn(),
    );
    try {
      const cancelBtn = await vi.waitFor(() => {
        const b = Array.from(document.querySelectorAll<HTMLButtonElement>('button'))
          .find(x => x.textContent === t('devicesPage.colab.cancelWait'));
        if (!b) throw new Error('cancel-wait button not rendered');
        return b;
      });
      expect(document.body.textContent).toContain(t('devicesPage.colab.waitingTitle'));
      cancelBtn.click();
      await vi.waitFor(() => expect(cancelColabWait).toHaveBeenCalledWith('rch-0123456789abcdef0123456789abcdef'));
      await vi.waitFor(() => expect(document.body.textContent).not.toContain(t('devicesPage.colab.waitingTitle')));
    } finally { close(); }
  });

  it('keeps the runtime card when Google refuses the release', async () => {
    const releaseColab = vi.fn(async () => { throw { code: 'colab_release_unconfirmed' }; });
    const colabInventory = vi.fn().mockResolvedValue({
      configured: true,
      connected: true,
      runtimes: [{ name: 'runtimes/tofu-a100', runtimeSpec: gpu, version: 'v3' }],
      runtime_specs: [],
      active_allocations: [],
    });
    const close = openColab(
      { colabInventory, releaseColab } as unknown as DevicesClient,
      false, vi.fn(),
    );
    try {
      const releaseBtn = await vi.waitFor(() => {
        const b = Array.from(document.querySelectorAll<HTMLButtonElement>('button'))
          .find(x => x.textContent === t('devicesPage.colab.release'));
        if (!b) throw new Error('release button not rendered');
        return b;
      });
      releaseBtn.click();
      await vi.waitFor(() => expect(releaseColab).toHaveBeenCalledOnce());
      // The card stays: Google did not confirm the delete, so nothing is
      // claimed as released.
      await vi.waitFor(() => expect(document.body.textContent).toContain('tofu-a100'));
    } finally { close(); }
  });
});

describe('Colab consent and file recovery', () => {
  it('gives the test-user and consent steps after a denied same-tab callback', async () => {
    const client = { colabInventory: async () => ({ connected: false, configured: true,
      mode: 'custom_byo', oauth_error: { code: 'ACCESS_DENIED_TEST_USER' } }) };
    const close = openColab(client as unknown as DevicesClient, true, vi.fn());
    try {
      await vi.waitFor(() => expect(document.querySelectorAll('dialog ol li')).toHaveLength(2));
      expect(document.body.textContent).toContain(t('devicesPage.colab.testUser'));
      expect(document.body.textContent).toContain(t('devicesPage.colab.continueConsent'));
    } finally { close(); }
  });
  it('accepts a renamed JSON drop, previews the project and saves the full callback', async () => {
    const uri = 'http://localhost:15000/api/v4/resources/colab/oauth/callback';
    const client = { colabInventory: async () => ({ configured: false, connected: false, suggested_redirect_uri: uri }),
      configureColab: vi.fn() };
    const close = openColab(client as unknown as DevicesClient, false, vi.fn());
    try {
      await vi.waitFor(() => expect(document.querySelector('textarea')).not.toBeNull());
      const raw = JSON.stringify({ web: { client_id: 'id', client_secret: 'secret', project_id: 'demo-web', redirect_uris: [uri] } });
      const event = new Event('drop', { bubbles: true, cancelable: true });
      Object.defineProperty(event, 'dataTransfer', { value: { files: [{ name: 'download (2).json', text: async () => raw }] } });
      document.querySelector('textarea')!.dispatchEvent(event);
      await vi.waitFor(() => expect(document.body.textContent).toContain('demo-web'));
      expect(event.defaultPrevented).toBe(true);
      expect(document.body.textContent).not.toContain(t('devicesPage.colab.uriWarning'));
      Array.from(document.querySelectorAll('button')).find(b => b.textContent === t('devicesPage.colab.saveConfig'))!.click();
      expect(client.configureColab).toHaveBeenCalledWith({ google_json: raw, redirect_uri: uri });
    } finally { close(); }
  });
});

describe('Colab callback notification', () => {
  it('treats BroadcastChannel as a wake-up only and discards a superseded flow', async () => {
    const { waitForColab } = await import('./colab-oauth');
    let receiver: { onmessage?: () => void; close: () => void } | undefined;
    const close = vi.fn();
    vi.stubGlobal('BroadcastChannel', class {
      close = close;
      constructor(name: string) {
        expect(name).toBe('tofu.colab.active');
        receiver = this;
      }
    });
    const controller = new AbortController();
    try {
      const colabStatus = vi.fn().mockResolvedValueOnce({ flow_id: 'active', pending: true })
        .mockResolvedValueOnce({ flow_id: 'other', pending: false, connected: true });
      const result = waitForColab({ colabStatus } as unknown as DevicesClient, 'active', controller.signal);
      receiver!.onmessage!();
      await Promise.resolve();
      expect(close).not.toHaveBeenCalled();
      receiver!.onmessage!();
      await expect(result).rejects.toMatchObject({ code: 'invalid_oauth_state' });
      expect(close).toHaveBeenCalledOnce();
    } finally { controller.abort(); vi.unstubAllGlobals(); }
  });

  it('stops fallback polling when the dialog closes', async () => {
    const { waitForColab } = await import('./colab-oauth');
    const controller = new AbortController();
    const colabStatus = vi.fn(async () => ({ flow_id: 'pending', pending: true }));
    vi.useFakeTimers();
    vi.stubGlobal('BroadcastChannel', undefined);
    try {
      const result = waitForColab({ colabStatus } as unknown as DevicesClient, 'pending', controller.signal);
      await vi.advanceTimersToNextTimerAsync();
      expect(colabStatus).toHaveBeenCalledOnce();
      controller.abort();
      await expect(result).rejects.toMatchObject({ name: 'AbortError' });
      expect(vi.getTimerCount()).toBe(0);
    } finally { vi.useRealTimers(); vi.unstubAllGlobals(); }
  });
});

describe('Colab loading resilience, deduplication, and unified Google OAuth', () => {
  it('preserves connected UI with error detail and Retry button when live discovery fails transiently', async () => {
    const gpu = { variant: 'VARIANT_GPU', accelerator: 'A100', shape: 'SHAPE_STANDARD' };
    const colabInventory = vi.fn()
      .mockRejectedValueOnce({ code: 'colab_provider_unavailable', message: 'Google API timed out' })
      .mockResolvedValueOnce({
        configured: true,
        connected: true,
        runtimes: [{ name: 'runtimes/tofu-live', runtimeSpec: gpu, version: 'v1' }],
        runtime_specs: [{ eligible: true, key: gpu }],
        active_allocations: [],
      });
    const colabStatus = vi.fn().mockResolvedValue({
      configured: true,
      connected: true,
      mode: 'custom_byo',
      shared_google_client: true,
      active_allocations: [
        { id: 'rch-1', outcome: 'reused', runtime: { name: 'runtimes/tofu-a100', runtimeSpec: gpu, version: '' } },
        { id: 'rch-2', outcome: 'reused', runtime: { name: 'runtimes/tofu-a100', runtimeSpec: gpu, version: '' } },
      ],
    });
    const close = openColab(
      { colabInventory, colabStatus, allocateColab: vi.fn() } as unknown as DevicesClient,
      false,
      vi.fn(),
    );
    try {
      await vi.waitFor(() => expect(document.querySelector('.rh-colab__connected-banner')).not.toBeNull());
      expect(document.body.textContent).toContain('Google API timed out');
      // Duplicate allocations for the same runtime are deduplicated into one card.
      expect(document.querySelectorAll('.rh-colab__runtime-card')).toHaveLength(1);
      const retryBtn = [...document.querySelectorAll<HTMLButtonElement>('dialog button')]
        .find(b => b.textContent === t('devicesPage.retry'))!;
      expect(retryBtn).toBeTruthy();
      retryBtn.click();
      await vi.waitFor(() => expect(document.body.textContent).toContain('tofu-live'));
      expect(colabInventory).toHaveBeenCalledTimes(2);
    } finally {
      close();
    }
  });

  it('authorizes Google Colab and Google Drive together in one BYO sign-in when shared OAuth is configured', async () => {
    const popup = { location: { replace: vi.fn() }, close: vi.fn(), opener: window };
    vi.spyOn(window, 'open').mockReturnValue(popup as unknown as Window);
    const flow_id = 'b'.repeat(64);
    const colabInventory = vi.fn()
      .mockResolvedValueOnce({
        configured: true,
        connected: false,
        byo_configured: true,
        shared_google_client: true,
        client_source: 'gdrive',
        gdrive_connected: false,
        mode: 'custom_byo',
      })
      .mockResolvedValue({ configured: true, connected: true, gdrive_connected: true });
    const authorizeColab = vi.fn(async () => ({
      authorization_url: 'https://accounts.google.com/o/oauth2/v2/auth',
      flow_id,
    }));
    const colabStatus = vi.fn(async () => ({ flow_id, pending: false, connected: true }));
    const close = openColab(
      { colabInventory, authorizeColab, colabStatus } as unknown as DevicesClient,
      false,
      vi.fn(),
    );
    try {
      await vi.waitFor(() => expect(document.body.textContent).toContain(t('devicesPage.colab.sharedReadyToConnect')));
      const connectBtn = [...document.querySelectorAll<HTMLButtonElement>('dialog button')]
        .find(b => b.textContent === t('devicesPage.colab.connect'))!;
      connectBtn.click();
      await vi.waitFor(() => expect(authorizeColab).toHaveBeenCalledWith(
        'custom_byo',
        true,
        { include_drive: true, drive_access_scope: 'read_write' },
      ));
      window.dispatchEvent(new Event('focus'));
      await vi.waitFor(() => expect(document.body.textContent).toContain(t('devicesPage.colab.sharedWithDriveDesc')));
    } finally {
      close();
    }
  });
});
