/**
 * Responsibility: public barrel for declarative lit-html surfaces and
 * lightweight provenance helpers.
 */
export { defineSurface, getMountedSurfaces, html, nothing } from './runtime';
export type { MountedSurfaceEntry, SurfaceDefinition, SurfaceHandle, TemplateResult } from './runtime';
export { inspectSurfaceTree, markSurface } from './provenance';
export type { SurfaceSnapshot } from './provenance';
