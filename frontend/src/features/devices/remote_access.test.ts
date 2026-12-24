// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const mockTransportRequest = vi.fn();

vi.mock('../../api/transport', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../api/transport')>();
  return {
    ...actual,
    request: (...args: unknown[]) => mockTransportRequest(...args),
  };
});

vi.mock('../../i18n', () => ({
  t: (key: string) => key,
}));

import { openRemoteAccess, type RemoteAccessStatus } from './remote_access';
import type { DevicesClient } from './client';

function makeStatus(overrides: Partial<RemoteAccessStatus> = {}): RemoteAccessStatus {
  return {
    config: {
      provider: 'tailscale',
      auto_start: false,
      cloudflare_protocol: 'http2',
      custom_public_url: null,
      has_cloudflare_token: false,
      has_frp_token: false,
      updated_at_ms: 1000,
    },
    runtime: {
      state: 'stopped',
      provider: 'tailscale',
      public_url: null,
      public_host: null,
      started_at_ms: null,
      last_error: null,
      recent_logs: [],
    },
    binaries: {
      cloudflared: { installed: false, auto_install_supported: true },
      frpc: { installed: false, auto_install_supported: false },
    },
    tailscale: {
      installed: true,
      running: true,
      dns_name: 'mac-studio.tailnet.ts.net',
      tailscale_ip: '100.64.0.10',
      suggested_url: 'http://mac-studio.tailnet.ts.net:15000',
    },
    local_port: 15000,
    auth_mode: 'token',
    tunnel_auth_enforced: true,
    mobile_tokens: [],
    connect: {
      url: 'http://mac-studio.tailnet.ts.net:15000',
      name: 'mac-studio.tailnet.ts.net',
      deep_link: 'tofu://connect?url=http%3A%2F%2Fmac-studio.tailnet.ts.net%3A15000',
      app_qr: 'data:image/png;base64,iVBORw0KGgo=',
      web_qr: 'data:image/png;base64,iVBORw0KGgo=',
    },
    ...overrides,
  };
}

async function settle() {
  for (let i = 0; i < 6; i += 1) await new Promise((r) => setTimeout(r, 0));
}

