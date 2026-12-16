/** Live Public Tunnel, One-Click Magic Login Link & Owner Credentials summary
 * card inside Settings → Network.
 *
 * Reuses the shared Devices/Resources live store for the active public URL,
 * surfaces the authenticated owner's public-access email + inline password
 * set/reset form, and promotes a 1-click passwordless Magic Login Link as the
 * primary copy action when a public tunnel is live.
 */
import { request } from '../../api/transport';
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

function isZhUi(doc: Document = document): boolean {
  const docLang = doc.documentElement?.lang || '';
  const navLang = typeof navigator !== 'undefined' ? (navigator.language || '') : '';
  return (docLang || navLang || 'zh').toLowerCase().startsWith('zh');
}

function copyText(text: string): Promise<void> {
  if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
    return navigator.clipboard.writeText(text).then(
      () => { toast(t('devicesPage.wizard.copied'), { variant: 'success' }); },
      () => { toast(text, { variant: 'info' }); },
    );
  }
  toast(text, { variant: 'info' });
  return Promise.resolve();
}

export function syncNetworkRemoteAccessCard(
  snapshot: DevicesSnapshot,
  doc: Document = document,
): void {
  const card = doc.getElementById('settingsNetworkRemoteAccessCard');
  if (!card) return;
  const zh = isZhUi(doc);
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
      urlCode.title = zh
        ? '裸公网地址需要输入 ToFu 账号密码登录；推荐优先使用上方免密登录链接'
        : 'Bare public URL requires your ToFu email & password; use the passwordless link above instead';
      urlRow.hidden = false;
    } else {
      urlCode.textContent = '';
      urlRow.hidden = true;
    }
  }

  const magicBtn = doc.getElementById('settingsNetworkRemoteMagicBtn');
  if (magicBtn && !magicBtn.hasAttribute('data-busy')) {
    magicBtn.textContent = zh
      ? '复制免密登录链接（推荐，打开即进）'
      : 'Copy Passwordless Login Link (Recommended)';
  }
  const qrBtn = doc.getElementById('settingsNetworkRemoteQrBtn');
  if (qrBtn) {
    qrBtn.textContent = zh ? '扫码免密登录' : 'Scan QR to Sign In';
  }
  const bareCopyBtn = doc.getElementById('settingsNetworkRemoteCopyBtn');
  if (bareCopyBtn) {
    bareCopyBtn.title = zh
      ? '裸公网地址需要输入 ToFu 账号密码登录'
      : 'Bare URL prompts for your ToFu account password';
  }
  const bareHint = doc.getElementById('settingsNetworkRemoteBareHint');
  if (bareHint) {
    bareHint.textContent = zh
      ? '提示：直接打开上方公网地址需要输入账号密码；点「复制免密登录链接」或「扫码免密登录」可直接免密进入。'
      : 'Note: Opening the bare public URL asks for your ToFu email & password. Use the passwordless link or QR code above for instant sign-in.';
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
  const zh = isZhUi(doc);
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
    titleEl.textContent = zh ? '公网访问账号与密码' : 'Public Access Account & Password';
  }
  if (hintEl) {
    hintEl.textContent = zh
      ? '本地 localhost 默认免密；通过 Cloudflare 等公网地址访问时需使用此账号密码，或直接用上方「免密登录链接 / 扫码」进入。'
      : 'Local localhost access signs in automatically. Public tunnel links require this email & password unless you open a passwordless login link or QR code.';
  }
  if (emailInput) {
    emailInput.placeholder = zh ? '登录邮箱（如 you@example.com）' : 'Account email (e.g. you@example.com)';
    if (auth?.owner_email && !emailInput.value.trim()) {
      emailInput.value = auth.owner_email;
    }
  }
  if (passwordInput) {
    passwordInput.placeholder = zh ? '新密码（至少 8 位）' : 'New password (at least 8 chars)';
  }
  if (confirmInput) {
    confirmInput.placeholder = zh ? '再次确认新密码' : 'Confirm new password';
  }
  if (saveBtn && !saveBtn.hasAttribute('data-busy')) {
    saveBtn.textContent = zh ? '保存登录凭据' : 'Save Credentials';
  }
  if (cancelBtn) {
    cancelBtn.textContent = zh ? '取消' : 'Cancel';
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
        ? (zh ? '无法读取公网登录账号状态，你仍可点击右侧直接设置或重置账号密码。' : 'Could not check public login account status. You can still set or reset credentials on the right.')
        : (zh ? '正在检查当前公网登录账号状态…' : 'Checking public login account status…');
    } else if (invalid) {
      summaryEl.textContent = zh
        ? '公网登录凭据文件异常，请点击右侧按钮重新设置账号密码。'
        : 'Owner login credentials file is damaged. Reset your email and password on the right.';
    } else if (configured) {
      if (email) {
        const prefix = doc.createTextNode(zh ? '公网登录账号：' : 'Public login account: ');
        const code = doc.createElement('code');
        code.textContent = email;
        const suffix = doc.createTextNode(zh ? '（已设置密码）' : ' (password configured)');
        summaryEl.append(prefix, code, suffix);
      } else {
        summaryEl.textContent = zh
          ? '已设置公网登录密码（点击右侧可直接重置邮箱与密码）'
          : 'Public login password is configured (click to update or reset)';
      }
    } else {
      summaryEl.textContent = zh
        ? '尚未设置公网登录账号密码（本地免密，公网访问必须登录）'
        : 'No public login email/password configured yet (local access is open; public tunnels require sign-in)';
    }
  }

  if (toggleBtn) {
    const formOpen = Boolean(form && !form.hidden);
    if (formOpen) {
      toggleBtn.textContent = zh ? '收起表单' : 'Hide Form';
    } else if (configured || invalid) {
      toggleBtn.textContent = zh ? '修改/重置密码' : 'Change / Reset Password';
    } else {
      toggleBtn.textContent = zh ? '立即设置账号密码' : 'Set Account & Password';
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
  const zh = isZhUi(doc);
  const magicBtn = doc.getElementById('settingsNetworkRemoteMagicBtn') as HTMLButtonElement | null;
  if (magicBtn) {
    magicBtn.disabled = true;
    magicBtn.setAttribute('data-busy', '1');
    magicBtn.textContent = zh ? '正在生成免密登录链接…' : 'Generating passwordless link…';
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
      await copyText(res.login_url);
      toast(
        zh ? '已复制免密登录链接，直接粘贴到浏览器即可免密进入' : 'Passwordless login link copied — open directly with zero password prompt',
        { variant: 'success' },
      );
    }
    return res;
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    toast(msg || (zh ? '生成免密登录链接失败' : 'Failed to generate passwordless login link'), {
      variant: 'error',
    });
    return null;
  } finally {
    if (magicBtn) {
      magicBtn.disabled = false;
      magicBtn.removeAttribute('data-busy');
      magicBtn.textContent = zh
        ? '复制免密登录链接（推荐，打开即进）'
        : 'Copy Passwordless Login Link (Recommended)';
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
    const zh = isZhUi(doc);
    const emailInput = doc.getElementById('settingsNetworkOwnerEmail') as HTMLInputElement | null;
    const passwordInput = doc.getElementById('settingsNetworkOwnerPassword') as HTMLInputElement | null;
    const confirmInput = doc.getElementById('settingsNetworkOwnerConfirm') as HTMLInputElement | null;
    const saveBtn = doc.getElementById('settingsNetworkOwnerAuthSaveBtn') as HTMLButtonElement | null;

    const email = (emailInput?.value || '').trim();
    const password = passwordInput?.value || '';
    const confirm = confirmInput?.value || '';

    if (!email || !/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(email)) {
      if (msgEl) msgEl.textContent = zh ? '请输入有效的邮箱地址' : 'Enter a valid email address';
      return;
    }
    if (password.length < 8) {
      if (msgEl) msgEl.textContent = zh ? '密码至少需要 8 个字符' : 'Password must be at least 8 characters';
      return;
    }
    if (password !== confirm) {
      if (msgEl) msgEl.textContent = zh ? '两次输入的密码不一致' : 'Passwords do not match';
      return;
    }
    if (msgEl) msgEl.textContent = '';
    if (saveBtn) {
      saveBtn.disabled = true;
      saveBtn.setAttribute('data-busy', '1');
      saveBtn.textContent = zh ? '保存中…' : 'Saving…';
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
          zh
            ? `公网登录账号已更新：${cachedOwnerAuth.owner_email}`
            : `Public login credentials updated for ${cachedOwnerAuth.owner_email}`,
          { variant: 'success' },
        );
      })
      .catch((err: unknown) => {
        const detail = err instanceof Error ? err.message : String(err);
        if (msgEl) msgEl.textContent = detail || (zh ? '保存失败' : 'Failed to save credentials');
      })
      .finally(() => {
        if (saveBtn) {
          saveBtn.disabled = false;
          saveBtn.removeAttribute('data-busy');
          saveBtn.textContent = zh ? '保存登录凭据' : 'Save Credentials';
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
