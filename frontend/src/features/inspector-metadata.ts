/** Metadata-only Request Inspector receipt DOM for native conversation rounds.
 * The backend returns metadataOnly receipts when a run retained timing and
 * token accounting without storing message bodies; this view never fabricates
 * messages and keeps the common Inspector DOM structure.
 */
import type {InspectorPayload} from './inspector-payloads';

export interface InspectorMetadataRenderer {
  translate(key: string): string;
  absoluteTime?(time?: number): string;
}

function fallbackTime(ts: number): string {
  try {
    const date = new Date(Number(ts));
    const pad = (n: number) => String(n).padStart(2, '0');
    return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ` +
      `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
  } catch {
    return '';
  }
}

export function renderInspectorMetadata(host: HTMLElement, payload: InspectorPayload,
  t: InspectorMetadataRenderer['translate'], absoluteTime?: (time?: number) => string): void {
  const root = document.createElement('div');
  root.className = 'ri-metadata';
  const note = document.createElement('p');
  note.className = 'ri-metadata-note';
  note.textContent = t('ri.metadataNote');
  root.append(note);
  const facts = document.createElement('dl');
  facts.className = 'ri-metadata-facts';
  const add = (labelKey: string, value: string) => {
    if (!value) return;
    const term = document.createElement('dt');
    term.textContent = t(labelKey);
    const detail = document.createElement('dd');
    detail.textContent = value;
    facts.append(term, detail);
  };
  if (typeof payload.ts === 'number' && Number.isFinite(payload.ts) && payload.ts > 0) {
    add('ri.metadataStarted', absoluteTime?.(payload.ts) || fallbackTime(payload.ts));
  }
  if (typeof payload.model === 'string' && payload.model) add('ri.metadataModel', payload.model);
  if (typeof payload.tokensIn === 'number' && Number.isFinite(payload.tokensIn)) {
    add('ri.metadataTokensIn', String(payload.tokensIn));
  }
  if (typeof payload.tokensOut === 'number' && Number.isFinite(payload.tokensOut)) {
    add('ri.metadataTokensOut', String(payload.tokensOut));
  }
  if (facts.childElementCount) root.append(facts);
  host.replaceChildren(root);
}
