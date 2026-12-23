import { safeLocaleDateTime, safeLocaleTime } from '../../core/format';

/** Small DOM builders for the Devices feature; text is always set as text, never parsed as HTML. */
export function el<K extends keyof HTMLElementTagNameMap>(
  tag: K, className = '', text = '',
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text) node.textContent = text;
  return node;
}

export function svg<K extends keyof SVGElementTagNameMap>(
  tag: K, attributes: Record<string, string | number> = {}, className = '',
): SVGElementTagNameMap[K] {
  const node = document.createElementNS('http://www.w3.org/2000/svg', tag);
  for (const [name, value] of Object.entries(attributes)) node.setAttribute(name, String(value));
  if (className) node.setAttribute('class', className);
  return node;
}

export function clockTime(ms: number): string {
  return safeLocaleTime(ms, '', document.documentElement.lang || undefined,
    { hour: '2-digit', minute: '2-digit' });
}

export function fullTime(ms: number): string {
  return safeLocaleDateTime(ms, '', document.documentElement.lang || undefined);
}

export function usageMeter(label: string, value: string, pct: number): HTMLElement {
  const meter = el('div', 'rh-meter-block');
  const head = el('div', 'rh-meter-block__head');
  head.append(el('span', '', label), el('strong', '', value));
  const track = el('div', 'rh-meter');
  track.setAttribute('role', 'progressbar');
  track.setAttribute('aria-label', label);
  track.setAttribute('aria-valuenow', String(pct));
  track.setAttribute('aria-valuemin', '0');
  track.setAttribute('aria-valuemax', '100');
  const fill = el('div', pct >= 85 ? 'rh-meter__fill rh-meter__fill--warn' : 'rh-meter__fill');
  fill.style.width = `${pct}%`;
  track.append(fill);
  meter.append(head, track);
  return meter;
}
