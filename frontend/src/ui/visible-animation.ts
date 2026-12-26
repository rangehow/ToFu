/**
 * Viewport- and page-visibility-gated CSS animation control.
 *
 * Continuous CSS animations (spinners, shimmer bars, status pulses) keep GPU
 * compositing layers active even when scrolled out of view or in a hidden tab.
 * This module pauses them automatically using one shared IntersectionObserver
 * per Document plus visibilitychange and prefers-reduced-motion signals.
 * Dependencies: none. No ambient globals assumed outside the passed Document.
 */

import { isDocumentEffectivelyHidden } from '../core/native-bridge';

interface ObservedEntry {
  readonly element: HTMLElement | SVGElement;
  intersecting: boolean;
}

interface DocumentAnimationController {
  readonly entries: Map<Element, ObservedEntry>;
  readonly observer: IntersectionObserver;
  readonly reducedMotion: MediaQueryList | null;
  readonly onUpdate: () => void;
  readonly document: Document;
}

const controllers = new WeakMap<Document, DocumentAnimationController>();

function updateEntry(entry: ObservedEntry, doc: Document, reducedMotion: MediaQueryList | null): void {
  const running =
    entry.intersecting
    && !isDocumentEffectivelyHidden(doc)
    && !reducedMotion?.matches;
  entry.element.style.setProperty('--tofu-anim-state', running ? 'running' : 'paused');
  entry.element.style.setProperty('--tofu-anim-will-change', running ? 'transform' : 'auto');
}

function getOrCreateController(doc: Document): DocumentAnimationController | null {
  const view = doc.defaultView;
  const IntersectionObserverCtor = view?.IntersectionObserver ?? globalThis.IntersectionObserver;
  if (typeof IntersectionObserverCtor !== 'function') return null;

  const existing = controllers.get(doc);
  if (existing) return existing;

  const entries = new Map<Element, ObservedEntry>();
  const reducedMotion = typeof view?.matchMedia === 'function'
    ? view.matchMedia('(prefers-reduced-motion: reduce)')
    : null;

  const onUpdate = (): void => {
    for (const [el, entry] of entries) {
      if (!el.isConnected) {
        observer.unobserve(el);
        entries.delete(el);
        continue;
      }
      updateEntry(entry, doc, reducedMotion);
    }
    if (entries.size === 0) teardownController(doc, controller);
  };

  const observer = new IntersectionObserverCtor((records) => {
    for (const record of records) {
      const entry = entries.get(record.target);
      if (!entry) continue;
      if (!record.target.isConnected) {
        observer.unobserve(record.target);
        entries.delete(record.target);
        continue;
      }
      entry.intersecting = record.isIntersecting;
      updateEntry(entry, doc, reducedMotion);
    }
    if (entries.size === 0) teardownController(doc, controller);
  });

  const controller: DocumentAnimationController = {
    entries,
    observer,
    reducedMotion,
    onUpdate,
    document: doc,
  };

  doc.addEventListener('visibilitychange', onUpdate);
  reducedMotion?.addEventListener?.('change', onUpdate);
  controllers.set(doc, controller);
  return controller;
}

function teardownController(doc: Document, controller: DocumentAnimationController): void {
  if (controllers.get(doc) !== controller) return;
  controllers.delete(doc);
  controller.observer.disconnect();
  doc.removeEventListener('visibilitychange', controller.onUpdate);
  controller.reducedMotion?.removeEventListener?.('change', controller.onUpdate);
}

/**
 * Pause CSS animations on `element` (and its animated descendants via
 * `[data-visible-animation]`) whenever the element is outside the viewport,
 * the document is hidden, or `prefers-reduced-motion: reduce` is enabled.
 * Returns a disposer that restores defaults and releases the observer when idle.
 */
export function observeVisibleAnimation(element: HTMLElement | SVGElement | null): () => void {
  if (!element) return () => {};
  const doc = element.ownerDocument;
  if (!doc) return () => {};

  element.dataset.visibleAnimation = '';
  const controller = getOrCreateController(doc);
  if (!controller) {
    // Headless/JSDOM environments without IntersectionObserver keep animations running.
    element.style.setProperty('--tofu-anim-state', 'running');
    element.style.setProperty('--tofu-anim-will-change', 'auto');
    return () => {
      delete element.dataset.visibleAnimation;
      element.style.removeProperty('--tofu-anim-state');
      element.style.removeProperty('--tofu-anim-will-change');
    };
  }

  element.style.setProperty('--tofu-anim-state', 'paused');
  element.style.setProperty('--tofu-anim-will-change', 'auto');

  const entry: ObservedEntry = { element, intersecting: false };
  controller.entries.set(element, entry);
  controller.observer.observe(element);

  let disposed = false;
  return () => {
    if (disposed) return;
    disposed = true;
    if (controller.entries.get(element) === entry) {
      controller.entries.delete(element);
      controller.observer.unobserve(element);
    }
    delete element.dataset.visibleAnimation;
    element.style.removeProperty('--tofu-anim-state');
    element.style.removeProperty('--tofu-anim-will-change');
    if (controller.entries.size === 0) teardownController(doc, controller);
  };
}

/**
 * Mirror `document.visibilityState !== 'visible'` onto `documentElement.dataset.pageHidden`
 * so the global stylesheet pauses all infinite CSS animations while the tab is hidden.
 */
export function installPageVisibilityAnimationGuard(doc: Document): () => void {
  const sync = (): void => {
    const root = doc.documentElement;
    if (!root) return;
    if (!isDocumentEffectivelyHidden(doc)) {
      delete root.dataset.pageHidden;
    } else {
      root.dataset.pageHidden = 'true';
    }
  };
  sync();
  doc.addEventListener('visibilitychange', sync);
  return () => {
    doc.removeEventListener('visibilitychange', sync);
    if (doc.documentElement) delete doc.documentElement.dataset.pageHidden;
  };
}
