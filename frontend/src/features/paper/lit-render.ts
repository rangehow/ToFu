import './lit-document-shim';
import { html, nothing, svg, type TemplateResult } from 'lit-html';
import { repeat } from 'lit-html/directives/repeat.js';
import { unsafeHTML } from 'lit-html/directives/unsafe-html.js';
import { safeLitRender } from '../../ui/lit';

export { html, nothing, repeat, safeLitRender, svg, unsafeHTML, type TemplateResult };

interface LitContainer extends HTMLElement {
  _$litPart$?: {
    startNode?: Node | null;
  };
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
