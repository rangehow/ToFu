// @vitest-environment jsdom
import { expect, it } from 'vitest';
import { createAnchoredDisclosure, positionDisclosure } from './disclosure';

it('opens on the first enabled control that is rendered, skipping hidden ones', () => {
  const anchor = document.createElement('button'); document.body.append(anchor);
  const panel = document.createElement('div');
  const disabled = document.createElement('button'); disabled.disabled = true;
  const hidden = document.createElement('button'); hidden.hidden = true;
  const nested = document.createElement('span'); nested.hidden = true; nested.append(document.createElement('button'));
  const visible = document.createElement('button');
  panel.append(disabled, hidden, nested, visible);
  const disclosure = createAnchoredDisclosure({ anchor, panel });
  try {
    disclosure.open();
    expect(document.activeElement).toBe(visible);
  } finally { disclosure.destroy(); anchor.remove(); }
});

it('keeps an optionally constrained disclosure inside its visible horizontal surface', () => {
  const anchor = document.createElement('button'), panel = document.createElement('div');
  const surface = document.createElement('div'); surface.append(anchor, panel); document.body.append(surface);
  anchor.getBoundingClientRect = () => ({left: 620, right: 680, top: 10, bottom: 40, width: 60, height: 30}) as DOMRect;
  panel.getBoundingClientRect = () => ({width: 440, height: 100}) as DOMRect;
  surface.getBoundingClientRect = () => ({left: 590, right: 1000, width: 410}) as DOMRect;
  try {
    positionDisclosure(anchor, panel, surface);
    const left = parseFloat(panel.style.left), limit = parseFloat(panel.style.maxWidth);
    expect(left).toBeGreaterThanOrEqual(590);
    expect(left + Math.min(440, limit)).toBeLessThanOrEqual(1000);
    positionDisclosure(anchor, panel);
    expect(parseFloat(panel.style.left) + 440).toBe(680);
  } finally { surface.remove(); }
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

it('sets fixed position while hidden, avoids post-write reads on the fast path, and skips unchanged writes', () => {
  const anchor = document.createElement('button');
  const panel = document.createElement('div');
  const surface = document.createElement('div');
  document.body.append(surface, anchor);
  const disclosure = createAnchoredDisclosure({ anchor, panel, horizontalBoundary: surface });
  expect(panel.hidden).toBe(true);
  expect(panel.style.position).toBe('fixed');

  const events: string[] = [];
  surface.getBoundingClientRect = () => {
    events.push('read:surface');
    return { left: 100, right: 900, width: 800, top: 0, bottom: 700, height: 700 } as DOMRect;
  };
  anchor.getBoundingClientRect = () => {
    events.push('read:anchor');
    return { left: 500, right: 560, top: 600, bottom: 630, width: 60, height: 30 } as DOMRect;
  };
  panel.getBoundingClientRect = () => {
    events.push('read:panel');
    return { left: 0, right: 200, top: 0, bottom: 120, width: 200, height: 120 } as DOMRect;
  };
  spyStyleWrites(panel.style, ['position', 'maxWidth', 'maxHeight', 'left', 'top'], events);

  try {
    document.body.append(panel);
    positionDisclosure(anchor, panel, surface);
    const firstWrite = events.findIndex(entry => entry.startsWith('write:'));
    const lastRead = events.reduce((acc, entry, idx) => (entry.startsWith('read:') ? idx : acc), -1);
    expect(firstWrite).toBeGreaterThan(-1);
    expect(lastRead).toBeLessThan(firstWrite);
    expect(events.some(entry => entry.startsWith('write:position='))).toBe(false);
    expect(panel.style.left).toBe('360px');
    expect(panel.style.top).toBe('474px');

    events.length = 0;
    positionDisclosure(anchor, panel, surface);
    expect(events.filter(entry => entry.startsWith('write:'))).toEqual([]);
    expect(events.filter(entry => entry === 'read:panel')).toHaveLength(1);
  } finally {
    disclosure.destroy();
    panel.remove();
    anchor.remove();
    surface.remove();
  }
});

it('re-measures when width clamping wraps content or height clamping shrinks the panel', () => {
  const anchor = document.createElement('button');
  const panel = document.createElement('div');
  const surface = document.createElement('div');
  panel.style.position = 'fixed';
  document.body.append(surface, anchor, panel);

  surface.getBoundingClientRect = () => ({ left: 100, right: 416, width: 316, top: 0, bottom: 700, height: 700 }) as DOMRect;
  anchor.getBoundingClientRect = () => ({ left: 320, right: 400, top: 600, bottom: 630, width: 80, height: 30 }) as DOMRect;
  let panelReads = 0;
  panel.getBoundingClientRect = () => {
    panelReads += 1;
    const limit = parseFloat(panel.style.maxWidth);
    // Clamping width from 480px down to 300px wraps text from 80px tall to 180px tall.
    if (Number.isFinite(limit) && limit < 480) {
      return { width: limit, height: 180 } as DOMRect;
    }
    return { width: 480, height: 80 } as DOMRect;
  };

  try {
    positionDisclosure(anchor, panel, surface);
    expect(panelReads).toBe(2);
    expect(panel.style.maxWidth).toBe('300px');
    expect(panel.style.left).toBe('108px');
    expect(panel.style.top).toBe('414px');

    // Near-top anchor opens downward; clamping maxHeight must keep top anchored at rect.bottom + 6.
    panel.style.maxWidth = '';
    panel.style.maxHeight = '';
    anchor.getBoundingClientRect = () => ({ left: 320, right: 400, top: 10, bottom: 40, width: 80, height: 30 }) as DOMRect;
    panel.getBoundingClientRect = () => {
      const limitH = parseFloat(panel.style.maxHeight);
      const naturalH = 900;
      return { width: 200, height: Number.isFinite(limitH) ? Math.min(naturalH, limitH) : naturalH } as DOMRect;
    };
    positionDisclosure(anchor, panel, surface);
    expect(panel.style.top).toBe('46px');
  } finally {
    surface.remove();
    anchor.remove();
    panel.remove();
  }
});
