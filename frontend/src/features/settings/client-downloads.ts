/** Settings desktop/mobile client presentation and browser platform projection.
 * Entry points: renderSettingsDesktopCard, renderSettingsClientInfo. Read-only
 * API completions use the common Settings session; markup policy stays here.
 */
import {featureRegistry} from '../../feature-registry';
import {escapeHtml} from '../../html-safety';
import {t} from '../../i18n';
import {currentSettingsReadSession, type SettingsReadSession} from './panel-read-session';

export interface DesktopDownloadPick {
  url?: string;
  arch?: string;
  os?: string;
  label?: string;
  filename?: string;
  size?: number;
  version?: string;
  older_than_server?: boolean;
  format?: string;
  runtime_kind?: string;
  sha256?: string;
  server_commit?: string;
  build_fingerprint?: string;
  source?: string;
}

export interface RejectedDesktopDownload {
  os?: string;
  filename?: string;
  version?: string;
  source?: string;
  reason?: string;
  legacy?: boolean;
}

export interface DesktopStatus {
  download_url?: string;
  downloads?: DesktopDownloadPick[];
  rejected_downloads?: RejectedDesktopDownload[];
  distribution_status?:
    | 'ready'
    | 'outdated'
    | 'legacy_quarantined'
    | 'invalid_artifacts'
    | 'unavailable';
  visitor_os?: string;
  server_version?: string;
  installers_refreshing?: boolean;
}

interface ClientHealth {
  version?: string;
  mobile_client_url?: string;
  mobile_client_version?: string;
  ios_client_url?: string;
}
interface ClientRuntime {
  Api?: {
    desktop?: {status(arch?: string, options?: {signal?: AbortSignal}): Promise<DesktopStatus | null>};
    health?: {info(options?: {signal?: AbortSignal}): Promise<ClientHealth | null>};
  };
  apiUrl?: (path: string) => string;
  t?: (key: string) => string;
  _renderSettingsUpdatePill?: () => void;
}
const globals = () => featureRegistry as unknown as ClientRuntime;

/* Generic download-link rows for an installer card (desktop full / agent
 * Rows mirror the mobile client card's `.stg-mobile-*` chrome so both cards
 * read as ONE download component. Payload contract:
 * `{download_url, downloads}` from /api/v4/desktop/status. The
 * releases page stays as the escape hatch for an unrecognised platform, a
 * release missing an asset, or an unreachable GitHub API. */
function stgFmtDlSize(bytes: unknown): string {
  const n = Number(bytes);
  if (!isFinite(n) || n <= 0) return '';
  const mb = n / 1048576;
  return (mb >= 100 ? Math.round(mb) : Math.round(mb * 10) / 10) + ' MB';
}

/* Re-base a server-built same-origin URL onto the CURRENT proxy base path:
 * `downloads[].url` is built from request.host_url, which a path-prefixed
 * cloud-IDE proxy strips before forwarding. Strip back to the /api/ tail
 * and re-apply the live base via apiUrl(). */
function stgResolveDlUrl(url: string): string {
  const apiUrl = globals().apiUrl;
  if (!url || typeof apiUrl !== 'function') return url;
  const i = url.indexOf('/api/');
  if (i < 0) return url;
  return apiUrl(url.slice(i));
}

/* t() with a readable fallback — the download copy must never surface a
 * raw i18n key when the locale chunk is absent (jsdom harness, stale
 * bundle). */
function stgDlT(key: 'settings.desktopRecommend' | 'settings.mobileDownload' | 'settings.desktopDownloadAll' |
  'settings.desktopOlder' | 'settings.desktopOlderRefreshing', fallback: string): string {
  // Resolve through the registry (window.t in product, the harness's locale
  // translator in jsdom) so the download card honours the ACTIVE language;
  // the bundled i18n t is keyed to its own initialised locale only.
  const registryT = globals().t;
  const translate = typeof registryT === 'function' ? registryT : t;
  const v = translate(key);
  if (v && v !== key) return v;
  return fallback;
}

