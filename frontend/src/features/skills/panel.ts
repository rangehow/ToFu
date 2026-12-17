/** Skills panel lifecycle, populate, filtering, online search, click dispatch, and bridge owner. */
import { addSkillProject, skillProjects, type SkillProject } from './library';
import { escapeHtml as escape } from '../../html-safety';
import { createLifecycleScope, type LifecycleScope } from '../../lifecycle';
import { attachSkillsPackageDropZone } from './package-install-panel';
import {
  ONLINE_SEARCH_DEBOUNCE_MS,
  ONLINE_SEARCH_LIMIT,
  api,
  debug,
  errorMessage,
  globals,
  skillKey,
  skillsCallbacks,
  skillsState,
  toast,
  translate,
  type InstalledSkill,
  type SkillEnvRow,
  type SkillScope,
} from './panel-state';
import {
  emptyStateIcon,
  formatSize,
  renderCatalog,
  renderCategoryBar,
  renderEmptyState,
  renderHeader,
  renderInstalled,
  renderLibraryControls,
} from './panel-view';
import {
  catalogInstall,
  closeFiles,
  deleteEnv,
  moveScope,
  saveEnv,
  toggleEnabled,
  toggleEnvEditor,
  uninstallSkill,
  viewFiles,
} from './panel-actions';

export {
  catalogInstall,
  closeFiles,
  deleteEnv,
  formatSize,
  moveScope,
  saveEnv,
  toggleEnabled,
  toggleEnvEditor,
  uninstallSkill,
  viewFiles,
};

let boundPanel: HTMLElement | null = null;

function ensureLifecycle(): LifecycleScope {
  const panel = document.getElementById('settingsTab_skills');
  if (skillsState.viewScope && !skillsState.viewScope.signal.aborted && boundPanel === panel) {
    return skillsState.viewScope;
  }
  skillsState.viewScope?.destroy();
  const lifecycle = createLifecycleScope();
  skillsState.viewScope = lifecycle;
  boundPanel = panel;
  if (panel) {
    lifecycle.listen(panel, 'click', onPanelClick);
    lifecycle.listen(panel, 'change', (event) => {
      const target = event.target;
      if (target instanceof HTMLSelectElement && target.id === 'skillsProjectFilter') {
        skillsState.projectFilter = target.value;
        skillsState.page = 1;
        renderInstalled();
      }
    });
  }
  return lifecycle;
}

export function destroySkills(): void {
  skillsState.populateGeneration += 1;
  skillsState.filesGeneration += 1;
  skillsState.onlineSearchGeneration += 1;
  if (skillsState.onlineSearchTimer !== null) window.clearTimeout(skillsState.onlineSearchTimer);
  skillsState.onlineSearchTimer = null;
  skillsState.onlineSearchPending = false;
  skillsState.viewScope?.destroy();
  skillsState.viewScope = null;
  boundPanel = null;
  closeFiles();
}

