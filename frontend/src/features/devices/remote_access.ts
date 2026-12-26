/** Graphical Public Link & Mobile QR Connect Console.
 *
 * Lets owners expose an intranet/campus ToFu server cleanly to phones and
 * external laptops via Cloudflare Quick Tunnel (zero-account, auto-install
 * `cloudflared`, campus-friendly HTTP/2, smart direct fallback on HTTP 429),
 * Cloudflare Named Tunnel, zero-root userspace Tailscale (auto-install +
 * QR login + mobile client download QR), FRP (`frpc`, auto-install), custom
 * public URL, or same-Wi-Fi LAN direct QR—always with token auth enforced and
 * 1-scan mobile QR login + instant revocation.
 */
import { request as transportRequest } from '../../api/transport';
import { copyTextToClipboard } from '../../core/clipboard';
import { clientLink } from './client-links';
import { t } from '../../i18n';
import { createAlert, createButton, createDialog, createSpinner, toast } from '../../ui';
import type { DevicesClient } from './client';
import { el } from './dom';

export type TunnelProvider = 'cloudflare_quick' | 'cloudflare_named' | 'tailscale' | 'frp' | 'custom_url';
export type CloudflareProtocol = 'http2' | 'auto' | 'quic';
export type RemoteAccessBinary = 'cloudflared' | 'tailscale' | 'frpc';

export interface RemoteAccessConfigView {
  provider: TunnelProvider;
  auto_start: boolean;
  cloudflare_protocol: CloudflareProtocol;
  direct_mode?: boolean;
  custom_public_url?: string | null;
  has_cloudflare_token: boolean;
  frp_server_addr?: string | null;
  frp_server_port?: number | null;
  frp_remote_port?: number | null;
  frp_custom_domain?: string | null;
  has_frp_token: boolean;
  updated_at_ms: number;
}

export interface TunnelRuntimeSnapshot {
  state: 'stopped' | 'starting' | 'needs_auth' | 'running' | 'error';
  provider: TunnelProvider;
  public_url?: string | null;
  public_host?: string | null;
  started_at_ms?: number | null;
  auth_url?: string | null;
  auth_qr?: string | null;
  last_error?: string | null;
  last_error_code?: string | null;
  serve_enable_url?: string | null;
  egress_mode?: string | null;
  recent_logs?: string[];
}

export interface BinaryStatus {
  installed: boolean;
  path?: string | null;
  version?: string | null;
  auto_install_supported: boolean;
}

export interface TailscaleProbe {
  installed: boolean;
  daemon_installed?: boolean;
  running: boolean;
  managed_userspace?: boolean;
  backend_state?: string | null;
  auth_url?: string | null;
  dns_name?: string | null;
  tailscale_ip?: string | null;
  suggested_url?: string | null;
}

export interface AppDownloadQr {
  url: string;
  qr?: string | null;
}

export interface TailscaleAppQrs {
  universal: AppDownloadQr;
  ios: AppDownloadQr;
  android: AppDownloadQr;
}

export interface LanConnectPayload {
  url: string;
  ip: string;
  deep_link: string;
  web_qr?: string | null;
  app_qr?: string | null;
}

export interface MobileTokenSummary {
  id: string;
  name: string;
  prefix: string;
  created_at?: number | null;
  expires_at?: number | null;
  last_used_at?: number | null;
}

export interface ConnectPayload {
  url: string;
  name: string;
  deep_link: string;
  app_qr?: string | null;
  web_qr?: string | null;
}

export interface RemoteAccessStatus {
  config: RemoteAccessConfigView;
  runtime: TunnelRuntimeSnapshot;
  binaries: {
    cloudflared: BinaryStatus;
    tailscale?: BinaryStatus;
    frpc: BinaryStatus;
  };
  tailscale: TailscaleProbe;
  tailscale_app_qrs?: TailscaleAppQrs | null;
  lan?: LanConnectPayload | null;
  proxy_configured?: boolean;
  local_port: number;
  auth_mode: string;
  tunnel_auth_enforced: boolean;
  owner_email?: string | null;
  owner_password_configured?: boolean;
  owner_password_invalid?: boolean;
  owner_setup_available?: boolean;
  mobile_tokens: MobileTokenSummary[];
  connect?: ConnectPayload | null;
}

export interface RemoteAccessConfigPayload {
  provider?: TunnelProvider;
  auto_start?: boolean;
  cloudflare_protocol?: CloudflareProtocol;
  direct_mode?: boolean;
  custom_public_url?: string | null;
  cloudflare_token?: string;
  clear_cloudflare_token?: boolean;
  frp_server_addr?: string | null;
  frp_server_port?: number | null;
  frp_remote_port?: number | null;
  frp_custom_domain?: string | null;
  frp_token?: string;
  clear_frp_token?: boolean;
}

export interface RemoteAccessStartPayload {
  provider?: TunnelProvider;
  cloudflare_protocol?: CloudflareProtocol;
  direct_mode?: boolean;
  custom_public_url?: string;
}

export interface MobileLinkPayload {
  label?: string;
  ttl_days?: number;
  url?: string;
}

export interface MobileLinkResult {
  credential_id: string;
  credential_name: string;
  credential_prefix: string;
  expires_at: number;
  url: string;
  login_url: string;
  login_qr?: string | null;
  app_deep_link: string;
  app_qr?: string | null;
}

const PROVIDERS: ReadonlyArray<{
  id: TunnelProvider;
  labelKey:
    | 'devicesPage.remote.provider.cfQuick'
    | 'devicesPage.remote.provider.cfNamed'
    | 'devicesPage.remote.provider.tailscale'
    | 'devicesPage.remote.provider.frp'
    | 'devicesPage.remote.provider.custom';
}> = [
  { id: 'cloudflare_quick', labelKey: 'devicesPage.remote.provider.cfQuick' },
  { id: 'cloudflare_named', labelKey: 'devicesPage.remote.provider.cfNamed' },
  { id: 'tailscale', labelKey: 'devicesPage.remote.provider.tailscale' },
  { id: 'frp', labelKey: 'devicesPage.remote.provider.frp' },
  { id: 'custom_url', labelKey: 'devicesPage.remote.provider.custom' },
];

export interface OpenRemoteAccessOptions {
  openNetworkSettings?: () => void;
}

function providerLabel(id: TunnelProvider): string {
  const found = PROVIDERS.find((p) => p.id === id);
  return found ? t(found.labelKey) : id;
}

function isRateLimitedRuntime(rt: TunnelRuntimeSnapshot | undefined): boolean {
  if (!rt || rt.state !== 'error') return false;
  if (rt.last_error_code === 'quick_tunnel_rate_limited') return true;
  if (rt.provider !== 'cloudflare_quick') return false;
  const hay = [rt.last_error || '', ...(rt.recent_logs || [])].join('\n').toLowerCase();
  return (
    hay.includes('status 429')
    || hay.includes('status code 429')
    || hay.includes('http 429')
    || hay.includes('429 too many requests')
  );
}

function isTailscaleServeError(rt: TunnelRuntimeSnapshot | undefined): boolean {
  if (!rt || rt.state !== 'error') return false;
  return rt.last_error_code === 'tailscale_serve_not_enabled'
    || rt.last_error_code === 'tailscale_serve_failed';
}

function safeTailscaleServeEnableUrl(raw: string | null | undefined): string | null {
  if (!raw) return null;
  const trimmed = raw.trim();
  if (!trimmed.startsWith('https://login.tailscale.com/')) return null;
  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol !== 'https:' || parsed.hostname !== 'login.tailscale.com') return null;
    if (parsed.username || parsed.password) return null;
    return parsed.toString();
  } catch {
    return null;
  }
}

