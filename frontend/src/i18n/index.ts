import type {
  I18nArgs,
  I18nKey,
  Translator,
} from './contract.generated';
import {
  DEFAULT_UI_LANGUAGE,
  I18N_DOMAIN_PREFIXES,
  UI_LANGUAGES,
  type I18nDomain,
  type UiLanguage,
  type UiLanguageDescriptor,
} from './languages.generated';

export type {
  I18nArgs,
  I18nKey,
  I18nParamsFor,
  Translator,
} from './contract.generated';
export type { I18nDomain, UiLanguage, UiLanguageDescriptor } from './languages.generated';
export { I18N_DOMAINS, UI_LANGUAGES } from './languages.generated';

type Messages = Record<string, string>;
type TranslationParams = Readonly<Record<string, unknown>>;

const descriptors: ReadonlyMap<string, UiLanguageDescriptor> = new Map(
  UI_LANGUAGES.map((descriptor) => [descriptor.code, descriptor]),
);

function isUiLanguage(value: unknown): value is UiLanguage {
  return typeof value === 'string' && descriptors.has(value);
}

/** Return the lazy i18n domain that owns a key's prefix, if any. */
export function domainForKey(key: string): I18nDomain | undefined {
  if (typeof key !== 'string' || !key) return undefined;
  for (let i = 0; i < I18N_DOMAIN_PREFIXES.length; i += 1) {
    const entry = I18N_DOMAIN_PREFIXES[i];
    if (key.startsWith(entry[0])) return entry[1];
  }
  return undefined;
}

// Only the active language's catalog is retained: every delivery catalog is
// complete (the generator fills pending translations from the fallback
// locale), so no second catalog is ever consulted.
const loaded = new Map<UiLanguage, Messages>();
const loadedDomains = new Map<UiLanguage, Set<I18nDomain>>();
// Domains demanded during this page session; preserved across language switches
// so mounted panels immediately re-render in the newly selected language.
const activeDomains = new Set<I18nDomain>();
// Coalescing preserves the module-loader behavior that concurrent boot/switch
// or domain requests share one network read.
const loading = new Map<UiLanguage, Promise<Messages>>();
const loadingDomains = new Map<string, Promise<Messages>>();
// Fallback verification queue for unexpected lookups against unloaded domains.
const pendingDomainLookups = new Map<I18nDomain, Set<string>>();
// Per-`(language, domain)` transient fallback-load failures. Prevents tight
// fetch loops while offline without arbitrary backoff timers; cleared on
// browser `online`, backend availability recovery, language switch, or an
// explicit `ensureI18nDomains()` call.
const failedDomains = new Set<string>();
let onlineRecoveryArmed = false;

function handleOnlineRecovery(): void {
  onlineRecoveryArmed = false;
  failedDomains.clear();
}

function armOnlineRecovery(): void {
  if (onlineRecoveryArmed || typeof window === 'undefined') return;
  onlineRecoveryArmed = true;
  window.addEventListener('online', handleOnlineRecovery, { once: true });
}

function disarmOnlineRecoveryIfIdle(): void {
  if (!onlineRecoveryArmed || failedDomains.size > 0 || typeof window === 'undefined') return;
  onlineRecoveryArmed = false;
  window.removeEventListener('online', handleOnlineRecovery);
}

function clearFailedDomainsForLanguage(language: UiLanguage): void {
  const prefix = `${language}:`;
  for (const key of [...failedDomains]) {
    if (key.startsWith(prefix)) failedDomains.delete(key);
  }
  disarmOnlineRecoveryIfIdle();
}

/**
 * Clear recorded transient lazy-domain fetch failures so subsequent lookups
 * retry cleanly (e.g. after backend availability recovery). Returns `true`
 * when at least one failed domain entry was cleared.
 */
export function clearFailedI18nDomains(): boolean {
  if (failedDomains.size === 0) return false;
  failedDomains.clear();
  disarmOnlineRecoveryIfIdle();
  return true;
}
// The latest picker choice wins even when an earlier catalog arrives later.
let latestLanguageRequest = 0;

