/** Workspace chrome and bounded mount lifecycle. Features own only their page subtree.
 * Entry points: showWorkspace, releaseWorkspace, installWorkspaceNavigation.
 * Dependencies: injected navigation loader and existing shell DOM; no feature imports.
 */
export type Workspace = 'chat' | 'paper' | 'world' | 'devices' | 'knowledge';
let active: Workspace = 'chat';
let disposePage: (() => void) | undefined;
let routePage: ((path: string) => void) | undefined;
let navigate: ((page: Workspace) => Promise<void>) | undefined;
let workspaceChanged: ((page: Workspace) => void) | undefined;
let syncNavigation: (() => void) | undefined;

export function workspacePath(): string {
  return window.location.hash.startsWith('#/') ? window.location.hash.slice(2) : '';
}

/** Map a hash route segment onto its canonical shell workspace slot (`#/resources` aliases `devices`). */
export function workspaceFromPath(path: string): Workspace | null {
  const segment = path.split('/')[0] || 'chat';
  if (segment === 'resources' || segment === 'devices') return 'devices';
  if (segment === 'chat' || segment === 'paper' || segment === 'world' || segment === 'knowledge') return segment;
  return null;
}

function applyWorkspaceChrome(page: Workspace): void {
  // Release pre-paint landing camouflage once the shell names a workspace.
  document.documentElement.removeAttribute('data-landing');
  document.body.dataset.workspace = page;
  const paper = document.getElementById('paperModeContainer');
  if (paper) paper.style.display = page === 'paper' ? 'flex' : 'none';
  // The world keeps the conversation column in flow; its dock (01-workspace-dock.css) shows or hides it.
  for (const selector of ['.chat-wrapper', '.input-area']) {
    const element = document.querySelector<HTMLElement>(selector);
    if (element) element.style.display = page === 'chat' || page === 'world' ? '' : 'none';
  }
  document.querySelectorAll<HTMLAnchorElement>('[data-workspace-link]').forEach(link => {
    const target = link.dataset.workspaceLink;
    if (target && workspaceFromPath(target) === page) link.setAttribute('aria-current', 'page');
    else link.removeAttribute('aria-current');
  });
}

export function showWorkspace(page: Workspace, updateAddress = true): void {
  if (active !== page) { disposePage?.(); disposePage = undefined; routePage = undefined; }
  active = page;
  workspaceChanged?.(page);
  applyWorkspaceChrome(page);
  const addressedWorkspace = workspaceFromPath(workspacePath()) || 'chat';
  if (updateAddress && addressedWorkspace !== page) {
    // Direct reader commands retain their arguments; do not re-enter on a hash event.
    window.history.pushState(null, '', `#/${page}`);
  }
}

export function releaseWorkspace(page: Workspace): void {
  if (active === page) showWorkspace('chat', workspaceFromPath(workspacePath()) === page);
}

export function mountWorkspacePage(dispose: () => void, updateRoute: (path: string) => void): void {
  disposePage?.();
  disposePage = dispose;
  routePage = updateRoute;
}

/** Mount authority comes from the shell lifetime, never a page's incidental markup. */
export function hasMountedWorkspace(page: Workspace): boolean {
  return active === page && disposePage !== undefined;
}

export function goToWorkspace(path: string): void {
  if (workspacePath() === path) {
    const name = workspaceFromPath(path) || 'chat';
    if (name === active && document.body.dataset.workspace === active) return;
    syncNavigation?.();
    return;
  }
  window.location.hash = `/${path}`;
}

export function installWorkspaceNavigation(
  loader: (page: Workspace) => Promise<void>,
  onError: (error: unknown) => void,
  onWorkspaceChange?: (page: Workspace) => void,
): () => void {
  navigate = loader;
  workspaceChanged = onWorkspaceChange;
  workspaceChanged?.(active);
  let pendingPath: string | undefined;
  const changed = () => {
    const path = workspacePath();
    const name = workspaceFromPath(path);
    if (!name) return;
    // Release hidden-workspace resources before lazy imports compete for sockets.
    workspaceChanged?.(name);
    if (name === active) {
      pendingPath = undefined;
      if (document.body.dataset.workspace !== active
          || document.documentElement.hasAttribute('data-landing')) {
        applyWorkspaceChrome(active);
      }
      routePage?.(path);
      return;
    }
    if (pendingPath === path) return;
    pendingPath = path;
    const previous = active;
    void navigate?.(name).catch(error => {
      if (pendingPath === path) {
        pendingPath = undefined;
        // If the loader switched `active` before throwing (without mounting),
        // roll back to the previous workspace; otherwise reveal `active` so
        // pre-paint html[data-landing="world"] never strands the viewport blank.
        const fallback = active === name && !hasMountedWorkspace(name)
          ? previous
          : active;
        showWorkspace(fallback, false);
      }
      onError(error);
    }).finally(() => {
      if (pendingPath === path) pendingPath = undefined;
    });
  };
  syncNavigation = changed;
  window.addEventListener('hashchange', changed);
  window.addEventListener('popstate', changed);
  changed();
  return () => {
    window.removeEventListener('hashchange', changed);
    window.removeEventListener('popstate', changed);
    if (syncNavigation === changed) syncNavigation = undefined;
    disposePage?.(); disposePage = undefined; routePage = undefined; navigate = undefined;
    workspaceChanged = undefined;
  };
}
