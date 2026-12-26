/** Live Public Tunnel, One-Click Magic Login Link & Owner Credentials summary
 * card inside Settings → Network.
 *
 * Reuses the shared Devices/Resources live store for the active public URL,
 * surfaces the authenticated owner's public-access email + inline password
 * set/reset form, and promotes a 1-click passwordless Magic Login Link as the
 * primary copy action when a public tunnel is live.
 */
import { request } from '../../api/transport';
import { copyTextToClipboard } from '../../core/clipboard';
import { t } from '../../i18n';
import { toast } from '../../ui';
import { isValidHubSnapshot } from '../devices/hub-model';
import type { DevicesSnapshot } from '../devices/live';
import type { MobileLinkResult } from '../devices/remote_access';
import { getDevicesStore } from '../devices/shell';

export interface OwnerAuthSummary {
  mode?: string;
  owner_email?: string | null;
  owner_password_configured?: boolean;
  owner_password_invalid?: boolean;
  owner_setup_available?: boolean;
  owner_credentials_manageable?: boolean;
}

const wiredCards = new WeakSet<HTMLElement>();
let cachedOwnerAuth: OwnerAuthSummary | null = null;
let ownerAuthLoaded = false;
let ownerAuthError = false;

export function resetNetworkOwnerAuthCacheForTest(): void {
  cachedOwnerAuth = null;
  ownerAuthLoaded = false;
  ownerAuthError = false;
}

async function copyText(text: string): Promise<boolean> {
  if (await copyTextToClipboard(text)) {
    toast(t('devicesPage.wizard.copied'), { variant: 'success' });
    return true;
  }
  toast(t('convLifecycle.copyFailed'), { variant: 'warning' });
  return false;
}

export function syncNetworkRemoteAccessCard(
  snapshot: DevicesSnapshot,
  doc: Document = document,
): void {
  const card = doc.getElementById('settingsNetworkRemoteAccessCard');
  if (!card) return;
  const rawHub = snapshot.sources?.hub?.state === 'ok' ? snapshot.sources.hub.value : null;
  const serverHub = isValidHubSnapshot(rawHub) ? rawHub : null;
  const active = Boolean(serverHub?.summary.highlights.remote_access_active);
  const url = serverHub?.summary.highlights.remote_access_url?.trim() || '';

  card.dataset.active = active ? 'true' : 'false';

  const statusEl = doc.getElementById('settingsNetworkRemoteStatus');
  if (statusEl) {
    statusEl.textContent = active
      ? t('devicesPage.remote.liveBannerTitle')
      : t('devicesPage.remote.introLead');
  }

  const urlRow = doc.getElementById('settingsNetworkRemoteUrlRow');
  const urlCode = doc.getElementById('settingsNetworkRemoteUrl');
  if (urlRow && urlCode) {
    if (active && url) {
      urlCode.textContent = url;
      urlCode.title = t('settings.networkRemote.bareUrlTitle');
      urlRow.hidden = false;
    } else {
      urlCode.textContent = '';
      urlRow.hidden = true;
    }
  }

  const magicBtn = doc.getElementById('settingsNetworkRemoteMagicBtn');
  if (magicBtn && !magicBtn.hasAttribute('data-busy')) {
    magicBtn.textContent = t('settings.networkRemote.magicBtn');
  }
  const qrBtn = doc.getElementById('settingsNetworkRemoteQrBtn');
  if (qrBtn) {
    qrBtn.textContent = t('settings.networkRemote.qrBtn');
  }
  const bareCopyBtn = doc.getElementById('settingsNetworkRemoteCopyBtn');
  if (bareCopyBtn) {
    bareCopyBtn.title = t('settings.networkRemote.bareCopyTitle');
  }
  const bareHint = doc.getElementById('settingsNetworkRemoteBareHint');
  if (bareHint) {
    bareHint.textContent = t('settings.networkRemote.bareHint');
  }

  const openBtn = doc.getElementById('settingsNetworkRemoteOpenBtn');
  if (openBtn) {
    openBtn.textContent = active
      ? t('devicesPage.hub.mobileConnectLive')
      : t('devicesPage.hub.mobileConnectBtn');
  }
}