function decodeMessages(language: UiLanguage, value: unknown, label = 'catalog'): Messages {
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    throw new Error(`Invalid ${language} locale ${label} root`);
  }
  const record = value as Record<string, unknown>;
  for (const key in record) {
    if (!Object.prototype.hasOwnProperty.call(record, key)) continue;
    if (!key || typeof record[key] !== 'string') {
      throw new Error(`Invalid ${language} locale ${label} entry: ${key}`);
    }
  }
  return record as Messages;
}

function mergeMessages(target: Messages, chunk: Messages): void {
  for (const key in chunk) {
    if (Object.prototype.hasOwnProperty.call(chunk, key)) {
      target[key] = chunk[key];
    }
  }
}
const missing = new Set<string>();
// Lookups before any catalog arrives (the retained runtime paints while the
// boot fetch is in flight) are premature, not missing; verify them on arrival.
const premature = new Set<string>();

function preferredLanguage(): UiLanguage {
  try {
    const stored = localStorage.getItem('tofu_ui_lang');
    if (isUiLanguage(stored)) return stored;
  } catch {
    // Continue with the inert server hint when storage is unavailable.
  }
  try {
    const element = document.getElementById('tofu-boot-config');
    const hint = element?.textContent
      ? (JSON.parse(element.textContent) as { uiLanguageHint?: unknown }).uiLanguageHint
      : undefined;
    return isUiLanguage(hint) ? hint : DEFAULT_UI_LANGUAGE;
  } catch {
    return DEFAULT_UI_LANGUAGE;
  }
}

export let _i18nLang: UiLanguage = preferredLanguage();

function syncLanguageCookie(language: UiLanguage): void {
  try {
    document.cookie = `tofu_ui_lang=${language};path=/;max-age=31536000;SameSite=Lax`;
  } catch {
    // The cookie is only a server-visible rendering hint. localStorage stays authoritative.
  }
}

async function fetchCatalog(
  language: UiLanguage,
  url: string,
  init: RequestInit,
  label = 'catalog',
): Promise<Messages> {
  const response = await fetch(url, init);
  if (!response.ok) {
    throw new Error(`Locale ${label} request failed (${language}): ${response.status}`);
  }
  return decodeMessages(language, await response.json(), label);
}

async function fetchCatalogWithReload(
  language: UiLanguage,
  url: string,
  label = 'catalog',
): Promise<Messages> {
  try {
    // Valid hashed catalogs carry immutable HTTP cache headers; avoid
    // force-cache so stale or error entries are never pinned across reloads.
    return await fetchCatalog(language, url, {
      credentials: 'same-origin',
    }, label);
  } catch {
    // Recover once from a poisoned HTTP cache entry without requiring a
    // manual hard refresh.
    return await fetchCatalog(language, url, {
      cache: 'reload',
      credentials: 'same-origin',
    }, label);
  }
}

async function loadLanguage(language: UiLanguage): Promise<Messages> {
  const current = loaded.get(language);
  if (current) return current;
  const pending = loading.get(language);
  if (pending) return pending;
  const url = descriptors.get(language)!.catalogUrl;
  const request = (async () => {
    const messages = await fetchCatalogWithReload(language, url, 'catalog');
    const existing = loaded.get(language);
    if (existing) {
      mergeMessages(existing, messages);
      return existing;
    }
    loaded.set(language, messages);
    if (!loadedDomains.has(language)) loadedDomains.set(language, new Set());
    return messages;
  })();
  loading.set(language, request);
  try {
    return await request;
  } finally {
    if (loading.get(language) === request) loading.delete(language);
  }
}