/* Browser architecture informs only installer presentation. macOS UA strings
 * can report Intel on Apple Silicon, so unknown stays unknown (no guessed
 * recommendation). One page-lifetime promise also coalesces pending probes. */
let stgArch: Promise<string> | null = null;

function stgResolveArch(): Promise<string> {
  if (stgArch) return stgArch;
  const browser = (typeof navigator !== 'undefined' ? navigator : null) as
    (Navigator & {userAgentData?: {getHighEntropyValues?(hints: string[]): Promise<{architecture?: string}>}}) | null;
  stgArch = Promise.resolve().then(() => browser?.userAgentData?.getHighEntropyValues?.(['architecture']))
    .then(value => value?.architecture ? String(value.architecture) : '').catch(() => '');
  return stgArch;
}

/* getHighEntropyValues answers 'arm'/'x86'; the backend's picks say
 * 'arm64'/'x86_64'. Translate between the two vocabularies. */
function stgArchMatch(arch: string): string {
  const a = (arch || '').toLowerCase();
  if (a.indexOf('arm') === 0 || a === 'aarch64') return 'arm64';
  if (a === 'x86' || a === 'ia32' || a === 'x86_64' || a === 'amd64') return 'x86_64';
  return '';
}

/* OS glyph for the platform slot — the SAME slot the mobile card gives
 * Android/iOS, so both cards read as one component. */
function stgDesktopOsIcon(osKey: string | undefined): string {
  if (osKey === 'macos') {
    return '<svg width="16" height="16" viewBox="0 0 24 24" fill="currentColor">' +
      '<path d="M16.365 1.43c0 1.14-.46 2.2-1.21 3.02-.78.86-2.05 1.52-3.13 1.44-.14-1.1.42-2.26 1.13-3.02.79-.85 2.14-1.46 3.21-1.44zM20.94 17.1c-.57 1.3-.84 1.88-1.57 3.03-1.02 1.6-2.46 3.6-4.25 3.6-1.59.02-2-.99-4.16-.98-2.16.01-2.61 1-4.2.98-1.79-.02-3.16-1.82-4.18-3.42C.71 17.26.36 13.07 1.75 10.8c1.03-1.68 2.66-2.66 4.19-2.66 1.56 0 2.54.99 3.83.99 1.25 0 2.01-.99 3.82-.99 1.36 0 2.8.74 3.83 2.02-3.37 1.85-2.82 6.65.52 7.94z"/></svg>';
  }
  if (osKey === 'windows') {
    return '<svg width="16" height="16" viewBox="0 0 24 24" fill="currentColor">' +
      '<path d="M3 5.7l7.2-1v6.8H3zM11.3 4.6L21 3.2v8.3h-9.7zM3 12.5h7.2v6.8l-7.2-1zM11.3 12.5H21v8.3l-9.7-1.4z"/></svg>';
  }
  if (osKey === 'linux') {
    return '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">' +
      '<rect x="3" y="4" width="18" height="16" rx="2"/><path d="M7 9l3 3-3 3"/><path d="M12.5 15H17"/></svg>';
  }
  return '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">' +
    '<rect x="3" y="4" width="18" height="13" rx="2"/><path d="M9 21h6"/><path d="M12 17v4"/></svg>';
}

function isZhUi(): boolean {
  const docLang = typeof document !== 'undefined' ? (document.documentElement?.lang || '') : '';
  const navLang = typeof navigator !== 'undefined' ? (navigator.language || '') : '';
  const lang = (docLang || navLang || 'zh').toLowerCase();
  return lang.startsWith('zh');
}

