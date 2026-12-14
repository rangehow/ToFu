/** Skills panel HTML/DOM renderers and pure presentation helpers. */
import { createButton, createField } from '../../ui';
import { escapeHtml as escape } from '../../html-safety';
import {
  CATEGORY_ORDER,
  PAGE_SIZE,
  icon,
  skillKey,
  skillsState,
  translate,
  type CatalogSkill,
  type InstalledSkill,
} from './panel-state';

export function emptyStateIcon(): string {
  return '<svg width="40" height="40" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" y1="15" x2="12" y2="3"/></svg>';
}

// The skills grid empty/loading state: icon + headline + one actionable
// hint. The hint differs by cause — an empty catalog should tell the user to
// search (that is the discovery path), not just sit as a dead void.
export function renderEmptyState(kind: 'loading' | 'catalog' | 'installed' | 'nomatch'): string {
  let title = '';
  let hint = '';
  if (kind === 'loading') {
    title = translate('settings.loading');
  } else if (kind === 'installed') {
    title = translate('skills.emptyInstalledTitle');
    hint = translate('skills.emptyInstalled');
  } else if (kind === 'nomatch') {
    title = translate('skills.noMatch');
  } else {
    title = translate('skills.emptyCatalogTitle');
    hint = translate('skills.emptyCatalogHint');
  }
  return `<div class="skills-empty" role="status">
    <div class="skills-empty-icon">${emptyStateIcon()}</div>
    <div class="skills-empty-title">${escape(title)}</div>
    ${hint ? `<div class="skills-empty-hint">${escape(hint)}</div>` : ''}
  </div>`;
}

export function renderPagination(total: number): string {
  const pages = Math.ceil(total / PAGE_SIZE);
  if (pages <= 1) return '';
  skillsState.page = Math.min(skillsState.page, pages);
  const page = skillsState.page;
  const numbers = new Set<number>([1, pages]);
  for (let delta = -2; delta <= 2; delta += 1) numbers.add(page + delta);
  const visible = [...numbers].filter((n) => n >= 1 && n <= pages).sort((a, b) => a - b);
  const from = (page - 1) * PAGE_SIZE + 1;
  const to = Math.min(total, page * PAGE_SIZE);
  let controls = '';
  let previous = 0;
  for (const number of visible) {
    if (previous && number - previous > 1) {
      controls += '<span class="skills-page-ellipsis">…</span>';
    }
    controls += `<button class="skills-page-btn${number === page ? ' is-active' : ''}"
      data-skills-action="page" data-page="${number}">${number}</button>`;
    previous = number;
  }
  return `<div class="skills-pagination">
    <span class="skills-page-info">${escape(translate('skills.pageInfo', { from, to, total }))}</span>
    <div class="skills-page-ctrls">
      <button class="skills-page-btn" data-skills-action="page" data-page="${page - 1}"
        ${page <= 1 ? 'disabled' : ''} aria-label="Previous page">‹</button>
      ${controls}
      <button class="skills-page-btn" data-skills-action="page" data-page="${page + 1}"
        ${page >= pages ? 'disabled' : ''} aria-label="Next page">›</button>
    </div>
  </div>`;
}

function orderedCategories(counts: Record<string, number>): string[] {
  const known = CATEGORY_ORDER.filter((category) => counts[category]);
  const extras = Object.keys(counts)
    .filter((category) => !(CATEGORY_ORDER as readonly string[]).includes(category))
    .sort();
  return [...known, ...extras];
}

export function filteredCatalog(): CatalogSkill[] {
  const { activeCategory, catalog, onlineCatalog, onlineSearchQuery, searchQuery } = skillsState;
  const localMatches = catalog.filter((entry) => {
    if (activeCategory !== 'all' && entry.category !== activeCategory) return false;
    if (!searchQuery) return true;
    const haystack = [entry.name, entry.description, ...(entry.tags || []), entry.author]
      .filter(Boolean).join(' ').toLowerCase();
    return haystack.includes(searchQuery);
  });
  if (!searchQuery || onlineSearchQuery !== searchQuery) return localMatches;
  const remoteMatches = onlineCatalog.filter((entry) => (
    activeCategory === 'all' || entry.category === activeCategory
  ));
  const merged = new Map<string, CatalogSkill>();
  for (const entry of [...localMatches, ...remoteMatches]) {
    const key = entry.catalog_id || entry.id;
    if (!merged.has(key)) merged.set(key, entry);
  }
  return [...merged.values()];
}