async function fetchDomainChunk(language: UiLanguage, domain: I18nDomain): Promise<Messages> {
  const cacheKey = `${language}:${domain}`;
  const pending = loadingDomains.get(cacheKey);
  if (pending) return pending;
  const url = descriptors.get(language)!.domainUrls[domain];
  const request = fetchCatalogWithReload(language, url, `${domain} domain catalog`);
  loadingDomains.set(cacheKey, request);
  try {
    const chunk = await request;
    if (failedDomains.delete(cacheKey)) disarmOnlineRecoveryIfIdle();
    return chunk;
  } finally {
    if (loadingDomains.get(cacheKey) === request) loadingDomains.delete(cacheKey);
  }
}

async function loadDomainInto(
  language: UiLanguage,
  catalog: Messages,
  domainsSet: Set<I18nDomain>,
  domain: I18nDomain,
): Promise<void> {
  if (domainsSet.has(domain)) return;
  const chunk = await fetchDomainChunk(language, domain);
  mergeMessages(catalog, chunk);
  domainsSet.add(domain);
}

/** Synchronous renderers can reuse a warm domain without deferring the paint. */
export function isI18nDomainLoaded(domain: I18nDomain): boolean {
  return loadedDomains.get(_i18nLang)?.has(domain) ?? false;
}

/**
 * Load one or more lazy i18n domains for the active language on demand.
 * Safe to run in parallel with lazy feature `import(...)` calls: coalesced
 * per `(language, domain)` and preserved across subsequent language switches.
 */
export async function ensureI18nDomains(...domains: readonly I18nDomain[]): Promise<void> {
  if (!domains.length) return;
  for (const domain of domains) activeDomains.add(domain);
  while (true) {
    const language = _i18nLang;
    const loadedSet = loadedDomains.get(language);
    const needed = domains.filter((domain) => !loadedSet?.has(domain));
    if (!needed.length && loaded.has(language)) return;
    for (const domain of needed) failedDomains.delete(`${language}:${domain}`);
    disarmOnlineRecoveryIfIdle();
    const [catalog, chunks] = await Promise.all([
      loadLanguage(language),
      Promise.all(needed.map(async (domain) => [domain, await fetchDomainChunk(language, domain)] as const)),
    ]);
    let targetDomains = loadedDomains.get(language);
    if (!targetDomains) {
      targetDomains = new Set();
      loadedDomains.set(language, targetDomains);
    }
    for (const [domain, chunk] of chunks) {
      mergeMessages(catalog, chunk);
      targetDomains.add(domain);
    }
    if (_i18nLang === language) return;
  }
}

function retainOnlyActiveCatalog(): void {
  for (const language of [...loaded.keys()]) {
    if (language !== _i18nLang) loaded.delete(language);
  }
  for (const language of [...loadedDomains.keys()]) {
    if (language !== _i18nLang) loadedDomains.delete(language);
  }
  const activePrefix = `${_i18nLang}:`;
  for (const key of [...failedDomains]) {
    if (!key.startsWith(activePrefix)) failedDomains.delete(key);
  }
  disarmOnlineRecoveryIfIdle();
}

const I18N_ATTR_SELECTOR = '[data-i18n],[data-i18n-html],[data-i18n-placeholder],[data-i18n-title],[data-i18n-aria-label]';

function missingDomDomains(catalog: Messages, root: ParentNode = document): I18nDomain[] {
  const needed = new Set<I18nDomain>();
  const inspect = (key: string | undefined): void => {
    if (!key || catalog[key] !== undefined) return;
    const domain = domainForKey(key);
    if (domain) needed.add(domain);
  };
  root.querySelectorAll<HTMLElement>(I18N_ATTR_SELECTOR).forEach((element) => {
    inspect(element.dataset.i18n);
    inspect(element.dataset.i18nHtml);
    inspect(element.dataset.i18nPlaceholder);
    inspect(element.dataset.i18nTitle);
    inspect(element.dataset.i18nAriaLabel);
  });
  for (const key of premature) inspect(key);
  return [...needed];
}

