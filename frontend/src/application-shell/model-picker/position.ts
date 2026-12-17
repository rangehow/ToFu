/** Pure viewport-clamping geometry for the model picker popover and its provider submenu. No DOM mutations or timers. */

export interface BoxRect {
  readonly top: number;
  readonly left: number;
  readonly right: number;
  readonly bottom: number;
  readonly width: number;
  readonly height: number;
}

export interface Point2D {
  readonly x: number;
  readonly y: number;
}

export interface ViewportSize {
  readonly width: number;
  readonly height: number;
}

export interface PopoverPlacement {
  readonly placement: 'above' | 'below';
  readonly left: number;
  readonly top?: number;
  readonly bottom?: number;
  readonly width: number;
  readonly maxHeight: number;
}

export type SubmenuSide = 'right' | 'left' | 'above' | 'below';

export interface SubmenuPlacement {
  readonly side: SubmenuSide;
  readonly left: number;
  readonly top: number;
  readonly maxWidth: number;
  readonly maxHeight: number;
}

function clamp(value: number, min: number, max: number): number {
  if (max < min) return min;
  return Math.max(min, Math.min(value, max));
}

/** Anchor the composer model popover above the trigger by default, flipping below
 * only when vertical room above is below the usable floor and below offers more space.
 * Returns a `bottom` offset when placed above so shrinking/growing during filtering
 * keeps the popover docked directly above the trigger instead of jumping mid-air. */
export function computePopoverPlacement(opts: {
  anchor: BoxRect;
  viewport: ViewportSize;
  preferredWidth: number;
  preferredMaxHeight: number;
  minHeight: number;
  gap: number;
  edge: number;
  safeTop?: number;
}): PopoverPlacement {
  const { anchor, viewport, preferredWidth, preferredMaxHeight, minHeight, gap, edge } = opts;
  const topBound = Math.max(edge, opts.safeTop ?? edge);
  const bottomBound = Math.max(topBound, viewport.height - edge);
  const width = Math.max(0, Math.min(preferredWidth, viewport.width - edge * 2));
  const left = Math.round(clamp(anchor.left, edge, viewport.width - width - edge));

  const spaceAbove = Math.max(0, anchor.top - gap - topBound);
  const spaceBelow = Math.max(0, bottomBound - (anchor.bottom + gap));
  const openBelow = spaceAbove < Math.min(preferredMaxHeight, minHeight) && spaceBelow > spaceAbove;

  if (openBelow) {
    const top = Math.round(clamp(anchor.bottom + gap, topBound, bottomBound));
    const maxHeight = Math.max(0, Math.floor(Math.min(preferredMaxHeight, bottomBound - top)));
    return { placement: 'below', left, top, width: Math.round(width), maxHeight };
  }

  const bottom = Math.round(clamp(viewport.height - (anchor.top - gap), edge, viewport.height - topBound));
  const availableAbove = Math.max(0, viewport.height - bottom - topBound);
  const maxHeight = Math.max(0, Math.floor(Math.min(preferredMaxHeight, availableAbove)));
  return { placement: 'above', left, bottom, width: Math.round(width), maxHeight };
}

/** Place the desktop floating provider submenu beside the picker panel (preferring
 * right, then left), falling back to above or below the chip when horizontal room
 * is tight so it never clips outside the viewport. */
export function computeSubmenuPlacement(opts: {
  anchor: BoxRect;
  panelRect?: BoxRect | null;
  menuSize: { width: number; height: number };
  viewport: ViewportSize;
  gap: number;
  edge: number;
}): SubmenuPlacement {
  const { anchor, panelRect, menuSize, viewport, gap, edge } = opts;
  const maxWidth = Math.max(0, Math.floor(viewport.width - edge * 2));
  const maxHeight = Math.max(0, Math.floor(viewport.height - edge * 2));
  const width = Math.min(menuSize.width, maxWidth);
  const height = Math.min(menuSize.height, maxHeight);
  const hostRight = panelRect && panelRect.width > 0 ? panelRect.right : anchor.right;
  const hostLeft = panelRect && panelRect.width > 0 ? panelRect.left : anchor.left;

  const sideTop = Math.round(clamp(anchor.top - gap, edge, viewport.height - height - edge));
  const rightX = hostRight + gap;
  if (rightX + width <= viewport.width - edge) {
    return { side: 'right', left: Math.round(rightX), top: sideTop, maxWidth, maxHeight };
  }

  const leftX = hostLeft - gap - width;
  if (leftX >= edge) {
    return { side: 'left', left: Math.round(leftX), top: sideTop, maxWidth, maxHeight };
  }

  const alignedLeft = Math.round(clamp(anchor.right - width, edge, viewport.width - width - edge));
  const spaceAbove = anchor.top - gap - edge;
  const spaceBelow = viewport.height - edge - (anchor.bottom + gap);
  if (spaceAbove >= height || spaceAbove >= spaceBelow) {
    const top = Math.round(clamp(anchor.top - height - gap, edge, viewport.height - height - edge));
    return { side: 'above', left: alignedLeft, top, maxWidth, maxHeight };
  }
  const top = Math.round(clamp(anchor.bottom + gap, edge, viewport.height - height - edge));
  return { side: 'below', left: alignedLeft, top, maxWidth, maxHeight };
}

export function isPointInRect(point: Point2D, rect: BoxRect, pad = 0): boolean {
  return point.x >= rect.left - pad
    && point.x <= rect.right + pad
    && point.y >= rect.top - pad
    && point.y <= rect.bottom + pad;
}

function cross(o: Point2D, a: Point2D, b: Point2D): number {
  return (a.x - o.x) * (b.y - o.y) - (a.y - o.y) * (b.x - o.x);
}

/** True when `point` lies inside the intent triangle from `apex` (the pointer coordinate
 * on leaving the provider chip) to the near edge of the floating submenu, so diagonal
 * pointer travel toward the submenu never closes it prematurely. */
export function isPointInSafeTriangle(
  point: Point2D,
  apex: Point2D,
  target: BoxRect,
  side: SubmenuSide,
  pad = 8,
): boolean {
  if (isPointInRect(point, target, pad)) return true;
  let c1: Point2D;
  let c2: Point2D;
  if (side === 'right') {
    c1 = { x: target.left, y: target.top - pad };
    c2 = { x: target.left, y: target.bottom + pad };
  } else if (side === 'left') {
    c1 = { x: target.right, y: target.top - pad };
    c2 = { x: target.right, y: target.bottom + pad };
  } else if (side === 'above') {
    c1 = { x: target.left - pad, y: target.bottom };
    c2 = { x: target.right + pad, y: target.bottom };
  } else {
    c1 = { x: target.left - pad, y: target.top };
    c2 = { x: target.right + pad, y: target.top };
  }
  const d1 = cross(point, apex, c1);
  const d2 = cross(point, c1, c2);
  const d3 = cross(point, c2, apex);
  const hasNeg = d1 < 0 || d2 < 0 || d3 < 0;
  const hasPos = d1 > 0 || d2 > 0 || d3 > 0;
  return !(hasNeg && hasPos);
}
