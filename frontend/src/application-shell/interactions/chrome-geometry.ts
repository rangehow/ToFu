/** Coalesced chat scroll and composer-height projection. Observer failure rolls back its own resource; teardown fences queued deliveries. */
import type { LifecycleScope } from '../../lifecycle';
export interface ChromeGeometryPorts {
  updateActiveTurn(): void;
  updateScrollButton(): void;
  reportFailure(error: unknown): void;
}
export function installChromeGeometry(scope: LifecycleScope, document: Document, ports: ChromeGeometryPorts): void {
  let frame = 0;
  let postPaintTimer: ReturnType<typeof setTimeout> | null = null;
  scope.add(() => {
    if (postPaintTimer !== null) {
      clearTimeout(postPaintTimer);
      postPaintTimer = null;
    }
  });
  const chat = document.getElementById('chatContainer');
  if (chat) scope.listen(chat, 'scroll', () => {
    if (frame || postPaintTimer !== null) return;
    // Run scroll-geometry reads in the task immediately after the current
    // animation frame paints, rather than inside the same rAF callback right
    // after surface-residency DOM writes (which forces a full synchronous
    // Blink style recalc + layout before paint).
    frame = scope.frame(() => {
      frame = 0;
      if (scope.signal.aborted) return;
      postPaintTimer = setTimeout(() => {
        postPaintTimer = null;
        if (scope.signal.aborted) return;
        ports.updateActiveTurn();
        ports.updateScrollButton();
      }, 0);
    });
  }, { passive: true });
  const area = document.querySelector<HTMLElement>('.input-area');
  const wrapper = document.querySelector<HTMLElement>('.chat-wrapper');
  if (!area || !wrapper) return;
  const previous = wrapper.style.getPropertyValue('--input-area-h');
  const priority = wrapper.style.getPropertyPriority('--input-area-h');
  scope.add(() => { if (previous) wrapper.style.setProperty('--input-area-h', previous, priority); else wrapper.style.removeProperty('--input-area-h'); });
  function publish(entries?: readonly ResizeObserverEntry[]) {
    if (scope.signal.aborted || !area || !wrapper) return;
    const observed = entries?.[0]?.borderBoxSize?.[0]?.blockSize;
    const height = typeof observed === 'number' && Number.isFinite(observed)
      ? Math.round(observed) : area.offsetHeight;
    const value = `${height}px`;
    if (wrapper.style.getPropertyValue('--input-area-h') === value) return;
    // Read scroll geometry before writing the ancestor custom property so
    // updateScrollButton() never forces a full-chat style recalc + layout.
    ports.updateScrollButton();
    wrapper.style.setProperty('--input-area-h', value);
  }
  publish();
  const Resize = document.defaultView?.ResizeObserver;
  if (!Resize) return;
  let observer: ResizeObserver | null = null;
  try { observer = new Resize(publish); scope.add(() => observer?.disconnect()); observer.observe(area); }
  catch (error) { observer?.disconnect(); ports.reportFailure(error); }
}