/** Load the preferred locale data before the application announces readiness. */
export async function ready(): Promise<void> {
  const language = _i18nLang;
  const catalog = await loadLanguage(language);
  const initialDomains = new Set<I18nDomain>(activeDomains);
  for (const domain of missingDomDomains(catalog)) initialDomains.add(domain);
  if (initialDomains.size) {
    await ensureI18nDomains(...initialDomains);
  }
  retainOnlyActiveCatalog();
  for (const key of premature) lookupMessage(key);
  premature.clear();
  syncLanguageCookie(_i18nLang);
  _applyI18n();
  // The initial locale application is observable for the same reason a
  // user-initiated switch is: JS-driven labels rendered before this chunk
  // landed (the pet's scene button mounts at DOMContentLoaded and wins that
  // race) can only re-render once a language is actually active.
  window.dispatchEvent(new CustomEvent('tofu:language-change', {
    detail: { language: _i18nLang, source: 'boot' },
  }));
}

function reportMissingKey(key: string): void {
  const fingerprint = `${_i18nLang}:${key}`;
  if (!missing.has(fingerprint)) {
    missing.add(fingerprint);
    console.warn(`[i18n] missing ${fingerprint}`);
  }
}

function lookupMessage(key: string): string | undefined {
  const messages = loaded.get(_i18nLang);
  if (!messages) {
    premature.add(key);
    return undefined;
  }
  const value = messages[key];
  if (value === undefined) {
    const domain = domainForKey(key);
    if (domain && !isI18nDomainLoaded(domain)) {
      const requestedLanguage = _i18nLang;
      const failureKey = `${requestedLanguage}:${domain}`;
      if (failedDomains.has(failureKey)) {
        return undefined;
      }
      let queued = pendingDomainLookups.get(domain);
      const shouldFetch = !queued;
      if (!queued) {
        queued = new Set();
        pendingDomainLookups.set(domain, queued);
      }
      queued.add(key);
      if (shouldFetch) {
        const batch = queued;
        void ensureI18nDomains(domain).then(() => {
          if (pendingDomainLookups.get(domain) === batch) {
            pendingDomainLookups.delete(domain);
          }
          const current = loaded.get(_i18nLang);
          if (current && loadedDomains.get(_i18nLang)?.has(domain)) {
            for (const candidate of batch) {
              if (current[candidate] === undefined) reportMissingKey(candidate);
            }
          }
          _applyI18n();
          window.dispatchEvent(new CustomEvent('tofu:i18n-domain-loaded', {
            detail: { language: _i18nLang, domain },
          }));
        }).catch((error: unknown) => {
          if (pendingDomainLookups.get(domain) === batch) {
            pendingDomainLookups.delete(domain);
          }
          // Never poison `missing` on a transient fetch/network error; report
          // missing keys only after the owning domain dictionary loads.
          if (_i18nLang === requestedLanguage && !loadedDomains.get(requestedLanguage)?.has(domain)) {
            if (!failedDomains.has(failureKey)) {
              failedDomains.add(failureKey);
              armOnlineRecovery();
              const detail = error instanceof Error ? error.message : String(error);
              console.warn(`[i18n] domain load failed; will retry on recovery (${failureKey}): ${detail}`);
            }
          }
        });
      }
      return undefined;
    }
    reportMissingKey(key);
  }
  return value;
}

function translateMessage(key: string, params?: TranslationParams): string {
  const value = lookupMessage(key) ?? key;
  if (!params) return value;
  return value.replace(/\{([A-Za-z0-9_]+)\}/g, (token, name: string) => (
    Object.prototype.hasOwnProperty.call(params, name) ? String(params[name] ?? '') : token
  ));
}

/**
 * The only application-facing translation interface. Its key and placeholder
 * vocabulary is generated from the source locale authorities; untyped
 * DOM/runtime adapters stay inside this module and call translateMessage
 * directly.
 */
export const t: Translator = <K extends I18nKey>(
  key: K,
  ...args: I18nArgs<K>
): string => translateMessage(key, args[0] as TranslationParams | undefined);