export async function populateSkillsTab(): Promise<void> {
  const lifecycle = ensureLifecycle();
  const generation = ++skillsState.populateGeneration;
  // Replace the static placeholder with the styled loading state immediately,
  // so a slow network never leaves a bare "正在加载…" orphaned in a void.
  const grid = document.getElementById('skillsCatalogGrid');
  if (grid && !skillsState.catalog.length && !skillsState.installed.length) {
    grid.innerHTML = renderEmptyState('loading');
  }
  try {
    let nextProjects: SkillProject[] = [];
    let warning = '';
    // Fetch recent project roots, the skill catalog, and global installed skills
    // concurrently instead of blocking catalog + global skills behind project/recent.
    const [projectsOutcome, catalogData, globalResponse] = await Promise.all([
      skillProjects().then(
        (rows) => ({ ok: true as const, rows }),
        (error) => ({ ok: false as const, error }),
      ),
      api().catalog(),
      api().list('all', '').then(
        (value) => ({ status: 'fulfilled' as const, value }),
        (reason) => ({ status: 'rejected' as const, reason }),
      ),
    ]);
    if (lifecycle.signal.aborted || generation !== skillsState.populateGeneration) return;
    if (projectsOutcome.ok) nextProjects = projectsOutcome.rows;
    else warning = errorMessage(projectsOutcome.error);
    const projectPaths = nextProjects.map((row) => row.path);
    const projectResponses = projectPaths.length
      ? await Promise.allSettled(projectPaths.map((path) => api().list('all', path)))
      : [];
    if (lifecycle.signal.aborted || generation !== skillsState.populateGeneration) return;
    const paths = ['', ...projectPaths];
    const responses = [globalResponse, ...projectResponses];
    const nextCatalog = Array.isArray(catalogData?.catalog) ? catalogData.catalog : [];
    const bySource = new Map<string, InstalledSkill>();
    const nextDirectories = new Map<string, string>();
    responses.forEach((response, index) => {
      if (response.status === 'rejected' || !Array.isArray(response.value?.skills)) {
        warning += `${warning ? '\n' : ''}${paths[index] || translate('skills.scopeGlobal')}: ${translate('skills.sourceLoadFailed')}`;
        return;
      }
      const data = response.value;
      if (data.destinations?.global) nextDirectories.set('', data.destinations.global);
      if (data.destinations?.project) nextDirectories.set(paths[index], data.destinations.project);
      for (const item of data.skills || []) {
        if (item.is_package && !bySource.has(skillKey(item))) bySource.set(skillKey(item), item);
      }
    });
    const nextInstalled = [...bySource.values()];
    const nextEnv: Record<string, SkillEnvRow[]> = {};
    let envFailures = 0;
    await Promise.all(nextInstalled.map(async (item) => {
      if (!item.requires_env?.length) return;
      try {
        const result = await api().envStatus(item.id, { project_path: item.project_path, skill_ref: item.skill_ref });
        if (Array.isArray(result?.env)) nextEnv[skillKey(item)] = result.env;
      } catch {
        envFailures += 1;
      }
    }));
    if (lifecycle.signal.aborted || generation !== skillsState.populateGeneration) return;

    skillsState.projects = nextProjects;
    skillsState.libraryWarning = warning;
    skillsState.installDirectories = nextDirectories;
    for (const entry of nextCatalog) {
      const item = nextInstalled.find((row) => row.catalog_id === entry.id);
      if (item) { entry.installed = true; entry.installed_memory_id = skillKey(item); }
    }
    skillsState.catalog = nextCatalog;
    skillsState.installed = nextInstalled;
    refreshOnlineInstalledState();
    skillsState.envStatus = nextEnv;
    skillsState.dataEpoch += 1;
    render();
    scheduleOnlineSearch(skillsState.searchQuery);
    attachSkillsPackageDropZone();
    if (envFailures) {
      debug(`[Skills] ${envFailures} credential status request(s) failed`, 'warn');
    }
  } catch (error: unknown) {
    if (lifecycle.signal.aborted || generation !== skillsState.populateGeneration) return;
    const message = errorMessage(error);
    debug(`[Skills] Failed to load: ${message}`, 'error');
    const grid = document.getElementById('skillsCatalogGrid');
    if (grid) {
      grid.innerHTML = `<div class="skills-empty" role="alert">
        <div class="skills-empty-icon">${emptyStateIcon()}</div>
        <div class="skills-empty-title">${escape(translate('skills.loadFailed', { err: message }))}</div>
        <div class="skills-empty-action"><button class="btn btn-secondary btn-xs"
          data-skills-action="retry">${escape(translate('skills.retry'))}</button></div>
      </div>`;
    }
  }
}

export function setScope(nextScope: SkillScope): void {
  if (nextScope !== 'catalog' && nextScope !== 'installed') return;
  skillsState.scope = nextScope;
  skillsState.page = 1;
  document.querySelectorAll<HTMLElement>('.skills-scope-tab').forEach((tab) => {
    tab.classList.toggle('active', tab.dataset.scope === nextScope);
  });
  render();
  scheduleOnlineSearch(skillsState.searchQuery);
}

export function filterSkills(query: string): void {
  skillsState.searchQuery = String(query || '').toLowerCase().trim();
  skillsState.page = 1;
  render();
  scheduleOnlineSearch(skillsState.searchQuery);
}

function refreshOnlineInstalledState(): void {
  const byCatalog = new Map(
    skillsState.installed
      .filter((item) => item.catalog_id)
      .map((item) => [item.catalog_id as string, item]),
  );
  for (const entry of skillsState.onlineCatalog) {
    const item = byCatalog.get(entry.catalog_id || entry.id);
    entry.installed = Boolean(item);
    entry.installed_memory_id = item ? skillKey(item) : '';
    entry.installed_source_revision = item?.source_revision || '';
    entry.update_available = Boolean(
      item?.source_revision
      && entry.source_revision
      && item.source_revision !== entry.source_revision,
    );
  }
}

function scheduleOnlineSearch(query: string): void {
  skillsState.onlineSearchGeneration += 1;
  const generation = skillsState.onlineSearchGeneration;
  if (skillsState.onlineSearchTimer !== null) window.clearTimeout(skillsState.onlineSearchTimer);
  skillsState.onlineSearchTimer = null;
  const normalized = String(query || '').trim();
  if (skillsState.scope !== 'catalog' || normalized.length < 2) {
    skillsState.onlineCatalog = [];
    skillsState.onlineSearchQuery = '';
    skillsState.onlineSearchPending = false;
    skillsState.onlineSearchError = '';
    render();
    return;
  }
  skillsState.onlineSearchPending = true;
  skillsState.onlineSearchError = '';
  render();
  skillsState.onlineSearchTimer = window.setTimeout(() => {
    skillsState.onlineSearchTimer = null;
    void runOnlineSearch(normalized, generation);
  }, ONLINE_SEARCH_DEBOUNCE_MS);
}

