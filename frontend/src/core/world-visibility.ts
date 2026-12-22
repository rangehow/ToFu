/**
 * Canonical check for whether a main-chat DOM element is currently hidden
 * behind the full-screen World workspace overlay.
 */

export function isHiddenByWorldWorkspace(
  element: HTMLElement | null | undefined,
  doc: Document | null = element?.ownerDocument ?? null,
): boolean {
  if (!doc) return false;
  const workspace = doc.body?.dataset?.workspace;
  if (workspace) return workspace === 'world';
  if (doc.documentElement?.dataset?.landing === 'world') return true;
  const hash = doc.defaultView?.location?.hash ?? '';
  return hash === '#/world' || hash.startsWith('#/world/');
}
