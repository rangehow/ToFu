import './lit-document-shim';
import { html, nothing, render, svg, type TemplateResult } from 'lit-html';
import { repeat } from 'lit-html/directives/repeat.js';
import { unsafeHTML } from 'lit-html/directives/unsafe-html.js';

export { html, nothing, repeat, svg, unsafeHTML, type TemplateResult };

interface LitContainer extends HTMLElement {
  _$litPart$?: {
    startNode?: Node | null;
  };
}

/**
 * Declaratively renders a `lit-html` template into `container`.
 *
 * When `container` already owns an active `lit-html` root part, `lit-html`
 * patches in place (preserving DOM identity, focus, and scroll). When the
 * container is mounting fresh or was replaced by an external legacy renderer,
 * pre-existing non-lit children are cleared once before attaching the new root.
 */
export function safeLitRender(
  template: unknown,
  container: HTMLElement,
): ReturnType<typeof render> {
  const host = container as LitContainer;
  const part = host._$litPart$;
  if (!part || part.startNode?.parentNode !== container) {
    delete host._$litPart$;
    if (container.childNodes.length > 0) {
      container.replaceChildren();
    }
  }
  return render(template, container, {
    creationScope: container.ownerDocument,
  });
}

/**
 * Clears a container cleanly without raw `innerHTML = ''`, detaching any
 * tracked `lit-html` root part so subsequent renders start cleanly.
 */
export function clearLitContainer(container: HTMLElement): void {
  const host = container as LitContainer;
  if (host._$litPart$) {
    delete host._$litPart$;
  }
  container.replaceChildren();
}

/**
 * Creates a safe SVG element using SVG DOM APIs (zero `innerHTML`).
 */
export function createSvgIcon(
  doc: Document,
  spec: {
    width?: number;
    height?: number;
    viewBox?: string;
    strokeWidth?: string | number;
    paths?: readonly string[];
    circles?: ReadonlyArray<{ cx: number; cy: number; r: number }>;
  },
): SVGSVGElement {
  const ns = 'http://www.w3.org/2000/svg';
  const el = doc.createElementNS(ns, 'svg');
  if (spec.width != null) el.setAttribute('width', String(spec.width));
  if (spec.height != null) el.setAttribute('height', String(spec.height));
  el.setAttribute('viewBox', spec.viewBox ?? '0 0 24 24');
  el.setAttribute('fill', 'none');
  el.setAttribute('stroke', 'currentColor');
  el.setAttribute('stroke-width', String(spec.strokeWidth ?? '2'));
  el.setAttribute('stroke-linecap', 'round');
  el.setAttribute('stroke-linejoin', 'round');
  el.setAttribute('aria-hidden', 'true');
  for (const circle of spec.circles ?? []) {
    const c = doc.createElementNS(ns, 'circle');
    c.setAttribute('cx', String(circle.cx));
    c.setAttribute('cy', String(circle.cy));
    c.setAttribute('r', String(circle.r));
    el.appendChild(c);
  }
  for (const d of spec.paths ?? []) {
    const p = doc.createElementNS(ns, 'path');
    p.setAttribute('d', d);
    el.appendChild(p);
  }
  return el;
}
