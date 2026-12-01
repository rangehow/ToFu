/**
 * Responsibility: declarative lit-html surface runtime with automatic
 * data-surface provenance, fine-grained DOM patching, scoped AbortController
 * teardown, and live read-only surface registry for LLM/visual debugging.
 * Entry points: defineSurface, getMountedSurfaces, html, nothing.
 * Dependencies: lit-html (declared in package.json), ./provenance.
 */
import { html, nothing, render, type TemplateResult } from 'lit-html';
import { markSurface } from './provenance';

export { html, nothing, type TemplateResult };

export interface SurfaceDefinition<Props, Ports = Record<string, never>> {
  /** Stable kebab-case surface identifier stamped into data-surface. */
  id: string;
  /** Repo-relative owner file path stamped into data-surface-owner. */
  owner: string;
  /** Pure declarative template rendered on mount and every update(). */
  render(props: Props, ports: Ports): TemplateResult;
  /** Optional imperative setup (keyboard listeners, observers) bound to signal. */
  setup?(host: HTMLElement, ports: Ports, signal: AbortSignal): void;
}

export interface SurfaceHandle<Props> {
  readonly id: string;
  readonly owner: string;
  readonly host: HTMLElement;
  readonly props: Props;
  update(nextProps: Props): void;
  dispose(): void;
}

export interface MountedSurfaceEntry {
  readonly id: string;
  readonly owner: string;
  readonly host: HTMLElement;
  getProps(): unknown;
}

const mountedRegistry = new Set<MountedSurfaceEntry>();

/** Read-only view of currently mounted declarative surfaces (for tests & UI Lab). */
export function getMountedSurfaces(): readonly MountedSurfaceEntry[] {
  return Array.from(mountedRegistry);
}

/**
 * Define a colocated, declarative UI surface backed by lit-html.
 * Returned factory mounts into any container, patches incrementally on update(),
 * preserves DOM node identity & focus, and cleans up deterministically on dispose().
 */
export function defineSurface<Props, Ports = Record<string, never>>(
  definition: SurfaceDefinition<Props, Ports>,
): {
  readonly id: string;
  readonly owner: string;
  mount(host: HTMLElement, initialProps: Props, ports: Ports): SurfaceHandle<Props>;
} {
  return {
    id: definition.id,
    owner: definition.owner,
    mount(host: HTMLElement, initialProps: Props, ports: Ports): SurfaceHandle<Props> {
      let currentProps = initialProps;
      let disposed = false;
      const controller = new AbortController();

      markSurface(host, definition.id, definition.owner);

      const paint = (props: Props): void => {
        if (disposed) return;
        currentProps = props;
        render(definition.render(props, ports), host);
      };

      const entry: MountedSurfaceEntry = {
        id: definition.id,
        owner: definition.owner,
        host,
        getProps: () => currentProps,
      };
      mountedRegistry.add(entry);

      paint(initialProps);
      definition.setup?.(host, ports, controller.signal);

      return {
        id: definition.id,
        owner: definition.owner,
        host,
        get props() {
          return currentProps;
        },
        update(nextProps: Props): void {
          paint(nextProps);
        },
        dispose(): void {
          if (disposed) return;
          disposed = true;
          controller.abort();
          mountedRegistry.delete(entry);
          render(nothing, host);
          host.removeAttribute('data-surface');
          host.removeAttribute('data-surface-owner');
        },
      };
    },
  };
}
