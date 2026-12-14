/** Skills panel mutations, credential editors, optimistic rollbacks, and file viewer. */
import { chooseSkillDestination } from './library';
import { escapeHtml as escape } from '../../html-safety';
import {
  api,
  debug,
  errorMessage,
  globals,
  json,
  requireOk,
  selectedSkill,
  skillContext,
  skillId,
  skillsCallbacks,
  skillsState,
  toast,
  translate,
  type InstallScope,
} from './panel-state';
import { envDomId, fileIcon, formatSize } from './panel-view';

export function toggleEnvEditor(id: string, envName: string): void {
  const editor = document.getElementById(envDomId('skillEnvEditor', id, envName));
  if (!(editor instanceof HTMLElement)) return;
  editor.style.display = editor.style.display === 'none' ? 'flex' : 'none';
  if (editor.style.display !== 'none') {
    document.getElementById(envDomId('skillEnvInput', id, envName))?.focus();
  }
}

export async function saveEnv(id: string, envName: string): Promise<void> {
  const input = document.getElementById(envDomId('skillEnvInput', id, envName));
  const value = input instanceof HTMLInputElement ? input.value.trim() : '';
  if (!value) {
    toast(translate('skills.envEmpty'), 'error');
    return;
  }
  try {
    await requireOk(await api().envSet(selectedSkill(id)?.id || id, envName, value, skillContext(id)));
    toast(translate('skills.envSaved', { name: envName }), 'success');
    await skillsCallbacks.populateSkillsTab();
  } catch (error: unknown) {
    toast(translate('skills.envSaveFailed', { err: errorMessage(error) }), 'error');
  }
}

export async function deleteEnv(id: string, envName: string): Promise<void> {
  const confirmed = await (globals().showConfirm?.(
    translate('skills.envDeleteConfirm', { name: envName }), { danger: true },
  ) ?? Promise.resolve(true));
  if (!confirmed) return;
  try {
    await requireOk(await api().envDelete(selectedSkill(id)?.id || id, envName, skillContext(id)));
    toast(translate('skills.envDeleted', { name: envName }), 'success');
    await skillsCallbacks.populateSkillsTab();
  } catch (error: unknown) {
    toast(translate('skills.envDeleteFailed', { err: errorMessage(error) }), 'error');
  }
}

export async function moveScope(
  id: string,
  _targetScope: InstallScope,
  button?: HTMLButtonElement | null,
): Promise<void> {
  const item = selectedSkill(id);
  if (!item) return;
  const generation = skillsState.populateGeneration;
  if (button) button.disabled = true;
  try {
    const destination = await chooseSkillDestination(item.name, 'skills.moveDestination');
    if (!destination || generation !== skillsState.populateGeneration || skillsState.viewScope?.signal.aborted) return;
    const root = skillsState.installDirectories.get(destination.projectPath);
    if (!root || !item.source_path) throw new Error(translate('skills.sourceLoadFailed'));
    const target = `${root.replace(/[\\/]$/, '')}/${item.id}`;
    if (target === item.source_path) return;
    const confirmed = await globals().showConfirm?.(translate('skills.moveFilesConfirm', {
      source: item.source_path, target,
      visibility: destination.scope === 'global' ? translate('skills.scopeGlobalSub') : destination.projectPath,
    }), { danger: true });
    if (!confirmed || generation !== skillsState.populateGeneration || skillsState.viewScope?.signal.aborted) return;
    await requireOk(await api().setScope(item.id, destination.scope, skillContext(id), destination.projectPath));
    toast(translate('skills.scopeMoved', { id: item.id }), 'success');
    await skillsCallbacks.populateSkillsTab();
  } catch (error: unknown) {
    toast(translate('skills.scopeMoveFailed', { err: errorMessage(error) }), 'error');
  } finally {
    if (button?.isConnected) button.disabled = false;
  }
}

export async function catalogInstall(
  id: string,
  button?: HTMLButtonElement | null,
  sourceRevision = '',
  overwrite = false,
): Promise<void> {
  const entry = [...skillsState.catalog, ...skillsState.onlineCatalog].find((candidate) => (
    (candidate.catalog_id || candidate.id) === id
  ));
  let destination;
  try { destination = await chooseSkillDestination(entry?.name || id); }
  catch (error) { toast(errorMessage(error), 'error'); return; }
  if (!destination) return;
  const installScope = destination.scope;
  if (entry?.source === 'clawhub') {
    const confirmed = await (globals().showConfirm?.(
      translate(overwrite ? 'skills.remoteUpdateConfirm' : 'skills.remoteInstallConfirm', {
        name: entry.name || id,
        version: sourceRevision || entry.source_revision || '',
      }),
    ) ?? Promise.resolve(true));
    if (!confirmed) return;
  }
  if (button) {
    button.disabled = true;
    button.textContent = translate(overwrite ? 'skills.updating' : 'skills.installing');
  }
  toast(translate('skills.downloadingInstalling', { id }));
  try {
    const response = await api().catalogInstall(
      id,
      installScope,
      sourceRevision || entry?.source_revision || '',
      overwrite,
      destination.projectPath,
    );
    const body = await json(response);
    if (!response?.ok) {
      const detail = typeof body.error === 'string'
        ? body.error
        : response?.statusText || translate('skills.noResponse');
      toast(translate('skills.installFailed', { err: detail }), 'error');
      if (button?.isConnected) {
        button.disabled = false;
        button.textContent = translate(overwrite ? 'skills.updateBtn' : 'skills.installBtn');
      }
      return;
    }
    const memory = body.memory && typeof body.memory === 'object'
      ? body.memory as Record<string, unknown> : {};
    const hints = Array.isArray(body.install_hints)
      ? body.install_hints as Array<Record<string, unknown>> : [];
    let message = translate('skills.installedToast', { name: memory.name || id });
    if (hints.length) {
      message += translate('skills.installHintSuffix', {
        files: hints.map((hint) => String(hint.file || '')).filter(Boolean).join(', '),
      });
    }
    toast(message, 'success');
    debug(`[Skills] Installed: ${String(memory.name || id)}`, 'success');
    await skillsCallbacks.populateSkillsTab();
  } catch (error: unknown) {
    toast(translate('skills.installError', { err: errorMessage(error) }), 'error');
    if (button?.isConnected) {
      button.disabled = false;
      button.textContent = translate(overwrite ? 'skills.updateBtn' : 'skills.installBtn');
    }
  }
}

