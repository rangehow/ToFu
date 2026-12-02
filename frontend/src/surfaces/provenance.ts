/**
 * Responsibility: zero-dependency DOM provenance tagging and read-only surface
 * introspection for always-loaded shell hosts (keeps main.ts startup lean).
 * Entry points: markSurface, inspectSurfaceTree. Dependencies: DOM types only.
 */

export interface SurfaceSnapshot {
  id: string;
  owner: string;
  tag: string;
  parts: string[];
  rect: { x: number; y: number; w: number; h: number };
  visible: boolean;
}

/** Stamp machine-readable surface provenance onto a DOM root. */
export function markSurface(
  element: Element | null | undefined,
  surfaceId: string,
  ownerPath: string,
): void {
  if (!element) return;
  element.setAttribute('data-surface', surfaceId);
  element.setAttribute('data-surface-owner', ownerPath);
}

/** Collect every tagged surface in a document for visual/LLM inspection. */
export function inspectSurfaceTree(root: ParentNode = document): SurfaceSnapshot[] {
  const nodes = root.querySelectorAll('[data-surface]');
  const out: SurfaceSnapshot[] = [];
  nodes.forEach(node => {
    const el = node as HTMLElement;
    const rect = typeof el.getBoundingClientRect === 'function'
      ? el.getBoundingClientRect()
      : { x: 0, y: 0, width: 0, height: 0 };
    const parts: string[] = [];
    el.querySelectorAll('[data-part]').forEach(part => {
      if (part.closest('[data-surface]') === el) {
        const name = part.getAttribute('data-part');
        if (name) parts.push(name);
      }
    });
    const cs = typeof getComputedStyle === 'function' ? getComputedStyle(el) : null;
    const visible = cs
      ? cs.display !== 'none' && cs.visibility !== 'hidden' && Number(cs.opacity || '1') > 0
      : true;
    out.push({
      id: el.getAttribute('data-surface') || '',
      owner: el.getAttribute('data-surface-owner') || '',
      tag: el.tagName.toLowerCase(),
      parts,
      rect: {
        x: Math.round(rect.x),
        y: Math.round(rect.y),
        w: Math.round(rect.width),
        h: Math.round(rect.height),
      },
      visible,
    });
  });
  return out;
}
