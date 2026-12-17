// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { featureRegistry } from '../../feature-registry';
import { captureWebInstallPrompt } from '../../web-install';
import general from '../../settings-panels/general.html?raw';
import { beginSettingsReadSession, retireSettingsReads } from './panel-read-session';
import { renderSettingsClientInfo, renderSettingsDesktopCard, stgDownloadLinks, type DesktopStatus } from './client-downloads';

vi.mock('../../i18n', async () => {
  const zh = (await import('../../i18n/locales/zh.json')).default as Record<string, string>;
  const en = (await import('../../i18n/locales/en.json')).default as Record<string, string>;
  return { t: (key: string, args: Record<string, string> = {}) =>
    (document.documentElement.lang === 'en' ? en : zh)[key].replace(/\{(\w+)\}/g, (_, k) => args[k]) };
});

const remoteAccessStatus = vi.fn();
vi.mock('../devices/client', () => ({createDevicesClient: () => ({remoteAccessStatus})}));

const filename = 'Tofu-0.19.4-windows-x86_64.zip';
const release = 'https://github.com/rangehow/ToFu/releases/latest';
const zip = {
  os: 'windows', arch: 'x86_64', label: 'Windows (x64)', filename,
  url: 'http://internal/api/v4/desktop/download/' + filename,
  version: '0.19.4', size: 89_128_960, runtime_kind: 'rust-native', format: 'zip', sha256: 'abcdef12'.repeat(8),
};
const blocked = {os: 'windows', filename: 'Tofu-Setup-0.19.4-win64.exe', legacy: true};
const quarantined: DesktopStatus = {
  visitor_os: 'windows', server_version: '0.19.4', distribution_status: 'legacy_quarantined',
  rejected_downloads: [blocked], downloads: [], download_url: release,
};
const status = vi.fn();
const info = vi.fn();
const closeSettings = vi.fn();
const get = (id: string) => document.getElementById(id)!;
beforeEach(() => {
  document.documentElement.lang = 'zh-CN';
  document.body.innerHTML = general;
  Object.assign(featureRegistry, { Api: { desktop: {status}, health: {info} }, closeSettings });
  vi.stubGlobal('apiUrl', (path: string) => '/proxy' + path);
});
afterEach(() => {
  retireSettingsReads();
  vi.unstubAllGlobals();
  vi.resetAllMocks();
  for (const key of ['Api', 'closeSettings']) delete featureRegistry[key];
  document.body.innerHTML = '';
  document.documentElement.lang = '';
  history.replaceState(null, '', '/');
});