export async function uninstallSkill(memoryId: string): Promise<void> {
  const sourceItem = selectedSkill(memoryId);
  let confirmText = translate('skills.uninstallConfirm', { id: sourceItem?.source_path || skillId(memoryId) });
  if (skillsState.envStatus[memoryId]?.some((row) => row.configured)) {
    confirmText += `\n${translate('skills.uninstallConfirmEnv')}`;
  }
  const confirmed = await (globals().showConfirm?.(confirmText, { danger: true })
    ?? Promise.resolve(true));
  if (!confirmed) return;

  const epoch = skillsState.dataEpoch;
  const index = skillsState.installed.findIndex((item) => item === sourceItem);
  const removed = index >= 0 ? skillsState.installed[index] : null;
  const catalogEntry = skillsState.catalog.find((entry) => {
    const selected = entry.installed_memory_id || entry.id;
    return selected === memoryId || selected === sourceItem?.id;
  }) || null;
  if (removed) skillsState.installed = skillsState.installed.filter((item) => item !== removed);
  if (catalogEntry) {
    catalogEntry.installed = false;
    delete catalogEntry.installed_memory_id;
  }
  skillsCallbacks.render();
  try {
    await requireOk(await api().uninstall(
      sourceItem?.id || memoryId,
      sourceItem ? { project_path: sourceItem.project_path, skill_ref: sourceItem.skill_ref } : undefined,
    ));
    toast(translate('skills.uninstalledToast', { id: sourceItem?.id || memoryId }), 'success');
    await skillsCallbacks.populateSkillsTab();
  } catch (error: unknown) {
    if (skillsState.dataEpoch === epoch) {
      if (removed && !skillsState.installed.includes(removed)) {
        skillsState.installed = skillsState.installed.slice();
        skillsState.installed.splice(Math.min(index, skillsState.installed.length), 0, removed);
      }
      if (catalogEntry) {
        catalogEntry.installed = true;
        catalogEntry.installed_memory_id = memoryId;
      }
      skillsCallbacks.render();
    }
    toast(translate('skills.uninstallFailed', { err: errorMessage(error) }), 'error');
  }
}

export async function toggleEnabled(
  memoryId: string,
  _button?: HTMLButtonElement | null,
): Promise<void> {
  const item = selectedSkill(memoryId);
  const previous = item?.enabled;
  if (item) {
    item.enabled = !item.enabled;
    skillsCallbacks.render();
  }
  try {
    await requireOk(await api().toggle(skillId(memoryId), skillContext(memoryId)));
    await skillsCallbacks.populateSkillsTab();
  } catch (error: unknown) {
    if (item && skillsState.installed.includes(item)) {
      item.enabled = previous;
      skillsCallbacks.render();
    }
    toast(translate('skills.toggleFailed', { err: errorMessage(error) }), 'error');
  }
}

export async function viewFiles(memoryId: string): Promise<void> {
  const overlay = document.getElementById('skillsFilesOverlay');
  const title = document.getElementById('skillsFilesTitle');
  const description = document.getElementById('skillsFilesDesc');
  const list = document.getElementById('skillsFilesList');
  if (!(overlay instanceof HTMLElement) || !title || !description || !list) return;
  const generation = ++skillsState.filesGeneration;
  title.textContent = selectedSkill(memoryId)?.name || skillId(memoryId);
  description.textContent = translate('skills.filesLoading');
  list.replaceChildren();
  overlay.style.display = 'flex';
  try {
    const result = await api().files(skillId(memoryId), skillContext(memoryId));
    if (generation !== skillsState.filesGeneration || overlay.style.display === 'none') return;
    if (!result) {
      description.textContent = translate('skills.filesLoadFailed');
      return;
    }
    const files = Array.isArray(result.files) ? result.files : [];
    description.textContent = translate('skills.filesCount', {
      n: result.count ?? files.length,
      root: result.root || '',
    });
    list.innerHTML = files.map((file) => `<div class="skills-file-row${file.kind === 'skill' ? ' is-skill' : ''}">
      <span class="skills-file-kind">${fileIcon(file.kind)}</span>
      <span class="skills-file-path" title="${escape(file.path)}">${escape(file.path)}</span>
      <span class="skills-file-size">${escape(formatSize(file.size))}</span>
    </div>`).join('');
  } catch (error: unknown) {
    if (generation === skillsState.filesGeneration) {
      description.textContent = translate('skills.filesError', { err: errorMessage(error) });
    }
  }
}

export function closeFiles(event?: Event): void {
  const overlay = document.getElementById('skillsFilesOverlay');
  if (!(overlay instanceof HTMLElement)) return;
  if (event && event.target !== overlay) return;
  skillsState.filesGeneration += 1;
  overlay.style.display = 'none';
}