export async function setLanguage(language: string): Promise<void> {
  if (!isUiLanguage(language)) return;
  const request = ++latestLanguageRequest;
  clearFailedDomainsForLanguage(language);
  const domainsSnapshot = [...activeDomains];
  const [catalog, initialChunks] = await Promise.all([
    loadLanguage(language),
    Promise.all(domainsSnapshot.map(async (domain) => (
      [domain, await fetchDomainChunk(language, domain)] as const
    ))),
  ]);
  const domainsSet = loadedDomains.get(language) ?? new Set<I18nDomain>();
  for (const [domain, chunk] of initialChunks) {
    mergeMessages(catalog, chunk);
    domainsSet.add(domain);
  }
  // Load any domain that became active while the language switch was in flight.
  const extraDomains = [...activeDomains].filter((domain) => !domainsSet.has(domain));
  if (extraDomains.length) {
    await Promise.all(extraDomains.map((domain) => loadDomainInto(language, catalog, domainsSet, domain)));
  }
  if (request !== latestLanguageRequest) {
    if (language !== _i18nLang && loaded.get(language) === catalog) {
      loaded.delete(language);
      loadedDomains.delete(language);
    }
    return;
  }
  // A concurrent ready() may have retired this catalog between loading and
  // committing the choice. Restore the captured catalog before it becomes active.
  loaded.set(language, catalog);
  loadedDomains.set(language, domainsSet);
  _i18nLang = language;
  retainOnlyActiveCatalog();
  try {
    localStorage.setItem('tofu_ui_lang', language);
  } catch {
    // Storage can be unavailable in hardened/private browser profiles.
  }
  syncLanguageCookie(language);
  _applyI18n();
  window.dispatchEvent(new CustomEvent('tofu:language-change', {
    detail: { language, source: 'user' },
  }));
}

const ALLOWED_I18N_INLINE_TAGS = new Set([
  'STRONG', 'B', 'EM', 'I', 'CODE', 'KBD', 'BR', 'SPAN', 'SMALL', 'SUB', 'SUP', 'A',
]);
const DROPPED_I18N_SUBTREE_TAGS = new Set([
  'SCRIPT', 'STYLE', 'IFRAME', 'OBJECT', 'EMBED', 'SVG', 'MATH', 'TEMPLATE', 'NOSCRIPT',
]);

function safeI18nHref(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (trimmed.startsWith('/') && !trimmed.startsWith('//')) return trimmed;
  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol === 'http:' || parsed.protocol === 'https:') return parsed.href;
  } catch { /* reject invalid or disallowed scheme */ }
  return null;
}

function cloneSafeI18nNodes(source: Node, target: Node, doc: Document): void {
  for (const child of Array.from(source.childNodes)) {
    if (child.nodeType === 3) {
      target.appendChild(doc.createTextNode(child.textContent ?? ''));
      continue;
    }
    if (child.nodeType !== 1) continue;
    const el = child as Element;
    const tag = el.tagName.toUpperCase();
    if (DROPPED_I18N_SUBTREE_TAGS.has(tag)) continue;
    if (!ALLOWED_I18N_INLINE_TAGS.has(tag)) {
      cloneSafeI18nNodes(el, target, doc);
      continue;
    }
    const clean = doc.createElement(tag.toLowerCase());
    const className = el.getAttribute('class')?.trim();
    if (className && /^[a-zA-Z0-9 _-]+$/.test(className)) {
      clean.setAttribute('class', className);
    }
    if (tag === 'A') {
      const href = safeI18nHref(el.getAttribute('href') ?? '');
      if (href) {
        clean.setAttribute('href', href);
        if (el.getAttribute('target') === '_blank') {
          clean.setAttribute('target', '_blank');
          clean.setAttribute('rel', 'noopener noreferrer');
        }
      }
    }
    if (tag !== 'BR') {
      cloneSafeI18nNodes(el, clean, doc);
    }
    target.appendChild(clean);
  }
}

function renderSafeI18nHtml(element: HTMLElement, rawHtml: string): void {
  const doc = element.ownerDocument;
  const tpl = doc.createElement('template');
  tpl.innerHTML = rawHtml;
  const frag = doc.createDocumentFragment();
  cloneSafeI18nNodes(tpl.content, frag, doc);
  element.replaceChildren(frag);
}