describe('Settings client downloads', () => {
  it('uses the browser installation prompt only after an explicit click and only once', () => {
    const prompt = vi.fn().mockResolvedValue(undefined);
    const event = Object.assign(new Event('beforeinstallprompt'), {prompt});
    captureWebInstallPrompt(event);
    info.mockResolvedValue({});
    renderSettingsClientInfo(beginSettingsReadSession());
    expect(prompt).not.toHaveBeenCalled();
    const install = get('settingsWebInstall');
    install.click();
    install.click();
    expect(prompt).toHaveBeenCalledOnce();
    expect(get('settingsWebInstall')).toBeNull();
  });

  it('shows a real ZIP, hash and instructions, with a separate collapsed list of withheld files', () => {
    const html = stgDownloadLinks({...quarantined, distribution_status: 'ready', downloads: [zip]}, 'x86');
    expect(html).toContain('/proxy/api/v4/desktop/download/' + filename);
    expect(html).toContain('SHA-256 abcdef12…');
    expect(html).toContain('v0.19.4');
    expect(html).toContain('双击 Tofu.exe');
    expect(html).toContain(blocked.filename);
  });

  it('never infers a ZIP from the server version or describes the releases index as verified', () => {
    const card = get('settingsDesktopRows');
    card.innerHTML = stgDownloadLinks(quarantined, 'x86');
    expect(card.textContent).not.toMatch(/暂无|不可用/);
    expect(card.textContent).not.toContain(filename);
    expect(card.textContent).not.toContain('已校验');
    expect(card.querySelector('details')?.open).toBe(false);
    expect(card.querySelector('details code')?.textContent).toBe(blocked.filename);
    expect([...card.querySelectorAll('a')].map(a => a.href)).toEqual([release]);
    document.documentElement.lang = 'en';
    expect(stgDownloadLinks(quarantined, 'x86')).not.toContain('No Windows ZIP');
  });

  it('does not render unsafe links, unverified EXEs or unescaped rejected names', () => {
    const html = stgDownloadLinks({...quarantined, download_url: 'javascript:alert(1)',
      downloads: [{...zip, filename: blocked.filename, url: '/api/v4/desktop/download/' + blocked.filename},
        {...zip, url: 'javascript:alert(2)'}, {...zip, runtime_kind: 'legacy'}],
      rejected_downloads: [{filename: '<img src=x>', legacy: false}], distribution_status: 'invalid_artifacts'}, 'x86');
    expect(html).not.toMatch(/<a |<img/);
    expect(html).toContain('未通过校验');
  });

  it('warns about older bundles and does not recommend them', () => {
    document.documentElement.lang = 'en';
    const html = stgDownloadLinks({visitor_os: 'windows', server_version: '0.20.0',
      downloads: [{...zip, older_than_server: true}], distribution_status: 'outdated'}, 'x86');
    expect(html).toContain('0.20.0');
    expect(html).toContain('stg-desktop-older');
    expect(html).not.toContain('stg-desktop-rec');
  });

  it('shows only real packages across operating systems and prefers this browser', async () => {
    const tar = 'Tofu-0.19.4-linux-x86_64.tar.gz';
    const linux = {...zip, os: 'linux', label: 'Linux x64', filename: tar, format: 'tar.gz',
      url: '/api/v4/desktop/download/' + tar};
    status.mockResolvedValueOnce({...quarantined, downloads: [linux, zip]})
      .mockResolvedValueOnce({...quarantined, downloads: [linux]});
    renderSettingsDesktopCard(beginSettingsReadSession());
    await vi.waitFor(() => expect(document.querySelectorAll('.stg-desktop-row')).toHaveLength(2));
    expect(status.mock.calls[0][1].os).toBe('all');
    expect(document.querySelector('.stg-desktop-row')?.textContent).toContain('Windows');
    get('settingsDesktopRefresh').click();
    await vi.waitFor(() => expect(document.querySelectorAll('.stg-desktop-row')).toHaveLength(1));
    expect(document.querySelector('.stg-desktop-row')?.textContent).toContain('Linux');
    expect(document.querySelector('.stg-desktop-rec')).toBeNull();
    expect(get('settingsDesktopCard').textContent).not.toMatch(/暂无|不可用/);
  });

  it('keeps pairing available on error and discards late replies after reopening', async () => {
    let finish!: (value: DesktopStatus) => void;
    status.mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }))
      .mockResolvedValueOnce(null);
    renderSettingsDesktopCard(beginSettingsReadSession());
    renderSettingsDesktopCard(beginSettingsReadSession());
    await vi.waitFor(() => expect(get('settingsDesktopRows').textContent).toContain('读取失败'));
    finish(quarantined);
    await Promise.resolve();
    expect(get('settingsDesktopRows').textContent).not.toContain(blocked.filename);
    get('settingsDesktopPair').click();
    expect(closeSettings).toHaveBeenCalledOnce();
    expect(location.hash).toBe('#/resources/add');
  });

  it('provides a credential-free web QR and copyable resource address without an APK', async () => {
    info.mockResolvedValue({});
    remoteAccessStatus.mockResolvedValue({lan: {url: 'http://192.168.2.11:15000',
      web_qr: 'data:image/png;base64,AAAA', app_qr: 'data:image/png;base64,BBBB'}});
    history.replaceState(null, '', '/?token=secret#private');
    renderSettingsClientInfo(beginSettingsReadSession());
    await vi.waitFor(() => expect(document.querySelector('#settingsClientAccess img')?.getAttribute('src'))
      .toBe('data:image/png;base64,AAAA'));
    expect(get('settingsClientAccess').textContent).toContain('http://192.168.2.11:15000/#/resources');
    expect(get('settingsClientAccess').textContent).not.toContain('secret');
    expect(get('settingsMobileRows').hidden).toBe(true);
    expect(get('settingsClientAccess').querySelectorAll('button')).toHaveLength(3);
    expect(remoteAccessStatus).toHaveBeenCalledOnce();
  });

  it('never exports a loopback address, an app login QR or embedded credentials', async () => {
    info.mockResolvedValue({});
    remoteAccessStatus.mockResolvedValue({lan: {url: 'http://alice:secret@host/', app_qr: 'data:image/png;base64,BBBB'}});
    renderSettingsClientInfo(beginSettingsReadSession());
    await vi.waitFor(() => expect(remoteAccessStatus).toHaveBeenCalled());
    expect(get('settingsClientAccess').textContent).not.toMatch(/secret|localhost/);
    expect(get('settingsClientAccess').querySelector('img')).toBeNull();
    expect(get('settingsMobileConnect')).toBeTruthy();
  });

  it('resolves local APK links through the proxy, removes stale links and keeps iOS and QR independent', async () => {
    info.mockResolvedValueOnce({mobile_client_url: '/api/v4/mobile/android', mobile_client_version: '0.1.18'})
      .mockResolvedValueOnce({ios_client_url: 'https://example.test/ios'})
      .mockResolvedValueOnce(null);
    renderSettingsClientInfo(beginSettingsReadSession());
    await vi.waitFor(() => expect(get('settingsMobileAndroid').getAttribute('href')).toBe('/proxy/api/v4/mobile/android'));
    expect(get('settingsMobileAndroidVersion').textContent).toBe('v0.1.18');
    renderSettingsClientInfo(beginSettingsReadSession());
    await vi.waitFor(() => expect(get('settingsMobileIos').getAttribute('href')).toBe('https://example.test/ios'));
    expect(get('settingsMobileAndroid').hasAttribute('href')).toBe(false);
    expect(get('settingsMobileAndroid').hidden).toBe(true);
    expect(get('settingsMobileIos').hidden).toBe(false);
    expect(get('settingsMobileAndroid').textContent).not.toContain('0.1.18');
    renderSettingsClientInfo(beginSettingsReadSession());
    await vi.waitFor(() => expect(get('settingsMobileCard').textContent).toContain('读取失败'));
    expect(get('settingsMobileIos').hasAttribute('href')).toBe(false);
    expect(get('settingsMobileCard').style.display).not.toBe('none');
    get('settingsMobileConnect').click();
    expect(location.hash).toBe('#/resources/remote');
  });
});