async function runOnlineSearch(query: string, generation: number): Promise<void> {
  try {
    const result = await api().catalogSearch(query, ONLINE_SEARCH_LIMIT);
    if (generation !== skillsState.onlineSearchGeneration || skillsState.viewScope?.signal.aborted) return;
    const remote = Array.isArray(result?.catalog) ? result.catalog : [];
    skillsState.onlineCatalog = remote.map((entry, index) => ({
      ...entry,
      remote_rank: index,
    }));
    skillsState.onlineSearchQuery = query;
    skillsState.onlineSearchError = result?.online?.ok === false
      ? result.online.error || 'online_unavailable'
      : '';
    refreshOnlineInstalledState();
  } catch (error: unknown) {
    if (generation !== skillsState.onlineSearchGeneration || skillsState.viewScope?.signal.aborted) return;
    skillsState.onlineCatalog = [];
    skillsState.onlineSearchQuery = query;
    skillsState.onlineSearchError = errorMessage(error);
  } finally {
    if (generation === skillsState.onlineSearchGeneration && !skillsState.viewScope?.signal.aborted) {
      skillsState.onlineSearchPending = false;
      render();
    }
  }
}

export function setCategory(category: string): void {
  skillsState.activeCategory = category || 'all';
  skillsState.page = 1;
  render();
}

export function setPage(nextPage: number): void {
  skillsState.page = Math.max(1, Number(nextPage) | 0);
  render();
  const grid = document.getElementById('skillsCatalogGrid');
  try {
    grid?.scrollIntoView({ behavior: 'smooth', block: 'start' });
  } catch {
    // Smooth scrolling is optional in embedded webviews.
  }
}

export function render(): void {
  renderHeader();
  renderCategoryBar();
  renderLibraryControls();
  if (skillsState.scope === 'catalog') renderCatalog();
  else renderInstalled();
}

function onPanelClick(event: Event): void {
  const target = event.target instanceof Element
    ? event.target.closest<HTMLElement>('[data-skills-action]')
    : null;
  if (!target || target.hasAttribute('disabled')) return;
  const action = target.dataset.skillsAction;
  const id = target.dataset.skillId || '';
  const envName = target.dataset.envName || '';
  const button = target instanceof HTMLButtonElement ? target : null;
  if (action === 'retry') void populateSkillsTab();
  else if (action === 'add-project') {
    void addSkillProject()
      .then(async (added) => { if (added) await populateSkillsTab(); })
      .catch((error: unknown) => toast(errorMessage(error), 'error'));
  }
  else if (action === 'category') setCategory(target.dataset.category || 'all');
  else if (action === 'page') setPage(Number(target.dataset.page || 1));
  else if (action === 'install') {
    void catalogInstall(
      id,
      button,
      target.dataset.sourceRevision || '',
      target.dataset.overwrite === 'true',
    );
  }
  else if (action === 'uninstall') void uninstallSkill(id);
  else if (action === 'toggle') void toggleEnabled(id, button);
  else if (action === 'move') {
    void moveScope(id, target.dataset.targetScope === 'project' ? 'project' : 'global', button);
  } else if (action === 'files') void viewFiles(id);
  else if (action === 'env-edit') toggleEnvEditor(id, envName);
  else if (action === 'env-save') void saveEnv(id, envName);
  else if (action === 'env-delete') void deleteEnv(id, envName);
}

skillsCallbacks.populateSkillsTab = populateSkillsTab;
skillsCallbacks.render = render;

const bridge = globals();
bridge._populateSkillsTab = populateSkillsTab;
bridge._skillsSetScope = setScope;
bridge._skillsFilter = filterSkills;
bridge._skillsSetCategory = setCategory;
bridge._skillsSetPage = setPage;
bridge._skillsRender = render;
bridge._skillsEnvToggleEditor = toggleEnvEditor;
bridge._skillsEnvSave = saveEnv;
bridge._skillsEnvDelete = deleteEnv;
bridge._skillsMoveScope = moveScope;
bridge._skillsCatalogInstall = catalogInstall;
bridge._skillsUninstall = uninstallSkill;
bridge._skillsToggleEnabled = toggleEnabled;
bridge._skillsViewFiles = viewFiles;
bridge._skillsCloseFiles = closeFiles;
bridge._destroySkills = destroySkills;

window.addEventListener('tofu:language-change', () => {
  const grid = document.getElementById('skillsCatalogGrid');
  if (grid && grid.offsetParent !== null) render();
});