function formatDownloadBadge(pick: DesktopDownloadPick, zh: boolean): string {
  const fmt = (pick.format || '').toLowerCase();
  const isNative = pick.runtime_kind === 'rust-native';
  if (fmt === 'zip') {
    return isNative
      ? (zh ? '原生 Rust · 绿色便携 ZIP' : 'Native Rust · Portable ZIP')
      : 'Portable ZIP';
  }
  if (fmt === 'dmg') return isNative ? (zh ? '原生 Rust · DMG' : 'Native Rust · DMG') : 'DMG';
  if (fmt === 'tar.gz') return isNative ? (zh ? '原生 Rust · TAR.GZ' : 'Native Rust · TAR.GZ') : 'TAR.GZ';
  if (fmt === 'deb') return isNative ? (zh ? '原生 Rust · DEB' : 'Native Rust · DEB') : 'DEB';
  return isNative ? (zh ? '原生 Rust' : 'Native Rust') : '';
}

const SHIELD_ALERT_ICON =
  '<svg aria-hidden="true" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">' +
  '<path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/>' +
  '<path d="M12 8v4"/><path d="M12 16h.01"/></svg>';

const EXTERNAL_LINK_ICON =
  '<svg aria-hidden="true" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">' +
  '<path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/>' +
  '<polyline points="15 3 21 3 21 9"/><line x1="10" y1="14" x2="21" y2="3"/></svg>';

const INFO_ICON =
  '<svg aria-hidden="true" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">' +
  '<circle cx="12" cy="12" r="10"/><path d="M12 16v-4"/><path d="M12 8h.01"/></svg>';

function renderDesktopStatusCard(opts: {
  variant: 'quarantined' | 'warning' | 'info';
  statusCode: string;
  title: string;
  badge: string;
  body: string;
  blockedFiles?: string[];
  blockedLabel?: string;
  pageUrl?: string;
  ctaLabel?: string;
  companionNote?: string;
}): string {
  const icon = opts.variant === 'info' ? INFO_ICON : SHIELD_ALERT_ICON;
  let card = '<section class="stg-desktop-status-card stg-desktop-status-card--' + opts.variant +
    '" data-distribution-status="' + escapeHtml(opts.statusCode) + '" role="status">' +
    '<div class="stg-desktop-status-head">' +
      '<span class="stg-desktop-status-icon">' + icon + '</span>' +
      '<strong class="stg-desktop-status-title">' + escapeHtml(opts.title) + '</strong>' +
      '<span class="stg-desktop-status-badge">' + escapeHtml(opts.badge) + '</span>' +
    '</div>' +
    '<p class="stg-desktop-status-body">' + escapeHtml(opts.body) + '</p>';
  if (opts.blockedFiles && opts.blockedFiles.length > 0) {
    card += '<div class="stg-desktop-quarantined-list">' +
      (opts.blockedLabel
        ? '<span class="stg-desktop-quarantined-label">' + escapeHtml(opts.blockedLabel) + '</span>'
        : '') +
      opts.blockedFiles.map((name) =>
        '<code class="stg-desktop-quarantined-file">' + escapeHtml(name) + '</code>',
      ).join('') +
    '</div>';
  }
  if (opts.pageUrl || opts.companionNote) {
    card += '<div class="stg-desktop-status-footer">';
    if (opts.pageUrl && opts.ctaLabel) {
      card += '<a class="stg-desktop-cta" href="' + escapeHtml(opts.pageUrl) +
        '" target="_blank" rel="noopener noreferrer">' +
        '<span>' + escapeHtml(opts.ctaLabel) + '</span>' +
        EXTERNAL_LINK_ICON + '</a>';
    }
    if (opts.companionNote) {
      card += '<p class="stg-desktop-companion-note">' + escapeHtml(opts.companionNote) + '</p>';
    }
    card += '</div>';
  }
  card += '</section>';
  return card;
}

