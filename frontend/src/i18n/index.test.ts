// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from 'vitest';

// The retained runtime is a static import of main.ts, so its first paint
// translates before main.ts calls ready(). Those lookups are premature, not
// missing keys; a key is missing only when a loaded catalog lacks it.
const catalog = { 'mobile.medium': '中', 'mobile.default': '默认' };
let release: () => void = () => {};

beforeEach(() => {
  vi.resetModules();
  localStorage.clear();
  document.getElementById('tofu-boot-config')?.remove();
  document.documentElement.lang = '';
  const arrived = new Promise<void>((resolve) => { release = resolve; });
  vi.stubGlobal('fetch', vi.fn(async () => {
    await arrived;
    return { ok: true, status: 200, json: async () => catalog };
  }));
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

const lookup = (translate: (key: never) => string, key: string) => translate(key as never);

function stubCatalogs(messages: Record<string, Record<string, string>>, gates: Record<string, Promise<void>> = {}) {
  const fetchMock = vi.fn(async (url: string, _init?: RequestInit) => {
    const language = Object.keys(messages).find((code) => url.includes(`/${code}.generated`));
    if (!language) throw new Error(`unexpected catalog URL ${url}`);
    await gates[language];
    return { ok: true, status: 200, json: async () => messages[language] };
  });
  vi.stubGlobal('fetch', fetchMock);
  return fetchMock;
}

it('verifies boot-time lookups against the catalog instead of reporting them missing', async () => {
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
  const i18n = await import('./index');

  expect(lookup(i18n.t, 'mobile.medium')).toBe('mobile.medium');
  expect(lookup(i18n.t, 'sidebar.notInCatalog')).toBe('sidebar.notInCatalog');
  expect(warn).not.toHaveBeenCalled();

  const ready = i18n.ready();
  release();
  await ready;

  expect(lookup(i18n.t, 'mobile.medium')).toBe('中');
  expect(warn.mock.calls).toEqual([['[i18n] missing zh:sidebar.notInCatalog']]);
});

it('reports a key absent from the loaded catalog once', async () => {
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
  const i18n = await import('./index');
  const ready = i18n.ready();
  release();
  await ready;

  expect(lookup(i18n.t, 'mobile.default')).toBe('默认');
  expect(lookup(i18n.t, 'toolbar.notInCatalog')).toBe('toolbar.notInCatalog');
  expect(lookup(i18n.t, 'toolbar.notInCatalog')).toBe('toolbar.notInCatalog');
  expect(warn.mock.calls).toEqual([['[i18n] missing zh:toolbar.notInCatalog']]);
});

it('boots a stored manifest language with its catalog and BCP 47 tag', async () => {
  localStorage.setItem('tofu_ui_lang', 'ja');
  const fetchMock = stubCatalogs({ ja: { 'mobile.medium': '中' } });
  const i18n = await import('./index');
  await i18n.ready();

  expect(i18n._i18nLang).toBe('ja');
  expect(String(fetchMock.mock.calls[0][0])).toContain('/ja.generated');
  expect(document.documentElement.lang).toBe('ja');
  expect(document.cookie).toContain('tofu_ui_lang=ja');
});

it('ignores an unknown stored language and follows the server hint, then the default', async () => {
  localStorage.setItem('tofu_ui_lang', 'xx');
  const hint = document.createElement('script');
  hint.id = 'tofu-boot-config';
  hint.type = 'application/json';
  hint.textContent = JSON.stringify({ uiLanguageHint: 'de' });
  document.body.appendChild(hint);
  let i18n = await import('./index');
  expect(i18n._i18nLang).toBe('de');

  hint.textContent = JSON.stringify({ uiLanguageHint: '../../etc' });
  vi.resetModules();
  i18n = await import('./index');
  expect(i18n._i18nLang).toBe('zh');
});

it('applies the latest picker choice when an earlier catalog arrives later', async () => {
  let releaseFrench: () => void = () => {};
  const french = new Promise<void>((resolve) => { releaseFrench = resolve; });
  stubCatalogs({ zh: {}, fr: { 'mobile.medium': 'Moyen' }, ru: { 'mobile.medium': 'Средний' } }, { fr: french });
  const i18n = await import('./index');
  await i18n.ready();

  const slow = i18n.setLanguage('fr');
  await i18n.setLanguage('ru');
  releaseFrench();
  await slow;

  expect(i18n._i18nLang).toBe('ru');
  expect(lookup(i18n.t, 'mobile.medium')).toBe('Средний');
  expect(document.documentElement.lang).toBe('ru');
  expect(localStorage.getItem('tofu_ui_lang')).toBe('ru');
});

it('retains only the active catalog and refetches a language after switching away', async () => {
  const fetchMock = stubCatalogs({ zh: { 'mobile.medium': '中' }, ko: { 'mobile.medium': '중간' } });
  const i18n = await import('./index');
  await i18n.ready();
  await i18n.setLanguage('ko');
  expect(lookup(i18n.t, 'mobile.medium')).toBe('중간');
  await i18n.setLanguage('zh');

  expect(lookup(i18n.t, 'mobile.medium')).toBe('中');
  expect(fetchMock.mock.calls.map(([url]) => String(url).match(/\/(\w+)\.generated/)?.[1]))
    .toEqual(['zh', 'ko', 'zh']);
});

it('rejects languages outside the manifest without changing the active one', async () => {
  const fetchMock = stubCatalogs({ zh: {} });
  const i18n = await import('./index');
  await i18n.ready();
  await i18n.setLanguage('pt');
  i18n._onLanguageChange('../en');
  i18n._onLanguageChange(42);
  await Promise.resolve();

  expect(i18n._i18nLang).toBe('zh');
  expect(fetchMock).toHaveBeenCalledTimes(1);
});

it('switches to every manifest language through the declarative picker receiver', async () => {
  const codes = ['zh', 'en', 'ja', 'ko', 'fr', 'de', 'ru'];
  stubCatalogs(Object.fromEntries(codes.map((code) => [code, { 'mobile.medium': code }])));
  const i18n = await import('./index');
  await i18n.ready();
  expect(i18n.UI_LANGUAGES.map((language) => language.code)).toEqual(codes);

  for (const language of i18n.UI_LANGUAGES) {
    i18n._onLanguageChange(language.code);
    await vi.waitFor(() => expect(i18n._i18nLang).toBe(language.code));
    expect(document.documentElement.lang).toBe(language.tag);
    expect(lookup(i18n.t, 'mobile.medium')).toBe(language.code);
  }
});

function mountLanguageSelect(): HTMLSelectElement {
  document.getElementById('settingLanguage')?.remove();
  const select = document.createElement('select');
  select.id = 'settingLanguage';
  document.body.appendChild(select);
  return select;
}

const optionTexts = (select: HTMLSelectElement) => [...select.options].map((option) => option.text);

it('renders the Settings language select from the manifest in the active language', async () => {
  const codes = ['zh', 'en', 'ja', 'ko', 'fr', 'de', 'ru'];
  stubCatalogs(Object.fromEntries(codes.map((code) => [code, {}])));
  const select = mountLanguageSelect();
  const i18n = await import('./index');
  await i18n.ready();

  expect([...select.options].map((option) => option.value)).toEqual(codes);
  expect(select.value).toBe('zh');
  // Every option leads with the endonym; the others add their Chinese name.
  expect(optionTexts(select)).toEqual([
    '中文', 'English — 英语', '日本語 — 日语', '한국어 — 韩语',
    'Français — 法语', 'Deutsch — 德语', 'Русский — 俄语',
  ]);

  await i18n.setLanguage('fr');
  expect(select.value).toBe('fr');
  expect(optionTexts(select)).toEqual([
    '中文 — Chinois', 'English — Anglais', '日本語 — Japonais', '한국어 — Coréen',
    'Français', 'Deutsch — Allemand', 'Русский — Russe',
  ]);
});

it('keeps the language options of an unchanged language in place', async () => {
  stubCatalogs({ zh: {} });
  const select = mountLanguageSelect();
  const i18n = await import('./index');
  await i18n.ready();
  const before = [...select.options];

  i18n._applyI18n();

  expect([...select.options]).toEqual(before);
  expect([...select.options].every((option, index) => option === before[index])).toBe(true);
});

it('fetches locale catalogs without force-cache so HTTP cache headers stay authoritative', async () => {
  const fetchMock = stubCatalogs({ zh: { 'mobile.medium': '中' } });
  const i18n = await import('./index');
  await i18n.ready();

  expect(fetchMock).toHaveBeenCalledTimes(1);
  const [, init] = fetchMock.mock.calls[0];
  expect(init).toEqual({ credentials: 'same-origin' });
  expect(init?.cache).not.toBe('force-cache');
});

it('recovers from a cached 404 or corrupt catalog body by retrying once with cache reload', async () => {
  const fetchMock = vi.fn()
    .mockResolvedValueOnce({ ok: false, status: 404, json: async () => { throw new Error('html'); } })
    .mockResolvedValueOnce({ ok: true, status: 200, json: async () => ({ 'mobile.medium': '中' }) });
  vi.stubGlobal('fetch', fetchMock);

  const i18n = await import('./index');
  await i18n.ready();

  expect(lookup(i18n.t, 'mobile.medium')).toBe('中');
  expect(fetchMock).toHaveBeenCalledTimes(2);
  expect(fetchMock.mock.calls[0][1]).toEqual({ credentials: 'same-origin' });
  expect(fetchMock.mock.calls[1][1]).toEqual({ cache: 'reload', credentials: 'same-origin' });

  const corruptFetch = vi.fn()
    .mockResolvedValueOnce({ ok: true, status: 200, json: async () => { throw new SyntaxError('Unexpected token <'); } })
    .mockResolvedValueOnce({ ok: true, status: 200, json: async () => ({ 'mobile.medium': 'Medium' }) });
  vi.stubGlobal('fetch', corruptFetch);

  await i18n.setLanguage('en');
  expect(lookup(i18n.t, 'mobile.medium')).toBe('Medium');
  expect(corruptFetch).toHaveBeenCalledTimes(2);
  expect(corruptFetch.mock.calls[1][1]).toEqual({ cache: 'reload', credentials: 'same-origin' });
});

it('rejects when both initial and reload fetches fail and allows a subsequent retry', async () => {
  const fetchMock = vi.fn()
    .mockResolvedValueOnce({ ok: false, status: 503, json: async () => ({}) })
    .mockResolvedValueOnce({ ok: false, status: 503, json: async () => ({}) })
    .mockResolvedValueOnce({ ok: true, status: 200, json: async () => ({ 'mobile.medium': '中' }) });
  vi.stubGlobal('fetch', fetchMock);

  const i18n = await import('./index');
  await expect(i18n.ready()).rejects.toThrow(/503/);
  await i18n.ready();

  expect(lookup(i18n.t, 'mobile.medium')).toBe('中');
  expect(fetchMock).toHaveBeenCalledTimes(3);
});

it('fetches only the lean core catalog on cold boot and lazy-loads domain chunks on demand', async () => {
  const fetchMock = vi.fn(async (url: string) => {
    const raw = String(url);
    if (raw.includes('/zh.generated.core')) {
      return { ok: true, status: 200, json: async () => ({ 'mobile.medium': '中' }) };
    }
    if (raw.includes('/zh.generated.settings')) {
      return { ok: true, status: 200, json: async () => ({ 'settings.theme': '主题' }) };
    }
    if (raw.includes('/en.generated.core')) {
      return { ok: true, status: 200, json: async () => ({ 'mobile.medium': 'Medium' }) };
    }
    if (raw.includes('/en.generated.settings')) {
      return { ok: true, status: 200, json: async () => ({ 'settings.theme': 'Theme' }) };
    }
    throw new Error(`unexpected URL ${raw}`);
  });
  vi.stubGlobal('fetch', fetchMock);

  const i18n = await import('./index');
  await i18n.ready();
  expect(fetchMock).toHaveBeenCalledTimes(1);
  expect(String(fetchMock.mock.calls[0][0])).toContain('/zh.generated.core');
  expect(lookup(i18n.t, 'mobile.medium')).toBe('中');

  // Coalesce concurrent domain loads into one network request.
  await Promise.all([
    i18n.ensureI18nDomains('settings'),
    i18n.ensureI18nDomains('settings'),
  ]);
  expect(fetchMock).toHaveBeenCalledTimes(2);
  expect(String(fetchMock.mock.calls[1][0])).toContain('/zh.generated.settings');
  expect(lookup(i18n.t, 'settings.theme')).toBe('主题');
  expect(lookup(i18n.t, 'mobile.medium')).toBe('中');

  // Switching language reloads core AND active domains in parallel.
  await i18n.setLanguage('en');
  expect(fetchMock).toHaveBeenCalledTimes(4);
  expect(lookup(i18n.t, 'mobile.medium')).toBe('Medium');
  expect(lookup(i18n.t, 'settings.theme')).toBe('Theme');
});

it('auto-loads lazy domains required by initial DOM attributes during ready()', async () => {
  const el = document.createElement('div');
  el.setAttribute('data-i18n', 'relayAdmin.page.navDashboard');
  document.body.appendChild(el);
  const fetchMock = vi.fn(async (url: string) => {
    const raw = String(url);
    if (raw.includes('/zh.generated.core')) {
      return { ok: true, status: 200, json: async () => ({ 'mobile.medium': '中' }) };
    }
    if (raw.includes('/zh.generated.devices')) {
      return { ok: true, status: 200, json: async () => ({ 'relayAdmin.page.navDashboard': '控制台' }) };
    }
    throw new Error(`unexpected URL ${raw}`);
  });
  vi.stubGlobal('fetch', fetchMock);
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});

  const i18n = await import('./index');
  await i18n.ready();
  expect(el.textContent).toBe('控制台');
  expect(warn).not.toHaveBeenCalled();
  el.remove();
});

