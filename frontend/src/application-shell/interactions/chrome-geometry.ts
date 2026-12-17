/** Coalesced chat scroll and composer-height projection. Observer failure rolls back its own resource; teardown fences queued deliveries. */
import type { LifecycleScope } from '../../lifecycle';
export interface ChromeGeometryPorts {
  updateActiveTurn(): void;
  updateScrollButton(): void;
  reportFailure(error: unknown): void;
}
/** Zero-layout check mirroring 01-workspace-dock.css / _prelude.js: while `#/world`
 * hides classic chat chrome (no docked chat), `.chat-wrapper` is `display: none`. */
function isHiddenByWorldWorkspace(doc: Document, element: HTMLElement): boolean {
  const body = doc.body;
  if (!body || body.dataset.conversationDock === 'chat') return false;
  if (element.closest?.('#worldPageContainer')) return false;
  const workspace = body.dataset.workspace;
  if (workspace) return workspace === 'world';
  if (doc.documentElement?.dataset.landing === 'world') return true;
  const hash = doc.defaultView?.location?.hash ?? '';
  return hash === '#/world' || hash.startsWith('#/world/');
}
export function installChromeGeometry(scope: LifecycleScope, document: Document, ports: ChromeGeometryPorts): void {
  let frame = 0;
  const chat = document.getElementById('chatContainer');
  const wrapper = document.querySelector<HTMLElement>('.chat-wrapper');
  if (chat) scope.listen(chat, 'scroll', () => {
    if (!frame) frame = scope.frame(() => {
      frame = 0;
      if (wrapper && isHiddenByWorldWorkspace(document, wrapper)) return;
      ports.updateActiveTurn();
      ports.updateScrollButton();
    });
  }, { passive: true });
  const area = document.querySelector<HTMLElement>('.input-area');
  if (!area || !wrapper) return;
  const target = wrapper.ownerDocument?.getElementById('scrollToBottomBtn')
    ?? wrapper.querySelector<HTMLElement>('.scroll-to-bottom-btn')
    ?? wrapper;
  const previous = target.style.getPropertyValue('--input-area-h');
  const priority = target.style.getPropertyPriority('--input-area-h');
  let resizeFrame = 0;
  let pendingValue: string | null = null;
  function cancelPendingResize() {
    pendingValue = null;
    if (resizeFrame) { scope.cancelFrame(resizeFrame); resizeFrame = 0; }
  }
  scope.add(() => {
    cancelPendingResize();
    if (previous) target.style.setProperty('--input-area-h', previous, priority);
    else target.style.removeProperty('--input-area-h');
  });
  function applyHeight(value: string) {
    if (target.style.getPropertyValue('--input-area-h') === value) return;
    // Read scroll geometry before writing the custom property, and scope the
    // write to the leaf scroll-to-bottom button (its sole CSS consumer) so
    // we never read layout after writing an inline style or invalidate styles
    // across the entire chat subtree.
    ports.updateScrollButton();
    target.style.setProperty('--input-area-h', value);
  }
  function flushResize() {
    resizeFrame = 0;
    const value = pendingValue;
    pendingValue = null;
    if (scope.signal.aborted || value === null) return;
    applyHeight(value);
  }
  function publish(entries?: readonly ResizeObserverEntry[], defer = false) {
    if (scope.signal.aborted || !area || !wrapper) return;
    const observed = entries?.[0]?.borderBoxSize?.[0]?.blockSize;
    const hasObserved = typeof observed === 'number' && Number.isFinite(observed);
    if (!hasObserved && isHiddenByWorldWorkspace(document, wrapper)) return;
    const height = hasObserved ? Math.max(0, Math.round(observed)) : area.offsetHeight;
    const current = target.style.getPropertyValue('--input-area-h');
    if (height === 0 && (!current || isHiddenByWorldWorkspace(document, wrapper))) {
      cancelPendingResize();
      return;
    }
    const value = `${height}px`;
    if (current === value) {
      cancelPendingResize();
      return;
    }
    if (defer) {
      // Defer ResizeObserver DOM/style writes into a single rAF so sibling
      // observers (e.g. paneResize) read clean post-layout geometry.
      pendingValue = value;
      if (!resizeFrame) resizeFrame = scope.frame(flushResize);
      return;
    }
    cancelPendingResize();
    applyHeight(value);
  }
  const Resize = document.defaultView?.ResizeObserver;
  if (typeof Resize !== 'function') {
    publish();
    return;
  }
  // Rely on ResizeObserver's initial borderBoxSize delivery instead of forcing
  // a synchronous offsetHeight layout flush during boot.
  let observer: ResizeObserver | null = null;
  try { observer = new Resize(entries => publish(entries, true)); scope.add(() => observer?.disconnect()); observer.observe(area); }
  catch (error) { observer?.disconnect(); ports.reportFailure(error); publish(); }
}