export function syncNetworkOwnerAuthCard(
  auth: OwnerAuthSummary | null,
  doc: Document = document,
): void {
  const card = doc.getElementById('settingsNetworkOwnerAuthCard');
  if (!card) return;
  const titleEl = doc.getElementById('settingsNetworkOwnerAuthTitle');
  const summaryEl = doc.getElementById('settingsNetworkOwnerAuthSummary');
  const hintEl = doc.getElementById('settingsNetworkOwnerAuthHint');
  const toggleBtn = doc.getElementById('settingsNetworkOwnerAuthToggleBtn');
  const form = doc.getElementById('settingsNetworkOwnerAuthForm');
  const emailInput = doc.getElementById('settingsNetworkOwnerEmail') as HTMLInputElement | null;
  const passwordInput = doc.getElementById('settingsNetworkOwnerPassword') as HTMLInputElement | null;
  const confirmInput = doc.getElementById('settingsNetworkOwnerConfirm') as HTMLInputElement | null;
  const saveBtn = doc.getElementById('settingsNetworkOwnerAuthSaveBtn');
  const cancelBtn = doc.getElementById('settingsNetworkOwnerAuthCancelBtn');

  if (titleEl) {
    titleEl.textContent = t('settings.networkRemote.ownerAuthTitle');
  }
  if (hintEl) {
    hintEl.textContent = t('settings.networkRemote.ownerAuthHint');
  }
  if (emailInput) {
    emailInput.placeholder = t('settings.networkRemote.emailPlaceholder');
    if (auth?.owner_email && !emailInput.value.trim()) {
      emailInput.value = auth.owner_email;
    }
  }
  if (passwordInput) {
    passwordInput.placeholder = t('settings.networkRemote.passwordPlaceholder');
  }
  if (confirmInput) {
    confirmInput.placeholder = t('settings.networkRemote.confirmPlaceholder');
  }
  if (saveBtn && !saveBtn.hasAttribute('data-busy')) {
    saveBtn.textContent = t('settings.networkRemote.saveBtn');
  }
  if (cancelBtn) {
    cancelBtn.textContent = t('settings.cancel');
  }

  const configured = auth?.owner_password_configured === true;
  const invalid = auth?.owner_password_invalid === true;
  const email = (auth?.owner_email || '').trim();
  card.dataset.configured = configured && !invalid ? 'true' : 'false';
  card.dataset.authState = !auth
    ? (ownerAuthError ? 'error' : 'loading')
    : invalid ? 'invalid' : configured ? 'configured' : 'unconfigured';

  if (summaryEl) {
    summaryEl.replaceChildren();
    if (!auth) {
      summaryEl.textContent = ownerAuthError
        ? t('settings.networkRemote.statusError')
        : t('settings.networkRemote.statusChecking');
    } else if (invalid) {
      summaryEl.textContent = t('settings.networkRemote.statusInvalid');
    } else if (configured) {
      if (email) {
        const prefix = doc.createTextNode(t('settings.networkRemote.statusConfiguredPrefix'));
        const code = doc.createElement('code');
        code.textContent = email;
        const suffix = doc.createTextNode(t('settings.networkRemote.statusConfiguredSuffix'));
        summaryEl.append(prefix, code, suffix);
      } else {
        summaryEl.textContent = t('settings.networkRemote.statusConfiguredNoEmail');
      }
    } else {
      summaryEl.textContent = t('settings.networkRemote.statusUnconfigured');
    }
  }

  if (toggleBtn) {
    const formOpen = Boolean(form && !form.hidden);
    if (formOpen) {
      toggleBtn.textContent = t('settings.networkRemote.hideForm');
    } else if (configured || invalid) {
      toggleBtn.textContent = t('settings.networkRemote.changePassword');
    } else {
      toggleBtn.textContent = t('settings.networkRemote.setCredentials');
    }
  }
}

export async function loadNetworkOwnerAuth(doc: Document = document): Promise<OwnerAuthSummary | null> {
  try {
    const data = await request<OwnerAuthSummary>('/api/v4/auth/mode', {
      method: 'GET',
      onError: 'throw',
    });
    cachedOwnerAuth = data || {};
    ownerAuthLoaded = true;
    ownerAuthError = false;
    syncNetworkOwnerAuthCard(cachedOwnerAuth, doc);
    return cachedOwnerAuth;
  } catch {
    ownerAuthLoaded = true;
    ownerAuthError = true;
    syncNetworkOwnerAuthCard(cachedOwnerAuth, doc);
    return null;
  }
}

export async function mintAndCopyMagicLoginLink(
  url: string,
  doc: Document = document,
): Promise<MobileLinkResult | null> {
  const magicBtn = doc.getElementById('settingsNetworkRemoteMagicBtn') as HTMLButtonElement | null;
  if (magicBtn) {
    magicBtn.disabled = true;
    magicBtn.setAttribute('data-busy', '1');
    magicBtn.textContent = t('settings.networkRemote.magicBtnBusy');
  }
  try {
    const res = await request<MobileLinkResult>('/api/v4/resources/remote-access/mobile-link', {
      method: 'POST',
      json: {
        label: 'Quick Login Link',
        ttl_days: 30,
        ...(url ? { url } : {}),
      },
      onError: 'throw',
    });
    if (res?.login_url) {
      if (await copyTextToClipboard(res.login_url)) {
        toast(t('settings.networkRemote.magicCopied'), { variant: 'success' });
      } else {
        toast(t('convLifecycle.copyFailed'), { variant: 'warning' });
      }
    }
    return res;
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    toast(msg || t('settings.networkRemote.magicFailed'), {
      variant: 'error',
    });
    return null;
  } finally {
    if (magicBtn) {
      magicBtn.disabled = false;
      magicBtn.removeAttribute('data-busy');
      magicBtn.textContent = t('settings.networkRemote.magicBtn');
    }
  }
}

