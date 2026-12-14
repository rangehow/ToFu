/**
 * Lazy startup adapter for model/provider brand icons.
 * Keeps the 66 inline brand SVGs (`model-brand-icons.ts`, ~18 KiB gzip) out of
 * the eager startup chunk while returning a valid badge immediately and
 * upgrading any pending badges in place once the SVG registry chunk resolves.
 */
import { escapeHtml } from '../html-safety';

const GENERIC_SVG = '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5"><rect x="3" y="3" width="18" height="18" rx="4" fill="none"/><circle cx="9" cy="10" r="1.5" fill="currentColor" stroke="none"/><circle cx="15" cy="10" r="1.5" fill="currentColor" stroke="none"/><path d="M8.5 15.5c1 1.5 6 1.5 7 0" fill="none" stroke-linecap="round"/></svg>';
const GENERIC_COLOR = '#888';

type BrandIconsModule = typeof import('./model-brand-icons');
let loaded: BrandIconsModule | null = null;
let loading: Promise<BrandIconsModule> | null = null;

function hydratePendingIcons(mod: BrandIconsModule): void {
  if (typeof document === 'undefined') return;
  for (const el of document.querySelectorAll<HTMLElement>('[data-brand-icon-pending]')) {
    const key = el.dataset.brandKey || 'generic';
    const size = Number(el.dataset.brandSize) || 20;
    const html = mod.brandIconHtml(key, size);
    const template = document.createElement('template');
    template.innerHTML = html;
    const next = template.content.firstElementChild;
    if (next) el.replaceWith(next);
  }
}

export function registerLoadedModelBrandIcons(mod: BrandIconsModule): void {
  loaded = mod;
}

export function ensureModelBrandIcons(): Promise<BrandIconsModule> {
  if (loaded) return Promise.resolve(loaded);
  if (!loading) {
    const pending = import('./model-brand-icons').then((mod) => {
      loaded = mod;
      hydratePendingIcons(mod);
      return mod;
    }).catch((error: unknown) => {
      if (loading === pending) loading = null;
      throw error;
    });
    loading = pending;
  }
  return loading;
}

/** Synchronous brand icon badge: returns real SVG once loaded, or a pending
 * generic badge that hydrates in place when `model-brand-icons.ts` resolves. */
export function lazyBrandIconHtml(brand: unknown, size = 20): string {
  if (loaded) return loaded.brandIconHtml(brand, size);
  const key = typeof brand === 'string' && brand ? brand : 'generic';
  const safeSize = Number.isFinite(size) && size > 0 ? size : 20;
  if (key === 'generic') {
    return `<span class="stg-brand-icon" style="width:${safeSize}px;height:${safeSize}px;color:${GENERIC_COLOR}">${GENERIC_SVG}</span>`;
  }
  void ensureModelBrandIcons().catch(() => undefined);
  return `<span class="stg-brand-icon" data-brand-icon-pending="1" data-brand-key="${escapeHtml(key)}" data-brand-size="${safeSize}" style="width:${safeSize}px;height:${safeSize}px;color:${GENERIC_COLOR}">${GENERIC_SVG}</span>`;
}