export function stgDownloadLinks(d: DesktopStatus | null, arch: string): string {
  const page = ((d && d.download_url) || '').trim();
  const picks = (d && Array.isArray(d.downloads)) ? d.downloads : [];
  const rejected = (d && Array.isArray(d.rejected_downloads)) ? d.rejected_downloads : [];
  const want = stgArchMatch(arch);
  const zh = isZhUi();
  let html = '';
  let older: DesktopDownloadPick | null = null;
  let hasWindowsZip = false;
  let renderedPrimaryPageCta = false;
  if (picks.length) {
    html += '<div class="stg-mobile-rows stg-desktop-downloads">';
    for (const rawPick of picks) {
      const p = rawPick || {};
      if (!p.url) continue;
      if (p.older_than_server && !older) older = p;
      if (p.os === 'windows' && (p.format === 'zip' || (p.filename || '').toLowerCase().endsWith('.zip'))) {
        hasWindowsZip = true;
      }
      const badge = formatDownloadBadge(p, zh);
      const shortSha = typeof p.sha256 === 'string' && p.sha256.length >= 12
        ? 'SHA-256 ' + p.sha256.slice(0, 8) + '…'
        : '';
      const facts = [
        p.version ? 'v' + p.version : '',
        badge,
        stgFmtDlSize(p.size),
        shortSha,
      ].filter(Boolean).join(' · ');
      const titleParts = [p.filename || ''];
      if (p.sha256) titleParts.push('SHA-256: ' + p.sha256);
      if (p.server_commit) titleParts.push('commit: ' + p.server_commit.slice(0, 12));
      // The recommendation matters only when there IS a choice, and is
      // shown only when the browser itself said which chip this is — the
      // label already names the arch, so a quiet badge replaces the old
      // explanatory paragraph entirely.
      const rec = picks.length > 1 && want && p.arch === want;
      html += '<a class="stg-mobile-row stg-desktop-row" href="' +
        escapeHtml(stgResolveDlUrl(p.url)) +
        '" target="_blank" rel="noopener noreferrer" title="' +
        escapeHtml(titleParts.filter(Boolean).join(' · ')) + '">' +
        '<span class="stg-mobile-platform" aria-hidden="true">' +
          stgDesktopOsIcon(p.os) + '</span>' +
        '<span class="stg-desktop-details">' +
          '<span class="stg-mobile-name">' + escapeHtml(p.label || p.arch || '') + '</span>' +
          (facts || rec || p.older_than_server
            ? '<span class="stg-desktop-meta">' +
              (facts ? '<span class="stg-mobile-version">' + escapeHtml(facts) + '</span>' : '') +
              (rec ? '<span class="stg-desktop-rec">' +
                escapeHtml(stgDlT('settings.desktopRecommend', '推荐')) + '</span>' : '') +
              (p.older_than_server
                ? '<span class="stg-desktop-rec">' +
                  escapeHtml(zh ? '旧于服务器' : 'Older than server') + '</span>'
                : '') +
              '</span>'
            : '') +
        '</span><span class="stg-mobile-get">' +
          '<svg aria-hidden="true" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3v12"/><path d="M6 11l6 6 6-6"/><path d="M5 21h14"/></svg>' +
          '<span>' + escapeHtml(stgDlT('settings.mobileDownload', '下载')) +
          '</span></span></a>';
    }
    html += '</div>';
    if (hasWindowsZip) {
      const tip = zh
        ? '提示：Windows 已升级为原生 Rust 绿色便携 ZIP（无 Python/NSIS 安装向导），请解压全部文件后直接双击 Tofu.exe 启动。'
        : 'Tip: Windows ships as a native Rust portable ZIP (no legacy NSIS/Python wizard). Extract the full archive and double-click Tofu.exe.';
      html += '<p class="stg-desktop-tip">' + escapeHtml(tip) + '</p>';
    }
  } else {
    const serverVer = d?.server_version || '?';
    const legacyRejected = rejected.filter((r) => r && r.legacy);
    if (d?.distribution_status === 'legacy_quarantined' || legacyRejected.length > 0) {
      const blockedFiles = legacyRejected.map((r) => r.filename || '').filter(Boolean);
      const expectedZip = `Tofu-${serverVer}-windows-x86_64.zip`;
      renderedPrimaryPageCta = Boolean(page);
      html += renderDesktopStatusCard({
        variant: 'quarantined',
        statusCode: 'legacy_quarantined',
        title: zh ? '已自动拦截旧版安装包' : 'Legacy pre-Rust installer quarantined',
        badge: zh ? '仅分发原生 Rust' : 'Native Rust Only',
        body: zh
          ? `旧架构 Python/NSIS 安装器（Tofu-Setup-*.exe）存在 BMP 向导资源损坏与运行时不兼容问题，已被服务器自动隔离。当前服务器（v${serverVer}）仅分发通过校验的原生 Rust 绿色便携包（Windows 请下载 ${expectedZip}）。`
          : `Legacy Python/NSIS installers (Tofu-Setup-*.exe) have broken BMP wizard resources and an incompatible runtime, so this server quarantined them automatically. Server v${serverVer} only distributes verified native Rust bundles (on Windows, download ${expectedZip}).`,
        blockedFiles,
        blockedLabel: zh ? '已隔离文件：' : 'Quarantined:',
        pageUrl: page || undefined,
        ctaLabel: zh ? '前往 Releases 获取已校验原生 Rust 包' : 'Get verified Rust release',
        companionNote: zh
          ? '获取后解压全部文件并双击 Tofu.exe 启动；也可在「设置 → 设备与算力」中完成桌面端伴侣配对。'
          : 'Extract the full ZIP and double-click Tofu.exe to launch, or pair the desktop companion under Settings → Devices.',
      });
    } else if (rejected.length > 0) {
      const blockedFiles = rejected.map((r) => r.filename || '').filter(Boolean);
      renderedPrimaryPageCta = Boolean(page);
      html += renderDesktopStatusCard({
        variant: 'warning',
        statusCode: d?.distribution_status || 'invalid_artifacts',
        title: zh ? '本地桌面包完整性校验未通过' : 'Local desktop bundle failed integrity check',
        badge: zh ? '已暂停分发' : 'Withheld',
        body: zh
          ? `检测到本地暂存桌面包未通过 SHA-256 或归档头校验，已停止提供下载。请前往 Releases 获取 v${serverVer} 已校验原生 Rust 发布包。`
          : `A staged local desktop bundle failed SHA-256 or archive-header attestation and was withheld. Download a verified v${serverVer} native Rust release below.`,
        blockedFiles,
        blockedLabel: zh ? '未通过校验：' : 'Withheld:',
        pageUrl: page || undefined,
        ctaLabel: zh ? '前往 Releases 查看已校验版本' : 'View verified releases',
      });
    } else if (d?.visitor_os === 'windows') {
      const expectedZip = `Tofu-${serverVer}-windows-x86_64.zip`;
      renderedPrimaryPageCta = Boolean(page);
      html += renderDesktopStatusCard({
        variant: 'info',
        statusCode: d?.distribution_status || 'unavailable',
        title: zh ? '请从 Releases 获取 Windows 原生 Rust 便携包' : 'Download Windows Native Rust ZIP from Releases',
        badge: `v${serverVer}`,
        body: zh
          ? `当前服务器尚未本地暂存 v${serverVer} 的原生 Rust Windows 绿色便携包（${expectedZip}）。请前往 Releases 选择原生 Rust ZIP 便携包，避免下载旧版 Tofu-Setup-*.exe。`
          : `No local native Rust Windows portable ZIP (${expectedZip}) is staged on this server yet. Choose the native Rust ZIP bundle on Releases and avoid legacy Tofu-Setup-*.exe installers.`,
        pageUrl: page || undefined,
        ctaLabel: zh ? '前往 Releases 获取便携包' : 'Open verified releases',
        companionNote: zh
          ? '下载解压后直接运行 Tofu.exe 即可连接本服务器。'
          : 'Extract the archive and run Tofu.exe directly to connect to this server.',
      });
    }
  }
  if (older) {
    const note = d?.installers_refreshing
      ? stgDlT('settings.desktopOlderRefreshing',
        '这个安装包是 v{version}，比服务器（v{server}）旧，可能无法启动或连接。服务器正在获取新版，完成后这里会自动换成新链接。')
      : stgDlT('settings.desktopOlder',
        '这个安装包是 v{version}，比服务器（v{server}）旧，可能无法启动或连接。服务器暂时没取到新版，请稍后再打开这里，或从「查看全部下载」获取。');
    const cleaned = note
      .replace(/^⚠️\s*/, '')
      .replace('{version}', older.version || '?')
      .replace('{server}', d?.server_version || '?');
    html += '<p class="stg-desktop-older">' + SHIELD_ALERT_ICON + '<span>' + escapeHtml(cleaned) + '</span></p>';
  }
  if (page && !renderedPrimaryPageCta) {
    html += '<a class="stg-desktop-all" href="' +
      escapeHtml(page) + '" target="_blank" rel="noopener noreferrer">' +
      escapeHtml(stgDlT('settings.desktopDownloadAll', '查看全部下载 ↗')) + '</a>';
  }
  return html;
}

