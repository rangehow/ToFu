/** Composer depth projection: native keyboard range, continuous pointer preview,
 * discrete commit through selectThinkingDepth. No persistence or provider policy.
 * Entries: createThinkingDepthSlider, and effectiveThinkingDepth — the one rule
 * for the rung a turn submits. Dependencies: DOM, localization, commit port. */
// Rolling-upgrade fallback only. Current backends supply the complete ladder.
import {
  THINKING_DEPTH_LEVELS,
  THINKING_DEPTH_LABELS,
  projectReasoningControl,
  displayThinkingDepth,
  effectiveThinkingDepth,
  paintedRung,
  restoredDepth,
  selectableLevels,
  type ThinkingDepth,
  type ReasoningControl,
  type DepthOptions,
} from './thinking-depth-policy';
export {
  THINKING_DEPTH_LEVELS,
  THINKING_DEPTH_LABELS,
  projectReasoningControl,
  displayThinkingDepth,
  effectiveThinkingDepth,
  type ThinkingDepth,
  type ReasoningControl,
  type DepthOptions,
};
export function createThinkingDepthSlider(ports: {
  document: Document;
  translate: (key: string) => string;
  commit: (depth: ThinkingDepth) => void;
}) {
  let committed: string = 'medium';
  let levels: readonly string[] = THINKING_DEPTH_LEVELS;
  let selectable: readonly string[] = THINKING_DEPTH_LEVELS;
  const maxIndex = () => Math.max(1, levels.length - 1);
  let defaultDepth: string | null | undefined;
  let notice = '';
  let restoration: DepthOptions['restoration'] | undefined;
  const committedIndex = () => Math.max(0, levels.indexOf(
    paintedRung(committed, selectable, defaultDepth, restoration)));
  let position = 2;
  let enabled = false;
  let canPersist = false;
  let persistent = false;
  let drag: {
    input: HTMLInputElement; pointerId: number; cancelled: boolean;
    left: number; span: number; grabOffset: number; coordinateDriven: boolean;
  } | null = null;
  const controls = () => Array.from(ports.document.querySelectorAll<HTMLElement>('[data-thinking-depth-slider]'));
  const clamp = (value: number) => Number.isFinite(value) ? Math.max(0, Math.min(levels.length - 1, value)) : committedIndex();
  const depthAt = (value: number) => levels[Math.round(clamp(value))];

  function localize() {
    paint(position);
  }
  function paint(value: number, source?: HTMLInputElement) {
    position = clamp(value);
    const depth = depthAt(position);
    const resolved = paintedRung(committed, selectable, defaultDepth, restoration);
    const mapped = !drag && committed !== 'default' && !selectable.includes(committed)
      && selectable.includes(resolved) && depth === resolved;
    const displayDepth = mapped ? resolved
      : !drag && position === committedIndex() && resolved === 'default' ? 'default' : depth;
    /* When the server restoration table maps a cross-model depth (e.g. Max →
     * xHigh on Gemini 4 Neon) onto a concrete selectable rung of this route,
     * show that active executable rung honestly as available instead of
     * flagging it "Unavailable", while still keeping `committed` intact so
     * switching back to a wider ladder restores the original preference. */
    const available = mapped || selectable.includes(depth);
    // The declared default is a marked rung, not a separate choice.
    const defaultIndex = defaultDepth && selectable.includes(defaultDepth) ? levels.indexOf(defaultDepth) : -1;
    const marker = available && displayDepth === defaultDepth && defaultIndex >= 0
      ? ` · ${ports.translate('mobile.default')}` : '';
    const display = (THINKING_DEPTH_LABELS[displayDepth] || displayDepth) + marker;
    const label = (THINKING_DEPTH_LABELS[displayDepth] ? ports.translate(`mobile.${displayDepth}`) : displayDepth)
      + marker + (available ? '' : ` — ${ports.translate('mobile.depthUnavailable')}`);
    for (const control of controls()) {
      const input = control.querySelector<HTMLInputElement>('input[type="range"]');
      if (!input) continue;
      let toggle = control.querySelector<HTMLButtonElement>('[data-depth-persistent]');
      if (canPersist && !toggle) {
        toggle = ports.document.createElement('button');
        toggle.type = 'button';
        toggle.className = 'depth-persistent';
        toggle.dataset.depthPersistent = '';
        toggle.append(ports.document.createElement('span'), ports.document.createElement('small'));
        control.append(toggle);
      }
      if (toggle) {
        toggle.hidden = !canPersist;
        toggle.setAttribute('aria-pressed', String(persistent));
        const title = ports.translate('mobile.persistent');
        const hint = ports.translate('mobile.persistentHint');
        if (toggle.firstElementChild?.textContent !== title) toggle.firstElementChild!.textContent = title;
        if (toggle.lastElementChild?.textContent !== hint) toggle.lastElementChild!.textContent = hint;
      }
      const valueEl = control.querySelector<HTMLElement>('[data-depth-value]');
      let note = control.querySelector<HTMLElement>('[data-depth-notice]');
      if (!note) {
        note = ports.document.createElement('p'); note.dataset.depthNotice = '';
        note.className = 'depth-slider-notice'; note.setAttribute('role', 'status');
        control.append(note);
      }
      note.textContent = notice ? ports.translate(notice) : '';
      note.hidden = !notice;
      control.style.setProperty('--depth-step-count', String(maxIndex()));
      for (const dots of control.querySelectorAll<HTMLElement>('.depth-slider-dots')) {
        if (dots.childElementCount !== levels.length) {
          dots.replaceChildren(...levels.map((_, index) => {
            const dot = ports.document.createElement('span');
            dot.style.setProperty('--i', String(index));
            return dot;
          }));
        }
        Array.from(dots.children).forEach((dot, index) => dot.toggleAttribute('data-default', index === defaultIndex));
      }
      const visibleValue = persistent ? THINKING_DEPTH_LABELS.persistent : available ? display : `${display} — ${ports.translate('mobile.depthUnavailable')}`;
      if (valueEl && valueEl.textContent !== visibleValue) valueEl.textContent = visibleValue;
      input.max = String(Math.max(0, levels.length - 1));
      control.dataset.depthAvailable = String(available);
      const step = drag && !drag.cancelled ? 'any' : '1';
      if (input.step !== step) input.step = step;
      // Fractional pointer position drives the native thumb, fill and the
      // rounded effort label together; native input events keep their value.
      if (input !== source && input.value !== String(position)) input.value = String(position);
      input.disabled = persistent || !enabled;
      if (input.getAttribute('aria-valuetext') !== label) input.setAttribute('aria-valuetext', label);
      control.style.setProperty('--depth-fraction', String(position / maxIndex()));
    }
  }
  function dragging(event: Event) {
    return !!drag && !drag.cancelled && event.target === drag.input;
  }
  function target(event: Event) {
    const input = event.target as HTMLInputElement | null;
    return input?.matches?.('[data-thinking-depth-slider] input[type="range"]') ? input : null;
  }
  function begin(event: PointerEvent) {
    const input = target(event);
    if (!input || persistent || !enabled || event.button !== 0 || event.isPrimary === false) return;
    if (drag && !drag.cancelled) return;

    input.focus({ preventScroll: true });
    // Cache geometry once per gesture, not on every move. Native touch ranges
    // have an activation dead zone even with step=any; capture bypasses it.
    const rect = input.getBoundingClientRect();
    const thumb = parseFloat(ports.document.defaultView?.getComputedStyle(input)
      .getPropertyValue('--depth-thumb-size') || '26');
    const left = rect.left + thumb / 2;
    const span = Math.max(1, rect.width - thumb);
    const committedCenter = left + span * committedIndex() / maxIndex();
    // ClientX may lag the native 'any' value when the browser's own gesture
    // pre-renders the press, so the grab anchor follows the snapped value.
    const center = rect.width > thumb ? left + span * Number(input.value) / maxIndex() : committedCenter;
    const grabbed = rect.width <= thumb || Math.abs(event.clientX - center) <= thumb / 2 || Math.abs(event.clientX - committedCenter) <= thumb / 2;
    const grabOffset = grabbed ? event.clientX - center : 0;
    drag = { input, pointerId: event.pointerId, cancelled: false, left, span, grabOffset,
      coordinateDriven: rect.width > thumb };
    input.setPointerCapture?.(event.pointerId);
    event.preventDefault();
    // Zero-layout test DOMs can still exercise native input/change separately.
    if (rect.width > thumb) move(event);
    else paint(Number(input.value), input);
  }
  function move(event: PointerEvent) {
    if (!drag || drag.cancelled || drag.pointerId !== event.pointerId) return;
    // We prevented the browser's native drag, so update the actual range as
    // well as its fill. Setting value does not dispatch a native input event;
    // geometry remains the one snapshot captured at pointerdown.
    paint((event.clientX - drag.left - drag.grabOffset) / drag.span * maxIndex());
  }
  function releaseCapture(input: HTMLInputElement | null, pointerId: number) {
    if (input?.hasPointerCapture?.(pointerId)) input.releasePointerCapture(pointerId);
  }
  function preview(event: Event) {
    const input = target(event);
    if (!input || persistent || !enabled) return;
    if (dragging(event) && drag?.coordinateDriven) {
      // Touch engines may also emit a native input after pointermove. Keep
      // the captured position authoritative for both native thumb and fill.
      paint(position);
      return;
    }
    if (drag?.cancelled) {
      if (input === drag.input) { paint(committedIndex()); return; }
    } else if (drag && input !== drag.input) return;
    // Outside a captured pointer gesture the browser's native integer input
    // (keyboard, IME, assistive tech) is authoritative. Round anyway: the
    // input's step may still be 'any' from a cancelled gesture that never
    // got its restore paint.
    paint(drag ? Number(input.value) : Math.round(Number(input.value)), input);
  }
  function finish(input: HTMLInputElement) {
    const active = drag;
    const cancelled = active?.cancelled;
    // Capture the candidate before repainting: paint changes position and
    // input.value. Reading afterward would always recommit the old depth.
    const value = active && !cancelled && input === active.input ? position : Number(input.value);
    drag = null;
    if (active) releaseCapture(active.input, active.pointerId);
    if (cancelled || persistent || !enabled) { paint(committedIndex()); return; }
    const depth = depthAt(value);
    if (!selectable.includes(depth) || depth === committed) { paint(committedIndex()); return; }
    committed = depth;
    paint(committedIndex());
    ports.commit(depth as ThinkingDepth);
  }
  function change(event: Event) {
    if (dragging(event) && drag?.coordinateDriven) return;
    const input = target(event);
    if (input) finish(input);
  }
  function release(event: PointerEvent) {
    // Also finish a drag released outside the element or with no native change
    // (e.g. a click on the current thumb). A later native change is idempotent.
    if (drag && drag.pointerId === event.pointerId) finish(drag.input);
  }
  function cancel(event: Event) {
    if (!target(event) && !drag) return;
    if (drag) drag.cancelled = true;
    paint(committedIndex());
    releaseCapture(drag?.input ?? null, drag?.pointerId ?? -1);
  }
  function restore() {
    // A cancelled gesture still owns the control: re-anchor integer stepping
    // and the committed value or the next native gesture starts elsewhere.
    if (drag) { releaseCapture(drag.input, drag.pointerId); drag = null; }
    paint(committedIndex());
  }
  function pointercancel(event: PointerEvent) {
    // Keep the cancelled record so the dead pointer's late input/change/
    // pointerup stragglers stay suppressed until a fresh gesture drains it.
    if (drag && drag.pointerId === event.pointerId) cancel(event);
  }
  function keydown(event: KeyboardEvent) {
    if (event.key === 'Escape' && target(event)) cancel(event);

    if (target(event) && drag
        && ['ArrowLeft', 'ArrowRight', 'ArrowUp', 'ArrowDown', 'Home', 'End', 'PageUp', 'PageDown'].includes(event.key)) {
      // A keyboard gesture starts a fresh integer interaction, even if a
      // cancelled pointer never released or another pointer is still held.
      restore();
    }
  }
  function togglePersistent(event: MouseEvent) {
    if (!canPersist || !(event.target as Element)?.closest?.('[data-depth-persistent]')) return;
    persistent = !persistent;
    restore();
    ports.commit(persistent ? 'persistent' : committed);
  }
  ports.document.addEventListener('click', togglePersistent);
  ports.document.defaultView?.addEventListener('tofu:language-change', localize);
  ports.document.defaultView?.addEventListener('blur', cancel);
  ports.document.addEventListener('pointerdown', begin);

  ports.document.addEventListener('pointermove', move);
  ports.document.addEventListener('lostpointercapture', pointercancel);
  ports.document.addEventListener('focusout', cancel);
  ports.document.addEventListener('input', preview);
  ports.document.addEventListener('change', change);
  ports.document.addEventListener('pointerup', release);
  ports.document.addEventListener('pointercancel', pointercancel);
  ports.document.addEventListener('keydown', keydown);
  localize();
  return {
    sync(depth: string | null | undefined, capable: boolean | DepthOptions) {
      const legacy = typeof capable === 'boolean';
      const nextCanPersist = !legacy && capable.persistent === true;
      const nextPersistent = nextCanPersist && depth === 'persistent';
      // Keep the prior fixed choice only for a live toggle on the same ladder.
      // Reloading a saved Persistent turn uses the route default on switch-off.
      const unchangedMode = persistent === nextPersistent && canPersist === nextCanPersist;
      defaultDepth = legacy ? undefined : capable.defaultDepth;
      notice = legacy ? '' : capable.notice ?? '';
      const offered = legacy ? THINKING_DEPTH_LEVELS : [...new Set(capable.levels)];
      const nextSelectable = selectableLevels(offered);
      const sameLadder = selectable.length === nextSelectable.length
        && selectable.every((value, index) => value === nextSelectable[index]);
      const nextCommitted = depth === 'persistent'
        ? nextPersistent && persistent && sameLadder ? committed : 'default'
        : legacy ? displayThinkingDepth(depth) : depth || 'default';
      canPersist = nextCanPersist;
      persistent = nextPersistent;
      const nextEnabled = legacy ? capable : capable.available !== false && nextSelectable.length > 1;
      // Background toolbar refreshes often re-project identical state. They
      // must not cancel pointer capture or snap an in-progress gesture back.
      const unchanged = unchangedMode && sameLadder && committed === nextCommitted && enabled === nextEnabled;
      if (unchanged && drag && !drag.cancelled) return;
      if (drag) drag.cancelled = true;
      releaseCapture(drag?.input ?? null, drag?.pointerId ?? -1);
      selectable = nextSelectable;
      // Renderer-only, verbatim intent. committed is always the saved depth,
      // never rewritten by the render path. A depth the current ladder cannot
      // select stays committed: the server restoration table maps it onto an
      // executable rung when one exists (parked, flagged); only an unmapped
      // depth is appended as an unavailable, flagged rung. sync() persists
      // nothing: persistence is gesture-only (finish), so the
      // choice survives a later rebinding back to a ladder that can
      // represent it.
      committed = nextCommitted;
      restoration = legacy ? undefined : capable.restoration;
      const resolved = paintedRung(committed, selectable, defaultDepth, restoration);
      const hasMappedRung = committed !== 'default' && !selectable.includes(committed) && selectable.includes(resolved);
      /* levels drive the native range's indices. The native ladder excludes
       * the non-positional 'default' intent (it paints on the declared
       * default rung), so a mapped replacement's index aligns with the
       * physical thumb. */
      levels = committed === 'default' || selectable.includes(committed)
        || hasMappedRung
        ? selectable : [...selectable, committed];
      const unavailable = committed !== 'default' && !selectable.includes(committed) && !hasMappedRung;
      const visible = legacy ? capable : capable.visible !== false || unavailable;
      enabled = nextEnabled;
      for (const id of ['thinkingDepthSection', 'mobileDepthSection']) {
        const section = ports.document.getElementById(id);
        if (section) section.style.display = visible ? '' : 'none';
      }
      paint(committedIndex());
    },
    destroy() {
      releaseCapture(drag?.input ?? null, drag?.pointerId ?? -1);
      drag = null;
      paint(committedIndex());
      ports.document.defaultView?.removeEventListener('tofu:language-change', localize);
      ports.document.defaultView?.removeEventListener('blur', cancel);
      ports.document.removeEventListener('click', togglePersistent);
      ports.document.removeEventListener('pointerdown', begin);

      ports.document.removeEventListener('pointermove', move);
      ports.document.removeEventListener('lostpointercapture', pointercancel);
      ports.document.removeEventListener('focusout', cancel);
      ports.document.removeEventListener('input', preview);
      ports.document.removeEventListener('change', change);
      ports.document.removeEventListener('pointerup', release);
      ports.document.removeEventListener('pointercancel', pointercancel);
      ports.document.removeEventListener('keydown', keydown);
    },
  };
}
