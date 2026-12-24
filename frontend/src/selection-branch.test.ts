// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import { createSelectionBranch } from './selection-branch';
import { createSelectionPopup } from './selection-popup';
import type { Translator } from './i18n';

describe('selected passage branch handoff', () => {
  it('enters only the acknowledged lane, after creation settles', async () => {
    let acknowledge!: (value: { lane: { laneId: string } }) => void;
    const open = vi.fn();
    const create = vi.fn(() => new Promise<{ lane: { laneId: string } }>(resolve => { acknowledge = resolve; }));
    const completion = createSelectionBranch({ create, isCurrent: () => true, open, error: vi.fn() });
    expect(open).not.toHaveBeenCalled();
    acknowledge({ lane: { laneId: 'server-lane' } });
    expect(await completion).toBe(true);
    expect(open).toHaveBeenCalledExactlyOnceWith('server-lane');
    expect(create).toHaveBeenCalledOnce();
  });
  it('does not change the composer after the user navigates away', async () => {
    const open = vi.fn(), error = vi.fn();
    expect(await createSelectionBranch({ create: async () => ({ lane: { laneId: 'old-chat' } }), isCurrent: () => false, open, error })).toBe(true);
    expect(open).not.toHaveBeenCalled();
    expect(error).not.toHaveBeenCalled();
  });
  it('keeps a rejected creation retryable and reports the real error', async () => {
    const failure = new Error('Revision conflict');
    const open = vi.fn(), error = vi.fn();
    expect(await createSelectionBranch({ create: async () => { throw failure; }, isCurrent: () => true, open, error })).toBe(false);
    expect(open).not.toHaveBeenCalled();
    expect(error).toHaveBeenCalledExactlyOnceWith(failure);
  });
  it('does not create a second lane after an acknowledged presentation failure', async () => {
    const failure = new Error('Surface unavailable'), error = vi.fn();
    expect(await createSelectionBranch({ create: async () => ({ lane: { laneId: 'created' } }), isCurrent: () => true, open: () => { throw failure; }, error })).toBe(true);
    expect(error).toHaveBeenCalledExactlyOnceWith(failure);
  });
});

function spyStyleWrites(style: CSSStyleDeclaration, props: readonly string[], events: string[]) {
  const proto = Object.getPrototypeOf(style);
  for (const prop of props) {
    const desc = Object.getOwnPropertyDescriptor(style, prop) ?? Object.getOwnPropertyDescriptor(proto, prop);
    Object.defineProperty(style, prop, {
      configurable: true,
      get() { return desc?.get?.call(style) ?? ''; },
      set(value: string) {
        events.push(`write:${prop}=${value}`);
        desc?.set?.call(style, value);
      },
    });
  }
}

describe('selection popup two-phase placement', () => {
  it('completes all geometry reads before writing left/top and skips unchanged rewrites', () => {
    const message = document.createElement('div');
    message.className = 'message';
    message.dataset.turnId = 'turn-1';
    const content = document.createElement('div');
    content.className = 'message-content';
    const text = document.createTextNode('Selected passage');
    content.append(text);
    message.append(content);
    document.body.append(message);

    const frames: FrameRequestCallback[] = [];
    const origRaf = window.requestAnimationFrame;
    const origCaf = window.cancelAnimationFrame;
    const origGetSelection = window.getSelection;
    window.requestAnimationFrame = cb => { frames.push(cb); return frames.length; };
    window.cancelAnimationFrame = () => {};

    const controller = createSelectionPopup({
      t: ((key: string) => `label:${key}`) as Translator,
      conversationId: () => 'conv-1',
      quote: vi.fn(),
      branch: vi.fn(async () => true),
    });

    const events: string[] = [];
    const lineRect = { left: 200, right: 360, top: 300, bottom: 320, width: 160, height: 20 } as DOMRect;
    const boundsRect = { left: 180, right: 360, top: 260, bottom: 320, width: 180, height: 60 } as DOMRect;
    const range = {
      startContainer: text,
      startOffset: 0,
      endContainer: text,
      endOffset: 8,
      toString: () => 'Selected',
      cloneRange: () => range,
      getClientRects: () => { events.push('read:clientRects'); return [lineRect] as unknown as DOMRectList; },
      getBoundingClientRect: () => { events.push('read:rangeBounds'); return boundsRect; },
    } as unknown as Range;
    window.getSelection = () => ({
      rangeCount: 1,
      isCollapsed: false,
      focusNode: text,
      focusOffset: 8,
      toString: () => 'Selected',
      getRangeAt: () => range,
      removeAllRanges: vi.fn(),
    }) as unknown as Selection;

    try {
      const popup = document.querySelector<HTMLElement>('.selection-popup')!;
      popup.getBoundingClientRect = () => {
        events.push('read:popupBounds');
        return { left: 0, top: 0, right: 120, bottom: 40, width: 120, height: 40 } as DOMRect;
      };
      spyStyleWrites(popup.style, ['left', 'top'], events);

      document.dispatchEvent(new Event('selectionchange'));
      frames.splice(0).forEach(cb => cb(0));

      expect(popup.hidden).toBe(false);
      // Centered on lineRect (200 + 80 - 60 = 220), placed above boundsRect (260 - 40 - 8 = 212).
      expect(popup.style.left).toBe('220px');
      expect(popup.style.top).toBe('212px');

      const firstWrite = events.findIndex(entry => entry.startsWith('write:'));
      const lastRead = events.reduce((acc, entry, idx) => (entry.startsWith('read:') ? idx : acc), -1);
      expect(firstWrite).toBeGreaterThan(-1);
      expect(lastRead).toBeLessThan(firstWrite);

      // Re-positioning with identical geometry writes neither left nor top.
      events.length = 0;
      window.dispatchEvent(new Event('tofu:language-change'));
      expect(events.filter(entry => entry.startsWith('write:'))).toEqual([]);
      expect(popup.style.left).toBe('220px');
      expect(popup.style.top).toBe('212px');
    } finally {
      controller.destroy();
      message.remove();
      window.requestAnimationFrame = origRaf;
      window.cancelAnimationFrame = origCaf;
      window.getSelection = origGetSelection;
    }
  });
});