/* The full Windows/macOS desktop clients are a download, not a control —
 * they live in Settings → 关于与更新, next to the mobile client card.
 * Config-gated like the mobile card: hidden until /api/v4/desktop/status
 * answers with at least a releases page. */
export function renderSettingsDesktopCard(session = currentSettingsReadSession()): void {
  const card = document.getElementById('settingsDesktopCard');
  if (!card) return;
  const desktop = globals().Api?.desktop;
  if (!desktop || typeof desktop.status !== 'function') {
    card.style.display = 'none';
    return;
  }
  void Promise.all([stgResolveArch(), Promise.resolve().then(() => !session || session.isCurrent() ? desktop.status('', {signal: session?.scope.signal}) : null)])
    .then((res) => {
      if (session && !session.isCurrent() || document.getElementById('settingsDesktopCard') !== card) return;
      const d = res[1];
      if (!d || (!d.download_url && !(d.downloads || []).length)) {
        card.style.display = 'none';
        return;
      }
      const rows = document.getElementById('settingsDesktopRows');
      if (rows) rows.innerHTML = stgDownloadLinks(d, res[0]);
      card.style.display = '';
    }).catch(() => {
      if ((!session || session.isCurrent()) && document.getElementById('settingsDesktopCard') === card) card.style.display = 'none';
    });
}

