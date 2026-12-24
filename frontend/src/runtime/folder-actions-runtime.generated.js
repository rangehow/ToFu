// @ts-check
/* Generated lazy retained runtime: folder-actions. Do not edit directly. */
import { featureRegistry as runtimeScope } from '../feature-registry';
import { t } from '../i18n/index';
import { escapeHtml } from '../html-safety';
import { makeFolderContextMenuAccessible } from '../conversation/ui/folder-config-control';

const Api = runtimeScope.Api;
if (!Api || typeof Api !== 'object') throw new Error('folder-actions runtime dependency is unavailable: Api');
const createFolder = runtimeScope.createFolder;
if (typeof createFolder !== 'function') throw new Error('folder-actions runtime dependency is unavailable: createFolder');
const deleteFolder = runtimeScope.deleteFolder;
if (typeof deleteFolder !== 'function') throw new Error('folder-actions runtime dependency is unavailable: deleteFolder');
const getActiveFolderId = runtimeScope.getActiveFolderId;
if (typeof getActiveFolderId !== 'function') throw new Error('folder-actions runtime dependency is unavailable: getActiveFolderId');
const getFolderById = runtimeScope.getFolderById;
if (typeof getFolderById !== 'function') throw new Error('folder-actions runtime dependency is unavailable: getFolderById');
const getFolders = runtimeScope.getFolders;
if (typeof getFolders !== 'function') throw new Error('folder-actions runtime dependency is unavailable: getFolders');
const loadFolders = runtimeScope.loadFolders;
if (typeof loadFolders !== 'function') throw new Error('folder-actions runtime dependency is unavailable: loadFolders');
const loadLazyFeature = runtimeScope.loadLazyFeature;
if (typeof loadLazyFeature !== 'function') throw new Error('folder-actions runtime dependency is unavailable: loadLazyFeature');
const renderConversationList = runtimeScope.renderConversationList;
if (typeof renderConversationList !== 'function') throw new Error('folder-actions runtime dependency is unavailable: renderConversationList');
const setActiveFolderId = runtimeScope.setActiveFolderId;
if (typeof setActiveFolderId !== 'function') throw new Error('folder-actions runtime dependency is unavailable: setActiveFolderId');
const setConversationFolder = runtimeScope.setConversationFolder;
if (typeof setConversationFolder !== 'function') throw new Error('folder-actions runtime dependency is unavailable: setConversationFolder');
const showToast = runtimeScope.showToast;
if (typeof showToast !== 'function') throw new Error('folder-actions runtime dependency is unavailable: showToast');
const updateFolder = runtimeScope.updateFolder;
if (typeof updateFolder !== 'function') throw new Error('folder-actions runtime dependency is unavailable: updateFolder');
/* ===== migrated source: main/folder_actions.js ===== */
/* Demand-loaded folder picker, project-folder settings ports, and folder tab
 * context menu (`folder-actions-runtime.generated.js`). Loaded only when the
 * user creates/renames/deletes a folder or opens the folder assignment picker. */
function _showFolderPicker(convId, anchorEl) {
  _closeFolderPicker();
  const convs = Array.isArray(runtimeScope.conversations) ? runtimeScope.conversations : [];
  const conv = convs.find(c => c.id === convId);
  if (!conv) return;

  const folders = typeof getFolders === 'function' ? getFolders() : [];
  const picker = document.createElement('div');
  picker.className = 'folder-picker';
  picker.id = '_folderPicker';

  let html = `<div class="folder-picker-title">${t('folder.moveToFolder')}</div>`;
  if (conv.folderId) {
    html += `<div class="folder-picker-item folder-picker-remove" data-folder-id="">` +
      `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>` +
      `${t('folder.removeFromFolder')}</div>`;
  }
  for (const f of folders) {
    const active = conv.folderId === f.id ? ' active' : '';
    const dot = f.color ? `<span class="folder-color-dot" style="background:${escapeHtml(f.color)}"></span>` : '';
    html += `<div class="folder-picker-item${active}" data-folder-id="${escapeHtml(f.id)}">${dot}${escapeHtml(f.name)}</div>`;
  }
  html += `<div class="folder-picker-divider"></div>`;
  html += `<div class="folder-picker-item folder-picker-new">` +
    `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round"><line x1="12" y1="5" x2="12" y2="19"/><line x1="5" y1="12" x2="19" y2="12"/></svg>` +
    `${t('folder.newFolder')}</div>`;

  picker.innerHTML = html;

  document.body.appendChild(picker);
  const rect = anchorEl.getBoundingClientRect();
  picker.style.top = Math.min(rect.bottom + 4, window.innerHeight - picker.offsetHeight - 8) + 'px';
  picker.style.left = Math.min(rect.left, window.innerWidth - picker.offsetWidth - 8) + 'px';

  picker.addEventListener('click', async (ev) => {
    ev.stopPropagation();
    if (!(ev.target instanceof Element)) return;
    const item = ev.target.closest('.folder-picker-item');
    if (!item) return;

    if (item.classList.contains('folder-picker-new')) {
      _closeFolderPicker();
      _promptCreateFolder(convId);
      return;
    }
    const folderId = item.dataset.folderId;
    setConversationFolder(convId, folderId || null);
    _closeFolderPicker();
    if (folderId) {
      const f = getFolderById(folderId);
      if (typeof showToast === 'function') showToast('', t('folder.movedToFolder'), f ? f.name : '', 2000);
    } else {
      if (typeof showToast === 'function') showToast('', t('folder.removedFromFolder'), '', 2000);
    }
  });

  setTimeout(() => {
    document.addEventListener('click', _closeFolderPicker, { once: true });
  }, 0);
}