export function renderHeader(): void {
  const total = document.getElementById('skillsTotalCount');
  const count = document.getElementById('skillsCatalogCount');
  if (total) total.textContent = translate('skills.countInstalled', { n: skillsState.installed.length });
  if (count) {
    const catalogCount = skillsState.searchQuery ? filteredCatalog().length : skillsState.catalog.length;
    count.textContent = translate('skills.countCatalog', { n: catalogCount });
    count.style.display = skillsState.scope === 'catalog' ? '' : 'none';
  }
}

export function renderCategoryBar(): void {
  const bar = document.getElementById('skillsCategoryBar');
  if (!bar) return;
  if (skillsState.scope !== 'catalog') {
    bar.replaceChildren();
    bar.style.display = 'none';
    return;
  }
  bar.style.display = '';
  const counts: Record<string, number> = {};
  const categoryEntries = skillsState.searchQuery && skillsState.onlineSearchQuery === skillsState.searchQuery
    ? [...skillsState.catalog, ...skillsState.onlineCatalog]
    : skillsState.catalog;
  for (const entry of categoryEntries) {
    const category = entry.category || 'Other';
    counts[category] = (counts[category] || 0) + 1;
  }
  let html = `<button class="mcp-cat-pill${skillsState.activeCategory === 'all' ? ' active' : ''}"
    data-skills-action="category" data-category="all">${escape(translate('skills.scopeAll'))}
    <span class="mcp-cat-count">${categoryEntries.length}</span></button>`;
  for (const category of orderedCategories(counts)) {
    html += `<button class="mcp-cat-pill${skillsState.activeCategory === category ? ' active' : ''}"
      data-skills-action="category" data-category="${escape(category)}">${escape(category)}
      <span class="mcp-cat-count">${counts[category]}</span></button>`;
  }
  bar.innerHTML = html;
}

function safeHomepage(value?: string): string | null {
  if (!value) return null;
  try {
    const url = new URL(value, window.location.href);
    return url.protocol === 'http:' || url.protocol === 'https:' ? url.href : null;
  } catch {
    return null;
  }
}

function repoIcon(): string {
  return '<svg width="11" height="11" viewBox="0 0 16 16" fill="currentColor" aria-hidden="true"><path d="M8 0C3.58 0 0 3.58 0 8c0 3.54 2.29 6.53 5.47 7.59.4.07.55-.17.55-.38 0-.19-.01-.82-.01-1.49-2.01.37-2.53-.49-2.69-.94-.09-.23-.48-.94-.82-1.13-.28-.15-.68-.52-.01-.53.63-.01 1.08.58 1.23.82.72 1.21 1.87.87 2.33.66.07-.52.28-.87.51-1.07-1.78-.2-3.64-.89-3.64-3.95 0-.87.31-1.59.82-2.15-.08-.2-.36-1.02.08-2.12 0 0 .67-.21 2.2.82.64-.18 1.32-.27 2-.27.68 0 1.36.09 2 .27 1.53-1.04 2.2-.82 2.2-.82.44 1.1.16 1.92.08 2.12.51.56.82 1.27.82 2.15 0 3.07-1.87 3.75-3.65 3.95.29.25.54.73.54 1.48 0 1.07-.01 1.93-.01 2.2 0 .21.15.46.55.38A8.013 8.013 0 0016 8c0-4.42-3.58-8-8-8z"/></svg>';
}