function projectMobileClient(data: ClientHealth | null | undefined): void {
  const card = document.getElementById('settingsMobileCard');
  if (!card) return;
  const android = document.getElementById('settingsMobileAndroid');
  if (android instanceof HTMLAnchorElement) {
    if (data?.mobile_client_url) android.href = data.mobile_client_url;
    else android.removeAttribute('href');
  }
  const version = document.getElementById('settingsMobileAndroidVersion');
  if (version) {
    version.textContent = data?.mobile_client_version ? 'v' + data.mobile_client_version : '';
    version.style.display = data?.mobile_client_version ? '' : 'none';
  }
  const ios = document.getElementById('settingsMobileIos');
  if (ios instanceof HTMLAnchorElement) {
    const url = data?.ios_client_url;
    if (url) { ios.href = url; ios.target = '_blank'; }
    else { ios.removeAttribute('href'); ios.removeAttribute('target'); }
    ios.classList.toggle('stg-mobile-row-soon', !url);
    const badge = document.getElementById('settingsMobileIosBadge');
    if (badge) badge.style.display = url ? 'none' : '';
  }
  card.style.display = data?.mobile_client_url ? '' : 'none';
}

export function renderSettingsClientInfo(session: SettingsReadSession): void {
  const bridge = globals();
  void Promise.resolve().then(() => session.isCurrent()
    ? bridge.Api?.health?.info({signal: session.scope.signal}) : null).then(data => {
    if (!session.isCurrent()) return;
    const version = document.getElementById('settingsVersion');
    if (version) version.textContent = data?.version ? 'v' + data.version : '';
    const updateVersion = document.getElementById('settingsUpdateVersion');
    if (updateVersion) updateVersion.textContent = data?.version
      ? t('settings.updateCurrent', {version: data.version}) : '';
    bridge._renderSettingsUpdatePill?.();
    projectMobileClient(data);
  }).catch(() => { /* Health is optional; preserve the last confirmed release info. */ });
}
