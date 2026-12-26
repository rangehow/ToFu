/**
 * Lifecycle-owned scroll follow/suspend and visible block anchoring. Receives
 * viewport and layout scheduling ports; no transport or rendering.
 */
import { isHiddenByWorldWorkspace } from '../../core/world-visibility';
import { scheduleAnimationFrame } from './animation-frame-scheduler';
import type {
  ScrollAnchorPort,
  ConversationViewportOptions,
  ConversationScrollSnapshot,
} from './surface-contracts';
import { positiveInteger } from './surface-windowing';

/** All geometry corrections must finish synchronously, including under themes.
 * Prefer native `scrollTo({ behavior: 'instant' })` when available and no inline
 * smooth override is present so jumping/following never mutates `#chatContainer`
 * inline styles or invalidates styles across the entire transcript subtree.
 * Always compute `top` BEFORE calling this helper (read-before-write). */
function writeTopInstantly(viewport: HTMLElement, top: number): void {
  const value = viewport.style.getPropertyValue('scroll-behavior');
  if (value !== 'smooth' && typeof viewport.scrollTo === 'function') {
    viewport.scrollTo({ top, behavior: 'instant' as ScrollBehavior });
    return;
  }
  const priority = viewport.style.getPropertyPriority('scroll-behavior');
  viewport.style.setProperty('scroll-behavior', 'auto', 'important');
  try { viewport.scrollTop = top; }
  finally {
    if (value) viewport.style.setProperty('scroll-behavior', value, priority);
    else viewport.style.removeProperty('scroll-behavior');
  }
}

export { isHiddenByWorldWorkspace };

/**
 * Own the user's follow/suspend latch and scoped block anchor for one scroll
 * viewport. Durable Turns remain in the store; only DOM geometry lives here.
 */
