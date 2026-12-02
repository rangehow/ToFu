/**
 * Responsibility: lazy declarative lit-html surface owner for composer `@`-mention
 * conversation reference chips. Eliminates raw `.innerHTML` concatenation in
 * `ui/popups.js` while preserving DOM classes, remove interactions, and focus.
 * Entry points: ConvRefsSurface, renderConvRefChipsInto.
 * Dependencies: ../runtime, ./view.
 */
import { defineSurface, type SurfaceHandle } from '../runtime';
import {
  renderConvRefChips,
  type ConvRefChipItem,
  type ConvRefsState,
  type ConvRefsViewPorts,
} from './view';

export type { ConvRefChipItem, ConvRefsState } from './view';

const handlesByHost = new WeakMap<HTMLElement, SurfaceHandle<ConvRefsState>>();

export const ConvRefsSurface = defineSurface<ConvRefsState, ConvRefsViewPorts>({
  id: 'conv-refs',
  owner: 'frontend/src/surfaces/conv-refs/index.ts',
  render: renderConvRefChips,
});

export function renderConvRefChipsInto(
  host: HTMLElement,
  items: readonly ConvRefChipItem[],
  removeLabel: string,
  onRemove: (index: number) => void,
): void {
  const existing = handlesByHost.get(host);
  if (items.length === 0) {
    if (existing) {
      existing.dispose();
      handlesByHost.delete(host);
    } else {
      host.textContent = '';
    }
    return;
  }

  const nextState: ConvRefsState = { items, removeLabel };
  if (existing && host.dataset.surface === ConvRefsSurface.id) {
    existing.update(nextState);
    return;
  }
  const handle = ConvRefsSurface.mount(host, nextState, { onRemove });
  handlesByHost.set(host, handle);
}
