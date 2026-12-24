// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { featureRegistry } from '../../feature-registry';
import { beginSettingsReadSession, retireSettingsReads } from './panel-read-session';
import { renderClientAccess } from './client-access';

vi.mock('../../i18n', () => ({
  t: (key: string, args: Record<string, string> = {}) =>
    args.os ? `${key}:${args.os}` : key,
}));

const remoteAccessStatus = vi.fn();
vi.mock('../devices/client', () => ({
  createDevicesClient: () => ({ remoteAccessStatus }),
}));

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function mountPanel(withCard = true): HTMLElement {
  document.body.innerHTML = withCard
    ? '<div class="stg-mobile-card"><div id="settingsClientAccess" hidden></div></div>'
    : '<div id="settingsClientAccess" hidden></div>';
  return document.getElementById('settingsClientAccess')!;
}

async function renderWithStatus(status: unknown): Promise<HTMLElement> {
  const panel = mountPanel();
  const prevCalls = remoteAccessStatus.mock.calls.length;
  remoteAccessStatus.mockResolvedValueOnce(status);
  renderClientAccess(beginSettingsReadSession());
  await vi.waitFor(() => expect(remoteAccessStatus).toHaveBeenCalledTimes(prevCalls + 1));
  await Promise.resolve();
  await Promise.resolve();
  return panel;
}

const flushMicrotasks = async () => {
  for (let i = 0; i < 6; i += 1) await Promise.resolve();
};

function readBlobText(blob: Blob): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result ?? ''));
    reader.onerror = () => reject(reader.error ?? new Error('FileReader failed'));
    reader.readAsText(blob);
  });
}

const originalCreateObjectURL = URL.createObjectURL;
const originalRevokeObjectURL = URL.revokeObjectURL;

beforeEach(() => {
  document.body.innerHTML = '';
  remoteAccessStatus.mockReset();
  // Default jsdom origin is http://localhost:3000 (loopback), so `local` is undefined
  // unless a test overrides `apiUrl`.
  vi.stubGlobal('apiUrl', (path: string) => path);
});

afterEach(() => {
  retireSettingsReads();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  delete featureRegistry.closeSettings;
  Object.defineProperty(URL, 'createObjectURL', {
    configurable: true,
    writable: true,
    value: originalCreateObjectURL,
  });
  Object.defineProperty(URL, 'revokeObjectURL', {
    configurable: true,
    writable: true,
    value: originalRevokeObjectURL,
  });
  document.body.innerHTML = '';
  history.replaceState(null, '', '/');
});