export function catalogCard(entry: CatalogSkill): string {
  const isInstalled = Boolean(entry.installed);
  const isUnavailable = entry.installable === false;
  const rawIcon = entry.icon || icon('package', 26);
  const iconHtml = /^<svg[\s>]/i.test(rawIcon) ? rawIcon : escape(rawIcon);
  let badges = '';
  if (entry.featured) badges += `<span class="skill-badge-featured">${escape(translate('skills.featured'))}</span>`;
  if (entry.author && /anthropic/i.test(entry.author)) {
    badges += `<span class="skill-badge-official">${escape(translate('skills.official'))}</span>`;
  }
  if (entry.source === 'clawhub') {
    badges += `<span class="skill-badge-official">ClawHub</span>`;
  }
  if (entry.verified) {
    badges += `<span class="skill-badge-official">${escape(translate('skills.verified'))}</span>`;
  }
  const requirements = entry.requires || {};
  const warnings: string[] = [];
  if (requirements.bins?.length) {
    warnings.push(translate('skills.reqBins', { bins: requirements.bins.join(', ') }));
  }
  if (requirements.env?.length) {
    warnings.push(translate('skills.reqEnv', { env: requirements.env.join(', ') }));
  }
  if (isUnavailable && entry.unavailable_reason) {
    warnings.push(entry.unavailable_reason);
  }
  const homepage = safeHomepage(entry.homepage);
  const memoryId = entry.installed_memory_id || entry.id;
  const updateAction = entry.update_available && !isUnavailable
    ? `<button class="btn btn-primary btn-xs" data-skills-action="install"
         data-skill-id="${escape(entry.catalog_id || entry.id)}"
         data-source-revision="${escape(entry.source_revision || '')}"
         data-overwrite="true">${escape(translate('skills.updateBtn'))}</button>`
    : '';
  const actions = isInstalled
    ? `<span class="skill-installed-tag">${escape(translate('skills.installedTag'))}</span>
       ${updateAction}
       <button class="btn btn-secondary btn-xs" data-skills-action="files"
         data-skill-id="${escape(memoryId)}">${escape(translate('skills.viewFiles'))}</button>
       <button class="btn btn-secondary btn-xs" data-skills-action="uninstall"
         data-skill-id="${escape(memoryId)}">${escape(translate('skills.uninstallBtn'))}</button>`
    : isUnavailable
      ? `<button class="btn btn-primary btn-xs" disabled aria-disabled="true"
           title="${escape(entry.unavailable_reason || '')}">${escape(translate('skills.installBtn'))}</button>`
      : `<button class="btn btn-primary btn-xs" data-skills-action="install"
           data-skill-id="${escape(entry.catalog_id || entry.id)}"
           data-source-revision="${escape(entry.source_revision || '')}">${escape(translate('skills.installBtn'))}</button>`;
  return `<div class="mcp-app-card skill-card${isInstalled ? ' is-installed' : ''}">
    <div class="mcp-app-icon">${iconHtml}</div>
    <div class="mcp-app-name"><span class="mcp-app-name-text">${escape(entry.name)}</span>${badges}</div>
    ${entry.author ? `<div class="skill-author">${escape(translate('skills.by', { author: entry.author }))}</div>` : ''}
    <div class="mcp-app-desc">${escape(entry.description || '')}</div>
    ${entry.install_note ? `<div class="mcp-app-note">${escape(entry.install_note)}</div>` : ''}
    ${entry.source_revision ? `<div class="mcp-app-note">${escape(translate('skills.version', { version: entry.source_revision }))}</div>` : ''}
    ${warnings.length ? `<div class="skill-badge-warn">⚠ ${escape(warnings.join(' · '))}</div>` : ''}
    <div class="skill-card-footer">
      ${homepage ? `<a class="mcp-app-repo" href="${escape(homepage)}" target="_blank" rel="noopener" title="Homepage">${repoIcon()} ${escape(translate('skills.repo'))}</a>` : '<span></span>'}
      <div class="skill-card-actions">${actions}</div>
    </div>
  </div>`;
}

export function envDomId(prefix: string, id: string, envName: string): string {
  return `${prefix}_${encodeURIComponent(id)}_${encodeURIComponent(envName)}`;
}

export function envSection(item: InstalledSkill): string {
  const rows = skillsState.envStatus[skillKey(item)];
  if (!rows?.length) return '';
  return `<div class="skill-env-section">${rows.map((row) => {
    const state = row.configured
      ? `<span class="skill-env-state is-ok">${escape(translate('skills.envConfigured'))}${row.hint ? ` · ${escape(row.hint)}` : ''}</span>`
      : `<span class="skill-env-state is-missing">${escape(translate('skills.envMissing'))}</span>`;
    return `<div class="skill-env-row">
        <code class="skill-env-name">${escape(row.name)}</code>${state}
        <button class="btn btn-secondary btn-xs" data-skills-action="env-edit"
          data-skill-id="${escape(skillKey(item))}" data-env-name="${escape(row.name)}">${escape(translate(row.configured ? 'skills.envUpdate' : 'skills.envSet'))}</button>
        ${row.configured ? `<button class="btn btn-secondary btn-xs" data-skills-action="env-delete"
          data-skill-id="${escape(skillKey(item))}" data-env-name="${escape(row.name)}">${escape(translate('skills.envDelete'))}</button>` : ''}
      </div>
      <div class="skill-env-editor" id="${escape(envDomId('skillEnvEditor', skillKey(item), row.name))}" style="display:none">
        <input type="password" class="skill-env-input" id="${escape(envDomId('skillEnvInput', skillKey(item), row.name))}"
          placeholder="${escape(translate('skills.envPlaceholder'))}" autocomplete="off">
        <button class="btn btn-primary btn-xs" data-skills-action="env-save"
          data-skill-id="${escape(skillKey(item))}" data-env-name="${escape(row.name)}">${escape(translate('skills.envSave'))}</button>
      </div>`;
  }).join('')}</div>`;
}