export function openRemoteAccess(
  client: DevicesClient,
  closed: () => void,
  onChanged?: () => void,
  options?: OpenRemoteAccessOptions,
): () => void {
  const body = el('div', 'rh-colab rh-remote');
  const dialog = createDialog({
    title: t('devicesPage.remote.title'),
    body,
    actions: [{ id: 'close', label: t('common.close') }],
  });
  dialog.el.classList.add('rh-remote-dialog');
  const controller = new AbortController();

  let status: RemoteAccessStatus | undefined;
  let loading = false;
  let busy = false;
  let installingBinary: RemoteAccessBinary | null = null;
  let pollTimer: number | null = null;
  let error = '';
  let infoNotice = '';

  // Editable form state synced from server config
  let provider: TunnelProvider = 'cloudflare_quick';
  let cfProtocol: CloudflareProtocol = 'http2';
  let directMode = false;
  let customUrlInput = '';
  let cfTokenInput = '';
  let frpAddrInput = '';
  let frpPortInput = '7000';
  let frpDomainInput = '';
  let frpRemotePortInput = '';
  let frpTokenInput = '';
  let mobileLabelInput = 'My Phone';
  let mobileTtlDays = 30;
  let latestMobileLink: MobileLinkResult | null = null;
  let latestLanMobileLink: MobileLinkResult | null = null;
  let qrTab: 'browser' | 'app' | 'lan' = 'browser';
  let androidUrl: string | undefined;

  async function showAppQr() {
    qrTab = 'app';
    androidUrl = undefined;
    render();
    const home = await client.home(controller.signal);
    if (controller.signal.aborted) return;
    androidUrl = home.state === 'ok' ? clientLink(home.value.androidUrl) : '';
    if (qrTab === 'app') render();
  }
  let tailscaleAppPlatform: 'universal' | 'ios' | 'android' = 'universal';
  let lanQrFocused = false;
  let focusNamedTokenNext = false;

  // Owner public-access credentials inline editor state
  let credFormOpen = false;
  let credEmailInput = '';
  let credPasswordInput = '';
  let credConfirmInput = '';
  let credError = '';
  let credSaving = false;

  function isZhUi(): boolean {
    const docLang = typeof document !== 'undefined' ? (document.documentElement?.lang || '') : '';
    const navLang = typeof navigator !== 'undefined' ? (navigator.language || '') : '';
    return (docLang || navLang || 'zh').toLowerCase().startsWith('zh');
  }

  function clearPoll(): void {
    if (pollTimer !== null) {
      window.clearTimeout(pollTimer);
      pollTimer = null;
    }
  }

  function syncFormFromStatus(next: RemoteAccessStatus): void {
    provider = next.config.provider;
    cfProtocol = next.config.cloudflare_protocol;
    directMode = Boolean(next.config.direct_mode);
    customUrlInput = next.config.custom_public_url ?? '';
    frpAddrInput = next.config.frp_server_addr ?? '';
    frpPortInput = String(next.config.frp_server_port ?? 7000);
    frpDomainInput = next.config.frp_custom_domain ?? '';
    frpRemotePortInput = next.config.frp_remote_port ? String(next.config.frp_remote_port) : '';
    if (next.owner_email && !credEmailInput.trim()) {
      credEmailInput = next.owner_email;
    }
  }

  async function load(syncForm = false): Promise<void> {
    if (!client.remoteAccessStatus) {
      error = t('devicesPage.resources.unavailable');
      render();
      return;
    }
    loading = true;
    render();
    try {
      const next = await client.remoteAccessStatus(controller.signal);
      if (controller.signal.aborted) return;
      const firstLoad = !status;
      status = next;
      if (firstLoad || syncForm) syncFormFromStatus(next);
      clearPoll();
      if (next.runtime.state === 'starting' || next.runtime.state === 'needs_auth') {
        pollTimer = window.setTimeout(() => { void load(false); }, 2000);
      }
    } catch (err) {
      if (controller.signal.aborted) return;
      error = err instanceof Error ? err.message : String(err);
    } finally {
      loading = false;
      if (!controller.signal.aborted) render();
    }
  }

  async function saveConfig(): Promise<boolean> {
    if (!client.configureRemoteAccess) return false;
    const payload: RemoteAccessConfigPayload = {
      provider,
      cloudflare_protocol: cfProtocol,
      ...(provider === 'cloudflare_quick' || directMode ? { direct_mode: directMode } : {}),
      custom_public_url: customUrlInput.trim() || null,
    };
    if (cfTokenInput.trim()) payload.cloudflare_token = cfTokenInput.trim();
    if (provider === 'frp') {
      payload.frp_server_addr = frpAddrInput.trim() || null;
      payload.frp_server_port = Number(frpPortInput) || 7000;
      payload.frp_custom_domain = frpDomainInput.trim() || null;
      payload.frp_remote_port = frpRemotePortInput.trim() ? Number(frpRemotePortInput) : null;
      if (frpTokenInput.trim()) payload.frp_token = frpTokenInput.trim();
    }
    await client.configureRemoteAccess(payload);
    cfTokenInput = '';
    frpTokenInput = '';
    return true;
  }

  async function handleStart(directOverride?: boolean): Promise<void> {
    if (!client.startRemoteAccess) return;
    if (typeof directOverride === 'boolean') {
      directMode = directOverride;
    }
    busy = true;
    error = '';
    infoNotice = '';
    latestMobileLink = null;
    lanQrFocused = false;
    render();
    try {
      await saveConfig();
      const startPayload: RemoteAccessStartPayload = {
        provider,
        cloudflare_protocol: cfProtocol,
        ...(provider === 'cloudflare_quick' && directMode ? { direct_mode: true } : {}),
        ...(customUrlInput.trim() ? { custom_public_url: customUrlInput.trim() } : {}),
      };
      const res = await client.startRemoteAccess(startPayload);
      if (res.runtime.state === 'running' && res.runtime.public_url) {
        toast(t('devicesPage.remote.startedToast'), { variant: 'success' });
      } else if (res.runtime.state === 'needs_auth' && res.runtime.auth_url) {
        toast(t('devicesPage.remote.tailscaleAuthToast'), { variant: 'info' });
      }
      onChanged?.();
      await load(false);
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
      if (!controller.signal.aborted) render();
    }
  }

  async function handleStop(): Promise<void> {
    if (!client.stopRemoteAccess) return;
    busy = true;
    error = '';
    latestMobileLink = null;
    render();
    try {
      await client.stopRemoteAccess();
      toast(t('devicesPage.remote.stoppedToast'), { variant: 'info' });
      onChanged?.();
      await load(false);
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
      if (!controller.signal.aborted) render();
    }
  }

  async function handleInstallBinary(
    binary: RemoteAccessBinary,
    autoStartAfter = false,
  ): Promise<void> {
    const canRun = client.installRemoteBinary
      || (binary === 'cloudflared' && client.installCloudflared);
    if (!canRun) return;
    installingBinary = binary;
    error = '';
    infoNotice = binary === 'tailscale'
      ? t('devicesPage.remote.installingTailscale')
      : binary === 'frpc'
        ? t('devicesPage.remote.installingFrpc')
        : t('devicesPage.remote.installingCloudflared');
    render();
    let shouldStart = false;
    try {
      const res = client.installRemoteBinary
        ? await client.installRemoteBinary(binary)
        : await client.installCloudflared!();
      if (res.status === 'installed' || res.status === 'already') {
        infoNotice = '';
        toast(
          binary === 'tailscale'
            ? t('devicesPage.remote.installedTailscale')
            : binary === 'frpc'
              ? t('devicesPage.remote.installedFrpc')
              : t('devicesPage.remote.installedCloudflared'),
          { variant: 'success' },
        );
        await load(false);
        shouldStart = autoStartAfter && !controller.signal.aborted;
      } else {
        infoNotice = '';
        error = res.detail || t('devicesPage.remote.installFailed');
      }
    } catch (err) {
      infoNotice = '';
      error = err instanceof Error ? err.message : String(err);
    } finally {
      installingBinary = null;
      if (!controller.signal.aborted) render();
    }
    if (shouldStart) {
      await handleStart();
    }
  }

  async function handleMintMobileLink(
    copyImmediately = false,
    explicitTargetUrl?: string,
  ): Promise<void> {
    if (!client.mintMobileLink) return;
    busy = true;
    error = '';
    render();
    try {
      const targetUrl = explicitTargetUrl?.trim()
        || status?.connect?.url?.trim()
        || status?.runtime.public_url?.trim()
        || undefined;
      const minted = await client.mintMobileLink({
        label: mobileLabelInput.trim() || 'Phone',
        ttl_days: mobileTtlDays,
        ...(targetUrl ? { url: targetUrl } : {}),
      });
      if (explicitTargetUrl) {
        latestLanMobileLink = minted;
      } else {
        latestMobileLink = minted;
        qrTab = 'browser';
      }
      if (copyImmediately && minted?.login_url) {
        copyWithToast(minted.login_url);
      } else {
        toast(t('devicesPage.remote.mobileQrReady'), { variant: 'success' });
      }
      await load(false);
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
      if (!controller.signal.aborted) render();
    }
  }

  async function handleSaveOwnerCredentials(): Promise<void> {
    const zh = isZhUi();
    const email = credEmailInput.trim();
    if (!email || !/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(email)) {
      credError = zh ? '请输入有效的邮箱地址。' : 'Enter a valid email address.';
      render();
      return;
    }
    if (credPasswordInput.length < 8) {
      credError = zh ? '密码至少需要 8 个字符。' : 'Password must be at least 8 characters.';
      render();
      return;
    }
    if (credPasswordInput !== credConfirmInput) {
      credError = zh ? '两次输入的密码不一致。' : 'Passwords do not match.';
      render();
      return;
    }
    credSaving = true;
    credError = '';
    render();
    try {
      const updated = await transportRequest<{ owner_email?: string }>('/api/v4/auth/owner-credentials', {
        method: 'POST',
        json: { email, password: credPasswordInput },
        onError: 'throw',
      });
      if (status) {
        status = {
          ...status,
          owner_email: updated?.owner_email || email.toLowerCase(),
          owner_password_configured: true,
          owner_password_invalid: false,
          owner_setup_available: false,
        };
      }
      credEmailInput = updated?.owner_email || email.toLowerCase();
      credPasswordInput = '';
      credConfirmInput = '';
      credFormOpen = false;
      toast(
        zh
          ? `公网登录账号已更新：${credEmailInput}`
          : `Public login credentials updated for ${credEmailInput}`,
        { variant: 'success' },
      );
      onChanged?.();
      await load(false);
    } catch (err) {
      credError = err instanceof Error ? err.message : String(err);
    } finally {
      credSaving = false;
      if (!controller.signal.aborted) render();
    }
  }

  function copyWithToast(text: string): void {
    void copyTextToClipboard(text).then((ok) => {
      if (ok) toast(t('devicesPage.wizard.copied'), { variant: 'success' });
      else toast(t('convLifecycle.copyFailed'), { variant: 'warning' });
    });
  }

  function renderHeroStatusCard(st: RemoteAccessStatus): HTMLElement {
    const rt = st.runtime;
    const rateLimited = isRateLimitedRuntime(rt);
    const liveUrl = isTailscaleServeError(rt) ? '' : (st.connect?.url || rt.public_url || '');
    const visualState = rateLimited
      ? 'rate_limited'
      : rt.state === 'running' && liveUrl
        ? 'running'
        : rt.state === 'needs_auth'
          ? 'needs_auth'
          : rt.state === 'starting'
            ? 'starting'
            : rt.state === 'error'
              ? 'error'
              : 'stopped';

    const hero = el('section', 'rh-remote__hero');
    hero.dataset.state = visualState;

    const topRow = el('div', 'rh-remote__hero-head');
    const titleGroup = el('div', 'rh-remote__hero-title');

    if (visualState === 'starting') {
      titleGroup.append(createSpinner({ size: 'sm', label: t('devicesPage.remote.statusStarting') }));
    } else {
      const dot = el('span', 'rh-remote__status-dot');
      dot.dataset.state = visualState;
      titleGroup.append(dot);
    }

    const statusBadgeText = visualState === 'running'
      ? t('devicesPage.remote.statusLive')
      : visualState === 'starting'
        ? t('devicesPage.remote.statusStarting')
        : visualState === 'needs_auth'
          ? t('devicesPage.remote.statusNeedsAuth')
          : visualState === 'rate_limited'
            ? t('devicesPage.remote.statusRateLimited')
            : visualState === 'error'
              ? t('devicesPage.remote.statusError')
              : t('devicesPage.remote.statusStopped');

    titleGroup.append(
      el('strong', 'rh-remote__hero-state', statusBadgeText),
      el('span', 'rh-remote__mode-chip', providerLabel(rt.state === 'stopped' ? provider : rt.provider)),
    );
    if (rt.egress_mode === 'direct_fallback' && visualState === 'running') {
      titleGroup.append(el('span', 'rh-remote__mode-chip', t('devicesPage.remote.directFallbackBadge')));
    }

    const headActions = el('div', 'rh-remote__hero-actions');
    if (visualState === 'running' && liveUrl) {
      headActions.append(createButton({
        label: t('devicesPage.wizard.copy'),
        variant: 'secondary',
        size: 'sm',
        onClick: () => copyWithToast(liveUrl),
      }));
    }
    if (rt.state === 'running' || rt.state === 'starting' || rt.state === 'needs_auth') {
      headActions.append(createButton({
        label: t('devicesPage.remote.stopTunnel'),
        variant: 'danger',
        size: 'sm',
        disabled: busy,
        onClick: () => { void handleStop(); },
      }));
    }
    topRow.append(titleGroup, headActions);
    hero.append(topRow);

    if (visualState === 'running' && liveUrl) {
      const urlLine = el('div', 'rh-remote__hero-url');
      urlLine.append(
        el('code', 'rh-colab__uri', liveUrl),
        el('span', 'devices-muted', t('devicesPage.remote.authProtectedNote')),
      );
      hero.append(urlLine);
    } else if (visualState === 'starting') {
      hero.append(el('p', 'rh-remote__hero-sub', t('devicesPage.remote.startingTunnel')));
    } else if (visualState === 'needs_auth') {
      hero.append(el('p', 'rh-remote__hero-sub', t('devicesPage.remote.tailscaleAuthSub')));
    } else if (visualState === 'stopped') {
      hero.append(el('p', 'rh-remote__hero-sub', t('devicesPage.remote.introLead')));
    }

    // Two-step clarity strip: 1. Server Tunnel -> 2. Phone Connect
    const step1Done = visualState === 'running';
    const steps = el('div', 'rh-remote__steps');
    const step1 = el('span', `rh-remote__step-pill${step1Done ? ' is-done' : ' is-current'}`);
    step1.textContent = t('devicesPage.remote.step1Title');
    const arrow = el('span', 'rh-remote__step-arrow', '→');
    const step2 = el('span', `rh-remote__step-pill${step1Done ? ' is-current' : ''}`);
    step2.textContent = t('devicesPage.remote.step2Title');
    steps.append(step1, arrow, step2);
    hero.append(steps);

    return hero;
  }

  function renderTailscaleAuthQrCard(st: RemoteAccessStatus): HTMLElement | null {
    const authUrl = st.runtime.auth_url || st.tailscale.auth_url;
    if (st.runtime.state !== 'needs_auth' || !authUrl) return null;

    const card = el('section', 'rh-colab__step rh-remote__auth-card');
    card.append(
      el('strong', '', t('devicesPage.remote.tailscaleAuthTitle')),
      el('p', 'rh-colab__lead', t('devicesPage.remote.tailscaleAuthHint')),
    );

    const panel = el('div', 'rh-remote__qr-panel');
    if (st.runtime.auth_qr) {
      const img = document.createElement('img');
      img.src = st.runtime.auth_qr;
      img.alt = t('devicesPage.remote.tailscaleAuthQrAlt');
      img.className = 'rh-remote__qr-img';
      panel.append(img);
    }
    const meta = el('div', 'rh-remote__qr-meta');
    const urlLink = document.createElement('a');
    urlLink.href = authUrl;
    urlLink.target = '_blank';
    urlLink.rel = 'noopener noreferrer';
    urlLink.className = 'rh-colab__ext-link';
    urlLink.textContent = authUrl;

    const actions = el('div', 'rh-colab__actions');
    actions.append(
      createButton({
        label: t('devicesPage.remote.copyAuthLink'),
        variant: 'secondary',
        size: 'sm',
        onClick: () => copyWithToast(authUrl),
      }),
      createButton({
        label: t('devicesPage.colab.refresh'),
        variant: 'ghost',
        size: 'sm',
        disabled: busy,
        onClick: () => { void load(false); },
      }),
    );
    meta.append(urlLink, actions);
    panel.append(meta);
    card.append(panel);
    return card;
  }

  function renderRateLimitCard(st: RemoteAccessStatus): HTMLElement | null {
    if (!isRateLimitedRuntime(st.runtime)) return null;
    const card = el('section', 'rh-colab__step rh-remote__rate-limit-card');
    card.setAttribute('role', 'alert');

    const attemptedDirect = st.runtime.egress_mode === 'direct_fallback' || st.runtime.egress_mode === 'direct';
    card.append(
      el('strong', 'rh-remote__rate-limit-title', t('devicesPage.remote.rateLimitTitle')),
      el(
        'p',
        'rh-colab__lead',
        attemptedDirect
          ? t('devicesPage.remote.rateLimitExplainAfterDirect')
          : t('devicesPage.remote.rateLimitExplain'),
      ),
    );
    if (st.runtime.last_error?.trim()) {
      card.append(el('p', 'devices-muted rh-remote__rate-limit-detail', st.runtime.last_error.trim()));
    }

    const actions = el('div', 'rh-remote__recovery-actions');
    actions.append(
      createButton({
        label: attemptedDirect
          ? t('devicesPage.remote.rateLimitRetryAfterWait')
          : t('devicesPage.remote.rateLimitRetryDirect'),
        variant: 'primary',
        size: 'sm',
        disabled: busy || installingBinary !== null,
        onClick: () => {
          provider = 'cloudflare_quick';
          void handleStart(true);
        },
      }),
      createButton({
        label: t('devicesPage.remote.rateLimitSwitchNamed'),
        variant: 'secondary',
        size: 'sm',
        disabled: busy,
        onClick: () => {
          provider = 'cloudflare_named';
          lanQrFocused = false;
          focusNamedTokenNext = true;
          render();
        },
      }),
      createButton({
        label: t('devicesPage.remote.rateLimitSwitchTailscale'),
        variant: 'secondary',
        size: 'sm',
        disabled: busy,
        onClick: () => {
          provider = 'tailscale';
          lanQrFocused = false;
          render();
        },
      }),
      createButton({
        label: t('devicesPage.remote.rateLimitShowLanQr'),
        variant: 'secondary',
        size: 'sm',
        disabled: busy,
        onClick: () => {
          qrTab = 'lan';
          lanQrFocused = true;
          render();
        },
      }),
    );
    card.append(actions);
    return card;
  }

  function renderTailscaleServeErrorCard(rt: TunnelRuntimeSnapshot): HTMLElement {
    const zh = isZhUi();
    const enableUrl = safeTailscaleServeEnableUrl(rt.serve_enable_url);
    const card = el('section', 'ui-alert ui-alert--error rh-remote__serve-error-card');
    card.setAttribute('role', 'alert');
    card.append(
      el('strong', 'ui-alert__title', rt.last_error || t('devicesPage.remote.tunnelErrorFallback')),
    );
    if (enableUrl) {
      card.append(
        el(
          'p',
          'devices-muted',
          zh
            ? '请在 Tailscale 管理页面启用 Serve，然后返回点击重试。'
            : 'Enable Serve in the Tailscale admin console, then return here and retry.',
        ),
      );
      const actions = el('div', 'rh-colab__actions');
      const link = document.createElement('a');
      link.href = enableUrl;
      link.target = '_blank';
      link.rel = 'noopener noreferrer';
      link.className = 'rh-colab__ext-link rh-remote__serve-enable-link';
      link.textContent = zh ? '启用 Tailscale Serve ↗' : 'Enable Tailscale Serve ↗';
      actions.append(
        link,
        createButton({
          label: t('devicesPage.wizard.copy'),
          variant: 'secondary',
          size: 'sm',
          onClick: () => copyWithToast(enableUrl),
        }),
      );
      card.append(actions);
    }
    return card;
  }

  function renderTailscaleMobileDownloadCard(st: RemoteAccessStatus): HTMLElement | null {
    const qrs = st.tailscale_app_qrs;
    if (!qrs) return null;
    const activeQr = qrs[tailscaleAppPlatform] || qrs.universal;
    const card = el('div', 'rh-remote__app-download-card');
    const head = el('div', 'rh-remote__app-download-head');
    head.append(
      el('strong', '', t('devicesPage.remote.tailscaleMobileAppTitle')),
      el('span', 'devices-muted', t('devicesPage.remote.tailscaleMobileAppHint')),
    );

    const tabs = el('div', 'rh-colab__spec-pills');
    const platforms: Array<{ id: 'universal' | 'ios' | 'android'; label: string }> = [
      { id: 'universal', label: t('devicesPage.remote.platformUniversal') },
      { id: 'ios', label: 'iOS App Store' },
      { id: 'android', label: 'Android' },
    ];
    for (const item of platforms) {
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = tailscaleAppPlatform === item.id
        ? 'rh-colab__spec-pill rh-colab__spec-pill--active'
        : 'rh-colab__spec-pill';
      btn.textContent = item.label;
      btn.addEventListener('click', () => {
        tailscaleAppPlatform = item.id;
        render();
      });
      tabs.append(btn);
    }

    const panel = el('div', 'rh-remote__qr-panel');
    if (activeQr.qr) {
      const img = document.createElement('img');
      img.src = activeQr.qr;
      img.alt = t('devicesPage.remote.tailscaleMobileQrAlt');
      img.className = 'rh-remote__qr-img';
      panel.append(img);
    }
    const meta = el('div', 'rh-remote__qr-meta');
    const ext = document.createElement('a');
    ext.href = activeQr.url;
    ext.target = '_blank';
    ext.rel = 'noopener noreferrer';
    ext.className = 'rh-colab__ext-link';
    ext.textContent = activeQr.url;
    meta.append(
      ext,
      createButton({
        label: t('devicesPage.wizard.copy'),
        variant: 'ghost',
        size: 'sm',
        onClick: () => copyWithToast(activeQr.url),
      }),
    );
    panel.append(meta);
    card.append(head, tabs, panel);
    return card;
  }

  function renderProviderBody(st: RemoteAccessStatus): HTMLElement {
    const box = el('div', 'rh-colab__step');
    const installing = installingBinary !== null;
    if (provider === 'cloudflare_quick') {
      box.append(el('p', 'rh-colab__lead', t('devicesPage.remote.cfQuickDesc')));
      if (st.binaries.cloudflared.installed) {
        const meta = el('div', 'rh-colab__meta-line devices-muted');
        meta.append(el('span', '', 'cloudflared:'), el('code', '', st.binaries.cloudflared.path || 'PATH'));
        box.append(meta);
      }

      const protoRow = el('div', 'rh-colab__spec-pills');
      for (const proto of ['http2', 'auto', 'quic'] as const) {
        const pill = document.createElement('button');
        pill.type = 'button';
        pill.className = cfProtocol === proto ? 'rh-colab__spec-pill rh-colab__spec-pill--active' : 'rh-colab__spec-pill';
        pill.textContent = proto === 'http2'
          ? t('devicesPage.remote.protoHttp2')
          : proto === 'auto' ? 'Auto' : 'QUIC';
        pill.addEventListener('click', () => { cfProtocol = proto; render(); });
        protoRow.append(pill);
      }
      box.append(protoRow);

      // Egress policy selector: Auto (proxy -> direct fallback on 429) vs Direct (bypass proxy)
      const egressRow = el('div', 'rh-colab__spec-pills');
      const autoPill = document.createElement('button');
      autoPill.type = 'button';
      autoPill.className = !directMode ? 'rh-colab__spec-pill rh-colab__spec-pill--active' : 'rh-colab__spec-pill';
      autoPill.textContent = t('devicesPage.remote.egressAuto');
      autoPill.addEventListener('click', () => { directMode = false; render(); });

      const directPill = document.createElement('button');
      directPill.type = 'button';
      directPill.className = directMode ? 'rh-colab__spec-pill rh-colab__spec-pill--active' : 'rh-colab__spec-pill';
      directPill.textContent = t('devicesPage.remote.egressDirect');
      directPill.addEventListener('click', () => { directMode = true; render(); });
      egressRow.append(autoPill, directPill);
      box.append(egressRow);
    } else if (provider === 'cloudflare_named') {
      box.append(el('p', 'rh-colab__lead', t('devicesPage.remote.cfNamedDesc')));
      if (!st.binaries.cloudflared.installed) {
        box.append(createButton({
          label: installingBinary === 'cloudflared'
            ? t('devicesPage.remote.installingShort')
            : t('devicesPage.remote.installCloudflaredBtn'),
          variant: 'secondary',
          size: 'sm',
          disabled: installing || busy || !st.binaries.cloudflared.auto_install_supported,
          onClick: () => { void handleInstallBinary('cloudflared', false); },
        }));
      }
      const tokField = el('label', 'rh-colab__field');
      tokField.append(el('span', 'rh-colab__field-label', t('devicesPage.remote.cfTokenLabel')));
      const tokIn = document.createElement('input');
      tokIn.type = 'password';
      tokIn.className = 'rh-colab__input';
      tokIn.placeholder = st.config.has_cloudflare_token
        ? t('devicesPage.hub.secretKeepHint')
        : 'eyJhIjoi…';
      tokIn.value = cfTokenInput;
      tokIn.addEventListener('input', () => { cfTokenInput = tokIn.value; });
      tokField.append(tokIn);
      if (focusNamedTokenNext) {
        focusNamedTokenNext = false;
        queueMicrotask(() => tokIn.focus());
      }

      const urlField = el('label', 'rh-colab__field');
      urlField.append(el('span', 'rh-colab__field-label', t('devicesPage.remote.publicUrlLabel')));
      const urlIn = document.createElement('input');
      urlIn.type = 'url';
      urlIn.className = 'rh-colab__input';
      urlIn.placeholder = 'https://tofu.yourdomain.com';
      urlIn.value = customUrlInput;
      urlIn.addEventListener('input', () => { customUrlInput = urlIn.value; });
      urlField.append(urlIn);
      box.append(tokField, urlField);
    } else if (provider === 'tailscale') {
      box.append(el('p', 'rh-colab__lead', t('devicesPage.remote.tailscaleDesc')));
      const tsInfo = el('div', 'rh-colab__meta-line devices-muted');
      const tsBin = st.binaries.tailscale;
      if (isTailscaleServeError(st.runtime)) {
        tsInfo.textContent = isZhUi()
          ? 'Tailscale Serve 转发尚未启用，当前地址暂不可访问。'
          : 'Tailscale Serve forwarding is not enabled yet; the tailnet address cannot be reached until Serve is enabled.';
      } else if (st.tailscale.running) {
        tsInfo.append(
          el('span', '', t('devicesPage.remote.tailscaleReady')),
          el('code', '', st.tailscale.suggested_url || st.tailscale.tailscale_ip || ''),
        );
      } else if (st.tailscale.installed && (st.tailscale.daemon_installed || tsBin?.installed)) {
        tsInfo.textContent = t('devicesPage.remote.tailscaleReadyForQrAuth');
      } else if (tsBin?.auto_install_supported) {
        tsInfo.textContent = t('devicesPage.remote.tailscaleAutoInstallHint');
      } else if (st.tailscale.installed) {
        tsInfo.textContent = t('devicesPage.remote.tailscaleNotRunning');
      } else {
        tsInfo.textContent = t('devicesPage.remote.tailscaleNotInstalled');
      }
      box.append(tsInfo);
      const mobileDownloadCard = renderTailscaleMobileDownloadCard(st);
      if (mobileDownloadCard) box.append(mobileDownloadCard);
    } else if (provider === 'frp') {
      box.append(el('p', 'rh-colab__lead', t('devicesPage.remote.frpDesc')));
      if (!st.binaries.frpc.installed) {
        if (st.binaries.frpc.auto_install_supported) {
          box.append(createButton({
            label: installingBinary === 'frpc'
              ? t('devicesPage.remote.installingShort')
              : t('devicesPage.remote.installFrpcBtn'),
            variant: 'secondary',
            size: 'sm',
            disabled: installing || busy,
            onClick: () => { void handleInstallBinary('frpc', false); },
          }));
        } else {
          box.append(el('p', 'devices-muted', t('devicesPage.remote.frpcMissingHint')));
        }
      } else {
        const meta = el('div', 'rh-colab__meta-line devices-muted');
        meta.append(el('span', '', 'frpc:'), el('code', '', st.binaries.frpc.path || 'PATH'));
        box.append(meta);
      }
      const addrField = el('label', 'rh-colab__field');
      addrField.append(el('span', 'rh-colab__field-label', t('devicesPage.remote.frpAddrLabel')));
      const addrIn = document.createElement('input');
      addrIn.className = 'rh-colab__input';
      addrIn.placeholder = 'vps.example.com';
      addrIn.value = frpAddrInput;
      addrIn.addEventListener('input', () => { frpAddrInput = addrIn.value; });
      addrField.append(addrIn);

      const portField = el('label', 'rh-colab__field');
      portField.append(el('span', 'rh-colab__field-label', t('devicesPage.remote.frpPortLabel')));
      const portIn = document.createElement('input');
      portIn.className = 'rh-colab__input';
      portIn.type = 'number';
      portIn.value = frpPortInput;
      portIn.addEventListener('input', () => { frpPortInput = portIn.value; });
      portField.append(portIn);

      const domField = el('label', 'rh-colab__field');
      domField.append(el('span', 'rh-colab__field-label', t('devicesPage.remote.frpDomainLabel')));
      const domIn = document.createElement('input');
      domIn.className = 'rh-colab__input';
      domIn.placeholder = 'tofu.yourdomain.com';
      domIn.value = frpDomainInput;
      domIn.addEventListener('input', () => { frpDomainInput = domIn.value; });
      domField.append(domIn);

      const rportField = el('label', 'rh-colab__field');
      rportField.append(el('span', 'rh-colab__field-label', t('devicesPage.remote.frpRemotePortLabel')));
      const rportIn = document.createElement('input');
      rportIn.className = 'rh-colab__input';
      rportIn.type = 'number';
      rportIn.placeholder = '15000';
      rportIn.value = frpRemotePortInput;
      rportIn.addEventListener('input', () => { frpRemotePortInput = rportIn.value; });
      rportField.append(rportIn);

      const tokField = el('label', 'rh-colab__field');
      tokField.append(el('span', 'rh-colab__field-label', t('devicesPage.remote.frpTokenLabel')));
      const tokIn = document.createElement('input');
      tokIn.type = 'password';
      tokIn.className = 'rh-colab__input';
      tokIn.placeholder = st.config.has_frp_token ? t('devicesPage.hub.secretKeepHint') : '';
      tokIn.value = frpTokenInput;
      tokIn.addEventListener('input', () => { frpTokenInput = tokIn.value; });
      tokField.append(tokIn);

      box.append(addrField, portField, domField, rportField, tokField);
    } else {
      box.append(el('p', 'rh-colab__lead', t('devicesPage.remote.customDesc')));
      const urlField = el('label', 'rh-colab__field');
      urlField.append(el('span', 'rh-colab__field-label', t('devicesPage.remote.publicUrlLabel')));
      const urlIn = document.createElement('input');
      urlIn.type = 'url';
      urlIn.className = 'rh-colab__input';
      urlIn.placeholder = 'https://tofu.yourdomain.com';
      urlIn.value = customUrlInput;
      urlIn.addEventListener('input', () => { customUrlInput = urlIn.value; });
      urlField.append(urlIn);
      box.append(urlField);
    }

    const actions = el('div', 'rh-colab__actions');
    const needsQuickInstall = provider === 'cloudflare_quick' && !st.binaries.cloudflared.installed;
    const needsTailscaleInstall = provider === 'tailscale'
      && !st.tailscale.running
      && !st.binaries.tailscale?.installed
      && !(st.tailscale.installed && st.tailscale.daemon_installed);
    const needsFrpcInstall = provider === 'frp' && !st.binaries.frpc.installed && st.binaries.frpc.auto_install_supported;

    if (needsQuickInstall) {
      actions.append(createButton({
        label: installingBinary === 'cloudflared'
          ? t('devicesPage.remote.installingShort')
          : t('devicesPage.remote.installAndStartBtn'),
        variant: 'primary',
        size: 'sm',
        disabled: busy || installing || !st.binaries.cloudflared.auto_install_supported,
        onClick: () => { void handleInstallBinary('cloudflared', true); },
      }));
    } else if (needsTailscaleInstall && st.binaries.tailscale?.auto_install_supported) {
      actions.append(createButton({
        label: installingBinary === 'tailscale'
          ? t('devicesPage.remote.installingShort')
          : t('devicesPage.remote.installAndStartTailscaleBtn'),
        variant: 'primary',
        size: 'sm',
        disabled: busy || installing,
        onClick: () => { void handleInstallBinary('tailscale', true); },
      }));
    } else if (needsFrpcInstall && frpAddrInput.trim()) {
      actions.append(createButton({
        label: installingBinary === 'frpc'
          ? t('devicesPage.remote.installingShort')
          : t('devicesPage.remote.installAndStartFrpcBtn'),
        variant: 'primary',
        size: 'sm',
        disabled: busy || installing,
        onClick: () => { void handleInstallBinary('frpc', true); },
      }));
    } else {
      const startLabel = st.runtime.state === 'running'
        ? t('devicesPage.remote.restartTunnel')
        : provider === 'tailscale' && !st.tailscale.running
          ? t('devicesPage.remote.startTailscaleAuthBtn')
          : t('devicesPage.remote.startTunnel');
      actions.append(createButton({
        label: startLabel,
        variant: 'primary',
        size: 'sm',
        disabled: busy || installing,
        onClick: () => { void handleStart(); },
      }));
    }
    if (st.runtime.state === 'running' || st.runtime.state === 'starting' || st.runtime.state === 'needs_auth') {
      actions.append(createButton({
        label: t('devicesPage.remote.stopTunnel'),
        variant: 'danger',
        size: 'sm',
        disabled: busy,
        onClick: () => { void handleStop(); },
      }));
    }
    if (options?.openNetworkSettings && (provider === 'cloudflare_quick' || provider === 'cloudflare_named' || provider === 'tailscale')) {
      actions.append(createButton({
        label: t('devicesPage.hub.openProxySettings'),
        variant: 'ghost',
        size: 'sm',
        disabled: busy || installing,
        onClick: () => options.openNetworkSettings?.(),
      }));
    }
    actions.append(createButton({
      label: t('devicesPage.colab.refresh'),
      variant: 'ghost',
      size: 'sm',
      disabled: busy,
      onClick: () => { void load(false); },
    }));
    box.append(actions);
    return box;
  }

  function renderOwnerCredentials(st: RemoteAccessStatus): HTMLElement {
    const zh = isZhUi();
    const sec = el('div', 'rh-colab__step rh-remote__owner-auth');
    const configured = st.owner_password_configured === true;
    const invalid = st.owner_password_invalid === true;
    const email = (st.owner_email || '').trim();

    const header = el('div', 'rh-colab__runtime-row');
    const copy = el('div', 'rh-colab__runtime-info');
    copy.append(el('strong', '', zh ? '公网访问账号与密码' : 'Public Access Credentials'));

    const statusLine = el('span', 'devices-muted');
    if (invalid) {
      statusLine.textContent = zh
        ? '⚠️ 账号密码文件损坏，请点击右侧立即重置。'
        : '⚠️ Owner credentials file is damaged. Reset your account password now.';
    } else if (configured) {
      if (email) {
        statusLine.append(
          document.createTextNode(zh ? '公网登录账号：' : 'Public login account: '),
          el('code', '', email),
          document.createTextNode(zh ? '（已设置密码）' : ' (password configured)'),
        );
      } else {
        statusLine.textContent = zh
          ? '已设置公网登录密码（可在此直接修改/重置）'
          : 'Public login password configured (update or reset below)';
      }
    } else {
      statusLine.textContent = zh
        ? '尚未设置公网登录账号密码（本地免密，公网访问必须登录）'
        : 'No public login email/password set yet (local is open; public tunnel requires login)';
    }
    copy.append(statusLine);

    const toggleLabel = credFormOpen
      ? (zh ? '收起' : 'Hide')
      : (configured || invalid
        ? (zh ? '修改/重置密码' : 'Change / Reset Password')
        : (zh ? '立即设置账号密码' : 'Set Account & Password'));

    header.append(
      copy,
      createButton({
        label: toggleLabel,
        variant: configured && !invalid ? 'secondary' : 'primary',
        size: 'sm',
        disabled: credSaving,
        onClick: () => {
          credFormOpen = !credFormOpen;
          credError = '';
          if (credFormOpen && email && !credEmailInput.trim()) {
            credEmailInput = email;
          }
          render();
        },
      }),
    );
    sec.append(header);

    if (credFormOpen) {
      if (credError) {
        sec.append(createAlert({ variant: 'error', title: credError }).el);
      }
      const emailField = el('label', 'rh-colab__field');
      emailField.append(el('span', 'rh-colab__field-label', zh ? '公网登录邮箱' : 'Login Email'));
      const emailIn = document.createElement('input');
      emailIn.type = 'email';
      emailIn.className = 'rh-colab__input';
      emailIn.placeholder = 'you@example.com';
      emailIn.value = credEmailInput;
      emailIn.addEventListener('input', () => { credEmailInput = emailIn.value; });
      emailField.append(emailIn);

      const pwField = el('label', 'rh-colab__field');
      pwField.append(el('span', 'rh-colab__field-label', zh ? '新密码（至少 8 位）' : 'New Password (min 8 chars)'));
      const pwIn = document.createElement('input');
      pwIn.type = 'password';
      pwIn.className = 'rh-colab__input';
      pwIn.placeholder = zh ? '输入新密码' : 'Enter new password';
      pwIn.value = credPasswordInput;
      pwIn.addEventListener('input', () => { credPasswordInput = pwIn.value; });
      pwField.append(pwIn);

      const confirmField = el('label', 'rh-colab__field');
      confirmField.append(el('span', 'rh-colab__field-label', zh ? '确认新密码' : 'Confirm Password'));
      const confirmIn = document.createElement('input');
      confirmIn.type = 'password';
      confirmIn.className = 'rh-colab__input';
      confirmIn.placeholder = zh ? '再输入一次新密码' : 'Repeat new password';
      confirmIn.value = credConfirmInput;
      confirmIn.addEventListener('input', () => { credConfirmInput = confirmIn.value; });
      confirmField.append(confirmIn);

      const formActions = el('div', 'rh-colab__actions');
      formActions.append(
        createButton({
          label: credSaving
            ? (zh ? '保存中…' : 'Saving…')
            : (zh ? '保存账号密码' : 'Save Credentials'),
          variant: 'primary',
          size: 'sm',
          disabled: credSaving,
          onClick: () => { void handleSaveOwnerCredentials(); },
        }),
        createButton({
          label: zh ? '取消' : 'Cancel',
          variant: 'ghost',
          size: 'sm',
          disabled: credSaving,
          onClick: () => {
            credFormOpen = false;
            credError = '';
            render();
          },
        }),
      );
      sec.append(emailField, pwField, confirmField, formActions);
    }

    return sec;
  }

  function renderLanQrPanel(st: RemoteAccessStatus): HTMLElement {
    const wrap = el('div', 'rh-remote__lan-panel');
    if (!st.lan) {
      wrap.append(el('p', 'devices-muted', t('devicesPage.remote.lanUnavailableHint')));
      return wrap;
    }
    const lan = st.lan;
    wrap.append(el('p', 'devices-muted', t('devicesPage.remote.lanConnectHint')));

    const urlRow = el('div', 'rh-colab__copy-row');
    urlRow.append(
      el('code', 'rh-colab__uri', lan.url),
      createButton({
        label: t('devicesPage.wizard.copy'),
        variant: 'ghost',
        size: 'sm',
        onClick: () => copyWithToast(lan.url),
      }),
    );
    wrap.append(urlRow);

    const qrPanel = el('div', 'rh-remote__qr-panel');
    const qrSrc = latestLanMobileLink?.url === lan.url && latestLanMobileLink.login_qr
      ? latestLanMobileLink.login_qr
      : lan.web_qr;
    if (qrSrc) {
      const img = document.createElement('img');
      img.src = qrSrc;
      img.alt = t('devicesPage.remote.lanQrAlt');
      img.className = 'rh-remote__qr-img';
      qrPanel.append(img);
    }
    const meta = el('div', 'rh-remote__qr-meta');
    meta.append(
      el(
        'strong',
        '',
        latestLanMobileLink?.url === lan.url
          ? t('devicesPage.remote.scanToLoginTitle')
          : t('devicesPage.remote.lanDirectQrTitle'),
      ),
      el('p', 'devices-muted', t('devicesPage.remote.lanSameWifiNote')),
      createButton({
        label: t('devicesPage.remote.mintLanLoginQrBtn'),
        variant: 'primary',
        size: 'sm',
        disabled: busy,
        onClick: () => { void handleMintMobileLink(false, lan.url); },
      }),
    );
    if (latestLanMobileLink?.url === lan.url && latestLanMobileLink.login_url) {
      meta.append(createButton({
        label: t('devicesPage.remote.copyLoginLink'),
        variant: 'secondary',
        size: 'sm',
        onClick: () => copyWithToast(latestLanMobileLink!.login_url),
      }));
    }
    qrPanel.append(meta);
    wrap.append(qrPanel);
    return wrap;
  }

  function renderMobileConnect(st: RemoteAccessStatus): HTMLElement | null {
    const publicUrl = isTailscaleServeError(st.runtime) ? null : (st.connect?.url || st.runtime.public_url);
    if (!publicUrl && !st.lan && !lanQrFocused) return null;
    const zh = isZhUi();

    const section = el('div', 'rh-colab__step rh-remote__qr-card');
    section.append(
      el('strong', '', t('devicesPage.remote.mobileConnectTitle')),
      el('p', 'rh-colab__lead', publicUrl
        ? t('devicesPage.remote.mobileConnectLead')
        : t('devicesPage.remote.lanOnlyLead')),
    );

    if (publicUrl) {
      // Primary one-click passwordless actions directly above the bare public URL.
      const primaryActions = el('div', 'rh-colab__actions');
      const reuseExisting = Boolean(
        latestMobileLink?.login_url && latestMobileLink.url === publicUrl,
      );
      primaryActions.append(
        createButton({
          label: zh
            ? '复制免密登录链接（推荐，打开即进）'
            : 'Copy Passwordless Login Link (Recommended)',
          variant: 'primary',
          size: 'sm',
          disabled: busy,
          onClick: () => {
            if (reuseExisting && latestMobileLink?.login_url) {
              copyWithToast(latestMobileLink.login_url);
            } else {
              void handleMintMobileLink(true);
            }
          },
        }),
        createButton({
          label: zh ? '扫码免密登录' : 'Show Passwordless QR',
          variant: 'secondary',
          size: 'sm',
          disabled: busy,
          onClick: () => {
            qrTab = 'browser';
            if (!reuseExisting) {
              void handleMintMobileLink(false);
            } else {
              render();
            }
          },
        }),
      );
      section.append(primaryActions);

      const urlRow = el('div', 'rh-colab__copy-row');
      const bareCode = el('code', 'rh-colab__uri', publicUrl);
      bareCode.title = zh
        ? '直接打开裸公网地址需要输入 ToFu 账号密码；推荐优先使用上方免密登录链接'
        : 'Opening the bare public URL asks for your ToFu password; prefer the passwordless link above';
      const bareCopyBtn = createButton({
        label: t('devicesPage.wizard.copy'),
        variant: 'ghost',
        size: 'sm',
        onClick: () => copyWithToast(publicUrl),
      });
      bareCopyBtn.title = zh
        ? '裸链接需账号密码登录；免密请点上方「复制免密登录链接」'
        : 'Bare URL requires ToFu account password; use the passwordless link button above for 1-click sign-in';
      urlRow.append(bareCode, bareCopyBtn);
      section.append(
        urlRow,
        el(
          'p',
          'devices-muted',
          zh
            ? '说明：直接访问上方裸地址需要输入下方配置的 ToFu 账号密码；使用「复制免密登录链接」或「扫码免密登录」可直接免密进入。'
            : 'Note: Visiting the bare URL above prompts for your ToFu email & password. Use the passwordless link or QR code to enter directly.',
        ),
      );
    }

    const appTarget = (publicUrl && st.connect) || st.lan;
    const activeTab = qrTab === 'app' && appTarget ? 'app'
      : !publicUrl || (qrTab === 'lan' && st.lan) ? 'lan' : 'browser';
    const tabs = el('div', 'rh-colab__mode-tabs');
    if (publicUrl) {
      tabs.append(
        createButton({
          label: t('devicesPage.remote.tabBrowserQr'),
          variant: activeTab === 'browser' ? 'primary' : 'ghost',
          size: 'sm',
          onClick: () => { qrTab = 'browser'; render(); },
        }),
      );
    }
    if (st.lan || lanQrFocused) {
      tabs.append(
        createButton({
          label: t('devicesPage.remote.tabLanQr'),
          variant: activeTab === 'lan' ? 'primary' : 'ghost',
          size: 'sm',
          onClick: () => { qrTab = 'lan'; render(); },
        }),
      );
    }
    if (appTarget) tabs.append(createButton({
      label: t('devicesPage.remote.tabAppQr'),
      variant: activeTab === 'app' ? 'primary' : 'ghost',
      size: 'sm',
      onClick: () => { void showAppQr(); },
    }));
    if (tabs.childElementCount > 0) section.append(tabs);

    if (activeTab === 'lan') {
      section.append(renderLanQrPanel(st));
    } else if (activeTab === 'browser') {
      const mintRow = el('div', 'rh-remote__mint-row');
      const labelIn = document.createElement('input');
      labelIn.className = 'rh-colab__input';
      labelIn.placeholder = t('devicesPage.remote.deviceLabelPlaceholder');
      labelIn.value = mobileLabelInput;
      labelIn.addEventListener('input', () => { mobileLabelInput = labelIn.value; });

      const ttlSelect = document.createElement('select');
      ttlSelect.className = 'rh-colab__input rh-remote__ttl';
      for (const days of [7, 30, 90]) {
        const opt = document.createElement('option');
        opt.value = String(days);
        opt.textContent = t('devicesPage.remote.ttlDays', { days: String(days) });
        opt.selected = mobileTtlDays === days;
        ttlSelect.append(opt);
      }
      ttlSelect.addEventListener('change', () => { mobileTtlDays = Number(ttlSelect.value) || 30; });

      mintRow.append(
        labelIn,
        ttlSelect,
        createButton({
          label: t('devicesPage.remote.mintMobileQrBtn'),
          variant: 'primary',
          size: 'sm',
          disabled: busy,
          onClick: () => { void handleMintMobileLink(); },
        }),
      );
      section.append(mintRow);

      if (latestMobileLink && latestMobileLink.url === publicUrl) {
        const qrPanel = el('div', 'rh-remote__qr-panel');
        if (latestMobileLink.login_qr) {
          const img = document.createElement('img');
          img.src = latestMobileLink.login_qr;
          img.alt = t('devicesPage.remote.mobileQrAlt');
          img.className = 'rh-remote__qr-img';
          qrPanel.append(img);
        }
        const meta = el('div', 'rh-remote__qr-meta');
        meta.append(
          el('strong', '', t('devicesPage.remote.scanToLoginTitle')),
          el('p', 'devices-muted', t('devicesPage.remote.scanToLoginHint')),
          createButton({
            label: t('devicesPage.remote.copyLoginLink'),
            variant: 'secondary',
            size: 'sm',
            onClick: () => copyWithToast(latestMobileLink!.login_url),
          }),
        );
        qrPanel.append(meta);
        section.append(qrPanel);
      } else if (st.connect?.web_qr) {
        const img = document.createElement('img');
        img.src = st.connect.web_qr;
        img.alt = t('devicesPage.remote.mobileQrAlt');
        img.className = 'rh-remote__qr-img';
        section.append(img);
      }
    } else if (appTarget) {
      const qrPanel = el('div', 'rh-remote__qr-panel');
      if (appTarget.app_qr) {
        const img = document.createElement('img');
        img.src = appTarget.app_qr;
        img.alt = t('devicesPage.remote.appQrAlt');
        img.className = 'rh-remote__qr-img';
        qrPanel.append(img);
      }
      const meta = el('div', 'rh-remote__qr-meta');
      meta.append(
        el('strong', '', t('devicesPage.remote.androidAppTitle')),
        el('p', 'devices-muted', t('devicesPage.remote.androidAppHint')),
        el('code', 'rh-colab__uri', appTarget.url),
        createButton({
          label: t('devicesPage.remote.copyDeepLink'),
          variant: 'secondary',
          size: 'sm',
          onClick: () => copyWithToast(appTarget.deep_link),
        }),
      );
      if (androidUrl) {
        const apkLink = document.createElement('a');
        apkLink.href = androidUrl;
        apkLink.target = '_blank';
        apkLink.rel = 'noopener noreferrer';
        apkLink.className = 'rh-colab__ext-link';
        apkLink.textContent = t('devicesPage.remote.openAndroidApkPage');
        meta.append(apkLink);
      } else if (androidUrl === '') {
        meta.append(el('p', 'devices-muted', t('devicesPage.remote.noApk')));
      }
      qrPanel.append(meta);
      section.append(qrPanel);
    }

    return section;
  }

  function renderTokens(st: RemoteAccessStatus): HTMLElement | null {
    if (!st.mobile_tokens.length) return null;
    const sec = el('div', 'rh-colab__section');
    sec.append(el('h3', 'rh-colab__section-title', t('devicesPage.remote.activeTokensTitle')));
    const list = el('div', 'rh-colab__runtime-list');
    for (const tok of st.mobile_tokens) {
      const row = el('div', 'rh-colab__runtime-row');
      const info = el('div', 'rh-colab__runtime-info');
      info.append(
        el('strong', '', tok.name || tok.prefix),
        el('span', 'devices-muted', tok.prefix),
      );
      row.append(
        info,
        createButton({
          label: t('devicesPage.remote.revokeToken'),
          variant: 'danger',
          size: 'sm',
          disabled: busy,
          onClick: async () => {
            if (!client.revokeApiKey) return;
            busy = true;
            try {
              await client.revokeApiKey(tok.id);
              toast(t('devicesPage.remote.revokedToast'), { variant: 'info' });
              await load(false);
            } catch (err) {
              error = err instanceof Error ? err.message : String(err);
            } finally {
              busy = false;
              if (!controller.signal.aborted) render();
            }
          },
        }),
      );
      list.append(row);
    }
    sec.append(list);
    return sec;
  }

  function render(): void {
    body.replaceChildren();
    if (error) {
      body.append(createAlert({ variant: 'error', title: error }).el);
      if (options?.openNetworkSettings) {
        const errActions = el('div', 'rh-colab__actions');
        errActions.append(createButton({
          label: t('devicesPage.hub.openProxySettings'),
          variant: 'secondary',
          size: 'sm',
          onClick: () => options.openNetworkSettings?.(),
        }));
        body.append(errActions);
      }
    }
    if (infoNotice) body.append(createAlert({ variant: 'info', title: infoNotice }).el);
    if (loading && !status) {
      const spin = el('div', 'devices-loading ui-row');
      spin.append(createSpinner({ size: 'sm', label: t('devicesPage.loading') }), el('span', '', t('devicesPage.loading')));
      body.append(spin);
      return;
    }
    if (!status) return;

    // 1. Unified Hero Status Bar & Two-Step Progress Strip
    body.append(renderHeroStatusCard(status));

    // 2. Interactive Tailscale Auth QR / Cloudflare 429 Recovery / Runtime Error
    const authCard = renderTailscaleAuthQrCard(status);
    if (authCard) body.append(authCard);

    const rateLimitCard = renderRateLimitCard(status);
    if (rateLimitCard) {
      body.append(rateLimitCard);
    } else if (status.runtime.state === 'error' && !error) {
      if (isTailscaleServeError(status.runtime)) {
        body.append(renderTailscaleServeErrorCard(status.runtime));
      } else {
        body.append(
          createAlert({
            variant: 'error',
            title: status.runtime.last_error || t('devicesPage.remote.tunnelErrorFallback'),
          }).el,
        );
      }
    }

    const mobileCard = renderMobileConnect(status);

    // A LAN connection needs no tunnel configuration.
    if (mobileCard) body.append(mobileCard);

    // Step 1: Server Tunnel Provider selector & configuration
    const step1Section = el('section', 'rh-remote__section-group');
    step1Section.append(el('h3', 'rh-colab__section-title', t('devicesPage.remote.step1Title')));
    const providerBar = el('div', 'rh-colab__spec-pills');
    for (const p of PROVIDERS) {
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = provider === p.id ? 'rh-colab__spec-pill rh-colab__spec-pill--active' : 'rh-colab__spec-pill';
      btn.textContent = t(p.labelKey);
      btn.addEventListener('click', () => { provider = p.id; render(); });
      providerBar.append(btn);
    }
    step1Section.append(providerBar, renderProviderBody(status));
    body.append(step1Section);

    // Public-access owner credentials status & inline password set/reset panel.
    body.append(renderOwnerCredentials(status));

    const tokenList = renderTokens(status);
    if (tokenList) body.append(tokenList);

    // Secondary collapsed log drawer (never dumped across the main console).
    if (status.runtime.recent_logs?.length) {
      const det = document.createElement('details');
      det.className = 'devices-drawer__tech rh-remote__logs-drawer';
      const sum = document.createElement('summary');
      sum.className = 'ui-disclosure';
      sum.classList.add('devices-drawer__tech-summary');
      sum.textContent = t('devicesPage.remote.logsTitle');
      const pre = document.createElement('pre');
      pre.className = 'rh-gdrive__preview-code';
      pre.textContent = status.runtime.recent_logs.join('\n');
      det.append(sum, pre);
      body.append(det);
    }
  }

  void load(true);
  void dialog.open().then(() => {
    clearPoll();
    controller.abort();
    closed();
  });
  return () => {
    clearPoll();
    controller.abort();
    dialog.close();
  };
}