describe('renderClientAccess', () => {
  it('returns undefined when the mount panel is absent', () => {
    expect(renderClientAccess(beginSettingsReadSession())).toBeUndefined();
    expect(remoteAccessStatus).not.toHaveBeenCalled();
  });

  describe('webBase validation and localhost empty state', () => {
    it.each([
      // Loopback IPv4 (127.0.0.0/8) and alternate forms normalized by WHATWG URL
      ['IPv4 loopback', 'http://127.0.0.1:15000'],
      ['IPv4 loopback /8 upper', 'http://127.255.255.254:15000'],
      ['IPv4 loopback /8 base', 'http://127.0.0.0:15000'],
      ['IPv4 loopback shorthand', 'http://127.1:15000'],
      ['IPv4 loopback octal', 'http://0177.0.0.1:15000'],
      ['IPv4 loopback decimal', 'http://2130706433:15000'],
      ['IPv4 loopback trailing dot', 'http://127.0.0.1.:15000'],
      // Unspecified / "this network" IPv4 (0.0.0.0/8)
      ['IPv4 unspecified', 'http://0.0.0.0:15000'],
      ['IPv4 this-network 0.x.x.x', 'http://0.1.2.3:15000'],
      ['IPv4 this-network shorthand', 'http://0.1:15000'],
      // Localhost names
      ['localhost', 'http://localhost:15000'],
      ['localhost uppercase with dot', 'http://LOCALHOST.:15000'],
      ['subdomain localhost', 'https://tofu.localhost:15000'],
      ['subdomain localhost trailing dot', 'https://a.b.localhost.'],
      // IPv6 loopback & unspecified (compressed and expanded)
      ['IPv6 loopback', 'http://[::1]:15000'],
      ['IPv6 loopback expanded', 'http://[0:0:0:0:0:0:0:1]:15000'],
      ['IPv6 loopback leading zeros', 'http://[::0001]:15000'],
      ['IPv6 unspecified', 'http://[::]:15000'],
      ['IPv6 unspecified expanded', 'http://[0:0:0:0:0:0:0:0]:15000'],
      // IPv4-mapped IPv6 loopback (::ffff:127.0.0.0/8)
      ['mapped IPv6 loopback hex', 'http://[::ffff:7f00:1]:15000'],
      ['mapped IPv6 loopback hex upper', 'http://[::FFFF:7F00:0001]:15000'],
      ['mapped IPv6 loopback /8 low', 'http://[::ffff:7f00:0]:15000'],
      ['mapped IPv6 loopback /8 high', 'http://[::ffff:7fff:ffff]:15000'],
      ['mapped IPv6 loopback /8 mid', 'http://[::ffff:7f12:3456]:15000'],
      ['mapped IPv6 loopback dotted', 'http://[::ffff:127.0.0.1]:15000'],
      ['mapped IPv6 loopback dotted upper', 'http://[::FFFF:127.255.255.255]:15000'],
      ['mapped IPv6 loopback expanded prefix', 'http://[0:0:0:0:0:ffff:127.0.0.1]:15000'],
      // IPv4-mapped IPv6 unspecified / this-network (::ffff:0.0.0.0/8)
      ['mapped IPv6 unspecified hex', 'http://[::ffff:0:0]:15000'],
      ['mapped IPv6 unspecified dotted', 'http://[::ffff:0.0.0.0]:15000'],
      ['mapped IPv6 this-network', 'http://[::ffff:0.1.2.3]:15000'],
      ['mapped IPv6 unspecified expanded', 'http://[0:0:0:0:0:FFFF:0:0]:15000'],
      // Credentials, query, fragment, unsafe schemes, malformed
      ['embedded username and password', 'https://alice:secret@example.com/'],
      ['embedded username only', 'https://alice@example.com/'],
      ['embedded password only', 'https://:secret@example.com/'],
      ['query string', 'https://example.com/?token=secret'],
      ['fragment', 'https://example.com/#section'],
      ['javascript scheme', 'javascript:alert(1)'],
      ['data scheme', 'data:text/html,<h1>hi</h1>'],
      ['file scheme', 'file:///etc/passwd'],
      ['ftp scheme', 'ftp://example.com/'],
      ['ws scheme', 'wss://example.com/'],
      ['malformed URL', 'not a url'],
    ])('rejects %s (%s) and renders actionable local-only guidance', async (_label, url) => {
      const panel = await renderWithStatus({ lan: { url } });
      expect(panel.hidden).toBe(false);
      expect(panel.dataset.clientAccessState).toBe('local-only');
      expect(panel.querySelector('code')).toBeNull();
      expect(panel.querySelector('img')).toBeNull();
      expect(panel.textContent).toContain('settings.clientLocalOnlyHint');
      expect(panel.querySelector('[data-client-open-remote="true"]')).not.toBeNull();
    });

    it('opens Remote Access overlay when clicking the local-only action button', async () => {
      const closeSettings = vi.fn();
      featureRegistry.closeSettings = closeSettings;
      const panel = await renderWithStatus({});
      const btn = panel.querySelector<HTMLButtonElement>('[data-client-open-remote="true"]')!;
      btn.click();
      expect(closeSettings).toHaveBeenCalledOnce();
      expect(location.hash).toBe('#/resources/remote');
    });

    it.each([
      ['public hostname', 'https://example.com', 'https://example.com/'],
      ['hostname containing localhost', 'https://localhost.example.com/', 'https://localhost.example.com/'],
      ['hostname starting with 127.', 'https://127.example.com/', 'https://127.example.com/'],
      ['LAN IPv4', 'http://192.168.1.42:15000', 'http://192.168.1.42:15000/'],
      ['public IPv6', 'https://[2001:4860:4860::8888]', 'https://[2001:4860:4860::8888]/'],
      ['mapped IPv6 public 1.1.1.1', 'https://[::ffff:1.1.1.1]', 'https://[::ffff:101:101]/'],
      ['mapped IPv6 just below 127/8', 'https://[::ffff:7eff:ffff]', 'https://[::ffff:7eff:ffff]/'],
      ['mapped IPv6 just above 127/8', 'https://[::ffff:8000:0]', 'https://[::ffff:8000:0]/'],
      ['mapped IPv6 LAN', 'http://[::ffff:10.0.0.1]:15000', 'http://[::ffff:a00:1]:15000/'],
      ['SIIT prefix (not IPv4-mapped)', 'https://[::ffff:0:0:0]', 'https://[::ffff:0:0:0]/'],
      ['IPv6 ::2', 'https://[::2]', 'https://[::2]/'],
    ])('accepts %s (%s) defaulting to Chat (/) and toggling to Resources', async (_label, url, expected) => {
      const panel = await renderWithStatus({ lan: { url } });
      expect(panel.hidden).toBe(false);
      expect(panel.dataset.clientAccessState).toBe('ready');
      expect(panel.querySelector('code')?.textContent).toBe(expected);
      const resBtn = panel.querySelector<HTMLButtonElement>('[data-client-dest="resources"]')!;
      resBtn.click();
      expect(panel.querySelector('code')?.textContent).toBe(`${expected}#/resources`);
    });

    it('rejects unnormalized, unbracketed, uppercase, and dotted-quad IPv6 hostnames directly', async () => {
      const NativeURL = globalThis.URL;
      const overrides = new Map<string, string>();
      class RawHostnameURL extends NativeURL {
        override get hostname(): string {
          return overrides.get(this.href) ?? super.hostname;
        }
      }
      vi.stubGlobal('URL', RawHostnameURL);

      const probe = 'https://probe.invalid/';
      for (const blocked of [
        '::1',
        '::',
        '0:0:0:0:0:0:0:1',
        '[0:0:0:0:0:0:0:1]',
        '0:0:0:0:0:0:0:0',
        '[0:0:0:0:0:0:0:0]',
        '::ffff:127.0.0.1',
        '[::ffff:127.0.0.1]',
        '::FFFF:127.255.0.1',
        '[0:0:0:0:0:FFFF:127.0.0.1]',
        '::ffff:7f00:1',
        '[::FFFF:7FFF:FFFF]',
        '::ffff:0.0.0.0',
        '[::ffff:0.0.0.0]',
        '::ffff:0:0',
        '[0:0:0:0:0:ffff:0:0]',
        '0.9.8.7',
        'LOCALHOST.',
        'sub.LOCALHOST',
      ]) {
        overrides.set(probe, blocked);
        const panel = await renderWithStatus({ lan: { url: probe } });
        expect(panel.dataset.clientAccessState, `expected hostname ${blocked} to be rejected`).toBe('local-only');
        expect(panel.querySelector('code')).toBeNull();
      }

      for (const allowed of [
        '::ffff:1.1.1.1',
        '[::FFFF:1.1.1.1]',
        '2001:4860:4860::8888',
        '[2001:4860:4860::8888]',
        '::ffff:192.168.0.5',
      ]) {
        overrides.set(probe, allowed);
        const panel = await renderWithStatus({ lan: { url: probe } });
        expect(panel.dataset.clientAccessState, `expected hostname ${allowed} to be accepted`).toBe('ready');
      }
    });
  });

  describe('shortcuts and deferred revokeObjectURL', () => {
    it('escapes .webloc XML, writes CRLF .url without injected lines, reflects selected destination, and defers revokeObjectURL', async () => {
      const panel = await renderWithStatus({
        lan: { url: "https://example.com/a&b'c<d>\"e/\r\nIconFile=evil" },
      });
      const resBtn = panel.querySelector<HTMLButtonElement>('[data-client-dest="resources"]')!;
      resBtn.click();
      const expectedUrl = "https://example.com/a&b'c%3Cd%3E%22e/IconFile=evil#/resources";
      expect(panel.querySelector('code')?.textContent).toBe(expectedUrl);

      const blobs: Blob[] = [];
      const clicks: Array<{ download: string; href: string }> = [];
      const createObjectURL = vi.fn((blob: Blob) => {
        blobs.push(blob);
        return `blob:mock/${blobs.length}`;
      });
      const revokeObjectURL = vi.fn();
      Object.defineProperty(URL, 'createObjectURL', { configurable: true, writable: true, value: createObjectURL });
      Object.defineProperty(URL, 'revokeObjectURL', { configurable: true, writable: true, value: revokeObjectURL });
      vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(function (this: HTMLAnchorElement) {
        clicks.push({ download: this.download, href: this.href });
      });

      const buttons = [...panel.querySelectorAll('button')];
      const macButton = buttons.find(b => b.textContent === 'settings.clientShortcut:macOS')!;
      const winButton = buttons.find(b => b.textContent === 'settings.clientShortcut:Windows')!;

      vi.useFakeTimers();

      macButton.click();
      expect(clicks[0]).toEqual({ download: 'Tofu-Resources.webloc', href: 'blob:mock/1' });
      expect(revokeObjectURL).not.toHaveBeenCalled();

      winButton.click();
      expect(clicks[1]).toEqual({ download: 'Tofu-Resources.url', href: 'blob:mock/2' });
      expect(revokeObjectURL).not.toHaveBeenCalled();

      vi.advanceTimersByTime(0);
      expect(revokeObjectURL).toHaveBeenCalledTimes(2);
      expect(revokeObjectURL).toHaveBeenNthCalledWith(1, 'blob:mock/1');
      expect(revokeObjectURL).toHaveBeenNthCalledWith(2, 'blob:mock/2');

      vi.useRealTimers();

      const webloc = await readBlobText(blobs[0]);
      expect(blobs[0].type).toBe('application/octet-stream');
      expect(webloc).toBe(
        '<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>URL</key><string>' +
        'https://example.com/a&amp;b&#39;c%3Cd%3E%22e/IconFile=evil#/resources' +
        '</string></dict></plist>',
      );
      expect(webloc).not.toMatch(/&(?!amp;|#39;|lt;|gt;|quot;)/);

      const urlFile = await readBlobText(blobs[1]);
      expect(urlFile).toBe(`[InternetShortcut]\r\nURL=${expectedUrl}\r\n`);
      expect(urlFile.split('\r\n')).toHaveLength(3);
    });

    it('revokes immediately when anchor click throws', async () => {
      const panel = await renderWithStatus({ lan: { url: 'https://example.com/' } });
      const revokeObjectURL = vi.fn();
      Object.defineProperty(URL, 'createObjectURL', {
        configurable: true,
        writable: true,
        value: vi.fn(() => 'blob:mock/fail'),
      });
      Object.defineProperty(URL, 'revokeObjectURL', { configurable: true, writable: true, value: revokeObjectURL });
      vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(() => {
        throw new Error('click blocked');
      });

      vi.useFakeTimers();
      const winButton = [...panel.querySelectorAll('button')]
        .find(b => b.textContent === 'settings.clientShortcut:Windows')!;
      const errors: unknown[] = [];
      const onError = (event: ErrorEvent) => {
        event.preventDefault();
        errors.push(event.error);
      };
      window.addEventListener('error', onError);
      try {
        winButton.click();
      } finally {
        window.removeEventListener('error', onError);
      }
      expect(revokeObjectURL).toHaveBeenCalledOnce();
      expect(revokeObjectURL).toHaveBeenCalledWith('blob:mock/fail');
      expect(errors).toHaveLength(1);
    });
  });

  describe('QR host-matching guard', () => {
    const pngA = 'data:image/png;base64,AAAA';
    const pngB = 'data:image/png;base64,BBBB';

    it('omits QR when reverse-proxy origin differs from advertised tunnel and LAN hosts', async () => {
      vi.stubGlobal('apiUrl', () => 'https://proxy.example.com/');
      const panel = await renderWithStatus({
        runtime: { state: 'running' },
        connect: { url: 'https://tunnel.example.com/', web_qr: pngA },
        lan: { url: 'http://192.168.1.5:15000/', web_qr: pngB },
      });
      expect(panel.querySelector('code')?.textContent).toBe('https://proxy.example.com/');
      expect(panel.querySelector('img')).toBeNull();
      expect(panel.querySelector('strong')).toBeNull();
    });

    it('omits QR when same origin differs in reverse-proxy subpath', async () => {
      vi.stubGlobal('apiUrl', () => 'https://proxy.example.com/tofu/');
      const panel = await renderWithStatus({
        runtime: { state: 'running' },
        connect: { url: 'https://proxy.example.com/', web_qr: pngA },
      });
      expect(panel.querySelector('code')?.textContent).toBe('https://proxy.example.com/tofu/');
      expect(panel.querySelector('img')).toBeNull();
    });

    it('attaches LAN QR when opened directly on the matching LAN host even while tunnel is running', async () => {
      vi.stubGlobal('apiUrl', () => 'http://192.168.1.5:15000/');
      const panel = await renderWithStatus({
        runtime: { state: 'running' },
        connect: { url: 'https://tunnel.example.com/', web_qr: pngA },
        lan: { url: 'http://192.168.1.5:15000', web_qr: pngB },
      });
      expect(panel.querySelector('code')?.textContent).toBe('http://192.168.1.5:15000/');
      expect(panel.querySelector('img')?.getAttribute('src')).toBe(pngB);
      expect(panel.querySelector('strong')?.textContent).toBe('settings.clientScanLan');
    });

    it('prefers running public connect link with PNG QR over LAN when opened on loopback', async () => {
      const panel = await renderWithStatus({
        runtime: { state: 'running' },
        connect: { url: 'https://tunnel.example.com/', web_qr: pngA },
        lan: { url: 'http://192.168.1.5:15000', web_qr: pngB },
      });
      expect(panel.querySelector('code')?.textContent).toBe('https://tunnel.example.com/');
      expect(panel.querySelector('img')?.getAttribute('src')).toBe(pngA);
      expect(panel.querySelector('strong')?.textContent).toBe('settings.clientScan');
    });

    it('ignores stopped tunnel and falls back to LAN, and rejects non-PNG QR data URLs', async () => {
      const panel = await renderWithStatus({
        runtime: { state: 'stopped' },
        connect: { url: 'https://tunnel.example.com/', web_qr: pngA },
        lan: { url: 'http://192.168.1.5:15000', web_qr: 'data:image/svg+xml;base64,PHN2Zz4=' },
      });
      expect(panel.querySelector('code')?.textContent).toBe('http://192.168.1.5:15000/');
      expect(panel.querySelector('img')).toBeNull();
    });

    it('falls back to LAN when running tunnel advertises a mapped IPv6 loopback URL', async () => {
      const panel = await renderWithStatus({
        runtime: { state: 'running' },
        connect: { url: 'http://[::ffff:127.0.0.1]:15000', web_qr: pngA },
        lan: { url: 'http://192.168.1.5:15000', web_qr: pngB },
      });
      expect(panel.querySelector('code')?.textContent).toBe('http://192.168.1.5:15000/');
      expect(panel.querySelector('img')?.getAttribute('src')).toBe(pngB);
    });
  });

  describe('session.isCurrent() race and lifecycle', () => {
    it('discards stale responses resolving after a newer session starts', async () => {
      const panel = mountPanel();
      const first = deferred<unknown>();
      const second = deferred<unknown>();
      remoteAccessStatus.mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise);

      renderClientAccess(beginSettingsReadSession());
      await vi.waitFor(() => expect(remoteAccessStatus).toHaveBeenCalledTimes(1));

      renderClientAccess(beginSettingsReadSession());
      await vi.waitFor(() => expect(remoteAccessStatus).toHaveBeenCalledTimes(2));

      second.resolve({ lan: { url: 'https://fresh.example.com/' } });
      await flushMicrotasks();
      expect(panel.querySelector('code')?.textContent).toBe('https://fresh.example.com/');

      first.resolve({
        lan: { url: 'https://stale.example.com/', web_qr: 'data:image/png;base64,STALE' },
      });
      await flushMicrotasks();
      expect(panel.querySelector('code')?.textContent).toBe('https://fresh.example.com/');
      expect(panel.querySelector('img')).toBeNull();
    });

    it('does not clear a newer session when a stale request rejects', async () => {
      const panel = mountPanel();
      const first = deferred<unknown>();
      const second = deferred<unknown>();
      remoteAccessStatus.mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise);

      renderClientAccess(beginSettingsReadSession());
      await vi.waitFor(() => expect(remoteAccessStatus).toHaveBeenCalledTimes(1));
      renderClientAccess(beginSettingsReadSession());
      await vi.waitFor(() => expect(remoteAccessStatus).toHaveBeenCalledTimes(2));

      second.resolve({ lan: { url: 'https://fresh.example.com/' } });
      await flushMicrotasks();

      first.reject(new Error('network abort'));
      await flushMicrotasks();
      expect(panel.hidden).toBe(false);
      expect(panel.querySelector('code')?.textContent).toBe('https://fresh.example.com/');
    });

    it('skips fetching when retired before the devices client module resolves', async () => {
      mountPanel();
      renderClientAccess(beginSettingsReadSession());
      retireSettingsReads();
      await flushMicrotasks();
      expect(remoteAccessStatus).not.toHaveBeenCalled();
    });

    it('does not render into a disconnected panel when a request settles', async () => {
      const panel = mountPanel();
      const req = deferred<unknown>();
      remoteAccessStatus.mockReturnValueOnce(req.promise);

      renderClientAccess(beginSettingsReadSession());
      await vi.waitFor(() => expect(remoteAccessStatus).toHaveBeenCalledTimes(1));

      panel.remove();
      req.resolve({ lan: { url: 'https://example.com/' } });
      await flushMicrotasks();
      expect(panel.childElementCount).toBe(0);
    });
  });
});