export function installedCard(item: InstalledSkill): string {
  return `<div class="mcp-app-card skill-card is-installed">
    <div class="mcp-app-icon">${icon('package', 26)}</div>
    <div class="mcp-app-name"><span class="mcp-app-name-text">${escape(item.name)}</span>
      <span class="mcp-app-status ${item.enabled ? 'on' : 'off'}"><span class="dot"></span>${escape(translate(item.enabled ? 'skills.statusOn' : 'skills.statusOff'))}</span>
    </div>
    <div class="skill-author">${escape(translate('skills.scopeIdLine', { scope: item.project_path || translate('skills.scopeGlobal'), id: item.id }))}</div>
    <div class="skill-source-path">${escape(item.source_path || '')}</div>
    ${item.shadowed_by ? `<div class="skill-badge-warn">${escape(translate('skills.shadowedSource'))}</div>` : ''}
    <div class="mcp-app-desc">${escape(item.description || '')}</div>
    ${item.eligible === false && item.ineligible_reasons?.length
      ? `<div class="skill-badge-warn">⚠ ${escape(item.ineligible_reasons.join(' · '))}</div>` : ''}
    ${envSection(item)}
    <div class="skill-card-footer"><span></span><div class="skill-card-actions">
      <button class="btn btn-secondary btn-xs" data-skills-action="files" data-skill-id="${escape(skillKey(item))}">${escape(translate('skills.viewFiles'))}</button>
      ${item.scope === 'project' ? `<button class="btn btn-secondary btn-xs" data-skills-action="move" data-skill-id="${escape(skillKey(item))}"
        >${escape(translate('skills.moveFiles'))}</button>` : ''}
      <button class="btn btn-secondary btn-xs" data-skills-action="toggle" data-skill-id="${escape(skillKey(item))}">${escape(translate(item.enabled ? 'skills.disable' : 'skills.enable'))}</button>
      <button class="btn btn-secondary btn-xs" data-skills-action="uninstall" data-skill-id="${escape(skillKey(item))}">${escape(translate('skills.uninstallBtn'))}</button>
    </div></div>
  </div>`;
}

export function renderCatalog(): void {
  const grid = document.getElementById('skillsCatalogGrid');
  if (!grid) return;
  const items = filteredCatalog().sort((a, b) => {
    if (skillsState.searchQuery) {
      const aRemote = a.source === 'clawhub';
      const bRemote = b.source === 'clawhub';
      if (aRemote !== bRemote) return aRemote ? 1 : -1;
      if (aRemote && bRemote) {
        return (a.remote_rank ?? Number.MAX_SAFE_INTEGER)
          - (b.remote_rank ?? Number.MAX_SAFE_INTEGER);
      }
    }
    if (a.featured !== b.featured) return a.featured ? -1 : 1;
    return (a.name || '').localeCompare(b.name || '');
  });
  if (!items.length) {
    const kind = skillsState.onlineSearchPending || skillsState.onlineSearchError
      ? 'loading'
      : skillsState.searchQuery
        ? 'nomatch'
        : 'catalog';
    grid.innerHTML = skillsState.onlineSearchError && !skillsState.onlineSearchPending
      ? `<p class="stg-empty">${escape(translate('skills.onlineSearchFailed'))}</p>`
      : renderEmptyState(kind);
    return;
  }
  const pages = Math.max(1, Math.ceil(items.length / PAGE_SIZE));
  skillsState.page = Math.min(skillsState.page, pages);
  const start = (skillsState.page - 1) * PAGE_SIZE;
  const onlineStatus = skillsState.onlineSearchPending
    ? `<p class="stg-empty">${escape(translate('skills.onlineSearching'))}</p>`
    : skillsState.onlineSearchError
      ? `<p class="stg-empty">${escape(translate('skills.onlineSearchFailed'))}</p>`
      : '';
  grid.innerHTML = items.slice(start, start + PAGE_SIZE).map(catalogCard).join('')
    + onlineStatus + renderPagination(items.length);
}