it('recovers via fallback fetch on unexpected cross-domain lookup and reports genuinely missing keys', async () => {
  const fetchMock = vi.fn(async (url: string) => {
    const raw = String(url);
    if (raw.includes('/zh.generated.core')) {
      return { ok: true, status: 200, json: async () => ({ 'mobile.medium': '中' }) };
    }
    if (raw.includes('/zh.generated.paper')) {
      return { ok: true, status: 200, json: async () => ({ 'paper.title': '论文' }) };
    }
    throw new Error(`unexpected URL ${raw}`);
  });
  vi.stubGlobal('fetch', fetchMock);
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});

  const i18n = await import('./index');
  await i18n.ready();
  expect(lookup(i18n.t, 'paper.title')).toBe('paper.title');
  expect(lookup(i18n.t, 'paper.doesNotExist')).toBe('paper.doesNotExist');

  await vi.waitFor(() => expect(lookup(i18n.t, 'paper.title')).toBe('论文'));
  expect(warn.mock.calls).toEqual([['[i18n] missing zh:paper.doesNotExist']]);
});

it('does not poison missing-key tracking on transient lazy-domain fetch failure and retries on online recovery', async () => {
  let paperOnline = false;
  let paperFetches = 0;
  const fetchMock = vi.fn(async (url: string) => {
    const raw = String(url);
    if (raw.includes('/zh.generated.core')) {
      return { ok: true, status: 200, json: async () => ({ 'mobile.medium': '中' }) };
    }
    if (raw.includes('/zh.generated.paper')) {
      paperFetches += 1;
      if (!paperOnline) {
        throw new TypeError('Failed to fetch');
      }
      return { ok: true, status: 200, json: async () => ({ 'paper.title': '论文' }) };
    }
    throw new Error(`unexpected URL ${raw}`);
  });
  vi.stubGlobal('fetch', fetchMock);
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});

  const i18n = await import('./index');
  await i18n.ready();

  // First lookup triggers fallback fetch (initial + cache reload inside fetchCatalogWithReload), both fail.
  expect(lookup(i18n.t, 'paper.title')).toBe('paper.title');
  expect(lookup(i18n.t, 'paper.other')).toBe('paper.other');
  await vi.waitFor(() => expect(paperFetches).toBe(2));
  await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(1));

  // No spurious [i18n] missing warning for valid keys during transient failure.
  expect(String(warn.mock.calls[0][0])).toContain('[i18n] domain load failed');
  expect(String(warn.mock.calls[0][0])).not.toContain('[i18n] missing');

  // Subsequent lookups while still failed must not spin on fetch or spam warnings.
  expect(lookup(i18n.t, 'paper.title')).toBe('paper.title');
  expect(lookup(i18n.t, 'paper.title')).toBe('paper.title');
  await Promise.resolve();
  expect(paperFetches).toBe(2);
  expect(warn).toHaveBeenCalledTimes(1);

  // Browser online event clears the failure gate so the next lookup retries and resolves.
  paperOnline = true;
  window.dispatchEvent(new Event('online'));
  expect(lookup(i18n.t, 'paper.title')).toBe('paper.title');
  expect(lookup(i18n.t, 'paper.actuallyMissing')).toBe('paper.actuallyMissing');
  await vi.waitFor(() => expect(lookup(i18n.t, 'paper.title')).toBe('论文'));
  expect(paperFetches).toBe(3);

  // Only the genuinely absent key is reported missing once the domain loaded.
  const missingCalls = warn.mock.calls.filter(([msg]) => String(msg).startsWith('[i18n] missing'));
  expect(missingCalls).toEqual([['[i18n] missing zh:paper.actuallyMissing']]);
});

