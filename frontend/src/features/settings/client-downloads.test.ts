// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { featureRegistry } from '../../feature-registry';
import { captureWebInstallPrompt } from '../../web-install';
import general from '../../settings-panels/general.html?raw';
import { beginSettingsReadSession, retireSettingsReads } from './panel-read-session';
import {
  DESKTOP_INSTALL_CMD_UNIX,
  DESKTOP_INSTALL_CMD_WIN,
  renderSettingsClientInfo,
  renderSettingsDesktopCard,
  stgDownloadLinks,
  validatedReleaseUrl,
  type DesktopStatus,
} from './client-downloads';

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
const exe = {...zip, format: 'exe', filename: filename.replace('.zip', '.exe'),
  url: zip.url.replace('.zip', '.exe')};
const blocked = {os: 'windows', filename: 'Tofu-Setup-0.19.4-win64.exe', legacy: true};
const quarantined: DesktopStatus = {
  visitor_os: 'windows', server_version: '0.19.4', distribution_status: 'legacy_quarantined',
  rejected_downloads: [blocked], downloads: [], download_url: release,
};
const status = vi.fn();
const info = vi.fn();
const closeSettings = vi.fn();
const switchSettingsTab = vi.fn();
const get = (id: string) => document.getElementById(id)!;
beforeEach(() => {
  document.documentElement.lang = 'zh-CN';
  document.body.innerHTML = general;
  Object.assign(featureRegistry, {
    Api: { desktop: {status}, health: {info} },
    closeSettings,
    switchSettingsTab,
  });
  vi.stubGlobal('apiUrl', (path: string) => '/proxy' + path);
});
afterEach(() => {
  retireSettingsReads();
  vi.unstubAllGlobals();
  vi.resetAllMocks();
  for (const key of ['Api', 'closeSettings', 'switchSettingsTab']) delete featureRegistry[key];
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

  it('prioritizes Windows .exe over .zip for the same arch and hides withheld files and metadata', () => {
    const card = get('settingsDesktopRows');
    card.innerHTML = stgDownloadLinks({...quarantined, distribution_status: 'ready', downloads: [zip, exe]}, 'x86');
    expect([...card.querySelectorAll('a')].map(a => a.getAttribute('href')))
      .toEqual(['/proxy/api/v4/desktop/download/' + exe.filename]);
    expect(card.textContent).toContain('Windows');
    expect(card.textContent).toContain('下载');
    expect(card.textContent).not.toMatch(/Rust|SHA-256|abcdef12|MB|ZIP|0\.19\.4/);
    expect(card.innerHTML).not.toContain(blocked.filename);
    expect(card.querySelector('details, [title]')).toBeNull();
  });

  it('offers Windows portable .zip with a clear label when no .exe exists for that arch', () => {
    const card = get('settingsDesktopRows');
    card.innerHTML = stgDownloadLinks({...quarantined, distribution_status: 'ready', downloads: [zip]}, 'x86');
    const links = [...card.querySelectorAll<HTMLAnchorElement>('a.stg-desktop-row')];
    expect(links.map(a => a.getAttribute('href')))
      .toEqual(['/proxy/api/v4/desktop/download/' + zip.filename]);
    expect(links[0].textContent).toContain('便携版 ZIP');
    expect(card.innerHTML).not.toContain(blocked.filename);
  });

  it('surfaces distribution_status, validated GitHub Releases fallback, and CLI install command when empty', () => {
    const card = get('settingsDesktopRows');
    card.innerHTML = stgDownloadLinks(quarantined, 'x86');
    const fallback = card.querySelector<HTMLElement>('.stg-desktop-fallback');
    expect(fallback?.dataset.distributionStatus).toBe('legacy_quarantined');
    expect(card.textContent).toContain('旧版桌面安装包已隔离');
    const releaseLink = card.querySelector<HTMLAnchorElement>('a.stg-desktop-release-link');
    expect(releaseLink?.getAttribute('href')).toBe(release);
    expect(card.textContent).toContain(DESKTOP_INSTALL_CMD_WIN);
    expect(card.innerHTML).not.toContain(blocked.filename);

    document.documentElement.lang = 'en';
    const macHtml = stgDownloadLinks({
      visitor_os: 'macos',
      distribution_status: 'outdated',
      downloads: [],
      download_url: release,
    }, 'arm');
    expect(macHtml).toContain('Staged installers are older than this server');
    expect(macHtml).toContain(DESKTOP_INSTALL_CMD_UNIX);
  });

  it('recognizes the native Windows ARM filename after the host normalizes the CPU', () => {
    const armFilename = 'Tofu-0.19.4-windows-aarch64.exe';
    const arm = {...exe, arch: 'arm64', filename: armFilename, url: '/api/v4/desktop/download/' + armFilename};
    const card = get('settingsDesktopRows');
    card.innerHTML = stgDownloadLinks({visitor_os: 'windows', downloads: [exe, arm]}, 'arm');
    expect(card.querySelector('a')?.pathname).toBe('/proxy' + arm.url);
    expect(card.querySelector('a')?.textContent).toContain('推荐');
  });

  it('excludes unsafe, rejected, legacy, stale, unverified files and unsafe release URLs', () => {
    expect(validatedReleaseUrl('https://github.com/rangehow/ToFu/releases/latest')).toBe(release);
    expect(validatedReleaseUrl('https://evil.example/rangehow/ToFu/releases/latest')).toBe('');
    expect(validatedReleaseUrl('javascript:alert(1)')).toBe('');
    expect(validatedReleaseUrl('https://user:pass@github.com/rangehow/ToFu/releases/latest')).toBe('');

    const html = stgDownloadLinks({...quarantined, download_url: 'javascript:alert(1)',
      downloads: [{...exe, filename: blocked.filename, url: '/api/v4/desktop/download/' + blocked.filename},
        {...exe, url: 'javascript:alert(2)'}, {...exe, runtime_kind: 'legacy'}, {...exe, sha256: ''},
        {...exe, older_than_server: true}, {...exe, url: release}],
      rejected_downloads: [{filename: '<img src=x>', legacy: false}]}, 'x86');
    expect(html).not.toMatch(/<a |<img|javascript:/);
    expect(stgDownloadLinks({downloads: [exe], rejected_downloads: [{filename: exe.filename}]}, 'x86'))
      .not.toContain('<a ');
  });

  it('lists each available platform and CPU once, prioritizing the visitor and showing fallback when visitor OS is missing', async () => {
    const tar = 'Tofu-0.19.4-linux-x86_64.tar.gz';
    const linux = {...zip, os: 'linux', filename: tar, format: 'tar.gz', url: '/api/v4/desktop/download/' + tar};
    const mac = (arch: string) => {
      const macFilename = 'Tofu-0.19.4-macos-' + arch + '.dmg';
      return {...zip, os: 'macos', arch, format: 'dmg', filename: macFilename, url: '/api/v4/desktop/download/' + macFilename};
    };
    status.mockResolvedValueOnce({...quarantined, distribution_status: 'ready', downloads: [linux, mac('arm64'), mac('x86_64'), exe, zip]})
      .mockResolvedValueOnce({...quarantined, distribution_status: 'unavailable', downloads: [linux]});
    renderSettingsDesktopCard(beginSettingsReadSession());
    const rows = () => [...document.querySelectorAll<HTMLAnchorElement>('.stg-desktop-row[href]')];
    await vi.waitFor(() => expect(rows()).toHaveLength(4));
    expect(status.mock.calls[0][1].os).toBe('all');
    expect(rows()[0].textContent).toContain('Windows');
    expect(rows()[0].href).toContain(exe.filename);
    expect(rows().filter(row => row.textContent?.includes('macOS')).map(row => row.textContent))
      .toEqual(expect.arrayContaining([expect.stringContaining('Apple Silicon'), expect.stringContaining('Intel')]));

    get('settingsDesktopRefresh').click();
    await vi.waitFor(() => expect(rows()).toHaveLength(1));
    expect(rows()[0].textContent).toContain('Linux');
    expect(rows()[0].textContent).not.toContain('推荐');
    expect(document.querySelector('.stg-desktop-release-link')?.getAttribute('href')).toBe(release);
    expect(get('settingsDesktopRows').textContent!.indexOf('Windows'))
      .toBeLessThan(get('settingsDesktopRows').textContent!.indexOf('Linux'));
  });

  it('chooses the newest Linux download across formats and preserves both CPUs', () => {
    const linux = (version: string, arch: string, format: string) => {
      const linuxFilename = 'Tofu-' + version + '-linux-' + arch + '.' + format;
      return {...zip, os: 'linux', arch, version, format, filename: linuxFilename, url: '/api/v4/desktop/download/' + linuxFilename};
    };
    const latest = linux('0.19.10', 'x86_64', 'tar.gz');
    const arm = linux('0.19.10', 'arm64', 'deb');
    const card = get('settingsDesktopRows');
    card.innerHTML = stgDownloadLinks({visitor_os: 'linux', downloads: [
      linux('0.19.9', 'x86_64', 'tar.gz'), latest, linux('0.19.10', 'x86_64', 'deb'), arm,
    ]}, 'arm');
    expect([...card.querySelectorAll<HTMLAnchorElement>('a.stg-desktop-row')].map(a => a.pathname)).toEqual(['/proxy' + arm.url, '/proxy' + latest.url]);
  });

  it('keeps pairing and Multi-Client Center navigation available on error and discards late replies', async () => {
    let finish!: (value: DesktopStatus) => void;
    status.mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }))
      .mockResolvedValueOnce(null);
    renderSettingsDesktopCard(beginSettingsReadSession());
    renderSettingsDesktopCard(beginSettingsReadSession());
    await vi.waitFor(() => expect(get('settingsDesktopRows').textContent).toContain('读取失败'));
    finish({...quarantined, downloads: [exe]});
    await Promise.resolve();
    expect(get('settingsDesktopRows').textContent).toContain('读取失败');
    get('settingsDesktopClientsCenter').click();
    expect(switchSettingsTab).toHaveBeenCalledWith('clients');
    get('settingsDesktopPair').click();
    expect(closeSettings).toHaveBeenCalledOnce();
    expect(location.hash).toBe('#/resources/add');
  });

  it('provides a credential-free web QR with destination toggle between Chat and Resources without an APK', async () => {
    info.mockResolvedValue({});
    remoteAccessStatus.mockResolvedValue({lan: {url: 'http://192.168.2.11:15000',
      web_qr: 'data:image/png;base64,AAAA', app_qr: 'data:image/png;base64,BBBB'}});
    history.replaceState(null, '', '/?token=secret#private');
    renderSettingsClientInfo(beginSettingsReadSession());
    await vi.waitFor(() => expect(document.querySelector('#settingsClientAccess img')?.getAttribute('src'))
      .toBe('data:image/png;base64,AAAA'));
    expect(get('settingsClientAccess').textContent).toContain('http://192.168.2.11:15000/');
    expect(get('settingsClientAccess').textContent).not.toContain('secret');
    expect(get('settingsMobileRows').hidden).toBe(true);
    // Switch destination to Resource Center
    const resBtn = document.querySelector<HTMLButtonElement>('#settingsClientAccess [data-client-dest="resources"]')!;
    resBtn.click();
    expect(document.querySelector('#settingsClientAccess code')?.textContent).toBe('http://192.168.2.11:15000/#/resources');
    expect(remoteAccessStatus).toHaveBeenCalledOnce();
  });

  it('never exports a loopback address or embedded credentials and shows actionable local-only guidance', async () => {
    info.mockResolvedValue({});
    remoteAccessStatus.mockResolvedValue({lan: {url: 'http://alice:secret@host/', app_qr: 'data:image/png;base64,BBBB'}});
    renderSettingsClientInfo(beginSettingsReadSession());
    await vi.waitFor(() => expect(get('settingsClientAccess').dataset.clientAccessState).toBe('local-only'));
    expect(get('settingsClientAccess').textContent).not.toMatch(/secret|alice/);
    expect(get('settingsClientAccess').querySelector('img')).toBeNull();
    expect(get('settingsClientAccess').querySelector('code')).toBeNull();
    expect(get('settingsClientAccess').querySelector('[data-client-open-remote="true"]')).toBeTruthy();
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