export function _applyI18n(root: ParentNode = document): void {
  root.querySelectorAll<HTMLElement>('[data-i18n]').forEach((element) => {
    const key = element.dataset.i18n;
    const resolved = key ? lookupMessage(key) !== undefined : false;
    if (key) element.textContent = translateMessage(key);
    if (resolved && element.hasAttribute('data-i18n-once')) {
      element.removeAttribute('data-i18n');
      element.removeAttribute('data-i18n-once');
    }
  });
  root.querySelectorAll<HTMLElement>('[data-i18n-html]').forEach((element) => {
    const key = element.dataset.i18nHtml;
    if (key) renderSafeI18nHtml(element, translateMessage(key));
  });
  root.querySelectorAll<HTMLInputElement | HTMLTextAreaElement>('[data-i18n-placeholder]')
    .forEach((element) => {
      const key = element.dataset.i18nPlaceholder;
      if (key) element.placeholder = translateMessage(key);
    });
  root.querySelectorAll<HTMLElement>('[data-i18n-title]').forEach((element) => {
    const key = element.dataset.i18nTitle;
    if (key) element.title = translateMessage(key);
  });
  root.querySelectorAll<HTMLElement>('[data-i18n-aria-label]').forEach((element) => {
    const key = element.dataset.i18nAriaLabel;
    if (key) element.setAttribute('aria-label', translateMessage(key));
  });
  document.documentElement.lang = descriptors.get(_i18nLang)!.tag;
  const select = document.getElementById('settingLanguage') as HTMLSelectElement | null;
  if (select) renderLanguageSelect(select);
}

// Options are rebuilt only when the active language changes, so an unrelated
// _applyI18n() pass never replaces the options of an open dropdown.
const renderedLanguageSelects = new WeakMap<HTMLSelectElement, UiLanguage>();

/**
 * Fill the Settings language select from the manifest. Each option leads with
 * the language's own name, so anyone can find theirs whatever the current UI
 * language; the other languages also carry their name in the current UI
 * language ("Deutsch — 德语"), mirroring the "Max — 最大" options beside it.
 */
function renderLanguageSelect(select: HTMLSelectElement): void {
  if (renderedLanguageSelects.get(select) !== _i18nLang) {
    const active = descriptors.get(_i18nLang)!;
    let names: Intl.DisplayNames | null = null;
    if (typeof Intl !== 'undefined' && typeof Intl.DisplayNames === 'function') {
      try {
        names = new Intl.DisplayNames([active.tag], { type: 'language', fallback: 'none' });
      } catch {
        names = null;
      }
    }
    select.replaceChildren(...UI_LANGUAGES.map((language) => {
      const option = select.ownerDocument.createElement('option');
      option.value = language.code;
      const localized = language.code === active.code ? undefined : names?.of(language.code);
      option.textContent = localized && localized !== language.name
        ? `${language.name} — ${capitalizeLabel(localized, active.tag)}`
        : language.name;
      return option;
    }));
    renderedLanguageSelects.set(select, _i18nLang);
  }
  select.value = _i18nLang;
}

/** Menu labels start uppercase where the language capitalizes them ("Japonais"). */
function capitalizeLabel(label: string, tag: string): string {
  const [first = '', ...rest] = label;
  return first.toLocaleUpperCase(tag) + rest.join('');
}

/** Declarative picker receiver; languages outside languages.json are ignored. */
export function _onLanguageChange(language: unknown): void {
  if (!isUiLanguage(language)) return;
  const change = setLanguage(language);
  const request = latestLanguageRequest;
  void change.catch(() => {
    if (request !== latestLanguageRequest) return;
    const select = document.getElementById('settingLanguage') as HTMLSelectElement | null;
    if (select) select.value = _i18nLang;
    window.dispatchEvent(new CustomEvent('tofu:language-change-failed', { detail: { language } }));
  });
}