export function createConversationViewportPort(
  viewport: HTMLElement,
  options: ConversationViewportOptions = {},
): ScrollAnchorPort<ConversationScrollSnapshot> & { readonly following: boolean } {
  const threshold = positiveInteger(options.nearBottomThreshold, 80);
  const scheduleAfterLayout = options.scheduleAfterLayout ?? ((callback) => {
    const view = viewport.ownerDocument.defaultView;
    if (view) return scheduleAnimationFrame(view, callback);
    let cancelled = false;
    queueMicrotask(() => { if (!cancelled) callback(); });
    return () => { cancelled = true; };
  });
  const initiallyHidden = isHiddenByWorldWorkspace(viewport);
  let following = true;
  let lastScrollTop = initiallyHidden ? 0 : viewport.scrollTop;
  let programmaticScrollTarget: number | null = null;
  let lastClientHeight = initiallyHidden ? 0 : viewport.clientHeight;
  let cachedResizeHeight = lastClientHeight;
  let touchY: number | null = null;
  let cancelScheduled: (() => void) | null = null;
  let scheduledKind: 'follow' | 'turn' | null = null;
  let disposed = false;
  let layoutEpoch = 0;
  let needsResizePin = false;

  const nearBottomAt = (top: number, height: number, distance = threshold): boolean => (
    viewport.scrollHeight - top - height <= distance
  );
  const nearBottom = (distance = threshold): boolean => (
    nearBottomAt(viewport.scrollTop, viewport.clientHeight, distance)
  );
  const cancelLayout = (): void => {
    layoutEpoch += 1;
    const cancel = cancelScheduled;
    cancelScheduled = null;
    scheduledKind = null;
    try { cancel?.(); }
    catch (error) { console.warn('[ConversationViewport] layout cancellation failed', error); }
  };
  const suspendFollow = (): void => {
    following = false;
    needsResizePin = false;
    programmaticScrollTarget = null;
    cancelLayout();
  };
  const onWheel = (event: WheelEvent): void => {
    /* The context card scrolls itself and stays pinned beside the reading, so
     * a wheel over it is no intent to leave the transcript's end. Once the
     * card cannot scroll further the wheel moves the transcript, which the
     * scroll handler judges like any other movement. */
    if ((event.target as Element | null)?.closest?.('[data-conversation-part="turn-context-card"]')) return;
    programmaticScrollTarget = null;
    if (event.deltaY < 0 || (!following && event.deltaY !== 0)) suspendFollow();
  };
  const onTouchStart = (event: TouchEvent): void => {
    programmaticScrollTarget = null;
    touchY = event.touches.item(0)?.clientY ?? null;
    if (!following && touchY !== null) cancelLayout();
  };
  const onTouchMove = (event: TouchEvent): void => {
    programmaticScrollTarget = null;
    const nextY = event.touches.item(0)?.clientY;
    if (touchY !== null && nextY !== undefined && nextY > touchY + 4) {
      suspendFollow();
    }
    if (nextY !== undefined) touchY = nextY;
  };
  const onScroll = (): void => {
    const nextTop = viewport.scrollTop;
    const currentHeight = viewport.clientHeight;
    const pendingTarget = programmaticScrollTarget;
    programmaticScrollTarget = null;
    // Browser subpixel rounding or padding-box/content-box differences can clamp
    // a programmatic tail-pin slightly below `maxTop`; recognize that settlement
    // without mistaking it for an upward reader scroll.
    if (pendingTarget !== null && following && nextTop <= pendingTarget
        && (pendingTarget - nextTop <= 2 || nearBottomAt(nextTop, currentHeight, 2))) {
      lastClientHeight = currentHeight;
      lastScrollTop = nextTop;
      return;
    }
    // Intent wins even within the near-bottom slack. An upward wheel followed
    // by a 2px scroll must not rearm the latch and fight the next stream paint.
    const delta = nextTop - lastScrollTop;
    // Retire a jump correction without suppressing a reader's single drag
    // back to the logical tail. Physical bottom alone cannot rearm follow.
    if (!following && cancelScheduled && Math.abs(delta) > 0.5) cancelLayout();
    /* Layout clamps a pinned tail when the pane grows or the transcript reflows
     * shorter, and that scroll can precede the resize observation. A clamp ends
     * at the physical bottom, which no upward reader movement does, unless the
     * pane also shrank in that layout (chrome above it grew): then the observed
     * pane height changed, which no reader movement does either. */
    const paneResized = lastClientHeight > 0 && currentHeight !== lastClientHeight;
    if (lastClientHeight === 0 || currentHeight !== lastClientHeight) {
      cachedResizeHeight = currentHeight;
    }
    lastClientHeight = currentHeight;
    const nearOne = delta < -0.5 && following ? nearBottomAt(nextTop, currentHeight, 1) : false;
    if (delta < -0.5 && !(following && (nearOne || paneResized))) suspendFollow();
    else if (delta > 0.5 && nearBottomAt(nextTop, currentHeight)
      && (options.canFollowLatest?.() ?? true)) following = true;
    else if (delta < -0.5 && following && paneResized && !nearOne) needsResizePin = true;
    lastScrollTop = nextTop;
  };
  const onKeyDown = (event: KeyboardEvent): void => {
    if (event.defaultPrevented) return;
    const target = event.target as Element | null;
    if (target?.closest?.('input, textarea, select, [contenteditable]:not([contenteditable="false"])')) return;
    programmaticScrollTarget = null;
    if (['ArrowUp', 'PageUp', 'Home'].includes(event.key)
      || (event.key === ' ' && event.shiftKey)
      || (!following && ['ArrowDown', 'PageDown', 'End', ' '].includes(event.key))) suspendFollow();
  };
  viewport.addEventListener('wheel', onWheel, { passive: true });
  viewport.addEventListener('touchstart', onTouchStart, { passive: true });
  viewport.addEventListener('touchmove', onTouchMove, { passive: true });
  viewport.addEventListener('scroll', onScroll, { passive: true });
  viewport.addEventListener('keydown', onKeyDown);

  const writeBottom = (knownClientHeight?: number): void => {
    if (disposed || !following) return;
    if (isHiddenByWorldWorkspace(viewport)) {
      needsResizePin = true;
      return;
    }
    needsResizePin = false;
    const scrollHeight = viewport.scrollHeight;
    const clientHeight = typeof knownClientHeight === 'number'
      && Number.isFinite(knownClientHeight) && knownClientHeight >= 0
      ? knownClientHeight
      : (cachedResizeHeight = lastClientHeight = viewport.clientHeight);
    const maxTop = Math.max(0, scrollHeight - clientHeight);
    const currentTop = viewport.scrollTop;
    if (Math.abs(currentTop - maxTop) <= 0.5) {
      programmaticScrollTarget = null;
      lastScrollTop = currentTop;
      return;
    }
    programmaticScrollTarget = maxTop;
    writeTopInstantly(viewport, maxTop);
    // Record maxTop directly instead of reading viewport.scrollTop right after
    // writing, which forces a synchronous layout flush on content-visibility turns.
    lastScrollTop = maxTop;
  };
  /* Chrome around the pane (a composer notice rendered after the commit, the
   * project strip above it, the window) resizes it without a Surface write.
   * Observations arrive after layout and before paint, so a followed tail is
   * re-pinned in the frame that first shows the new geometry; the next-frame
   * correction painted one frame with the tail clipped. Pinning here also
   * records the offset a growing pane clamps, which is not reader intent. */
  const pinOnResize = (height: number): void => {
    if (!following || !(options.canFollowLatest?.() ?? true)) return;
    writeBottom(height);
    if (!needsResizePin && cancelScheduled && scheduledKind === 'follow') cancelLayout();
  };
  const Resize = viewport.ownerDocument.defaultView?.ResizeObserver;
  const paneResize = Resize ? new Resize((entries) => {
    if (disposed) return;
    if (entries && entries.length > 0) {
      const rawHeight = entries[0]?.contentRect?.height;
      if (typeof rawHeight === 'number' && Number.isFinite(rawHeight)) {
        const prevHeight = cachedResizeHeight;
        if (rawHeight <= 0) {
          cachedResizeHeight = 0;
          lastClientHeight = 0;
          needsResizePin = false;
          return;
        }
        // Keep floating-point contentRect.height separate from integer padding-box
        // `lastClientHeight` so `onScroll` never treats a fractional/padding diff
        // as a pane resize and snaps upward reader scrolls back to bottom.
        cachedResizeHeight = rawHeight;
        if (rawHeight === prevHeight && !needsResizePin) return;
        needsResizePin = false;
        pinOnResize(rawHeight);
        return;
      }
    }
    const measured = viewport.clientHeight;
    cachedResizeHeight = measured;
    lastClientHeight = measured;
    pinOnResize(measured);
  }) : null;
  paneResize?.observe(viewport);
  const followLatest = (force = true, defer = false): void => {
    if (disposed || (!force && (!following || !(options.canFollowLatest?.() ?? true)))) return;
    if (!following) cancelLayout();
    following = true;
    // Streaming tail follow (force = false) and deferred reset follow (defer = true)
    // run directly after DOM writes in commitLatest; reading scrollHeight/clientHeight
    // synchronously there forces a layout reflow. Defer to the single post-layout
    // frame (and pre-paint paneResize), preserving immediate pinning when forced without defer.
    if (force && !defer) writeBottom();
    // One deferred layout write per frame, regardless of stream burst size.
    if (cancelScheduled) return;
    const epoch = ++layoutEpoch;
    const cancel = scheduleAfterLayout(() => {
      if (disposed || epoch !== layoutEpoch) return;
      cancelScheduled = null;
      scheduledKind = null;
      layoutEpoch += 1;
      writeBottom();
    });
    if (epoch === layoutEpoch) {
      cancelScheduled = cancel;
      scheduledKind = 'follow';
    }
  };

  return {
    get following() { return following; },
    isNearBottom: nearBottom,
    cachedClientHeight: () => (cachedResizeHeight > 0 ? cachedResizeHeight : (lastClientHeight > 0 ? lastClientHeight : null)),
    scrollToTurn(root, turnId, onScroll, target) {
      if (disposed || !viewport.contains(root)) return false;
      const findTurn = (): HTMLElement | undefined => {
        for (const node of root.querySelectorAll<HTMLElement>('[data-turn-id]')) {
          if (node.dataset.turnId === turnId) return node;
        }
        return undefined;
      };
      // A question target aligns its own block (opening any disclosure that folds it) instead of the
      // Turn's first line; a Turn whose question block is not mounted still aligns the Turn.
      const findBlock = (turn: HTMLElement): HTMLElement | undefined => {
        if (!target) return undefined;
        for (const node of turn.querySelectorAll<HTMLElement>('[data-guidance-id]')) {
          if (node.dataset.guidanceId === target.guidanceId) return node;
        }
        return undefined;
      };
      const findTarget = (): HTMLElement | undefined => {
        const turn = findTurn();
        return turn ? findBlock(turn) ?? turn : undefined;
      };
      const turn = findTurn();
      if (!turn) return false;
      const block = findBlock(turn);
      if (block) {
        for (let node = block.parentElement; node && node !== turn; node = node.parentElement) {
          if (node instanceof HTMLDetailsElement && !node.open) node.open = true;
        }
        for (const marked of root.querySelectorAll<HTMLElement>('[data-reveal-highlight]')) delete marked.dataset.revealHighlight;
        block.dataset.revealHighlight = 'question';
        const settle = (event: Event): void => {
          if (event.target !== block) return;
          block.removeEventListener('animationend', settle);
          delete block.dataset.revealHighlight;
        };
        block.addEventListener('animationend', settle);
      }
      suspendFollow();
      const align = (): void => {
        const target = findTarget();
        if (!target || !viewport.contains(root)) return;
        // Exact navigation must not race instant anchor corrections with a
        // native smooth animator. Only this viewport moves, never the page.
        const rawTop = viewport.scrollTop + target.getBoundingClientRect().top
          - viewport.getBoundingClientRect().top - viewport.clientTop;
        const scrollHeight = viewport.scrollHeight;
        const clientHeight = (lastClientHeight = viewport.clientHeight);
        const targetTop = Math.max(0, Math.min(rawTop, Math.max(0, scrollHeight - clientHeight)));
        writeTopInstantly(viewport, targetTop);
        // Record targetTop directly instead of reading viewport.scrollTop right after
        // writing, which forces a synchronous layout flush on content-visibility turns.
        lastScrollTop = targetTop;
        onScroll?.();
      };
      align();
      // Content-visibility and newly mounted leaves settle at the next layout.
      // Reuse the sole layout slot: reader intent, Latest, another jump and
      // disposal all retire this delivery, even if cancellation is best-effort.
      const epoch = ++layoutEpoch;
      const cancel = scheduleAfterLayout(() => {
        if (disposed || epoch !== layoutEpoch) return;
        cancelScheduled = null;
        scheduledKind = null;
        layoutEpoch += 1;
        align();
      });
      if (epoch === layoutEpoch) {
        cancelScheduled = cancel;
        scheduledKind = 'turn';
      }
      return true;
    },
    capture(root) {
      /* While following the tail, restore() always re-pins to the bottom and
       * never reads the anchor, so the visible-content geometry scan is skipped for
       * the common streaming case. */
      if (following) return { following: true, scrollTop: lastScrollTop };
      const viewportTop = viewport.getBoundingClientRect().top;
      let anchor: HTMLElement | undefined;
      let anchorBounds: DOMRect | undefined;
      for (const node of root.querySelectorAll<HTMLElement>('[data-turn-id]')) {
        const bounds = node.getBoundingClientRect();
        if (bounds.bottom <= viewportTop + 1) continue;
        anchor = node;
        anchorBounds = bounds;
        break;
      }
      const turn = anchor;
      const turnBounds = anchorBounds;
      // Turn tops cannot preserve the reader's position when earlier blocks
      // mount inside that same Turn. Prefer the first visible keyed leaf.
      if (turn) {
        for (const node of turn.querySelectorAll<HTMLElement>('[data-block-id]')) {
          if (node.hidden) continue;
          const bounds = node.getBoundingClientRect();
          if (bounds.bottom <= viewportTop + 1) continue;
          anchor = node;
          anchorBounds = bounds;
          break;
        }
      }
      return {
        following,
        scrollTop: viewport.scrollTop,
        ...(turn?.dataset.turnId ? {
          anchorTurnId: turn.dataset.turnId,
          anchorPresentationId: turn.dataset.presentationId,
          anchorBlockId: anchor?.dataset.blockId,
          anchorOffset: anchorBounds!.top - viewportTop,
          anchorTurnOffset: turnBounds!.top - viewportTop,
        } : {}),
      };
    },
    restore(root, snapshot) {
      if (disposed) return;
      if (snapshot.following && following) {
        followLatest(false);
        return;
      }
      if (following || !snapshot.anchorTurnId) return;
      let anchor: HTMLElement | undefined;
      for (const node of root.querySelectorAll<HTMLElement>('[data-turn-id]')) {
        if (snapshot.anchorPresentationId
          ? node.dataset.presentationId !== snapshot.anchorPresentationId
          : node.dataset.turnId !== snapshot.anchorTurnId) continue;
        anchor = node;
        break;
      }
      if (!anchor) return;
      let previousOffset = snapshot.anchorTurnOffset ?? snapshot.anchorOffset ?? 0;
      // Block IDs may repeat in other Turns/presentations. Match only inside
      // the captured owner and retain its Turn as fallback if the leaf vanished.
      if (snapshot.anchorBlockId) {
        for (const node of anchor.querySelectorAll<HTMLElement>('[data-block-id]')) {
          if (node.dataset.blockId !== snapshot.anchorBlockId || node.hidden) continue;
          anchor = node;
          previousOffset = snapshot.anchorOffset ?? 0;
          break;
        }
      }
      const nextOffset = anchor.getBoundingClientRect().top
        - viewport.getBoundingClientRect().top;
      const correction = nextOffset - previousOffset;
      // Native scroll anchoring adjusts during the layout just forced. When it
      // moved the viewport, it holds the reader: its anchor may differ from
      // this leaf by a few pixels, and any write here (even a no-op) cancels
      // in-flight smooth or momentum scrolling. Correct fully only where the
      // browser could not anchor: scroll offset 0, opted out or unsupported.
      const currentTop = viewport.scrollTop;
      const nativelyAnchored = Math.abs(currentTop - snapshot.scrollTop) > 0.5;
      const readClientHeight = (): number => (
        lastClientHeight > 0 ? lastClientHeight : (lastClientHeight = viewport.clientHeight)
      );
      let cachedHeight: number | undefined;
      const tolerance = nativelyAnchored ? (cachedHeight = readClientHeight()) / 2 : 0.5;
      if (Math.abs(correction) > tolerance) {
        const scrollHeight = viewport.scrollHeight;
        const clientHeight = cachedHeight ?? readClientHeight();
        const targetTop = Math.max(
          0,
          Math.min(currentTop + correction, Math.max(0, scrollHeight - clientHeight)),
        );
        writeTopInstantly(viewport, targetTop);
        // Record targetTop directly instead of reading viewport.scrollTop right after
        // writing, which forces a synchronous layout flush on content-visibility turns.
        lastScrollTop = targetTop;
      } else {
        lastScrollTop = currentTop;
      }
    },
    suspendFollow,
    followLatest(_root, intent) { followLatest(intent?.force !== false, intent?.defer === true); },
    dispose() {
      if (disposed) return;
      disposed = true;
      paneResize?.disconnect();
      cancelLayout();
      viewport.removeEventListener('wheel', onWheel);
      viewport.removeEventListener('touchstart', onTouchStart);
      viewport.removeEventListener('touchmove', onTouchMove);
      viewport.removeEventListener('scroll', onScroll);
      viewport.removeEventListener('keydown', onKeyDown);
    },
  };
}