describe('remote access panel mobile UX', () => {
  const originalApiUrl = (window as unknown as { apiUrl?: (p: string) => string }).apiUrl;

  beforeEach(() => {
    document.body.innerHTML = '';
    if (!HTMLDialogElement.prototype.showModal) {
      HTMLDialogElement.prototype.showModal = function showModal(this: HTMLDialogElement) {
        this.setAttribute('open', '');
      };
    }
    if (!HTMLDialogElement.prototype.close) {
      HTMLDialogElement.prototype.close = function close(this: HTMLDialogElement) {
        this.removeAttribute('open');
      };
    }
  });

  afterEach(() => {
    (window as unknown as { apiUrl?: (p: string) => string }).apiUrl = originalApiUrl;
    document.body.innerHTML = '';
    mockTransportRequest.mockReset();
    vi.restoreAllMocks();
  });

  it('resolves Android APK page href via subpath-aware resolvePath / window.apiUrl', async () => {
    (window as unknown as { apiUrl?: (p: string) => string }).apiUrl = (path: string) => `/subpath/tofu${path}`;
    const client = {
      home: vi.fn(async () => ({state: 'ok', value: {androidUrl: '/api/v4/mobile/android'}})),
      remoteAccessStatus: vi.fn(async () => makeStatus()),
      mintMobileLink: vi.fn(async () => ({
        url: 'http://mac-studio.tailnet.ts.net:15000/?token=tofu_admin_test',
        public_url: 'http://mac-studio.tailnet.ts.net:15000',
        qr: 'data:image/png;base64,iVBORw0KGgo=',
        key_id: 'k_1',
        prefix: 'tofu_admin_t',
        label: 'Phone',
        expires_at: 2_000_000_000,
      })),
    } as unknown as DevicesClient;

    const close = openRemoteAccess(client, () => {});
    await settle();

    const appTab = [...document.querySelectorAll('button')].find(
      (b) => b.textContent === 'devicesPage.remote.tabAppQr',
    );
    expect(appTab).toBeTruthy();
    appTab!.click();
    await settle();

    const apkLink = document.querySelector<HTMLAnchorElement>('a.rh-colab__ext-link');
    expect(apkLink).toBeTruthy();
    expect(apkLink!.getAttribute('href')).toBe('/subpath/tofu/api/v4/mobile/android');
    close();
  });

  it('offers both LAN QR codes without an APK, public tunnel or implicit credential', async () => {
    const lan = {url: 'http://lan.test', ip: '192.0.2.1', deep_link: 'tofu://connect?url=http://lan.test',
      web_qr: 'data:image/png;base64,d2Vi', app_qr: 'data:image/png;base64,YXBw'};
    const client = {
      home: vi.fn(async () => ({state: 'ok', value: {}})),
      remoteAccessStatus: vi.fn(async () => makeStatus({connect: null, lan})),
      mintMobileLink: vi.fn(),
    } as unknown as DevicesClient;
    const close = openRemoteAccess(client, () => {});
    await settle();
    const image = () => document.querySelector<HTMLImageElement>('.rh-remote__qr-card img')?.src;
    expect(image()).toBe(lan.web_qr);
    expect(client.home).not.toHaveBeenCalled();
    [...document.querySelectorAll('button')].find(b => b.textContent === 'devicesPage.remote.tabAppQr')!.click();
    await settle();
    expect(image()).toBe(lan.app_qr);
    expect(document.querySelector('.rh-remote__qr-card a')).toBeNull();
    expect(document.body.textContent).toContain('devicesPage.remote.noApk');
    expect(client.mintMobileLink).not.toHaveBeenCalled();
    close();
  });

  it('forwards active st.connect.url when minting a mobile QR link (Tailscale support)', async () => {
    const mintMobileLink = vi.fn(async () => ({
      url: 'http://mac-studio.tailnet.ts.net:15000/?token=tofu_admin_test',
      public_url: 'http://mac-studio.tailnet.ts.net:15000',
      qr: 'data:image/png;base64,iVBORw0KGgo=',
      key_id: 'k_1',
      prefix: 'tofu_admin_t',
      label: 'My Phone',
      expires_at: 2_000_000_000,
    }));
    const client = {
      remoteAccessStatus: vi.fn(async () => makeStatus()),
      mintMobileLink,
    } as unknown as DevicesClient;

    const close = openRemoteAccess(client, () => {});
    await settle();

    const mintBtn = [...document.querySelectorAll('button')].find(
      (b) => b.textContent === 'devicesPage.remote.mintMobileQrBtn',
    );
    expect(mintBtn).toBeTruthy();
    mintBtn!.click();
    await settle();

    expect(mintMobileLink).toHaveBeenCalledWith({
      label: 'My Phone',
      ttl_days: 30,
      url: 'http://mac-studio.tailnet.ts.net:15000',
    });
    close();
  });

  it('installs cloudflared and automatically starts the quick tunnel in one click', async () => {
    let installed = false;
    const installCloudflared = vi.fn(async () => {
      installed = true;
      return { binary: 'cloudflared', status: 'installed' as const, path: '/tmp/cloudflared' };
    });
    const configureRemoteAccess = vi.fn(async () => ({}));
    const startRemoteAccess = vi.fn(async () => ({
      runtime: {
        state: 'running' as const,
        provider: 'cloudflare_quick' as const,
        public_url: 'https://campus-demo.trycloudflare.com',
      },
    }));
    const client = {
      remoteAccessStatus: vi.fn(async () => makeStatus({
        config: {
          provider: 'cloudflare_quick',
          auto_start: false,
          cloudflare_protocol: 'http2',
          custom_public_url: null,
          has_cloudflare_token: false,
          has_frp_token: false,
          updated_at_ms: 1000,
        },
        binaries: {
          cloudflared: { installed, auto_install_supported: true },
          frpc: { installed: false, auto_install_supported: false },
        },
        connect: null,
      })),
      installCloudflared,
      configureRemoteAccess,
      startRemoteAccess,
    } as unknown as DevicesClient;

    const close = openRemoteAccess(client, () => {});
    await settle();

    const btn = [...document.querySelectorAll('button')].find(
      (b) => b.textContent === 'devicesPage.remote.installAndStartBtn',
    );
    expect(btn).toBeTruthy();
    btn!.click();
    await settle();

    expect(installCloudflared).toHaveBeenCalledTimes(1);
    expect(startRemoteAccess).toHaveBeenCalledTimes(1);
    close();
  });

  it('places the live QR connect card above provider settings and offers a proxy settings shortcut on error', async () => {
    const openNetworkSettings = vi.fn();
    const installCloudflared = vi.fn(async () => ({
      binary: 'cloudflared',
      status: 'failed' as const,
      detail: 'Cloudflare release download failed',
    }));
    const client = {
      remoteAccessStatus: vi.fn(async () => makeStatus({
        config: {
          provider: 'cloudflare_quick',
          auto_start: false,
          cloudflare_protocol: 'http2',
          custom_public_url: null,
          has_cloudflare_token: false,
          has_frp_token: false,
          updated_at_ms: 1000,
        },
      })),
      installCloudflared,
    } as unknown as DevicesClient;

    const close = openRemoteAccess(client, () => {}, undefined, { openNetworkSettings });
    await settle();

    const qrCard = document.querySelector('.rh-remote__qr-card');
    const providerPills = document.querySelector('.rh-colab__spec-pills');
    expect(qrCard).toBeTruthy();
    expect(providerPills).toBeTruthy();
    expect(qrCard!.compareDocumentPosition(providerPills!) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();

    const installBtn = [...document.querySelectorAll('button')].find(
      (b) => b.textContent === 'devicesPage.remote.installAndStartBtn',
    );
    installBtn!.click();
    await settle();

    const proxyBtn = [...document.querySelectorAll('button')].find(
      (b) => b.textContent === 'devicesPage.hub.openProxySettings',
    );
    expect(proxyBtn).toBeTruthy();
    proxyBtn!.click();
    expect(openNetworkSettings).toHaveBeenCalledTimes(1);
    close();
  });

  it('promotes 1-click passwordless login link copy and inline owner credentials reset inside Remote Access console', async () => {
    document.documentElement.lang = 'zh-CN';
    const writeText = vi.fn(async () => {});
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: { writeText },
    });
    mockTransportRequest.mockResolvedValue({
      owner_email: 'reset-owner@example.com',
      owner_password_configured: true,
      owner_password_invalid: false,
    });
    const mintMobileLink = vi.fn(async () => ({
      credential_id: 'k_cf1',
      credential_name: 'Mobile / Remote Access · My Phone',
      credential_prefix: 'tofu_admin_cf',
      expires_at: 2_000_000_000,
      url: 'https://demo.trycloudflare.com',
      login_url: 'https://demo.trycloudflare.com/?token=tofu_admin_cf999',
      login_qr: 'data:image/png;base64,iVBORw0KGgo=',
      app_deep_link: 'tofu://connect?url=https%3A%2F%2Fdemo.trycloudflare.com',
      app_qr: 'data:image/png;base64,iVBORw0KGgo=',
    }));

    let currentEmail = 'initial@example.com';
    const client = {
      remoteAccessStatus: vi.fn(async () => makeStatus({
        owner_email: currentEmail,
        owner_password_configured: true,
        owner_password_invalid: false,
        runtime: {
          state: 'running',
          provider: 'cloudflare_quick',
          public_url: 'https://demo.trycloudflare.com',
          public_host: 'demo.trycloudflare.com',
          started_at_ms: 1000,
          last_error: null,
          recent_logs: [],
        },
        connect: {
          url: 'https://demo.trycloudflare.com',
          name: 'demo.trycloudflare.com',
          deep_link: 'tofu://connect?url=https%3A%2F%2Fdemo.trycloudflare.com',
          app_qr: 'data:image/png;base64,iVBORw0KGgo=',
          web_qr: 'data:image/png;base64,iVBORw0KGgo=',
        },
      })),
      mintMobileLink,
    } as unknown as DevicesClient;

    const close = openRemoteAccess(client, () => {});
    await settle();

    // Primary passwordless copy button mints and copies ?token=... link.
    const magicBtn = [...document.querySelectorAll('button')].find(
      (b) => b.textContent?.includes('复制免密登录链接'),
    );
    expect(magicBtn).toBeTruthy();
    magicBtn!.click();
    await settle();
    expect(mintMobileLink).toHaveBeenCalledTimes(1);
    expect(writeText).toHaveBeenCalledWith('https://demo.trycloudflare.com/?token=tofu_admin_cf999');

    // Owner credentials panel shows configured email and supports inline password reset.
    const credSection = document.querySelector('.rh-remote__owner-auth');
    expect(credSection?.textContent).toContain('initial@example.com');
    const resetToggle = [...credSection!.querySelectorAll('button')].find(
      (b) => b.textContent?.includes('修改/重置密码'),
    );
    expect(resetToggle).toBeTruthy();
    resetToggle!.click();
    await settle();

    const inputs = [...document.querySelectorAll<HTMLInputElement>('.rh-remote__owner-auth input')];
    expect(inputs.length).toBe(3);
    inputs[0].value = 'reset-owner@example.com';
    inputs[0].dispatchEvent(new Event('input'));
    inputs[1].value = 'new-strong-password';
    inputs[1].dispatchEvent(new Event('input'));
    inputs[2].value = 'new-strong-password';
    inputs[2].dispatchEvent(new Event('input'));

    currentEmail = 'reset-owner@example.com';
    const saveBtn = [...document.querySelectorAll('.rh-remote__owner-auth button')].find(
      (b) => b.textContent?.includes('保存账号密码'),
    );
    expect(saveBtn).toBeTruthy();
    (saveBtn as HTMLButtonElement).click();
    await settle();

    expect(mockTransportRequest).toHaveBeenCalledWith(
      '/api/v4/auth/owner-credentials',
      expect.objectContaining({
        method: 'POST',
        json: { email: 'reset-owner@example.com', password: 'new-strong-password' },
      }),
    );
    expect(document.querySelector('.rh-remote__owner-auth')?.textContent).toContain('reset-owner@example.com');
    close();
  });

  it('renders plain-language 429 recovery card with direct retry, Named Tunnel, Tailscale, and LAN QR 1-click actions', async () => {
    const configureRemoteAccess = vi.fn(async () => ({}));
    const startRemoteAccess = vi.fn(async () => ({
      runtime: {
        state: 'running' as const,
        provider: 'cloudflare_quick' as const,
        public_url: 'https://direct-retry-ok.trycloudflare.com',
        egress_mode: 'direct',
      },
    }));
    const mintMobileLink = vi.fn(async () => ({
      credential_id: 'k_lan1',
      credential_name: 'Mobile / Remote Access · My Phone',
      credential_prefix: 'tofu_admin_la',
      expires_at: 2_000_000_000,
      url: 'http://192.168.1.50:15000',
      login_url: 'http://192.168.1.50:15000/?token=tofu_admin_lan99',
      login_qr: 'data:image/png;base64,iVBORw0KGgo=',
      app_deep_link: 'tofu://connect?url=http%3A%2F%2F192.168.1.50%3A15000',
      app_qr: 'data:image/png;base64,iVBORw0KGgo=',
    }));

    const client = {
      remoteAccessStatus: vi.fn(async () => makeStatus({
        config: {
          provider: 'cloudflare_quick',
          auto_start: false,
          cloudflare_protocol: 'http2',
          direct_mode: false,
          custom_public_url: null,
          has_cloudflare_token: false,
          has_frp_token: false,
          updated_at_ms: 1000,
        },
        runtime: {
          state: 'error',
          provider: 'cloudflare_quick',
          public_url: null,
          public_host: null,
          started_at_ms: 1000,
          last_error: 'Cloudflare Quick Tunnel (trycloudflare.com) temporarily rate-limited this egress IP (HTTP 429).',
          last_error_code: 'quick_tunnel_rate_limited',
          egress_mode: 'proxy',
          recent_logs: ['quick tunnel provisioning failed with status 429'],
        },
        binaries: {
          cloudflared: { installed: true, path: 'data/bin/cloudflared', auto_install_supported: true },
          tailscale: { installed: false, auto_install_supported: true },
          frpc: { installed: false, auto_install_supported: true },
        },
        tailscale: { installed: false, running: false },
        lan: {
          url: 'http://192.168.1.50:15000',
          ip: '192.168.1.50',
          deep_link: 'tofu://connect?url=http%3A%2F%2F192.168.1.50%3A15000',
          web_qr: 'data:image/png;base64,iVBORw0KGgo=',
          app_qr: 'data:image/png;base64,iVBORw0KGgo=',
        },
        connect: null,
      })),
      configureRemoteAccess,
      startRemoteAccess,
      mintMobileLink,
    } as unknown as DevicesClient;

    const close = openRemoteAccess(client, () => {});
    await settle();

    // Hero card reflects rate_limited state and rate-limit recovery card is visible.
    const hero = document.querySelector<HTMLElement>('.rh-remote__hero');
    expect(hero?.dataset.state).toBe('rate_limited');
    const rlCard = document.querySelector('.rh-remote__rate-limit-card');
    expect(rlCard).toBeTruthy();
    expect(rlCard!.textContent).toContain('devicesPage.remote.rateLimitTitle');

    // Logs drawer is collapsed by default.
    const logsDrawer = document.querySelector<HTMLDetailsElement>('.rh-remote__logs-drawer');
    expect(logsDrawer).toBeTruthy();
    expect(logsDrawer!.open).toBe(false);

    // 1-click LAN QR button shows LAN URL & mints passwordless LAN QR.
    const lanBtn = [...rlCard!.querySelectorAll('button')].find(
      (b) => b.textContent === 'devicesPage.remote.rateLimitShowLanQr',
    );
    expect(lanBtn).toBeTruthy();
    lanBtn!.click();
    await settle();
    expect(document.querySelector('.rh-remote__lan-panel')?.textContent).toContain('http://192.168.1.50:15000');

    const mintLanBtn = [...document.querySelectorAll<HTMLButtonElement>('.rh-remote__lan-panel button')].find(
      (b) => b.textContent === 'devicesPage.remote.mintLanLoginQrBtn',
    );
    expect(mintLanBtn).toBeTruthy();
    mintLanBtn!.click();
    await settle();
    expect(mintMobileLink).toHaveBeenCalledWith(expect.objectContaining({
      url: 'http://192.168.1.50:15000',
    }));

    // 1-click direct retry passes direct_mode: true.
    const retryDirectBtn = [...document.querySelectorAll<HTMLButtonElement>('.rh-remote__rate-limit-card button')].find(
      (b) => b.textContent === 'devicesPage.remote.rateLimitRetryDirect',
    );
    expect(retryDirectBtn).toBeTruthy();
    retryDirectBtn!.click();
    await settle();
    expect(startRemoteAccess).toHaveBeenCalledWith(expect.objectContaining({
      provider: 'cloudflare_quick',
      direct_mode: true,
    }));

    // 1-click switch to Named Tunnel & Tailscale.
    const namedBtn = [...document.querySelectorAll<HTMLButtonElement>('.rh-remote__rate-limit-card button')].find(
      (b) => b.textContent === 'devicesPage.remote.rateLimitSwitchNamed',
    );
    namedBtn!.click();
    await settle();
    expect(document.body.textContent).toContain('devicesPage.remote.cfTokenLabel');

    close();
  });

  it('auto-installs Tailscale, displays auth QR on needs_auth, and renders mobile Tailscale download QR tabs', async () => {
    let tsInstalled = false;
    let authState: 'stopped' | 'needs_auth' = 'stopped';
    const installRemoteBinary = vi.fn(async (binary: string) => {
      if (binary === 'tailscale') tsInstalled = true;
      return { binary, status: 'installed', path: 'data/bin/tailscale' };
    });
    const configureRemoteAccess = vi.fn(async () => ({}));
    const startRemoteAccess = vi.fn(async () => {
      authState = 'needs_auth';
      return {
        runtime: {
          state: 'needs_auth' as const,
          provider: 'tailscale' as const,
          auth_url: 'https://login.tailscale.com/a/qr1234',
          auth_qr: 'data:image/png;base64,iVBORw0KGgo=',
        },
      };
    });

    const client = {
      remoteAccessStatus: vi.fn(async () => makeStatus({
        config: {
          provider: 'tailscale',
          auto_start: false,
          cloudflare_protocol: 'http2',
          custom_public_url: null,
          has_cloudflare_token: false,
          has_frp_token: false,
          updated_at_ms: 1000,
        },
        runtime: {
          state: authState,
          provider: 'tailscale',
          public_url: null,
          public_host: null,
          started_at_ms: 1000,
          auth_url: authState === 'needs_auth' ? 'https://login.tailscale.com/a/qr1234' : null,
          auth_qr: authState === 'needs_auth' ? 'data:image/png;base64,iVBORw0KGgo=' : null,
          last_error: null,
          recent_logs: [],
        },
        binaries: {
          cloudflared: { installed: true, auto_install_supported: true },
          tailscale: { installed: tsInstalled, auto_install_supported: true },
          frpc: { installed: false, auto_install_supported: true },
        },
        tailscale: {
          installed: tsInstalled,
          daemon_installed: tsInstalled,
          running: false,
        },
        tailscale_app_qrs: {
          universal: { url: 'https://tailscale.com/download', qr: 'data:image/png;base64,UNI' },
          ios: { url: 'https://apps.apple.com/app/tailscale/id1475387142', qr: 'data:image/png;base64,IOS' },
          android: { url: 'https://play.google.com/store/apps/details?id=com.tailscale.ipn', qr: 'data:image/png;base64,AND' },
        },
        connect: null,
      })),
      installRemoteBinary,
      configureRemoteAccess,
      startRemoteAccess,
    } as unknown as DevicesClient;

    const close = openRemoteAccess(client, () => {});
    await settle();

    // Mobile Tailscale client download QR card switches between Universal / iOS / Android.
    const dlCard = document.querySelector('.rh-remote__app-download-card');
    expect(dlCard).toBeTruthy();
    expect(dlCard!.querySelector<HTMLImageElement>('img')?.getAttribute('src')).toBe('data:image/png;base64,UNI');
    const iosBtn = [...dlCard!.querySelectorAll('button')].find((b) => b.textContent === 'iOS App Store');
    iosBtn!.click();
    await settle();
    expect(document.querySelector<HTMLImageElement>('.rh-remote__app-download-card img')?.getAttribute('src'))
      .toBe('data:image/png;base64,IOS');

    // One-click Install & Start Tailscale installs tailscale+tailscaled and starts QR auth.
    const tsInstallBtn = [...document.querySelectorAll('button')].find(
      (b) => b.textContent === 'devicesPage.remote.installAndStartTailscaleBtn',
    );
    expect(tsInstallBtn).toBeTruthy();
    tsInstallBtn!.click();
    await settle();

    expect(installRemoteBinary).toHaveBeenCalledWith('tailscale');
    expect(startRemoteAccess).toHaveBeenCalledWith(expect.objectContaining({ provider: 'tailscale' }));

    // Auth QR card appears for scanning on phone.
    const authCard = document.querySelector('.rh-remote__auth-card');
    expect(authCard).toBeTruthy();
    expect(authCard!.textContent).toContain('https://login.tailscale.com/a/qr1234');
    expect(authCard!.querySelector<HTMLImageElement>('img')?.getAttribute('src'))
      .toBe('data:image/png;base64,iVBORw0KGgo=');
    close();
  });

  it('renders Tailscale Serve error state with sanitized enable link and hides unreachable connect QR', async () => {
    document.documentElement.lang = 'en';
    const client = {
      remoteAccessStatus: vi.fn(async () => makeStatus({
        runtime: {
          state: 'error',
          provider: 'tailscale',
          public_url: null,
          public_host: null,
          started_at_ms: 1000,
          last_error: 'Tailscale Serve is not enabled on your tailnet.',
          last_error_code: 'tailscale_serve_not_enabled',
          serve_enable_url: 'https://login.tailscale.com/f/serve?node=nABC123',
          egress_mode: 'userspace',
          recent_logs: [],
        },
        tailscale: {
          installed: true,
          daemon_installed: true,
          running: false,
        },
        connect: null,
      })),
    } as unknown as DevicesClient;

    const close = openRemoteAccess(client, () => {});
    await settle();

    const hero = document.querySelector<HTMLElement>('.rh-remote__hero');
    expect(hero?.dataset.state).toBe('error');
    const card = document.querySelector('.rh-remote__serve-error-card');
    expect(card).toBeTruthy();
    expect(card!.textContent).toContain('Tailscale Serve is not enabled on your tailnet.');
    const link = card!.querySelector<HTMLAnchorElement>('a.rh-remote__serve-enable-link');
    expect(link).toBeTruthy();
    expect(link!.getAttribute('href')).toBe('https://login.tailscale.com/f/serve?node=nABC123');
    expect(link!.getAttribute('target')).toBe('_blank');
    expect(link!.getAttribute('rel')).toBe('noopener noreferrer');
    expect(link!.textContent).toContain('Enable Tailscale Serve');
    expect(document.querySelector('.rh-remote__qr-card')).toBeNull();
    close();
    document.body.innerHTML = '';

    // Unsafe/external serve_enable_url is rejected and never rendered as a link.
    const unsafeClient = {
      remoteAccessStatus: vi.fn(async () => makeStatus({
        runtime: {
          state: 'error',
          provider: 'tailscale',
          public_url: null,
          last_error: 'Tailscale Serve failed.',
          last_error_code: 'tailscale_serve_failed',
          serve_enable_url: 'https://evil.example.com/f/serve?node=n1',
          recent_logs: [],
        },
        connect: null,
      })),
    } as unknown as DevicesClient;

    const closeUnsafe = openRemoteAccess(unsafeClient, () => {});
    await settle();
    expect(document.querySelector('.rh-remote__serve-error-card')).toBeTruthy();
    expect(document.querySelector('a.rh-remote__serve-enable-link')).toBeNull();
    closeUnsafe();
  });

  it('renders Cloudflare 429 direct-fallback timeout as rate-limited error with actionable detail instead of spinning', async () => {
    document.documentElement.lang = 'en';
    const detail = 'Cloudflare Quick Tunnel hit HTTP 429 via the outbound proxy, and the direct fallback timed out without connecting. Switch to a Cloudflare Named Tunnel or Tailscale.';
    const client = {
      remoteAccessStatus: vi.fn(async () => makeStatus({
        config: {
          provider: 'cloudflare_quick',
          auto_start: false,
          cloudflare_protocol: 'http2',
          custom_public_url: null,
          has_cloudflare_token: false,
          has_frp_token: false,
          updated_at_ms: 1000,
        },
        runtime: {
          state: 'error',
          provider: 'cloudflare_quick',
          public_url: null,
          public_host: null,
          started_at_ms: 1000,
          last_error: detail,
          last_error_code: 'quick_tunnel_rate_limited',
          egress_mode: 'direct_fallback',
          recent_logs: [],
        },
        binaries: {
          cloudflared: { installed: true, path: 'data/bin/cloudflared', auto_install_supported: true },
          frpc: { installed: false, auto_install_supported: true },
        },
        tailscale: { installed: false, running: false },
        connect: null,
      })),
    } as unknown as DevicesClient;

    const close = openRemoteAccess(client, () => {});
    await settle();

    const hero = document.querySelector<HTMLElement>('.rh-remote__hero');
    expect(hero?.dataset.state).toBe('rate_limited');
    const rlCard = document.querySelector('.rh-remote__rate-limit-card');
    expect(rlCard).toBeTruthy();
    expect(rlCard!.textContent).toContain('devicesPage.remote.rateLimitExplainAfterDirect');
    expect(rlCard!.textContent).toContain(detail);
    expect(rlCard!.textContent).toContain('devicesPage.remote.rateLimitSwitchNamed');
    expect(rlCard!.textContent).toContain('devicesPage.remote.rateLimitSwitchTailscale');
    close();
  });
});
