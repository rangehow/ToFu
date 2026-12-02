/**
 * Responsibility: Office World empty-state surface owner backed by the
 * declarative lit-html surface runtime with automatic DOM provenance.
 * Entry points: WorldEmptySurface, mountWorldEmptySurface.
 * Dependencies: ../runtime, ./view.
 */
import { defineSurface, type SurfaceHandle } from '../runtime';
import {
  renderWorldEmpty,
  type WorldEmptyPorts,
  type WorldEmptyProps,
} from './view';

export type { WorldEmptyPorts, WorldEmptyProps };

export const WorldEmptySurface = defineSurface<WorldEmptyProps, WorldEmptyPorts>({
  id: 'world-empty',
  owner: 'frontend/src/surfaces/world-empty/index.ts',
  render: renderWorldEmpty,
});

export function mountWorldEmptySurface(
  host: HTMLElement,
  initialProps: WorldEmptyProps,
  ports: WorldEmptyPorts,
): SurfaceHandle<WorldEmptyProps> {
  host.hidden = !initialProps.visible;
  const handle = WorldEmptySurface.mount(host, initialProps, ports);
  return {
    id: handle.id,
    owner: handle.owner,
    host: handle.host,
    get props() {
      return handle.props;
    },
    update(nextProps: WorldEmptyProps): void {
      host.hidden = !nextProps.visible;
      handle.update(nextProps);
    },
    dispose(): void {
      handle.dispose();
    },
  };
}