export function mountNetworkRemoteAccessCard(doc: Document = document): void {
  const card = doc.getElementById('settingsNetworkRemoteAccessCard');
  if (!card || wiredCards.has(card)) return;
  wiredCards.add(card);

  const magicBtn = doc.getElementById('settingsNetworkRemoteMagicBtn');
  magicBtn?.addEventListener('click', () => {
    const url = doc.getElementById('settingsNetworkRemoteUrl')?.textContent?.trim() || '';
    void mintAndCopyMagicLoginLink(url, doc);
  });

  const copyBtn = doc.getElementById('settingsNetworkRemoteCopyBtn');
  copyBtn?.addEventListener('click', () => {
    const url = doc.getElementById('settingsNetworkRemoteUrl')?.textContent?.trim();
    if (!url) return;
    void copyText(url);
  });

  const toggleBtn = doc.getElementById('settingsNetworkOwnerAuthToggleBtn');
  const cancelBtn = doc.getElementById('settingsNetworkOwnerAuthCancelBtn');
  const form = doc.getElementById('settingsNetworkOwnerAuthForm') as HTMLFormElement | null;
  const msgEl = doc.getElementById('settingsNetworkOwnerAuthMsg');

  const setFormVisible = (visible: boolean) => {
    if (!form) return;
    form.hidden = !visible;
    if (msgEl) msgEl.textContent = '';
    if (visible) {
      const emailInput = doc.getElementById('settingsNetworkOwnerEmail') as HTMLInputElement | null;
      if (emailInput && cachedOwnerAuth?.owner_email && !emailInput.value.trim()) {
        emailInput.value = cachedOwnerAuth.owner_email;
      }
      emailInput?.focus();
    }
    syncNetworkOwnerAuthCard(cachedOwnerAuth, doc);
  };

  toggleBtn?.addEventListener('click', () => {
    if (!form) return;
    setFormVisible(form.hidden);
  });
  cancelBtn?.addEventListener('click', () => {
    setFormVisible(false);
  });

  form?.addEventListener('submit', (event) => {
    event.preventDefault();
    const emailInput = doc.getElementById('settingsNetworkOwnerEmail') as HTMLInputElement | null;
    const passwordInput = doc.getElementById('settingsNetworkOwnerPassword') as HTMLInputElement | null;
    const confirmInput = doc.getElementById('settingsNetworkOwnerConfirm') as HTMLInputElement | null;
    const saveBtn = doc.getElementById('settingsNetworkOwnerAuthSaveBtn') as HTMLButtonElement | null;

    const email = (emailInput?.value || '').trim();
    const password = passwordInput?.value || '';
    const confirm = confirmInput?.value || '';

    if (!email || !/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(email)) {
      if (msgEl) msgEl.textContent = t('settings.networkRemote.invalidEmail');
      return;
    }
    if (password.length < 8) {
      if (msgEl) msgEl.textContent = t('settings.networkRemote.passwordTooShort');
      return;
    }
    if (password !== confirm) {
      if (msgEl) msgEl.textContent = t('settings.networkRemote.passwordMismatch');
      return;
    }
    if (msgEl) msgEl.textContent = '';
    if (saveBtn) {
      saveBtn.disabled = true;
      saveBtn.setAttribute('data-busy', '1');
      saveBtn.textContent = t('settings.networkRemote.savingBtn');
    }

    void request<OwnerAuthSummary>('/api/v4/auth/owner-credentials', {
      method: 'POST',
      json: { email, password },
      onError: 'throw',
    })
      .then((res) => {
        cachedOwnerAuth = {
          ...(cachedOwnerAuth || {}),
          owner_email: res?.owner_email || email.toLowerCase(),
          owner_password_configured: true,
          owner_password_invalid: false,
          owner_setup_available: false,
        };
        if (passwordInput) passwordInput.value = '';
        if (confirmInput) confirmInput.value = '';
        setFormVisible(false);
        toast(
          t('settings.networkRemote.credentialsUpdated', {
            email: cachedOwnerAuth.owner_email || email,
          }),
          { variant: 'success' },
        );
      })
      .catch((err: unknown) => {
        const detail = err instanceof Error ? err.message : String(err);
        if (msgEl) msgEl.textContent = detail || t('settings.networkRemote.saveFailed');
      })
      .finally(() => {
        if (saveBtn) {
          saveBtn.disabled = false;
          saveBtn.removeAttribute('data-busy');
          saveBtn.textContent = t('settings.networkRemote.saveBtn');
        }
      });
  });

  const store = getDevicesStore();
  store.subscribe((snapshot) => syncNetworkRemoteAccessCard(snapshot, doc));
  if (doc.getElementById('settingsNetworkOwnerAuthCard')) {
    syncNetworkOwnerAuthCard(cachedOwnerAuth, doc);
    if (!ownerAuthLoaded || ownerAuthError || doc !== document) {
      void loadNetworkOwnerAuth(doc);
    }
  }
  window.addEventListener('tofu:language-change', () => {
    syncNetworkRemoteAccessCard(store.snapshot(), doc);
    syncNetworkOwnerAuthCard(cachedOwnerAuth, doc);
  });
}

mountNetworkRemoteAccessCard();