export function renderLibraryControls(): void {
  const grid = document.getElementById('skillsCatalogGrid');
  if (!grid) return;
  let container = document.getElementById('skillsLibraryControls');
  if (!container) {
    container = document.createElement('div');
    container.id = 'skillsLibraryControls';
    container.className = 'skills-library-controls';
    grid.before(container);
  }
  container.hidden = skillsState.scope !== 'installed';
  const choices = [
    { value: 'all', label: translate('skills.allProjects') },
    { value: 'global', label: translate('skills.scopeGlobal') },
    ...skillsState.projects.map((row) => ({ value: row.path, label: row.path })),
  ];
  const field = createField({
    label: translate('skills.librarySource'), controlId: 'skillsProjectFilter',
    choices, value: skillsState.projectFilter, hint: translate('skills.libraryHint'),
  });
  field.el.classList.add('skills-library-filter');
  const add = createButton({ label: translate('skills.addProject'), size: 'sm' });
  add.dataset.skillsAction = 'add-project';
  const refresh = createButton({ label: translate('skills.refreshLibrary'), size: 'sm' });
  refresh.dataset.skillsAction = 'retry';
  container.replaceChildren(field.el, add, refresh);
  if (skillsState.libraryWarning) {
    const warning = document.createElement('p');
    warning.className = 'skills-library-warning';
    warning.setAttribute('role', 'alert');
    warning.textContent = skillsState.libraryWarning;
    container.append(warning);
  }
}

export function renderInstalled(): void {
  const grid = document.getElementById('skillsCatalogGrid');
  if (!grid) return;
  const { projectFilter, searchQuery } = skillsState;
  let items = skillsState.installed.filter((item) => {
    if (projectFilter === 'global' && item.scope !== 'global') return false;
    if (projectFilter !== 'all' && projectFilter !== 'global' && item.project_path !== projectFilter) return false;
    if (!searchQuery) return true;
    return [item.name, item.description, item.project_path, item.source_path, ...(item.tags || [])]
      .filter(Boolean).join(' ').toLowerCase().includes(searchQuery);
  });
  if (!items.length) {
    grid.innerHTML = searchQuery
      ? renderEmptyState('nomatch')
      : renderEmptyState('installed');
    return;
  }
  items.sort((a, b) => (b.updated || '').localeCompare(a.updated || ''));
  const total = items.length;
  const pages = Math.max(1, Math.ceil(total / PAGE_SIZE));
  skillsState.page = Math.min(skillsState.page, pages);
  items = items.slice((skillsState.page - 1) * PAGE_SIZE, skillsState.page * PAGE_SIZE);
  grid.innerHTML = items.map(installedCard).join('') + renderPagination(total);
}

export function fileIcon(kind?: string): string {
  const path = ({
    skill: '<path d="M11.5 2.3a.53.53 0 0 1 1 0l2.3 4.7a2.1 2.1 0 0 0 1.6 1.1l5.2.8a.53.53 0 0 1 .3.9l-3.8 3.6a2.1 2.1 0 0 0-.6 1.9l.9 5.1a.53.53 0 0 1-.8.6L13 18.6a2.1 2.1 0 0 0-2 0L6.4 21a.53.53 0 0 1-.8-.6l.9-5.1a2.1 2.1 0 0 0-.6-1.9L2.2 9.8a.53.53 0 0 1 .3-.9l5.2-.8A2.1 2.1 0 0 0 9.2 7z"/>',
    doc: '<path d="M6 22a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h8l6 6v12a2 2 0 0 1-2 2z"/><path d="M14 2v6h6M8 13h8M8 17h8"/>',
    script: '<circle cx="12" cy="12" r="3"/><path d="M19 13.5v-3l2-1-2-3-2 1a8 8 0 0 0-2.5-1.5L14 3h-4l-.5 3A8 8 0 0 0 7 7.5l-2-1-2 3 2 1v3l-2 1 2 3 2-1A8 8 0 0 0 9.5 18l.5 3h4l.5-3a8 8 0 0 0 2.5-1.5l2 1 2-3z"/>',
    config: '<path d="M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.1-3.1a6 6 0 0 1-8.3 7.3l-7.9 7.9a1 1 0 0 1-3-3l7.9-7.9a6 6 0 0 1 7.2-8.3z"/>',
    asset: '<path d="m16 6-8.4 8.6a2 2 0 0 0 2.8 2.8L18.8 8.8a4 4 0 1 0-5.6-5.6l-8.4 8.5a6 6 0 1 0 8.5 8.5l8.4-8.5"/>',
  } as Record<string, string>)[kind || ''];
  return path
    ? `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">${path}</svg>`
    : '·';
}

export function formatSize(value: number): string {
  const size = Number.isFinite(value) ? value : 0;
  if (size < 1024) return `${size} B`;
  if (size < 1024 * 1024) return `${(size / 1024).toFixed(1)} KB`;
  return `${(size / (1024 * 1024)).toFixed(1)} MB`;
}