function _closeFolderPicker() {
  const p = document.getElementById('_folderPicker');
  if (p) p.remove();
}

let _folderSettingsDialog = null;
let _folderSettingsRequest = 0;

function _openFolderSettingsDialog(open) {
  if (_folderSettingsDialog) _folderSettingsDialog.dispose();
  _folderSettingsDialog = null;
  const request = ++_folderSettingsRequest;
  loadLazyFeature('folderSettings', () => import('../conversation/ui/folder-settings')).then(module => {
    if (request === _folderSettingsRequest) _folderSettingsDialog = open(module);
  }).catch(error => {
    if (typeof showToast === 'function') showToast(error.message || String(error), 'error');
  });
}

function _folderSettingsPorts(assignConvId) {
  return {
    t,
    create: async values => {
      const folder = await createFolder(values.name, values.color, values.projectPaths, values.readOnlyPaths);
      if (!folder) throw new Error(t('folder.createFailed'));
      return folder;
    },
    onSaved: folder => {
      if (assignConvId) setConversationFolder(assignConvId, folder.id);
      renderConversationList();
    },
    update: async (id, values) => {
      const folder = await updateFolder(id, values);
      if (!folder) throw new Error(t('folder.settings.saveFailed'));
      renderConversationList();
      return folder;
    },
    reload: async id => {
      await loadFolders();
      const folder = getFolderById(id);
      if (!folder) throw new Error(t('folder.settings.reloadFailed'));
      return folder;
    },
    browse: (path, showHidden, signal) => Api.project.browse(path, showHidden, { onError: 'throw', signal }),
    mkdir: (parent, name) => Api.project.mkdir(parent, name),
    rmdir: path => Api.project.rmdir(path),
    browseStorage: () => window.sessionStorage,
    recent: () => Api.project.recentList(),
    recentClear: () => Api.project.recentClear(),
    remove: async id => {
      const result = await deleteFolder(id);
      if (!result) throw new Error(t('folder.deleteFailed'));
      if (getActiveFolderId() === id) setActiveFolderId(null);
      renderConversationList();
      return result;
    },
  };
}

function _promptCreateFolder(assignConvId) {
  const ports = _folderSettingsPorts(assignConvId);
  if (!assignConvId) ports.onSaved = folder => { setActiveFolderId(folder.id); renderConversationList(); };
  _openFolderSettingsDialog(module => module.openFolderSettings(ports));
}

function _promptRenameFolder(folderId) {
  const folder = getFolderById(folderId);
  if (!folder) return;
  _openFolderSettingsDialog(module => module.openFolderSettings(_folderSettingsPorts(), folder));
}

function _confirmDeleteFolder(folderId) {
  const folder = getFolderById(folderId);
  if (!folder) return;
  _openFolderSettingsDialog(module => module.openFolderDeleteConfirmation(t, folder, _folderSettingsPorts().remove));
}

function _showFolderTabMenu(folderId, x, y) {
  const old = document.getElementById('_folderTabMenu');
  if (old) old.remove();

  const f = getFolderById(folderId);
  if (!f) return;

  const menu = document.createElement('div');
  menu.id = '_folderTabMenu';
  menu.className = 'folder-tab-menu';
  menu.innerHTML = `
    <div class="folder-tab-menu-item" data-action="rename">
      <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M17 3a2.828 2.828 0 1 1 4 4L7.5 20.5 2 22l1.5-5.5L17 3z"/></svg>
      ${t('folder.settings.title')}
    </div>
    <div class="folder-tab-menu-item folder-tab-menu-delete" data-action="delete">
      <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="3 6 5 6 21 6"/><path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6m3 0V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"/></svg>
      ${t('folder.deleteAction')}
    </div>
  `;
  document.body.appendChild(menu);

  const mw = menu.offsetWidth, mh = menu.offsetHeight;
  menu.style.left = Math.min(x, window.innerWidth - mw - 8) + 'px';
  menu.style.top = Math.min(y, window.innerHeight - mh - 8) + 'px';

  makeFolderContextMenuAccessible(menu);

  menu.addEventListener('click', (e) => {
    if (!(e.target instanceof Element)) return;
    const item = e.target.closest('.folder-tab-menu-item');
    if (!item) return;
    menu.remove();
    if (item.dataset.action === 'rename') _promptRenameFolder(folderId);
    else if (item.dataset.action === 'delete') _confirmDeleteFolder(folderId);
  });

  setTimeout(() => {
    document.addEventListener('click', function _close() {
      menu.remove();
      document.removeEventListener('click', _close);
    }, { once: true });
  }, 0);
}

runtimeScope._showFolderPickerImpl = _showFolderPicker;
runtimeScope._promptCreateFolderImpl = _promptCreateFolder;
runtimeScope._promptRenameFolderImpl = _promptRenameFolder;
runtimeScope._confirmDeleteFolderImpl = _confirmDeleteFolder;
runtimeScope._showFolderTabMenuImpl = _showFolderTabMenu;

// BEGIN GENERATED LAZY RUNTIME PORTS — folder-actions
// END GENERATED LAZY RUNTIME PORTS
// BEGIN GENERATED LAZY RUNTIME ACTIONS — folder-actions
// END GENERATED LAZY RUNTIME ACTIONS