it('retries a transiently failed lazy domain on explicit ensureI18nDomains and clearFailedI18nDomains', async () => {
  let settingsOnline = false;
  let paperOnline = false;
  let settingsFetches = 0;
  let paperFetches = 0;
  vi.stubGlobal('fetch', vi.fn(async (url: string) => {
    const raw = String(url);
    if (raw.includes('/zh.generated.core')) {
      return { ok: true, status: 200, json: async () => ({}) };
    }
    if (raw.includes('/zh.generated.settings')) {
      settingsFetches += 1;
      if (!settingsOnline) return { ok: false, status: 503, json: async () => ({}) };
      return { ok: true, status: 200, json: async () => ({ 'settings.theme': '主题' }) };
    }
    if (raw.includes('/zh.generated.paper')) {
      paperFetches += 1;
      if (!paperOnline) return { ok: false, status: 503, json: async () => ({}) };
      return { ok: true, status: 200, json: async () => ({ 'paper.title': '论文' }) };
    }
    throw new Error(`unexpected URL ${raw}`);
  }));
  vi.spyOn(console, 'warn').mockImplementation(() => {});

  const i18n = await import('./index');
  await i18n.ready();

  expect(i18n.clearFailedI18nDomains()).toBe(false);
  lookup(i18n.t, 'settings.theme');
  await vi.waitFor(() => expect(settingsFetches).toBe(2));

  // Explicit ensureI18nDomains bypasses the failed-domain suppression immediately.
  settingsOnline = true;
  await i18n.ensureI18nDomains('settings');
  expect(lookup(i18n.t, 'settings.theme')).toBe('主题');

  // Backend recovery clears remaining failed domains via clearFailedI18nDomains().
  lookup(i18n.t, 'paper.title');
  await vi.waitFor(() => expect(paperFetches).toBe(2));
  await vi.waitFor(() => expect(i18n.clearFailedI18nDomains()).toBe(true));
  expect(i18n.clearFailedI18nDomains()).toBe(false);
  paperOnline = true;
  lookup(i18n.t, 'paper.title');
  await vi.waitFor(() => expect(lookup(i18n.t, 'paper.title')).toBe('论文'));
});
